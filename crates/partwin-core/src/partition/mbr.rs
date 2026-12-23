use super::{MbrTable, PartitionInfo};

const MBR_SIGNATURE: [u8; 2] = [0x55, 0xAA];
const MBR_PARTITION_ENTRIES_OFFSET: usize = 446;
const MBR_PARTITION_ENTRY_SIZE: usize = 16;
const MBR_PARTITION_ENTRY_COUNT: usize = 4;

/// A classic MBR primary partition entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MbrEntry {
    pub boot_indicator: u8,
    pub chs_start: [u8; 3],
    pub partition_type: u8,
    pub chs_end: [u8; 3],
    pub start_lba: u32,
    pub sector_count: u32,
}

impl MbrEntry {
    /// Creates an LBA-addressed entry (CHS fields set to the conventional
    /// "use LBA" sentinel).
    pub fn new_lba(partition_type: u8, start_lba: u32, sector_count: u32) -> Self {
        Self {
            boot_indicator: 0,
            chs_start: [0xFE, 0xFF, 0xFF],
            partition_type,
            chs_end: [0xFE, 0xFF, 0xFF],
            start_lba,
            sector_count,
        }
    }
}

/// Raw, writable view of an MBR sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MbrRaw {
    pub boot_code: [u8; 440],
    pub disk_signature: u32,
    pub entries: [Option<MbrEntry>; MBR_PARTITION_ENTRY_COUNT],
}

/// Parses the MBR at LBA 0. Returns `None` if the boot signature is missing.
pub fn parse_raw(sector: &[u8]) -> Option<MbrRaw> {
    if sector.len() < 512 || sector[510..512] != MBR_SIGNATURE {
        return None;
    }

    let mut boot_code = [0u8; 440];
    boot_code.copy_from_slice(&sector[..440]);
    let disk_signature = u32::from_le_bytes(sector[440..444].try_into().unwrap());

    let mut entries: [Option<MbrEntry>; MBR_PARTITION_ENTRY_COUNT] = [None; MBR_PARTITION_ENTRY_COUNT];
    for (index, slot) in entries.iter_mut().enumerate() {
        let offset = MBR_PARTITION_ENTRIES_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        let raw = &sector[offset..offset + MBR_PARTITION_ENTRY_SIZE];
        let partition_type = raw[4];
        let sector_count = u32::from_le_bytes(raw[12..16].try_into().unwrap());
        if partition_type == 0 || sector_count == 0 {
            continue;
        }

        *slot = Some(MbrEntry {
            boot_indicator: raw[0],
            chs_start: raw[1..4].try_into().unwrap(),
            partition_type,
            chs_end: raw[5..8].try_into().unwrap(),
            start_lba: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            sector_count,
        });
    }

    Some(MbrRaw {
        boot_code,
        disk_signature,
        entries,
    })
}

/// Serializes an MBR into a full sector of `sector_size` bytes.
pub fn serialize(raw: &MbrRaw, sector_size: usize) -> Vec<u8> {
    let mut sector = vec![0u8; sector_size.max(512)];
    sector[..440].copy_from_slice(&raw.boot_code);
    sector[440..444].copy_from_slice(&raw.disk_signature.to_le_bytes());

    for (index, slot) in raw.entries.iter().enumerate() {
        let Some(entry) = slot else {
            continue;
        };
        let offset = MBR_PARTITION_ENTRIES_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        let out = &mut sector[offset..offset + MBR_PARTITION_ENTRY_SIZE];
        out[0] = entry.boot_indicator;
        out[1..4].copy_from_slice(&entry.chs_start);
        out[4] = entry.partition_type;
        out[5..8].copy_from_slice(&entry.chs_end);
        out[8..12].copy_from_slice(&entry.start_lba.to_le_bytes());
        out[12..16].copy_from_slice(&entry.sector_count.to_le_bytes());
    }

    sector[510..512].copy_from_slice(&MBR_SIGNATURE);
    sector
}

/// Builds a standard protective MBR used by GPT disks.
pub fn protective_mbr(sector_size: usize, total_sectors: u64) -> Vec<u8> {
    let count = total_sectors
        .saturating_sub(1)
        .min(u32::MAX as u64) as u32;
    let raw = MbrRaw {
        boot_code: [0u8; 440],
        disk_signature: 0,
        entries: [
            Some(MbrEntry {
                boot_indicator: 0,
                chs_start: [0x00, 0x02, 0x00],
                partition_type: 0xEE,
                chs_end: [0xFF, 0xFF, 0xFF],
                start_lba: 1,
                sector_count: count,
            }),
            None,
            None,
            None,
        ],
    };
    serialize(&raw, sector_size)
}

/// Returns true for MBR partition types that describe an extended container.
pub fn is_extended_type(partition_type: u8) -> bool {
    matches!(partition_type, 0x05 | 0x0F | 0x85)
}

/// Builds a sector-sized EBR sector with a logical entry and an optional link
/// to the next EBR. `logical.start_lba` is relative to this EBR; the next
/// entry's `start_lba` is relative to the extended container start.
pub fn serialize_ebr(
    disk_signature: u32,
    logical: MbrEntry,
    next: Option<MbrEntry>,
    sector_size: usize,
) -> Vec<u8> {
    let raw = MbrRaw {
        boot_code: [0u8; 440],
        disk_signature,
        entries: [Some(logical), next, None, None],
    };
    serialize(&raw, sector_size)
}

/// Parses the MBR at LBA 0 into normalized partitions.
pub fn parse_sector(sector: &[u8], sector_size: u32) -> Option<MbrTable> {
    let raw = parse_raw(sector)?;
    let mut partitions = Vec::new();
    let sector_size = sector_size as u64;

    for (index, slot) in raw.entries.iter().enumerate() {
        let Some(entry) = slot else {
            continue;
        };
        partitions.push(PartitionInfo {
            number: (index + 1) as u32,
            offset_bytes: entry.start_lba as u64 * sector_size,
            size_bytes: entry.sector_count as u64 * sector_size,
            type_id: format!("0x{:02X}", entry.partition_type),
            type_name: type_name(entry.partition_type).map(str::to_owned),
            name: None,
            unique_id: None,
            attributes: None,
            active: Some(entry.boot_indicator == 0x80),
        });
    }

    Some(MbrTable {
        disk_signature: raw.disk_signature,
        partitions,
    })
}

pub fn type_name(partition_type: u8) -> Option<&'static str> {
    match partition_type {
        0x01 => Some("FAT12"),
        0x04 => Some("FAT16 (<32 MB)"),
        0x05 | 0x0F => Some("Extended (CHS)"),
        0x06 => Some("FAT16"),
        0x07 => Some("NTFS/exFAT"),
        0x0B => Some("FAT32 (CHS)"),
        0x0C => Some("FAT32 (LBA)"),
        0x0E => Some("FAT16 (LBA)"),
        0x11 => Some("FAT12 (hidden)"),
        0x14 => Some("FAT16 (<32 MB, hidden)"),
        0x16 => Some("FAT16 (hidden)"),
        0x17 => Some("NTFS/exFAT (hidden)"),
        0x1B => Some("FAT32 (CHS, hidden)"),
        0x1C => Some("FAT32 (LBA, hidden)"),
        0x1E => Some("FAT16 (LBA, hidden)"),
        0x82 => Some("Linux swap"),
        0x83 => Some("Linux"),
        0x85 => Some("Extended (LBA)"),
        0x8E => Some("Linux LVM"),
        0x93 => Some("Linux (hidden)"),
        0xEF => Some("EFI System Partition"),
        _ => None,
    }
}

/// Returns the hidden MBR type paired with a visible partition type.
pub fn hidden_variant(partition_type: u8) -> Option<u8> {
    match partition_type {
        0x01 => Some(0x11),
        0x04 => Some(0x14),
        0x06 => Some(0x16),
        0x07 => Some(0x17),
        0x0B => Some(0x1B),
        0x0C => Some(0x1C),
        0x0E => Some(0x1E),
        0x83 => Some(0x93),
        _ => None,
    }
}

/// Returns the visible MBR type paired with a hidden partition type.
pub fn visible_variant(partition_type: u8) -> Option<u8> {
    match partition_type {
        0x11 => Some(0x01),
        0x14 => Some(0x04),
        0x16 => Some(0x06),
        0x17 => Some(0x07),
        0x1B => Some(0x0B),
        0x1C => Some(0x0C),
        0x1E => Some(0x0E),
        0x93 => Some(0x83),
        _ => None,
    }
}

pub fn is_hidden_type(partition_type: u8) -> bool {
    visible_variant(partition_type).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_mbr(entries: &[(u8, u32, u32)]) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[440..444].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        sector[510..512].copy_from_slice(&MBR_SIGNATURE);
        for (i, (partition_type, start_lba, sector_count)) in entries.iter().enumerate() {
            let offset = MBR_PARTITION_ENTRIES_OFFSET + i * MBR_PARTITION_ENTRY_SIZE;
            sector[offset + 4] = *partition_type;
            sector[offset + 8..offset + 12].copy_from_slice(&start_lba.to_le_bytes());
            sector[offset + 12..offset + 16].copy_from_slice(&sector_count.to_le_bytes());
        }
        sector
    }

    #[test]
    fn parses_mbr_partitions() {
        let sector = build_mbr(&[(0x07, 2048, 100_000), (0x00, 0, 0), (0xEF, 100_000, 512)]);
        let table = parse_sector(&sector, 512).unwrap();
        assert_eq!(table.disk_signature, 0x1234_5678);
        assert_eq!(table.partitions.len(), 2);
        assert_eq!(table.partitions[0].number, 1);
        assert_eq!(table.partitions[0].offset_bytes, 2048 * 512);
        assert_eq!(table.partitions[0].size_bytes, 100_000 * 512);
        assert_eq!(table.partitions[0].type_name.as_deref(), Some("NTFS/exFAT"));
        assert_eq!(table.partitions[1].number, 3);
        assert_eq!(table.partitions[1].type_id, "0xEF");
    }

    #[test]
    fn rejects_missing_signature() {
        let mut sector = build_mbr(&[(0x07, 2048, 100_000)]);
        sector[510] = 0;
        assert!(parse_sector(&sector, 512).is_none());
    }

    #[test]
    fn roundtrips_through_serialize() {
        let raw = MbrRaw {
            boot_code: [0x90; 440],
            disk_signature: 0xDEAD_BEEF,
            entries: [
                Some(MbrEntry::new_lba(0x07, 2048, 4096)),
                None,
                Some(MbrEntry::new_lba(0x83, 6144, 8192)),
                None,
            ],
        };
        let sector = serialize(&raw, 4096);
        assert_eq!(sector.len(), 4096);
        let parsed = parse_raw(&sector).unwrap();
        assert_eq!(parsed, raw);
    }

    #[test]
    fn protective_mbr_has_0xee_entry() {
        let sector = protective_mbr(512, 1_000_000);
        let raw = parse_raw(&sector).unwrap();
        let entry = raw.entries[0].unwrap();
        assert_eq!(entry.partition_type, 0xEE);
        assert_eq!(entry.start_lba, 1);
        assert_eq!(entry.sector_count, 999_999);
    }
}
