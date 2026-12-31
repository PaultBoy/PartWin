use partwin_core::offline::{
    OfflineDiskRef, OfflineEntry, OfflineOperation, OfflineState, capture_disk_ref,
};
use partwin_core::partition::table::GPT_ATTRIBUTE_HIDDEN;
use partwin_core::{DiskInfo, PartitionInfo, PartitionTable, enumerate_disks};

use crate::i18n::{Lang, sfmt, strings};

pub const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Gpt,
    Mbr,
    Unknown,
}

impl Scheme {
    pub fn label(self, lang: Lang) -> &'static str {
        match self {
            Scheme::Gpt => "GPT",
            Scheme::Mbr => "MBR",
            Scheme::Unknown => strings(lang).scheme_unknown,
        }
    }
}

#[derive(Clone)]
pub struct PartitionView {
    pub number: u32,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    pub type_id: String,
    pub type_name: Option<String>,
    pub name: Option<String>,
    pub attributes: Option<u64>,
    pub active: Option<bool>,
    pub hidden: bool,
    pub is_extended: bool,
    pub is_logical: bool,
}

impl PartitionView {
    pub fn is_boot(&self) -> bool {
        self.active == Some(true)
            || self.type_id.eq_ignore_ascii_case("0xef")
            || self
                .type_id
                .eq_ignore_ascii_case("C12A7328-F81F-11D2-BA4B-00A0C93EC93B")
    }

    pub fn label(&self, lang: Lang) -> String {
        if let Some(name) = self.name.as_deref().filter(|name| !name.is_empty()) {
            return name.to_string();
        }
        if let Some(type_name) = self.type_name.as_deref().filter(|name| !name.is_empty()) {
            return type_name.to_string();
        }
        sfmt(strings(lang).partition, &[self.number.to_string()])
    }
}

#[derive(Clone)]
pub struct DiskView {
    pub index: u32,
    pub path: String,
    pub size_bytes: u64,
    pub usable_start_bytes: u64,
    pub usable_end_bytes: u64,
    pub sector_size: u32,
    pub scheme: Scheme,
    pub disk_guid: Option<String>,
    pub disk_signature: Option<u32>,
    pub partitions: Vec<PartitionView>,
    pub reference: Option<OfflineDiskRef>,
}

impl DiskView {
    pub fn name(&self, lang: Lang) -> String {
        sfmt(strings(lang).disk, &[self.index.to_string()])
    }

    pub fn partition(&self, number: u32) -> Option<&PartitionView> {
        self.partitions
            .iter()
            .find(|partition| partition.number == number)
    }
}

fn is_extended_type(type_id: &str) -> bool {
    matches!(
        type_id.to_ascii_uppercase().as_str(),
        "0X05" | "0X0F" | "0X85"
    )
}

fn partition_view(partition: PartitionInfo, scheme: Scheme) -> PartitionView {
    let hidden = match partition.attributes {
        Some(attributes) => attributes & GPT_ATTRIBUTE_HIDDEN != 0,
        None => partition
            .type_id
            .strip_prefix("0x")
            .or_else(|| partition.type_id.strip_prefix("0X"))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            .is_some_and(partwin_core::partition::mbr::is_hidden_type),
    };
    let is_extended = scheme == Scheme::Mbr && is_extended_type(&partition.type_id);
    let is_logical = scheme == Scheme::Mbr && partition.number >= 5;
    PartitionView {
        number: partition.number,
        offset_bytes: partition.offset_bytes,
        size_bytes: partition.size_bytes,
        type_id: partition.type_id,
        type_name: partition.type_name,
        name: partition.name,
        attributes: partition.attributes,
        active: partition.active,
        hidden,
        is_extended,
        is_logical,
    }
}

fn disk_view(info: DiskInfo) -> DiskView {
    let DiskInfo {
        index,
        path,
        size_bytes,
        sector_size,
        table,
    } = info;
    let (scheme, disk_guid, disk_signature, partitions, usable_start, usable_end) = match table {
        PartitionTable::Gpt(table) => {
            let start = table.first_usable_lba.saturating_mul(sector_size as u64);
            let end = table
                .last_usable_lba
                .saturating_add(1)
                .saturating_mul(sector_size as u64)
                .min(size_bytes);
            (
                Scheme::Gpt,
                Some(table.disk_guid),
                None,
                table.partitions,
                start,
                end,
            )
        }
        PartitionTable::Mbr(table) => {
            let end = size_bytes.min((u32::MAX as u64 + 1).saturating_mul(sector_size as u64));
            (
                Scheme::Mbr,
                None,
                Some(table.disk_signature),
                table.partitions,
                sector_size as u64,
                end,
            )
        }
        PartitionTable::Unknown => (Scheme::Unknown, None, None, Vec::new(), 0, size_bytes),
    };
    let partitions = partitions
        .into_iter()
        .map(|partition| partition_view(partition, scheme))
        .collect();
    DiskView {
        index,
        path,
        size_bytes,
        usable_start_bytes: usable_start,
        usable_end_bytes: usable_end,
        sector_size,
        scheme,
        disk_guid,
        disk_signature,
        partitions,
        reference: capture_disk_ref(index).ok(),
    }
}

pub fn load_disks() -> Result<Vec<DiskView>, String> {
    enumerate_disks()
        .map(|disks| disks.into_iter().map(disk_view).collect())
        .map_err(|err| err.to_string())
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}

pub fn format_signed(bytes: i64) -> String {
    if bytes < 0 {
        format!("-{}", format_size(bytes.unsigned_abs()))
    } else {
        format!("+{}", format_size(bytes as u64))
    }
}

pub fn disk_ref_label(reference: &OfflineDiskRef, lang: Lang) -> String {
    let s = strings(lang);
    match reference {
        OfflineDiskRef::Gpt { disk_guid, .. } => sfmt(s.ref_gpt, &[short_guid(disk_guid)]),
        OfflineDiskRef::Mbr { disk_signature, .. } => {
            sfmt(s.ref_mbr, &[format!("{disk_signature:08X}")])
        }
        OfflineDiskRef::Unknown { index, .. } => sfmt(s.ref_disk, &[index.to_string()]),
    }
}

fn short_guid(guid: &str) -> String {
    let short: String = guid.chars().take(8).collect();
    format!("{short}…")
}

pub fn operation_label(operation: &OfflineOperation, lang: Lang) -> String {
    let s = strings(lang);
    match operation {
        OfflineOperation::CreatePartition { disk, options } => sfmt(
            s.op_create,
            &[format_size(options.size_bytes), disk_ref_label(disk, lang)],
        ),
        OfflineOperation::ResizePartition {
            disk,
            partition,
            new_size_bytes,
            ..
        } => sfmt(
            s.op_resize,
            &[
                partition.to_string(),
                format_size(*new_size_bytes),
                disk_ref_label(disk, lang),
            ],
        ),
        OfflineOperation::MovePartition {
            disk,
            partition,
            delta_bytes,
        } => sfmt(
            s.op_move,
            &[
                partition.to_string(),
                format_signed(*delta_bytes),
                disk_ref_label(disk, lang),
            ],
        ),
        OfflineOperation::FormatPartition {
            disk,
            partition,
            filesystem,
            label,
            ..
        } => sfmt(
            s.op_format,
            &[
                partition.to_string(),
                filesystem.to_uppercase(),
                if label.is_empty() {
                    "—".to_string()
                } else {
                    label.clone()
                },
                disk_ref_label(disk, lang),
            ],
        ),
        OfflineOperation::DeletePartition { disk, partition } => sfmt(
            s.op_delete,
            &[partition.to_string(), disk_ref_label(disk, lang)],
        ),
        OfflineOperation::SetLabel {
            disk,
            partition,
            label,
        } => sfmt(
            s.op_label,
            &[
                partition.to_string(),
                label.clone(),
                disk_ref_label(disk, lang),
            ],
        ),
        OfflineOperation::SetLetter {
            disk,
            partition,
            letter,
        } => sfmt(
            s.op_letter,
            &[
                letter
                    .clone()
                    .filter(|letter| !letter.is_empty())
                    .unwrap_or_else(|| s.letter_remove.to_string()),
                partition.to_string(),
                disk_ref_label(disk, lang),
            ],
        ),
        OfflineOperation::ConvertScheme { disk, scheme } => sfmt(
            s.op_convert,
            &[disk_ref_label(disk, lang), scheme.to_uppercase()],
        ),
        OfflineOperation::FormatDisk { disk, scheme } => sfmt(
            s.op_format_disk,
            &[disk_ref_label(disk, lang), scheme.to_uppercase()],
        ),
        OfflineOperation::EditPartition {
            disk, partition, ..
        } => sfmt(
            s.op_edit,
            &[partition.to_string(), disk_ref_label(disk, lang)],
        ),
        OfflineOperation::ClonePartition {
            source_disk,
            source_partition,
            dest_disk,
            ..
        } => sfmt(
            s.op_clone_partition,
            &[
                source_partition.to_string(),
                disk_ref_label(source_disk, lang),
                disk_ref_label(dest_disk, lang),
            ],
        ),
        OfflineOperation::CloneDisk {
            source_disk,
            dest_disk,
            ..
        } => sfmt(
            s.op_clone_disk,
            &[
                disk_ref_label(source_disk, lang),
                disk_ref_label(dest_disk, lang),
            ],
        ),
        OfflineOperation::Backup {
            source_disk,
            partition,
            file,
            ..
        } => sfmt(
            s.op_backup,
            &[
                match partition {
                    Some(number) => sfmt(
                        s.partition,
                        &[format!("{number} ({})", disk_ref_label(source_disk, lang))],
                    ),
                    None => disk_ref_label(source_disk, lang),
                },
                file.clone(),
            ],
        ),
        OfflineOperation::Restore {
            file, dest_disk, ..
        } => sfmt(
            s.op_restore,
            &[file.clone(), disk_ref_label(dest_disk, lang)],
        ),
        OfflineOperation::RepairBoot { disk, .. } => {
            sfmt(s.op_repair_boot, &[disk_ref_label(disk, lang)])
        }
    }
}

pub fn state_label(state: OfflineState, lang: Lang) -> &'static str {
    let s = strings(lang);
    match state {
        OfflineState::Pending => s.state_pending,
        OfflineState::Running => s.state_running,
        OfflineState::Done => s.state_done,
        OfflineState::Failed => s.state_failed,
    }
}

pub fn entry_detail(entry: &OfflineEntry) -> Option<String> {
    entry
        .error
        .clone()
        .or_else(|| entry.result.clone())
        .filter(|text| !text.is_empty())
}

pub fn operation_disk(operation: &OfflineOperation) -> Option<&OfflineDiskRef> {
    match operation {
        OfflineOperation::ResizePartition { disk, .. }
        | OfflineOperation::MovePartition { disk, .. }
        | OfflineOperation::FormatPartition { disk, .. }
        | OfflineOperation::EditPartition { disk, .. }
        | OfflineOperation::SetLabel { disk, .. }
        | OfflineOperation::SetLetter { disk, .. }
        | OfflineOperation::ConvertScheme { disk, .. }
        | OfflineOperation::FormatDisk { disk, .. }
        | OfflineOperation::CreatePartition { disk, .. }
        | OfflineOperation::DeletePartition { disk, .. }
        | OfflineOperation::RepairBoot { disk, .. } => Some(disk),
        OfflineOperation::ClonePartition { source_disk, .. }
        | OfflineOperation::CloneDisk { source_disk, .. }
        | OfflineOperation::Backup { source_disk, .. } => Some(source_disk),
        OfflineOperation::Restore { dest_disk, .. } => Some(dest_disk),
    }
}

/// Applies queued move deltas in queue order to a copy of the disk partitions.
pub fn apply_pending_moves(disk: &DiskView, pending: &[(u32, i64)]) -> Vec<PartitionView> {
    let mut parts = disk.partitions.clone();
    for (partition_number, delta_bytes) in pending {
        if *delta_bytes == 0 {
            continue;
        }
        if let Some(part) = parts
            .iter_mut()
            .find(|part| part.number == *partition_number)
        {
            let shifted = part.offset_bytes as i128 + *delta_bytes as i128;
            part.offset_bytes = shifted.clamp(0, disk.size_bytes as i128) as u64;
        }
    }
    parts.sort_by_key(|part| part.offset_bytes);
    parts
}

pub fn move_bounds(
    disk: &DiskView,
    partition: &PartitionView,
    offset: u64,
    displayed: &[PartitionView],
) -> (i64, i64) {
    let usable_start = disk.usable_start_bytes;
    let usable_end = if disk.usable_end_bytes == 0 {
        disk.size_bytes
    } else {
        disk.usable_end_bytes.min(disk.size_bytes)
    };
    let mut min_offset = usable_start as i128;
    let mut max_offset = (usable_end.saturating_sub(partition.size_bytes)) as i128;
    if max_offset < min_offset {
        max_offset = min_offset;
    }

    if partition.is_logical
        && let Some(container) = displayed.iter().find(|part| part.is_extended)
    {
        min_offset = min_offset.max(
            container
                .offset_bytes
                .saturating_add(disk.sector_size as u64) as i128,
        );
        max_offset = max_offset.min(
            container
                .offset_bytes
                .saturating_add(container.size_bytes)
                .saturating_sub(partition.size_bytes) as i128,
        );
    }

    let partition_end = offset.saturating_add(partition.size_bytes);
    for other in displayed {
        if other.number == partition.number {
            continue;
        }
        if !partition.is_logical && other.is_logical {
            continue;
        }
        if partition.is_logical && !other.is_logical {
            continue;
        }
        let other_end = other.offset_bytes.saturating_add(other.size_bytes);
        if other_end <= offset {
            min_offset = min_offset.max(other_end as i128);
        } else if other.offset_bytes >= partition_end {
            max_offset =
                max_offset.min(other.offset_bytes.saturating_sub(partition.size_bytes) as i128);
        }
    }

    let min_delta = (min_offset - offset as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let max_delta = (max_offset - offset as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    (min_delta, max_delta)
}

pub fn snap_delta(delta: i64) -> i64 {
    let step = MIB as i64;
    ((delta as f64 / step as f64).round() as i64) * step
}

pub fn parse_mib(text: &str) -> Option<u64> {
    let value = text.trim().replace(',', ".").parse::<f64>().ok()?;
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let bytes = (value * MIB as f64).round();
    if bytes <= 0.0 || bytes > u64::MAX as f64 {
        return None;
    }
    Some(bytes as u64)
}

pub fn parse_mbr_type(text: &str) -> Option<u8> {
    let trimmed = text.trim();
    let parsed = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u8::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u8>().ok()
    }?;
    (parsed > 0).then_some(parsed)
}

pub fn parse_u64_text(text: &str) -> Option<u64> {
    let trimmed = text.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u64>().ok()
    }
}

pub fn is_boot_disk(disk: &DiskView) -> bool {
    disk.partitions.iter().any(|part| part.is_boot())
}

pub fn gpt_types(lang: Lang) -> Vec<(String, String)> {
    let data_label = match lang {
        Lang::Es => "Datos básicos (Microsoft)",
        Lang::En => "Basic data (Microsoft)",
    };
    vec![
        (
            "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7".to_string(),
            data_label.to_string(),
        ),
        (
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B".to_string(),
            "EFI System Partition".to_string(),
        ),
        (
            "E3C9E316-0B5C-4DB8-817D-F92DF00215AE".to_string(),
            "Microsoft Reserved".to_string(),
        ),
        (
            "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC".to_string(),
            "Windows Recovery".to_string(),
        ),
        (
            "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3".to_string(),
            "LDM Metadata".to_string(),
        ),
        (
            "AF9B60A0-1431-4F62-BC68-3311714A69AD".to_string(),
            "LDM Data".to_string(),
        ),
        (
            "0FC63DAF-8483-4772-8E79-3D69D8477DE4".to_string(),
            "Linux Filesystem".to_string(),
        ),
        (
            "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F".to_string(),
            "Linux Swap".to_string(),
        ),
        (
            "21686148-6449-6E6F-744E-656564454649".to_string(),
            "BIOS Boot Partition".to_string(),
        ),
    ]
}

pub fn parse_letter(text: &str) -> Result<Option<String>, ()> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut chars = trimmed.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if ch.is_ascii_alphabetic() => {
            Ok(Some(ch.to_ascii_uppercase().to_string()))
        }
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partwin_core::offline::OfflineDiskRef;

    #[test]
    fn parses_user_inputs() {
        assert_eq!(parse_mib("1024"), Some(1024 * MIB));
        assert_eq!(parse_mib("1,5"), Some(1536 * MIB / 1024));
        assert_eq!(parse_mib("0"), None);
        assert_eq!(parse_mbr_type("0x07"), Some(7));
        assert_eq!(parse_mbr_type("0"), None);
        assert_eq!(parse_letter("e"), Ok(Some("E".to_string())));
        assert_eq!(parse_letter(""), Ok(None));
        assert!(parse_letter("EE").is_err());
        assert_eq!(format_signed(-(MIB as i64)), "-1.00 MiB");
        assert_eq!(snap_delta(MIB as i64 + 10), MIB as i64);
    }

    fn partition(number: u32, offset: u64, size: u64) -> PartitionView {
        PartitionView {
            number,
            offset_bytes: offset,
            size_bytes: size,
            type_id: "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7".to_string(),
            type_name: Some("Basic data".to_string()),
            name: None,
            attributes: None,
            active: None,
            hidden: false,
            is_extended: false,
            is_logical: false,
        }
    }

    #[test]
    fn move_bounds_respect_neighbors_and_usable_area() {
        let mib = MIB;
        let disk = DiskView {
            index: 0,
            path: "test".to_string(),
            size_bytes: 1000 * mib,
            usable_start_bytes: mib,
            usable_end_bytes: 999 * mib,
            sector_size: 512,
            scheme: Scheme::Gpt,
            disk_guid: None,
            disk_signature: None,
            partitions: vec![
                partition(1, 10 * mib, 90 * mib),
                partition(2, 200 * mib, 100 * mib),
            ],
            reference: Some(OfflineDiskRef::Unknown {
                index: 0,
                size_bytes: 1000 * mib,
            }),
        };
        let parts = disk.partitions.clone();
        let (min_delta, max_delta) = move_bounds(&disk, &parts[1], 200 * mib, &parts);
        assert_eq!(min_delta, -(100 * mib as i64));
        assert_eq!(max_delta, (799 * mib - 100 * mib) as i64);
    }

    #[test]
    fn queued_moves_are_applied_in_order_and_free_space_is_reusable() {
        let mib = MIB;
        let disk = DiskView {
            index: 0,
            path: "test".to_string(),
            size_bytes: 1000 * mib,
            usable_start_bytes: mib,
            usable_end_bytes: 999 * mib,
            sector_size: 512,
            scheme: Scheme::Gpt,
            disk_guid: None,
            disk_signature: None,
            partitions: vec![
                partition(1, mib, 4 * mib),
                partition(2, 5 * mib, 4 * mib),
            ],
            reference: Some(OfflineDiskRef::Unknown {
                index: 0,
                size_bytes: 1000 * mib,
            }),
        };

        let after_first = apply_pending_moves(&disk, &[(2, 2 * mib as i64)]);
        let first = after_first
            .iter()
            .find(|part| part.number == 1)
            .unwrap();
        assert_eq!(first.offset_bytes, mib);
        let (_, max_delta) = move_bounds(&disk, first, first.offset_bytes, &after_first);
        assert!(max_delta >= 2 * mib as i64);

        let after_both =
            apply_pending_moves(&disk, &[(2, 2 * mib as i64), (1, 2 * mib as i64)]);
        assert_eq!(
            after_both
                .iter()
                .find(|part| part.number == 1)
                .unwrap()
                .offset_bytes,
            3 * mib
        );
        assert_eq!(
            after_both
                .iter()
                .find(|part| part.number == 2)
                .unwrap()
                .offset_bytes,
            7 * mib
        );
    }
}
