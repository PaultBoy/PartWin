use crate::error::{Error, Result};

pub const NTFS_OEM_ID: &[u8; 8] = b"NTFS    ";
pub const HIDDEN_SECTORS_OFFSET: usize = 0x1C;
pub const TOTAL_SECTORS_OFFSET: usize = 0x28;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NtfsBootSector {
    pub bytes_per_sector: u16,
    pub sectors_per_cluster: u8,
    pub hidden_sectors: u32,
    pub total_sectors: u64,
    pub mft_lcn: u64,
    pub mft_mirror_lcn: u64,
    pub clusters_per_mft_record: i8,
    pub clusters_per_index_record: i8,
    pub volume_serial: u64,
}

impl NtfsBootSector {
    pub fn cluster_size_bytes(&self) -> u32 {
        self.bytes_per_sector as u32 * self.sectors_per_cluster as u32
    }

    pub fn total_bytes(&self) -> Option<u64> {
        self.total_sectors
            .checked_mul(self.bytes_per_sector as u64)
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

/// Parses and validates an NTFS boot sector (primary or backup copy).
pub fn parse_boot_sector(sector: &[u8]) -> Result<NtfsBootSector> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("NTFS boot sector is too small".into()));
    }
    if sector[0] != 0xEB && sector[0] != 0xE9 {
        return Err(Error::InvalidTable(
            "missing NTFS boot jump instruction".into(),
        ));
    }
    if &sector[3..11] != NTFS_OEM_ID {
        return Err(Error::InvalidTable("missing NTFS OEM identifier".into()));
    }
    if sector[510..512] != [0x55, 0xAA] {
        return Err(Error::InvalidTable(
            "missing NTFS boot sector signature".into(),
        ));
    }

    let bytes_per_sector = read_u16(sector, 0x0B);
    if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096) {
        return Err(Error::InvalidTable(format!(
            "invalid NTFS bytes per sector {bytes_per_sector}"
        )));
    }
    let sectors_per_cluster = sector[0x0D];
    if sectors_per_cluster == 0 || !sectors_per_cluster.is_power_of_two() {
        return Err(Error::InvalidTable(format!(
            "invalid NTFS sectors per cluster {sectors_per_cluster}"
        )));
    }

    let hidden_sectors = read_u32(sector, HIDDEN_SECTORS_OFFSET);
    let total_sectors = read_u64(sector, TOTAL_SECTORS_OFFSET);
    let mft_lcn = read_u64(sector, 0x30);
    let mft_mirror_lcn = read_u64(sector, 0x38);
    let clusters_per_mft_record = sector[0x40] as i8;
    let clusters_per_index_record = sector[0x44] as i8;
    let volume_serial = read_u64(sector, 0x48);

    if total_sectors == 0 {
        return Err(Error::InvalidTable("NTFS total sectors is zero".into()));
    }
    let cluster_count = total_sectors / sectors_per_cluster as u64;
    if cluster_count == 0 {
        return Err(Error::InvalidTable("NTFS volume is smaller than a cluster".into()));
    }
    if mft_lcn >= cluster_count || mft_mirror_lcn >= cluster_count {
        return Err(Error::InvalidTable(
            "NTFS MFT location is outside the volume".into(),
        ));
    }
    validate_record_encoding(clusters_per_mft_record, "MFT record")?;
    validate_record_encoding(clusters_per_index_record, "index record")?;

    Ok(NtfsBootSector {
        bytes_per_sector,
        sectors_per_cluster,
        hidden_sectors,
        total_sectors,
        mft_lcn,
        mft_mirror_lcn,
        clusters_per_mft_record,
        clusters_per_index_record,
        volume_serial,
    })
}

fn validate_record_encoding(value: i8, label: &str) -> Result<()> {
    // Negative values encode 2^(-value) bytes per record; positive values
    // encode a cluster count. Zero is never valid.
    if value == 0 || value < -16 {
        return Err(Error::InvalidTable(format!(
            "invalid NTFS {label} encoding {value}"
        )));
    }
    Ok(())
}

/// Returns true if the first 512 bytes look like an NTFS boot sector.
pub fn is_ntfs_boot_sector(sector: &[u8]) -> bool {
    parse_boot_sector(sector).is_ok()
}

/// Updates the hidden sectors field in an NTFS boot sector.
pub fn set_hidden_sectors(sector: &mut [u8], hidden_sectors: u32) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("NTFS boot sector is too small".into()));
    }
    sector[HIDDEN_SECTORS_OFFSET..HIDDEN_SECTORS_OFFSET + 4]
        .copy_from_slice(&hidden_sectors.to_le_bytes());
    Ok(())
}

/// Updates the total sectors field in an NTFS boot sector.
pub fn set_total_sectors(sector: &mut [u8], total_sectors: u64) -> Result<()> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("NTFS boot sector is too small".into()));
    }
    sector[TOTAL_SECTORS_OFFSET..TOTAL_SECTORS_OFFSET + 8]
        .copy_from_slice(&total_sectors.to_le_bytes());
    Ok(())
}

/// Checks whether two boot sectors describe the same NTFS volume (primary vs backup).
pub fn same_volume(primary: &NtfsBootSector, backup: &NtfsBootSector) -> bool {
    primary.bytes_per_sector == backup.bytes_per_sector
        && primary.sectors_per_cluster == backup.sectors_per_cluster
        && primary.total_sectors == backup.total_sectors
        && primary.volume_serial == backup.volume_serial
        && primary.mft_lcn == backup.mft_lcn
        && primary.mft_mirror_lcn == backup.mft_mirror_lcn
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_boot_sector() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        sector[3..11].copy_from_slice(NTFS_OEM_ID);
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 8;
        sector[0x15] = 0xF8;
        sector[0x1C..0x20].copy_from_slice(&2048u32.to_le_bytes());
        sector[0x28..0x30].copy_from_slice(&1_000_000u64.to_le_bytes());
        sector[0x30..0x38].copy_from_slice(&100u64.to_le_bytes());
        sector[0x38..0x40].copy_from_slice(&2u64.to_le_bytes());
        sector[0x40] = 0xF6;
        sector[0x44] = 1;
        sector[0x48..0x50].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    #[test]
    fn parses_valid_ntfs_boot_sector() {
        let mut sector = synthetic_boot_sector();
        set_hidden_sectors(&mut sector, 12345).unwrap();
        set_total_sectors(&mut sector, 999_999).unwrap();
        let parsed = parse_boot_sector(&sector).unwrap();
        assert_eq!(parsed.bytes_per_sector, 512);
        assert_eq!(parsed.sectors_per_cluster, 8);
        assert_eq!(parsed.cluster_size_bytes(), 4096);
        assert_eq!(parsed.hidden_sectors, 12345);
        assert_eq!(parsed.total_sectors, 999_999);
        assert_eq!(parsed.mft_lcn, 100);
        assert_eq!(parsed.mft_mirror_lcn, 2);
        assert_eq!(parsed.clusters_per_mft_record, -10);
        assert_eq!(parsed.clusters_per_index_record, 1);
        assert_eq!(parsed.volume_serial, 0x1122_3344_5566_7788);
    }

    #[test]
    fn rejects_non_ntfs_and_corrupt_fields() {
        let mut sector = synthetic_boot_sector();
        sector[3] = b'X';
        assert!(!is_ntfs_boot_sector(&sector));

        let mut sector = synthetic_boot_sector();
        sector[0x0B..0x0D].copy_from_slice(&123u16.to_le_bytes());
        assert!(parse_boot_sector(&sector).is_err());

        let mut sector = synthetic_boot_sector();
        sector[0x0D] = 0;
        assert!(parse_boot_sector(&sector).is_err());

        let mut sector = synthetic_boot_sector();
        sector[510] = 0;
        assert!(parse_boot_sector(&sector).is_err());

        let mut sector = synthetic_boot_sector();
        sector[0x30..0x38].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(parse_boot_sector(&sector).is_err());
    }

    #[test]
    fn same_volume_compares_key_fields() {
        let sector = synthetic_boot_sector();
        let mut backup = sector;
        let primary = parse_boot_sector(&sector).unwrap();
        set_hidden_sectors(&mut backup, 99).unwrap();
        let backup_parsed = parse_boot_sector(&backup).unwrap();
        assert!(same_volume(&primary, &backup_parsed));
        set_total_sectors(&mut backup, 2_000_000).unwrap();
        let changed = parse_boot_sector(&backup).unwrap();
        assert!(!same_volume(&primary, &changed));
    }
}
