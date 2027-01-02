use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr::{null, null_mut};

use serde::Deserialize;
use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_BEGIN, FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileSizeEx, OPEN_EXISTING, ReadFile, SetFilePointerEx,
};

use crate::block::BlockDevice;
use crate::error::{Error, Result};
use crate::partition::table::TableModel;
use crate::physical::{AlignedBuffer, PhysicalDiskDevice, to_wide, volumes_on_disk};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SNAPSHOT_ALIGNMENT: u64 = 4096;
const SNAPSHOT_READ_CHUNK: usize = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct SnapshotJson {
    id: String,
    device: String,
    original: String,
}

/// A temporary VSS snapshot of a volume. Dropping it deletes the snapshot.
pub struct VssSnapshot {
    id: String,
    device: String,
    original: String,
    released: bool,
}

impl VssSnapshot {
    /// Creates a client-accessible VSS snapshot of `volume` (for example
    /// `C:\` or a volume GUID path) through WMI `Win32_ShadowCopy`.
    pub fn create(volume: &str) -> Result<Self> {
        let escaped = volume.replace('\'', "''");
        let script = format!(
            "$ErrorActionPreference='Stop'; $r = Invoke-CimMethod -ClassName Win32_ShadowCopy -MethodName Create -Arguments @{{ Volume='{escaped}'; Context='ClientAccessible' }}; if ($r.ReturnValue -ne 0) {{ throw \"Win32_ShadowCopy.Create falló con código $($r.ReturnValue)\" }}; $id = [string]$r.ShadowID; $s = Get-CimInstance Win32_ShadowCopy | Where-Object {{ $_.ID -eq $id }} | Select-Object -First 1; if (-not $s) {{ throw 'no se encontró la instantánea recién creada' }}; [pscustomobject]@{{ id=$s.ID; device=$s.DeviceObject; original=$s.VolumeName }} | ConvertTo-Json -Compress"
        );
        let output = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
            ])
            .arg(&script)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|err| {
                Error::Operation(format!("no se pudo ejecutar PowerShell para crear el snapshot VSS: {err}"))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Err(Error::Operation(format!(
                "no se pudo crear el snapshot VSS de '{volume}': {}{}",
                stderr,
                if stdout.is_empty() {
                    String::new()
                } else {
                    format!(" ({stdout})")
                }
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let json_line = stdout
            .lines()
            .rev()
            .find(|line| line.trim_start().starts_with('{'))
            .ok_or_else(|| {
                Error::Operation(format!(
                    "respuesta inesperada al crear el snapshot VSS: {}",
                    stdout.trim()
                ))
            })?;
        let info: SnapshotJson = serde_json::from_str(json_line.trim()).map_err(|err| {
            Error::Operation(format!("no se pudo interpretar la respuesta del snapshot VSS: {err}"))
        })?;
        Ok(Self {
            id: info.id,
            device: info.device,
            original: info.original,
            released: false,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn device_path(&self) -> &str {
        &self.device
    }

    pub fn original_volume(&self) -> &str {
        &self.original
    }

    fn delete_now(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let _ = Command::new("vssadmin")
            .args([
                "delete",
                "shadows",
                &format!("/shadow={}", self.id),
                "/quiet",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
}

impl Drop for VssSnapshot {
    fn drop(&mut self) {
        self.delete_now();
    }
}

fn open_device_file(path: &str) -> Result<File> {
    let wide = to_wide(path);
    // Buffered reads from a volume shadow-copy device can serve stale cached
    // data for cold blocks while background writes happen; unbuffered reads
    // with an aligned buffer are coherent with the frozen snapshot.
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
        return Err(Error::Operation(format!(
            "no se pudo abrir el dispositivo de snapshot {path}: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn device_file_size(file: &File) -> Option<u64> {
    let mut size = 0i64;
    let ok = unsafe { GetFileSizeEx(file.as_raw_handle() as _, &mut size) };
    if ok != 0 && size >= 0 {
        Some(size as u64)
    } else {
        None
    }
}

/// Reads into `buf` from `offset`, returning the number of bytes actually read.
/// Hitting EOF is not an error: some VSS snapshot devices (notably volumes on
/// VHDs) reject `GetFileSizeEx` and expose fewer readable bytes than the
/// partition size; callers fall back to the original disk for that tail.
///
/// The snapshot handle is opened with `FILE_FLAG_NO_BUFFERING`, so the read is
/// rounded to the alignment/sector granularity, performed into an aligned
/// buffer, and the requested slice is copied back to `buf`.
fn read_file_some(file: &mut File, offset: u64, buf: &mut [u8]) -> Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let align = SNAPSHOT_ALIGNMENT;
    let aligned_start = offset & !(align - 1);
    let delta = usize::try_from(offset - aligned_start)
        .map_err(|_| Error::Operation("offset de snapshot VSS fuera de rango".into()))?;
    let end = offset
        .checked_add(buf.len() as u64)
        .ok_or_else(|| Error::Operation("lectura de snapshot VSS desbordada".into()))?;
    let aligned_end = end
        .checked_add(align - 1)
        .map(|value| value & !(align - 1))
        .ok_or_else(|| Error::Operation("lectura de snapshot VSS desbordada".into()))?;
    let total = usize::try_from(aligned_end - aligned_start)
        .map_err(|_| Error::Operation("lectura de snapshot VSS demasiado grande".into()))?;
    let mut aligned = AlignedBuffer::new(total, align as usize)?;
    let handle = file.as_raw_handle() as _;
    let distance = i64::try_from(aligned_start)
        .map_err(|_| Error::Operation("offset de snapshot VSS fuera de rango".into()))?;
    // Use the synchronous file pointer explicitly: volume shadow-copy device
    // handles do not reliably honor the OVERLAPPED offset used by seek_read.
    let ok = unsafe { SetFilePointerEx(handle, distance, null_mut(), FILE_BEGIN) };
    if ok == 0 {
        return Err(Error::Operation(format!(
            "error posicionando el snapshot VSS: {}",
            io::Error::last_os_error()
        )));
    }
    let mut done = 0usize;
    while done < total {
        let remaining = total - done;
        let want = remaining.min(SNAPSHOT_READ_CHUNK) as u32;
        let ptr = unsafe { aligned.as_mut_slice().as_mut_ptr().add(done) };
        let mut read = 0u32;
        let ok = unsafe { ReadFile(handle, ptr, want, &mut read, null_mut()) };
        if ok == 0 {
            return Err(Error::Operation(format!(
                "error leyendo el snapshot VSS: {}",
                io::Error::last_os_error()
            )));
        }
        if read == 0 {
            break;
        }
        let read = read as usize;
        done += read;
        if read < want as usize {
            // Unbuffered reads crossing the exposed snapshot end return the
            // bytes up to EOF; stop here instead of issuing an unaligned tail.
            break;
        }
    }
    if done <= delta {
        return Ok(0);
    }
    let available = buf.len().min(done - delta);
    buf[..available].copy_from_slice(&aligned.as_slice()[delta..delta + available]);
    Ok(available)
}

/// Block device combining the original disk (for partition table metadata
/// below `base_offset`) with a VSS snapshot (for the partition bytes at and
/// above `base_offset`).
pub struct HybridPartitionDevice<D: BlockDevice> {
    original: D,
    snapshot: File,
    sector_size: u32,
    base_offset: u64,
    partition_size: u64,
    snapshot_size: u64,
    original_size: u64,
}

impl<D: BlockDevice> HybridPartitionDevice<D> {
    pub fn new(
        original: D,
        snapshot: File,
        base_offset: u64,
        partition_size: u64,
    ) -> Result<Self> {
        let sector_size = original.sector_size();
        let original_size = original.size_bytes();
        if !base_offset.is_multiple_of(sector_size as u64)
            || !partition_size.is_multiple_of(sector_size as u64)
        {
            return Err(Error::Operation(
                "la geometría del snapshot VSS no está alineada al sector".into(),
            ));
        }
        let snapshot_size = device_file_size(&snapshot)
            .unwrap_or(partition_size)
            .min(partition_size);
        Ok(Self {
            original,
            snapshot,
            sector_size,
            base_offset,
            partition_size,
            snapshot_size,
            original_size,
        })
    }
}

impl<D: BlockDevice> BlockDevice for HybridPartitionDevice<D> {
    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn size_bytes(&self) -> u64 {
        self.original_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let partition_end = self
            .base_offset
            .checked_add(self.partition_size)
            .ok_or_else(|| Error::Operation("rango de partición VSS desbordado".into()))?;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset
                .checked_add(done as u64)
                .ok_or_else(|| Error::Operation("lectura VSS desbordada".into()))?;
            let snapshot_end = self
                .base_offset
                .checked_add(self.snapshot_size)
                .ok_or_else(|| Error::Operation("rango de snapshot VSS desbordado".into()))?;
            if pos < self.base_offset {
                let len = (self.base_offset - pos).min((buf.len() - done) as u64) as usize;
                self.original.read_at(pos, &mut buf[done..done + len])?;
                done += len;
            } else if pos >= partition_end {
                return Err(Error::Operation(
                    "lectura fuera de la partición en snapshot VSS".into(),
                ));
            } else if pos < snapshot_end {
                let len = (snapshot_end - pos).min((buf.len() - done) as u64) as usize;
                let read = read_file_some(
                    &mut self.snapshot,
                    pos - self.base_offset,
                    &mut buf[done..done + len],
                )?;
                if read == 0 {
                    // The snapshot is shorter than reported; remember the
                    // actual end so the rest of the partition is read from
                    // the original disk.
                    self.snapshot_size = (pos - self.base_offset).min(self.snapshot_size);
                } else {
                    done += read;
                    if read < len {
                        self.snapshot_size = (pos - self.base_offset + read as u64)
                            .min(self.snapshot_size);
                    }
                }
            } else {
                // The snapshot device can be slightly shorter than the
                // partition (for example the trailing backup boot sector);
                // read that tail from the original disk.
                let len = (partition_end - pos).min((buf.len() - done) as u64) as usize;
                self.original.read_at(pos, &mut buf[done..done + len])?;
                done += len;
            }
        }
        Ok(())
    }

    fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> Result<()> {
        Err(Error::Operation(
            "el dispositivo de snapshot VSS es de solo lectura".into(),
        ))
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

struct SnapshotSegment {
    start: u64,
    end: u64,
    snapshot: File,
}

/// Virtual disk view combining snapshotted partition ranges with the original
/// disk for partition tables, gaps and non-snapshotted partitions.
pub struct CompositeDiskDevice<D: BlockDevice> {
    original: D,
    sector_size: u32,
    original_size: u64,
    segments: Vec<SnapshotSegment>,
}

impl<D: BlockDevice> CompositeDiskDevice<D> {
    /// `segments` are `(partition_offset, partition_size, snapshot_file)`.
    pub fn new(
        original: D,
        segments: Vec<(u64, u64, File)>,
    ) -> Result<Self> {
        let sector_size = original.sector_size();
        let original_size = original.size_bytes();
        let mut mapped = Vec::with_capacity(segments.len());
        for (start, partition_size, snapshot) in segments {
            if !start.is_multiple_of(sector_size as u64)
                || !partition_size.is_multiple_of(sector_size as u64)
            {
                return Err(Error::Operation(
                    "la geometría del snapshot VSS de disco no está alineada al sector".into(),
                ));
            }
            let snapshot_size = device_file_size(&snapshot)
                .unwrap_or(partition_size)
                .min(partition_size);
            if snapshot_size == 0 {
                continue;
            }
            let end = start
                .checked_add(snapshot_size)
                .ok_or_else(|| Error::Operation("rango de snapshot VSS desbordado".into()))?;
            mapped.push(SnapshotSegment {
                start,
                end,
                snapshot,
            });
        }
        mapped.sort_by_key(|segment| segment.start);
        for pair in mapped.windows(2) {
            if pair[0].end > pair[1].start {
                return Err(Error::Operation(
                    "los rangos de snapshot VSS se solapan".into(),
                ));
            }
        }
        Ok(Self {
            original,
            sector_size,
            original_size,
            segments: mapped,
        })
    }
}

impl<D: BlockDevice> BlockDevice for CompositeDiskDevice<D> {
    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn size_bytes(&self) -> u64 {
        self.original_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let end_buf = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| Error::Operation("lectura VSS desbordada".into()))?;
        if end_buf > self.original_size {
            return Err(Error::Operation(
                "lectura fuera del disco en snapshot VSS".into(),
            ));
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let segment_index = self
                .segments
                .iter()
                .position(|segment| pos >= segment.start && pos < segment.end);
            if let Some(index) = segment_index {
                let segment = &mut self.segments[index];
                let len = (segment.end - pos).min((buf.len() - done) as u64) as usize;
                let read = read_file_some(
                    &mut segment.snapshot,
                    pos - segment.start,
                    &mut buf[done..done + len],
                )?;
                if read < len {
                    // The snapshot device is shorter than announced; trim the
                    // segment so this tail is read from the original disk.
                    segment.end = pos + read as u64;
                }
                done += read;
            } else {
                let next_start = self
                    .segments
                    .iter()
                    .filter(|segment| segment.start > pos)
                    .map(|segment| segment.start)
                    .min()
                    .unwrap_or(end_buf);
                let len = (next_start.min(end_buf) - pos) as usize;
                if len == 0 {
                    return Err(Error::Operation(
                        "lectura VSS inconsistente".into(),
                    ));
                }
                self.original
                    .read_at(pos, &mut buf[done..done + len])?;
                done += len;
            }
        }
        Ok(())
    }

    fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> Result<()> {
        Err(Error::Operation(
            "el dispositivo de snapshot VSS es de solo lectura".into(),
        ))
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Whole live disk view using VSS snapshots for every partition backed by a
/// mounted drive-letter volume. Non-volume/raw partitions are read from the
/// original disk.
pub struct VssDiskDevice {
    inner: CompositeDiskDevice<PhysicalDiskDevice>,
    _snapshots: Vec<VssSnapshot>,
    pub snapshotted_partitions: Vec<u32>,
    pub raw_partitions: Vec<u32>,
}

impl VssDiskDevice {
    pub fn open(disk_index: u32) -> Result<Self> {
        Self::open_with_filter(disk_index, None)
    }

    fn open_with_filter(disk_index: u32, allowed: Option<&[u32]>) -> Result<Self> {
        let mut original = PhysicalDiskDevice::open_read_only(disk_index)?;
        let sector_size = original.sector_size();
        let table = TableModel::read_from(&mut original)?;
        let partitions = table.partitions(sector_size);
        let volumes = volumes_on_disk(disk_index)?;
        let mut snapshots = Vec::new();
        let mut segments = Vec::new();
        let mut snapshotted_partitions = Vec::new();
        let mut raw_partitions = Vec::new();
        for partition in partitions {
            if let Some(hex) = partition.type_id.strip_prefix("0x")
                && let Ok(kind) = u8::from_str_radix(hex, 16)
                && crate::partition::mbr::is_extended_type(kind)
            {
                continue;
            }
            if allowed.is_some_and(|numbers| !numbers.contains(&partition.number)) {
                raw_partitions.push(partition.number);
                continue;
            }
            let volume = volumes
                .iter()
                .find(|volume| volume.starting_offset == partition.offset_bytes as i64);
            let Some(volume) = volume else {
                raw_partitions.push(partition.number);
                continue;
            };
            let letter = crate::fs::volume::current_drive_letter(&volume.path)?;
            let Some(letter) = letter else {
                raw_partitions.push(partition.number);
                continue;
            };
            let spec = format!("{letter}:\\");
            let snapshot = VssSnapshot::create(&spec).map_err(|err| {
                Error::Operation(format!(
                    "no se pudo crear el snapshot VSS del volumen {letter}: durante el clonado/backup en caliente del disco {disk_index}: {err}. Para disco completo prueba desde WinPE offline"
                ))
            })?;
            let file = open_device_file(snapshot.device_path())?;
            segments.push((partition.offset_bytes, partition.size_bytes, file));
            snapshotted_partitions.push(partition.number);
            snapshots.push(snapshot);
        }
        let inner = CompositeDiskDevice::new(original, segments)?;
        Ok(Self {
            inner,
            _snapshots: snapshots,
            snapshotted_partitions,
            raw_partitions,
        })
    }
}

impl BlockDevice for VssDiskDevice {
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        self.inner.write_at(offset, buf)
    }

    fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }
}

/// Read access to a live physical partition using a VSS snapshot for its
/// data and the original disk for partition table metadata.
pub struct VssPartitionDevice {
    inner: HybridPartitionDevice<PhysicalDiskDevice>,
    _snapshot: VssSnapshot,
}

impl VssPartitionDevice {
    pub fn open(disk_index: u32, partition_offset: u64, partition_size: u64) -> Result<Self> {
        let volume_spec = volume_spec_for_offset(disk_index, partition_offset)?;
        let snapshot = VssSnapshot::create(&volume_spec)?;
        let file = open_device_file(snapshot.device_path())?;
        let original = PhysicalDiskDevice::open_read_only(disk_index)?;
        let inner = HybridPartitionDevice::new(original, file, partition_offset, partition_size)?;
        Ok(Self {
            inner,
            _snapshot: snapshot,
        })
    }
}

impl BlockDevice for VssPartitionDevice {
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        self.inner.write_at(offset, buf)
    }

    fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }
}

fn volume_spec_for_offset(disk_index: u32, offset: u64) -> Result<String> {
    let volume = volumes_on_disk(disk_index)?
        .into_iter()
        .find(|volume| volume.starting_offset == offset as i64)
        .ok_or_else(|| {
            Error::Operation(format!(
                "no se encontró un volumen montado en el offset {offset} del disco {disk_index} para crear el snapshot VSS"
            ))
        })?;
    if let Some(letter) = crate::fs::volume::current_drive_letter(&volume.path)? {
        Ok(format!("{letter}:\\"))
    } else {
        Ok(volume.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::ImageDevice;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("partwin-vss-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!(
            "{name}-{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn hybrid_device_maps_table_to_disk_and_partition_to_snapshot() {
        let disk_path = temp_path("disk");
        let snapshot_path = temp_path("snapshot");
        let mut disk = ImageDevice::create(&disk_path, 4 * 1024 * 1024, 512).unwrap();
        let table_data = vec![0x11u8; 512];
        disk.write_at(0, &table_data).unwrap();
        disk.write_at(1024 * 1024 - 512, &table_data).unwrap();
        let mut snapshot_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&snapshot_path)
            .unwrap();
        let partition_data = vec![0x22u8; 1024 * 1024];
        snapshot_file.write_all(&partition_data).unwrap();
        snapshot_file.flush().unwrap();
        drop(snapshot_file);
        let snapshot = File::open(&snapshot_path).unwrap();
        let base = 1024 * 1024u64;
        let mut hybrid =
            HybridPartitionDevice::new(disk, snapshot, base, partition_data.len() as u64).unwrap();
        let mut sector = vec![0u8; 512];
        hybrid.read_at(0, &mut sector).unwrap();
        assert!(sector.iter().all(|&byte| byte == 0x11));
        hybrid.read_at(base + 4096, &mut sector).unwrap();
        assert!(sector.iter().all(|&byte| byte == 0x22));
        // Spanning the boundary reads from both sources.
        let mut spanning = vec![0u8; 1024];
        hybrid.read_at(base - 512, &mut spanning).unwrap();
        assert!(spanning[..512].iter().all(|&byte| byte == 0x11));
        assert!(spanning[512..].iter().all(|&byte| byte == 0x22));
        assert!(hybrid.write_at(0, &sector).is_err());
        assert!(hybrid.read_at(base + partition_data.len() as u64, &mut sector).is_err());
        let _ = std::fs::remove_file(&disk_path);
        let _ = std::fs::remove_file(&snapshot_path);
    }

    #[test]
    fn hybrid_tail_beyond_snapshot_reads_from_original_disk() {
        let disk_path = temp_path("tail-disk");
        let snapshot_path = temp_path("tail-snapshot");
        let mut disk = ImageDevice::create(&disk_path, 4 * 1024 * 1024, 512).unwrap();
        let base = 1024 * 1024u64;
        let partition_size = 1024 * 1024u64;
        let original_data = vec![0x33u8; partition_size as usize];
        disk.write_at(base, &original_data).unwrap();
        let snapshot_size = 512 * 1024usize;
        let mut snapshot_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&snapshot_path)
            .unwrap();
        snapshot_file.write_all(&vec![0x22u8; snapshot_size]).unwrap();
        snapshot_file.flush().unwrap();
        drop(snapshot_file);
        let snapshot = File::open(&snapshot_path).unwrap();
        let mut hybrid =
            HybridPartitionDevice::new(disk, snapshot, base, partition_size).unwrap();
        let mut sector = vec![0u8; 512];
        hybrid.read_at(base + 4096, &mut sector).unwrap();
        assert!(sector.iter().all(|&byte| byte == 0x22));
        hybrid.read_at(base + snapshot_size as u64 + 4096, &mut sector).unwrap();
        assert!(sector.iter().all(|&byte| byte == 0x33));
        let _ = std::fs::remove_file(&disk_path);
        let _ = std::fs::remove_file(&snapshot_path);
    }

    #[test]
    fn snapshot_reader_handles_unaligned_offsets_and_eof() {
        let path = temp_path("aligned-read");
        let data: Vec<u8> = (0..8192).map(|index| (index * 7 % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let mut file = open_device_file(&path.to_string_lossy()).unwrap();
        let mut slice = vec![0u8; 100];
        assert_eq!(read_file_some(&mut file, 123, &mut slice).unwrap(), 100);
        assert_eq!(slice, data[123..223]);
        let mut tail = vec![0u8; 512];
        assert_eq!(read_file_some(&mut file, 8100, &mut tail).unwrap(), 92);
        assert_eq!(&tail[..92], &data[8100..8192]);
        let mut beyond = vec![0u8; 512];
        assert_eq!(read_file_some(&mut file, 10000, &mut beyond).unwrap(), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn composite_disk_maps_snapshot_segments_and_original_gaps() {
        let disk_path = temp_path("composite-disk");
        let snapshot_path = temp_path("composite-snapshot");
        let mut disk = ImageDevice::create(&disk_path, 4 * 1024 * 1024, 512).unwrap();
        let table_data = vec![0x11u8; 512];
        disk.write_at(0, &table_data).unwrap();
        let partition_original = vec![0x44u8; 1024 * 1024];
        disk.write_at(2 * 1024 * 1024, &partition_original).unwrap();
        let mut snapshot_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&snapshot_path)
            .unwrap();
        snapshot_file.write_all(&vec![0x22u8; 1024 * 1024]).unwrap();
        snapshot_file.flush().unwrap();
        drop(snapshot_file);
        let snapshot = File::open(&snapshot_path).unwrap();
        let mut composite = CompositeDiskDevice::new(
            disk,
            vec![(1024 * 1024u64, 1024 * 1024u64, snapshot)],
        )
        .unwrap();
        let mut sector = vec![0u8; 512];
        composite.read_at(0, &mut sector).unwrap();
        assert!(sector.iter().all(|&byte| byte == 0x11));
        composite.read_at(1024 * 1024, &mut sector).unwrap();
        assert!(sector.iter().all(|&byte| byte == 0x22));
        composite.read_at(2 * 1024 * 1024, &mut sector).unwrap();
        assert!(sector.iter().all(|&byte| byte == 0x44));
        let _ = std::fs::remove_file(&disk_path);
        let _ = std::fs::remove_file(&snapshot_path);
    }

    #[test]
    #[ignore = "requiere administrador y crea una instantánea VSS temporal en C:"]
    fn vss_disk_device_reads_live_system_partition() {
        let mut found = None;
        for disk in 0..16u32 {
            let Ok(volumes) = volumes_on_disk(disk) else {
                continue;
            };
            for volume in volumes {
                if crate::fs::volume::current_drive_letter(&volume.path)
                    .ok()
                    .flatten()
                    == Some('C')
                {
                    found = Some((disk, volume.starting_offset as u64));
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        let (disk_index, offset) = found.expect("no se encontró el volumen C:");
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index).unwrap();
        let sector_size = reader.sector_size();
        let table = TableModel::read_from(&mut reader).unwrap();
        let partition = table
            .partitions(sector_size)
            .into_iter()
            .find(|partition| partition.offset_bytes == offset)
            .expect("no se encontró la partición de C:");
        drop(reader);
        let mut device = VssDiskDevice::open_with_filter(disk_index, Some(&[partition.number])).unwrap();
        assert!(device.snapshotted_partitions.contains(&partition.number));
        let mut boot = vec![0u8; 512];
        device.read_at(offset, &mut boot).unwrap();
        assert_eq!(&boot[3..7], b"NTFS");
        assert_eq!(&boot[510..512], &[0x55, 0xAA]);
        let mut table_sector = vec![0u8; 512];
        device.read_at(0, &mut table_sector).unwrap();
        assert_ne!(&table_sector[510..512], &[0, 0]);
    }

    #[test]
    #[ignore = "requiere administrador y crea una instantánea VSS temporal en C:"]
    fn vss_live_snapshot_reads_system_volume_boot_sector() {
        let snapshot = VssSnapshot::create("C:\\").unwrap();
        assert!(snapshot.device_path().contains("HarddiskVolumeShadowCopy"));
        let mut file = open_device_file(snapshot.device_path()).unwrap();
        let mut boot = vec![0u8; 512];
        assert_eq!(read_file_some(&mut file, 0, &mut boot).unwrap(), 512);
        assert_eq!(&boot[510..512], &[0x55, 0xAA]);
        assert_eq!(&boot[3..7], b"NTFS");
        // Reading another offset and then offset 0 again must return the same
        // bytes on volume shadow-copy device handles.
        let mut other = vec![0u8; 512];
        assert_eq!(read_file_some(&mut file, 4096, &mut other).unwrap(), 512);
        let mut boot_again = vec![0u8; 512];
        assert_eq!(read_file_some(&mut file, 0, &mut boot_again).unwrap(), 512);
        assert_eq!(boot, boot_again);
        let id = snapshot.id().to_string();
        assert!(!id.is_empty());
        drop(snapshot);
    }
}
