use std::path::{Path, PathBuf};

use crate::block::BlockDevice;
use crate::error::{Error, Result};
use crate::fs;
use crate::journal::WriteSession;
use crate::move_plan::{self, MovePlan};
use crate::partition::convert;
use crate::partition::gpt::{GptEntry, GptHeader};
use crate::partition::mbr::MbrEntry;
use crate::partition::table::{
    self, DEFAULT_ALIGNMENT_BYTES, DEFAULT_MBR_TYPE, GptModel, MbrModel, TableModel,
};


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

/// Metadata-only changes to an existing partition entry.
#[derive(Debug, Clone, Default)]
pub struct PartitionMetadataUpdate {
    /// GPT partition name (empty clears it). Not valid for MBR.
    pub name: Option<String>,
    /// GPT partition type GUID. Not valid for MBR.
    pub gpt_type_guid: Option<[u8; 16]>,
    /// GPT attribute flags. Not valid for MBR.
    pub attributes: Option<u64>,
    /// MBR partition type byte (for example 0x07 or 0x17). Not valid for GPT.
    pub mbr_type: Option<u8>,
    /// MBR active/bootable flag. Setting `true` clears the flag on other entries.
    pub active: Option<bool>,
}

struct MovePlanLba {
    index: usize,
    old_first: u64,
    old_last: u64,
    new_first: u64,
    new_last: u64,
}

impl MovePlanLba {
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
    journal_path: Option<PathBuf>,
    move_plan_journal: Option<PathBuf>,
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
        let journal_for_move = journal_path.clone();
        let session = WriteSession::begin(device, journal_path)?;
        Ok(Self {
            session,
            sector_size,
            total_sectors,
            journal_path: journal_for_move,
            move_plan_journal: None,
            table,
        })
    }

    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }

    pub fn total_sectors(&self) -> u64 {
        self.total_sectors
    }

    /// Converts the partition table between MBR and GPT without moving or
    /// resizing partitions. Partition data is preserved; GPT names, unique
    /// GUIDs and non-boot attributes are regenerated or lost on conversion.
    ///
    /// The source table is validated first (protective MBR, GPT backup header
    /// and entry array, MBR extended/unsupported types) and all changes are
    /// journaled so a rollback restores the original scheme.
    pub fn convert_partition_table(
        &mut self,
        scheme: &str,
    ) -> Result<convert::ConversionOutcome> {
        let target = convert::normalize_scheme(scheme)?;
        let from = convert::scheme_label(&self.table);
        if from == target {
            return Err(Error::Operation(format!(
                "el disco ya usa el esquema {}",
                target.to_uppercase()
            )));
        }

        let total_sectors = self.total_sectors;
        let sector_size = self.sector_size;
        let snapshot = self.table.clone();
        convert::validate_source(
            &snapshot,
            |offset, buffer| self.session.read_at(offset, buffer),
            total_sectors,
            sector_size,
        )?;
        let new_table = convert::convert_table(&snapshot, target, total_sectors, sector_size)?;
        new_table.validate(total_sectors, sector_size)?;

        if let TableModel::Gpt(model) = &snapshot {
            let header = model.header.clone();
            clear_gpt_metadata(&mut self.session, &header, sector_size)?;
        }
        new_table.write(&mut self.session, total_sectors, sector_size)?;
        let partitions = new_table.partitions(sector_size).len();
        self.table = new_table;
        Ok(convert::ConversionOutcome {
            from,
            to: target,
            partitions,
        })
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

    /// Updates partition metadata (name, type, attributes, active flag) without
    /// touching partition contents or filesystem metadata.
    pub fn update_partition_metadata(
        &mut self,
        number: u32,
        update: &PartitionMetadataUpdate,
    ) -> Result<()> {
        if number == 0 {
            return Err(Error::Operation("partition number must be >= 1".into()));
        }
        let index = (number - 1) as usize;
        let mut changed = false;

        match &mut self.table {
            TableModel::Gpt(model) => {
                if update.mbr_type.is_some() || update.active.is_some() {
                    return Err(Error::Operation(
                        "mbr_type/active solo son válidos para tablas MBR".into(),
                    ));
                }
                let entry = model
                    .entries
                    .get_mut(index)
                    .and_then(Option::as_mut)
                    .ok_or_else(|| {
                        Error::Operation(format!("partition {number} does not exist"))
                    })?;
                if let Some(name) = &update.name {
                    if name.encode_utf16().count() > 36 {
                        return Err(Error::Operation(
                            "el nombre GPT no puede superar 36 unidades UTF-16".into(),
                        ));
                    }
                    if entry.name != *name {
                        entry.name = name.clone();
                        changed = true;
                    }
                }
                if let Some(guid) = update.gpt_type_guid {
                    if guid.iter().all(|&byte| byte == 0) {
                        return Err(Error::Operation(
                            "el GUID de tipo GPT no puede estar vacío".into(),
                        ));
                    }
                    if entry.type_guid != guid {
                        entry.type_guid = guid;
                        changed = true;
                    }
                }
                if let Some(attributes) = update.attributes
                    && entry.attributes != attributes
                {
                    entry.attributes = attributes;
                    changed = true;
                }
            }
            TableModel::Mbr(model) => {
                if update.name.is_some()
                    || update.gpt_type_guid.is_some()
                    || update.attributes.is_some()
                {
                    return Err(Error::Operation(
                        "name/gpt_type_guid/attributes solo son válidos para tablas GPT"
                            .into(),
                    ));
                }
                if model.raw.entries.get(index).and_then(Option::as_ref).is_none() {
                    return Err(Error::Operation(format!(
                        "partition {number} does not exist"
                    )));
                }
                if let Some(partition_type) = update.mbr_type {
                    if partition_type == 0 {
                        return Err(Error::Operation(
                            "el tipo de partición MBR no puede ser 0".into(),
                        ));
                    }
                    let entry = model.raw.entries[index].as_mut().unwrap();
                    if entry.partition_type != partition_type {
                        entry.partition_type = partition_type;
                        changed = true;
                    }
                }
                if let Some(active) = update.active {
                    let currently_active =
                        model.raw.entries[index].as_ref().unwrap().boot_indicator == 0x80;
                    if active && !currently_active {
                        for (other_index, slot) in model.raw.entries.iter_mut().enumerate() {
                            if other_index == index {
                                continue;
                            }
                            if let Some(other) = slot
                                && other.boot_indicator == 0x80
                            {
                                other.boot_indicator = 0;
                            }
                        }
                        model.raw.entries[index].as_mut().unwrap().boot_indicator = 0x80;
                        changed = true;
                    } else if !active && currently_active {
                        model.raw.entries[index].as_mut().unwrap().boot_indicator = 0;
                        changed = true;
                    }
                }
            }
        }

        if changed {
            self.flush_table()?;
        }
        Ok(())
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
        let Some(journal_path) = self.journal_path.clone() else {
            return Err(Error::Operation(
                "moving a partition requires a journal path for crash-safe redo".into(),
            ));
        };
        let (move_path, staging_path) = move_plan::move_paths(&journal_path);
        let _ = std::fs::remove_file(&staging_path);
        let chunk_size = ((1024 * 1024 / self.sector_size as usize).max(1)
            * self.sector_size as usize) as u64;
        let mut copy_plan = MovePlan::new(
            plan.index as u32,
            plan.old_first,
            plan.old_last,
            plan.new_first,
            plan.new_last,
            self.sector_size,
            chunk_size,
        )?;
        copy_plan.save_atomic(&move_path)?;
        move_plan::run_move_copy(
            self.session.device_mut(),
            &mut copy_plan,
            &move_path,
            &staging_path,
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

        update_table_entry_after_move(
            &mut self.table,
            plan.index,
            plan.new_first,
            plan.new_last,
        )?;
        self.flush_table()?;
        self.move_plan_journal = Some(journal_path);
        Ok(())
    }
    fn plan_move(&self, number: u32, delta_lbas: i128) -> Result<MovePlanLba> {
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

                Ok(MovePlanLba {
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

                Ok(MovePlanLba {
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
        let move_plan_journal = self.move_plan_journal.clone();
        self.session.commit()?;
        if let Some(journal_path) = move_plan_journal {
            move_plan::remove_move_files(&journal_path);
        }
        Ok(())
    }

    /// Restores all journaled table sectors and discards the session.
    ///
    /// If a partition move completed its data copy, its redo plan is kept on
    /// disk so a later recovery can finish the move safely.
    pub fn rollback(mut self) -> Result<()> {
        self.session.rollback()
    }
}

/// Zeroes the GPT primary/backup headers and entry arrays after a successful
/// GPT-to-MBR conversion so no stale GPT structures remain on the disk.
fn clear_gpt_metadata(
    session: &mut WriteSession<'_>,
    header: &GptHeader,
    sector_size: u32,
) -> Result<()> {
    let ss = sector_size as u64;
    let array_len = crate::partition::gpt::entry_array_len(header)?;
    let array_sectors = (array_len as u64).div_ceil(ss);
    let zero_sector = vec![0u8; sector_size as usize];
    let zero_array = vec![0u8; (array_sectors * ss) as usize];

    let primary_entries_offset = header
        .partition_entry_lba
        .checked_mul(ss)
        .ok_or_else(|| Error::InvalidTable("GPT primary entry offset overflow".into()))?;
    session.write_at(primary_entries_offset, &zero_array)?;
    session.write_at(ss, &zero_sector)?;

    let backup_entries_lba = header
        .backup_lba
        .checked_sub(array_sectors)
        .ok_or_else(|| Error::InvalidTable("invalid GPT backup entry LBA".into()))?;
    let backup_entries_offset = backup_entries_lba
        .checked_mul(ss)
        .ok_or_else(|| Error::InvalidTable("GPT backup entry offset overflow".into()))?;
    session.write_at(backup_entries_offset, &zero_array)?;
    let backup_header_offset = header
        .backup_lba
        .checked_mul(ss)
        .ok_or_else(|| Error::InvalidTable("GPT backup header offset overflow".into()))?;
    session.write_at(backup_header_offset, &zero_sector)?;
    Ok(())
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

fn update_table_entry_after_move(
    table: &mut TableModel,
    index: usize,
    new_first: u64,
    new_last: u64,
) -> Result<()> {
    match table {
        TableModel::Gpt(model) => {
            let entry = model
                .entries
                .get_mut(index)
                .and_then(Option::as_mut)
                .ok_or_else(|| {
                    Error::Operation(format!("partition slot {} no longer exists", index + 1))
                })?;
            entry.first_lba = new_first;
            entry.last_lba = new_last;
        }
        TableModel::Mbr(model) => {
            let entry = model
                .raw
                .entries
                .get_mut(index)
                .and_then(Option::as_mut)
                .ok_or_else(|| {
                    Error::Operation(format!("partition slot {} no longer exists", index + 1))
                })?;
            let start_lba = u32::try_from(new_first)
                .map_err(|_| Error::Operation("moved MBR partition LBA is out of range".into()))?;
            let sector_count = u32::try_from(new_last - new_first + 1)
                .map_err(|_| Error::Operation("moved MBR partition size is out of range".into()))?;
            entry.start_lba = start_lba;
            entry.sector_count = sector_count;
        }
    }
    Ok(())
}

/// Completes an interrupted partition move whose redo plan is still on disk.
///
/// Callers must replay the pending table journal (`recover_journal`) first.
/// Returns `true` when a pending move plan was found and completed.
pub fn recover_move_plan(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
) -> Result<bool> {
    let (move_path, staging_path) = move_plan::move_paths(journal_path);
    if !move_path.exists() {
        return Ok(false);
    }
    let mut plan = MovePlan::load(&move_path)?;
    if plan.next_chunk < plan.total_chunks {
        move_plan::run_move_copy(device, &mut plan, &move_path, &staging_path)?;
    }

    let mut engine = DiskEngine::open(device, Some(journal_path.to_path_buf()))?;
    patch_moved_filesystem_boot_sectors(
        &mut engine.session,
        plan.sector_size,
        plan.new_offset(),
        plan.size_bytes(),
        plan.new_first,
    )?;
    update_table_entry_after_move(
        &mut engine.table,
        plan.partition_index as usize,
        plan.new_first,
        plan.new_last,
    )?;
    engine.flush_table()?;
    engine.commit()?;
    move_plan::remove_move_files(journal_path);
    Ok(true)
}