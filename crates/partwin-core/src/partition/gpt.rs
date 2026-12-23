use crc32fast::Hasher;

use super::PartitionInfo;
use crate::error::{Error, Result};

pub const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
pub const DEFAULT_ENTRY_COUNT: u32 = 128;
pub const DEFAULT_ENTRY_SIZE: u32 = 128;
const HEADER_MIN_SIZE: u32 = 92;
const ENTRY_MIN_SIZE: u32 = 128;
const MAX_ENTRIES: u32 = 4096;
const MAX_ENTRY_ARRAY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GptHeader {
    pub revision: u32,
    pub header_size: u32,
    pub current_lba: u64,
    pub backup_lba: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub disk_guid: [u8; 16],
    pub partition_entry_lba: u64,
    pub num_partition_entries: u32,
    pub size_of_partition_entry: u32,
    pub partition_entry_array_crc32: u32,
}

/// A single GPT partition entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GptEntry {
    pub type_guid: [u8; 16],
    pub unique_guid: [u8; 16],
    pub first_lba: u64,
    pub last_lba: u64,
    pub attributes: u64,
    pub name: String,
}

impl GptEntry {
    pub fn type_id(&self) -> String {
        format_guid(&self.type_guid)
    }

    pub fn unique_id(&self) -> String {
        format_guid(&self.unique_guid)
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

/// Parses and validates a GPT header located at LBA 1.
pub fn parse_header(sector: &[u8]) -> Result<GptHeader> {
    if sector.len() < 512 {
        return Err(Error::InvalidTable("GPT sector is too small".into()));
    }
    if &sector[..8] != GPT_SIGNATURE {
        return Err(Error::InvalidTable("missing GPT signature".into()));
    }

    let revision = read_u32(sector, 8);
    let header_size = read_u32(sector, 12);
    if !(HEADER_MIN_SIZE..=sector.len() as u32).contains(&header_size) {
        return Err(Error::InvalidTable(format!(
            "invalid GPT header size {header_size}"
        )));
    }

    let stored_crc = read_u32(sector, 16);
    let mut hasher = Hasher::new();
    hasher.update(&sector[..16]);
    hasher.update(&[0u8; 4]);
    hasher.update(&sector[20..header_size as usize]);
    let computed_crc = hasher.finalize();
    if stored_crc != computed_crc {
        return Err(Error::InvalidTable(format!(
            "GPT header CRC mismatch (stored {stored_crc:#010x}, computed {computed_crc:#010x})"
        )));
    }

    let header = GptHeader {
        revision,
        header_size,
        current_lba: read_u64(sector, 24),
        backup_lba: read_u64(sector, 32),
        first_usable_lba: read_u64(sector, 40),
        last_usable_lba: read_u64(sector, 48),
        disk_guid: sector[56..72].try_into().unwrap(),
        partition_entry_lba: read_u64(sector, 72),
        num_partition_entries: read_u32(sector, 80),
        size_of_partition_entry: read_u32(sector, 84),
        partition_entry_array_crc32: read_u32(sector, 88),
    };

    if header.size_of_partition_entry < ENTRY_MIN_SIZE
        || !header.size_of_partition_entry.is_multiple_of(8)
    {
        return Err(Error::InvalidTable(format!(
            "invalid GPT entry size {}",
            header.size_of_partition_entry
        )));
    }
    if header.num_partition_entries == 0 || header.num_partition_entries > MAX_ENTRIES {
        return Err(Error::InvalidTable(format!(
            "invalid GPT entry count {}",
            header.num_partition_entries
        )));
    }
    if header.first_usable_lba > header.last_usable_lba {
        return Err(Error::InvalidTable(
            "GPT usable LBA range is inverted".into(),
        ));
    }

    Ok(header)
}

/// Size in bytes of the GPT partition entry array described by `header`.
pub fn entry_array_len(header: &GptHeader) -> Result<usize> {
    let len = (header.num_partition_entries as usize)
        .checked_mul(header.size_of_partition_entry as usize)
        .ok_or_else(|| Error::InvalidTable("GPT entry array size overflow".into()))?;
    if len > MAX_ENTRY_ARRAY_BYTES {
        return Err(Error::InvalidTable(format!(
            "GPT entry array is unreasonably large ({len} bytes)"
        )));
    }
    Ok(len)
}

/// Parses the raw partition entry array, returning `(slot_index, entry)` for
/// each non-empty entry after validating the array CRC32.
pub fn parse_raw_entries(header: &GptHeader, entries: &[u8]) -> Result<Vec<(usize, GptEntry)>> {
    let expected = entry_array_len(header)?;
    let entries = entries
        .get(..expected)
        .ok_or_else(|| Error::InvalidTable("GPT entry array is truncated".into()))?;

    let computed_crc = crc32(entries);
    if computed_crc != header.partition_entry_array_crc32 {
        return Err(Error::InvalidTable(format!(
            "GPT entry array CRC mismatch (stored {:#010x}, computed {computed_crc:#010x})",
            header.partition_entry_array_crc32
        )));
    }

    let entry_size = header.size_of_partition_entry as usize;
    let mut result = Vec::new();

    for (index, raw) in entries.chunks_exact(entry_size).enumerate() {
        let type_guid: [u8; 16] = raw[0..16].try_into().unwrap();
        if type_guid.iter().all(|&b| b == 0) {
            continue;
        }

        let first_lba = read_u64(raw, 32);
        let last_lba = read_u64(raw, 40);
        if last_lba < first_lba {
            return Err(Error::InvalidTable(format!(
                "GPT entry {} has an inverted LBA range",
                index + 1
            )));
        }

        let name_bytes = &raw[56..128];
        let raw_name: Vec<u16> = name_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|&unit| unit != 0)
            .collect();

        result.push((
            index,
            GptEntry {
                type_guid,
                unique_guid: raw[16..32].try_into().unwrap(),
                first_lba,
                last_lba,
                attributes: read_u64(raw, 48),
                name: String::from_utf16_lossy(&raw_name),
            },
        ));
    }

    Ok(result)
}

/// Parses the partition entry array and returns normalized partitions.
pub fn parse_entries(
    header: &GptHeader,
    entries: &[u8],
    sector_size: u32,
) -> Result<Vec<PartitionInfo>> {
    let raw_entries = parse_raw_entries(header, entries)?;
    let mut partitions = Vec::with_capacity(raw_entries.len());

    for (index, entry) in raw_entries {
        let sector_size = sector_size as u64;
        let offset_bytes = entry
            .first_lba
            .checked_mul(sector_size)
            .ok_or_else(|| Error::InvalidTable("partition offset overflow".into()))?;
        let size_bytes = (entry.last_lba - entry.first_lba + 1)
            .checked_mul(sector_size)
            .ok_or_else(|| Error::InvalidTable("partition size overflow".into()))?;

        let type_id = entry.type_id();
        let type_name = gpt_type_name(&type_id).map(str::to_owned);
        let unique_id = entry.unique_id();
        let name = if entry.name.is_empty() {
            None
        } else {
            Some(entry.name)
        };

        partitions.push(PartitionInfo {
            number: (index + 1) as u32,
            offset_bytes,
            size_bytes,
            type_id,
            type_name,
            name,
            unique_id: Some(unique_id),
            attributes: Some(entry.attributes),
            active: None,
        });
    }

    Ok(partitions)
}

/// Serializes a fixed-size array of GPT partition slots into the on-disk entry
/// array layout.
pub fn serialize_entries(entries: &[Option<GptEntry>], entry_size: u32) -> Result<Vec<u8>> {
    if entry_size < ENTRY_MIN_SIZE || !entry_size.is_multiple_of(8) {
        return Err(Error::InvalidTable(format!(
            "invalid GPT entry size {entry_size}"
        )));
    }
    if entries.len() > MAX_ENTRIES as usize {
        return Err(Error::InvalidTable(format!(
            "too many GPT entries: {}",
            entries.len()
        )));
    }

    let entry_size = entry_size as usize;
    let total_len = entries
        .len()
        .checked_mul(entry_size)
        .ok_or_else(|| Error::InvalidTable("GPT entry array size overflow".into()))?;
    if total_len > MAX_ENTRY_ARRAY_BYTES {
        return Err(Error::InvalidTable("GPT entry array is too large".into()));
    }

    let mut array = vec![0u8; total_len];
    for (index, slot) in entries.iter().enumerate() {
        let Some(entry) = slot else {
            continue;
        };
        if entry.last_lba < entry.first_lba {
            return Err(Error::InvalidTable(format!(
                "GPT entry {} has an inverted LBA range",
                index + 1
            )));
        }
        if entry.type_guid.iter().all(|&b| b == 0) {
            return Err(Error::InvalidTable(format!(
                "GPT entry {} has an empty type GUID",
                index + 1
            )));
        }

        let raw = &mut array[index * entry_size..(index + 1) * entry_size];
        raw[0..16].copy_from_slice(&entry.type_guid);
        raw[16..32].copy_from_slice(&entry.unique_guid);
        raw[32..40].copy_from_slice(&entry.first_lba.to_le_bytes());
        raw[40..48].copy_from_slice(&entry.last_lba.to_le_bytes());
        raw[48..56].copy_from_slice(&entry.attributes.to_le_bytes());
        for (i, unit) in entry.name.encode_utf16().take(36).enumerate() {
            raw[56 + i * 2..58 + i * 2].copy_from_slice(&unit.to_le_bytes());
        }
    }

    Ok(array)
}

/// Builds a sector-sized GPT header with a valid header CRC32.
#[allow(clippy::too_many_arguments)]
pub fn build_header_sector(
    sector_size: usize,
    revision: u32,
    header_size: u32,
    current_lba: u64,
    backup_lba: u64,
    first_usable_lba: u64,
    last_usable_lba: u64,
    disk_guid: [u8; 16],
    partition_entry_lba: u64,
    num_partition_entries: u32,
    size_of_partition_entry: u32,
    partition_entry_array_crc32: u32,
) -> Result<Vec<u8>> {
    if sector_size < 512 {
        return Err(Error::InvalidTable("GPT sector is too small".into()));
    }
    if !(HEADER_MIN_SIZE..=sector_size as u32).contains(&header_size) {
        return Err(Error::InvalidTable(format!(
            "invalid GPT header size {header_size}"
        )));
    }

    let mut sector = vec![0u8; sector_size];
    sector[..8].copy_from_slice(GPT_SIGNATURE);
    sector[8..12].copy_from_slice(&revision.to_le_bytes());
    sector[12..16].copy_from_slice(&header_size.to_le_bytes());
    // Bytes 16..20 (header CRC32) and 20..24 (reserved) stay zero for now.
    sector[24..32].copy_from_slice(&current_lba.to_le_bytes());
    sector[32..40].copy_from_slice(&backup_lba.to_le_bytes());
    sector[40..48].copy_from_slice(&first_usable_lba.to_le_bytes());
    sector[48..56].copy_from_slice(&last_usable_lba.to_le_bytes());
    sector[56..72].copy_from_slice(&disk_guid);
    sector[72..80].copy_from_slice(&partition_entry_lba.to_le_bytes());
    sector[80..84].copy_from_slice(&num_partition_entries.to_le_bytes());
    sector[84..88].copy_from_slice(&size_of_partition_entry.to_le_bytes());
    sector[88..92].copy_from_slice(&partition_entry_array_crc32.to_le_bytes());

    let mut hasher = Hasher::new();
    hasher.update(&sector[..16]);
    hasher.update(&[0u8; 4]);
    hasher.update(&sector[20..header_size as usize]);
    let header_crc = hasher.finalize();
    sector[16..20].copy_from_slice(&header_crc.to_le_bytes());

    Ok(sector)
}

/// Formats a 16-byte GUID stored in mixed-endian Windows layout.
pub fn format_guid(bytes: &[u8; 16]) -> String {
    let data1 = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let data2 = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
    let data3 = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
    format!(
        "{data1:08X}-{data2:04X}-{data3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// Parses a canonical GUID string into the 16-byte mixed-endian layout.
pub fn parse_guid(text: &str) -> Option<[u8; 16]> {
    let trimmed = text.trim().trim_start_matches('{').trim_end_matches('}');
    let hex: Vec<u8> = trimmed.bytes().filter(|&b| b != b'-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut raw = [0u8; 16];
    for (i, byte) in raw.iter_mut().enumerate() {
        let pair = std::str::from_utf8(&hex[i * 2..i * 2 + 2]).ok()?;
        *byte = u8::from_str_radix(pair, 16).ok()?;
    }
    Some([
        raw[3], raw[2], raw[1], raw[0], raw[5], raw[4], raw[7], raw[6], raw[8], raw[9], raw[10],
        raw[11], raw[12], raw[13], raw[14], raw[15],
    ])
}

fn gpt_type_name(guid: &str) -> Option<&'static str> {
    match guid {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => Some("EFI System Partition"),
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => Some("Microsoft Reserved"),
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => Some("Microsoft Basic Data"),
        "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" => Some("Windows Recovery Environment"),
        "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3" => Some("LDM Metadata"),
        "AF9B60A0-1431-4F62-BC68-3311714A69AD" => Some("LDM Data"),
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => Some("Linux Filesystem"),
        "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => Some("Linux Swap"),
        "21686148-6449-6E6F-744E-656564454649" => Some("BIOS Boot Partition"),
        "E6D6D379-F507-44C2-A23C-238F2A3DF928" => Some("Linux LVM"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guid_bytes(s: &str) -> [u8; 16] {
        let hex: String = s.chars().filter(|c| *c != '-').collect();
        let raw: Vec<u8> = (0..16)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
            .collect();
        [
            raw[3], raw[2], raw[1], raw[0], raw[5], raw[4], raw[7], raw[6], raw[8], raw[9], raw[10],
            raw[11], raw[12], raw[13], raw[14], raw[15],
        ]
    }

    fn build_table(entry_size: usize, entries: &[[u8; 128]]) -> ([u8; 512], Vec<u8>) {
        let mut array = vec![0u8; entry_size * entries.len().max(1)];
        for (i, entry) in entries.iter().enumerate() {
            array[i * entry_size..i * entry_size + 128].copy_from_slice(entry);
        }
        let entries_crc = crc32(&array);

        let mut header = [0u8; 512];
        header[..8].copy_from_slice(GPT_SIGNATURE);
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&1u64.to_le_bytes());
        header[32..40].copy_from_slice(&1000u64.to_le_bytes());
        header[40..48].copy_from_slice(&34u64.to_le_bytes());
        header[48..56].copy_from_slice(&966u64.to_le_bytes());
        header[56..72].copy_from_slice(&guid_bytes("11111111-2222-3333-4444-555555555555"));
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        header[84..88].copy_from_slice(&(entry_size as u32).to_le_bytes());
        header[88..92].copy_from_slice(&entries_crc.to_le_bytes());

        let mut hasher = Hasher::new();
        hasher.update(&header[..16]);
        hasher.update(&[0u8; 4]);
        hasher.update(&header[20..92]);
        let header_crc = hasher.finalize();
        header[16..20].copy_from_slice(&header_crc.to_le_bytes());
        (header, array)
    }

    fn entry(type_guid: &str, first_lba: u64, last_lba: u64, name: &str) -> [u8; 128] {
        let mut entry = [0u8; 128];
        entry[0..16].copy_from_slice(&guid_bytes(type_guid));
        entry[16..32].copy_from_slice(&guid_bytes("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        entry[32..40].copy_from_slice(&first_lba.to_le_bytes());
        entry[40..48].copy_from_slice(&last_lba.to_le_bytes());
        entry[48..56].copy_from_slice(&7u64.to_le_bytes());
        for (i, unit) in name.encode_utf16().take(36).enumerate() {
            entry[56 + i * 2..58 + i * 2].copy_from_slice(&unit.to_le_bytes());
        }
        entry
    }

    #[test]
    fn parses_valid_gpt_with_two_partitions() {
        let entries = [
            entry(
                "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
                2048,
                206847,
                "EFI system partition",
            ),
            entry(
                "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
                206848,
                999999,
                "Datos",
            ),
        ];
        let (sector, array) = build_table(128, &entries);

        let header = parse_header(&sector).unwrap();
        assert_eq!(header.current_lba, 1);
        assert_eq!(header.num_partition_entries, 2);
        assert_eq!(header.disk_guid, guid_bytes("11111111-2222-3333-4444-555555555555"));

        let partitions = parse_entries(&header, &array, 512).unwrap();
        assert_eq!(partitions.len(), 2);
        assert_eq!(partitions[0].number, 1);
        assert_eq!(partitions[0].offset_bytes, 2048 * 512);
        assert_eq!(partitions[0].size_bytes, (206847 - 2048 + 1) * 512);
        assert_eq!(partitions[0].type_name.as_deref(), Some("EFI System Partition"));
        assert_eq!(partitions[0].name.as_deref(), Some("EFI system partition"));
        assert_eq!(partitions[1].number, 2);
        assert_eq!(partitions[1].type_id, "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7");
        assert_eq!(partitions[1].name.as_deref(), Some("Datos"));
        assert_eq!(partitions[1].attributes, Some(7));
    }

    #[test]
    fn skips_empty_entries() {
        let entries = [
            entry("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", 2048, 4095, ""),
            [0u8; 128],
        ];
        let (sector, array) = build_table(128, &entries);
        let header = parse_header(&sector).unwrap();
        let partitions = parse_entries(&header, &array, 512).unwrap();
        assert_eq!(partitions.len(), 1);
        assert_eq!(partitions[0].name, None);
    }

    #[test]
    fn rejects_bad_signature_and_crc() {
        let entries = [entry("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", 2048, 4095, "")];
        let (mut sector, _) = build_table(128, &entries);
        sector[0] = b'X';
        assert!(parse_header(&sector).is_err());

        let (mut sector, _) = build_table(128, &entries);
        sector[20] ^= 0xFF;
        assert!(parse_header(&sector).is_err());

        let (sector, mut array) = build_table(128, &entries);
        let header = parse_header(&sector).unwrap();
        array[100] ^= 0x01;
        assert!(parse_entries(&header, &array, 512).is_err());
    }

    #[test]
    fn serializes_and_reparses_entries() {
        let entries = vec![
            Some(GptEntry {
                type_guid: guid_bytes("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"),
                unique_guid: guid_bytes("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
                first_lba: 2048,
                last_lba: 4095,
                attributes: 1,
                name: "Datos".to_string(),
            }),
            None,
        ];
        let array = serialize_entries(&entries, 128).unwrap();
        let (mut sector, _) = build_table(128, &[entry(
            "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
            2048,
            4095,
            "",
        )]);
        // Patch the test header so its entry count/CRC matches the serialized array.
        sector[80..84].copy_from_slice(&2u32.to_le_bytes());
        sector[88..92].copy_from_slice(&crc32(&array).to_le_bytes());
        let mut hasher = Hasher::new();
        hasher.update(&sector[..16]);
        hasher.update(&[0u8; 4]);
        hasher.update(&sector[20..92]);
        let header_crc = hasher.finalize();
        sector[16..20].copy_from_slice(&header_crc.to_le_bytes());

        let header = parse_header(&sector).unwrap();
        let parsed = parse_raw_entries(&header, &array).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, 0);
        assert_eq!(parsed[0].1, entries[0].clone().unwrap());
    }

    #[test]
    fn guid_roundtrip() {
        let text = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
        let bytes = parse_guid(text).unwrap();
        assert_eq!(bytes, guid_bytes(text));
        assert_eq!(format_guid(&bytes), text);
        assert!(parse_guid("not-a-guid").is_none());
    }
}
