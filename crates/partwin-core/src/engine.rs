use std::path::PathBuf;

use crate::block::BlockDevice;
use crate::error::{Error, Result};
use crate::fs;
use crate::journal::WriteSession;
use crate::partition::gpt::GptEntry;
use crate::partition::mbr::MbrEntry;
use crate::partition::table::{
    self, DEFAULT_ALIGNMENT_BYTES, DEFAULT_MBR_TYPE, GptModel, MbrModel, TableModel,
};

const COPY_CHUNK_BYTES: usize = 1024 * 1024;

/// Parameters for creating a new partition.
#[derive(Debug, Clone)]
pub struct CreatePartitionOptions {
    pub size_bytes: u64,
    pub name: Option<String>,
    pub alignment_bytes: u64,
    pub gpt_type_guid: Option<[u8; 16]>,
    pub mbr_type: Option<u8>,
}

impl CreatePartitionOptions {
    pub fn new(size_bytes: u64) -> Self {
        Self {
            size_bytes,
            name: None,
            alignment_bytes: DEFAULT_ALIGNMENT_BYTES,
            gpt_type_guid: None,
            mbr_type: None,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_alignment(mut self, alignment_bytes: u64) -> Self {
        self.alignment_bytes = alignment_bytes;
        self
    }

    pub fn with_gpt_type_guid(mut self, type_guid: [u8; 16]) -> Self {
        self.gpt_type_guid = Some(type_guid);
        self
    }

    pub fn with_mbr_type(mut self, partition_type: u8) -> Self {
        self.mbr_type = Some(partition_type);
        self
    }
}

struct MovePlan {
    index: usize,
    old_first: u64,
    old_last: u64,
    new_first: u64,
    new_last: u64,
}

impl MovePlan {
    fn sector_count(&self) -> u64 {
        self.old_last - self.old_first + 1
    }
}

/// A journaled editing session over a disk partition table.
///
/// Every table modification is journaled. Bulk data movement is staged in
/// destination space before the table points at it. Call [`DiskEngine::commit`]
/// to make changes permanent; dropping or calling [`DiskEngine::rollback`]
/// restores the original partition table.
pub struct DiskEngine<'a> {
    session: WriteSession<'a>,
    sector_size: u32,
    total_sectors: u64,
    pub table: TableModel,
}

impl<'a> DiskEngine<'a> {
    pub fn open(device: &'a mut dyn BlockDevice, journal_path: Option<PathBuf>) -> Result<Self> {
        let sector_size = device.sector_size();
        let size_bytes = device.size_bytes();
        if size_bytes == 0 || !size_bytes.is_multiple_of(sector_size as u64) {
            return Err(Error::Operation(
                "device size must be a positive multiple of its sector size".into(),
            ));
        }
        let table = TableModel::read_from(device)?;
        let total_sectors = size_bytes / sector_size as u64;
        let session = WriteSession::begin(device, journal_path)?;
        Ok(Self {
            session,
            sector_size,
            total_sectors,
            table,
        })
    }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }

    pub fn total_sectors(&self) -> u64 {
        self.total_sectors
    }

    /// Creates a partition in the first fitting free region.
    ///
    /// Returns the 1-based partition number (table slot).
    pub fn create_partition(&mut self, options: &CreatePartitionOptions) -> Result<u32> {
        let ss = self.sector_size as u64;
        if options.size_bytes == 0 || !options.size_bytes.is_multiple_of(ss) {
            return Err(Error::Operation(
                "partition size must be a positive multiple of the sector size".into(),
            ));
        }
        if options.alignment_bytes < ss || !options.alignment_bytes.is_multiple_of(ss) {
            return Err(Error::Operation(
                "alignment must be a multiple of the sector size".into(),
            ));
        }

        let lbas = options.size_bytes / ss;
        let align_lbas = options.alignment_bytes / ss;

        let number = match &mut self.table {
            TableModel::Gpt(model) => {
                let first_usable = model.header.first_usable_lba;
                let last_usable = model.header.last_usable_lba;
                let occupied = gpt_occupied(model, None);
                let start = find_first_fit(&occupied, first_usable, last_usable, lbas, align_lbas)
                    .ok_or_else(|| {
                        Error::Operation(
                            "not enough contiguous free space for the requested partition".into(),
                        )
                    })?;
                let end = start
                    .checked_add(lbas - 1)
                    .ok_or_else(|| Error::Operation("partition LBA range overflow".into()))?;
                let slot = model
                    .entries
                    .iter()
                    .position(Option::is_none)
                    .ok_or_else(|| {
                        Error::Operation("no free GPT partition entry (all slots are used)".into())
                    })?;

                model.entries[slot] = Some(GptEntry {
                    type_guid: options
                        .gpt_type_guid
                        .unwrap_or_else(table::default_gpt_type),
                    unique_guid: table::new_guid(),
                    first_lba: start,
                    last_lba: end,
                    attributes: 0,
                    name: options.name.clone().unwrap_or_default(),
                });

                (slot + 1) as u32
            }
            TableModel::Mbr(model) => {
                let mbr_type = options.mbr_type.unwrap_or(DEFAULT_MBR_TYPE);
                if mbr_type == 0 || matches!(mbr_type, 0x05 | 0x0F | 0x85) {
                    return Err(Error::Operation(format!(
                        "unsupported MBR partition type 0x{mbr_type:02X}"
                    )));
                }
                if lbas > u32::MAX as u64 {
                    return Err(Error::Operation(
                        "partition is too large for an MBR partition table".into(),
                    ));
                }

                let range_start = align_lbas.max(1);
                let range_end = self
                    .total_sectors
                    .saturating_sub(1)
                    .min(u32::MAX as u64);
                let occupied = mbr_occupied(model, None);
                let start = find_first_fit(&occupied, range_start, range_end, lbas, align_lbas)
                    .ok_or_else(|| {
                        Error::Operation(
                            "not enough contiguous free space for the requested partition".into(),
                        )
                    })?;
                let slot = model
                    .raw
                    .entries
                    .iter()
                    .position(Option::is_none)
                    .ok_or_else(|| {
                        Error::Operation(
                            "no free primary partition slot in the MBR (4 slots available)".into(),
                        )
                    })?;

                model.raw.entries[slot] = Some(MbrEntry::new_lba(
                    mbr_type,
                    start as u32,
                    lbas as u32,
                ));

                (slot + 1) as u32
            }
        };

        self.flush_table()?;
        Ok(number)
    }

    /// Deletes a partition entry without touching the data it contained.
    pub fn delete_partition(&mut self, number: u32) -> Result<()> {
        if number == 0 {
            return Err(Error::Operation("partition number must be >= 1".into()));
        }
        let index = (number - 1) as usize;
        let removed = match &mut self.table {
            TableModel::Gpt(model) => model
                .entries
                .get_mut(index)
                .map(|slot| slot.take().is_some())
                .unwrap_or(false),
            TableModel::Mbr(model) => match model.raw.entries.get_mut(index) {
                Some(slot) => {
                    let existed = slot.is_some();
                    *slot = None;
                    existed
                }
                None => false,
            },
        };
        if !removed {
            return Err(Error::Operation(format!(
                "partition {number} does not exist"
            )));
        }
        self.flush_table()
    }

    /// Resizes a partition entry.
    ///
    /// This only updates the partition table. For filesystems, shrinking or
    /// growing them to match the new boundaries is a separate step (the
    /// filesystem must be resized before shrinking the partition entry, or
    /// after growing it).
    pub fn resize_partition(&mut self, number: u32, new_size_bytes: u64) -> Result<()> {
        let ss = self.sector_size as u64;
        if new_size_bytes == 0 || !new_size_bytes.is_multiple_of(ss) {
            return Err(Error::Operation(
                "new size must be a positive multiple of the sector size".into(),
            ));
        }
        if number == 0 {
            return Err(Error::Operation("partition number must be >= 1".into()));
        }
        let new_lbas = new_size_bytes / ss;
        let index = (number - 1) as usize;

        match &mut self.table {
            TableModel::Gpt(model) => {
                let last_usable = model.header.last_usable_lba;
                let first_usable = model.header.first_usable_lba;
                let first = {
                    let entry = model
                        .entries
                        .get(index)
                        .and_then(Option::as_ref)
                        .ok_or_else(|| {
                            Error::Operation(format!("partition {number} does not exist"))
                        })?;
                    entry.first_lba
                };
                let new_last = first
                    .checked_add(new_lbas - 1)
                    .ok_or_else(|| Error::Operation("partition LBA range overflow".into()))?;
                if first < first_usable || new_last > last_usable {
                    return Err(Error::Operation(
                        "new partition size lies outside the GPT usable area".into(),
                    ));
                }

                for (other_index, slot) in model.entries.iter().enumerate() {
                    if other_index == index {
                        continue;
                    }
                    if let Some(other) = slot
                        && ranges_overlap(first, new_last, other.first_lba, other.last_lba)
                    {
                        return Err(Error::Operation(format!(
                            "resizing partition {number} would overlap partition {}",
                            other_index + 1
                        )));
                    }
                }
                if let Some(entry) = model.entries[index].as_mut() {
                    entry.last_lba = new_last;
                }
            }
            TableModel::Mbr(model) => {
                if new_lbas > u32::MAX as u64 {
                    return Err(Error::Operation(
                        "partition is too large for an MBR partition table".into(),
                    ));
                }
                let first = {
                    let entry = model
                        .raw
                        .entries
                        .get(index)
                        .and_then(Option::as_ref)
                        .ok_or_else(|| {
                            Error::Operation(format!("partition {number} does not exist"))
                        })?;
                    entry.start_lba as u64
                };
                let new_end_exclusive = first
                    .checked_add(new_lbas)
                    .ok_or_else(|| Error::Operation("partition LBA range overflow".into()))?;
                if new_end_exclusive > self.total_sectors
                    || new_end_exclusive > u32::MAX as u64 + 1
                {
                    return Err(Error::Operation(
                        "new partition size lies outside the addressable disk area".into(),
                    ));
                }
                let new_last = new_end_exclusive - 1;

                for (other_index, slot) in model.raw.entries.iter().enumerate() {
                    if other_index == index {
                        continue;
                    }
                    if let Some(other) = slot {
                        let other_first = other.start_lba as u64;
                        let other_last = other_first + other.sector_count as u64 - 1;
                        if ranges_overlap(first, new_last, other_first, other_last) {
                            return Err(Error::Operation(format!(
                                "resizing partition {number} would overlap partition {}",
                                other_index + 1
                            )));
                        }
                    }
                }
                if let Some(entry) = model.raw.entries[index].as_mut() {
                    entry.sector_count = new_lbas as u32;
                }
            }
        }

        self.flush_table()
    }

    /// Moves a partition (and its raw contents) by `delta_bytes`.
    ///
    /// A positive delta moves the partition toward the end of the disk and a
    /// negative delta moves it toward the start. Data is copied sector-by-sector
    /// in the correct direction before the partition table is updated, so
    /// overlapping moves preserve the partition contents.
    ///
    /// Crash safety note: only the partition table writes are journaled. A crash
    /// during an overlapping move can leave the partition data partially
    /// overwritten, so system partitions should only be moved offline with a
    /// backup. Non-overlapping moves leave the source intact until the table is
    /// switched.
    ///
    /// NTFS volumes have their hidden-sectors field updated in both the primary
    /// and backup boot sectors before the table switch. FAT/exFAT relocation
    /// fixups are not implemented yet.
    pub fn move_partition(&mut self, number: u32, delta_bytes: i64) -> Result<()> {
        let ss = self.sector_size as u64;
        let delta_bytes_i128 = delta_bytes as i128;
        if delta_bytes_i128 % ss as i128 != 0 {
            return Err(Error::Operation(
                "move delta must be a multiple of the sector size".into(),
            ));
        }
        if number == 0 {
            return Err(Error::Operation("partition number must be >= 1".into()));
        }
        if delta_bytes == 0 {
            return Ok(());
        }

        let plan = self.plan_move(number, delta_bytes_i128 / ss as i128)?;

        copy_partition_data(
            &mut self.session,
            self.sector_size,
            plan.old_first,
            plan.new_first,
            plan.sector_count(),
        )?;

        let sector_size = self.sector_size as u64;
        let new_offset_bytes = plan
            .new_first
            .checked_mul(sector_size)
            .ok_or_else(|| Error::Operation("destination offset overflow".into()))?;
        let moved_size_bytes = plan
            .sector_count()
            .checked_mul(sector_size)
            .ok_or_else(|| Error::Operation("partition size overflow".into()))?;
        patch_moved_filesystem_boot_sectors(
            &mut self.session,
            self.sector_size,
            new_offset_bytes,
            moved_size_bytes,
            plan.new_first,
        )?;

        let sector_count = plan.sector_count();
        match &mut self.table {
            TableModel::Gpt(model) => {
                let entry = model.entries[plan.index]
                    .as_mut()
                    .expect("partition validated by plan_move");
                entry.first_lba = plan.new_first;
                entry.last_lba = plan.new_last;
            }
            TableModel::Mbr(model) => {
                let entry = model.raw.entries[plan.index]
                    .as_mut()
                    .expect("partition validated by plan_move");
                entry.start_lba = plan.new_first as u32;
                entry.sector_count = sector_count as u32;
            }
        }

        self.flush_table()
    }

    fn plan_move(&self, number: u32, delta_lbas: i128) -> Result<MovePlan> {
        let index = (number - 1) as usize;

        match &self.table {
            TableModel::Gpt(model) => {
                let entry = model
                    .entries
                    .get(index)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| Error::Operation(format!("partition {number} does not exist")))?;
                let old_first = entry.first_lba;
                let old_last = entry.last_lba;
                let new_first_i = old_first as i128 + delta_lbas;
                let new_last_i = new_first_i + (old_last - old_first) as i128;
                if new_first_i < model.header.first_usable_lba as i128
                    || new_last_i > model.header.last_usable_lba as i128
                    || new_first_i < 0
                {
                    return Err(Error::Operation(
                        "moved partition would leave the GPT usable area".into(),
                    ));
                }
                let new_first = new_first_i as u64;
                let new_last = new_last_i as u64;

                for (other_index, slot) in model.entries.iter().enumerate() {
                    if other_index == index {
                        continue;
                    }
                    if let Some(other) = slot
                        && ranges_overlap(new_first, new_last, other.first_lba, other.last_lba)
                    {
                        return Err(Error::Operation(format!(
                            "moving partition {number} would overlap partition {}",
                            other_index + 1
                        )));
                    }
                }

                Ok(MovePlan {
                    index,
                    old_first,
                    old_last,
                    new_first,
                    new_last,
                })
            }
            TableModel::Mbr(model) => {
                let entry = model
                    .raw
                    .entries
                    .get(index)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| Error::Operation(format!("partition {number} does not exist")))?;
                let old_first = entry.start_lba as u64;
                let old_last = old_first + entry.sector_count as u64 - 1;
                let new_first_i = old_first as i128 + delta_lbas;
                let new_last_i = new_first_i + (old_last - old_first) as i128;
                let max_lba = self
                    .total_sectors
                    .saturating_sub(1)
                    .min(u32::MAX as u64) as i128;
                if new_first_i < 1 || new_last_i > max_lba {
                    return Err(Error::Operation(
                        "moved partition would leave the addressable disk area".into(),
                    ));
                }
                let new_first = new_first_i as u64;
                let new_last = new_last_i as u64;

                for (other_index, slot) in model.raw.entries.iter().enumerate() {
                    if other_index == index {
                        continue;
                    }
                    if let Some(other) = slot {
                        let other_first = other.start_lba as u64;
                        let other_last = other_first + other.sector_count as u64 - 1;
                        if ranges_overlap(new_first, new_last, other_first, other_last) {
                            return Err(Error::Operation(format!(
                                "moving partition {number} would overlap partition {}",
                                other_index + 1
                            )));
                        }
                    }
                }

                Ok(MovePlan {
                    index,
                    old_first,
                    old_last,
                    new_first,
                    new_last,
                })
            }
        }
    }

    fn flush_table(&mut self) -> Result<()> {
        self.table.validate(self.total_sectors, self.sector_size)?;
        self.table
            .write(&mut self.session, self.total_sectors, self.sector_size)
    }

    /// Flushes the device and removes the journal, making the changes permanent.
    pub fn commit(self) -> Result<()> {
        self.session.commit()
    }

    /// Restores all journaled table sectors and discards the session.
    pub fn rollback(mut self) -> Result<()> {
        self.session.rollback()
    }
}

fn align_up(value: u64, alignment: u64) -> Option<u64> {
    if alignment == 0 {
        return None;
    }
    value.div_ceil(alignment).checked_mul(alignment)
}

fn find_first_fit(
    occupied: &[(u64, u64)],
    range_start: u64,
    range_end: u64,
    lbas_needed: u64,
    alignment_lbas: u64,
) -> Option<u64> {
    if lbas_needed == 0 || range_start > range_end {
        return None;
    }
    let mut candidate = align_up(range_start, alignment_lbas)?;
    let mut spans = occupied.to_vec();
    spans.sort_unstable_by_key(|&(start, _)| start);

    for (start, end) in spans {
        if candidate > range_end {
            return None;
        }
        if candidate.checked_add(lbas_needed - 1)? < start {
            return Some(candidate);
        }
        if candidate <= end {
            candidate = align_up(end.checked_add(1)?, alignment_lbas)?;
        }
    }

    if candidate.checked_add(lbas_needed - 1)? <= range_end {
        Some(candidate)
    } else {
        None
    }
}

fn ranges_overlap(a_first: u64, a_last: u64, b_first: u64, b_last: u64) -> bool {
    a_first <= b_last && b_first <= a_last
}

fn gpt_occupied(model: &GptModel, exclude: Option<usize>) -> Vec<(u64, u64)> {
    model
        .entries
        .iter()
        .enumerate()
        .filter_map(|(index, slot)| {
            if Some(index) == exclude {
                return None;
            }
            slot.as_ref().map(|entry| (entry.first_lba, entry.last_lba))
        })
        .collect()
}

fn mbr_occupied(model: &MbrModel, exclude: Option<usize>) -> Vec<(u64, u64)> {
    model
        .raw
        .entries
        .iter()
        .enumerate()
        .filter_map(|(index, slot)| {
            if Some(index) == exclude {
                return None;
            }
            slot.map(|entry| {
                let first = entry.start_lba as u64;
                (first, first + entry.sector_count as u64 - 1)
            })
        })
        .collect()
}

/// After moving raw partition data to its new location, updates filesystem
/// metadata that embeds the partition's start location.
///
/// - NTFS: hidden sectors in the primary and backup boot sectors.
/// - FAT12/16: hidden sectors in the primary boot sector.
/// - FAT32: hidden sectors in the primary and backup boot sectors.
/// - exFAT: partition offset in both boot regions and their boot checksums.
///
/// All copies are validated before the partition table is switched to the new
/// location.
fn patch_moved_filesystem_boot_sectors(
    session: &mut WriteSession<'_>,
    device_sector_size: u32,
    new_offset_bytes: u64,
    partition_size_bytes: u64,
    new_first_lba: u64,
) -> Result<()> {
    let dss = device_sector_size as u64;
    if !new_offset_bytes.is_multiple_of(dss) {
        return Err(Error::Operation(
            "destination partition offset is not aligned to the device sector size".into(),
        ));
    }
    if partition_size_bytes < dss * 2 {
        return Ok(());
    }

    let mut first_sector = vec![0u8; device_sector_size as usize];
    session.read_at(new_offset_bytes, &mut first_sector)?;
    let boot512 = &first_sector[..512];

    if let Ok(primary) = fs::ntfs::parse_boot_sector(boot512) {
        return patch_moved_ntfs(
            session,
            dss,
            new_offset_bytes,
            partition_size_bytes,
            &primary,
            &mut first_sector,
        );
    }
    if let Ok(primary) = fs::exfat::parse_boot_sector(boot512) {
        return patch_moved_exfat(
            session,
            dss,
            new_offset_bytes,
            partition_size_bytes,
            &primary,
        );
    }
    if let Ok(primary) = fs::fat::parse_boot_sector(boot512) {
        return patch_moved_fat(
            session,
            dss,
            new_offset_bytes,
            partition_size_bytes,
            &primary,
            &mut first_sector,
        );
    }

    // Keep the destination LBA available for future filesystem fixups.
    let _ = new_first_lba;
    Ok(())
}

fn patch_moved_ntfs(
    session: &mut WriteSession<'_>,
    dss: u64,
    new_offset_bytes: u64,
    partition_size_bytes: u64,
    primary: &fs::ntfs::NtfsBootSector,
    first_sector: &mut [u8],
) -> Result<()> {
    let bytes_per_sector = primary.bytes_per_sector as u64;
    let hidden_sectors = u32::try_from(new_offset_bytes / bytes_per_sector).unwrap_or(0);
    fs::ntfs::set_hidden_sectors(&mut first_sector[..512], hidden_sectors)?;
    session.write_raw(new_offset_bytes, first_sector)?;

    if partition_size_bytes < bytes_per_sector * 2 {
        return Err(Error::Operation(
            "NTFS partition is too small to contain a backup boot sector".into(),
        ));
    }
    let backup_offset = new_offset_bytes + partition_size_bytes - bytes_per_sector;
    let aligned_start = backup_offset / dss * dss;
    let within = (backup_offset - aligned_start) as usize;
    let read_len = (within as u64 + 512).div_ceil(dss) * dss;
    let mut backup_buffer = vec![0u8; read_len as usize];
    session.read_at(aligned_start, &mut backup_buffer)?;

    let backup_slice = &backup_buffer[within..within + 512];
    let backup = fs::ntfs::parse_boot_sector(backup_slice).map_err(|err| {
        Error::Operation(format!(
            "NTFS backup boot sector at the end of the partition is invalid: {err}"
        ))
    })?;
    if !fs::ntfs::same_volume(primary, &backup) {
        return Err(Error::Operation(
            "NTFS backup boot sector does not match the primary boot sector".into(),
        ));
    }
    fs::ntfs::set_hidden_sectors(
        &mut backup_buffer[within..within + 512],
        hidden_sectors,
    )?;
    session.write_raw(aligned_start, &backup_buffer)?;

    session.flush_device()?;
    Ok(())
}

fn patch_region(
    session: &mut WriteSession<'_>,
    device_sector_size: u64,
    abs_offset: u64,
    len: usize,
    patch: impl FnOnce(&mut [u8]) -> Result<()>,
) -> Result<()> {
    let aligned_start = abs_offset / device_sector_size * device_sector_size;
    let within = (abs_offset - aligned_start) as usize;
    let total_len = (within + len).div_ceil(device_sector_size as usize)
        * device_sector_size as usize;
    let mut buffer = vec![0u8; total_len];
    session.read_at(aligned_start, &mut buffer)?;
    patch(&mut buffer[within..within + len])?;
    session.write_raw(aligned_start, &buffer)?;
    Ok(())
}

fn patch_moved_fat(
    session: &mut WriteSession<'_>,
    dss: u64,
    new_offset_bytes: u64,
    partition_size_bytes: u64,
    primary: &fs::fat::FatBootSector,
    first_sector: &mut [u8],
) -> Result<()> {
    let bytes_per_sector = primary.bytes_per_sector as u64;
    let hidden_sectors = u32::try_from(new_offset_bytes / bytes_per_sector)
        .map_err(|_| Error::Operation("FAT hidden sectors exceed the 32-bit field".into()))?;
    fs::fat::set_hidden_sectors(&mut first_sector[..512], hidden_sectors)?;
    session.write_raw(new_offset_bytes, first_sector)?;

    if let Some(backup_sector) = primary.backup_boot_sector_sector() {
        let backup_offset = new_offset_bytes + backup_sector * bytes_per_sector;
        if backup_offset + 512 <= new_offset_bytes + partition_size_bytes {
            patch_region(session, dss, backup_offset, 512, |buffer| {
                let backup = fs::fat::parse_boot_sector(buffer).map_err(|err| {
                    Error::Operation(format!(
                        "FAT32 backup boot sector is invalid: {err}"
                    ))
                })?;
                if !fs::fat::same_volume(primary, &backup) {
                    return Err(Error::Operation(
                        "FAT32 backup boot sector does not match the primary boot sector"
                            .into(),
                    ));
                }
                fs::fat::set_hidden_sectors(buffer, hidden_sectors)
            })?;
        }
    }

    session.flush_device()?;
    Ok(())
}

fn patch_moved_exfat(
    session: &mut WriteSession<'_>,
    dss: u64,
    new_offset_bytes: u64,
    partition_size_bytes: u64,
    primary: &fs::exfat::ExfatBootSector,
) -> Result<()> {
    let bps = primary.bytes_per_sector() as usize;
    let region_len = 24 * bps;
    if partition_size_bytes < region_len as u64 {
        return Err(Error::Operation(
            "exFAT partition is too small for the boot regions".into(),
        ));
    }
    if !region_len.is_multiple_of(dss as usize) {
        return Err(Error::Operation(
            "exFAT boot region is not aligned to the device sector size".into(),
        ));
    }

    let mut region = vec![0u8; region_len];
    session.read_at(new_offset_bytes, &mut region)?;
    let (primary_region, backup_region) = region.split_at_mut(12 * bps);

    fs::exfat::verify_boot_region_checksum(primary_region, bps)?;
    fs::exfat::verify_boot_region_checksum(backup_region, bps)?;
    let backup_boot = fs::exfat::parse_boot_sector(&backup_region[..512]).map_err(|err| {
        Error::Operation(format!("exFAT backup boot sector is invalid: {err}"))
    })?;
    if !fs::exfat::same_volume(primary, &backup_boot) {
        return Err(Error::Operation(
            "exFAT backup boot sector does not match the primary boot sector".into(),
        ));
    }

    let new_partition_offset = new_offset_bytes / bps as u64;
    fs::exfat::set_partition_offset(&mut primary_region[..512], new_partition_offset)?;
    fs::exfat::set_partition_offset(&mut backup_region[..512], new_partition_offset)?;
    fs::exfat::write_boot_region_checksum(primary_region, bps)?;
    fs::exfat::write_boot_region_checksum(backup_region, bps)?;

    session.write_raw(new_offset_bytes, &region)?;
    session.flush_device()?;
    Ok(())
}
fn copy_partition_data(
    session: &mut WriteSession<'_>,
    sector_size: u32,
    old_first_lba: u64,
    new_first_lba: u64,
    sector_count: u64,
) -> Result<()> {
    if old_first_lba == new_first_lba || sector_count == 0 {
        return Ok(());
    }

    let ss = sector_size as u64;
    let old_offset = old_first_lba
        .checked_mul(ss)
        .ok_or_else(|| Error::Operation("source offset overflow".into()))?;
    let new_offset = new_first_lba
        .checked_mul(ss)
        .ok_or_else(|| Error::Operation("destination offset overflow".into()))?;
    let size_bytes = sector_count
        .checked_mul(ss)
        .ok_or_else(|| Error::Operation("partition size overflow".into()))?;

    let chunk_size = (COPY_CHUNK_BYTES / sector_size as usize).max(1) * sector_size as usize;
    let mut buffer = vec![0u8; chunk_size];

    if new_offset > old_offset {
        // Moving toward the end: copy backwards so source sectors are read
        // before they can be overwritten by the shifted destination.
        let mut remaining = size_bytes;
        while remaining > 0 {
            let chunk = remaining.min(chunk_size as u64) as usize;
            let src = old_offset + remaining - chunk as u64;
            let dst = new_offset + remaining - chunk as u64;
            session.read_at(src, &mut buffer[..chunk])?;
            session.write_raw(dst, &buffer[..chunk])?;
            remaining -= chunk as u64;
        }
    } else {
        // Moving toward the start: copy forwards.
        let mut copied = 0u64;
        while copied < size_bytes {
            let chunk = (size_bytes - copied).min(chunk_size as u64) as usize;
            let src = old_offset + copied;
            let dst = new_offset + copied;
            session.read_at(src, &mut buffer[..chunk])?;
            session.write_raw(dst, &buffer[..chunk])?;
            copied += chunk as u64;
        }
    }

    session.flush_device()?;
    Ok(())
}
