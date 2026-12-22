pub mod exfat;
pub mod fat;
pub mod ntfs;
pub mod volume;

use crate::block::BlockDevice;
use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesystemKind {
    Ntfs,
    Fat,
    ExFat,
    Raw,
}

impl FilesystemKind {
    pub fn label(self) -> &'static str {
        match self {
            FilesystemKind::Ntfs => "NTFS",
            FilesystemKind::Fat => "FAT",
            FilesystemKind::ExFat => "exFAT",
            FilesystemKind::Raw => "sin sistema de archivos reconocido",
        }
    }
}

/// Detects the filesystem from the first 512 bytes of a partition.
pub fn detect(boot_sector: &[u8]) -> FilesystemKind {
    if boot_sector.len() < 512 {
        return FilesystemKind::Raw;
    }
    if ntfs::parse_boot_sector(boot_sector).is_ok() {
        return FilesystemKind::Ntfs;
    }
    if exfat::parse_boot_sector(boot_sector).is_ok() {
        return FilesystemKind::ExFat;
    }
    if fat::parse_boot_sector(boot_sector).is_ok() {
        return FilesystemKind::Fat;
    }
    FilesystemKind::Raw
}

/// Reads the first 512 bytes at the start of a partition.
pub fn read_partition_boot_sector(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
) -> Result<Vec<u8>> {
    let sector_size = device.sector_size();
    if !partition_offset_bytes.is_multiple_of(sector_size as u64) {
        return Err(Error::Operation(format!(
            "partition offset {partition_offset_bytes} is not aligned to the device sector size {sector_size}"
        )));
    }
    let mut buffer = vec![0u8; sector_size as usize];
    device.read_at(partition_offset_bytes, &mut buffer)?;
    buffer.truncate(512);
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fat32_boot_sector() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        sector[3..11].copy_from_slice(b"MSWIN4.1");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 8;
        sector[0x0E..0x10].copy_from_slice(&32u16.to_le_bytes());
        sector[0x10] = 2;
        sector[0x15] = 0xF8;
        sector[0x20..0x24].copy_from_slice(&1_000_000u32.to_le_bytes());
        sector[0x24..0x28].copy_from_slice(&1000u32.to_le_bytes());
        sector[0x2C..0x30].copy_from_slice(&2u32.to_le_bytes());
        sector[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        sector[0x32..0x34].copy_from_slice(&6u16.to_le_bytes());
        sector[0x52..0x5A].copy_from_slice(b"FAT32   ");
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn exfat_boot_sector() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        sector[3..11].copy_from_slice(b"EXFAT   ");
        let volume_length = 2048u64 + 100_000u64 * 8;
        sector[0x48..0x50].copy_from_slice(&volume_length.to_le_bytes());
        sector[0x50..0x54].copy_from_slice(&24u32.to_le_bytes());
        sector[0x54..0x58].copy_from_slice(&1024u32.to_le_bytes());
        sector[0x58..0x5C].copy_from_slice(&2048u32.to_le_bytes());
        sector[0x5C..0x60].copy_from_slice(&100_000u32.to_le_bytes());
        sector[0x60..0x64].copy_from_slice(&4u32.to_le_bytes());
        sector[0x6C] = 9;
        sector[0x6D] = 3;
        sector[0x6E] = 1;
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn ntfs_boot_sector() -> [u8; 512] {
        let mut ntfs = [0u8; 512];
        ntfs[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        ntfs[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        ntfs[0x0D] = 8;
        ntfs[0x28..0x30].copy_from_slice(&1000u64.to_le_bytes());
        ntfs[0x30..0x38].copy_from_slice(&10u64.to_le_bytes());
        ntfs[0x38..0x40].copy_from_slice(&2u64.to_le_bytes());
        ntfs[0x40] = 0xF6;
        ntfs[0x44] = 1;
        ntfs[510..512].copy_from_slice(&[0x55, 0xAA]);
        ntfs
    }

    #[test]
    fn detects_ntfs_fat_exfat_and_raw() {
        assert_eq!(detect(&ntfs_boot_sector()), FilesystemKind::Ntfs);
        assert_eq!(detect(&fat32_boot_sector()), FilesystemKind::Fat);
        assert_eq!(detect(&exfat_boot_sector()), FilesystemKind::ExFat);
        assert_eq!(detect(&[0u8; 512]), FilesystemKind::Raw);
    }
}
