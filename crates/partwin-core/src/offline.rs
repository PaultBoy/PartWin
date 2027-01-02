use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::backup::{backup_between_locations, restore_backup_between_locations};
use crate::block::BlockDevice;
use crate::clone::{
    CloneDiskPartitionShare, CloneDiskResizeOptions, CloneLocation, ClonePartitionTarget,
    clone_disk_between_locations_with_options, clone_partition_between_locations,
};
use crate::disk::enumerate_disks;
use crate::engine::{CreatePartitionOptions, PartitionMetadataUpdate};
use crate::error::{Error, Result};
use crate::partition::gpt;
use crate::partition::table::TableModel;
use crate::partition::PartitionTable;
use crate::physical::PhysicalDiskDevice;
use crate::service;

/// Stable reference to a physical disk so scheduled operations survive
/// different disk numbering between the online Windows session and WinPE.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OfflineDiskRef {
    Gpt {
        disk_guid: String,
        size_bytes: u64,
    },
    Mbr {
        disk_signature: u32,
        size_bytes: u64,
    },
    Unknown {
        index: u32,
        size_bytes: u64,
    },
}

impl OfflineDiskRef {
    pub fn describe(&self) -> String {
        match self {
            OfflineDiskRef::Gpt { disk_guid, .. } => format!("GPT {disk_guid}"),
            OfflineDiskRef::Mbr { disk_signature, .. } => {
                format!("MBR 0x{disk_signature:08X}")
            }
            OfflineDiskRef::Unknown { index, .. } => format!("disco {index}"),
        }
    }
}

/// Captures a stable identity for an online physical disk.
pub fn capture_disk_ref(disk_index: u32) -> Result<OfflineDiskRef> {
    let mut device = PhysicalDiskDevice::open_read_only(disk_index)?;
    let size_bytes = device.size_bytes();
    match TableModel::read_from(&mut device) {
        Ok(TableModel::Gpt(gpt)) => Ok(OfflineDiskRef::Gpt {
            disk_guid: gpt::format_guid(&gpt.header.disk_guid),
            size_bytes,
        }),
        Ok(TableModel::Mbr(mbr)) => Ok(OfflineDiskRef::Mbr {
            disk_signature: mbr.raw.disk_signature,
            size_bytes,
        }),
        Err(_) => Ok(OfflineDiskRef::Unknown {
            index: disk_index,
            size_bytes,
        }),
    }
}

/// Resolves an offline disk reference to the current Windows disk number.
pub fn resolve_disk_ref(reference: &OfflineDiskRef) -> Result<u32> {
    let disks = enumerate_disks()?;
    let mut matches: Vec<u32> = Vec::new();
    match reference {
        OfflineDiskRef::Gpt {
            disk_guid,
            size_bytes,
        } => {
            for disk in &disks {
                if disk.size_bytes == *size_bytes
                    && let PartitionTable::Gpt(table) = &disk.table
                    && table.disk_guid.eq_ignore_ascii_case(disk_guid)
                {
                    matches.push(disk.index);
                }
            }
        }
        OfflineDiskRef::Mbr {
            disk_signature,
            size_bytes,
        } => {
            for disk in &disks {
                if disk.size_bytes == *size_bytes
                    && let PartitionTable::Mbr(table) = &disk.table
                    && table.disk_signature == *disk_signature
                {
                    matches.push(disk.index);
                }
            }
        }
        OfflineDiskRef::Unknown { index, size_bytes } => {
            if let Some(disk) = disks
                .iter()
                .find(|disk| disk.index == *index && disk.size_bytes == *size_bytes)
            {
                return Ok(disk.index);
            }
            for disk in &disks {
                if disk.size_bytes == *size_bytes
                    && matches!(disk.table, PartitionTable::Unknown)
                {
                    matches.push(disk.index);
                }
            }
            if matches.is_empty() {
                for disk in &disks {
                    if disk.size_bytes == *size_bytes {
                        matches.push(disk.index);
                    }
                }
            }
        }
    }
    match matches.as_slice() {
        [single] => Ok(*single),
        [] => Err(Error::Operation(format!(
            "no se encontró el disco {} en este entorno",
            reference.describe()
        ))),
        many => Err(Error::Operation(format!(
            "el disco {} es ambiguo en este entorno (coincide con los discos {:?})",
            reference.describe(),
            many
        ))),
    }
}

fn default_resize_partitions() -> bool {
    true
}

/// One operation scheduled for the offline agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OfflineOperation {
    ResizePartition {
        disk: OfflineDiskRef,
        partition: u32,
        new_size_bytes: u64,
        table_only: bool,
    },
    MovePartition {
        disk: OfflineDiskRef,
        partition: u32,
        delta_bytes: i64,
    },
    FormatPartition {
        disk: OfflineDiskRef,
        partition: u32,
        filesystem: String,
        label: String,
        quick: bool,
        force_dismount: bool,
        close_handles: bool,
    },
    EditPartition {
        disk: OfflineDiskRef,
        partition: u32,
        update: PartitionMetadataUpdate,
    },
    SetLabel {
        disk: OfflineDiskRef,
        partition: u32,
        label: String,
    },
    SetLetter {
        disk: OfflineDiskRef,
        partition: u32,
        letter: Option<String>,
    },
    ConvertScheme {
        disk: OfflineDiskRef,
        scheme: String,
    },
    FormatDisk {
        disk: OfflineDiskRef,
        scheme: String,
    },
    CreatePartition {
        disk: OfflineDiskRef,
        options: CreatePartitionOptions,
    },
    DeletePartition {
        disk: OfflineDiskRef,
        partition: u32,
    },
    ClonePartition {
        source_disk: OfflineDiskRef,
        source_partition: u32,
        dest_disk: OfflineDiskRef,
        dest_partition: Option<u32>,
        name: Option<String>,
    },
    CloneDisk {
        source_disk: OfflineDiskRef,
        dest_disk: OfflineDiskRef,
        new_ids: bool,
        force_new_ids: bool,
        #[serde(default = "default_resize_partitions")]
        resize_partitions: bool,
        #[serde(default)]
        shares: Vec<CloneDiskPartitionShare>,
    },
    Backup {
        source_disk: OfflineDiskRef,
        partition: Option<u32>,
        file: String,
        compress: bool,
    },
    Restore {
        file: String,
        dest_disk: OfflineDiskRef,
        dest_partition: Option<u32>,
    },
    RepairBoot {
        disk: OfflineDiskRef,
        windows_partition: Option<u32>,
        windows_dir: Option<String>,
        firmware: Option<String>,
    },
}

impl OfflineOperation {
    pub fn label(&self) -> String {
        match self {
            OfflineOperation::ResizePartition {
                disk,
                partition,
                new_size_bytes,
                ..
            } => format!(
                "redimensionar partición {partition} de {} a {new_size_bytes} bytes",
                disk.describe()
            ),
            OfflineOperation::MovePartition {
                disk,
                partition,
                delta_bytes,
            } => format!(
                "mover partición {partition} de {} {delta_bytes:+} bytes",
                disk.describe()
            ),
            OfflineOperation::FormatPartition {
                disk,
                partition,
                filesystem,
                label,
                ..
            } => format!(
                "formatear partición {partition} de {} como {} (etiqueta '{}')",
                disk.describe(),
                filesystem.to_uppercase(),
                label
            ),
            OfflineOperation::EditPartition {
                disk, partition, ..
            } => format!(
                "editar metadatos de la partición {partition} de {}",
                disk.describe()
            ),
            OfflineOperation::SetLabel {
                disk,
                partition,
                label,
            } => format!(
                "cambiar etiqueta de la partición {partition} de {} a '{label}'",
                disk.describe()
            ),
            OfflineOperation::SetLetter {
                disk,
                partition,
                letter,
            } => format!(
                "asignar letra {} a la partición {partition} de {}",
                letter.as_deref().unwrap_or("(quitar)"),
                disk.describe()
            ),
            OfflineOperation::ConvertScheme { disk, scheme } => format!(
                "convertir {} a {}",
                disk.describe(),
                scheme.to_uppercase()
            ),
            OfflineOperation::FormatDisk { disk, scheme } => format!(
                "formatear {} como {}",
                disk.describe(),
                scheme.to_uppercase()
            ),
            OfflineOperation::CreatePartition { disk, options } => format!(
                "crear partición de {} bytes en {}",
                options.size_bytes,
                disk.describe()
            ),
            OfflineOperation::DeletePartition { disk, partition } => {
                format!("eliminar partición {partition} de {}", disk.describe())
            }
            OfflineOperation::ClonePartition {
                source_disk,
                source_partition,
                dest_disk,
                dest_partition,
                ..
            } => format!(
                "clonar partición {source_partition} de {} en {} (destino {})",
                source_disk.describe(),
                dest_disk.describe(),
                dest_partition
                    .map(|number| format!("partición {number}"))
                    .unwrap_or_else(|| "partición nueva".into())
            ),
            OfflineOperation::CloneDisk {
                source_disk,
                dest_disk,
                ..
            } => format!(
                "clonar disco {} en {}",
                source_disk.describe(),
                dest_disk.describe()
            ),
            OfflineOperation::Backup {
                source_disk,
                partition,
                file,
                ..
            } => format!(
                "backup de {} a {}",
                partition
                    .map(|number| format!("partición {number} de {}", source_disk.describe()))
                    .unwrap_or_else(|| format!("disco {}", source_disk.describe())),
                file
            ),
            OfflineOperation::Restore {
                file,
                dest_disk,
                dest_partition,
            } => format!(
                "restore de {} en {} ({})",
                file,
                dest_disk.describe(),
                dest_partition
                    .map(|number| format!("partición {number}"))
                    .unwrap_or_else(|| "destino por defecto".into())
            ),
            OfflineOperation::RepairBoot {
                disk, firmware, ..
            } => format!(
                "reparar BCD/arranque de {} ({})",
                disk.describe(),
                firmware.as_deref().unwrap_or("automático")
            ),
        }
    }
}

fn resolve_letter(letter: &Option<String>) -> Result<Option<char>> {
    match letter {
        None => Ok(None),
        Some(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let mut chars = trimmed.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphabetic() => Ok(Some(c.to_ascii_uppercase())),
                _ => Err(Error::Operation(format!(
                    "letra de unidad inválida: '{text}' (usa una letra A-Z)"
                ))),
            }
        }
    }
}

fn execute_operation(
    operation: &OfflineOperation,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<String> {
    match operation {
        OfflineOperation::ResizePartition {
            disk,
            partition,
            new_size_bytes,
            table_only,
        } => {
            let index = resolve_disk_ref(disk)?;
            let mut resize_progress = |_phase: &'static str, done: u64, total: u64| {
                if total > 0 {
                    progress(done, total);
                }
            };
            service::resize_physical_partition_with_progress(
                index,
                *partition,
                *new_size_bytes,
                *table_only,
                &mut resize_progress,
            )?;
            Ok(format!(
                "partición {partition} redimensionada a {new_size_bytes} bytes"
            ))
        }
        OfflineOperation::MovePartition {
            disk,
            partition,
            delta_bytes,
        } => {
            let index = resolve_disk_ref(disk)?;
            service::move_physical_partition(index, *partition, *delta_bytes)?;
            Ok(format!(
                "partición {partition} movida {delta_bytes:+} bytes"
            ))
        }
        OfflineOperation::FormatPartition {
            disk,
            partition,
            filesystem,
            label,
            quick,
            force_dismount,
            close_handles,
        } => {
            let index = resolve_disk_ref(disk)?;
            let closed = service::format_partition_filesystem_with_options(
                index,
                *partition,
                filesystem,
                label,
                *quick,
                *force_dismount,
                *close_handles,
            )?;
            if closed.is_empty() {
                Ok(format!(
                    "partición {partition} formateada como {}",
                    filesystem.to_uppercase()
                ))
            } else {
                Ok(format!(
                    "partición {partition} formateada como {} (aplicaciones cerradas: {})",
                    filesystem.to_uppercase(),
                    closed.join(", ")
                ))
            }
        }
        OfflineOperation::EditPartition {
            disk,
            partition,
            update,
        } => {
            let index = resolve_disk_ref(disk)?;
            service::edit_physical_partition(index, *partition, update)?;
            Ok(format!("partición {partition} editada"))
        }
        OfflineOperation::SetLabel {
            disk,
            partition,
            label,
        } => {
            let index = resolve_disk_ref(disk)?;
            service::set_partition_volume_label(index, *partition, label)?;
            Ok(format!("etiqueta de partición {partition} actualizada"))
        }
        OfflineOperation::SetLetter {
            disk,
            partition,
            letter,
        } => {
            let index = resolve_disk_ref(disk)?;
            let letter = resolve_letter(letter)?;
            service::set_partition_drive_letter(index, *partition, letter)?;
            Ok(format!("letra de partición {partition} actualizada"))
        }
        OfflineOperation::ConvertScheme { disk, scheme } => {
            let index = resolve_disk_ref(disk)?;
            let outcome = service::convert_physical_disk_scheme(index, scheme)?;
            Ok(format!(
                "disco convertido de {} a {} ({} particiones)",
                outcome.from, outcome.to, outcome.partitions
            ))
        }
        OfflineOperation::FormatDisk { disk, scheme } => {
            let index = resolve_disk_ref(disk)?;
            service::format_physical_disk(index, scheme)?;
            Ok(format!(
                "disco formateado como {}",
                scheme.to_uppercase()
            ))
        }
        OfflineOperation::CreatePartition { disk, options } => {
            let index = resolve_disk_ref(disk)?;
            let number = service::create_physical_partition(index, options)?;
            Ok(format!(
                "partición {number} creada ({} bytes)",
                options.size_bytes
            ))
        }
        OfflineOperation::DeletePartition { disk, partition } => {
            let index = resolve_disk_ref(disk)?;
            service::delete_physical_partition(index, *partition)?;
            Ok(format!("partición {partition} eliminada"))
        }
        OfflineOperation::ClonePartition {
            source_disk,
            source_partition,
            dest_disk,
            dest_partition,
            name,
        } => {
            let source_index = resolve_disk_ref(source_disk)?;
            let dest_index = resolve_disk_ref(dest_disk)?;
            let target = match dest_partition {
                Some(partition_number) => ClonePartitionTarget::Existing {
                    partition_number: *partition_number,
                },
                None => ClonePartitionTarget::New { name: name.clone() },
            };
            let report = clone_partition_between_locations(
                &CloneLocation::Physical(source_index),
                *source_partition,
                &CloneLocation::Physical(dest_index),
                target,
                progress,
                cancel,
            )?;
            Ok(format!(
                "partición {} clonada en la partición {} ({} bytes, SHA-256 {})",
                report.source_partition,
                report.dest_partition,
                report.bytes_copied,
                report.sha256
            ))
        }
        OfflineOperation::CloneDisk {
            source_disk,
            dest_disk,
            new_ids,
            force_new_ids,
            resize_partitions,
            shares,
        } => {
            let source_index = resolve_disk_ref(source_disk)?;
            let dest_index = resolve_disk_ref(dest_disk)?;
            let options = CloneDiskResizeOptions {
                resize_partitions: *resize_partitions,
                shares: shares.clone(),
            };
            let report = clone_disk_between_locations_with_options(
                &CloneLocation::Physical(source_index),
                &CloneLocation::Physical(dest_index),
                *new_ids,
                *force_new_ids,
                &options,
                progress,
                cancel,
            )?;
            Ok(format!(
                "disco clonado: {} particiones, {} bytes, SHA-256 {}",
                report.partitions_copied, report.bytes_copied, report.sha256
            ))
        }
        OfflineOperation::Backup {
            source_disk,
            partition,
            file,
            compress,
        } => {
            let source_index = resolve_disk_ref(source_disk)?;
            let report = backup_between_locations(
                &CloneLocation::Physical(source_index),
                *partition,
                Path::new(file),
                *compress,
                progress,
                cancel,
            )?;
            Ok(format!(
                "backup creado en {file} ({} bytes, SHA-256 {})",
                report.archive_bytes, report.info.sha256
            ))
        }
        OfflineOperation::Restore {
            file,
            dest_disk,
            dest_partition,
        } => {
            let dest_index = resolve_disk_ref(dest_disk)?;
            let report = restore_backup_between_locations(
                Path::new(file),
                &CloneLocation::Physical(dest_index),
                *dest_partition,
                progress,
                cancel,
            )?;
            Ok(format!(
                "restore completado en {} ({} bytes escritos, SHA-256 {})",
                dest_partition
                    .map(|number| format!("partición {number}"))
                    .unwrap_or_else(|| "destino".into()),
                report.bytes_written,
                report.sha256
            ))
        }
        OfflineOperation::RepairBoot {
            disk,
            windows_partition,
            windows_dir,
            firmware,
        } => {
            let index = resolve_disk_ref(disk)?;
            let report = crate::bcd::repair_boot_on_disk(
                index,
                *windows_partition,
                windows_dir.as_deref().map(Path::new),
                firmware.as_deref(),
                false,
            )?;
            Ok(format!(
                "BCD reparado en la partición {} ({}, firmware {})",
                report.target_partition, report.bcd_path, report.firmware
            ))
        }
    }
}

/// Executes a single offline operation directly (used by the WinPE UI for
/// immediate actions that are not part of a transactional partition plan).
pub fn execute_offline_operation(
    operation: &OfflineOperation,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<String> {
    execute_operation(operation, progress, cancel)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfflineState {
    Pending,
    Running,
    Done,
    Failed,
}

impl OfflineState {
    pub fn label(self) -> &'static str {
        match self {
            OfflineState::Pending => "pendiente",
            OfflineState::Running => "en ejecución",
            OfflineState::Done => "completada",
            OfflineState::Failed => "fallida",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineEntry {
    pub id: u64,
    pub operation: OfflineOperation,
    pub state: OfflineState,
    pub attempts: u32,
    pub error: Option<String>,
    pub result: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineQueue {
    pub version: u32,
    pub next_id: u64,
    pub operations: Vec<OfflineEntry>,
}

impl Default for OfflineQueue {
    fn default() -> Self {
        Self {
            version: 1,
            next_id: 1,
            operations: Vec::new(),
        }
    }
}

impl OfflineQueue {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err.into()),
        };
        let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let queue: Self = serde_json::from_slice(bytes)
            .map_err(|err| Error::Operation(format!("cola offline inválida: {err}")))?;
        if queue.version != 1 {
            return Err(Error::Operation(format!(
                "versión de cola offline no soportada: {}",
                queue.version
            )));
        }
        Ok(queue)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|err| Error::Operation(format!("no se pudo serializar la cola offline: {err}")))?;
        crate::clone::write_file_atomic(path, &bytes)
    }

    pub fn enqueue(&mut self, operation: OfflineOperation) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.operations.push(OfflineEntry {
            id,
            operation,
            state: OfflineState::Pending,
            attempts: 0,
            error: None,
            result: None,
        });
        id
    }

    pub fn remove(&mut self, id: u64) -> Result<()> {
        let before = self.operations.len();
        self.operations.retain(|entry| entry.id != id);
        if self.operations.len() == before {
            return Err(Error::Operation(format!(
                "no existe una operación offline con id {id}"
            )));
        }
        Ok(())
    }

    pub fn clear(&mut self) -> usize {
        let count = self.operations.len();
        self.operations.clear();
        count
    }

    pub fn reset(&mut self, id: Option<u64>) -> Result<usize> {
        let mut count = 0;
        for entry in &mut self.operations {
            if id.is_none_or(|target| entry.id == target)
                && matches!(entry.state, OfflineState::Failed | OfflineState::Running)
            {
                entry.state = OfflineState::Pending;
                entry.error = None;
                entry.result = None;
                count += 1;
            }
        }
        if let Some(target) = id
            && count == 0
            && !self.operations.iter().any(|entry| entry.id == target)
        {
            return Err(Error::Operation(format!(
                "no existe una operación offline con id {target}"
            )));
        }
        Ok(count)
    }

    pub fn pending_count(&self) -> usize {
        self.operations
            .iter()
            .filter(|entry| matches!(entry.state, OfflineState::Pending | OfflineState::Running))
            .count()
    }
}

/// Default queue path visible from both Windows and WinPE (ProgramData).
pub fn default_offline_queue_path() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("PartWin").join("offline").join("queue.json")
}

/// Locates a queue for the offline agent: explicit environment variable,
/// ProgramData, or any drive letter containing the default queue path.
/// Path of the state file listing BitLocker volumes suspended by PartWin that
/// the agent should re-protect after finishing the offline queue.
pub fn bitlocker_state_path(queue_path: &Path) -> PathBuf {
    queue_path.with_file_name("bitlocker-suspended.json")
}

pub fn list_suspended_bitlocker_volumes(queue_path: &Path) -> Result<Vec<String>> {
    let path = bitlocker_state_path(queue_path);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(bytes)
        .map_err(|err| Error::Operation(format!("estado de BitLocker inválido: {err}")))
}

fn save_suspended_bitlocker_volumes(queue_path: &Path, volumes: &[String]) -> Result<()> {
    let path = bitlocker_state_path(queue_path);
    if volumes.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    let bytes = serde_json::to_vec_pretty(volumes)
        .map_err(|err| Error::Operation(format!("no se pudo serializar el estado de BitLocker: {err}")))?;
    crate::clone::write_file_atomic(&path, &bytes)
}

pub fn record_suspended_bitlocker_volume(queue_path: &Path, volume: &str) -> Result<()> {
    let mut volumes = list_suspended_bitlocker_volumes(queue_path)?;
    if !volumes.iter().any(|existing| existing.eq_ignore_ascii_case(volume)) {
        volumes.push(volume.to_string());
        save_suspended_bitlocker_volumes(queue_path, &volumes)?;
    }
    Ok(())
}

pub fn remove_suspended_bitlocker_volume(queue_path: &Path, volume: &str) -> Result<()> {
    let mut volumes = list_suspended_bitlocker_volumes(queue_path)?;
    volumes.retain(|existing| !existing.eq_ignore_ascii_case(volume));
    save_suspended_bitlocker_volumes(queue_path, &volumes)
}

fn resume_suspended_bitlocker(options: &OfflineRunOptions, log: &mut dyn FnMut(&str)) {
    let volumes = match list_suspended_bitlocker_volumes(&options.queue_path) {
        Ok(volumes) => volumes,
        Err(err) => {
            log(&format!("Aviso: no se pudo leer el estado de BitLocker: {err}"));
            return;
        }
    };
    if volumes.is_empty() {
        return;
    }
    let mut remaining = Vec::new();
    for volume in volumes {
        match crate::bitlocker::resume_protection(&volume) {
            Ok(changed) => {
                log(&format!(
                    "BitLocker: protección {} en {volume}",
                    if changed { "reactivada" } else { "ya activa" }
                ));
            }
            Err(err) => {
                log(&format!(
                    "Aviso: no se pudo reactivar BitLocker en {volume}: {err}; reintenta con 'partwin bitlocker resume --volume {volume}'"
                ));
                remaining.push(volume);
            }
        }
    }
    let _ = save_suspended_bitlocker_volumes(&options.queue_path, &remaining);
}

pub fn find_agent_queue_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PARTWIN_OFFLINE_QUEUE") {
        return Some(PathBuf::from(path));
    }
    let default = default_offline_queue_path();
    if default.exists() {
        return Some(default);
    }
    for letter in b'A'..=b'Z' {
        let root = PathBuf::from(format!("{}:\\", letter as char));
        if !root.exists() {
            continue;
        }
        let candidate = root
            .join("ProgramData")
            .join("PartWin")
            .join("offline")
            .join("queue.json");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineProgress {
    pub operation_id: u64,
    pub completed_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct OfflineRunOptions {
    pub queue_path: PathBuf,
    pub progress_path: Option<PathBuf>,
    pub retry_failed: bool,
    pub dry_run: bool,
}

impl OfflineRunOptions {
    pub fn new(queue_path: PathBuf) -> Self {
        Self {
            queue_path,
            progress_path: None,
            retry_failed: false,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfflineRunReport {
    pub processed: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub pending: usize,
    pub dry_run: bool,
}

/// Executes pending offline operations in queue order.
///
/// A `Running` entry left by a crashed agent is retried. A failure marks the
/// entry as `Failed` and stops processing later operations so dependent steps
/// are not executed out of order.
pub fn run_offline_queue(
    options: &OfflineRunOptions,
    log: &mut dyn FnMut(&str),
) -> Result<OfflineRunReport> {
    run_offline_queue_with_cancel(options, log, &|| false)
}

/// Like [`run_offline_queue`], with a cancellation callback checked between
/// operations and passed to operations that support cancellation (copy/move).
pub fn run_offline_queue_with_cancel(
    options: &OfflineRunOptions,
    log: &mut dyn FnMut(&str),
    cancel: &dyn Fn() -> bool,
) -> Result<OfflineRunReport> {
    let mut queue = OfflineQueue::load(&options.queue_path)?;
    if options.dry_run {
        for entry in &queue.operations {
            if matches!(entry.state, OfflineState::Pending | OfflineState::Running)
                || (options.retry_failed && entry.state == OfflineState::Failed)
            {
                log(&format!(
                    "[simulación] [{}] {} ({})",
                    entry.id,
                    entry.operation.label(),
                    entry.state.label()
                ));
            }
        }
        return Ok(OfflineRunReport {
            processed: 0,
            succeeded: 0,
            failed: 0,
            pending: queue.pending_count(),
            dry_run: true,
        });
    }
    let ids: Vec<u64> = queue
        .operations
        .iter()
        .filter(|entry| {
            matches!(entry.state, OfflineState::Pending | OfflineState::Running)
                || (options.retry_failed && entry.state == OfflineState::Failed)
        })
        .map(|entry| entry.id)
        .collect();
    let mut report = OfflineRunReport::default();
    for id in ids {
        if cancel() {
            log("cancelado por el usuario; las operaciones pendientes se conservan");
            break;
        }
        let Some(index) = queue.operations.iter().position(|entry| entry.id == id) else {
            continue;
        };
        {
            let entry = &mut queue.operations[index];
            entry.state = OfflineState::Running;
            entry.error = None;
            entry.result = None;
            entry.attempts += 1;
        }
        queue.save_atomic(&options.queue_path)?;
        let operation = queue.operations[index].operation.clone();
        log(&format!("[{id}] iniciando: {}", operation.label()));
        let progress_path = options.progress_path.clone();
        let mut last_write = Instant::now();
        let mut last_done = 0u64;
        let mut progress = |done: u64, total: u64| {
            if let Some(path) = &progress_path {
                let now = Instant::now();
                if done == total
                    || done.saturating_sub(last_done) >= 64 * 1024 * 1024
                    || now.duration_since(last_write) >= Duration::from_millis(500)
                {
                    let progress = OfflineProgress {
                        operation_id: id,
                        completed_bytes: done,
                        total_bytes: total,
                    };
                    if let Ok(bytes) = serde_json::to_vec(&progress) {
                        let _ = crate::clone::write_file_atomic(path, &bytes);
                    }
                    last_done = done;
                    last_write = now;
                }
            }
        };
        let outcome = execute_operation(&operation, &mut progress, cancel);
        let entry = &mut queue.operations[index];
        match outcome {
            Ok(summary) => {
                entry.state = OfflineState::Done;
                entry.result = Some(summary.clone());
                queue.save_atomic(&options.queue_path)?;
                log(&format!("[{id}] completada: {summary}"));
                report.processed += 1;
                report.succeeded += 1;
            }
            Err(err) => {
                let message = err.to_string();
                entry.state = OfflineState::Failed;
                entry.error = Some(message.clone());
                queue.save_atomic(&options.queue_path)?;
                log(&format!("[{id}] falló: {message}"));
                report.processed += 1;
                report.failed += 1;
                break;
            }
        }
    }
    resume_suspended_bitlocker(options, log);
    report.pending = queue.pending_count();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("partwin-offline-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!(
            "{name}-{}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn sample_operation() -> OfflineOperation {
        OfflineOperation::SetLabel {
            disk: OfflineDiskRef::Gpt {
                disk_guid: "00000000-0000-0000-0000-000000000000".into(),
                size_bytes: 1024,
            },
            partition: 1,
            label: "Datos".into(),
        }
    }

    #[test]
    fn queue_load_accepts_utf8_bom() {
        let path = temp_path("bom");
        let mut queue = OfflineQueue::default();
        queue.enqueue(sample_operation());
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(&serde_json::to_vec(&queue).unwrap());
        std::fs::write(&path, bytes).unwrap();
        let loaded = OfflineQueue::load(&path).unwrap();
        assert_eq!(loaded.operations.len(), 1);
        assert_eq!(loaded.operations[0].state, OfflineState::Pending);
    }

    #[test]
    fn cancel_before_operation_keeps_pending() {
        let path = temp_path("cancel");
        let mut queue = OfflineQueue::default();
        queue.enqueue(sample_operation());
        queue.save_atomic(&path).unwrap();
        let options = OfflineRunOptions::new(path.clone());
        let mut log = |_message: &str| {};
        let report =
            run_offline_queue_with_cancel(&options, &mut log, &|| true).unwrap();
        assert_eq!(report.processed, 0);
        assert_eq!(report.pending, 1);
        let loaded = OfflineQueue::load(&path).unwrap();
        assert_eq!(loaded.operations[0].state, OfflineState::Pending);
    }

    #[test]
    fn queue_roundtrips_and_tracks_states() {
        let path = temp_path("queue");
        let mut queue = OfflineQueue::default();
        let first = queue.enqueue(sample_operation());
        let second = queue.enqueue(OfflineOperation::DeletePartition {
            disk: OfflineDiskRef::Mbr {
                disk_signature: 0x1234_5678,
                size_bytes: 2048,
            },
            partition: 2,
        });
        assert_eq!((first, second), (1, 2));
        assert_eq!(queue.pending_count(), 2);
        queue.operations[0].state = OfflineState::Failed;
        queue.operations[0].error = Some("falló".into());
        queue.operations[1].state = OfflineState::Running;
        queue.save_atomic(&path).unwrap();

        let mut loaded = OfflineQueue::load(&path).unwrap();
        assert_eq!(loaded.operations.len(), 2);
        assert_eq!(loaded.operations[0].state, OfflineState::Failed);
        assert_eq!(loaded.operations[1].state, OfflineState::Running);
        assert_eq!(loaded.pending_count(), 1);
        assert_eq!(loaded.reset(None).unwrap(), 2);
        assert_eq!(loaded.pending_count(), 2);
        loaded.remove(1).unwrap();
        assert_eq!(loaded.operations.len(), 1);
        assert!(loaded.remove(99).is_err());
        assert_eq!(loaded.clear(), 1);
        assert!(loaded.operations.is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn queue_missing_file_starts_empty_and_resume_keeps_order() {
        let path = temp_path("missing");
        let _ = std::fs::remove_file(&path);
        let mut queue = OfflineQueue::load(&path).unwrap();
        queue.enqueue(sample_operation());
        queue.enqueue(sample_operation());
        queue.operations[0].state = OfflineState::Running;
        queue.save_atomic(&path).unwrap();
        let loaded = OfflineQueue::load(&path).unwrap();
        let ids: Vec<u64> = loaded.operations.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(loaded.operations[0].state, OfflineState::Running);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn dry_run_executes_nothing() {
        let path = temp_path("dry-run");
        let mut queue = OfflineQueue::default();
        queue.enqueue(sample_operation());
        queue.save_atomic(&path).unwrap();
        let mut messages = Vec::new();
        let report = run_offline_queue(
            &OfflineRunOptions {
                queue_path: path.clone(),
                progress_path: None,
                retry_failed: false,
                dry_run: true,
            },
            &mut |message| messages.push(message.to_string()),
        )
        .unwrap();
        assert!(report.dry_run);
        assert_eq!(report.processed, 0);
        assert_eq!(report.pending, 1);
        assert_eq!(messages.len(), 1);
        let loaded = OfflineQueue::load(&path).unwrap();
        assert_eq!(loaded.operations[0].state, OfflineState::Pending);
        let _ = std::fs::remove_file(path);
    }
}
