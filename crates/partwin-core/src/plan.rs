use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::block::BlockDevice;
use crate::engine::{CreatePartitionOptions, DiskEngine, PartitionMetadataUpdate};
use crate::error::{Error, Result};
use crate::journal::Journal;
use crate::move_plan;

/// Cooperative cancellation flag shared between a plan runner and callers
/// (for example a Tauri command and a cancel button).
#[derive(Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn reset(&self) {
        self.flag.store(false, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// One operation in a transactional plan applied to a partition table.
#[derive(Debug, Clone)]
pub enum PlanOperation {
    Create(CreatePartitionOptions),
    Delete {
        partition_number: u32,
    },
    /// Resizes only the partition table entry. Filesystem-aware resizing is
    /// not part of a plan transaction because it cannot be rolled back with
    /// the partition table.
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
        update: PartitionMetadataUpdate,
    },
}

impl PlanOperation {
    pub fn kind(&self) -> &'static str {
        match self {
            PlanOperation::Create(_) => "create",
            PlanOperation::Delete { .. } => "delete",
            PlanOperation::ResizeTable { .. } => "resizeTable",
            PlanOperation::Move { .. } => "move",
            PlanOperation::Edit { .. } => "edit",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlanProgress {
    pub operation_index: usize,
    pub operation_count: usize,
    pub kind: &'static str,
    /// `start`, `copy` or `done`.
    pub phase: &'static str,
    pub completed_bytes: u64,
    pub total_bytes: u64,
}

/// Applies `operations` in order to an open engine without committing it.
///
/// The caller owns the engine/session and must commit on success or roll back
/// on error. Destination bytes overwritten by moves are recorded in `undo` so
/// the caller can restore them when rolling back a multi-operation plan.
pub fn apply_operations(
    engine: &mut DiskEngine<'_>,
    undo: &mut Journal,
    operations: &[PlanOperation],
    progress: &mut dyn FnMut(PlanProgress),
    cancel: &CancelToken,
) -> Result<()> {
    let operation_count = operations.len();
    let is_cancelled = || cancel.is_cancelled();
    for (operation_index, operation) in operations.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(Error::Operation("operación cancelada".into()));
        }
        let kind = operation.kind();
        progress(PlanProgress {
            operation_index,
            operation_count,
            kind,
            phase: "start",
            completed_bytes: 0,
            total_bytes: 0,
        });
        match operation {
            PlanOperation::Create(options) => {
                engine.create_partition(options)?;
            }
            PlanOperation::Delete { partition_number } => {
                engine.delete_partition(*partition_number)?;
            }
            PlanOperation::ResizeTable {
                partition_number,
                new_size_bytes,
            } => {
                engine.resize_partition(*partition_number, *new_size_bytes)?;
            }
            PlanOperation::Move {
                partition_number,
                delta_bytes,
            } => {
                let mut move_progress = |done: u64, total: u64| {
                    progress(PlanProgress {
                        operation_index,
                        operation_count,
                        kind,
                        phase: "copy",
                        completed_bytes: done,
                        total_bytes: total,
                    });
                };
                engine.move_partition_with_hooks(
                    *partition_number,
                    *delta_bytes,
                    Some(undo),
                    &mut move_progress,
                    &is_cancelled,
                )?;
            }
            PlanOperation::Edit {
                partition_number,
                update,
            } => {
                engine.update_partition_metadata(*partition_number, update)?;
            }
        }
        progress(PlanProgress {
            operation_index,
            operation_count,
            kind,
            phase: "done",
            completed_bytes: 0,
            total_bytes: 0,
        });
    }
    Ok(())
}

/// Path of the undo journal used to restore bytes overwritten by plan moves.
pub fn undo_journal_path(journal_path: &Path) -> PathBuf {
    journal_path.with_extension("undo")
}

fn rollback_marker_path(journal_path: &Path) -> PathBuf {
    journal_path.with_extension("rollback")
}

fn mark_rollback(journal_path: &Path) -> Result<()> {
    use std::io::Write;
    let path = rollback_marker_path(journal_path);
    let mut file = std::fs::File::create(&path)?;
    file.write_all(b"rollback")?;
    file.sync_all()?;
    Ok(())
}

/// Recovers a pending table/move journal pair for `journal_path`.
///
/// When an undo journal from an interrupted transactional plan exists, the
/// plan is rolled back completely (table and overwritten move destinations)
/// if its table journal or rollback marker is still pending; if the table
/// journal is already gone without a rollback marker, the plan is treated as
/// committed and the stale undo journal is discarded. Without an undo journal
/// this preserves the single-move redo behavior of non-plan operations.
pub fn recover_table_and_move(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
) -> Result<(usize, bool)> {
    let undo_path = undo_journal_path(journal_path);
    let marker_path = rollback_marker_path(journal_path);
    let table_pending = journal_path.exists();
    let undo_pending = undo_path.exists();
    let rollback_pending = marker_path.exists();
    if undo_pending {
        let restored = if table_pending || rollback_pending {
            let table_records = if table_pending {
                crate::journal::recover_journal(device, journal_path)?
            } else {
                0
            };
            let undo_records = crate::journal::recover_journal(device, &undo_path)?;
            table_records + undo_records
        } else {
            let _ = std::fs::remove_file(&undo_path);
            0
        };
        let _ = std::fs::remove_file(&marker_path);
        crate::move_plan::remove_move_files(journal_path);
        return Ok((restored, false));
    }
    let _ = std::fs::remove_file(&marker_path);
    let records = crate::journal::recover_journal(device, journal_path)?;
    let moved = crate::engine::recover_move_plan(device, journal_path)?;
    Ok((records, moved))
}

/// Runs a transactional plan over `device`: the partition table changes are
/// journaled and committed only if every operation succeeds. Any error or
/// cancellation rolls the table back and restores the bytes overwritten by a
/// move.
pub fn execute_plan(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    operations: &[PlanOperation],
    progress: &mut dyn FnMut(PlanProgress),
    cancel: &CancelToken,
) -> Result<()> {
    let undo_path = undo_journal_path(journal_path);
    let marker_path = rollback_marker_path(journal_path);
    let _ = std::fs::remove_file(&undo_path);
    let _ = std::fs::remove_file(&marker_path);
    let mut undo = Journal::create(Some(undo_path))?;

    let outcome = {
        let mut engine = DiskEngine::open(device, Some(journal_path.to_path_buf()))?;
        match apply_operations(&mut engine, &mut undo, operations, progress, cancel) {
            Ok(()) => engine.commit(),
            Err(err) => {
                let marker_err = mark_rollback(journal_path).err();
                drop(engine);
                match marker_err {
                    Some(marker_err) => Err(Error::Operation(format!(
                        "{err}; además no se pudo escribir el marcador de reversión: {marker_err}"
                    ))),
                    None => Err(err),
                }
            }
        }
    };

    match outcome {
        Ok(()) => {
            undo.commit()?;
            Ok(())
        }
        Err(err) => {
            move_plan::remove_move_files(journal_path);
            match undo.rollback(device) {
                Ok(()) => {
                    let _ = undo.commit();
                    let _ = std::fs::remove_file(&marker_path);
                    Err(err)
                }
                Err(undo_err) => Err(Error::Operation(format!(
                    "{err}; además falló la restauración de los datos sobrescritos por movimientos: {undo_err}"
                ))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_token_toggles() {
        let token = CancelToken::new();
        assert!(!token.is_cancelled());
        token.cancel();
        assert!(token.is_cancelled());
        token.reset();
        assert!(!token.is_cancelled());
    }
}
