use crate::error::{Error, Result};

pub const FAT32_BACKUP_BOOT_SECTOR_OFFSET: usize = 0x32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatType {
    Fat12,
    Fat16,
    Fat32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FatBootSector {
    pub fat_type: FatType,
    pub bytes_per_sector: u16,
    pub sectors_per_cluster: u8,
    pub reserved_sectors: u16,
    pub num_fats: u8,
    pub root_entry_count: u16,
    pub total_sectors_16: u16,
    pub media: u8,
    pub fat_size_16: u16,
    pub hidden_sectors: u32,
    pub total_sectors_32: u32,
    pub fat_size_32: u32,
    pub root_cluster: u32,
    pub fsinfo_sector: u16,
    pub backup_boot_sector: u16,
    pub volume_id: u32,
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

impl FatBootSector {
    pub fn total_sectors(&self) -> u64 {
        if self.total_sectors_16 != 0 {
            self.total_sectors_16 as u64
        } else {
            self.total_sectors_32 as u64
        }
    }

    pub fn fat_size_sectors(&self) -> u32 {
        if self.fat_type == FatType::Fat32 {
            self.fat_size_32
        } else {
            self.fat_size_16 as u32
        }
    }

    pub fn root_dir_sectors(&self) -> u32 {
        (self.root_entry_count as u32 * 32).div_ceil(self.bytes_per_sector as u32)
    }

    pub fn data_start_sector(&self) -> u64 {
        self.reserved_sectors as u64
            + self.num_fats as u64 * self.fat_size_sectors() as u64
            + self.root_dir_sectors() as u64
    }

    pub fn cluster_count_for_total(&self, total_sectors: u64) -> Option<u32> {
        let data_start = self.data_start_sector();
        if total_sectors <= data_start {
            return None;
        }
        let count = (total_sectors - data_start) / self.sectors_per_cluster as u64;
        u32::try_from(count).ok()
    }

    pub fn cluster_count(&self) -> Option<u32> {
        self.cluster_count_for_total(self.total_sectors())
    }

    pub fn cluster_size_bytes(&self) -> u32 {
        self.bytes_per_sector as u32 * self.sectors_per_cluster as u32
    }

    pub fn max_cluster(&self) -> Option<u32> {
        self.cluster_count().map(|count| count + 1)
    }

    pub fn fat_entry_size(&self) -> Option<u8> {
        match self.fat_type {
            FatType::Fat12 => None, // 12-bit entries are packed, not fixed-size
            FatType::Fat16 => Some(2),
            FatType::Fat32 => Some(4),
        }
    }

    /// Maximum number of FAT entries that fit in the existing FAT sectors.
    pub fn fat_capacity_entries(&self) -> u64 {
        let bytes = self.fat_size_sectors() as u64 * self.bytes_per_sector as u64;
        match self.fat_type {
            FatType::Fat12 => bytes * 2 / 3,
            FatType::Fat16 => bytes / 2,
            FatType::Fat32 => bytes / 4,
        }
    }

    /// Byte offset of a cluster's FAT entry relative to the start of the FAT.
    pub fn fat_entry_byte_offset(&self, cluster: u32) -> Option<u64> {
        let index = cluster as u64;
        match self.fat_type {
            FatType::Fat12 => Some(index + index / 2),
            FatType::Fat16 => index.checked_mul(2),
            FatType::Fat32 => index.checked_mul(4),
        }
    }

    /// Returns whether a cluster count keeps the same FAT type, as Windows
    /// derives FAT12/FAT16/FAT32 from the cluster count.
    pub fn matches_fat_type(&self, cluster_count: u32) -> bool {
        fat_type_for_cluster_count(cluster_count) == self.fat_type
    }

    pub fn backup_boot_sector_sector(&self) -> Option<u64> {
        if self.fat_type != FatType::Fat32 {
            return None;
        }
        if self.backup_boot_sector == 0 || self.backup_boot_sector == 0xFFFF {
            return None;
        }
        if self.backup_boot_sector >= self.reserved_sectors {
            return None;
        }
        Some(self.backup_boot_sector as u64)
    }
}

/// Parses and validates a FAT12/FAT16/FAT32 boot sector.
pub fn parse_boot_sector(sector: &[u8]) -> Result<FatBootSector> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("FAT boot sector is too small".into()));
    }
    if sector[0] != 0xEB && sector[0] != 0xE9 {
        return Err(Error::InvalidTable(
            "missing FAT boot jump instruction".into(),
        ));
    }
    if sector[510..512] != [0x55, 0xAA] {
        return Err(Error::InvalidTable(
            "missing FAT boot sector signature".into(),
        ));
    }
    if &sector[3..11] == b"EXFAT   " || &sector[3..11] == b"NTFS    " {
        return Err(Error::InvalidTable("not a FAT boot sector".into()));
    }

    let bytes_per_sector = read_u16(sector, 0x0B);
    if !(512..=4096).contains(&bytes_per_sector) || !bytes_per_sector.is_power_of_two() {
        return Err(Error::InvalidTable(format!(
            "invalid FAT bytes per sector {bytes_per_sector}"
        )));
    }
    let sectors_per_cluster = sector[0x0D];
    if sectors_per_cluster == 0
        || !sectors_per_cluster.is_power_of_two()
        || sectors_per_cluster > 128
    {
        return Err(Error::InvalidTable(format!(
            "invalid FAT sectors per cluster {sectors_per_cluster}"
        )));
    }
    let reserved_sectors = read_u16(sector, 0x0E);
    let num_fats = sector[0x10];
    let root_entry_count = read_u16(sector, 0x11);
    let total_sectors_16 = read_u16(sector, 0x13);
    let media = sector[0x15];
    let fat_size_16 = read_u16(sector, 0x16);
    let hidden_sectors = read_u32(sector, 0x1C);
    let total_sectors_32 = read_u32(sector, 0x20);

    if reserved_sectors == 0 || !(1..=2).contains(&num_fats) {
        return Err(Error::InvalidTable(
            "invalid FAT reserved sector count or FAT count".into(),
        ));
    }
    if media != 0xF0 && media < 0xF8 {
        return Err(Error::InvalidTable(format!(
            "invalid FAT media descriptor {media:#04x}"
        )));
    }
    if total_sectors_16 != 0 && total_sectors_32 != 0 {
        return Err(Error::InvalidTable(
            "FAT boot sector has both total sector fields set".into(),
        ));
    }
    if total_sectors_16 == 0 && total_sectors_32 == 0 {
        return Err(Error::InvalidTable(
            "FAT boot sector has no total sector count".into(),
        ));
    }

    let (fat_size_32, root_cluster, fsinfo_sector, backup_boot_sector, volume_id, initial_fat_type) =
        if fat_size_16 == 0 && root_entry_count == 0 {
            let fat_size_32 = read_u32(sector, 0x24);
            let root_cluster = read_u32(sector, 0x2C);
            let fsinfo_sector = read_u16(sector, 0x30);
            let backup_boot_sector = read_u16(sector, FAT32_BACKUP_BOOT_SECTOR_OFFSET);
            let volume_id = read_u32(sector, 0x43);
            if fat_size_32 == 0 {
                return Err(Error::InvalidTable("invalid FAT32 FAT size".into()));
            }
            if &sector[0x52..0x5A] != b"FAT32   " {
                return Err(Error::InvalidTable(
                    "FAT32 filesystem type label is missing".into(),
                ));
            }
            (
                fat_size_32,
                root_cluster,
                fsinfo_sector,
                backup_boot_sector,
                volume_id,
                FatType::Fat32,
            )
        } else {
            if fat_size_16 == 0 {
                return Err(Error::InvalidTable("invalid FAT12/16 FAT size".into()));
            }
            let volume_id = read_u32(sector, 0x27);
            let label = &sector[0x36..0x3E];
            if label != b"FAT12   " && label != b"FAT16   " {
                return Err(Error::InvalidTable(
                    "FAT12/16 filesystem type label is missing".into(),
                ));
            }
            (0, 0, 0, 0, volume_id, FatType::Fat16) // refined after computing cluster count
        };

    let mut parsed = FatBootSector {
        fat_type: initial_fat_type,
        bytes_per_sector,
        sectors_per_cluster,
        reserved_sectors,
        num_fats,
        root_entry_count,
        total_sectors_16,
        media,
        fat_size_16,
        hidden_sectors,
        total_sectors_32,
        fat_size_32,
        root_cluster,
        fsinfo_sector,
        backup_boot_sector,
        volume_id,
    };

    let cluster_count = parsed
        .cluster_count()
        .ok_or_else(|| Error::InvalidTable("FAT data region is empty or inverted".into()))?;
    if parsed.fat_type != FatType::Fat32 {
        parsed.fat_type = if cluster_count < 4085 {
            FatType::Fat12
        } else if cluster_count < 65525 {
            FatType::Fat16
        } else {
            return Err(Error::InvalidTable(
                "FAT sizes imply FAT32 but FAT32 fields are missing".into(),
            ));
        };
        let label = &sector[0x36..0x3E];
        let label_matches = (parsed.fat_type == FatType::Fat12 && label == b"FAT12   ")
            || (parsed.fat_type == FatType::Fat16 && label == b"FAT16   ");
        if !label_matches {
            return Err(Error::InvalidTable(
                "FAT type label does not match the computed cluster count".into(),
            ));
        }
    } else {
        if cluster_count < 65525 {
            return Err(Error::InvalidTable(
                "FAT32 boot sector has too few clusters".into(),
            ));
        }
        if root_cluster < 2 || root_cluster > cluster_count + 1 {
            return Err(Error::InvalidTable(
                "FAT32 root cluster is outside the data region".into(),
            ));
        }
        if fsinfo_sector != 0 && fsinfo_sector != 0xFFFF && fsinfo_sector >= reserved_sectors {
            return Err(Error::InvalidTable(
                "FAT32 FSInfo sector is outside the reserved region".into(),
            ));
        }
        if backup_boot_sector != 0
            && backup_boot_sector != 0xFFFF
            && backup_boot_sector >= reserved_sectors
        {
            return Err(Error::InvalidTable(
                "FAT32 backup boot sector is outside the reserved region".into(),
            ));
        }
    }

    Ok(parsed)
}

pub fn is_fat_boot_sector(sector: &[u8]) -> bool {
    parse_boot_sector(sector).is_ok()
}

/// Returns the FAT type Windows derives from a cluster count.
pub fn fat_type_for_cluster_count(cluster_count: u32) -> FatType {
    if cluster_count < 4085 {
        FatType::Fat12
    } else if cluster_count < 65525 {
        FatType::Fat16
    } else {
        FatType::Fat32
    }
}

pub fn set_hidden_sectors(sector: &mut [u8], hidden_sectors: u32) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("FAT boot sector is too small".into()));
    }
    sector[0x1C..0x20].copy_from_slice(&hidden_sectors.to_le_bytes());
    Ok(())
}

pub fn set_total_sectors(sector: &mut [u8], new_total_sectors: u64) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("FAT boot sector is too small".into()));
    }
    let boot = parse_boot_sector(sector)?;
    match boot.fat_type {
        FatType::Fat32 => {
            let total = u32::try_from(new_total_sectors)
                .map_err(|_| Error::Operation("FAT32 volume is too large".into()))?;
            sector[0x20..0x24].copy_from_slice(&total.to_le_bytes());
        }
        FatType::Fat16 | FatType::Fat12 => {
            if boot.total_sectors_16 != 0 {
                if let Ok(total) = u16::try_from(new_total_sectors) {
                    sector[0x13..0x15].copy_from_slice(&total.to_le_bytes());
                } else {
                    let total = u32::try_from(new_total_sectors)
                        .map_err(|_| Error::Operation("FAT volume is too large".into()))?;
                    sector[0x13..0x15].fill(0);
                    sector[0x20..0x24].copy_from_slice(&total.to_le_bytes());
                }
            } else {
                let total = u32::try_from(new_total_sectors)
                    .map_err(|_| Error::Operation("FAT volume is too large".into()))?;
                sector[0x20..0x24].copy_from_slice(&total.to_le_bytes());
            }
        }
    }
    Ok(())
}

/// Updates the FAT size field in a FAT12/16/32 boot sector (primary or backup).
pub fn set_fat_size(sector: &mut [u8], new_fat_size_sectors: u32) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("FAT boot sector is too small".into()));
    }
    let boot = parse_boot_sector(sector)?;
    match boot.fat_type {
        FatType::Fat32 => {
            sector[0x24..0x28].copy_from_slice(&new_fat_size_sectors.to_le_bytes());
        }
        FatType::Fat16 | FatType::Fat12 => {
            let size = u16::try_from(new_fat_size_sectors)
                .map_err(|_| Error::Operation("FAT12/16 FAT is too large".into()))?;
            sector[0x16..0x18].copy_from_slice(&size.to_le_bytes());
        }
    }
    Ok(())
}

/// Checks whether a FAT32 backup boot sector describes the same volume as the
/// primary boot sector.
pub fn same_volume(primary: &FatBootSector, backup: &FatBootSector) -> bool {
    primary.fat_type == backup.fat_type
        && primary.bytes_per_sector == backup.bytes_per_sector
        && primary.sectors_per_cluster == backup.sectors_per_cluster
        && primary.reserved_sectors == backup.reserved_sectors
        && primary.num_fats == backup.num_fats
        && primary.fat_size_sectors() == backup.fat_size_sectors()
        && primary.total_sectors() == backup.total_sectors()
        && primary.volume_id == backup.volume_id
        && primary.root_cluster == backup.root_cluster
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FatFsInfo {
    pub free_count: u32,
    pub next_free: u32,
}

pub fn parse_fsinfo(sector: &[u8]) -> Option<FatFsInfo> {
    if sector.len() < 512 {
        return None;
    }
    if read_u32(sector, 0) != 0x4161_5252
        || read_u32(sector, 484) != 0x6141_7272
        || read_u32(sector, 508) != 0xAA55_0000
    {
        return None;
    }
    Some(FatFsInfo {
        free_count: read_u32(sector, 488),
        next_free: read_u32(sector, 492),
    })
}

/// Updates a FAT32 FSInfo sector after shrinking the volume by
/// `removed_clusters` free clusters.
pub fn update_fsinfo_after_shrink(
    sector: &mut [u8],
    removed_clusters: u32,
    new_max_cluster: u32,
) -> Result<()> {
    let info = parse_fsinfo(sector)
        .ok_or_else(|| Error::InvalidTable("invalid FAT32 FSInfo sector".into()))?;
    if info.free_count != 0xFFFF_FFFF {
        let new_free = info
            .free_count
            .checked_sub(removed_clusters)
            .ok_or_else(|| {
                Error::Operation(
                    "FAT32 free cluster count is smaller than the number of removed clusters"
                        .into(),
                )
            })?;
        sector[488..492].copy_from_slice(&new_free.to_le_bytes());
    }
    if info.next_free != 0xFFFF_FFFF && (info.next_free < 2 || info.next_free > new_max_cluster) {
        sector[492..496].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    }
    Ok(())
}

/// Updates a FAT32 FSInfo sector after growing the volume by
/// `added_clusters` free clusters.
pub fn update_fsinfo_after_grow(sector: &mut [u8], added_clusters: u32) -> Result<()> {
    let info = parse_fsinfo(sector)
        .ok_or_else(|| Error::InvalidTable("invalid FAT32 FSInfo sector".into()))?;
    if info.free_count != 0xFFFF_FFFF {
        let new_free = info.free_count.saturating_add(added_clusters);
        sector[488..492].copy_from_slice(&new_free.to_le_bytes());
    }
    Ok(())
}

/// Sets the exact free cluster count in a FAT32 FSInfo sector. Used after a
/// relocation/shrink where the previous hint may be stale.
pub fn set_fsinfo_free_count(sector: &mut [u8], free_count: u32) -> Result<()> {
    if parse_fsinfo(sector).is_none() {
        return Err(Error::InvalidTable("invalid FAT32 FSInfo sector".into()));
    }
    sector[488..492].copy_from_slice(&free_count.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_fat32() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        sector[3..11].copy_from_slice(b"MSWIN4.1");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 8;
        sector[0x0E..0x10].copy_from_slice(&32u16.to_le_bytes());
        sector[0x10] = 2;
        sector[0x11..0x13].copy_from_slice(&0u16.to_le_bytes());
        sector[0x13..0x15].copy_from_slice(&0u16.to_le_bytes());
        sector[0x15] = 0xF8;
        sector[0x16..0x18].copy_from_slice(&0u16.to_le_bytes());
        sector[0x1C..0x20].copy_from_slice(&2048u32.to_le_bytes());
        sector[0x20..0x24].copy_from_slice(&1_000_000u32.to_le_bytes());
        sector[0x24..0x28].copy_from_slice(&1000u32.to_le_bytes());
        sector[0x2C..0x30].copy_from_slice(&2u32.to_le_bytes());
        sector[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        sector[0x32..0x34].copy_from_slice(&6u16.to_le_bytes());
        sector[0x43..0x47].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        sector[0x52..0x5A].copy_from_slice(b"FAT32   ");
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn synthetic_fat16() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
        sector[3..11].copy_from_slice(b"MSDOS5.0");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 4;
        sector[0x0E..0x10].copy_from_slice(&1u16.to_le_bytes());
        sector[0x10] = 2;
        sector[0x11..0x13].copy_from_slice(&512u16.to_le_bytes());
        sector[0x13..0x15].copy_from_slice(&40_000u16.to_le_bytes());
        sector[0x15] = 0xF8;
        sector[0x16..0x18].copy_from_slice(&80u16.to_le_bytes());
        sector[0x1C..0x20].copy_from_slice(&2048u32.to_le_bytes());
        sector[0x27..0x2B].copy_from_slice(&0x89AB_CDEFu32.to_le_bytes());
        sector[0x36..0x3E].copy_from_slice(b"FAT16   ");
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    #[test]
    fn parses_fat32_and_patches_fields() {
        let mut sector = synthetic_fat32();
        let boot = parse_boot_sector(&sector).unwrap();
        assert_eq!(boot.fat_type, FatType::Fat32);
        assert_eq!(boot.bytes_per_sector, 512);
        assert_eq!(boot.total_sectors(), 1_000_000);
        assert_eq!(boot.data_start_sector(), 32 + 2 * 1000);
        assert_eq!(boot.cluster_count(), Some((1_000_000 - 2032) / 8));
        assert_eq!(boot.backup_boot_sector_sector(), Some(6));
        assert_eq!(boot.fat_entry_size(), Some(4));

        set_hidden_sectors(&mut sector, 4096).unwrap();
        set_total_sectors(&mut sector, 900_000).unwrap();
        let patched = parse_boot_sector(&sector).unwrap();
        assert_eq!(patched.hidden_sectors, 4096);
        assert_eq!(patched.total_sectors(), 900_000);
    }

    #[test]
    fn parses_fat16() {
        let mut sector = synthetic_fat16();
        let boot = parse_boot_sector(&sector).unwrap();
        assert_eq!(boot.fat_type, FatType::Fat16);
        assert_eq!(boot.total_sectors(), 40_000);
        assert_eq!(boot.fat_entry_size(), Some(2));
        set_total_sectors(&mut sector, 30_000).unwrap();
        assert_eq!(parse_boot_sector(&sector).unwrap().total_sectors(), 30_000);
    }

    #[test]
    fn switches_fat16_total_to_32bit_and_updates_fat_size() {
        let mut sector = synthetic_fat16();
        set_total_sectors(&mut sector, 70_000).unwrap();
        let boot = parse_boot_sector(&sector).unwrap();
        assert_eq!(boot.total_sectors_16, 0);
        assert_eq!(boot.total_sectors(), 70_000);
        set_fat_size(&mut sector, 200).unwrap();
        assert_eq!(parse_boot_sector(&sector).unwrap().fat_size_sectors(), 200);

        let mut fat32 = synthetic_fat32();
        set_fat_size(&mut fat32, 1234).unwrap();
        assert_eq!(parse_boot_sector(&fat32).unwrap().fat_size_sectors(), 1234);
    }

    #[test]
    fn rejects_corrupt_fat_boot_sectors() {
        let mut sector = synthetic_fat32();
        sector[510] = 0;
        assert!(parse_boot_sector(&sector).is_err());

        let mut sector = synthetic_fat32();
        sector[0x52..0x5A].copy_from_slice(b"FAT16   ");
        assert!(parse_boot_sector(&sector).is_err());

        let mut sector = synthetic_fat16();
        sector[0x13..0x15].copy_from_slice(&0u16.to_le_bytes());
        sector[0x20..0x24].copy_from_slice(&40_000u32.to_le_bytes());
        let boot = parse_boot_sector(&sector).unwrap();
        assert_eq!(boot.total_sectors(), 40_000);
    }

    #[test]
    fn updates_fsinfo_free_count() {
        let mut sector = vec![0u8; 512];
        sector[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
        sector[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
        sector[488..492].copy_from_slice(&100u32.to_le_bytes());
        sector[492..496].copy_from_slice(&500u32.to_le_bytes());
        sector[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
        let info = parse_fsinfo(&sector).unwrap();
        assert_eq!(info.free_count, 100);
        update_fsinfo_after_shrink(&mut sector, 20, 1000).unwrap();
        let info = parse_fsinfo(&sector).unwrap();
        assert_eq!(info.free_count, 80);
        assert_eq!(info.next_free, 500);

        update_fsinfo_after_shrink(&mut sector, 10, 100).unwrap();
        let info = parse_fsinfo(&sector).unwrap();
        assert_eq!(info.free_count, 70);
        assert_eq!(info.next_free, 0xFFFF_FFFF);
        assert!(update_fsinfo_after_shrink(&mut sector, 1000, 1000).is_err());
    }

    fn synthetic_fat12() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
        sector[3..11].copy_from_slice(b"MSDOS5.0");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 1;
        sector[0x0E..0x10].copy_from_slice(&1u16.to_le_bytes());
        sector[0x10] = 2;
        sector[0x11..0x13].copy_from_slice(&224u16.to_le_bytes());
        sector[0x13..0x15].copy_from_slice(&2880u16.to_le_bytes());
        sector[0x15] = 0xF8;
        sector[0x16..0x18].copy_from_slice(&9u16.to_le_bytes());
        sector[0x18..0x1A].copy_from_slice(&18u16.to_le_bytes());
        sector[0x1A..0x1C].copy_from_slice(&2u16.to_le_bytes());
        sector[0x1C..0x20].copy_from_slice(&0u32.to_le_bytes());
        sector[0x27..0x2B].copy_from_slice(&0x89AB_CDEFu32.to_le_bytes());
        sector[0x36..0x3E].copy_from_slice(b"FAT12   ");
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    #[test]
    fn parses_fat12_and_resize_helpers() {
        let mut sector = synthetic_fat12();
        let boot = parse_boot_sector(&sector).unwrap();
        assert_eq!(boot.fat_type, FatType::Fat12);
        assert_eq!(boot.fat_entry_size(), None);
        assert_eq!(boot.cluster_count(), Some(2847));
        assert_eq!(boot.fat_capacity_entries(), 9 * 512 * 2 / 3);
        assert_eq!(boot.fat_entry_byte_offset(2), Some(3));
        assert_eq!(boot.fat_entry_byte_offset(3), Some(4));
        assert_eq!(boot.fat_entry_byte_offset(4), Some(6));
        assert!(boot.matches_fat_type(2847));
        assert!(!boot.matches_fat_type(4085));
        set_total_sectors(&mut sector, 3000).unwrap();
        assert_eq!(parse_boot_sector(&sector).unwrap().total_sectors(), 3000);
    }

    #[test]
    fn same_volume_compares_fields() {
        let sector = synthetic_fat32();
        let primary = parse_boot_sector(&sector).unwrap();
        let mut backup_sector = sector;
        set_hidden_sectors(&mut backup_sector, 99).unwrap();
        let backup = parse_boot_sector(&backup_sector).unwrap();
        assert!(same_volume(&primary, &backup));
        set_total_sectors(&mut backup_sector, 800_000).unwrap();
        let changed = parse_boot_sector(&backup_sector).unwrap();
        assert!(!same_volume(&primary, &changed));
    }
}
