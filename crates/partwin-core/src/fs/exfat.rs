use crate::error::{Error, Result};

pub const EXFAT_OEM_ID: &[u8; 8] = b"EXFAT   ";
pub const PARTITION_OFFSET_OFFSET: usize = 0x40;
pub const VOLUME_LENGTH_OFFSET: usize = 0x48;
const BOOT_REGION_SECTORS: usize = 12;
const BOOT_CHECKSUM_SECTOR: usize = 11;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExfatBootSector {
    pub partition_offset: u64,
    pub volume_length: u64,
    pub fat_offset: u32,
    pub fat_length: u32,
    pub cluster_heap_offset: u32,
    pub cluster_count: u32,
    pub root_cluster: u32,
    pub volume_serial: u32,
    pub bytes_per_sector_shift: u8,
    pub sectors_per_cluster_shift: u8,
    pub number_of_fats: u8,
    pub volume_flags: u16,
}

impl ExfatBootSector {
    pub fn bytes_per_sector(&self) -> u32 {
        1u32 << self.bytes_per_sector_shift
    }

    pub fn sectors_per_cluster(&self) -> u32 {
        1u32 << self.sectors_per_cluster_shift
    }

    pub fn cluster_size_bytes(&self) -> u64 {
        self.bytes_per_sector() as u64 * self.sectors_per_cluster() as u64
    }

    pub fn total_bytes(&self) -> Option<u64> {
        self.volume_length
            .checked_mul(self.bytes_per_sector() as u64)
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

/// Parses and validates an exFAT boot sector.
pub fn parse_boot_sector(sector: &[u8]) -> Result<ExfatBootSector> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("exFAT boot sector is too small".into()));
    }
    if sector[0] != 0xEB && sector[0] != 0xE9 {
        return Err(Error::InvalidTable(
            "missing exFAT boot jump instruction".into(),
        ));
    }
    if &sector[3..11] != EXFAT_OEM_ID {
        return Err(Error::InvalidTable("missing exFAT OEM identifier".into()));
    }
    if sector[510..512] != [0x55, 0xAA] {
        return Err(Error::InvalidTable(
            "missing exFAT boot sector signature".into(),
        ));
    }

    let bytes_per_sector_shift = sector[0x6C];
    if !(9..=12).contains(&bytes_per_sector_shift) {
        return Err(Error::InvalidTable(format!(
            "invalid exFAT bytes per sector shift {bytes_per_sector_shift}"
        )));
    }
    let sectors_per_cluster_shift = sector[0x6D];
    if sectors_per_cluster_shift > 25 {
        return Err(Error::InvalidTable(format!(
            "invalid exFAT sectors per cluster shift {sectors_per_cluster_shift}"
        )));
    }
    let number_of_fats = sector[0x6E];
    if !(1..=2).contains(&number_of_fats) {
        return Err(Error::InvalidTable(format!(
            "invalid exFAT FAT count {number_of_fats}"
        )));
    }

    let partition_offset = read_u64(sector, PARTITION_OFFSET_OFFSET);
    let volume_length = read_u64(sector, VOLUME_LENGTH_OFFSET);
    let fat_offset = read_u32(sector, 0x50);
    let fat_length = read_u32(sector, 0x54);
    let cluster_heap_offset = read_u32(sector, 0x58);
    let cluster_count = read_u32(sector, 0x5C);
    let root_cluster = read_u32(sector, 0x60);
    let volume_serial = read_u32(sector, 0x64);
    let volume_flags = read_u16(sector, 0x6A);

    if fat_length == 0 || cluster_count == 0 {
        return Err(Error::InvalidTable(
            "exFAT FAT size or cluster count is zero".into(),
        ));
    }
    if fat_offset < BOOT_REGION_SECTORS as u32 * 2 {
        return Err(Error::InvalidTable(
            "exFAT FAT overlaps the boot regions".into(),
        ));
    }
    let fat_end = (fat_offset as u64)
        .checked_add(number_of_fats as u64 * fat_length as u64)
        .ok_or_else(|| Error::InvalidTable("exFAT FAT region overflow".into()))?;
    if fat_end > cluster_heap_offset as u64 {
        return Err(Error::InvalidTable(
            "exFAT FAT region overlaps the cluster heap".into(),
        ));
    }
    let heap_end =
        cluster_heap_offset as u64 + cluster_count as u64 * (1u64 << sectors_per_cluster_shift);
    if volume_length < heap_end {
        return Err(Error::InvalidTable(
            "exFAT volume is smaller than its cluster heap".into(),
        ));
    }
    if root_cluster < 2 || root_cluster > cluster_count + 1 {
        return Err(Error::InvalidTable(
            "exFAT root directory cluster is outside the cluster heap".into(),
        ));
    }
    let required_fat_bytes = (cluster_count as u64 + 2) * 4;
    let fat_bytes = fat_length as u64 * (1u64 << bytes_per_sector_shift);
    if required_fat_bytes > fat_bytes {
        return Err(Error::InvalidTable(
            "exFAT FAT is too small for the cluster count".into(),
        ));
    }

    Ok(ExfatBootSector {
        partition_offset,
        volume_length,
        fat_offset,
        fat_length,
        cluster_heap_offset,
        cluster_count,
        root_cluster,
        volume_serial,
        bytes_per_sector_shift,
        sectors_per_cluster_shift,
        number_of_fats,
        volume_flags,
    })
}

impl ExfatBootSector {
    pub fn cluster_count_for_volume_length(&self, total_sectors: u64) -> Option<u32> {
        let heap_offset = self.cluster_heap_offset as u64;
        if total_sectors < heap_offset {
            return None;
        }
        let count = (total_sectors - heap_offset) / self.sectors_per_cluster() as u64;
        if count == 0 {
            return None;
        }
        u32::try_from(count).ok()
    }
}

/// Updates VolumeLength (in sectors) in an exFAT boot sector.
pub fn set_volume_length(sector: &mut [u8], volume_length: u64) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("exFAT boot sector is too small".into()));
    }
    sector[VOLUME_LENGTH_OFFSET..VOLUME_LENGTH_OFFSET + 8]
        .copy_from_slice(&volume_length.to_le_bytes());
    Ok(())
}

/// Updates ClusterCount in an exFAT boot sector.
pub fn set_cluster_count(sector: &mut [u8], cluster_count: u32) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("exFAT boot sector is too small".into()));
    }
    sector[0x5C..0x60].copy_from_slice(&cluster_count.to_le_bytes());
    Ok(())
}

/// Updates FatLength (in sectors) in an exFAT boot sector.
pub fn set_fat_length(sector: &mut [u8], fat_length: u32) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("exFAT boot sector is too small".into()));
    }
    sector[0x54..0x58].copy_from_slice(&fat_length.to_le_bytes());
    Ok(())
}

/// Updates ClusterHeapOffset (in sectors) in an exFAT boot sector.
pub fn set_cluster_heap_offset(sector: &mut [u8], cluster_heap_offset: u32) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("exFAT boot sector is too small".into()));
    }
    sector[0x58..0x5C].copy_from_slice(&cluster_heap_offset.to_le_bytes());
    Ok(())
}

pub fn is_exfat_boot_sector(sector: &[u8]) -> bool {
    parse_boot_sector(sector).is_ok()
}

pub fn set_partition_offset(sector: &mut [u8], partition_offset: u64) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("exFAT boot sector is too small".into()));
    }
    sector[PARTITION_OFFSET_OFFSET..PARTITION_OFFSET_OFFSET + 8]
        .copy_from_slice(&partition_offset.to_le_bytes());
    Ok(())
}

/// Checks whether two exFAT boot sectors describe the same volume (ignoring
/// the partition offset, which changes when the partition is moved).
pub fn same_volume(primary: &ExfatBootSector, backup: &ExfatBootSector) -> bool {
    primary.volume_length == backup.volume_length
        && primary.fat_offset == backup.fat_offset
        && primary.fat_length == backup.fat_length
        && primary.cluster_heap_offset == backup.cluster_heap_offset
        && primary.cluster_count == backup.cluster_count
        && primary.root_cluster == backup.root_cluster
        && primary.volume_serial == backup.volume_serial
        && primary.bytes_per_sector_shift == backup.bytes_per_sector_shift
        && primary.sectors_per_cluster_shift == backup.sectors_per_cluster_shift
        && primary.number_of_fats == backup.number_of_fats
}

/// Computes the exFAT boot region checksum (rotate-right-add over bytes).
pub fn checksum32(bytes: &[u8]) -> u32 {
    let mut checksum = 0u32;
    for &byte in bytes {
        checksum = checksum.rotate_right(1).wrapping_add(byte as u32);
    }
    checksum
}

/// Boot checksum over sectors 0..10 of an exFAT boot region.
///
/// Per the exFAT specification, the `VolumeFlags` (bytes 106-107) and
/// `PercentInUse` (byte 112) fields of the boot sector are excluded because
/// they may change without updating the checksum sector.
pub fn boot_region_checksum(region: &[u8], bytes_per_sector: usize) -> Result<u32> {
    let data_len = BOOT_CHECKSUM_SECTOR * bytes_per_sector;
    if region.len() < data_len || bytes_per_sector < 512 || !bytes_per_sector.is_multiple_of(4) {
        return Err(Error::InvalidTable(
            "invalid exFAT boot region buffer".into(),
        ));
    }
    let mut checksum = 0u32;
    for (index, &byte) in region[..data_len].iter().enumerate() {
        if index == 106 || index == 107 || index == 112 {
            continue;
        }
        checksum = checksum.rotate_right(1).wrapping_add(byte as u32);
    }
    Ok(checksum)
}

/// Computes and writes the repeated checksum into sector 11 of a 12-sector
/// exFAT boot region.
pub fn write_boot_region_checksum(region: &mut [u8], bytes_per_sector: usize) -> Result<()> {
    let region_len = BOOT_REGION_SECTORS * bytes_per_sector;
    if region.len() < region_len || bytes_per_sector < 512 || !bytes_per_sector.is_multiple_of(4) {
        return Err(Error::InvalidTable(
            "invalid exFAT boot region buffer".into(),
        ));
    }
    let checksum = boot_region_checksum(region, bytes_per_sector)?;
    let checksum_bytes = checksum.to_le_bytes();
    let sector = &mut region
        [BOOT_CHECKSUM_SECTOR * bytes_per_sector..BOOT_REGION_SECTORS * bytes_per_sector];
    for chunk in sector.as_chunks_mut::<4>().0 {
        chunk.copy_from_slice(&checksum_bytes);
    }
    Ok(())
}

/// Verifies the checksum sector of a 12-sector exFAT boot region.
pub fn verify_boot_region_checksum(region: &[u8], bytes_per_sector: usize) -> Result<u32> {
    let region_len = BOOT_REGION_SECTORS * bytes_per_sector;
    if region.len() < region_len || bytes_per_sector < 512 || !bytes_per_sector.is_multiple_of(4) {
        return Err(Error::InvalidTable(
            "invalid exFAT boot region buffer".into(),
        ));
    }
    let computed = boot_region_checksum(region, bytes_per_sector)?;
    let checksum_sector =
        &region[BOOT_CHECKSUM_SECTOR * bytes_per_sector..BOOT_REGION_SECTORS * bytes_per_sector];
    for chunk in checksum_sector.as_chunks::<4>().0 {
        let stored = u32::from_le_bytes(*chunk);
        if stored != computed {
            return Err(Error::InvalidTable(format!(
                "exFAT boot region checksum mismatch (stored {stored:#010x}, computed {computed:#010x})"
            )));
        }
    }
    Ok(computed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_boot_sector() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        sector[3..11].copy_from_slice(EXFAT_OEM_ID);
        sector[PARTITION_OFFSET_OFFSET..PARTITION_OFFSET_OFFSET + 8]
            .copy_from_slice(&2048u64.to_le_bytes());
        let volume_length = 2048u64 + 100_000u64 * 8;
        sector[VOLUME_LENGTH_OFFSET..VOLUME_LENGTH_OFFSET + 8]
            .copy_from_slice(&volume_length.to_le_bytes());
        sector[0x50..0x54].copy_from_slice(&24u32.to_le_bytes());
        sector[0x54..0x58].copy_from_slice(&1024u32.to_le_bytes());
        sector[0x58..0x5C].copy_from_slice(&2048u32.to_le_bytes());
        sector[0x5C..0x60].copy_from_slice(&100_000u32.to_le_bytes());
        sector[0x60..0x64].copy_from_slice(&4u32.to_le_bytes());
        sector[0x64..0x68].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        sector[0x68..0x6A].copy_from_slice(&0x0100u16.to_le_bytes());
        sector[0x6C] = 9;
        sector[0x6D] = 3;
        sector[0x6E] = 1;
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn synthetic_region() -> Vec<u8> {
        let bps = 512;
        let mut region = vec![0u8; 24 * bps];
        let boot = synthetic_boot_sector();
        region[..512].copy_from_slice(&boot);
        write_boot_region_checksum(&mut region[..12 * bps], bps).unwrap();
        // Backup boot region mirrors the primary one.
        let primary = region[..12 * bps].to_vec();
        region[12 * bps..].copy_from_slice(&primary);
        region
    }

    #[test]
    fn parses_and_validates_exfat_boot_sector() {
        let sector = synthetic_boot_sector();
        let boot = parse_boot_sector(&sector).unwrap();
        assert_eq!(boot.bytes_per_sector(), 512);
        assert_eq!(boot.sectors_per_cluster(), 8);
        assert_eq!(boot.cluster_size_bytes(), 4096);
        assert_eq!(boot.partition_offset, 2048);
        assert_eq!(boot.volume_length, 2048 + 100_000 * 8);
        assert_eq!(boot.root_cluster, 4);
        assert_eq!(boot.number_of_fats, 1);
    }

    #[test]
    fn rejects_invalid_exfat_fields() {
        let mut sector = synthetic_boot_sector();
        sector[510] = 0;
        assert!(parse_boot_sector(&sector).is_err());

        let mut sector = synthetic_boot_sector();
        sector[0x6C] = 5;
        assert!(parse_boot_sector(&sector).is_err());

        let mut sector = synthetic_boot_sector();
        sector[0x5C..0x60].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_boot_sector(&sector).is_err());

        let mut sector = synthetic_boot_sector();
        sector[0x50..0x54].copy_from_slice(&8u32.to_le_bytes());
        assert!(parse_boot_sector(&sector).is_err());
    }

    #[test]
    fn boot_region_checksum_roundtrip_and_detects_changes() {
        let mut region = synthetic_region();
        verify_boot_region_checksum(&region[..12 * 512], 512).unwrap();
        verify_boot_region_checksum(&region[12 * 512..], 512).unwrap();

        let old_offset = read_u64(&region, PARTITION_OFFSET_OFFSET);
        assert_eq!(old_offset, 2048);
        set_partition_offset(&mut region, 4096).unwrap();
        assert!(verify_boot_region_checksum(&region[..12 * 512], 512).is_err());
        write_boot_region_checksum(&mut region[..12 * 512], 512).unwrap();
        verify_boot_region_checksum(&region[..12 * 512], 512).unwrap();

        let mut backup = region[12 * 512..].to_vec();
        set_partition_offset(&mut backup, 4096).unwrap();
        write_boot_region_checksum(&mut backup, 512).unwrap();
        verify_boot_region_checksum(&backup, 512).unwrap();
        let primary = parse_boot_sector(&region).unwrap();
        let backup_parsed = parse_boot_sector(&backup).unwrap();
        assert!(same_volume(&primary, &backup_parsed));
    }

    #[test]
    fn checksum_ignores_volume_flags_and_percent_in_use() {
        let mut region = synthetic_region();
        let flags_offset = 0x6A;
        let percent_offset = 0x70;
        region[flags_offset] = 0x01;
        region[flags_offset + 1] = 0x00;
        region[percent_offset] = 42;
        // Changing these fields must not invalidate the boot checksum.
        verify_boot_region_checksum(&region[..12 * 512], 512).unwrap();
        verify_boot_region_checksum(&region[12 * 512..], 512).unwrap();
    }

    #[test]
    fn checksum_known_sequence() {
        // Rotating right by 1 before each add.
        let data = [0x01u8, 0x02, 0x03, 0x04];
        let mut expected = 0u32;
        for &byte in &data {
            expected = expected.rotate_right(1).wrapping_add(byte as u32);
        }
        assert_eq!(checksum32(&data), expected);
    }
}
