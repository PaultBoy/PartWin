use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, GENERIC_READ, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DISK_GEOMETRY_EX, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
};

use crate::error::{Error, Result};
use crate::partition::gpt::{self, GPT_SIGNATURE};
use crate::partition::mbr;
use crate::partition::{GptTable, MbrTable, PartitionTable};

const MAX_PHYSICAL_DRIVES: u32 = 32;

#[derive(Debug, Clone)]
pub struct DiskInfo {
    pub index: u32,
    pub path: String,
    pub size_bytes: u64,
    pub sector_size: u32,
    pub table: PartitionTable,
}

struct RawDisk {
    file: File,
    path: String,
    size_bytes: u64,
    sector_size: u32,
}

fn to_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Opens a physical drive for read-only access. Returns `Ok(None)` if the drive
/// number does not exist.
fn open_physical_drive(index: u32) -> io::Result<Option<RawDisk>> {
    let path = format!(r"\\.\PhysicalDrive{index}");
    let wide = to_wide(&path);

    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            return Ok(None);
        }
        return Err(err);
    }

    let file = unsafe { File::from_raw_handle(handle as _) };
    let (size_bytes, sector_size) = query_geometry(&file)?;

    Ok(Some(RawDisk {
        file,
        path,
        size_bytes,
        sector_size,
    }))
}

fn query_geometry(file: &File) -> io::Result<(u64, u32)> {
    use std::os::windows::io::AsRawHandle;

    let mut buffer = [0u8; 256];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as _,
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
    if returned < std::mem::size_of::<DISK_GEOMETRY_EX>() as u32 {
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

fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let read = file.seek_read(buf, offset)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected end of disk while reading",
            ));
        }
        offset += read as u64;
        buf = &mut buf[read..];
    }
    Ok(())
}

fn read_table(file: &File, sector_size: u32, disk_size: u64) -> Result<PartitionTable> {
    let sector_size_usize = sector_size as usize;

    if disk_size >= sector_size as u64 * 2 {
        let mut header_sector = vec![0u8; sector_size_usize];
        read_exact_at(file, sector_size as u64, &mut header_sector)?;

        if &header_sector[..8] == GPT_SIGNATURE {
            let header = gpt::parse_header(&header_sector)?;
            let array_len = gpt::entry_array_len(&header)?;
            let array_offset = header
                .partition_entry_lba
                .checked_mul(sector_size as u64)
                .ok_or_else(|| Error::InvalidTable("GPT entry array offset overflow".into()))?;
            let array_end = array_offset
                .checked_add(array_len as u64)
                .ok_or_else(|| Error::InvalidTable("GPT entry array size overflow".into()))?;
            if array_end > disk_size {
                return Err(Error::InvalidTable(
                    "GPT entry array extends beyond the end of the disk".into(),
                ));
            }

            let mut array = vec![0u8; array_len];
            read_exact_at(file, array_offset, &mut array)?;
            let partitions = gpt::parse_entries(&header, &array, sector_size)?;

            return Ok(PartitionTable::Gpt(GptTable {
                disk_guid: gpt::format_guid(&header.disk_guid),
                first_usable_lba: header.first_usable_lba,
                last_usable_lba: header.last_usable_lba,
                partitions,
            }));
        }
    }

    if disk_size < sector_size as u64 {
        return Ok(PartitionTable::Unknown);
    }

    let mut mbr_sector = vec![0u8; sector_size_usize];
    read_exact_at(file, 0, &mut mbr_sector)?;
    let Some(raw) = mbr::parse_raw(&mbr_sector) else {
        return Ok(PartitionTable::Unknown);
    };
    let model = crate::partition::table::read_mbr_model(
        raw,
        disk_size / sector_size as u64,
        sector_size,
        |offset, buffer| read_exact_at(file, offset, buffer).map_err(Error::from),
    )?;
    let partitions = crate::partition::table::MbrModel::partitions(&model, sector_size);
    Ok(PartitionTable::Mbr(MbrTable {
        disk_signature: model.raw.disk_signature,
        partitions,
    }))
}

/// Opens every physical drive and reads its partition table.
pub fn enumerate_disks() -> Result<Vec<DiskInfo>> {
    let mut disks = Vec::new();

    for index in 0..MAX_PHYSICAL_DRIVES {
        let Some(raw) = open_physical_drive(index)? else {
            break;
        };
        let table = read_table(&raw.file, raw.sector_size, raw.size_bytes)?;
        disks.push(DiskInfo {
            index,
            path: raw.path,
            size_bytes: raw.size_bytes,
            sector_size: raw.sector_size,
            table,
        });
    }

    Ok(disks)
}
