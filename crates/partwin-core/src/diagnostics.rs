use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use windows_sys::Win32::UI::Shell::IsUserAnAdmin;

use crate::bitlocker::{BitLockerLock, BitLockerProtection, BitLockerVolumeStatus, query_volume};
use crate::disk::enumerate_disks;
use crate::error::{Error, Result};
use crate::journal::pending_journal_paths;
use crate::offline::{
    OfflineQueue, OfflineState, default_offline_queue_path, list_suspended_bitlocker_volumes,
};
use crate::partition::PartitionTable;

const MAX_LOG_TAIL_BYTES: usize = 32 * 1024;
const MAX_LOG_FILES: usize = 20;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsReport {
    pub partwin_version: String,
    pub generated_at_unix: u64,
    pub os: String,
    pub arch: String,
    pub elevated: bool,
    pub queue: DiagnosticsQueue,
    pub suspended_bitlocker_volumes: Vec<String>,
    pub suspended_bitlocker_error: Option<String>,
    pub pending_journal_disks: Vec<u32>,
    pub pending_journal_error: Option<String>,
    pub bitlocker_system_volume: DiagnosticsBitLocker,
    pub disks: Vec<DiagnosticsDisk>,
    pub disks_error: Option<String>,
    pub tools: DiagnosticsTools,
    pub logs: Vec<DiagnosticsLog>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsQueue {
    pub path: String,
    pub exists: bool,
    pub error: Option<String>,
    pub total: usize,
    pub pending: usize,
    pub running: usize,
    pub done: usize,
    pub failed: usize,
    pub next_id: u64,
    pub operations: Vec<DiagnosticsQueueOperation>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsQueueOperation {
    pub id: u64,
    pub label: String,
    pub state: String,
    pub attempts: u32,
    pub error: Option<String>,
    pub result: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsBitLocker {
    pub volume: String,
    pub supported: bool,
    pub exists: bool,
    pub volume_status: String,
    pub protection: bool,
    pub locked: bool,
    pub encryption_percentage: Option<f64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsDisk {
    pub index: u32,
    pub path: String,
    pub size_bytes: u64,
    pub sector_size: u32,
    pub scheme: String,
    pub partitions: Vec<DiagnosticsPartition>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsPartition {
    pub number: u32,
    pub offset_bytes: u64,
    pub size_bytes: u64,
    pub type_id: String,
    pub type_name: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsTools {
    pub system_root: String,
    pub manage_bde: bool,
    pub bcdboot: bool,
    pub powershell: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsLog {
    pub path: String,
    pub bytes: u64,
    pub modified_unix: Option<u64>,
    pub truncated: bool,
    pub tail: String,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn offline_state_name(state: OfflineState) -> &'static str {
    match state {
        OfflineState::Pending => "pending",
        OfflineState::Running => "running",
        OfflineState::Done => "done",
        OfflineState::Failed => "failed",
    }
}

fn summarize_queue(path: &Path) -> DiagnosticsQueue {
    let exists = path.is_file();
    let mut summary = DiagnosticsQueue {
        path: path.display().to_string(),
        exists,
        error: None,
        total: 0,
        pending: 0,
        running: 0,
        done: 0,
        failed: 0,
        next_id: 1,
        operations: Vec::new(),
    };
    if !exists {
        return summary;
    }
    match OfflineQueue::load(path) {
        Ok(queue) => {
            summary.next_id = queue.next_id;
            summary.total = queue.operations.len();
            for entry in queue.operations {
                match entry.state {
                    OfflineState::Pending => summary.pending += 1,
                    OfflineState::Running => summary.running += 1,
                    OfflineState::Done => summary.done += 1,
                    OfflineState::Failed => summary.failed += 1,
                }
                summary.operations.push(DiagnosticsQueueOperation {
                    id: entry.id,
                    label: entry.operation.label(),
                    state: offline_state_name(entry.state).to_string(),
                    attempts: entry.attempts,
                    error: entry.error,
                    result: entry.result,
                });
            }
        }
        Err(err) => summary.error = Some(err.to_string()),
    }
    summary
}

fn summarize_bitlocker() -> DiagnosticsBitLocker {
    match query_volume("C:") {
        Ok(status) => DiagnosticsBitLocker {
            volume: status.volume,
            supported: status.supported,
            exists: status.exists,
            volume_status: match status.volume_status {
                BitLockerVolumeStatus::FullyDecrypted => "fullyDecrypted",
                BitLockerVolumeStatus::FullyEncrypted => "fullyEncrypted",
                BitLockerVolumeStatus::EncryptionInProgress => "encryptionInProgress",
                BitLockerVolumeStatus::DecryptionInProgress => "decryptionInProgress",
                BitLockerVolumeStatus::EncryptionPaused => "encryptionPaused",
                BitLockerVolumeStatus::DecryptionPaused => "decryptionPaused",
                BitLockerVolumeStatus::Unknown => "unknown",
            }
            .to_string(),
            protection: status.protection == BitLockerProtection::On,
            locked: status.lock == BitLockerLock::Locked,
            encryption_percentage: status.encryption_percentage,
            error: None,
        },
        Err(err) => DiagnosticsBitLocker {
            volume: "C:".into(),
            supported: false,
            exists: false,
            volume_status: "unknown".into(),
            protection: false,
            locked: false,
            encryption_percentage: None,
            error: Some(err.to_string()),
        },
    }
}

fn summarize_disks() -> std::result::Result<Vec<DiagnosticsDisk>, String> {
    let disks = enumerate_disks().map_err(|err| err.to_string())?;
    Ok(disks
        .into_iter()
        .map(|disk| {
            let (scheme, partitions): (&str, &[crate::partition::PartitionInfo]) = match &disk.table {
                PartitionTable::Gpt(table) => ("gpt", &table.partitions),
                PartitionTable::Mbr(table) => ("mbr", &table.partitions),
                PartitionTable::Unknown => ("unknown", &[]),
            };
            DiagnosticsDisk {
                index: disk.index,
                path: disk.path,
                size_bytes: disk.size_bytes,
                sector_size: disk.sector_size,
                scheme: scheme.to_string(),
                partitions: partitions
                    .iter()
                    .map(|partition| DiagnosticsPartition {
                        number: partition.number,
                        offset_bytes: partition.offset_bytes,
                        size_bytes: partition.size_bytes,
                        type_id: partition.type_id.clone(),
                        type_name: partition.type_name.clone(),
                        name: partition.name.clone(),
                    })
                    .collect(),
            }
        })
        .collect())
}

fn summarize_tools() -> DiagnosticsTools {
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let system32 = system_root.join("System32");
    DiagnosticsTools {
        system_root: system_root.display().to_string(),
        manage_bde: system32.join("manage-bde.exe").is_file(),
        bcdboot: system32.join("bcdboot.exe").is_file(),
        powershell: system32.join("WindowsPowerShell").join("v1.0").join("powershell.exe").is_file(),
    }
}

fn collect_log_files(queue_path: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(parent) = queue_path.parent() {
        dirs.push(parent.to_path_buf());
    }
    let program_data = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    dirs.push(program_data.join("PartWin").join("offline"));
    dirs.push(program_data.join("PartWin").join("winpe"));
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local_app_data).join("PartWin").join("logs"));
    }
    let mut files = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let extension = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(str::to_ascii_lowercase);
            if matches!(extension.as_deref(), Some("log") | Some("txt")) {
                files.push(path);
            }
        }
    }
    files.sort();
    files.dedup();
    files.truncate(MAX_LOG_FILES);
    files
}

fn read_log(path: &Path) -> Option<DiagnosticsLog> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let truncated = metadata.len() > MAX_LOG_TAIL_BYTES as u64;
    if truncated {
        file.seek(SeekFrom::Start(metadata.len() - MAX_LOG_TAIL_BYTES as u64))
            .ok()?;
    }
    let mut tail_bytes = Vec::new();
    file.read_to_end(&mut tail_bytes).ok()?;
    if tail_bytes.len() > MAX_LOG_TAIL_BYTES {
        tail_bytes = tail_bytes[tail_bytes.len() - MAX_LOG_TAIL_BYTES..].to_vec();
    }
    Some(DiagnosticsLog {
        path: path.display().to_string(),
        bytes: metadata.len(),
        modified_unix: metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs()),
        truncated,
        tail: String::from_utf8_lossy(&tail_bytes).into_owned(),
    })
}

fn collect_logs(queue_path: &Path) -> Vec<DiagnosticsLog> {
    collect_log_files(queue_path)
        .iter()
        .filter_map(|path| read_log(path))
        .collect()
}

/// Builds a support diagnostics report without modifying disks, queues or
/// BitLocker state. `include_logs` adds tail snippets of known log files.
pub fn build_diagnostics_report(
    queue_path: Option<&Path>,
    include_logs: bool,
) -> DiagnosticsReport {
    let queue_path = queue_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_offline_queue_path);
    let (suspended_bitlocker_volumes, suspended_bitlocker_error) =
        match list_suspended_bitlocker_volumes(&queue_path) {
            Ok(volumes) => (volumes, None),
            Err(err) => (Vec::new(), Some(err.to_string())),
        };
    let (pending_journal_disks, pending_journal_error) = match pending_journal_paths() {
        Ok(pending) => (pending.into_iter().map(|(disk, _)| disk).collect(), None),
        Err(err) => (Vec::new(), Some(err.to_string())),
    };
    let (disks, disks_error) = match summarize_disks() {
        Ok(disks) => (disks, None),
        Err(err) => (Vec::new(), Some(err)),
    };
    let logs = if include_logs {
        collect_logs(&queue_path)
    } else {
        Vec::new()
    };
    DiagnosticsReport {
        partwin_version: env!("CARGO_PKG_VERSION").to_string(),
        generated_at_unix: unix_now(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        elevated: unsafe { IsUserAnAdmin() != 0 },
        queue: summarize_queue(&queue_path),
        suspended_bitlocker_volumes,
        suspended_bitlocker_error,
        pending_journal_disks,
        pending_journal_error,
        bitlocker_system_volume: summarize_bitlocker(),
        disks,
        disks_error,
        tools: summarize_tools(),
        logs,
    }
}

/// Serializes a diagnostics report as pretty JSON and writes it atomically.
pub fn write_diagnostics_report(report: &DiagnosticsReport, path: &Path) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(report)
        .map_err(|err| Error::Operation(format!("no se pudo serializar el diagnóstico: {err}")))?;
    bytes.push(b'\n');
    crate::clone::write_file_atomic(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::offline::OfflineQueue;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("partwin-diagnostics-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{name}-{}", std::process::id()))
    }

    #[test]
    fn log_reader_truncates_large_files_to_tail() {
        let dir = temp_dir("logs");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.log");
        let mut content = vec![b'x'; MAX_LOG_TAIL_BYTES + 4096];
        content.extend_from_slice(b"TAIL-MARKER");
        std::fs::write(&path, content).unwrap();
        let log = read_log(&path).unwrap();
        assert!(log.truncated);
        assert!(log.tail.ends_with("TAIL-MARKER"));
        assert!(log.tail.len() <= MAX_LOG_TAIL_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queue_summary_counts_states_and_missing_file() {
        let dir = temp_dir("queue");
        std::fs::create_dir_all(&dir).unwrap();
        let queue_path = dir.join("queue.json");
        let missing = summarize_queue(&queue_path);
        assert!(!missing.exists);
        assert_eq!(missing.total, 0);

        OfflineQueue::default().save_atomic(&queue_path).unwrap();
        let summary = summarize_queue(&queue_path);
        assert!(summary.exists);
        assert_eq!(summary.total, 0);
        assert_eq!(summary.next_id, 1);
        std::fs::write(&queue_path, b"not json").unwrap();
        let invalid = summarize_queue(&queue_path);
        assert!(invalid.error.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
