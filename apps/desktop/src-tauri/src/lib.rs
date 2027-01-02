use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use partwin_core::image as image_service;
use partwin_core::partition::gpt;
use partwin_core::plan::{CancelToken, PlanOperation, PlanProgress};
use partwin_core::service;
use partwin_core::{
    BackupInfo, BackupKind, BcdRepairReport, CloneDiskReport, CloneLocation, ClonePartitionReport,
    ClonePartitionTarget, CreatePartitionOptions, DiskInfo, Error, PartitionInfo,
    PartitionMetadataUpdate, PartitionTable, RestoreReport, enumerate_disks,
};
use serde::{Deserialize, Serialize};
use tauri::Emitter;

#[derive(Default)]
struct AppState {
    cancel: Mutex<Option<CancelToken>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiskDto {
    index: u32,
    path: String,
    image_path: Option<String>,
    size_bytes: u64,
    usable_start_bytes: u64,
    usable_end_bytes: u64,
    sector_size: u32,
    scheme: &'static str,
    disk_guid: Option<String>,
    disk_signature: Option<u32>,
    partitions: Vec<PartitionDto>,
}

fn system_locale_tag() -> String {
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    let langid = unsafe { GetUserDefaultUILanguage() };
    // Primary language identifier (low 10 bits): 0x0A is Spanish.
    if langid & 0x3FF == 0x0A {
        "es".to_string()
    } else {
        "en".to_string()
    }
}

fn locale_is_spanish() -> bool {
    system_locale_tag().to_lowercase().starts_with("es")
}

#[tauri::command]
fn system_locale() -> String {
    system_locale_tag()
}

enum Target {
    Disk(u32),
    Image(String),
}

fn resolve_target(
    disk_index: Option<u32>,
    image_path: Option<String>,
) -> Result<Target, String> {
    let image_path = image_path.filter(|path| !path.trim().is_empty());
    match (disk_index, image_path) {
        (Some(index), None) => Ok(Target::Disk(index)),
        (None, Some(path)) => Ok(Target::Image(path)),
        _ => Err("Indica exactamente un disco físico o una imagen.".into()),
    }
}

fn image_disk_dto(info: DiskInfo, path: String) -> DiskDto {
    let mut dto = DiskDto::from(info);
    dto.image_path = Some(path);
    dto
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

fn backup_kind_label(kind: BackupKind) -> &'static str {
    kind.label()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClonePartitionReportDto {
    source_partition: u32,
    dest_partition: u32,
    bytes_copied: u64,
    sha256: String,
}

impl From<ClonePartitionReport> for ClonePartitionReportDto {
    fn from(report: ClonePartitionReport) -> Self {
        Self {
            source_partition: report.source_partition,
            dest_partition: report.dest_partition,
            bytes_copied: report.bytes_copied,
            sha256: report.sha256,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CloneDiskReportDto {
    partitions_copied: usize,
    bytes_copied: u64,
    sha256: String,
}

impl From<CloneDiskReport> for CloneDiskReportDto {
    fn from(report: CloneDiskReport) -> Self {
        Self {
            partitions_copied: report.partitions_copied,
            bytes_copied: report.bytes_copied,
            sha256: report.sha256,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CloneDiskShareDto {
    partition_number: u32,
    weight: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CloneDiskPartitionLayoutDto {
    partition_number: u32,
    name: Option<String>,
    type_id: String,
    type_name: Option<String>,
    resizable: bool,
    source_offset_bytes: u64,
    source_size_bytes: u64,
    target_offset_bytes: u64,
    target_size_bytes: u64,
    delta_bytes: i64,
    filesystem: String,
    resize_issue: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CloneDiskPreviewDto {
    partitions: usize,
    bytes_copied: u64,
    source_size_bytes: u64,
    dest_size_bytes: u64,
    new_ids: bool,
    boot_partitions: bool,
    resize_bytes: i64,
    layout: Vec<CloneDiskPartitionLayoutDto>,
}

impl From<partwin_core::CloneDiskPreview> for CloneDiskPreviewDto {
    fn from(preview: partwin_core::CloneDiskPreview) -> Self {
        Self {
            partitions: preview.partitions,
            bytes_copied: preview.bytes_copied,
            source_size_bytes: preview.source_size_bytes,
            dest_size_bytes: preview.dest_size_bytes,
            new_ids: preview.new_ids,
            boot_partitions: preview.boot_partitions,
            resize_bytes: preview.resize_bytes,
            layout: preview
                .layout
                .into_iter()
                .map(|partition| CloneDiskPartitionLayoutDto {
                    partition_number: partition.partition_number,
                    name: partition.name,
                    type_id: partition.type_id,
                    type_name: partition.type_name,
                    resizable: partition.resizable,
                    source_offset_bytes: partition.source_offset_bytes,
                    source_size_bytes: partition.source_size_bytes,
                    target_offset_bytes: partition.target_offset_bytes,
                    target_size_bytes: partition.target_size_bytes,
                    delta_bytes: partition.delta_bytes,
                    filesystem: partition.filesystem,
                    resize_issue: partition.resize_issue,
                })
                .collect(),
        }
    }
}

fn clone_disk_resize_options(
    resize_partitions: Option<bool>,
    shares: Option<Vec<CloneDiskShareDto>>,
) -> partwin_core::CloneDiskResizeOptions {
    partwin_core::CloneDiskResizeOptions {
        resize_partitions: resize_partitions.unwrap_or(true),
        shares: shares
            .unwrap_or_default()
            .into_iter()
            .map(|share| partwin_core::CloneDiskPartitionShare {
                partition_number: share.partition_number,
                weight: share.weight,
            })
            .collect(),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BackupInfoDto {
    kind: String,
    compressed: bool,
    sector_size: u32,
    payload_bytes: u64,
    source_offset: u64,
    source_partition: u32,
    sha256: String,
}

impl From<BackupInfo> for BackupInfoDto {
    fn from(info: BackupInfo) -> Self {
        Self {
            kind: backup_kind_label(info.kind).to_string(),
            compressed: info.compressed,
            sector_size: info.sector_size,
            payload_bytes: info.payload_bytes,
            source_offset: info.source_offset,
            source_partition: info.source_partition,
            sha256: info.sha256,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BackupReportDto {
    info: BackupInfoDto,
    archive_bytes: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RestoreReportDto {
    kind: String,
    bytes_written: u64,
    dest_offset_bytes: u64,
    dest_partition: u32,
    new_partition: bool,
    sha256: String,
}

impl From<RestoreReport> for RestoreReportDto {
    fn from(report: RestoreReport) -> Self {
        Self {
            kind: backup_kind_label(report.kind).to_string(),
            bytes_written: report.bytes_written,
            dest_offset_bytes: report.dest_offset_bytes,
            dest_partition: report.dest_partition,
            new_partition: report.new_partition,
            sha256: report.sha256,
        }
    }
}

fn resolve_location(
    disk_index: Option<u32>,
    image_path: Option<String>,
) -> Result<CloneLocation, String> {
    match resolve_target(disk_index, image_path)? {
        Target::Disk(index) => Ok(CloneLocation::Physical(index)),
        Target::Image(path) => Ok(CloneLocation::Image(std::path::PathBuf::from(path))),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BcdRepairReportDto {
    disk_index: u32,
    target_partition: u32,
    target_letter: Option<char>,
    windows_partition: Option<u32>,
    windows_dir: String,
    firmware: String,
    bcd_path: String,
    bcdboot_output: String,
    dry_run: bool,
}

impl From<BcdRepairReport> for BcdRepairReportDto {
    fn from(report: BcdRepairReport) -> Self {
        Self {
            disk_index: report.disk_index,
            target_partition: report.target_partition,
            target_letter: report.target_letter,
            windows_partition: report.windows_partition,
            windows_dir: report.windows_dir,
            firmware: report.firmware,
            bcd_path: report.bcd_path,
            bcdboot_output: report.bcdboot_output,
            dry_run: report.dry_run,
        }
    }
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
        let DiskInfo {
            index,
            path,
            size_bytes,
            sector_size,
            table,
        } = disk;
        let (scheme, disk_guid, disk_signature, partitions, usable_start_bytes, usable_end_bytes) =
            match table {
                PartitionTable::Gpt(table) => {
                    let usable_start = table
                        .first_usable_lba
                        .saturating_mul(sector_size as u64);
                    let usable_end = table
                        .last_usable_lba
                        .saturating_add(1)
                        .saturating_mul(sector_size as u64)
                        .min(size_bytes);
                    (
                        "gpt",
                        Some(table.disk_guid),
                        None,
                        table.partitions.into_iter().map(PartitionDto::from).collect(),
                        usable_start,
                        usable_end,
                    )
                }
                PartitionTable::Mbr(table) => {
                    let usable_end = size_bytes.min(
                        (u32::MAX as u64 + 1).saturating_mul(sector_size as u64),
                    );
                    (
                        "mbr",
                        None,
                        Some(table.disk_signature),
                        table.partitions.into_iter().map(PartitionDto::from).collect(),
                        sector_size as u64,
                        usable_end,
                    )
                }
                PartitionTable::Unknown => ("unknown", None, None, Vec::new(), 0, size_bytes),
            };

        Self {
            index,
            path,
            image_path: None,
            size_bytes,
            usable_start_bytes,
            usable_end_bytes,
            sector_size,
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
            if locale_is_spanish() {
                "Se requieren permisos de administrador para operar sobre los discos físicos."
                    .to_string()
            } else {
                "Administrator permissions are required to operate on physical disks.".to_string()
            }
        }
        _ => err.to_string(),
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum PlanOperationDto {
    Create {
        size_bytes: u64,
        name: Option<String>,
        alignment_bytes: Option<u64>,
        gpt_type_guid: Option<String>,
        mbr_type: Option<u8>,
        logical: Option<bool>,
    },
    Delete {
        partition_number: u32,
    },
    ResizeTable {
        partition_number: u32,
        new_size_bytes: u64,
    },
    Move {
        partition_number: u32,
        delta_bytes: i64,
    },
    Edit {
        partition_number: u32,
        name: Option<String>,
        gpt_type_guid: Option<String>,
        attributes: Option<String>,
        mbr_type: Option<u8>,
        active: Option<bool>,
        hidden: Option<bool>,
    },
}

fn plan_operation_from_dto(dto: PlanOperationDto) -> Result<PlanOperation, String> {
    match dto {
        PlanOperationDto::Create {
            size_bytes,
            name,
            alignment_bytes,
            gpt_type_guid,
            mbr_type,
            logical,
        } => {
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
            Ok(PlanOperation::Create(options))
        }
        PlanOperationDto::Delete { partition_number } => Ok(PlanOperation::Delete {
            partition_number,
        }),
        PlanOperationDto::ResizeTable {
            partition_number,
            new_size_bytes,
        } => Ok(PlanOperation::ResizeTable {
            partition_number,
            new_size_bytes,
        }),
        PlanOperationDto::Move {
            partition_number,
            delta_bytes,
        } => Ok(PlanOperation::Move {
            partition_number,
            delta_bytes,
        }),
        PlanOperationDto::Edit {
            partition_number,
            name,
            gpt_type_guid,
            attributes,
            mbr_type,
            active,
            hidden,
        } => {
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
            Ok(PlanOperation::Edit {
                partition_number,
                update: PartitionMetadataUpdate {
                    name,
                    gpt_type_guid,
                    attributes,
                    mbr_type,
                    active,
                    hidden,
                },
            })
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlanProgressDto {
    operation_index: usize,
    operation_count: usize,
    kind: String,
    phase: String,
    completed_bytes: u64,
    total_bytes: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OperationProgressDto {
    operation: String,
    phase: String,
    completed_bytes: u64,
    total_bytes: u64,
}

struct ProgressEmitter {
    app: tauri::AppHandle,
    operation: &'static str,
    last_emit: Instant,
    last_completed: u64,
    last_total: u64,
    last_phase: &'static str,
}

impl ProgressEmitter {
    fn new(app: tauri::AppHandle, operation: &'static str) -> Self {
        Self {
            app,
            operation,
            last_emit: Instant::now(),
            last_completed: 0,
            last_total: 0,
            last_phase: "",
        }
    }

    fn emit(&mut self, phase: &'static str, completed_bytes: u64, total_bytes: u64) {
        let _ = self.app.emit(
            "operation-progress",
            OperationProgressDto {
                operation: self.operation.to_string(),
                phase: phase.to_string(),
                completed_bytes,
                total_bytes,
            },
        );
        self.last_emit = Instant::now();
        self.last_completed = completed_bytes;
        self.last_total = total_bytes;
        self.last_phase = phase;
    }

    fn bytes(&mut self, phase: &'static str, completed_bytes: u64, total_bytes: u64) {
        let now = Instant::now();
        let finished = total_bytes > 0 && completed_bytes >= total_bytes;
        let changed_phase = phase != self.last_phase || total_bytes != self.last_total;
        let enough_progress =
            completed_bytes.saturating_sub(self.last_completed) >= 16 * 1024 * 1024;
        if changed_phase
            || finished
            || enough_progress
            || now.duration_since(self.last_emit) >= Duration::from_millis(100)
        {
            self.emit(phase, completed_bytes, total_bytes);
        }
    }

    fn phase(&mut self, phase: &'static str) {
        self.bytes(phase, 0, 0);
    }

    fn finish(&mut self) {
        self.emit("done", 1, 1);
    }
}

#[tauri::command]
async fn apply_plan(
    disk_index: Option<u32>,
    image_path: Option<String>,
    operations: Vec<PlanOperationDto>,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let target = resolve_target(disk_index, image_path)?;
    let operations = operations
        .into_iter()
        .map(plan_operation_from_dto)
        .collect::<Result<Vec<_>, String>>()?;
    let token = CancelToken::new();
    if let Ok(mut guard) = state.cancel.lock() {
        *guard = Some(token.clone());
    }
    let worker_token = token.clone();
    let app_for_progress = app.clone();
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let mut progress = |event: PlanProgress| {
            let _ = app_for_progress.emit(
                "plan-progress",
                PlanProgressDto {
                    operation_index: event.operation_index,
                    operation_count: event.operation_count,
                    kind: event.kind.to_string(),
                    phase: event.phase.to_string(),
                    completed_bytes: event.completed_bytes,
                    total_bytes: event.total_bytes,
                },
            );
        };
        match target {
            Target::Disk(index) => {
                service::apply_physical_plan(index, &operations, &mut progress, &worker_token)
            }
            Target::Image(path) => image_service::apply_image_plan(
                Path::new(&path),
                &operations,
                &mut progress,
                &worker_token,
            ),
        }
    })
    .await;
    if let Ok(mut guard) = state.cancel.lock() {
        *guard = None;
    }
    match joined {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(error_message(err)),
        Err(err) => Err(format!("falló la ejecución del plan: {err}")),
    }
}

#[tauri::command]
fn cancel_plan(state: tauri::State<'_, AppState>) -> Result<(), String> {
    if let Ok(guard) = state.cancel.lock()
        && let Some(token) = guard.as_ref()
    {
        token.cancel();
    }
    Ok(())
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
fn open_image(path: String) -> Result<DiskDto, String> {
    let info = image_service::list_image(Path::new(&path)).map_err(error_message)?;
    Ok(image_disk_dto(info, path))
}

#[tauri::command]
fn pick_image_file() -> Option<String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buffer = vec![0u16; 1024];
    let filter_text = if locale_is_spanish() {
        "Imágenes de disco (*.img;*.vhd;*.raw;*.dd)\0*.img;*.vhd;*.raw;*.dd\0Todos los archivos (*.*)\0*.*\0\0"
    } else {
        "Disk images (*.img;*.vhd;*.raw;*.dd)\0*.img;*.vhd;*.raw;*.dd\0All files (*.*)\0*.*\0\0"
    };
    let filter: Vec<u16> = filter_text.encode_utf16().collect();
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
    let ok = unsafe { GetOpenFileNameW(&mut dialog) };
    if ok == 0 {
        return None;
    }
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

#[tauri::command]
fn format_disk(
    disk_index: Option<u32>,
    image_path: Option<String>,
    scheme: String,
) -> Result<(), String> {
    match resolve_target(disk_index, image_path)? {
        Target::Disk(index) => service::format_physical_disk(index, &scheme),
        Target::Image(path) => image_service::format_image(Path::new(&path), &scheme),
    }
    .map_err(error_message)
}

#[tauri::command]
fn repair_boot(
    disk_index: u32,
    partition: Option<u32>,
    windows_dir: Option<String>,
    firmware: Option<String>,
) -> Result<BcdRepairReportDto, String> {
    let windows_dir = windows_dir
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let firmware = firmware
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    partwin_core::repair_boot_on_disk(
        disk_index,
        partition,
        windows_dir.as_deref().map(Path::new),
        firmware.as_deref(),
        false,
    )
    .map(Into::into)
    .map_err(error_message)
}

#[tauri::command]
fn convert_disk(
    disk_index: Option<u32>,
    image_path: Option<String>,
    scheme: String,
) -> Result<ConversionDto, String> {
    let outcome = match resolve_target(disk_index, image_path)? {
        Target::Disk(index) => service::convert_physical_disk_scheme(index, &scheme),
        Target::Image(path) => image_service::convert_image_scheme(Path::new(&path), &scheme),
    }
    .map_err(error_message)?;
    Ok(ConversionDto {
        from: outcome.from.to_string(),
        to: outcome.to.to_string(),
        partitions: outcome.partitions,
    })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn create_partition(
    disk_index: Option<u32>,
    image_path: Option<String>,
    size_bytes: u64,
    name: Option<String>,
    alignment_bytes: Option<u64>,
    gpt_type_guid: Option<String>,
    mbr_type: Option<u8>,
    logical: Option<bool>,
) -> Result<(), String> {
    let target = resolve_target(disk_index, image_path)?;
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

    match target {
        Target::Disk(index) => service::create_physical_partition(index, &options)
            .map(|_| ())
            .map_err(error_message),
        Target::Image(path) => image_service::create_image_partition(Path::new(&path), &options)
            .map(|_| ())
            .map_err(error_message),
    }
}

#[tauri::command]
fn delete_partition(
    disk_index: Option<u32>,
    image_path: Option<String>,
    partition_number: u32,
) -> Result<(), String> {
    match resolve_target(disk_index, image_path)? {
        Target::Disk(index) => service::delete_physical_partition(index, partition_number),
        Target::Image(path) => {
            image_service::delete_image_partition(Path::new(&path), partition_number)
        }
    }
    .map_err(error_message)
}

#[tauri::command]
async fn resize_partition(
    disk_index: Option<u32>,
    image_path: Option<String>,
    partition_number: u32,
    new_size_bytes: u64,
    table_only: Option<bool>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let target = resolve_target(disk_index, image_path)?;
    let table_only = table_only.unwrap_or(false);
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let mut emitter = ProgressEmitter::new(app, "resize_partition");
        emitter.phase("preparing");
        let result = match target {
            Target::Disk(index) => {
                let mut progress =
                    |phase: &'static str, done: u64, total: u64| emitter.bytes(phase, done, total);
                service::resize_physical_partition_with_progress(
                    index,
                    partition_number,
                    new_size_bytes,
                    table_only,
                    &mut progress,
                )
            }
            Target::Image(path) => {
                emitter.phase("updatingTable");
                image_service::resize_image_partition(
                    Path::new(&path),
                    partition_number,
                    new_size_bytes,
                    table_only,
                )
            }
        };
        match result {
            Ok(()) => {
                emitter.finish();
                Ok(())
            }
            Err(err) => Err(error_message(err)),
        }
    })
    .await;
    match joined {
        Ok(result) => result,
        Err(err) => Err(format!("falló el redimensionado: {err}")),
    }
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
fn move_partition(
    disk_index: Option<u32>,
    image_path: Option<String>,
    partition_number: u32,
    delta_bytes: i64,
) -> Result<(), String> {
    match resolve_target(disk_index, image_path)? {
        Target::Disk(index) => service::move_physical_partition(index, partition_number, delta_bytes),
        Target::Image(path) => {
            image_service::move_image_partition(Path::new(&path), partition_number, delta_bytes)
        }
    }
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
    disk_index: Option<u32>,
    image_path: Option<String>,
    partition_number: u32,
    name: Option<String>,
    gpt_type_guid: Option<String>,
    attributes: Option<String>,
    mbr_type: Option<u8>,
    active: Option<bool>,
    hidden: Option<bool>,
) -> Result<(), String> {
    let target = resolve_target(disk_index, image_path)?;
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
    match target {
        Target::Disk(index) => service::edit_physical_partition(index, partition_number, &update),
        Target::Image(path) => {
            image_service::edit_image_partition(Path::new(&path), partition_number, &update)
        }
    }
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
                            "letra de unidad inválida: '{text}' (usa una letra A-Z)"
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

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn clone_partition(
    source_disk_index: Option<u32>,
    source_image_path: Option<String>,
    source_partition: u32,
    dest_disk_index: Option<u32>,
    dest_image_path: Option<String>,
    dest_partition: Option<u32>,
    name: Option<String>,
    app: tauri::AppHandle,
) -> Result<ClonePartitionReportDto, String> {
    let source = resolve_location(source_disk_index, source_image_path)?;
    let dest = resolve_location(dest_disk_index, dest_image_path)?;
    let target = match dest_partition {
        Some(partition_number) => ClonePartitionTarget::Existing { partition_number },
        None => ClonePartitionTarget::New {
            name: name.filter(|value| !value.trim().is_empty()),
        },
    };
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let mut emitter = ProgressEmitter::new(app, "clone_partition");
        emitter.phase("preparing");
        let result = {
            let mut progress = |done: u64, total: u64| {
                emitter.bytes("copying", done, total);
            };
            partwin_core::clone_partition_between_locations(
                &source,
                source_partition,
                &dest,
                target,
                &mut progress,
                &|| false,
            )
        };
        match result {
            Ok(report) => {
                emitter.finish();
                Ok(report.into())
            }
            Err(err) => Err(error_message(err)),
        }
    })
    .await;
    match joined {
        Ok(result) => result,
        Err(err) => Err(format!("falló el clonado de la partición: {err}")),
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn preview_clone_disk(
    source_disk_index: Option<u32>,
    source_image_path: Option<String>,
    dest_disk_index: Option<u32>,
    dest_image_path: Option<String>,
    new_ids: bool,
    resize_partitions: Option<bool>,
    shares: Option<Vec<CloneDiskShareDto>>,
) -> Result<CloneDiskPreviewDto, String> {
    let source = resolve_location(source_disk_index, source_image_path)?;
    let dest = resolve_location(dest_disk_index, dest_image_path)?;
    let options = clone_disk_resize_options(resize_partitions, shares);
    let joined = tauri::async_runtime::spawn_blocking(move || {
        partwin_core::preview_clone_disk_with_options(&source, &dest, new_ids, &options)
            .map(Into::into)
            .map_err(error_message)
    })
    .await;
    match joined {
        Ok(result) => result,
        Err(err) => Err(format!("falló la vista previa del clonado: {err}")),
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn clone_disk(
    source_disk_index: Option<u32>,
    source_image_path: Option<String>,
    dest_disk_index: Option<u32>,
    dest_image_path: Option<String>,
    new_ids: bool,
    force_new_ids: bool,
    resize_partitions: Option<bool>,
    shares: Option<Vec<CloneDiskShareDto>>,
    app: tauri::AppHandle,
) -> Result<CloneDiskReportDto, String> {
    let source = resolve_location(source_disk_index, source_image_path)?;
    let dest = resolve_location(dest_disk_index, dest_image_path)?;
    let options = clone_disk_resize_options(resize_partitions, shares);
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let mut emitter = ProgressEmitter::new(app, "clone_disk");
        emitter.phase("preparing");
        let result = {
            let mut progress = |done: u64, total: u64| {
                emitter.bytes("copying", done, total);
            };
            partwin_core::clone_disk_between_locations_with_options(
                &source,
                &dest,
                new_ids,
                force_new_ids,
                &options,
                &mut progress,
                &|| false,
            )
        };
        match result {
            Ok(report) => {
                emitter.finish();
                Ok(report.into())
            }
            Err(err) => Err(error_message(err)),
        }
    })
    .await;
    match joined {
        Ok(result) => result,
        Err(err) => Err(format!("falló el clonado del disco: {err}")),
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn create_backup(
    source_disk_index: Option<u32>,
    source_image_path: Option<String>,
    partition: Option<u32>,
    file: String,
    compress: bool,
    app: tauri::AppHandle,
) -> Result<BackupReportDto, String> {
    if file.trim().is_empty() {
        return Err("Elige un archivo de destino para el backup.".into());
    }
    let source = resolve_location(source_disk_index, source_image_path)?;
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let mut emitter = ProgressEmitter::new(app, "create_backup");
        emitter.phase("preparing");
        let result = {
            let mut progress = |done: u64, total: u64| {
                emitter.bytes("copying", done, total);
            };
            partwin_core::backup_between_locations(
                &source,
                partition,
                Path::new(&file),
                compress,
                &mut progress,
                &|| false,
            )
        };
        match result {
            Ok(report) => {
                emitter.finish();
                Ok(BackupReportDto {
                    info: report.info.into(),
                    archive_bytes: report.archive_bytes,
                })
            }
            Err(err) => Err(error_message(err)),
        }
    })
    .await;
    match joined {
        Ok(result) => result,
        Err(err) => Err(format!("falló el backup: {err}")),
    }
}

#[tauri::command]
fn inspect_backup_file(path: String) -> Result<BackupInfoDto, String> {
    partwin_core::inspect_backup(Path::new(&path))
        .map(Into::into)
        .map_err(error_message)
}

#[tauri::command]
async fn restore_backup(
    file: String,
    dest_disk_index: Option<u32>,
    dest_image_path: Option<String>,
    dest_partition: Option<u32>,
    app: tauri::AppHandle,
) -> Result<RestoreReportDto, String> {
    let dest = resolve_location(dest_disk_index, dest_image_path)?;
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let mut emitter = ProgressEmitter::new(app, "restore_backup");
        emitter.phase("preparing");
        let result = {
            let mut progress = |done: u64, total: u64| {
                emitter.bytes("copying", done, total);
            };
            partwin_core::restore_backup_between_locations(
                Path::new(&file),
                &dest,
                dest_partition,
                &mut progress,
                &|| false,
            )
        };
        match result {
            Ok(report) => {
                emitter.finish();
                Ok(report.into())
            }
            Err(err) => Err(error_message(err)),
        }
    })
    .await;
    match joined {
        Ok(result) => result,
        Err(err) => Err(format!("falló la restauración: {err}")),
    }
}

#[tauri::command]
fn pick_backup_file() -> Option<String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buffer = vec![0u16; 1024];
    let filter_text = if locale_is_spanish() {
        "Backups PartWin (*.pwb)\0*.pwb\0Todos los archivos (*.*)\0*.*\0\0"
    } else {
        "PartWin backups (*.pwb)\0*.pwb\0All files (*.*)\0*.*\0\0"
    };
    let filter: Vec<u16> = filter_text.encode_utf16().collect();
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
    let ok = unsafe { GetOpenFileNameW(&mut dialog) };
    if ok == 0 {
        return None;
    }
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

#[tauri::command]
fn pick_backup_save_file() -> Option<String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buffer = vec![0u16; 1024];
    let filter_text = if locale_is_spanish() {
        "Backups PartWin (*.pwb)\0*.pwb\0Todos los archivos (*.*)\0*.*\0\0"
    } else {
        "PartWin backups (*.pwb)\0*.pwb\0All files (*.*)\0*.*\0\0"
    };
    let filter: Vec<u16> = filter_text.encode_utf16().collect();
    let extension: Vec<u16> = "pwb".encode_utf16().chain(std::iter::once(0)).collect();
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.lpstrDefExt = extension.as_ptr();
    dialog.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;
    let ok = unsafe { GetSaveFileNameW(&mut dialog) };
    if ok == 0 {
        return None;
    }
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
fn export_diagnostics(path: String) -> Result<String, String> {
    let queue_path = partwin_core::offline::default_offline_queue_path();
    let report = partwin_core::diagnostics::build_diagnostics_report(Some(&queue_path), true);
    partwin_core::diagnostics::write_diagnostics_report(&report, Path::new(&path))
        .map_err(error_message)?;
    Ok(path)
}

#[tauri::command]
fn pick_diagnostics_save_file() -> Option<String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buffer = vec![0u16; 1024];
    let (default_name_text, filter_text) = if locale_is_spanish() {
        (
            "partwin-diagnostico.json",
            "Diagnóstico PartWin (*.json)\0*.json\0Todos los archivos (*.*)\0*.*\0\0",
        )
    } else {
        (
            "partwin-diagnostics.json",
            "PartWin diagnostics (*.json)\0*.json\0All files (*.*)\0*.*\0\0",
        )
    };
    let default_name: Vec<u16> = default_name_text
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    buffer[..default_name.len()].copy_from_slice(&default_name);
    let filter: Vec<u16> = filter_text.encode_utf16().collect();
    let extension: Vec<u16> = "json".encode_utf16().chain(std::iter::once(0)).collect();
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.lpstrDefExt = extension.as_ptr();
    dialog.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST;
    let ok = unsafe { GetSaveFileNameW(&mut dialog) };
    if ok == 0 {
        return None;
    }
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            app_version,
            system_locale,
            export_diagnostics,
            pick_diagnostics_save_file,
            list_disks,
            open_image,
            pick_image_file,
            format_disk,
            repair_boot,
            convert_disk,
            create_partition,
            delete_partition,
            resize_partition,
            move_partition,
            recover_journals,
            edit_partition,
            format_partition_filesystem,
            set_partition_volume_label,
            set_partition_drive_letter,
            clone_partition,
            preview_clone_disk,
            clone_disk,
            create_backup,
            inspect_backup_file,
            restore_backup,
            pick_backup_file,
            pick_backup_save_file,
            apply_plan,
            cancel_plan
        ])
        .run(tauri::generate_context!())
        .expect("error while running PartWin");
}
