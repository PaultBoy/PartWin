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
    if is_exfat(boot_sector) {
        return FilesystemKind::ExFat;
    }
    if is_fat(boot_sector) {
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

fn is_exfat(boot_sector: &[u8]) -> bool {
    boot_sector.len() >= 512
        && &boot_sector[3..11] == b"EXFAT   "
        && boot_sector[510..512] == [0x55, 0xAA]
}

fn is_fat(boot_sector: &[u8]) -> bool {
    if boot_sector.len() < 512 || boot_sector[510..512] != [0x55, 0xAA] {
        return false;
    }
    if boot_sector[0] != 0xEB && boot_sector[0] != 0xE9 {
        return false;
    }
    let bytes_per_sector = u16::from_le_bytes([boot_sector[11], boot_sector[12]]);
    if !(512..=4096).contains(&bytes_per_sector) || !bytes_per_sector.is_power_of_two() {
        return false;
    }
    let sectors_per_cluster = boot_sector[13];
    if sectors_per_cluster == 0 || !sectors_per_cluster.is_power_of_two() {
        return false;
    }
    let reserved_sectors = u16::from_le_bytes([boot_sector[14], boot_sector[15]]);
    let fat_count = boot_sector[16];
    if reserved_sectors == 0 || !(1..=2).contains(&fat_count) {
        return false;
    }
    &boot_sector[82..90] == b"FAT32   "
        || &boot_sector[54..62] == b"FAT16   "
        || &boot_sector[54..62] == b"FAT12   "
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_ntfs_fat_exfat_and_raw() {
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
        assert_eq!(detect(&ntfs), FilesystemKind::Ntfs);

        let mut fat32 = [0u8; 512];
        fat32[0] = 0xEB;
        fat32[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        fat32[0x0D] = 8;
        fat32[0x0E..0x10].copy_from_slice(&32u16.to_le_bytes());
        fat32[0x10] = 2;
        fat32[82..90].copy_from_slice(b"FAT32   ");
        fat32[510..512].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(detect(&fat32), FilesystemKind::Fat);

        let mut exfat = [0u8; 512];
        exfat[3..11].copy_from_slice(b"EXFAT   ");
        exfat[510..512].copy_from_slice(&[0x55, 0xAA]);
        assert_eq!(detect(&exfat), FilesystemKind::ExFat);

        assert_eq!(detect(&[0u8; 512]), FilesystemKind::Raw);
    }
}
