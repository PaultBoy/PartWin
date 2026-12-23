use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crc32fast::Hasher;

use crate::block::BlockDevice;
use crate::error::{Error, Result};

const PLAN_MAGIC: &[u8; 8] = b"PWMOVE01";
const CHUNK_MAGIC: &[u8; 8] = b"PWCHUNK1";
/// High bit of the persisted partition index marks an MBR logical partition.
const LOGICAL_INDEX_FLAG: u32 = 1 << 31;

#[derive(Debug, Clone)]
pub struct MovePlan {
    pub partition_index: u32,
    pub logical: bool,
    pub old_first: u64,
    pub old_last: u64,
    pub new_first: u64,
    pub new_last: u64,
    pub sector_size: u32,
    pub chunk_size: u64,
    pub forward: bool,
    pub next_chunk: u64,
    pub total_chunks: u64,
}

impl MovePlan {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        partition_index: u32,
        logical: bool,
        old_first: u64,
        old_last: u64,
        new_first: u64,
        new_last: u64,
        sector_size: u32,
        chunk_size: u64,
    ) -> Result<Self> {
        if chunk_size == 0 || !chunk_size.is_multiple_of(sector_size as u64) {
            return Err(Error::Operation("invalid move chunk size".into()));
        }
        if new_last < new_first || old_last < old_first {
            return Err(Error::Operation("invalid move LBA range".into()));
        }
        let size_bytes = (old_last - old_first + 1)
            .checked_mul(sector_size as u64)
            .ok_or_else(|| Error::Operation("partition size overflow".into()))?;
        if size_bytes == 0 {
            return Err(Error::Operation("cannot move an empty partition".into()));
        }
        let total_chunks = size_bytes.div_ceil(chunk_size);
        let forward = new_first < old_first;
        Ok(Self {
            partition_index,
            logical,
            old_first,
            old_last,
            new_first,
            new_last,
            sector_size,
            chunk_size,
            forward,
            next_chunk: 0,
            total_chunks,
        })
    }

    pub fn size_bytes(&self) -> u64 {
        (self.old_last - self.old_first + 1) * self.sector_size as u64
    }

    pub fn old_offset(&self) -> u64 {
        self.old_first * self.sector_size as u64
    }

    pub fn new_offset(&self) -> u64 {
        self.new_first * self.sector_size as u64
    }

    /// Returns `(offset_within_partition, chunk_len)` for chunk index `i`.
    pub fn chunk_range(&self, i: u64) -> (u64, usize) {
        let size = self.size_bytes();
        let (start, end) = if self.forward {
            let start = (i * self.chunk_size).min(size);
            (start, (start + self.chunk_size).min(size))
        } else {
            let end = size.saturating_sub(i * self.chunk_size);
            (end.saturating_sub(self.chunk_size), end)
        };
        (start, (end - start) as usize)
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + 4 + 8 * 4 + 4 + 8 + 1 + 8 + 8 + 4);
        bytes.extend_from_slice(PLAN_MAGIC);
        let encoded_index = self.partition_index
            | if self.logical {
                LOGICAL_INDEX_FLAG
            } else {
                0
            };
        bytes.extend_from_slice(&encoded_index.to_le_bytes());
        bytes.extend_from_slice(&self.old_first.to_le_bytes());
        bytes.extend_from_slice(&self.old_last.to_le_bytes());
        bytes.extend_from_slice(&self.new_first.to_le_bytes());
        bytes.extend_from_slice(&self.new_last.to_le_bytes());
        bytes.extend_from_slice(&self.sector_size.to_le_bytes());
        bytes.extend_from_slice(&self.chunk_size.to_le_bytes());
        bytes.push(u8::from(self.forward));
        bytes.extend_from_slice(&self.next_chunk.to_le_bytes());
        bytes.extend_from_slice(&self.total_chunks.to_le_bytes());
        let crc = crc32(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 + 4 + 32 + 4 + 8 + 1 + 8 + 8 + 4 {
            return Err(Error::Operation("move plan is truncated".into()));
        }
        if &bytes[..8] != PLAN_MAGIC {
            return Err(Error::Operation("invalid move plan magic".into()));
        }
        let body_len = bytes.len() - 4;
        let stored_crc = u32::from_le_bytes(bytes[body_len..].try_into().unwrap());
        if crc32(&bytes[..body_len]) != stored_crc {
            return Err(Error::Operation("move plan checksum mismatch".into()));
        }
        let read_u64 = |offset: usize| -> u64 {
            u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
        };
        let read_u32 = |offset: usize| -> u32 {
            u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
        };
        let mut offset = 8;
        let encoded_index = read_u32(offset);
        let logical = encoded_index & LOGICAL_INDEX_FLAG != 0;
        let partition_index = encoded_index & !LOGICAL_INDEX_FLAG;
        offset += 4;
        let old_first = read_u64(offset);
        offset += 8;
        let old_last = read_u64(offset);
        offset += 8;
        let new_first = read_u64(offset);
        offset += 8;
        let new_last = read_u64(offset);
        offset += 8;
        let sector_size = read_u32(offset);
        offset += 4;
        let chunk_size = read_u64(offset);
        offset += 8;
        let forward = bytes[offset] != 0;
        offset += 1;
        let next_chunk = read_u64(offset);
        offset += 8;
        let total_chunks = read_u64(offset);
        let plan = Self {
            partition_index,
            logical,
            old_first,
            old_last,
            new_first,
            new_last,
            sector_size,
            chunk_size,
            forward,
            next_chunk,
            total_chunks,
        };
        if plan.chunk_size == 0
            || !plan.chunk_size.is_multiple_of(plan.sector_size.max(1) as u64)
        {
            return Err(Error::Operation("invalid move plan chunk size".into()));
        }
        if plan.next_chunk > plan.total_chunks {
            return Err(Error::Operation("invalid move plan progress".into()));
        }
        Ok(plan)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Self::decode(&bytes)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        write_file_atomic(path, &self.encode())
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp_path = PathBuf::from(tmp);
    {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    match std::fs::rename(&tmp_path, path) {
        Ok(()) => {}
        Err(_) => {
            // Fallback for platforms/filesystems that refuse to replace.
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp_path, path)?;
        }
    }
    Ok(())
}

/// Returns `(move_plan_path, staging_chunk_path)` derived from a journal path.
pub fn move_paths(journal_path: &Path) -> (PathBuf, PathBuf) {
    (
        journal_path.with_extension("move"),
        journal_path.with_extension("movechunk"),
    )
}

pub fn remove_move_files(journal_path: &Path) {
    let (move_path, staging_path) = move_paths(journal_path);
    let _ = std::fs::remove_file(move_path);
    let _ = std::fs::remove_file(staging_path);
}

fn load_staged_chunk(path: &Path, chunk_index: u64, expected_len: usize) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok()?;
    if data.len() < 8 + 8 + 4 + 4 || &data[..8] != CHUNK_MAGIC {
        return None;
    }
    let stored_index = u64::from_le_bytes(data[8..16].try_into().ok()?);
    let stored_len = u32::from_le_bytes(data[16..20].try_into().ok()?) as usize;
    let stored_crc = u32::from_le_bytes(data[20..24].try_into().ok()?);
    if stored_index != chunk_index || stored_len != expected_len || data.len() != 24 + expected_len {
        return None;
    }
    let payload = &data[24..];
    if crc32(payload) != stored_crc {
        return None;
    }
    Some(payload.to_vec())
}

fn store_staged_chunk(path: &Path, chunk_index: u64, payload: &[u8]) -> Result<()> {
    let mut bytes = Vec::with_capacity(24 + payload.len());
    bytes.extend_from_slice(CHUNK_MAGIC);
    bytes.extend_from_slice(&chunk_index.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&crc32(payload).to_le_bytes());
    bytes.extend_from_slice(payload);
    write_file_atomic(path, &bytes)
}

/// Copies all remaining chunks of `plan` (starting at `plan.next_chunk`) from
/// the old location to the new location, staging each chunk durably before
/// overwriting the destination and advancing the persisted plan progress.
pub fn run_move_copy(
    device: &mut dyn BlockDevice,
    plan: &mut MovePlan,
    move_path: &Path,
    staging_path: &Path,
) -> Result<()> {
    let mut progress = |_done: u64, _total: u64| {};
    let cancel = || false;
    let completed = run_move_copy_with_hooks(
        device,
        plan,
        move_path,
        staging_path,
        None,
        &mut progress,
        &cancel,
    )?;
    if !completed {
        return Err(Error::Operation("operación cancelada".into()));
    }
    Ok(())
}

/// Like [`run_move_copy`], with progress reporting, cancellation and an
/// optional undo journal that records the original destination bytes before
/// every chunk write so a cancelled or rolled-back move can restore them.
///
/// Returns `Ok(false)` when cancellation was requested before a chunk write;
/// in that case `plan` remains resumable and the caller is responsible for
/// restoring the undo journal and removing the move plan.
#[allow(clippy::too_many_arguments)]
pub fn run_move_copy_with_hooks(
    device: &mut dyn BlockDevice,
    plan: &mut MovePlan,
    move_path: &Path,
    staging_path: &Path,
    mut undo: Option<&mut crate::journal::Journal>,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<bool> {
    if plan.next_chunk >= plan.total_chunks {
        progress(plan.size_bytes(), plan.size_bytes());
        return Ok(true);
    }
    while plan.next_chunk < plan.total_chunks {
        if cancel() {
            let _ = std::fs::remove_file(staging_path);
            return Ok(false);
        }
        let index = plan.next_chunk;
        let (start, len) = plan.chunk_range(index);
        let src = plan.old_offset() + start;
        let dst = plan.new_offset() + start;
        let payload = match load_staged_chunk(staging_path, index, len) {
            Some(data) => data,
            None => {
                let mut data = vec![0u8; len];
                device.read_at(src, &mut data)?;
                store_staged_chunk(staging_path, index, &data)?;
                data
            }
        };
        if let Some(undo_journal) = undo.as_deref_mut() {
            let mut original = vec![0u8; payload.len()];
            device.read_at(dst, &mut original)?;
            undo_journal.record(dst, &original)?;
        }
        device.write_at(dst, &payload)?;
        device.flush()?;
        plan.next_chunk += 1;
        plan.save_atomic(move_path)?;
        let completed_bytes = (plan.next_chunk * plan.chunk_size).min(plan.size_bytes());
        progress(completed_bytes, plan.size_bytes());
    }
    let _ = std::fs::remove_file(staging_path);
    Ok(true)
}
