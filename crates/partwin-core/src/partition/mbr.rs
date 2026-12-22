use super::{MbrTable, PartitionInfo};

const MBR_SIGNATURE: [u8; 2] = [0x55, 0xAA];
const MBR_PARTITION_ENTRIES_OFFSET: usize = 446;
const MBR_PARTITION_ENTRY_SIZE: usize = 16;
const MBR_PARTITION_ENTRY_COUNT: usize = 4;

/// Parses the MBR at LBA 0. Returns `None` if the boot signature is missing.
pub fn parse_sector(sector: &[u8], sector_size: u32) -> Option<MbrTable> {
    if sector.len() < 512 || sector[510..512] != MBR_SIGNATURE {
        return None;
    }

    let disk_signature = u32::from_le_bytes(sector[440..444].try_into().unwrap());
    let mut partitions = Vec::new();
    let sector_size = sector_size as u64;

    for index in 0..MBR_PARTITION_ENTRY_COUNT {
        let offset = MBR_PARTITION_ENTRIES_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        let entry = &sector[offset..offset + MBR_PARTITION_ENTRY_SIZE];
        let partition_type = entry[4];
        let start_lba = u32::from_le_bytes(entry[8..12].try_into().unwrap());
        let sector_count = u32::from_le_bytes(entry[12..16].try_into().unwrap());

        if partition_type == 0 || sector_count == 0 {
            continue;
        }

        partitions.push(PartitionInfo {
            number: (index + 1) as u32,
            offset_bytes: start_lba as u64 * sector_size,
            size_bytes: sector_count as u64 * sector_size,
            type_id: format!("0x{partition_type:02X}"),
            type_name: type_name(partition_type).map(str::to_owned),
            name: None,
            unique_id: None,
            attributes: None,
        });
    }

    Some(MbrTable {
        disk_signature,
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
        0x82 => Some("Linux swap"),
        0x83 => Some("Linux"),
        0x85 => Some("Extended (LBA)"),
        0x8E => Some("Linux LVM"),
        0xEF => Some("EFI System Partition"),
        _ => None,
    }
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
}
