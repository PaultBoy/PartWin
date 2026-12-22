use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Sector-addressable storage: a physical disk or a file-backed disk image.
///
/// All reads and writes must be aligned to `sector_size()` and have a length
/// that is a multiple of `sector_size()`.
pub trait BlockDevice {
    fn sector_size(&self) -> u32;
    fn size_bytes(&self) -> u64;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()>;
    fn flush(&mut self) -> Result<()>;
}

/// File-backed block device used for disk images and tests.
pub struct ImageDevice {
    file: File,
    path: PathBuf,
    sector_size: u32,
    size_bytes: u64,
}

impl ImageDevice {
    /// Creates a new zero-filled image file. Fails if the file already exists.
    pub fn create(path: &Path, size_bytes: u64, sector_size: u32) -> Result<Self> {
        validate_sector_size(sector_size)?;
        if size_bytes == 0 || !size_bytes.is_multiple_of(sector_size as u64) {
            return Err(Error::Operation(format!(
                "image size {size_bytes} is not a positive multiple of the sector size {sector_size}"
            )));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        file.set_len(size_bytes)?;
        file.sync_all()?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            sector_size,
            size_bytes,
        })
    }

    /// Opens an existing image file with read/write access.
    pub fn open(path: &Path, sector_size: u32) -> Result<Self> {
        validate_sector_size(sector_size)?;
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let size_bytes = file.metadata()?.len();
        if !size_bytes.is_multiple_of(sector_size as u64) {
            return Err(Error::Operation(format!(
                "image size {size_bytes} is not a multiple of the sector size {sector_size}"
            )));
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
            sector_size,
            size_bytes,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn validate_io(&self, offset: u64, len: usize) -> Result<()> {
        let ss = self.sector_size as usize;
        if !offset.is_multiple_of(self.sector_size as u64) || !len.is_multiple_of(ss) {
            return Err(Error::Operation(format!(
                "unaligned I/O: offset {offset}, length {len}, sector size {ss}"
            )));
        }
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| Error::Operation("I/O range overflow".into()))?;
        if end > self.size_bytes {
            return Err(Error::Operation(format!(
                "I/O out of bounds: [{offset}, {end}) exceeds image size {}",
                self.size_bytes
            )));
        }
        Ok(())
    }
}

impl BlockDevice for ImageDevice {
    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.validate_io(offset, buf.len())?;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buf)?;
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        self.validate_io(offset, buf.len())?;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(buf)?;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }
}

fn validate_sector_size(sector_size: u32) -> Result<()> {
    if sector_size < 512 || !sector_size.is_power_of_two() {
        return Err(Error::Operation(format!(
            "invalid sector size {sector_size}"
        )));
    }
    Ok(())
}
