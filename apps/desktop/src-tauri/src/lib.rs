use partwin_core::partition::gpt;
use partwin_core::service;
use partwin_core::{
    CreatePartitionOptions, DiskInfo, Error, PartitionInfo, PartitionMetadataUpdate, PartitionTable,
    enumerate_disks,
};
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiskDto {
    index: u32,
    path: String,
    size_bytes: u64,
    sector_size: u32,
    scheme: &'static str,
    disk_guid: Option<String>,
    disk_signature: Option<u32>,
    partitions: Vec<PartitionDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JournalRecoveryDto {
    disk_index: u32,
    restored_records: usize,
    error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConversionDto {
    from: String,
    to: String,
    partitions: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PartitionDto {
    number: u32,
    offset_bytes: u64,
    size_bytes: u64,
    type_id: String,
    type_name: Option<String>,
    name: Option<String>,
    unique_id: Option<String>,
    /// GPT attributes as hexadecimal text to avoid JavaScript precision loss.
    attributes: Option<String>,
    active: Option<bool>,
    hidden: bool,
}

impl From<PartitionInfo> for PartitionDto {
    fn from(partition: PartitionInfo) -> Self {
        let hidden = match partition.attributes {
            Some(attributes) => {
                attributes & partwin_core::partition::table::GPT_ATTRIBUTE_HIDDEN != 0
            }
            None => partition
                .type_id
                .strip_prefix("0x")
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .is_some_and(partwin_core::partition::mbr::is_hidden_type),
        };
        Self {
            number: partition.number,
            offset_bytes: partition.offset_bytes,
            size_bytes: partition.size_bytes,
            type_id: partition.type_id,
            type_name: partition.type_name,
            name: partition.name,
            unique_id: partition.unique_id,
            attributes: partition.attributes.map(|attributes| format!("0x{attributes:X}")),
            active: partition.active,
            hidden,
        }
    }
}

impl From<DiskInfo> for DiskDto {
    fn from(disk: DiskInfo) -> Self {
        let (scheme, disk_guid, disk_signature, partitions) = match disk.table {
            PartitionTable::Gpt(table) => (
                "gpt",
                Some(table.disk_guid),
                None,
                table.partitions.into_iter().map(PartitionDto::from).collect(),
            ),
            PartitionTable::Mbr(table) => (
                "mbr",
                None,
                Some(table.disk_signature),
                table.partitions.into_iter().map(PartitionDto::from).collect(),
            ),
            PartitionTable::Unknown => ("unknown", None, None, Vec::new()),
        };

        Self {
            index: disk.index,
            path: disk.path,
            size_bytes: disk.size_bytes,
            sector_size: disk.sector_size,
            scheme,
            disk_guid,
            disk_signature,
            partitions,
        }
    }
}

fn error_message(err: Error) -> String {
    match &err {
        Error::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => {
            "Se requieren permisos de administrador para operar sobre los discos fisicos."
                .to_string()
        }
        _ => err.to_string(),
    }
}

#[tauri::command]
fn list_disks() -> Result<Vec<DiskDto>, String> {
    // Best-effort automatic recovery of interrupted operations before listing.
    let _ = service::recover_pending_journals();
    enumerate_disks()
        .map(|disks| disks.into_iter().map(DiskDto::from).collect())
        .map_err(error_message)
}

#[tauri::command]
fn format_disk(disk_index: u32, scheme: String) -> Result<(), String> {
    service::format_physical_disk(disk_index, &scheme).map_err(error_message)
}

#[tauri::command]
fn convert_disk(disk_index: u32, scheme: String) -> Result<ConversionDto, String> {
    service::convert_physical_disk_scheme(disk_index, &scheme)
        .map(|outcome| ConversionDto {
            from: outcome.from.to_string(),
            to: outcome.to.to_string(),
            partitions: outcome.partitions,
        })
        .map_err(error_message)
}

#[tauri::command]
fn create_partition(
    disk_index: u32,
    size_bytes: u64,
    name: Option<String>,
    alignment_bytes: Option<u64>,
    gpt_type_guid: Option<String>,
    mbr_type: Option<u8>,
    logical: Option<bool>,
) -> Result<(), String> {
    let mut options = CreatePartitionOptions::new(size_bytes);
    options.name = name.filter(|name| !name.is_empty());
    if let Some(alignment) = alignment_bytes {
        options.alignment_bytes = alignment;
    }
    if let Some(guid) = gpt_type_guid {
        options.gpt_type_guid = Some(
            gpt::parse_guid(&guid)
                .ok_or_else(|| format!("GUID de tipo GPT inválido: {guid}"))?,
        );
    }
    options.mbr_type = mbr_type;
    options.logical = logical.unwrap_or(false);

    service::create_physical_partition(disk_index, &options)
        .map(|_| ())
        .map_err(error_message)
}

#[tauri::command]
fn delete_partition(disk_index: u32, partition_number: u32) -> Result<(), String> {
    service::delete_physical_partition(disk_index, partition_number).map_err(error_message)
}

#[tauri::command]
fn resize_partition(
    disk_index: u32,
    partition_number: u32,
    new_size_bytes: u64,
    table_only: Option<bool>,
) -> Result<(), String> {
    service::resize_physical_partition_with_options(
        disk_index,
        partition_number,
        new_size_bytes,
        table_only.unwrap_or(false),
    )
    .map_err(error_message)
}

#[tauri::command]
fn recover_journals() -> Result<Vec<JournalRecoveryDto>, String> {
    service::recover_pending_journals()
        .map(|recoveries| {
            recoveries
                .into_iter()
                .map(|recovery| JournalRecoveryDto {
                    disk_index: recovery.disk_index,
                    restored_records: recovery.restored_records,
                    error: recovery.error,
                })
                .collect()
        })
        .map_err(error_message)
}

#[tauri::command]
fn move_partition(disk_index: u32, partition_number: u32, delta_bytes: i64) -> Result<(), String> {
    service::move_physical_partition(disk_index, partition_number, delta_bytes)
        .map_err(error_message)
}

fn parse_u64_text(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    let parsed = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
    } else {
        trimmed.parse::<u64>()
    };
    parsed.map_err(|_| format!("atributo GPT inválido: '{text}'"))
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn edit_partition(
    disk_index: u32,
    partition_number: u32,
    name: Option<String>,
    gpt_type_guid: Option<String>,
    attributes: Option<String>,
    mbr_type: Option<u8>,
    active: Option<bool>,
    hidden: Option<bool>,
) -> Result<(), String> {
    let gpt_type_guid = match gpt_type_guid {
        Some(guid) => Some(
            gpt::parse_guid(&guid)
                .ok_or_else(|| format!("GUID de tipo GPT inválido: {guid}"))?,
        ),
        None => None,
    };
    let attributes = match attributes {
        Some(text) => Some(parse_u64_text(&text)?),
        None => None,
    };
    let update = PartitionMetadataUpdate {
        name,
        gpt_type_guid,
        attributes,
        mbr_type,
        active,
        hidden,
    };
    service::edit_physical_partition(disk_index, partition_number, &update)
        .map_err(error_message)
}

#[tauri::command]
fn format_partition_filesystem(
    disk_index: u32,
    partition_number: u32,
    filesystem: String,
    label: String,
    quick: bool,
    force_dismount: Option<bool>,
    close_handles: Option<bool>,
) -> Result<Vec<String>, String> {
    service::format_partition_filesystem_with_options(
        disk_index,
        partition_number,
        &filesystem,
        &label,
        quick,
        force_dismount.unwrap_or(false),
        close_handles.unwrap_or(false),
    )
    .map_err(error_message)
}

#[tauri::command]
fn set_partition_volume_label(
    disk_index: u32,
    partition_number: u32,
    label: String,
) -> Result<(), String> {
    service::set_partition_volume_label(disk_index, partition_number, &label).map_err(error_message)
}

#[tauri::command]
fn set_partition_drive_letter(
    disk_index: u32,
    partition_number: u32,
    letter: Option<String>,
) -> Result<(), String> {
    let letter = match letter {
        Some(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                let mut chars = trimmed.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) if c.is_ascii_alphabetic() => Some(c.to_ascii_uppercase()),
                    _ => {
                        return Err(format!(
                            "letra de unidad inválida: '{text}' (usá una letra A-Z)"
                        ));
                    }
                }
            }
        }
        None => None,
    };
    service::set_partition_drive_letter(disk_index, partition_number, letter)
        .map_err(error_message)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            list_disks,
            format_disk,
            convert_disk,
            create_partition,
            delete_partition,
            resize_partition,
            move_partition,
            recover_journals,
            edit_partition,
            format_partition_filesystem,
            set_partition_volume_label,
            set_partition_drive_letter
        ])
        .run(tauri::generate_context!())
        .expect("error while running PartWin");
}
