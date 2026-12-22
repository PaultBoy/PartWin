use partwin_core::partition::gpt;
use partwin_core::partition::table::TableModel;
use partwin_core::{
    BlockDevice, CreatePartitionOptions, DiskEngine, DiskInfo, Error, PartitionInfo, PartitionTable,
    PhysicalDiskDevice, WriteSession, default_journal_path, enumerate_disks, recover_journal,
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
struct PartitionDto {
    number: u32,
    offset_bytes: u64,
    size_bytes: u64,
    type_id: String,
    type_name: Option<String>,
    name: Option<String>,
    unique_id: Option<String>,
    attributes: Option<u64>,
}

impl From<PartitionInfo> for PartitionDto {
    fn from(partition: PartitionInfo) -> Self {
        Self {
            number: partition.number,
            offset_bytes: partition.offset_bytes,
            size_bytes: partition.size_bytes,
            type_id: partition.type_id,
            type_name: partition.type_name,
            name: partition.name,
            unique_id: partition.unique_id,
            attributes: partition.attributes,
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

fn with_disk_engine<T>(
    disk_index: u32,
    operation: impl FnOnce(&mut DiskEngine<'_>) -> partwin_core::Result<T>,
) -> partwin_core::Result<T> {
    let journal_path = default_journal_path(disk_index);
    let mut device = PhysicalDiskDevice::open(disk_index)?;
    recover_journal(&mut device, &journal_path)?;
    let mut engine = DiskEngine::open(&mut device, Some(journal_path))?;
    let value = operation(&mut engine)?;
    engine.commit()?;
    Ok(value)
}

#[tauri::command]
fn list_disks() -> Result<Vec<DiskDto>, String> {
    enumerate_disks()
        .map(|disks| disks.into_iter().map(DiskDto::from).collect())
        .map_err(error_message)
}

#[tauri::command]
fn format_disk(disk_index: u32, scheme: String) -> Result<(), String> {
    format_disk_inner(disk_index, &scheme).map_err(error_message)
}

fn format_disk_inner(disk_index: u32, scheme: &str) -> partwin_core::Result<()> {
    let journal_path = default_journal_path(disk_index);
    let mut device = PhysicalDiskDevice::open(disk_index)?;
    recover_journal(&mut device, &journal_path)?;

    let sector_size = device.sector_size();
    let size_bytes = device.size_bytes();
    if size_bytes == 0 || !size_bytes.is_multiple_of(sector_size as u64) {
        return Err(Error::Operation(
            "el tamaño del dispositivo no es un múltiplo del sector".into(),
        ));
    }
    let total_sectors = size_bytes / sector_size as u64;
    let table = match scheme {
        "gpt" => TableModel::format_gpt(size_bytes, sector_size)?,
        "mbr" => TableModel::format_mbr(),
        other => {
            return Err(Error::Operation(format!(
                "esquema de particiones desconocido: {other}"
            )));
        }
    };

    let mut session = WriteSession::begin(&mut device, Some(journal_path))?;
    table.validate(total_sectors, sector_size)?;
    table.write(&mut session, total_sectors, sector_size)?;
    session.commit()?;
    Ok(())
}

#[tauri::command]
fn create_partition(
    disk_index: u32,
    size_bytes: u64,
    name: Option<String>,
    alignment_bytes: Option<u64>,
    gpt_type_guid: Option<String>,
    mbr_type: Option<u8>,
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

    with_disk_engine(disk_index, |engine| {
        engine.create_partition(&options).map(|_| ())
    })
    .map_err(error_message)
}

#[tauri::command]
fn delete_partition(disk_index: u32, partition_number: u32) -> Result<(), String> {
    with_disk_engine(disk_index, |engine| {
        engine.delete_partition(partition_number)
    })
    .map_err(error_message)
}

#[tauri::command]
fn resize_partition(
    disk_index: u32,
    partition_number: u32,
    new_size_bytes: u64,
) -> Result<(), String> {
    with_disk_engine(disk_index, |engine| {
        engine.resize_partition(partition_number, new_size_bytes)
    })
    .map_err(error_message)
}

#[tauri::command]
fn move_partition(disk_index: u32, partition_number: u32, delta_bytes: i64) -> Result<(), String> {
    with_disk_engine(disk_index, |engine| {
        engine.move_partition(partition_number, delta_bytes)
    })
    .map_err(error_message)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            list_disks,
            format_disk,
            create_partition,
            delete_partition,
            resize_partition,
            move_partition
        ])
        .run(tauri::generate_context!())
        .expect("error while running PartWin");
}
