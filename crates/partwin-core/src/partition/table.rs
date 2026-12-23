use uuid::Uuid;

use super::gpt::{
    self, DEFAULT_ENTRY_COUNT, DEFAULT_ENTRY_SIZE, GPT_SIGNATURE, GptEntry, GptHeader,
};
use super::mbr::{self, MbrEntry, MbrRaw};
use super::{GptTable, MbrTable, PartitionInfo, PartitionTable};
use crate::block::BlockDevice;
use crate::error::{Error, Result};
use crate::journal::WriteSession;

pub const BASIC_DATA_GUID: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";

pub(crate) fn new_guid() -> [u8; 16] {
    Uuid::new_v4().to_bytes_le()
}

#[derive(Debug, Clone)]
pub struct GptModel {
    pub header: GptHeader,
    pub entries: Vec<Option<GptEntry>>,
}

#[derive(Debug, Clone)]
pub struct MbrModel {
    pub raw: MbrRaw,
}

#[derive(Debug, Clone)]
pub enum TableModel {
    Gpt(GptModel),
    Mbr(Box<MbrModel>),
}

impl GptModel {
    /// Creates an empty GPT layout for a disk of `device_size` bytes.
    pub fn format(device_size: u64, sector_size: u32) -> Result<Self> {
        let ss = sector_size as u64;
        if device_size == 0 || !device_size.is_multiple_of(ss) {
            return Err(Error::Operation(
                "device size must be a positive multiple of the sector size".into(),
            ));
        }
        let total_lbas = device_size / ss;
        let array_bytes = (DEFAULT_ENTRY_COUNT * DEFAULT_ENTRY_SIZE) as u64;
        let array_sectors = array_bytes.div_ceil(ss);

        let first_usable_lba = 2 + array_sectors;
        if total_lbas <= 2 * (array_sectors + 1) + 1 {
            return Err(Error::Operation(format!(
                "device is too small for GPT ({total_lbas} sectors)"
            )));
        }
        let backup_lba = total_lbas - 1;
        let backup_entries_lba = backup_lba - array_sectors;
        let last_usable_lba = backup_entries_lba - 1;

        let header = GptHeader {
            revision: 0x0001_0000,
            header_size: 92,
            current_lba: 1,
            backup_lba,
            first_usable_lba,
            last_usable_lba,
            disk_guid: new_guid(),
            partition_entry_lba: 2,
            num_partition_entries: DEFAULT_ENTRY_COUNT,
            size_of_partition_entry: DEFAULT_ENTRY_SIZE,
            partition_entry_array_crc32: 0,
        };

        Ok(Self {
            entries: vec![None; DEFAULT_ENTRY_COUNT as usize],
            header,
        })
    }

    pub fn read_from(device: &mut dyn BlockDevice) -> Result<Self> {
        let ss = device.sector_size();
        if device.size_bytes() < ss as u64 * 2 {
            return Err(Error::InvalidTable("device is too small for GPT".into()));
        }

        let mut header_sector = vec![0u8; ss as usize];
        device.read_at(ss as u64, &mut header_sector)?;
        let header = gpt::parse_header(&header_sector)?;

        let array_len = gpt::entry_array_len(&header)?;
        let array_offset = header
            .partition_entry_lba
            .checked_mul(ss as u64)
            .ok_or_else(|| Error::InvalidTable("GPT entry array offset overflow".into()))?;
        let array_end = array_offset
            .checked_add(array_len as u64)
            .ok_or_else(|| Error::InvalidTable("GPT entry array size overflow".into()))?;
        if array_end > device.size_bytes() {
            return Err(Error::InvalidTable(
                "GPT entry array extends beyond the end of the device".into(),
            ));
        }

        let mut array = vec![0u8; array_len];
        device.read_at(array_offset, &mut array)?;
        let raw_entries = gpt::parse_raw_entries(&header, &array)?;

        let mut entries = vec![None; header.num_partition_entries as usize];
        for (slot, entry) in raw_entries {
            if let Some(target) = entries.get_mut(slot) {
                *target = Some(entry);
            }
        }

        Ok(Self { header, entries })
    }

    fn entries_padded(&self, sector_size: u32) -> Result<Vec<u8>> {
        if self.entries.len() != self.header.num_partition_entries as usize {
            return Err(Error::InvalidTable(format!(
                "GPT model has {} slots but header declares {}",
                self.entries.len(),
                self.header.num_partition_entries
            )));
        }
        let mut bytes = gpt::serialize_entries(&self.entries, self.header.size_of_partition_entry)?;
        let pad = bytes.len().div_ceil(sector_size as usize) * sector_size as usize;
        bytes.resize(pad, 0);
        Ok(bytes)
    }

    fn backup_entries_lba(&self, sector_size: u32) -> Result<u64> {
        let array_len = gpt::entry_array_len(&self.header)?;
        let array_sectors = array_len.div_ceil(sector_size as usize) as u64;
        self.header
            .backup_lba
            .checked_sub(array_sectors)
            .ok_or_else(|| Error::InvalidTable("invalid GPT backup entry LBA".into()))
    }

    pub fn write(
        &self,
        session: &mut WriteSession<'_>,
        total_sectors: u64,
        sector_size: u32,
    ) -> Result<()> {
        let entries = self.entries_padded(sector_size)?;
        let entries_crc = gpt::crc32(&entries[..gpt::entry_array_len(&self.header)?]);
        let backup_entries_lba = self.backup_entries_lba(sector_size)?;

        let primary_header = gpt::build_header_sector(
            sector_size as usize,
            self.header.revision,
            self.header.header_size,
            1,
            self.header.backup_lba,
            self.header.first_usable_lba,
            self.header.last_usable_lba,
            self.header.disk_guid,
            self.header.partition_entry_lba,
            self.header.num_partition_entries,
            self.header.size_of_partition_entry,
            entries_crc,
        )?;
        let backup_header = gpt::build_header_sector(
            sector_size as usize,
            self.header.revision,
            self.header.header_size,
            self.header.backup_lba,
            1,
            self.header.first_usable_lba,
            self.header.last_usable_lba,
            self.header.disk_guid,
            backup_entries_lba,
            self.header.num_partition_entries,
            self.header.size_of_partition_entry,
            entries_crc,
        )?;

        // Protective MBR (LBA 0).
        let protective = mbr::protective_mbr(sector_size as usize, total_sectors);
        session.write_at(0, &protective)?;

        // Primary entry array.
        let primary_entries_offset = self
            .header
            .partition_entry_lba
            .checked_mul(sector_size as u64)
            .ok_or_else(|| Error::InvalidTable("GPT entry array offset overflow".into()))?;
        session.write_at(primary_entries_offset, &entries)?;

        // Backup entry array and backup header.
        let backup_entries_offset = backup_entries_lba
            .checked_mul(sector_size as u64)
            .ok_or_else(|| Error::InvalidTable("GPT backup entry offset overflow".into()))?;
        session.write_at(backup_entries_offset, &entries)?;
        let backup_header_offset = self
            .header
            .backup_lba
            .checked_mul(sector_size as u64)
            .ok_or_else(|| Error::InvalidTable("GPT backup header offset overflow".into()))?;
        session.write_at(backup_header_offset, &backup_header)?;

        // Primary header last, so an interrupted update never leaves the
        // primary header pointing at entries that were not written yet.
        session.write_at(sector_size as u64, &primary_header)?;

        Ok(())
    }

    pub fn validate(&self, total_sectors: u64, sector_size: u32) -> Result<()> {
        let header = &self.header;
        if header.num_partition_entries as usize != self.entries.len() {
            return Err(Error::InvalidTable(
                "GPT entry count does not match header".into(),
            ));
        }
        if header.backup_lba != total_sectors.saturating_sub(1) {
            return Err(Error::InvalidTable(format!(
                "GPT backup header LBA {} is not the last LBA {}",
                header.backup_lba,
                total_sectors.saturating_sub(1)
            )));
        }
        if header.first_usable_lba > header.last_usable_lba {
            return Err(Error::InvalidTable(
                "GPT usable LBA range is inverted".into(),
            ));
        }

        let array_len = gpt::entry_array_len(header)?;
        let array_sectors = array_len.div_ceil(sector_size as usize) as u64;
        let primary_entries_end = header
            .partition_entry_lba
            .checked_add(array_sectors)
            .ok_or_else(|| Error::InvalidTable("GPT primary entry range overflow".into()))?;
        if header.first_usable_lba < primary_entries_end {
            return Err(Error::InvalidTable(
                "GPT partitions overlap the primary entry array".into(),
            ));
        }
        let backup_entries_lba = self.backup_entries_lba(sector_size)?;
        if header.last_usable_lba >= backup_entries_lba {
            return Err(Error::InvalidTable(
                "GPT partitions overlap the backup entry array".into(),
            ));
        }
        if backup_entries_lba <= header.partition_entry_lba {
            return Err(Error::InvalidTable(
                "GPT backup entry array overlaps the primary entry array".into(),
            ));
        }

        let mut spans: Vec<(u64, u64, usize)> = Vec::new();
        for (index, slot) in self.entries.iter().enumerate() {
            let Some(entry) = slot else {
                continue;
            };
            if entry.type_guid.iter().all(|&b| b == 0) {
                return Err(Error::InvalidTable(format!(
                    "GPT entry {} has an empty type GUID",
                    index + 1
                )));
            }
            if entry.last_lba < entry.first_lba {
                return Err(Error::InvalidTable(format!(
                    "GPT entry {} has an inverted LBA range",
                    index + 1
                )));
            }
            if entry.first_lba < header.first_usable_lba || entry.last_lba > header.last_usable_lba
            {
                return Err(Error::Operation(format!(
                    "partition {} lies outside the GPT usable area",
                    index + 1
                )));
            }
            spans.push((entry.first_lba, entry.last_lba, index));
        }

        spans.sort_unstable_by_key(|&(start, _, _)| start);
        for pair in spans.windows(2) {
            let (_, prev_end, prev_index) = pair[0];
            let (next_start, _, next_index) = pair[1];
            if prev_end >= next_start {
                return Err(Error::Operation(format!(
                    "partitions {} and {} overlap",
                    prev_index + 1,
                    next_index + 1
                )));
            }
        }

        Ok(())
    }
}

impl MbrModel {
    pub fn format() -> Self {
        let bytes = Uuid::new_v4().to_bytes_le();
        let mut disk_signature = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        if disk_signature == 0 {
            disk_signature = 1;
        }
        Self {
            raw: MbrRaw {
                boot_code: [0u8; 440],
                disk_signature,
                entries: [None; 4],
            },
        }
    }

    pub fn read_from(device: &mut dyn BlockDevice) -> Result<Self> {
        let ss = device.sector_size() as usize;
        let mut sector = vec![0u8; ss];
        device.read_at(0, &mut sector)?;
        let raw = mbr::parse_raw(&sector)
            .ok_or_else(|| Error::InvalidTable("missing MBR boot signature".into()))?;
        Ok(Self { raw })
    }

    pub fn write(&self, session: &mut WriteSession<'_>, sector_size: u32) -> Result<()> {
        let sector = mbr::serialize(&self.raw, sector_size as usize);
        session.write_at(0, &sector)
    }

    pub fn validate(&self, total_sectors: u64) -> Result<()> {
        let mut spans: Vec<(u64, u64, usize)> = Vec::new();
        for (index, slot) in self.raw.entries.iter().enumerate() {
            let Some(entry) = slot else {
                continue;
            };
            if matches!(entry.partition_type, 0x05 | 0x0F | 0x85) {
                return Err(Error::Unsupported(
                    "disks with extended MBR partitions are not supported yet".into(),
                ));
            }
            if entry.start_lba == 0 || entry.sector_count == 0 {
                return Err(Error::Operation(format!(
                    "partition {} has an empty LBA range",
                    index + 1
                )));
            }
            let start = entry.start_lba as u64;
            let end = start + entry.sector_count as u64; // exclusive
            if end > total_sectors {
                return Err(Error::Operation(format!(
                    "partition {} extends beyond the end of the disk",
                    index + 1
                )));
            }
            spans.push((start, end, index));
        }

        spans.sort_unstable_by_key(|&(start, _, _)| start);
        for pair in spans.windows(2) {
            let (_, prev_end, prev_index) = pair[0];
            let (next_start, _, next_index) = pair[1];
            if prev_end > next_start {
                return Err(Error::Operation(format!(
                    "partitions {} and {} overlap",
                    prev_index + 1,
                    next_index + 1
                )));
            }
        }

        Ok(())
    }
}

impl TableModel {
    /// Creates an empty GPT layout for a device of `device_size` bytes.
    pub fn format_gpt(device_size: u64, sector_size: u32) -> Result<Self> {
        Ok(TableModel::Gpt(GptModel::format(device_size, sector_size)?))
    }

    /// Creates an empty MBR layout.
    pub fn format_mbr() -> Self {
        TableModel::Mbr(Box::new(MbrModel::format()))
    }

    pub fn read_from(device: &mut dyn BlockDevice) -> Result<Self> {
        let ss = device.sector_size();
        let size = device.size_bytes();
        if size >= ss as u64 * 2 {
            let mut header_sector = vec![0u8; ss as usize];
            device.read_at(ss as u64, &mut header_sector)?;
            if &header_sector[..8] == GPT_SIGNATURE {
                return Ok(TableModel::Gpt(GptModel::read_from(device)?));
            }
        }
        if size < ss as u64 {
            return Err(Error::InvalidTable("device is smaller than one sector".into()));
        }
        Ok(TableModel::Mbr(Box::new(MbrModel::read_from(device)?)))
    }

    pub fn write(
        &self,
        session: &mut WriteSession<'_>,
        total_sectors: u64,
        sector_size: u32,
    ) -> Result<()> {
        match self {
            TableModel::Gpt(model) => model.write(session, total_sectors, sector_size),
            TableModel::Mbr(model) => model.write(session, sector_size),
        }
    }

    pub fn validate(&self, total_sectors: u64, sector_size: u32) -> Result<()> {
        match self {
            TableModel::Gpt(model) => model.validate(total_sectors, sector_size),
            TableModel::Mbr(model) => model.validate(total_sectors),
        }
    }

    /// Returns normalized partitions for display or tests.
    pub fn partitions(&self, sector_size: u32) -> Vec<PartitionInfo> {
        let ss = sector_size as u64;
        match self {
            TableModel::Gpt(model) => model
                .entries
                .iter()
                .enumerate()
                .filter_map(|(index, slot)| {
                    let entry = slot.as_ref()?;
                    let type_id = entry.type_id();
                    Some(PartitionInfo {
                        number: (index + 1) as u32,
                        offset_bytes: entry.first_lba * ss,
                        size_bytes: (entry.last_lba - entry.first_lba + 1) * ss,
                        type_name: type_name_for_gpt(&type_id).map(str::to_owned),
                        type_id,
                        name: if entry.name.is_empty() {
                            None
                        } else {
                            Some(entry.name.clone())
                        },
                        unique_id: Some(entry.unique_id()),
                        attributes: Some(entry.attributes),
                        active: None,
                    })
                })
                .collect(),
            TableModel::Mbr(model) => model
                .raw
                .entries
                .iter()
                .enumerate()
                .filter_map(|(index, slot)| {
                    let entry = slot.as_ref()?;
                    Some(PartitionInfo {
                        number: (index + 1) as u32,
                        offset_bytes: entry.start_lba as u64 * ss,
                        size_bytes: entry.sector_count as u64 * ss,
                        type_id: format!("0x{:02X}", entry.partition_type),
                        type_name: mbr::type_name(entry.partition_type).map(str::to_owned),
                        name: None,
                        unique_id: None,
                        attributes: None,
                        active: Some(entry.boot_indicator == 0x80),
                    })
                })
                .collect(),
        }
    }

    /// Converts the model into the read-only display representation.
    pub fn to_partition_table(&self, sector_size: u32) -> PartitionTable {
        let partitions = self.partitions(sector_size);
        match self {
            TableModel::Gpt(model) => PartitionTable::Gpt(GptTable {
                disk_guid: gpt::format_guid(&model.header.disk_guid),
                first_usable_lba: model.header.first_usable_lba,
                last_usable_lba: model.header.last_usable_lba,
                partitions,
            }),
            TableModel::Mbr(model) => PartitionTable::Mbr(MbrTable {
                disk_signature: model.raw.disk_signature,
                partitions,
            }),
        }
    }
}

fn type_name_for_gpt(guid: &str) -> Option<&'static str> {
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

/// Default MBR partition type for newly created primary partitions.
pub const DEFAULT_MBR_TYPE: u8 = 0x07;

/// Default 1 MiB alignment.
pub const DEFAULT_ALIGNMENT_BYTES: u64 = 1024 * 1024;

/// Entry used by operations when the caller doesn't specify a type.
pub fn default_gpt_type() -> [u8; 16] {
    gpt::parse_guid(BASIC_DATA_GUID).expect("valid built-in GPT type GUID")
}

pub fn new_mbr_entry(partition_type: u8, start_lba: u32, sector_count: u32) -> MbrEntry {
    MbrEntry::new_lba(partition_type, start_lba, sector_count)
}
