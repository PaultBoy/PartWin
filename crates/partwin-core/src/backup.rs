use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crc32fast::Hasher;
use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use sha2::{Digest, Sha256};

use crate::block::{BlockDevice, ImageDevice};
use crate::clone::{self, CloneLocation, write_file_atomic};
use crate::engine::{DiskEngine, recover_move_plan};
use crate::error::{Error, Result};
use crate::image::{IMAGE_SECTOR_SIZE, journal_path as image_journal_path};
use crate::journal::{default_journal_path, recover_journal};
use crate::partition::mbr;
use crate::partition::table::TableModel;
use crate::physical::PhysicalDiskDevice;

const BACKUP_MAGIC: &[u8; 8] = b"PWBACK02";
const BACKUP_TRAILER_MAGIC: &[u8; 8] = b"PWEND001";
/// Fixed header prefix before the optional partition metadata blob and CRC.
const HEADER_PREFIX_LEN: usize = 8 + 4 + 1 + 4 + 8 + 8 + 8 + 8 + 4 + 4;
const CHUNK_HEADER_LEN: usize = 13;
const TRAILER_LEN: usize = 8 + 32;
const FLAG_COMPRESSED: u32 = 1;
const CHUNK_BYTES: u64 = 1024 * 1024;

/// Kind of payload stored in a backup archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupKind {
    Disk,
    Partition,
}

impl BackupKind {
    fn tag(self) -> u8 {
        match self {
            BackupKind::Disk => 0,
            BackupKind::Partition => 1,
        }
    }

    fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            0 => Ok(BackupKind::Disk),
            1 => Ok(BackupKind::Partition),
            other => Err(Error::Operation(format!(
                "tipo de backup desconocido: {other}"
            ))),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            BackupKind::Disk => "disco",
            BackupKind::Partition => "partición",
        }
    }
}

/// Metadata read from a backup file header and trailer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    pub kind: BackupKind,
    pub compressed: bool,
    pub sector_size: u32,
    pub chunk_size: u64,
    pub chunk_count: u64,
    pub payload_bytes: u64,
    pub source_offset: u64,
    pub source_partition: u32,
    pub sha256: String,
}

/// Result of creating a backup archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    pub info: BackupInfo,
    pub archive_bytes: u64,
}

/// Result of restoring a backup archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub kind: BackupKind,
    pub bytes_written: u64,
    pub chunks_written: u64,
    pub dest_offset_bytes: u64,
    pub dest_partition: u32,
    pub new_partition: bool,
    pub sha256: String,
}

/// Geometry preview for a restore without modifying the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePreview {
    pub kind: BackupKind,
    pub payload_bytes: u64,
    /// Bytes that will actually be written to the destination (smaller than
    /// `payload_bytes` when a disk backup is restored into a smaller disk and
    /// its partitions fit).
    pub copy_bytes: u64,
    pub dest_offset_bytes: u64,
    pub dest_partition: u32,
    pub new_partition: bool,
    pub dest_size_bytes: u64,
}

/// Partition metadata stored in a partition backup header so it can be
/// restored into a new partition.
#[derive(Debug, Clone)]
struct PartitionBackupMetadata {
    source_is_gpt: bool,
    gpt_type_guid: [u8; 16],
    attributes: u64,
    name: String,
    mbr_type: u8,
    boot_indicator: u8,
    logical: bool,
}

impl PartitionBackupMetadata {
    fn encoded_len(&self) -> usize {
        1 + 16 + 8 + 4 + self.name.len() + 3
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.encoded_len());
        bytes.push(u8::from(self.source_is_gpt));
        bytes.extend_from_slice(&self.gpt_type_guid);
        bytes.extend_from_slice(&self.attributes.to_le_bytes());
        bytes.extend_from_slice(&(self.name.len() as u32).to_le_bytes());
        bytes.extend_from_slice(self.name.as_bytes());
        bytes.push(self.mbr_type);
        bytes.push(self.boot_indicator);
        bytes.push(u8::from(self.logical));
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 1 + 16 + 8 + 4 + 3 {
            return Err(Error::Operation(
                "partition metadata in backup header is truncated".into(),
            ));
        }
        let source_is_gpt = bytes[0] != 0;
        let gpt_type_guid: [u8; 16] = bytes[1..17].try_into().unwrap();
        let attributes = u64::from_le_bytes(bytes[17..25].try_into().unwrap());
        let name_len = u32::from_le_bytes(bytes[25..29].try_into().unwrap()) as usize;
        let name_end = 29usize
            .checked_add(name_len)
            .ok_or_else(|| Error::Operation("partition metadata name overflow".into()))?;
        if name_end + 3 != bytes.len() {
            return Err(Error::Operation(
                "invalid partition metadata length in backup header".into(),
            ));
        }
        let name = String::from_utf8(bytes[29..name_end].to_vec())
            .map_err(|_| Error::Operation("invalid partition name in backup header".into()))?;
        Ok(Self {
            source_is_gpt,
            gpt_type_guid,
            attributes,
            name,
            mbr_type: bytes[name_end],
            boot_indicator: bytes[name_end + 1],
            logical: bytes[name_end + 2] != 0,
        })
    }
}

#[derive(Debug, Clone)]
struct BackupHeader {
    flags: u32,
    kind: BackupKind,
    sector_size: u32,
    chunk_size: u64,
    chunk_count: u64,
    payload_bytes: u64,
    source_offset: u64,
    source_partition: u32,
    partition_meta: Option<PartitionBackupMetadata>,
}

impl BackupHeader {
    fn compressed(&self) -> bool {
        self.flags & FLAG_COMPRESSED != 0
    }

    fn meta_len(&self) -> usize {
        self.partition_meta
            .as_ref()
            .map_or(0, PartitionBackupMetadata::encoded_len)
    }

    fn total_len(&self) -> usize {
        HEADER_PREFIX_LEN + self.meta_len() + 4
    }

    fn encode(&self) -> Vec<u8> {
        let meta = self
            .partition_meta
            .as_ref()
            .map(PartitionBackupMetadata::encode)
            .unwrap_or_default();
        let mut bytes = Vec::with_capacity(HEADER_PREFIX_LEN + meta.len() + 4);
        bytes.extend_from_slice(BACKUP_MAGIC);
        bytes.extend_from_slice(&self.flags.to_le_bytes());
        bytes.push(self.kind.tag());
        bytes.extend_from_slice(&self.sector_size.to_le_bytes());
        bytes.extend_from_slice(&self.chunk_size.to_le_bytes());
        bytes.extend_from_slice(&self.chunk_count.to_le_bytes());
        bytes.extend_from_slice(&self.payload_bytes.to_le_bytes());
        bytes.extend_from_slice(&self.source_offset.to_le_bytes());
        bytes.extend_from_slice(&self.source_partition.to_le_bytes());
        bytes.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&meta);
        let crc = crc32(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_PREFIX_LEN + 4 {
            return Err(Error::Operation("invalid backup header length".into()));
        }
        if &bytes[..8] != BACKUP_MAGIC {
            return Err(Error::Operation("invalid backup file magic".into()));
        }
        let meta_len =
            u32::from_le_bytes(bytes[53..57].try_into().unwrap()) as usize;
        let total_len = HEADER_PREFIX_LEN
            .checked_add(meta_len)
            .and_then(|value| value.checked_add(4))
            .ok_or_else(|| Error::Operation("backup header length overflow".into()))?;
        if bytes.len() != total_len {
            return Err(Error::Operation("invalid backup header length".into()));
        }
        let stored_crc = u32::from_le_bytes(bytes[total_len - 4..].try_into().unwrap());
        if crc32(&bytes[..total_len - 4]) != stored_crc {
            return Err(Error::Operation("backup header checksum mismatch".into()));
        }
        let read_u64 = |offset: usize| -> u64 {
            u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
        };
        let read_u32 = |offset: usize| -> u32 {
            u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
        };
        let partition_meta = if meta_len == 0 {
            None
        } else {
            Some(PartitionBackupMetadata::decode(
                &bytes[HEADER_PREFIX_LEN..HEADER_PREFIX_LEN + meta_len],
            )?)
        };
        let header = Self {
            flags: read_u32(8),
            kind: BackupKind::from_tag(bytes[12])?,
            sector_size: read_u32(13),
            chunk_size: read_u64(17),
            chunk_count: read_u64(25),
            payload_bytes: read_u64(33),
            source_offset: read_u64(41),
            source_partition: read_u32(49),
            partition_meta,
        };
        if header.sector_size < 512
            || !header.sector_size.is_power_of_two()
            || header.chunk_size == 0
            || !header.chunk_size.is_multiple_of(header.sector_size as u64)
            || header.payload_bytes == 0
            || !header.payload_bytes.is_multiple_of(header.sector_size as u64)
            || header.chunk_count != header.payload_bytes.div_ceil(header.chunk_size)
            || !header.source_offset.is_multiple_of(header.sector_size as u64)
            || (header.kind == BackupKind::Disk && header.partition_meta.is_some())
        {
            return Err(Error::Operation("invalid backup header geometry".into()));
        }
        Ok(header)
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn read_backup_file(backup_path: &Path) -> Result<(File, BackupHeader, [u8; 32])> {
    let mut file = File::open(backup_path)?;
    let len = file.metadata()?.len();
    if len < HEADER_PREFIX_LEN as u64 + 4 + TRAILER_LEN as u64 {
        return Err(Error::Operation("backup file is truncated".into()));
    }
    let mut prefix = [0u8; HEADER_PREFIX_LEN];
    file.read_exact(&mut prefix)?;
    let meta_len = u32::from_le_bytes(prefix[53..57].try_into().unwrap()) as usize;
    let total_header = HEADER_PREFIX_LEN
        .checked_add(meta_len)
        .and_then(|value| value.checked_add(4))
        .ok_or_else(|| Error::Operation("backup header length overflow".into()))?;
    if len < total_header as u64 + TRAILER_LEN as u64 {
        return Err(Error::Operation("backup file is truncated".into()));
    }
    let mut header_bytes = vec![0u8; total_header];
    header_bytes[..HEADER_PREFIX_LEN].copy_from_slice(&prefix);
    file.read_exact(&mut header_bytes[HEADER_PREFIX_LEN..])?;
    let header = BackupHeader::decode(&header_bytes)?;
    file.seek(SeekFrom::End(-(TRAILER_LEN as i64)))?;
    let mut trailer = [0u8; TRAILER_LEN];
    file.read_exact(&mut trailer)?;
    if &trailer[..8] != BACKUP_TRAILER_MAGIC {
        return Err(Error::Operation("backup trailer magic is missing".into()));
    }
    let mut sha = [0u8; 32];
    sha.copy_from_slice(&trailer[8..]);
    Ok((file, header, sha))
}

/// Reads the metadata of a backup archive without modifying anything.
pub fn inspect_backup(backup_path: &Path) -> Result<BackupInfo> {
    let (_file, header, sha) = read_backup_file(backup_path)?;
    Ok(BackupInfo {
        kind: header.kind,
        compressed: header.compressed(),
        sector_size: header.sector_size,
        chunk_size: header.chunk_size,
        chunk_count: header.chunk_count,
        payload_bytes: header.payload_bytes,
        source_offset: header.source_offset,
        source_partition: header.source_partition,
        sha256: hex_digest(&sha),
    })
}

fn partition_backup_metadata(
    table: &TableModel,
    number: u32,
) -> Result<PartitionBackupMetadata> {
    match table {
        TableModel::Gpt(model) => {
            if number == 0 {
                return Err(Error::Operation(
                    "el número de partición debe ser >= 1".into(),
                ));
            }
            let entry = model
                .entries
                .get((number - 1) as usize)
                .and_then(Option::as_ref)
                .ok_or_else(|| Error::Operation(format!("la partición {number} no existe")))?;
            Ok(PartitionBackupMetadata {
                source_is_gpt: true,
                gpt_type_guid: entry.type_guid,
                attributes: entry.attributes,
                name: entry.name.clone(),
                mbr_type: 0,
                boot_indicator: 0,
                logical: false,
            })
        }
        TableModel::Mbr(model) => {
            if number >= 5 {
                let logical = model.logicals.get((number - 5) as usize).ok_or_else(|| {
                    Error::Operation(format!("la partición lógica {number} no existe"))
                })?;
                Ok(PartitionBackupMetadata {
                    source_is_gpt: false,
                    gpt_type_guid: [0u8; 16],
                    attributes: 0,
                    name: String::new(),
                    mbr_type: logical.entry.partition_type,
                    boot_indicator: logical.entry.boot_indicator,
                    logical: true,
                })
            } else {
                let entry = model
                    .raw
                    .entries
                    .get((number - 1) as usize)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| Error::Operation(format!("la partición {number} no existe")))?;
                Ok(PartitionBackupMetadata {
                    source_is_gpt: false,
                    gpt_type_guid: [0u8; 16],
                    attributes: 0,
                    name: String::new(),
                    mbr_type: entry.partition_type,
                    boot_indicator: entry.boot_indicator,
                    logical: false,
                })
            }
        }
    }
}

type BackupGeometry = (
    BackupKind,
    u64,
    u64,
    u32,
    u32,
    Option<PartitionBackupMetadata>,
);

fn source_payload_geometry(
    source: &mut dyn BlockDevice,
    partition: Option<u32>,
) -> Result<BackupGeometry> {
    let sector_size = source.sector_size();
    match partition {
        Some(number) => {
            let table = TableModel::read_from(source)?;
            let partition = table
                .partitions(sector_size)
                .into_iter()
                .find(|partition| partition.number == number)
                .ok_or_else(|| Error::Operation(format!("la partición {number} no existe")))?;
            if let Some(hex) = partition.type_id.strip_prefix("0x")
                && let Ok(kind) = u8::from_str_radix(hex, 16)
                && mbr::is_extended_type(kind)
            {
                return Err(Error::Operation(
                    "no se puede respaldar la partición extendida; respaldá sus particiones lógicas"
                        .into(),
                ));
            }
            if partition.size_bytes == 0
                || !partition.offset_bytes.is_multiple_of(sector_size as u64)
                || !partition.size_bytes.is_multiple_of(sector_size as u64)
            {
                return Err(Error::Operation(
                    "la partición origen no está alineada al tamaño de sector".into(),
                ));
            }
            let meta = partition_backup_metadata(&table, number)?;
            Ok((
                BackupKind::Partition,
                partition.offset_bytes,
                partition.size_bytes,
                sector_size,
                number,
                Some(meta),
            ))
        }
        None => {
            let size = source.size_bytes();
            if size == 0 || !size.is_multiple_of(sector_size as u64) {
                return Err(Error::Operation(
                    "el dispositivo origen no es un múltiplo del tamaño de sector".into(),
                ));
            }
            Ok((BackupKind::Disk, 0, size, sector_size, 0, None))
        }
    }
}

fn temp_file_path(path: &Path) -> PathBuf {
    let mut text = path.as_os_str().to_os_string();
    text.push(".tmp");
    PathBuf::from(text)
}

/// Creates a backup archive of a whole disk or a partition, optionally
/// compressing chunks with raw deflate compression.
///
/// The archive is written to a temporary file, verified with per-chunk CRC32
/// and a full-payload SHA-256 trailer, synced and then atomically renamed to
/// `backup_path`.
fn open_vss_backup_source(
    disk_index: u32,
    partition_number: u32,
) -> Result<(Box<dyn BlockDevice>, BackupGeometry)> {
    let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
    let geometry = source_payload_geometry(&mut reader, Some(partition_number))?;
    drop(reader);
    let (_, source_offset, payload_bytes, _, _, _) = &geometry;
    let device = crate::vss::VssPartitionDevice::open(disk_index, *source_offset, *payload_bytes)?;
    Ok((Box::new(device), geometry))
}

fn open_vss_disk_backup_source(
    disk_index: u32,
) -> Result<(Box<dyn BlockDevice>, BackupGeometry)> {
    let device = crate::vss::VssDiskDevice::open(disk_index)?;
    let geometry = (
        BackupKind::Disk,
        0,
        device.size_bytes(),
        device.sector_size(),
        0,
        None,
    );
    Ok((Box::new(device), geometry))
}

pub fn backup_between_locations(
    source_location: &CloneLocation,
    partition: Option<u32>,
    backup_path: &Path,
    compress: bool,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<BackupReport> {
    let (mut source, geometry) =
        match crate::clone::open_source_location_with_mode(source_location, true, None) {
            Ok(mut source) => {
                let geometry = source_payload_geometry(&mut *source, partition)?;
                (source, geometry)
            }
            Err(primary) => {
                if let CloneLocation::Physical(disk_index) = source_location {
                    let result = match partition {
                        Some(partition_number) => {
                            open_vss_backup_source(*disk_index, partition_number)
                        }
                        None => open_vss_disk_backup_source(*disk_index),
                    };
                    match result {
                        Ok(result) => result,
                        Err(vss_err) => {
                            return Err(Error::Operation(format!(
                                "{primary}; además falló el snapshot VSS: {vss_err}"
                            )));
                        }
                    }
                } else {
                    return Err(primary);
                }
            }
        };
    let (kind, source_offset, payload_bytes, sector_size, source_partition, partition_meta) =
        geometry;
    let chunk_size = ((CHUNK_BYTES / sector_size as u64).max(1)) * sector_size as u64;
    let chunk_count = payload_bytes.div_ceil(chunk_size);
    let header = BackupHeader {
        flags: if compress { FLAG_COMPRESSED } else { 0 },
        kind,
        sector_size,
        chunk_size,
        chunk_count,
        payload_bytes,
        source_offset,
        source_partition,
        partition_meta,
    };
    if let Some(parent) = backup_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = temp_file_path(backup_path);
    let outcome = (|| -> Result<BackupInfo> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(&header.encode())?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; chunk_size as usize];
        for index in 0..chunk_count {
            if cancel() {
                return Err(Error::Operation("operación cancelada".into()));
            }
            let offset = index * chunk_size;
            let len = (payload_bytes - offset).min(chunk_size) as usize;
            let raw = &mut buffer[..len];
            source.read_at(source_offset + offset, raw)?;
            let raw: &[u8] = raw;
            let mut chunk_hasher = Hasher::new();
            chunk_hasher.update(raw);
            let chunk_crc = chunk_hasher.finalize();
            hasher.update(raw);
            let (encoding, stored): (u8, Vec<u8>) = if compress {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(raw)?;
                let compressed = encoder.finish()?;
                if compressed.len() < raw.len() {
                    (1, compressed)
                } else {
                    (0, raw.to_vec())
                }
            } else {
                (0, raw.to_vec())
            };
            if stored.len() > u32::MAX as usize {
                return Err(Error::Operation("backup chunk is too large".into()));
            }
            file.write_all(&[encoding])?;
            file.write_all(&(len as u32).to_le_bytes())?;
            file.write_all(&(stored.len() as u32).to_le_bytes())?;
            file.write_all(&chunk_crc.to_le_bytes())?;
            file.write_all(&stored)?;
            progress(((index + 1) * chunk_size).min(payload_bytes), payload_bytes);
        }
        let digest = hasher.finalize();
        let mut trailer = Vec::with_capacity(TRAILER_LEN);
        trailer.extend_from_slice(BACKUP_TRAILER_MAGIC);
        trailer.extend_from_slice(&digest);
        file.write_all(&trailer)?;
        file.sync_all()?;
        drop(file);
        match std::fs::rename(&tmp_path, backup_path) {
            Ok(()) => {}
            Err(_) => {
                let _ = std::fs::remove_file(backup_path);
                std::fs::rename(&tmp_path, backup_path)?;
            }
        }
        let mut sha = [0u8; 32];
        sha.copy_from_slice(&digest);
        Ok(BackupInfo {
            kind,
            compressed: compress,
            sector_size,
            chunk_size,
            chunk_count,
            payload_bytes,
            source_offset,
            source_partition,
            sha256: hex_digest(&sha),
        })
    })();
    match outcome {
        Ok(info) => {
            let archive_bytes = std::fs::metadata(backup_path)?.len();
            Ok(BackupReport {
                info,
                archive_bytes,
            })
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

const RESTORE_PLAN_MAGIC: &[u8; 8] = b"PWREST03";

#[derive(Debug, Clone)]
struct RestorePlan {
    backup_path: String,
    kind: BackupKind,
    sector_size: u32,
    payload_bytes: u64,
    copy_bytes: u64,
    dest_offset: u64,
    chunk_size: u64,
    chunk_count: u64,
    next_chunk: u64,
    dest_partition: u32,
    new_finalize_blob: Vec<u8>,
    adapt_table_blob: Vec<u8>,
}

impl RestorePlan {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(RESTORE_PLAN_MAGIC);
        bytes.extend_from_slice(&(self.backup_path.len() as u32).to_le_bytes());
        bytes.extend_from_slice(self.backup_path.as_bytes());
        bytes.push(self.kind.tag());
        bytes.extend_from_slice(&self.sector_size.to_le_bytes());
        bytes.extend_from_slice(&self.payload_bytes.to_le_bytes());
        bytes.extend_from_slice(&self.copy_bytes.to_le_bytes());
        bytes.extend_from_slice(&self.dest_offset.to_le_bytes());
        bytes.extend_from_slice(&self.chunk_size.to_le_bytes());
        bytes.extend_from_slice(&self.chunk_count.to_le_bytes());
        bytes.extend_from_slice(&self.next_chunk.to_le_bytes());
        bytes.extend_from_slice(&self.dest_partition.to_le_bytes());
        bytes.extend_from_slice(&(self.new_finalize_blob.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&self.new_finalize_blob);
        bytes.extend_from_slice(&(self.adapt_table_blob.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&self.adapt_table_blob);
        let crc = crc32(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 + 4 + 1 + 4 + 8 * 6 + 4 + 4 + 4 + 4 {
            return Err(Error::Operation("restore plan is truncated".into()));
        }
        if &bytes[..8] != RESTORE_PLAN_MAGIC {
            return Err(Error::Operation("invalid restore plan magic".into()));
        }
        let body_len = bytes.len() - 4;
        let stored_crc = u32::from_le_bytes(bytes[body_len..].try_into().unwrap());
        if crc32(&bytes[..body_len]) != stored_crc {
            return Err(Error::Operation("restore plan checksum mismatch".into()));
        }
        let mut offset = 8usize;
        let path_len = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        let path_end = offset
            .checked_add(path_len)
            .ok_or_else(|| Error::Operation("restore plan path overflow".into()))?;
        if path_end > body_len {
            return Err(Error::Operation("invalid restore plan path".into()));
        }
        let backup_path = String::from_utf8(bytes[offset..path_end].to_vec())
            .map_err(|_| Error::Operation("invalid restore plan path encoding".into()))?;
        offset = path_end;
        let kind = BackupKind::from_tag(bytes[offset])?;
        offset += 1;
        let sector_size = take_u32(bytes, &mut offset, body_len)?;
        let payload_bytes = take_u64(bytes, &mut offset, body_len)?;
        let copy_bytes = take_u64(bytes, &mut offset, body_len)?;
        let dest_offset = take_u64(bytes, &mut offset, body_len)?;
        let chunk_size = take_u64(bytes, &mut offset, body_len)?;
        let chunk_count = take_u64(bytes, &mut offset, body_len)?;
        let next_chunk = take_u64(bytes, &mut offset, body_len)?;
        let dest_partition = take_u32(bytes, &mut offset, body_len)?;
        let finalize_len = take_u32(bytes, &mut offset, body_len)? as usize;
        let new_finalize_blob = take_bytes(bytes, &mut offset, body_len, finalize_len)?.to_vec();
        let adapt_len = take_u32(bytes, &mut offset, body_len)? as usize;
        let adapt_table_blob = take_bytes(bytes, &mut offset, body_len, adapt_len)?.to_vec();
        if offset != body_len {
            return Err(Error::Operation("trailing data in restore plan".into()));
        }
        if next_chunk > chunk_count
            || chunk_size == 0
            || copy_bytes == 0
            || copy_bytes > payload_bytes
        {
            return Err(Error::Operation("invalid restore plan progress".into()));
        }
        Ok(Self {
            backup_path,
            kind,
            sector_size,
            payload_bytes,
            copy_bytes,
            dest_offset,
            chunk_size,
            chunk_count,
            next_chunk,
            dest_partition,
            new_finalize_blob,
            adapt_table_blob,
        })
    }

    fn load(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Self::decode(&bytes)
    }

    fn save_atomic(&self, path: &Path) -> Result<()> {
        write_file_atomic(path, &self.encode())
    }
}

/// Path of the persisted restore plan associated with a journal path.
pub fn restore_plan_path(journal_path: &Path) -> PathBuf {
    journal_path.with_extension("restore")
}

fn take_bytes<'a>(
    bytes: &'a [u8],
    offset: &mut usize,
    body_len: usize,
    len: usize,
) -> Result<&'a [u8]> {
    let end = offset
        .checked_add(len)
        .ok_or_else(|| Error::Operation("restore plan field overflow".into()))?;
    if end > body_len {
        return Err(Error::Operation("restore plan is truncated".into()));
    }
    let slice = &bytes[*offset..end];
    *offset = end;
    Ok(slice)
}

fn take_u32(bytes: &[u8], offset: &mut usize, body_len: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        take_bytes(bytes, offset, body_len, 4)?.try_into().unwrap(),
    ))
}

fn take_u64(bytes: &[u8], offset: &mut usize, body_len: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        take_bytes(bytes, offset, body_len, 8)?.try_into().unwrap(),
    ))
}

fn seek_to_chunk(file: &mut File, header: &BackupHeader, target_index: u64) -> Result<()> {
    if target_index >= header.chunk_count {
        return Err(Error::Operation("chunk index out of range".into()));
    }
    file.seek(SeekFrom::Start(header.total_len() as u64))?;
    for _ in 0..target_index {
        let mut chunk_header = [0u8; CHUNK_HEADER_LEN];
        file.read_exact(&mut chunk_header)?;
        let stored_len = u32::from_le_bytes(chunk_header[5..9].try_into().unwrap()) as i64;
        file.seek(SeekFrom::Current(stored_len))?;
    }
    Ok(())
}

fn decode_chunk_payload(
    encoding: u8,
    uncompressed_len: u32,
    stored_len: u32,
    stored_crc: u32,
    stored: Vec<u8>,
    index: u64,
) -> Result<Vec<u8>> {
    if stored_len > uncompressed_len || stored.len() != stored_len as usize {
        return Err(Error::Operation(
            "backup chunk stored length is invalid".into(),
        ));
    }
    let raw = match encoding {
        0 => {
            if stored_len != uncompressed_len {
                return Err(Error::Operation(
                    "uncompressed backup chunk has an invalid length".into(),
                ));
            }
            stored
        }
        1 => {
            let decoder = DeflateDecoder::new(&stored[..]);
            let mut output = Vec::with_capacity(uncompressed_len as usize);
            let limit = uncompressed_len as u64 + 1;
            decoder.take(limit).read_to_end(&mut output)?;
            if output.len() != uncompressed_len as usize {
                return Err(Error::Operation(
                    "compressed backup chunk did not decompress to the expected length".into(),
                ));
            }
            output
        }
        other => {
            return Err(Error::Operation(format!(
                "unknown backup chunk encoding: {other}"
            )));
        }
    };
    let mut hasher = Hasher::new();
    hasher.update(&raw);
    if hasher.finalize() != stored_crc {
        return Err(Error::Operation(format!(
            "backup chunk {index} checksum mismatch"
        )));
    }
    Ok(raw)
}

fn read_chunk(file: &mut File, header: &BackupHeader, index: u64) -> Result<Vec<u8>> {
    let mut chunk_header = [0u8; CHUNK_HEADER_LEN];
    file.read_exact(&mut chunk_header)?;
    let encoding = chunk_header[0];
    let uncompressed_len = u32::from_le_bytes(chunk_header[1..5].try_into().unwrap());
    let stored_len = u32::from_le_bytes(chunk_header[5..9].try_into().unwrap());
    let stored_crc = u32::from_le_bytes(chunk_header[9..13].try_into().unwrap());
    let expected_len = (header.payload_bytes - index * header.chunk_size)
        .min(header.chunk_size) as u32;
    if uncompressed_len != expected_len {
        return Err(Error::Operation(
            "backup chunk length does not match payload geometry".into(),
        ));
    }
    if stored_len > uncompressed_len {
        return Err(Error::Operation(
            "backup chunk stored length is invalid".into(),
        ));
    }
    let mut stored = vec![0u8; stored_len as usize];
    file.read_exact(&mut stored)?;
    decode_chunk_payload(
        encoding,
        uncompressed_len,
        stored_len,
        stored_crc,
        stored,
        index,
    )
}

#[derive(Debug, Clone)]
struct ChunkIndexEntry {
    data_offset: u64,
    encoding: u8,
    uncompressed_len: u32,
    stored_len: u32,
    stored_crc: u32,
}

fn build_payload_index(file: &mut File, header: &BackupHeader) -> Result<Vec<ChunkIndexEntry>> {
    file.seek(SeekFrom::Start(header.total_len() as u64))?;
    let mut entries = Vec::with_capacity(header.chunk_count as usize);
    for index in 0..header.chunk_count {
        let mut chunk_header = [0u8; CHUNK_HEADER_LEN];
        file.read_exact(&mut chunk_header)?;
        let encoding = chunk_header[0];
        let uncompressed_len = u32::from_le_bytes(chunk_header[1..5].try_into().unwrap());
        let stored_len = u32::from_le_bytes(chunk_header[5..9].try_into().unwrap());
        let stored_crc = u32::from_le_bytes(chunk_header[9..13].try_into().unwrap());
        let expected_len = (header.payload_bytes - index * header.chunk_size)
            .min(header.chunk_size) as u32;
        if uncompressed_len != expected_len {
            return Err(Error::Operation(
                "backup chunk length does not match payload geometry".into(),
            ));
        }
        if stored_len > uncompressed_len {
            return Err(Error::Operation(
                "backup chunk stored length is invalid".into(),
            ));
        }
        let data_offset = file.stream_position()?;
        entries.push(ChunkIndexEntry {
            data_offset,
            encoding,
            uncompressed_len,
            stored_len,
            stored_crc,
        });
        file.seek(SeekFrom::Current(stored_len as i64))?;
    }
    Ok(entries)
}

fn read_indexed_chunk(
    file: &mut File,
    entry: &ChunkIndexEntry,
    index: u64,
) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(entry.data_offset))?;
    let mut stored = vec![0u8; entry.stored_len as usize];
    file.read_exact(&mut stored)?;
    decode_chunk_payload(
        entry.encoding,
        entry.uncompressed_len,
        entry.stored_len,
        entry.stored_crc,
        stored,
        index,
    )
}

/// Read-only view of a backup payload used to parse its embedded partition
/// table without restoring the whole archive.
struct PayloadDevice<'a> {
    file: &'a mut File,
    header: &'a BackupHeader,
    index: &'a [ChunkIndexEntry],
}

impl BlockDevice for PayloadDevice<'_> {
    fn sector_size(&self) -> u32 {
        self.header.sector_size
    }

    fn size_bytes(&self) -> u64 {
        self.header.payload_bytes
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| Error::Operation("lectura fuera del backup".into()))?;
        if end > self.header.payload_bytes {
            return Err(Error::Operation("lectura fuera del backup".into()));
        }
        if buf.is_empty() {
            return Ok(());
        }
        let chunk_size = self.header.chunk_size;
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let index = (pos / chunk_size) as usize;
            let within = (pos % chunk_size) as usize;
            let entry = self
                .index
                .get(index)
                .ok_or_else(|| Error::Operation("índice de backup incompleto".into()))?;
            let raw = read_indexed_chunk(self.file, entry, index as u64)?;
            let available = raw.len().saturating_sub(within);
            let take = (buf.len() - done).min(available);
            if take == 0 {
                return Err(Error::Operation("lectura de backup inconsistente".into()));
            }
            buf[done..done + take].copy_from_slice(&raw[within..within + take]);
            done += take;
        }
        Ok(())
    }

    fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> Result<()> {
        Err(Error::Operation(
            "el dispositivo de lectura de backup es de solo lectura".into(),
        ))
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

fn read_payload_table(file: &mut File, header: &BackupHeader) -> Result<TableModel> {
    let index = build_payload_index(file, header)?;
    let mut device = PayloadDevice {
        file,
        header,
        index: &index,
    };
    TableModel::read_from(&mut device)
}

fn table_minimum_extent(table: &TableModel, sector_size: u32) -> Result<u64> {
    let ss = sector_size as u64;
    let mut required = 2 * ss;
    if let TableModel::Gpt(gpt) = table {
        let array_len = crate::partition::gpt::entry_array_len(&gpt.header)? as u64;
        let entries_end = gpt
            .header
            .partition_entry_lba
            .checked_mul(ss)
            .and_then(|offset| offset.checked_add(array_len))
            .ok_or_else(|| Error::Operation("extensión de tabla GPT desbordada".into()))?;
        required = required.max(entries_end);
    }
    for partition in table.partitions(sector_size) {
        let end = partition
            .offset_bytes
            .checked_add(partition.size_bytes)
            .ok_or_else(|| Error::Operation("rango de partición desbordado".into()))?;
        required = required.max(end);
    }
    Ok(required.div_ceil(ss) * ss)
}

fn sha256_range(
    device: &mut dyn BlockDevice,
    offset: u64,
    total: u64,
    chunk_size: u64,
    cancel: &dyn Fn() -> bool,
) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    let mut buffer = vec![0u8; chunk_size as usize];
    while done < total {
        if cancel() {
            return Err(Error::Operation("operación cancelada".into()));
        }
        let len = (total - done).min(chunk_size) as usize;
        device.read_at(offset + done, &mut buffer[..len])?;
        hasher.update(&buffer[..len]);
        done += len as u64;
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn write_backup_payload(
    file: &mut File,
    header: &BackupHeader,
    dest: &mut dyn BlockDevice,
    dest_offset: u64,
    plan: &mut RestorePlan,
    plan_path: &Path,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<()> {
    let needed_chunks = plan.copy_bytes.div_ceil(header.chunk_size);
    if plan.next_chunk >= needed_chunks {
        return Ok(());
    }
    seek_to_chunk(file, header, plan.next_chunk)?;
    while plan.next_chunk < needed_chunks {
        if cancel() {
            return Err(Error::Operation("operación cancelada".into()));
        }
        let index = plan.next_chunk;
        let raw = read_chunk(file, header, index)?;
        let offset = dest_offset + index * header.chunk_size;
        let remaining = (plan.copy_bytes - index * header.chunk_size).min(raw.len() as u64);
        dest.write_at(offset, &raw[..remaining as usize])?;
        dest.flush()?;
        plan.next_chunk += 1;
        plan.save_atomic(plan_path)?;
        let done = ((index + 1) * header.chunk_size).min(plan.copy_bytes);
        progress(done, plan.copy_bytes);
    }
    Ok(())
}

fn finalize_restore(
    dest: &mut dyn BlockDevice,
    journal_path: &Path,
    plan: &RestorePlan,
    header: &BackupHeader,
) -> Result<()> {
    match plan.kind {
        BackupKind::Disk => {
            if !plan.adapt_table_blob.is_empty() {
                // The source table may describe a different disk size (larger
                // or smaller destination); replace it with the adapted table.
                let table = clone::decode_table_blob(
                    &plan.adapt_table_blob,
                    dest.size_bytes(),
                    plan.sector_size,
                )?;
                let mut engine =
                    DiskEngine::open_for_table_replace(dest, Some(journal_path.to_path_buf()))?;
                engine.replace_partition_table(table)?;
                engine.commit()?;
            }
            Ok(())
        }
        BackupKind::Partition => {
            let mut engine = DiskEngine::open(dest, Some(journal_path.to_path_buf()))?;
            engine.patch_boot_sectors(plan.dest_offset, header.payload_bytes)?;
            if !plan.new_finalize_blob.is_empty() {
                let fin = clone::decode_new_partition_finalize(&plan.new_finalize_blob)?;
                clone::finalize_new_partition_entry(&mut engine, &fin)?;
            }
            engine.commit()?;
            Ok(())
        }
    }
}

fn hash_backup_prefix(
    file: &mut File,
    header: &BackupHeader,
    copy_bytes: u64,
    cancel: &dyn Fn() -> bool,
) -> Result<[u8; 32]> {
    let needed_chunks = copy_bytes.div_ceil(header.chunk_size);
    seek_to_chunk(file, header, 0)?;
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    for index in 0..needed_chunks {
        if cancel() {
            return Err(Error::Operation("operación cancelada".into()));
        }
        let raw = read_chunk(file, header, index)?;
        let take = (copy_bytes - done).min(raw.len() as u64) as usize;
        hasher.update(&raw[..take]);
        done += take as u64;
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

fn verify_restored_payload(
    file: &mut File,
    header: &BackupHeader,
    dest: &mut dyn BlockDevice,
    plan: &RestorePlan,
    expected_sha: &[u8; 32],
    cancel: &dyn Fn() -> bool,
) -> Result<()> {
    let actual = sha256_range(
        dest,
        plan.dest_offset,
        plan.copy_bytes,
        plan.chunk_size,
        cancel,
    )?;
    let expected = if plan.copy_bytes == plan.payload_bytes {
        *expected_sha
    } else {
        hash_backup_prefix(file, header, plan.copy_bytes, cancel)?
    };
    if actual != expected {
        return Err(Error::Operation(format!(
            "la verificación del restore falló: SHA-256 restaurado {} != esperado {}",
            hex_digest(&actual),
            hex_digest(&expected)
        )));
    }
    Ok(())
}

struct ResolvedRestoreTarget {
    dest_offset: u64,
    dest_partition: u32,
    new_partition: bool,
    new_finalize_blob: Vec<u8>,
    copy_bytes: u64,
    adapt_table_blob: Vec<u8>,
}

fn resolve_restore_target(
    dest: &mut dyn BlockDevice,
    file: &mut File,
    header: &BackupHeader,
    dest_partition: Option<u32>,
) -> Result<ResolvedRestoreTarget> {
    if dest.sector_size() != header.sector_size {
        return Err(Error::Operation(format!(
            "el tamaño de sector del destino ({}) no coincide con el backup ({})",
            dest.sector_size(),
            header.sector_size
        )));
    }
    match header.kind {
        BackupKind::Disk => {
            if dest_partition.is_some() {
                return Err(Error::Operation(
                    "un backup de disco completo no acepta --partition; restaurá sobre el disco o imagen destino"
                        .into(),
                ));
            }
            let mut copy_bytes = header.payload_bytes;
            let mut adapt_table_blob = Vec::new();
            if dest.size_bytes() != header.payload_bytes {
                match read_payload_table(file, header) {
                    Ok(source_table) => {
                        let adapted = clone::build_disk_clone_table(
                            &source_table,
                            dest.size_bytes(),
                            header.sector_size,
                            false,
                        )?;
                        let dest_total_sectors =
                            dest.size_bytes() / header.sector_size as u64;
                        adapted.validate(dest_total_sectors, header.sector_size)?;
                        if dest.size_bytes() < header.payload_bytes {
                            let required = table_minimum_extent(&source_table, header.sector_size)?;
                            if required > dest.size_bytes() {
                                return Err(Error::Operation(format!(
                                    "las particiones del backup no entran en el destino: se requieren {} bytes y el destino tiene {}",
                                    required,
                                    dest.size_bytes()
                                )));
                            }
                            copy_bytes = required;
                        }
                        adapt_table_blob = clone::encode_table_blob(&adapted);
                    }
                    Err(err) => {
                        if dest.size_bytes() < header.payload_bytes {
                            return Err(Error::Operation(format!(
                                "no se puede restaurar un backup de disco en un destino más chico: el backup no contiene una tabla de particiones válida ({err})"
                            )));
                        }
                        // Larger destination with a raw/unformatted backup:
                        // restore the full payload without table adaptation.
                    }
                }
            }
            Ok(ResolvedRestoreTarget {
                dest_offset: 0,
                dest_partition: 0,
                new_partition: false,
                new_finalize_blob: Vec::new(),
                copy_bytes,
                adapt_table_blob,
            })
        }
        BackupKind::Partition => {
            if dest.size_bytes() < header.payload_bytes {
                return Err(Error::Operation(format!(
                    "el destino ({}) es más chico que el contenido del backup ({})",
                    dest.size_bytes(),
                    header.payload_bytes
                )));
            }
            match dest_partition {
                Some(number) => {
                    let table = TableModel::read_from(dest)?;
                    let partition = table
                        .partitions(dest.sector_size())
                        .into_iter()
                        .find(|partition| partition.number == number)
                        .ok_or_else(|| {
                            Error::Operation(format!("la partición destino {number} no existe"))
                        })?;
                    if let Some(hex) = partition.type_id.strip_prefix("0x")
                        && let Ok(kind) = u8::from_str_radix(hex, 16)
                        && mbr::is_extended_type(kind)
                    {
                        return Err(Error::Operation(
                            "no se puede restaurar sobre la partición extendida; elegí una partición de datos"
                                .into(),
                        ));
                    }
                    if partition.size_bytes < header.payload_bytes {
                        return Err(Error::Operation(format!(
                            "la partición destino ({}) es más chica que el backup ({})",
                            partition.size_bytes, header.payload_bytes
                        )));
                    }
                    Ok(ResolvedRestoreTarget {
                        dest_offset: partition.offset_bytes,
                        dest_partition: partition.number,
                        new_partition: false,
                        new_finalize_blob: Vec::new(),
                        copy_bytes: header.payload_bytes,
                        adapt_table_blob: Vec::new(),
                    })
                }
                None => {
                    let meta = header.partition_meta.as_ref().ok_or_else(|| {
                        Error::Operation(
                            "el backup no contiene metadatos de partición para crear una partición nueva; indicá --partition N para restaurar sobre una partición existente"
                                .into(),
                        )
                    })?;
                    let source = clone::NewPartitionSource {
                        source_is_gpt: meta.source_is_gpt,
                        gpt_type_guid: meta.gpt_type_guid,
                        attributes: meta.attributes,
                        name: meta.name.clone(),
                        mbr_type: meta.mbr_type,
                        boot_indicator: meta.boot_indicator,
                        logical: meta.logical,
                    };
                    let fin =
                        clone::plan_new_partition_finalize(dest, header.payload_bytes, &source)?;
                    let dest_offset = fin.placement.first_lba * header.sector_size as u64;
                    let blob = clone::encode_new_partition_finalize(&fin);
                    Ok(ResolvedRestoreTarget {
                        dest_offset,
                        dest_partition: fin.placement.number,
                        new_partition: true,
                        new_finalize_blob: blob,
                        copy_bytes: header.payload_bytes,
                        adapt_table_blob: Vec::new(),
                    })
                }
            }
        }
    }
}

/// Previews a restore without modifying the destination.
pub fn preview_restore_backup(
    backup_path: &Path,
    dest_location: &CloneLocation,
    dest_partition: Option<u32>,
) -> Result<RestorePreview> {
    let (mut file, header, _sha) = read_backup_file(backup_path)?;
    let mut dest = crate::clone::open_source_location(dest_location)?;
    let target = resolve_restore_target(&mut *dest, &mut file, &header, dest_partition)?;
    Ok(RestorePreview {
        kind: header.kind,
        payload_bytes: header.payload_bytes,
        copy_bytes: target.copy_bytes,
        dest_offset_bytes: target.dest_offset,
        dest_partition: target.dest_partition,
        new_partition: target.new_partition,
        dest_size_bytes: dest.size_bytes(),
    })
}

#[allow(clippy::too_many_arguments)]
fn restore_on_device(
    backup_path: &Path,
    dest: &mut dyn BlockDevice,
    journal_path: &Path,
    dest_partition: Option<u32>,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<RestoreReport> {
    let (mut file, header, sha) = read_backup_file(backup_path)?;
    let target = resolve_restore_target(dest, &mut file, &header, dest_partition)?;
    let dest_offset = target.dest_offset;
    let dest_partition_number = target.dest_partition;
    let new_partition = target.new_partition;
    let plan_path = restore_plan_path(journal_path);
    if plan_path.exists() {
        return Err(Error::Operation(
            "ya existe un plan de restore pendiente para este destino".into(),
        ));
    }
    let absolute_backup = std::fs::canonicalize(backup_path).unwrap_or_else(|_| backup_path.to_path_buf());
    let mut plan = RestorePlan {
        backup_path: absolute_backup.to_string_lossy().into_owned(),
        kind: header.kind,
        sector_size: header.sector_size,
        payload_bytes: header.payload_bytes,
        copy_bytes: target.copy_bytes,
        dest_offset,
        chunk_size: header.chunk_size,
        chunk_count: header.chunk_count,
        next_chunk: 0,
        dest_partition: dest_partition_number,
        new_finalize_blob: target.new_finalize_blob,
        adapt_table_blob: target.adapt_table_blob,
    };
    plan.save_atomic(&plan_path)?;
    let outcome = (|| -> Result<RestoreReport> {
        write_backup_payload(
            &mut file,
            &header,
            dest,
            dest_offset,
            &mut plan,
            &plan_path,
            progress,
            cancel,
        )?;
        verify_restored_payload(&mut file, &header, dest, &plan, &sha, cancel)?;
        finalize_restore(dest, journal_path, &plan, &header)?;
        Ok(RestoreReport {
            kind: plan.kind,
            bytes_written: plan.copy_bytes,
            chunks_written: plan.copy_bytes.div_ceil(header.chunk_size),
            dest_offset_bytes: dest_offset,
            dest_partition: dest_partition_number,
            new_partition,
            sha256: hex_digest(&sha),
        })
    })();
    match outcome {
        Ok(report) => {
            let _ = std::fs::remove_file(&plan_path);
            Ok(report)
        }
        Err(err) => {
            let _ = std::fs::remove_file(&plan_path);
            Err(err)
        }
    }
}

/// Restores a backup archive to a disk/image (full disk backup) or to an
/// existing partition (partition backup), verifying the payload with SHA-256
/// before finalizing filesystem/table metadata.
pub fn restore_backup_between_locations(
    backup_path: &Path,
    dest_location: &CloneLocation,
    dest_partition: Option<u32>,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<RestoreReport> {
    match dest_location {
        CloneLocation::Image(path) => {
            let mut dest = ImageDevice::open(path, IMAGE_SECTOR_SIZE)?;
            let journal = image_journal_path(path);
            recover_journal(&mut dest, &journal)?;
            recover_move_plan(&mut dest, &journal)?;
            clone::recover_clone_plan(&mut dest, &journal)?;
            clone::recover_disk_clone_plan(&mut dest, &journal)?;
            recover_restore_plan(&mut dest, &journal)?;
            restore_on_device(backup_path, &mut dest, &journal, dest_partition, progress, cancel)
        }
        CloneLocation::Physical(disk_index) => {
            let mut dest = PhysicalDiskDevice::open(*disk_index)?;
            let journal = default_journal_path(*disk_index);
            recover_journal(&mut dest, &journal)?;
            recover_move_plan(&mut dest, &journal)?;
            clone::recover_clone_plan_for_disk(&mut dest, &journal, *disk_index)?;
            clone::recover_disk_clone_plan(&mut dest, &journal)?;
            recover_restore_plan(&mut dest, &journal)?;
            let report = restore_on_device(
                backup_path,
                &mut dest,
                &journal,
                dest_partition,
                progress,
                cancel,
            )?;
            dest.release_volume_locks();
            dest.update_properties()?;
            Ok(report)
        }
    }
}

/// Completes an interrupted restore whose plan is still on disk.
pub fn recover_restore_plan(dest: &mut dyn BlockDevice, journal_path: &Path) -> Result<bool> {
    let plan_path = restore_plan_path(journal_path);
    if !plan_path.exists() {
        return Ok(false);
    }
    let mut plan = RestorePlan::load(&plan_path)?;
    let backup_path = PathBuf::from(&plan.backup_path);
    let (mut file, header, sha) = read_backup_file(&backup_path)?;
    if header.kind != plan.kind
        || header.sector_size != plan.sector_size
        || header.payload_bytes != plan.payload_bytes
        || header.chunk_size != plan.chunk_size
        || header.chunk_count != plan.chunk_count
    {
        return Err(Error::Operation(
            "el archivo de backup no coincide con el plan de restore pendiente".into(),
        ));
    }
    if dest.sector_size() != plan.sector_size {
        return Err(Error::Operation(
            "el tamaño de sector del destino no coincide con el plan de restore".into(),
        ));
    }
    let end = plan
        .dest_offset
        .checked_add(plan.copy_bytes)
        .ok_or_else(|| Error::Operation("rango del plan de restore desbordado".into()))?;
    if dest.size_bytes() < end {
        return Err(Error::Operation(
            "el destino es más chico que el rango del plan de restore".into(),
        ));
    }
    let cancel = || false;
    let mut noop = |_done: u64, _total: u64| {};
    write_backup_payload(
        &mut file,
        &header,
        dest,
        plan.dest_offset,
        &mut plan,
        &plan_path,
        &mut noop,
        &cancel,
    )?;
    verify_restored_payload(&mut file, &header, dest, &plan, &sha, &cancel)?;
    finalize_restore(dest, journal_path, &plan, &header)?;
    let _ = std::fs::remove_file(&plan_path);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clone::{CloneLocation, clone_partition_between_locations, ClonePartitionTarget};
    use crate::engine::CreatePartitionOptions;
    use crate::journal::WriteSession;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("partwin-backup-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!(
            "{name}-{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn create_gpt_image_with_data(path: &Path, size_bytes: u64) -> Vec<u8> {
        let mut device = ImageDevice::create(path, size_bytes, 512).unwrap();
        let journal = image_journal_path(path);
        let table = TableModel::format_gpt(size_bytes, 512).unwrap();
        let mut session = WriteSession::begin(&mut device, Some(journal.clone())).unwrap();
        table.write(&mut session, size_bytes / 512, 512).unwrap();
        session.commit().unwrap();
        let mut engine = DiskEngine::open(&mut device, Some(journal)).unwrap();
        let mut options = CreatePartitionOptions::new(2 * 1024 * 1024);
        options.name = Some("BackupData".into());
        engine.create_partition(&options).unwrap();
        engine.commit().unwrap();
        let offset = TableModel::read_from(&mut device).unwrap().partitions(512)[0].offset_bytes;
        let data: Vec<u8> = (0..(2 * 1024 * 1024))
            .map(|index| ((index * 23 + 7) % 251) as u8)
            .collect();
        device.write_at(offset, &data).unwrap();
        device.flush().unwrap();
        data
    }

    #[test]
    fn backup_inspect_compressed_and_uncompressed_roundtrip() {
        let source_path = temp_path("backup-src");
        let data = create_gpt_image_with_data(&source_path, 8 * 1024 * 1024);
        for compress in [false, true] {
            let backup_path = temp_path(if compress { "disk-compressed" } else { "disk-raw" });
            let report = backup_between_locations(
                &CloneLocation::Image(source_path.clone()),
                None,
                &backup_path,
                compress,
                &mut |_, _| {},
                &|| false,
            )
            .unwrap();
            assert_eq!(report.info.kind, BackupKind::Disk);
            assert_eq!(report.info.payload_bytes, 8 * 1024 * 1024);
            assert_eq!(report.info.compressed, compress);
            let info = inspect_backup(&backup_path).unwrap();
            assert_eq!(info.kind, BackupKind::Disk);
            assert_eq!(info.sha256, report.info.sha256);
            if compress {
                assert!(report.archive_bytes <= 8 * 1024 * 1024);
            }
            let dest_path = temp_path(if compress { "restore-compressed" } else { "restore-raw" });
            let dest = ImageDevice::create(&dest_path, 8 * 1024 * 1024, 512).unwrap();
            drop(dest);
            let restore_report = restore_backup_between_locations(
                &backup_path,
                &CloneLocation::Image(dest_path.clone()),
                None,
                &mut |_, _| {},
                &|| false,
            )
            .unwrap();
            assert_eq!(restore_report.bytes_written, 8 * 1024 * 1024);
            assert_eq!(restore_report.sha256, report.info.sha256);
            let mut restored = ImageDevice::open(&dest_path, 512).unwrap();
            let table = TableModel::read_from(&mut restored).unwrap();
            let parts = table.partitions(512);
            assert_eq!(parts.len(), 1);
            let mut copied = vec![0u8; data.len()];
            restored.read_at(parts[0].offset_bytes, &mut copied).unwrap();
            assert_eq!(copied, data);
            let _ = std::fs::remove_file(&backup_path);
            let _ = std::fs::remove_file(&dest_path);
            let _ = std::fs::remove_file(image_journal_path(&dest_path));
        }
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
    }

    #[test]
    fn partition_backup_restores_to_existing_partition() {
        let source_path = temp_path("partbackup-src");
        let data = create_gpt_image_with_data(&source_path, 8 * 1024 * 1024);
        let backup_path = temp_path("partition-backup");
        let report = backup_between_locations(
            &CloneLocation::Image(source_path.clone()),
            Some(1),
            &backup_path,
            true,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(report.info.kind, BackupKind::Partition);
        assert_eq!(report.info.source_partition, 1);
        assert_eq!(report.info.payload_bytes, 2 * 1024 * 1024);

        let dest_path = temp_path("partbackup-dest");
        create_gpt_image_with_data(&dest_path, 8 * 1024 * 1024);
        let restore_report = restore_backup_between_locations(
            &backup_path,
            &CloneLocation::Image(dest_path.clone()),
            Some(1),
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(restore_report.kind, BackupKind::Partition);
        assert_eq!(restore_report.dest_partition, 1);
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let parts = TableModel::read_from(&mut dest).unwrap().partitions(512);
        let mut copied = vec![0u8; data.len()];
        dest.read_at(parts[0].offset_bytes, &mut copied).unwrap();
        assert_eq!(copied, data);
        // Restoring without a target partition creates a new partition in free space.
        let preview = preview_restore_backup(
            &backup_path,
            &CloneLocation::Image(dest_path.clone()),
            None,
        )
        .unwrap();
        assert!(preview.new_partition);
        assert_eq!(preview.dest_partition, 2);
        assert_eq!(preview.payload_bytes, data.len() as u64);
        let new_target = restore_backup_between_locations(
            &backup_path,
            &CloneLocation::Image(dest_path.clone()),
            None,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert!(new_target.new_partition);
        assert_eq!(new_target.dest_partition, 2);
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let parts = TableModel::read_from(&mut dest).unwrap().partitions(512);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1].number, 2);
        assert_eq!(parts[1].name.as_deref(), Some("BackupData"));
        assert_eq!(parts[1].size_bytes, data.len() as u64);
        let mut copied_new = vec![0u8; data.len()];
        dest.read_at(parts[1].offset_bytes, &mut copied_new).unwrap();
        assert_eq!(copied_new, data);
        let _ = std::fs::remove_file(&backup_path);
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
    }

    #[test]
    fn restore_disk_backup_into_smaller_image_keeps_partitions_and_data() {
        let source_path = temp_path("restore-smaller-src");
        let partition_bytes = 2 * 1024 * 1024 + 512 * 1024;
        let (source_offset, data) = {
            let mut device = ImageDevice::create(&source_path, 8 * 1024 * 1024, 512).unwrap();
            let journal = image_journal_path(&source_path);
            let table = TableModel::format_gpt(8 * 1024 * 1024, 512).unwrap();
            let mut session = WriteSession::begin(&mut device, Some(journal.clone())).unwrap();
            table.write(&mut session, 8 * 1024 * 1024 / 512, 512).unwrap();
            session.commit().unwrap();
            let mut engine = DiskEngine::open(&mut device, Some(journal)).unwrap();
            let mut options = CreatePartitionOptions::new(partition_bytes);
            options.name = Some("Fits".into());
            engine.create_partition(&options).unwrap();
            engine.commit().unwrap();
            let offset = TableModel::read_from(&mut device)
                .unwrap()
                .partitions(512)[0]
                .offset_bytes;
            let data: Vec<u8> = (0..partition_bytes)
                .map(|index| ((index * 31 + 5) % 251) as u8)
                .collect();
            device.write_at(offset, &data).unwrap();
            device.flush().unwrap();
            (offset, data)
        };
        let backup_path = temp_path("restore-smaller-backup");
        backup_between_locations(
            &CloneLocation::Image(source_path.clone()),
            None,
            &backup_path,
            true,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();

        // Destination is smaller than the 8 MiB source disk but fits the partition.
        let dest_path = temp_path("restore-smaller-dest");
        let dest = ImageDevice::create(&dest_path, 4 * 1024 * 1024, 512).unwrap();
        drop(dest);
        let dest_location = CloneLocation::Image(dest_path.clone());
        let preview = preview_restore_backup(&backup_path, &dest_location, None).unwrap();
        assert_eq!(preview.kind, BackupKind::Disk);
        assert_eq!(preview.payload_bytes, 8 * 1024 * 1024);
        assert_eq!(preview.copy_bytes, source_offset + data.len() as u64);
        assert!(!preview.new_partition);

        let report = restore_backup_between_locations(
            &backup_path,
            &dest_location,
            None,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(report.kind, BackupKind::Disk);
        assert_eq!(report.bytes_written, source_offset + data.len() as u64);
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let table = TableModel::read_from(&mut dest).unwrap();
        let gpt = match &table {
            TableModel::Gpt(gpt) => gpt,
            _ => panic!("expected GPT"),
        };
        assert_eq!(gpt.header.backup_lba, 4 * 1024 * 1024 / 512 - 1);
        let parts = table.partitions(512);
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].name.as_deref(), Some("Fits"));
        let mut copied = vec![0u8; data.len()];
        dest.read_at(source_offset, &mut copied).unwrap();
        assert_eq!(copied, data);

        // A destination too small to hold the partition is rejected before writing.
        let too_small_path = temp_path("restore-smaller-too-small");
        let too_small = ImageDevice::create(&too_small_path, 3 * 1024 * 1024, 512).unwrap();
        drop(too_small);
        let error = restore_backup_between_locations(
            &backup_path,
            &CloneLocation::Image(too_small_path.clone()),
            None,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("no entran") || message.contains("no entra"),
            "unexpected error: {message}"
        );

        let _ = std::fs::remove_file(&backup_path);
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
        let _ = std::fs::remove_file(&too_small_path);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(image_journal_path(&too_small_path));
    }

    #[test]
    #[ignore = "requiere administrador y crea una instantánea VSS temporal del volumen C:"]
    fn vss_backup_source_reads_live_system_partition() {
        let mut found = None;
        for disk in 0..16u32 {
            let Ok(volumes) = crate::physical::volumes_on_disk(disk) else {
                continue;
            };
            for volume in volumes {
                if crate::fs::volume::current_drive_letter(&volume.path)
                    .ok()
                    .flatten()
                    == Some('C')
                {
                    found = Some((disk, volume.starting_offset as u64));
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        let (disk_index, offset) = found.expect("no se encontró el volumen C:");
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index).unwrap();
        let sector_size = reader.sector_size();
        let table = TableModel::read_from(&mut reader).unwrap();
        let partition = table
            .partitions(sector_size)
            .into_iter()
            .find(|partition| partition.offset_bytes == offset)
            .expect("no se encontró la partición de C:");
        drop(reader);
        let (mut source, geometry) = open_vss_backup_source(disk_index, partition.number).unwrap();
        let (kind, source_offset, payload_bytes, _, _, _) = geometry;
        assert_eq!(kind, BackupKind::Partition);
        assert_eq!(source_offset, offset);
        assert!(payload_bytes > 0);
        let mut boot = vec![0u8; 512];
        source.read_at(source_offset, &mut boot).unwrap();
        assert_eq!(&boot[3..7], b"NTFS");
        assert_eq!(&boot[510..512], &[0x55, 0xAA]);
    }

    #[test]
    fn restore_mbr_disk_backup_into_smaller_image_keeps_logical_partition() {
        let source_path = temp_path("restore-mbr-smaller-src");
        let page_mb = 1024 * 1024usize;
        let logical_bytes = 2 * page_mb;
        let (logical_offset, data) = {
            let mut device = ImageDevice::create(&source_path, 8 * 1024 * 1024, 512).unwrap();
            let journal = image_journal_path(&source_path);
            let table = TableModel::format_mbr();
            let mut session = WriteSession::begin(&mut device, Some(journal.clone())).unwrap();
            table.write(&mut session, 8 * 1024 * 1024 / 512, 512).unwrap();
            session.commit().unwrap();
            let mut engine = DiskEngine::open(&mut device, Some(journal)).unwrap();
            let mut ext = CreatePartitionOptions::new(4 * 1024 * 1024);
            ext.mbr_type = Some(0x0F);
            engine.create_partition(&ext).unwrap();
            let mut logical = CreatePartitionOptions::new(logical_bytes as u64);
            logical.mbr_type = Some(0x07);
            logical.logical = true;
            engine.create_partition(&logical).unwrap();
            engine.commit().unwrap();
            let partition = TableModel::read_from(&mut device)
                .unwrap()
                .partitions(512)
                .into_iter()
                .find(|partition| partition.number == 5)
                .unwrap();
            let data: Vec<u8> = (0..logical_bytes)
                .map(|index| ((index * 37 + 11) % 251) as u8)
                .collect();
            device.write_at(partition.offset_bytes, &data).unwrap();
            device.flush().unwrap();
            (partition.offset_bytes, data)
        };
        let backup_path = temp_path("restore-mbr-smaller-backup");
        backup_between_locations(
            &CloneLocation::Image(source_path.clone()),
            None,
            &backup_path,
            true,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let dest_path = temp_path("restore-mbr-smaller-dest");
        let dest = ImageDevice::create(&dest_path, 6 * 1024 * 1024, 512).unwrap();
        drop(dest);
        let report = restore_backup_between_locations(
            &backup_path,
            &CloneLocation::Image(dest_path.clone()),
            None,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(report.bytes_written, 5 * 1024 * 1024);
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let table = TableModel::read_from(&mut dest).unwrap();
        let logical = table
            .partitions(512)
            .into_iter()
            .find(|partition| partition.number == 5)
            .unwrap();
        assert_eq!(logical.offset_bytes, logical_offset);
        let mut copied = vec![0u8; data.len()];
        dest.read_at(logical_offset, &mut copied).unwrap();
        assert_eq!(copied, data);

        let _ = std::fs::remove_file(&backup_path);
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
    }

    #[test]
    fn restore_plan_recovers_after_partial_restore() {
        let source_path = temp_path("restore-recover-src");
        let data = create_gpt_image_with_data(&source_path, 8 * 1024 * 1024);
        let backup_path = temp_path("restore-recover-backup");
        backup_between_locations(
            &CloneLocation::Image(source_path.clone()),
            None,
            &backup_path,
            true,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let dest_path = temp_path("restore-recover-dest");
        let dest = ImageDevice::create(&dest_path, 8 * 1024 * 1024, 512).unwrap();
        drop(dest);
        let dest_journal = image_journal_path(&dest_path);
        // Simulate a crash after writing only the first chunk.
        let (mut file, header, _sha) = read_backup_file(&backup_path).unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let plan_path = restore_plan_path(&dest_journal);
        let mut plan = RestorePlan {
            backup_path: std::fs::canonicalize(&backup_path)
                .unwrap_or_else(|_| backup_path.clone())
                .to_string_lossy()
                .into_owned(),
            kind: header.kind,
            sector_size: header.sector_size,
            payload_bytes: header.payload_bytes,
            copy_bytes: header.payload_bytes,
            dest_offset: 0,
            chunk_size: header.chunk_size,
            chunk_count: header.chunk_count,
            next_chunk: 0,
            dest_partition: 0,
            new_finalize_blob: Vec::new(),
            adapt_table_blob: Vec::new(),
        };
        seek_to_chunk(&mut file, &header, 0).unwrap();
        let first_chunk = read_chunk(&mut file, &header, 0).unwrap();
        dest.write_at(0, &first_chunk).unwrap();
        dest.flush().unwrap();
        plan.next_chunk = 1;
        plan.save_atomic(&plan_path).unwrap();
        drop(file);
        drop(dest);
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        assert!(recover_restore_plan(&mut dest, &dest_journal).unwrap());
        assert!(!plan_path.exists());
        let table = TableModel::read_from(&mut dest).unwrap();
        let parts = table.partitions(512);
        let mut copied = vec![0u8; data.len()];
        dest.read_at(parts[0].offset_bytes, &mut copied).unwrap();
        assert_eq!(copied, data);
        let _ = std::fs::remove_file(&backup_path);
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
    }

    #[test]
    fn restore_rejects_corrupted_backup_chunk() {
        let source_path = temp_path("backup-corrupt-src");
        let _data = create_gpt_image_with_data(&source_path, 8 * 1024 * 1024);
        let backup_path = temp_path("backup-corrupt");
        backup_between_locations(
            &CloneLocation::Image(source_path.clone()),
            None,
            &backup_path,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let (_, header, _) = read_backup_file(&backup_path).unwrap();
        let corrupt_offset = (header.total_len() + CHUNK_HEADER_LEN + 32) as u64;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&backup_path)
            .unwrap();
        file.seek(SeekFrom::Start(corrupt_offset)).unwrap();
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte).unwrap();
        byte[0] ^= 0xFF;
        file.seek(SeekFrom::Start(corrupt_offset)).unwrap();
        file.write_all(&byte).unwrap();
        file.sync_all().unwrap();
        drop(file);

        let dest_path = temp_path("backup-corrupt-dst");
        let dest = ImageDevice::create(&dest_path, 8 * 1024 * 1024, 512).unwrap();
        drop(dest);
        let result = restore_backup_between_locations(
            &backup_path,
            &CloneLocation::Image(dest_path.clone()),
            None,
            &mut |_, _| {},
            &|| false,
        );
        assert!(result.is_err());
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("checksum") || error.contains("verificación"),
            "unexpected error: {error}"
        );
        let _ = std::fs::remove_file(&backup_path);
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
    }

    #[test]
    fn restore_disk_backup_into_larger_image_adapts_gpt() {
        let source_path = temp_path("restore-large-src");
        let data = create_gpt_image_with_data(&source_path, 8 * 1024 * 1024);
        let backup_path = temp_path("restore-large-backup");
        backup_between_locations(
            &CloneLocation::Image(source_path.clone()),
            None,
            &backup_path,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let dest_path = temp_path("restore-large-dest");
        {
            let mut dest = ImageDevice::create(&dest_path, 16 * 1024 * 1024, 512).unwrap();
            let journal = image_journal_path(&dest_path);
            let table = TableModel::format_gpt(16 * 1024 * 1024, 512).unwrap();
            let mut session = WriteSession::begin(&mut dest, Some(journal)).unwrap();
            table.write(&mut session, 16 * 1024 * 1024 / 512, 512).unwrap();
            session.commit().unwrap();
        }
        let _ = clone_partition_between_locations;
        let _ = ClonePartitionTarget::New { name: None };
        restore_backup_between_locations(
            &backup_path,
            &CloneLocation::Image(dest_path.clone()),
            None,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let table = TableModel::read_from(&mut dest).unwrap();
        let gpt = match &table {
            TableModel::Gpt(gpt) => gpt,
            _ => panic!("expected GPT"),
        };
        assert_eq!(gpt.header.backup_lba, 16 * 1024 * 1024 / 512 - 1);
        let parts = table.partitions(512);
        assert_eq!(parts.len(), 1);
        let mut copied = vec![0u8; data.len()];
        dest.read_at(parts[0].offset_bytes, &mut copied).unwrap();
        assert_eq!(copied, data);
        let _ = std::fs::remove_file(&backup_path);
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
    }
}
