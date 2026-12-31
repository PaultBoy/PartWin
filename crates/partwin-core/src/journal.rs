use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crc32fast::Hasher;

use crate::block::BlockDevice;
use crate::error::{Error, Result};

const JOURNAL_MAGIC: &[u8; 8] = b"PWJRNL01";
const MAX_RECORD_LEN: u32 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
struct JournalRecord {
    offset: u64,
    original: Vec<u8>,
}

/// Write-ahead journal that stores the original contents of every modified
/// region before it is written to the device.
pub struct Journal {
    path: Option<PathBuf>,
    file: Option<File>,
    records: Vec<JournalRecord>,
}

impl Journal {
    /// Creates a journal. When `path` is `Some`, records are persisted and
    /// synced before each device write so a crash can be rolled back later.
    pub fn create(path: Option<PathBuf>) -> Result<Self> {
        let file = match &path {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(path)?;
                file.write_all(JOURNAL_MAGIC)?;
                file.sync_all()?;
                Some(file)
            }
            None => None,
        };

        Ok(Self {
            path,
            file,
            records: Vec::new(),
        })
    }

    /// Records the original bytes of a region and makes the record durable
    /// before the caller overwrites that region.
    pub fn record(&mut self, offset: u64, original: &[u8]) -> Result<()> {
        self.records.push(JournalRecord {
            offset,
            original: original.to_vec(),
        });

        if let Some(file) = self.file.as_mut() {
            let len = u32::try_from(original.len())
                .map_err(|_| Error::Operation("journal record too large".into()))?;
            let mut hasher = Hasher::new();
            hasher.update(&offset.to_le_bytes());
            hasher.update(&len.to_le_bytes());
            hasher.update(original);
            let crc = hasher.finalize();

            file.seek(SeekFrom::End(0))?;
            file.write_all(&offset.to_le_bytes())?;
            file.write_all(&len.to_le_bytes())?;
            file.write_all(original)?;
            file.write_all(&crc.to_le_bytes())?;
            file.sync_all()?;
        }
        Ok(())
    }

    /// Restores every recorded region in reverse order.
    pub fn rollback(&mut self, device: &mut dyn BlockDevice) -> Result<()> {
        for record in self.records.iter().rev() {
            device.write_at(record.offset, &record.original)?;
        }
        device.flush()?;
        Ok(())
    }

    /// Discards the journal after the operation has been flushed to the device.
    pub fn commit(&mut self) -> Result<()> {
        self.file.take();
        if let Some(path) = self.path.take() {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        self.records.clear();
        Ok(())
    }
}

/// An exclusive, journaled write session over a block device.
///
/// All writes made through [`WriteSession::write_at`] are journaled and
/// automatically rolled back on drop unless [`WriteSession::commit`] is called.
/// Writes made through [`WriteSession::write_raw`] are NOT journaled; they are
/// intended for staging bulk data in unreferenced space.
pub struct WriteSession<'a> {
    device: &'a mut dyn BlockDevice,
    journal: Journal,
    finished: bool,
}

impl<'a> WriteSession<'a> {
    pub fn begin(device: &'a mut dyn BlockDevice, journal_path: Option<PathBuf>) -> Result<Self> {
        let journal = Journal::create(journal_path)?;
        Ok(Self {
            device,
            journal,
            finished: false,
        })
    }

    pub fn sector_size(&self) -> u32 {
        self.device.sector_size()
    }

    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.device.read_at(offset, buf)
    }

    pub(crate) fn device_mut(&mut self) -> &mut dyn BlockDevice {
        self.device
    }

    /// Journaled write: records the original bytes before modifying the device.
    pub fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        validate_io(self.device.sector_size(), offset, buf.len())?;
        let mut original = vec![0u8; buf.len()];
        self.device.read_at(offset, &mut original)?;
        self.journal.record(offset, &original)?;
        self.device.write_at(offset, buf)?;
        Ok(())
    }

    /// Unjournaled write for bulk staging in free space.
    pub fn write_raw(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        validate_io(self.device.sector_size(), offset, buf.len())?;
        self.device.write_at(offset, buf)
    }

    pub fn flush_device(&mut self) -> Result<()> {
        self.device.flush()
    }

    /// Flushes the device and deletes the journal, making all writes permanent.
    pub fn commit(mut self) -> Result<()> {
        self.device.flush()?;
        self.journal.commit()?;
        self.finished = true;
        Ok(())
    }

    /// Restores all journaled regions and discards the journal.
    pub fn rollback(&mut self) -> Result<()> {
        self.journal.rollback(self.device)?;
        self.journal.commit()?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for WriteSession<'_> {
    fn drop(&mut self) {
        if !self.finished {
            if self.journal.rollback(self.device).is_ok() {
                let _ = self.journal.commit();
            }
            let _ = self.device.flush();
        }
    }
}

fn validate_io(sector_size: u32, offset: u64, len: usize) -> Result<()> {
    if !offset.is_multiple_of(sector_size as u64) || !len.is_multiple_of(sector_size as usize) {
        return Err(Error::Operation(format!(
            "unaligned I/O: offset {offset}, length {len}, sector size {sector_size}"
        )));
    }
    Ok(())
}

/// Directory where per-disk operation journals are stored.
///
/// Uses `%LOCALAPPDATA%\\PartWin\\journals` when available, falling back to the
/// system temporary directory.
pub fn journals_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("PartWin").join("journals")
}

/// Default journal location for operations on a physical disk.
pub fn default_journal_path(disk_index: u32) -> PathBuf {
    journals_dir().join(format!("physical-disk-{disk_index}.journal"))
}

/// Lists the journals left on disk by interrupted operations that have not
/// been replayed yet, ordered by disk index.
pub fn pending_journal_paths() -> Result<Vec<(u32, PathBuf)>> {
    let dir = journals_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut disks: Vec<u32> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let extension = path.extension().and_then(|ext| ext.to_str());
        if !matches!(
            extension,
            Some("journal")
                | Some("undo")
                | Some("move")
                | Some("copy")
                | Some("diskclone")
                | Some("restore")
                | Some("growplan")
                | Some("fatreloc")
        ) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(index_text) = stem.strip_prefix("physical-disk-") else {
            continue;
        };
        let Ok(index) = index_text.parse::<u32>() else {
            continue;
        };
        if !disks.contains(&index) {
            disks.push(index);
        }
    }
    disks.sort_unstable();
    Ok(disks
        .into_iter()
        .map(|index| (index, default_journal_path(index)))
        .collect())
}
/// Replays a leftover journal file after a crash: restores all recorded regions
/// in reverse order, flushes the device and removes the journal file.
///
/// Returns the number of records restored. A malformed or truncated trailing
/// record (from a crash during journal append) is ignored because it was never
/// followed by a device write.
pub fn recover_journal(device: &mut dyn BlockDevice, path: &Path) -> Result<usize> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err.into()),
    };

    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    drop(file);

    if data.len() < JOURNAL_MAGIC.len() || &data[..JOURNAL_MAGIC.len()] != JOURNAL_MAGIC {
        return Err(Error::Operation(format!(
            "journal file {} has an invalid header",
            path.display()
        )));
    }

    let mut records: Vec<JournalRecord> = Vec::new();
    let mut cursor = JOURNAL_MAGIC.len();
    loop {
        // offset (8) + len (4) + crc (4) + at least 0 data bytes
        if cursor + 16 > data.len() {
            break;
        }
        let offset = u64::from_le_bytes(data[cursor..cursor + 8].try_into().unwrap());
        let len = u32::from_le_bytes(data[cursor + 8..cursor + 12].try_into().unwrap());
        if len > MAX_RECORD_LEN {
            break;
        }
        let data_start = cursor + 12;
        let data_end = data_start + len as usize;
        let Some(crc_end) = data_end.checked_add(4) else {
            break;
        };
        if crc_end > data.len() {
            break;
        }
        let original = &data[data_start..data_end];
        let stored_crc = u32::from_le_bytes(data[data_end..crc_end].try_into().unwrap());
        let mut hasher = Hasher::new();
        hasher.update(&offset.to_le_bytes());
        hasher.update(&len.to_le_bytes());
        hasher.update(original);
        if hasher.finalize() != stored_crc {
            break;
        }
        validate_io(device.sector_size(), offset, original.len())?;
        records.push(JournalRecord {
            offset,
            original: original.to_vec(),
        });
        cursor = crc_end;
    }

    for record in records.iter().rev() {
        device.write_at(record.offset, &record.original)?;
    }
    device.flush()?;

    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    Ok(records.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::ImageDevice;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("partwin-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!(
            "{name}-{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn rollback_restores_original_sectors() {
        let image_path = temp_path("journal-image");
        let journal_path = temp_path("journal-log");
        let mut device = ImageDevice::create(&image_path, 1024 * 1024, 512).unwrap();

        let mut original = vec![0u8; 512];
        original[0] = 0xAA;
        device.write_at(4096, &original).unwrap();

        {
            let mut session = WriteSession::begin(&mut device, Some(journal_path.clone())).unwrap();
            let mut modified = vec![0u8; 512];
            modified[0] = 0xBB;
            session.write_at(4096, &modified).unwrap();
            session.rollback().unwrap();
        }

        let mut current = vec![0u8; 512];
        device.read_at(4096, &mut current).unwrap();
        assert_eq!(current, original);
        assert!(!journal_path.exists());

        let _ = std::fs::remove_file(&image_path);
    }

    #[test]
    fn recover_journal_after_simulated_crash() {
        let image_path = temp_path("crash-image");
        let journal_path = temp_path("crash-journal");
        let mut device = ImageDevice::create(&image_path, 1024 * 1024, 512).unwrap();

        let mut original = vec![0u8; 512];
        original[..4].copy_from_slice(b"ORIG");
        device.write_at(8192, &original).unwrap();

        // Write the journal record and close the file without committing, as
        // if the process had died right before/after the device write.
        {
            let mut journal = Journal::create(Some(journal_path.clone())).unwrap();
            journal.record(8192, &original).unwrap();
        }
        let mut modified = vec![0u8; 512];
        modified[..4].copy_from_slice(b"HACK");
        device.write_at(8192, &modified).unwrap();

        assert!(journal_path.exists());
        let restored = recover_journal(&mut device, &journal_path).unwrap();
        assert_eq!(restored, 1);
        assert!(!journal_path.exists());

        let mut current = vec![0u8; 512];
        device.read_at(8192, &mut current).unwrap();
        assert_eq!(current, original);

        let _ = std::fs::remove_file(&image_path);
    }

    #[test]
    fn drop_without_commit_rolls_back() {
        let image_path = temp_path("drop-image");
        let journal_path = temp_path("drop-journal");
        let mut device = ImageDevice::create(&image_path, 1024 * 1024, 512).unwrap();

        {
            let mut session = WriteSession::begin(&mut device, Some(journal_path.clone())).unwrap();
            session.write_at(0, &vec![0x55u8; 512]).unwrap();
            // Dropped without commit.
        }

        let mut current = vec![0u8; 512];
        device.read_at(0, &mut current).unwrap();
        assert!(current.iter().all(|&b| b == 0));
        assert!(!journal_path.exists());

        let _ = std::fs::remove_file(&image_path);
    }
}
