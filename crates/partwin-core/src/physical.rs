use std::ffi::c_void;
use std::io;
use std::mem::{offset_of, size_of};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_FILES, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_BEGIN, FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, FlushFileBuffers,
    IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING, ReadFile, SetFilePointerEx, WriteFile,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DISK_EXTENT, DISK_GEOMETRY_EX, DISK_GROW_PARTITION, DRIVE_LAYOUT_INFORMATION_EX,
    FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
    IOCTL_DISK_GET_DRIVE_LAYOUT_EX, IOCTL_DISK_GROW_PARTITION, IOCTL_DISK_UPDATE_PROPERTIES,
    PARTITION_INFORMATION_EX, VOLUME_DISK_EXTENTS,
};

use crate::block::BlockDevice;
use crate::error::{Error, Result};

const MAX_VOLUME_PATH_CHARS: usize = 1024;
const IO_CHUNK_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub path: String,
    pub disk_number: u32,
    pub starting_offset: i64,
    pub length_bytes: i64,
}

pub(crate) fn to_wide(text: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn wide_to_string(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

/// Owns a Win32 `HANDLE` and closes it on drop.
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// RAW handles are only sent/received by the current thread in this module.
pub(crate) struct AlignedBuffer {
    ptr: *mut u8,
    len: usize,
    layout: std::alloc::Layout,
}

impl AlignedBuffer {
    pub(crate) fn new(len: usize, align: usize) -> Result<Self> {
        let layout = std::alloc::Layout::from_size_align(len, align)
            .map_err(|_| Error::Operation("invalid aligned buffer layout".into()))?;
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(Error::Operation(
                "out of memory allocating aligned I/O buffer".into(),
            ));
        }
        Ok(Self { ptr, len, layout })
    }

    fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        unsafe {
            std::alloc::dealloc(self.ptr, self.layout);
        }
    }
}

fn enumerate_volume_paths() -> Result<Vec<String>> {
    let mut buffer = vec![0u16; MAX_VOLUME_PATH_CHARS];
    let search = unsafe { FindFirstVolumeW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if search == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
            return Ok(Vec::new());
        }
        return Err(err.into());
    }

    let mut volumes = Vec::new();
    loop {
        let path = wide_to_string(&buffer);
        if !path.is_empty() {
            volumes.push(path);
        }
        let ok = unsafe { FindNextVolumeW(search, buffer.as_mut_ptr(), buffer.len() as u32) };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
                unsafe {
                    FindVolumeClose(search);
                }
                return Err(err.into());
            }
            break;
        }
    }
    unsafe {
        FindVolumeClose(search);
    }
    Ok(volumes)
}

fn query_volume_extents(path: &str) -> Result<Vec<(u32, i64, i64)>> {
    // FindFirstVolumeW returns paths with a trailing backslash, but
    // CreateFileW fails to open a volume GUID path that ends with one.
    let wide = to_wide(path.trim_end_matches('\\'));
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    let handle = OwnedHandle(handle);

    let mut buffer = vec![0u8; 1024];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle.0,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            null(),
            0,
            buffer.as_mut_ptr() as *mut c_void,
            buffer.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error().into());
    }

    let extents_offset = offset_of!(VOLUME_DISK_EXTENTS, Extents);
    if (returned as usize) < extents_offset {
        return Err(Error::Operation(
            "short response while querying volume disk extents".into(),
        ));
    }
    let count = u32::from_ne_bytes(buffer[0..4].try_into().unwrap()) as usize;
    let needed = extents_offset
        .checked_add(
            count
                .checked_mul(size_of::<DISK_EXTENT>())
                .ok_or_else(|| Error::Operation("volume extent count overflow".into()))?,
        )
        .ok_or_else(|| Error::Operation("volume extent count overflow".into()))?;
    if needed > returned as usize || needed > buffer.len() {
        return Err(Error::Operation(
            "inconsistent volume disk extent response".into(),
        ));
    }

    let mut extents = Vec::with_capacity(count);
    for index in 0..count {
        let offset = extents_offset + index * size_of::<DISK_EXTENT>();
        let extent = unsafe {
            (buffer.as_ptr().add(offset) as *const DISK_EXTENT).read_unaligned()
        };
        extents.push((
            extent.DiskNumber,
            extent.StartingOffset,
            extent.ExtentLength,
        ));
    }
    Ok(extents)
}

/// Lists the volumes that have an extent on the given physical disk.
///
/// Volumes whose extents cannot be queried (for example optical drives) are
/// silently skipped.
pub fn volumes_on_disk(disk_index: u32) -> Result<Vec<VolumeInfo>> {
    let mut result = Vec::new();
    for path in enumerate_volume_paths()? {
        let Ok(extents) = query_volume_extents(&path) else {
            continue;
        };
        for (disk_number, starting_offset, length_bytes) in extents {
            if disk_number == disk_index {
                result.push(VolumeInfo {
                    path: path.clone(),
                    disk_number,
                    starting_offset,
                    length_bytes,
                });
            }
        }
    }
    Ok(result)
}

/// Locks and dismounts every volume on the disk, keeping the volume handles
/// open so the filesystems cannot be remounted while the raw disk is in use.
///
/// Transient locks from antivirus/indexer filters (common right after a volume
/// is formatted, converted or mounted) are retried for a bounded time. The
/// system/boot volume fails immediately because it can never be locked online.
fn lock_and_dismount_volumes(disk_index: u32) -> Result<Vec<OwnedHandle>> {
    let volumes = volumes_on_disk(disk_index)?;
    let mut seen_paths: Vec<String> = Vec::new();
    let mut locked_handles: Vec<OwnedHandle> = Vec::new();
    let system_drive = std::env::var("SystemRoot")
        .ok()
        .and_then(|path| path.chars().next())
        .map(|letter| letter.to_ascii_uppercase());

    for volume in volumes {
        if seen_paths.contains(&volume.path) {
            continue;
        }
        seen_paths.push(volume.path.clone());

        // As in query_volume_extents: open the volume GUID path without the
        // trailing backslash returned by FindFirstVolumeW.
        let wide = to_wide(volume.path.trim_end_matches('\\'));
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            return Err(Error::Operation(format!(
                "cannot open volume {} for exclusive access: {err}",
                volume.path
            )));
        }
        let owned = OwnedHandle(handle);
        let mut returned = 0u32;

        let is_system_volume = system_drive.is_some_and(|system_drive| {
            crate::fs::volume::volume_mount_points(&volume.path)
                .unwrap_or_default()
                .iter()
                .any(|mount| {
                    mount
                        .chars()
                        .next()
                        .is_some_and(|letter| letter.to_ascii_uppercase() == system_drive)
                })
        });
        let retry_deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let locked = unsafe {
                DeviceIoControl(
                    owned.0,
                    FSCTL_LOCK_VOLUME,
                    null(),
                    0,
                    null_mut(),
                    0,
                    &mut returned,
                    null_mut(),
                )
            };
            if locked != 0 {
                break;
            }
            let err = io::Error::last_os_error();
            let retryable = matches!(err.raw_os_error(), Some(5) | Some(32) | Some(33));
            if retryable && !is_system_volume && Instant::now() < retry_deadline {
                std::thread::sleep(Duration::from_millis(400));
                continue;
            }
            return Err(Error::Operation(format!(
                "cannot lock volume {}: {err}. Close programs using it; system or boot volumes must be operated offline.",
                volume.path
            )));
        }

        let flushed = unsafe { FlushFileBuffers(owned.0) };
        if flushed == 0 {
            let err = io::Error::last_os_error();
            return Err(Error::Operation(format!(
                "cannot flush volume {} before dismounting: {err}",
                volume.path
            )));
        }

        let dismounted = unsafe {
            DeviceIoControl(
                owned.0,
                FSCTL_DISMOUNT_VOLUME,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        if dismounted == 0 {
            let err = io::Error::last_os_error();
            return Err(Error::Operation(format!(
                "cannot dismount volume {}: {err}",
                volume.path
            )));
        }

        locked_handles.push(owned);
    }

    Ok(locked_handles)
}

fn query_geometry(handle: HANDLE) -> io::Result<(u64, u32)> {
    let mut buffer = [0u8; 256];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            null(),
            0,
            buffer.as_mut_ptr() as *mut c_void,
            buffer.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if returned < size_of::<DISK_GEOMETRY_EX>() as u32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short disk geometry response",
        ));
    }

    let geometry = unsafe { (buffer.as_ptr() as *const DISK_GEOMETRY_EX).read_unaligned() };
    let sector_size = geometry.Geometry.BytesPerSector;
    let size_bytes = geometry.DiskSize;
    if sector_size < 512 || !sector_size.is_power_of_two() || size_bytes < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected disk geometry: {sector_size} bytes/sector, {size_bytes} bytes"),
        ));
    }
    Ok((size_bytes as u64, sector_size))
}

/// A physical disk opened for read/write raw access.
///
/// Opening locks and dismounts all volumes on the disk first. While the device
/// is alive the volumes remain locked; dropping it closes the disk handle and
/// releases the volumes. Opening the system or boot disk for writing fails
/// because its volumes cannot be locked.
pub struct PhysicalDiskDevice {
    handle: OwnedHandle,
    disk_index: u32,
    sector_size: u32,
    size_bytes: u64,
    writable: bool,
    // Kept alive to prevent the volumes from being remounted mid-operation.
    _volume_locks: Vec<OwnedHandle>,
}

impl PhysicalDiskDevice {
    /// Locks and dismounts all volumes on `disk_index` and opens the raw disk
    /// with `FILE_FLAG_NO_BUFFERING`.
    pub fn open(disk_index: u32) -> Result<Self> {
        let volume_locks = lock_and_dismount_volumes(disk_index)?;

        let path = format!(r"\\.\PhysicalDrive{disk_index}");
        let wide = to_wide(&path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            return Err(Error::Operation(format!(
                "cannot open {path} for writing: {err}. Administrator privileges are required."
            )));
        }
        let handle = OwnedHandle(handle);

        let (size_bytes, sector_size) = query_geometry(handle.0).map_err(|err| {
            Error::Operation(format!("cannot query geometry of {path}: {err}"))
        })?;

        Ok(Self {
            handle,
            disk_index,
            sector_size,
            size_bytes,
            writable: true,
            _volume_locks: volume_locks,
        })
    }

    /// Opens the raw disk for writing without locking or dismounting volumes.
    ///
    /// Only safe for writes to sectors outside every mounted volume (for
    /// example partition table metadata). Callers must not use this for
    /// bulk data writes.
    pub fn open_without_volume_locks(disk_index: u32) -> Result<Self> {
        let path = format!(r"\\.\PhysicalDrive{disk_index}");
        let wide = to_wide(&path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            return Err(Error::Operation(format!(
                "cannot open {path} for writing: {err}. Administrator privileges are required."
            )));
        }
        let handle = OwnedHandle(handle);
        let (size_bytes, sector_size) = query_geometry(handle.0).map_err(|err| {
            Error::Operation(format!("cannot query geometry of {path}: {err}"))
        })?;
        Ok(Self {
            handle,
            disk_index,
            sector_size,
            size_bytes,
            writable: true,
            _volume_locks: Vec::new(),
        })
    }

    /// Opens the raw disk for reading after locking and dismounting all of its
    /// volumes, keeping the volume locks alive while the handle exists.
    ///
    /// Used for consistent raw sector reads (clone/backup) of non-system disks.
    /// System or boot volumes fail because they cannot be locked online.
    pub fn open_read_only_locked(disk_index: u32) -> Result<Self> {
        let volume_locks = lock_and_dismount_volumes(disk_index)?;
        let path = format!(r"\\.\PhysicalDrive{disk_index}");
        let wide = to_wide(&path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            return Err(Error::Operation(format!(
                "cannot open {path} for reading: {err}. Administrator privileges are required."
            )));
        }
        let handle = OwnedHandle(handle);
        let (size_bytes, sector_size) = query_geometry(handle.0).map_err(|err| {
            Error::Operation(format!("cannot query geometry of {path}: {err}"))
        })?;
        Ok(Self {
            handle,
            disk_index,
            sector_size,
            size_bytes,
            writable: false,
            _volume_locks: volume_locks,
        })
    }

    /// Opens the raw disk for reading without locking or dismounting volumes.
    pub fn open_read_only(disk_index: u32) -> Result<Self> {
        let path = format!(r"\\.\PhysicalDrive{disk_index}");
        let wide = to_wide(&path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            return Err(Error::Operation(format!(
                "cannot open {path} for reading: {err}. Administrator privileges are required."
            )));
        }
        let handle = OwnedHandle(handle);

        let (size_bytes, sector_size) = query_geometry(handle.0).map_err(|err| {
            Error::Operation(format!("cannot query geometry of {path}: {err}"))
        })?;

        Ok(Self {
            handle,
            disk_index,
            sector_size,
            size_bytes,
            writable: false,
            _volume_locks: Vec::new(),
        })
    }

    pub fn disk_index(&self) -> u32 {
        self.disk_index
    }

    /// Releases the volume lock handles so the filesystems can be remounted,
    /// while keeping the raw disk handle open.
    pub fn release_volume_locks(&mut self) {
        self._volume_locks.clear();
    }

    /// Resolves the partition number assigned by Windows to the partition that
    /// starts at `offset_bytes`. Windows numbers MBR logical partitions
    /// differently from their on-disk EBR slot (partition table slot numbers are
    /// not the same as the kernel layout numbering), so storage IOCTLs must use
    /// the number reported by `IOCTL_DISK_GET_DRIVE_LAYOUT_EX`.
    pub fn resolve_partition_number(&self, offset_bytes: u64) -> Result<u32> {
        let header_size = std::mem::offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry);
        let entry_size = size_of::<PARTITION_INFORMATION_EX>();
        let mut capacity_entries = 128usize;
        loop {
            let buffer_len = header_size + entry_size * capacity_entries;
            let mut buffer = vec![0u8; buffer_len];
            let mut returned = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    self.handle.0,
                    IOCTL_DISK_GET_DRIVE_LAYOUT_EX,
                    null(),
                    0,
                    buffer.as_mut_ptr() as *mut c_void,
                    buffer.len() as u32,
                    &mut returned,
                    null_mut(),
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(122) && capacity_entries < 1024 {
                    let needed = returned as usize;
                    capacity_entries = if needed > buffer_len {
                        ((needed - header_size).div_ceil(entry_size))
                            .max(capacity_entries * 2)
                    } else {
                        capacity_entries * 2
                    };
                    continue;
                }
                return Err(Error::Operation(format!(
                    "IOCTL_DISK_GET_DRIVE_LAYOUT_EX falló: {err}"
                )));
            }
            if (returned as usize) < header_size {
                return Err(Error::Operation(
                    "respuesta corta de IOCTL_DISK_GET_DRIVE_LAYOUT_EX".into(),
                ));
            }
            let count = u32::from_ne_bytes(buffer[4..8].try_into().unwrap()) as usize;
            if count > capacity_entries
                || (returned as usize) < header_size + count * entry_size
            {
                if capacity_entries < 1024 {
                    capacity_entries = (count.max(1) * 2).max(capacity_entries * 2);
                    continue;
                }
                return Err(Error::Operation(
                    "el layout de Windows supera la cantidad máxima de particiones soportada"
                        .into(),
                ));
            }
            for index in 0..count {
                let offset = header_size + index * entry_size;
                let entry = unsafe {
                    (buffer.as_ptr().add(offset) as *const PARTITION_INFORMATION_EX)
                        .read_unaligned()
                };
                if entry.StartingOffset >= 0 && entry.StartingOffset as u64 == offset_bytes {
                    return Ok(entry.PartitionNumber);
                }
            }
            return Err(Error::Operation(format!(
                "no se encontró en el layout de Windows la partición con offset {offset_bytes}"
            )));
        }
    }

    /// Grows (positive delta) or shrinks (negative delta) a partition in place
    /// through the Windows storage stack. The filesystem must already be
    /// resized appropriately before shrinking the partition.
    pub fn grow_partition(&mut self, partition_number: u32, bytes_to_grow: i64) -> Result<()> {
        if !self.writable {
            return Err(Error::Operation(
                "cannot resize a partition on a read-only disk handle".into(),
            ));
        }
        let input = DISK_GROW_PARTITION {
            PartitionNumber: partition_number,
            BytesToGrow: bytes_to_grow,
        };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.handle.0,
                IOCTL_DISK_GROW_PARTITION,
                &input as *const DISK_GROW_PARTITION as *const c_void,
                size_of::<DISK_GROW_PARTITION>() as u32,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(Error::Operation(format!(
                "IOCTL_DISK_GROW_PARTITION failed for partition {partition_number}: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    /// Asks Windows to invalidate its cached partition table for this disk so
    /// that new or changed partitions are re-enumerated.
    pub fn update_properties(&mut self) -> Result<()> {
        if !self.writable {
            return Err(Error::Operation(
                "cannot update properties on a read-only disk handle".into(),
            ));
        }
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.handle.0,
                IOCTL_DISK_UPDATE_PROPERTIES,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(Error::Operation(format!(
                "IOCTL_DISK_UPDATE_PROPERTIES failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    fn read_handle(&self, offset: u64, buffer: &mut [u8]) -> Result<()> {
        let distance = i64::try_from(offset)
            .map_err(|_| Error::Operation("disk offset exceeds supported range".into()))?;
        let ok = unsafe { SetFilePointerEx(self.handle.0, distance, null_mut(), FILE_BEGIN) };
        if ok == 0 {
            return Err(io::Error::last_os_error().into());
        }

        let mut done = 0usize;
        while done < buffer.len() {
            let remaining = buffer.len() - done;
            let to_read = remaining.min(u32::MAX as usize) as u32;
            let mut read = 0u32;
            let ok = unsafe {
                ReadFile(
                    self.handle.0,
                    buffer[done..].as_mut_ptr(),
                    to_read,
                    &mut read,
                    null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error().into());
            }
            if read == 0 {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected end of disk while reading",
                )));
            }
            done += read as usize;
        }
        Ok(())
    }

    fn write_handle(&self, offset: u64, buffer: &[u8]) -> Result<()> {
        let distance = i64::try_from(offset)
            .map_err(|_| Error::Operation("disk offset exceeds supported range".into()))?;
        let ok = unsafe { SetFilePointerEx(self.handle.0, distance, null_mut(), FILE_BEGIN) };
        if ok == 0 {
            return Err(io::Error::last_os_error().into());
        }

        let mut done = 0usize;
        while done < buffer.len() {
            let remaining = buffer.len() - done;
            let to_write = remaining.min(u32::MAX as usize) as u32;
            let mut written = 0u32;
            let ok = unsafe {
                WriteFile(
                    self.handle.0,
                    buffer[done..].as_ptr(),
                    to_write,
                    &mut written,
                    null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error().into());
            }
            if written == 0 {
                return Err(Error::Operation("disk write made no progress".into()));
            }
            done += written as usize;
        }
        Ok(())
    }
}

impl Drop for PhysicalDiskDevice {
    fn drop(&mut self) {
        if self.writable {
            unsafe {
                FlushFileBuffers(self.handle.0);
            }
        }
    }
}

fn validate_io(sector_size: u32, size_bytes: u64, offset: u64, len: usize) -> Result<()> {
    if !offset.is_multiple_of(sector_size as u64) || !len.is_multiple_of(sector_size as usize) {
        return Err(Error::Operation(format!(
            "unaligned I/O: offset {offset}, length {len}, sector size {sector_size}"
        )));
    }
    let end = offset
        .checked_add(len as u64)
        .ok_or_else(|| Error::Operation("I/O range overflow".into()))?;
    if end > size_bytes {
        return Err(Error::Operation(format!(
            "I/O out of bounds: [{offset}, {end}) exceeds disk size {size_bytes}"
        )));
    }
    Ok(())
}

impl BlockDevice for PhysicalDiskDevice {
    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        validate_io(self.sector_size, self.size_bytes, offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }

        let sector_size = self.sector_size as usize;
        let chunk_size = (IO_CHUNK_BYTES / sector_size).max(1) * sector_size;
        let mut aligned = AlignedBuffer::new(buf.len().min(chunk_size), sector_size)?;
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = (buf.len() - done).min(aligned.len());
            self.read_handle(offset + done as u64, &mut aligned.as_mut_slice()[..chunk])?;
            buf[done..done + chunk].copy_from_slice(&aligned.as_slice()[..chunk]);
            done += chunk;
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::Operation(
                "cannot write to a disk opened read-only".into(),
            ));
        }
        validate_io(self.sector_size, self.size_bytes, offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }

        let sector_size = self.sector_size as usize;
        let chunk_size = (IO_CHUNK_BYTES / sector_size).max(1) * sector_size;
        let mut aligned = AlignedBuffer::new(buf.len().min(chunk_size), sector_size)?;
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = (buf.len() - done).min(aligned.len());
            aligned.as_mut_slice()[..chunk].copy_from_slice(&buf[done..done + chunk]);
            self.write_handle(offset + done as u64, &aligned.as_slice()[..chunk])?;
            done += chunk;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if !self.writable {
            return Ok(());
        }
        let ok = unsafe { FlushFileBuffers(self.handle.0) };
        if ok == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_buffer_is_aligned_and_zeroed() {
        for align in [512usize, 4096] {
            let buffer = AlignedBuffer::new(align * 4, align).unwrap();
            assert_eq!(buffer.as_slice().len(), align * 4);
            assert_eq!(buffer.as_slice().as_ptr() as usize % align, 0);
            assert!(buffer.as_slice().iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn validate_io_enforces_alignment_and_bounds() {
        assert!(validate_io(512, 4096, 0, 512).is_ok());
        assert!(validate_io(512, 4096, 512, 3584).is_ok());
        assert!(validate_io(512, 4096, 1, 512).is_err());
        assert!(validate_io(512, 4096, 0, 100).is_err());
        assert!(validate_io(512, 4096, 4096, 512).is_err());
        assert!(validate_io(4096, 4096, 0, 4096).is_ok());
    }
}
