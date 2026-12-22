use partwin_core::{DiskInfo, PartitionInfo, PartitionTable, enumerate_disks};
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

#[tauri::command]
fn list_disks() -> Result<Vec<DiskDto>, String> {
    enumerate_disks()
        .map(|disks| disks.into_iter().map(DiskDto::from).collect())
        .map_err(|err| match &err {
            partwin_core::Error::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => {
                "Se requieren permisos de administrador para leer los discos físicos.".to_string()
            }
            _ => err.to_string(),
        })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![list_disks])
        .run(tauri::generate_context!())
        .expect("error while running PartWin");
}
