use std::path::Path;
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
    let move_count = operations
        .iter()
        .filter(|operation| matches!(operation, PlanOperation::Move { .. }))
        .count();
    if move_count > 1 {
        return Err(Error::Operation(
            "un plan puede incluir como máximo un movimiento de partición".into(),
        ));
    }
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
    let undo_path = journal_path.with_extension("undo");
    let _ = std::fs::remove_file(&undo_path);
    let mut undo = Journal::create(Some(undo_path))?;

    let outcome = {
        let mut engine = DiskEngine::open(device, Some(journal_path.to_path_buf()))?;
        match apply_operations(&mut engine, &mut undo, operations, progress, cancel) {
            Ok(()) => engine.commit(),
            Err(err) => {
                drop(engine);
                Err(err)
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
