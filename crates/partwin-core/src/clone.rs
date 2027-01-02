use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crc32fast::Hasher;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::block::{BlockDevice, ImageDevice};
use crate::engine::{
    CreatePartitionOptions, DiskEngine, PlannedPartitionPlacement, plan_partition_placement,
};
use crate::error::{Error, Result};
use crate::image::{IMAGE_SECTOR_SIZE, journal_path as image_journal_path};
use crate::journal::{WriteSession, default_journal_path};
use crate::partition::gpt::GptEntry;
use crate::partition::mbr::{self, MbrEntry};
use crate::partition::table::{
    self, DEFAULT_ALIGNMENT_BYTES, DEFAULT_MBR_TYPE, MbrLogicalPartition, TableModel,
};
use crate::physical::PhysicalDiskDevice;

const COPY_MAGIC: &[u8; 8] = b"PWCOPY01";
const CONTEXT_PLAIN: u8 = 0;
const CONTEXT_NEW_PARTITION: u8 = 1;
const CONTEXT_EXISTING_PARTITION: u8 = 2;
const LOCATION_PHYSICAL: u8 = 0;
const LOCATION_IMAGE: u8 = 1;

/// A device that can be the source or destination of a clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloneLocation {
    Physical(u32),
    Image(PathBuf),
}

/// Destination choice for cloning a partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClonePartitionTarget {
    /// Create a new partition in the first fitting free region.
    New { name: Option<String> },
    /// Overwrite an existing destination partition (must be at least as large
    /// as the source partition).
    Existing { partition_number: u32 },
}

/// Result of a completed partition clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClonePartitionReport {
    pub source_partition: u32,
    pub dest_partition: u32,
    pub bytes_copied: u64,
    pub sha256: String,
}

/// Geometry preview for a partition clone without writing to the devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClonePreview {
    pub source_partition: u32,
    pub source_offset_bytes: u64,
    pub source_size_bytes: u64,
    pub dest_partition: u32,
    pub dest_offset_bytes: u64,
    pub dest_size_bytes: u64,
    pub new_partition: bool,
}

/// Persistent redo plan for a unidirectional sector copy.
#[derive(Debug, Clone)]
pub struct CopyPlan {
    pub source_offset: u64,
    pub dest_offset: u64,
    pub total_bytes: u64,
    pub sector_size: u32,
    pub chunk_size: u64,
    pub next_chunk: u64,
    pub total_chunks: u64,
    pub context: Vec<u8>,
}

impl CopyPlan {
    pub fn new(
        source_offset: u64,
        dest_offset: u64,
        total_bytes: u64,
        sector_size: u32,
        chunk_size: u64,
        context: Vec<u8>,
    ) -> Result<Self> {
        if sector_size < 512 || !sector_size.is_power_of_two() {
            return Err(Error::Operation("invalid copy sector size".into()));
        }
        if total_bytes == 0 || !total_bytes.is_multiple_of(sector_size as u64) {
            return Err(Error::Operation(
                "copy size must be a positive multiple of the sector size".into(),
            ));
        }
        if chunk_size == 0 || !chunk_size.is_multiple_of(sector_size as u64) {
            return Err(Error::Operation("invalid copy chunk size".into()));
        }
        if !source_offset.is_multiple_of(sector_size as u64)
            || !dest_offset.is_multiple_of(sector_size as u64)
        {
            return Err(Error::Operation(
                "copy offsets must be multiples of the sector size".into(),
            ));
        }
        let total_chunks = total_bytes.div_ceil(chunk_size);
        Ok(Self {
            source_offset,
            dest_offset,
            total_bytes,
            sector_size,
            chunk_size,
            next_chunk: 0,
            total_chunks,
            context,
        })
    }

    /// Returns `(offset_within_copy, len)` for chunk index `i`.
    pub fn chunk_range(&self, i: u64) -> (u64, usize) {
        let start = (i * self.chunk_size).min(self.total_bytes);
        let end = (start + self.chunk_size).min(self.total_bytes);
        (start, (end - start) as usize)
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + 8 * 3 + 4 + 8 * 3 + 4 + self.context.len() + 4);
        bytes.extend_from_slice(COPY_MAGIC);
        bytes.extend_from_slice(&self.source_offset.to_le_bytes());
        bytes.extend_from_slice(&self.dest_offset.to_le_bytes());
        bytes.extend_from_slice(&self.total_bytes.to_le_bytes());
        bytes.extend_from_slice(&self.sector_size.to_le_bytes());
        bytes.extend_from_slice(&self.chunk_size.to_le_bytes());
        bytes.extend_from_slice(&self.next_chunk.to_le_bytes());
        bytes.extend_from_slice(&self.total_chunks.to_le_bytes());
        bytes.extend_from_slice(&(self.context.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&self.context);
        let crc = crc32(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let min_len = 8 + 8 * 3 + 4 + 8 * 3 + 4 + 4;
        if bytes.len() < min_len {
            return Err(Error::Operation("copy plan is truncated".into()));
        }
        if &bytes[..8] != COPY_MAGIC {
            return Err(Error::Operation("invalid copy plan magic".into()));
        }
        let body_len = bytes.len() - 4;
        let stored_crc = u32::from_le_bytes(bytes[body_len..].try_into().unwrap());
        if crc32(&bytes[..body_len]) != stored_crc {
            return Err(Error::Operation("copy plan checksum mismatch".into()));
        }
        let read_u64 = |offset: usize| -> u64 {
            u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
        };
        let read_u32 = |offset: usize| -> u32 {
            u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
        };
        let source_offset = read_u64(8);
        let dest_offset = read_u64(16);
        let total_bytes = read_u64(24);
        let sector_size = read_u32(32);
        let chunk_size = read_u64(36);
        let next_chunk = read_u64(44);
        let total_chunks = read_u64(52);
        let context_len = read_u32(60) as usize;
        let context_start: usize = 64;
        let context_end = context_start
            .checked_add(context_len)
            .ok_or_else(|| Error::Operation("copy plan context overflow".into()))?;
        if context_end + 4 != bytes.len() {
            return Err(Error::Operation("invalid copy plan length".into()));
        }
        let plan = Self {
            source_offset,
            dest_offset,
            total_bytes,
            sector_size,
            chunk_size,
            next_chunk,
            total_chunks,
            context: bytes[context_start..context_end].to_vec(),
        };
        if plan.sector_size < 512
            || !plan.sector_size.is_power_of_two()
            || plan.chunk_size == 0
            || !plan.chunk_size.is_multiple_of(plan.sector_size as u64)
        {
            return Err(Error::Operation("invalid copy plan geometry".into()));
        }
        if plan.total_bytes == 0
            || !plan.total_bytes.is_multiple_of(plan.sector_size as u64)
            || plan.total_chunks != plan.total_bytes.div_ceil(plan.chunk_size)
            || plan.next_chunk > plan.total_chunks
        {
            return Err(Error::Operation("invalid copy plan progress".into()));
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

pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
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
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp_path, path)?;
        }
    }
    Ok(())
}

/// Path of the persisted copy plan associated with a journal path.
pub fn copy_plan_path(journal_path: &Path) -> PathBuf {
    journal_path.with_extension("copy")
}

pub fn remove_copy_plan(journal_path: &Path) {
    let _ = std::fs::remove_file(copy_plan_path(journal_path));
}

/// Metadata needed to publish a copied/restored partition as a new table entry.
#[derive(Debug, Clone)]
pub(crate) struct NewPartitionFinalize {
    pub(crate) placement: PlannedPartitionPlacement,
    pub(crate) gpt_type_guid: [u8; 16],
    pub(crate) unique_guid: [u8; 16],
    pub(crate) attributes: u64,
    pub(crate) name: String,
    pub(crate) mbr_type: u8,
    pub(crate) boot_indicator: u8,
}

/// Source partition metadata used when restoring a backup into a new partition.
#[derive(Debug, Clone)]
pub(crate) struct NewPartitionSource {
    pub(crate) source_is_gpt: bool,
    pub(crate) gpt_type_guid: [u8; 16],
    pub(crate) attributes: u64,
    pub(crate) name: String,
    pub(crate) mbr_type: u8,
    pub(crate) boot_indicator: u8,
    pub(crate) logical: bool,
}

#[derive(Debug, Clone)]
struct ExistingPartitionFinalize {
    dest_partition_number: u32,
}

#[derive(Debug, Clone)]
enum CloneFinalize {
    Plain,
    NewPartition(NewPartitionFinalize),
    ExistingPartition(ExistingPartitionFinalize),
}

#[derive(Debug, Clone)]
struct CloneContext {
    source: CloneLocation,
    finalize: CloneFinalize,
}

fn push_location(buf: &mut Vec<u8>, location: &CloneLocation) {
    match location {
        CloneLocation::Physical(index) => {
            buf.push(LOCATION_PHYSICAL);
            buf.extend_from_slice(&index.to_le_bytes());
        }
        CloneLocation::Image(path) => {
            buf.push(LOCATION_IMAGE);
            let text = path.to_string_lossy();
            buf.extend_from_slice(&(text.len() as u32).to_le_bytes());
            buf.extend_from_slice(text.as_bytes());
        }
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or_else(|| Error::Operation("clone context overflow".into()))?;
        if end > self.bytes.len() {
            return Err(Error::Operation("clone context is truncated".into()));
        }
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn array16(&mut self) -> Result<[u8; 16]> {
        Ok(self.take(16)?.try_into().unwrap())
    }

    fn location(&mut self) -> Result<CloneLocation> {
        match self.u8()? {
            LOCATION_PHYSICAL => Ok(CloneLocation::Physical(self.u32()?)),
            LOCATION_IMAGE => {
                let len = self.u32()? as usize;
                let text = std::str::from_utf8(self.take(len)?)
                    .map_err(|_| Error::Operation("invalid clone context path".into()))?;
                Ok(CloneLocation::Image(PathBuf::from(text)))
            }
            other => Err(Error::Operation(format!(
                "unknown clone source kind {other}"
            ))),
        }
    }
}

fn write_new_partition_finalize(bytes: &mut Vec<u8>, fin: &NewPartitionFinalize) {
    bytes.extend_from_slice(&(fin.placement.slot as u32).to_le_bytes());
    bytes.push(u8::from(fin.placement.logical));
    bytes.extend_from_slice(&fin.placement.first_lba.to_le_bytes());
    bytes.extend_from_slice(&fin.placement.last_lba.to_le_bytes());
    bytes.extend_from_slice(&fin.placement.number.to_le_bytes());
    bytes.extend_from_slice(&fin.placement.ebr_lba.to_le_bytes());
    bytes.extend_from_slice(&fin.gpt_type_guid);
    bytes.extend_from_slice(&fin.unique_guid);
    bytes.extend_from_slice(&fin.attributes.to_le_bytes());
    bytes.extend_from_slice(&(fin.name.len() as u32).to_le_bytes());
    bytes.extend_from_slice(fin.name.as_bytes());
    bytes.push(fin.mbr_type);
    bytes.push(fin.boot_indicator);
}

fn read_new_partition_finalize(cursor: &mut Cursor<'_>) -> Result<NewPartitionFinalize> {
    let slot = cursor.u32()? as usize;
    let logical = cursor.u8()? != 0;
    let first_lba = cursor.u64()?;
    let last_lba = cursor.u64()?;
    let number = cursor.u32()?;
    let ebr_lba = cursor.u64()?;
    let gpt_type_guid = cursor.array16()?;
    let unique_guid = cursor.array16()?;
    let attributes = cursor.u64()?;
    let name_len = cursor.u32()? as usize;
    let name = String::from_utf8(cursor.take(name_len)?.to_vec())
        .map_err(|_| Error::Operation("invalid clone partition name".into()))?;
    let mbr_type = cursor.u8()?;
    let boot_indicator = cursor.u8()?;
    Ok(NewPartitionFinalize {
        placement: PlannedPartitionPlacement {
            slot,
            logical,
            first_lba,
            last_lba,
            number,
            ebr_lba,
        },
        gpt_type_guid,
        unique_guid,
        attributes,
        name,
        mbr_type,
        boot_indicator,
    })
}

pub(crate) fn encode_new_partition_finalize(fin: &NewPartitionFinalize) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_new_partition_finalize(&mut bytes, fin);
    bytes
}

pub(crate) fn decode_new_partition_finalize(bytes: &[u8]) -> Result<NewPartitionFinalize> {
    let mut cursor = Cursor::new(bytes);
    let fin = read_new_partition_finalize(&mut cursor)?;
    if cursor.offset != bytes.len() {
        return Err(Error::Operation(
            "trailing data in new partition finalize".into(),
        ));
    }
    Ok(fin)
}

/// Plans a new destination partition for a partition restore using the backup's
/// source metadata and the destination table's free space.
pub(crate) fn plan_new_partition_finalize(
    dest: &mut dyn BlockDevice,
    size_bytes: u64,
    source: &NewPartitionSource,
) -> Result<NewPartitionFinalize> {
    let sector_size = dest.sector_size();
    let ss = sector_size as u64;
    let dest_table = TableModel::read_from(dest)?;
    let dest_total_sectors = dest.size_bytes() / ss;
    let dest_is_mbr = matches!(dest_table, TableModel::Mbr(_));
    let mbr_type = if source.mbr_type == 0 {
        DEFAULT_MBR_TYPE
    } else {
        source.mbr_type
    };
    let options = CreatePartitionOptions {
        size_bytes,
        name: Some(source.name.clone()),
        alignment_bytes: DEFAULT_ALIGNMENT_BYTES,
        gpt_type_guid: if source.source_is_gpt {
            Some(source.gpt_type_guid)
        } else {
            None
        },
        mbr_type: Some(mbr_type),
        logical: dest_is_mbr && source.logical,
    };
    let placement = plan_partition_placement(&dest_table, dest_total_sectors, sector_size, &options)?;
    let gpt_type_guid = if source.source_is_gpt {
        source.gpt_type_guid
    } else {
        table::default_gpt_type()
    };
    let unique_guid = if dest_is_mbr {
        [0u8; 16]
    } else {
        table::new_guid()
    };
    Ok(NewPartitionFinalize {
        placement,
        gpt_type_guid,
        unique_guid,
        attributes: source.attributes,
        name: source.name.clone(),
        mbr_type,
        boot_indicator: source.boot_indicator,
    })
}

fn encode_context(context: &CloneContext) -> Vec<u8> {
    let mut bytes = Vec::new();
    push_location(&mut bytes, &context.source);
    match &context.finalize {
        CloneFinalize::Plain => bytes.push(CONTEXT_PLAIN),
        CloneFinalize::NewPartition(fin) => {
            bytes.push(CONTEXT_NEW_PARTITION);
            write_new_partition_finalize(&mut bytes, fin);
        }
        CloneFinalize::ExistingPartition(fin) => {
            bytes.push(CONTEXT_EXISTING_PARTITION);
            bytes.extend_from_slice(&fin.dest_partition_number.to_le_bytes());
        }
    }
    bytes
}

fn decode_context(bytes: &[u8]) -> Result<CloneContext> {
    let mut cursor = Cursor::new(bytes);
    let source = cursor.location()?;
    let finalize = match cursor.u8()? {
        CONTEXT_PLAIN => CloneFinalize::Plain,
        CONTEXT_NEW_PARTITION => CloneFinalize::NewPartition(read_new_partition_finalize(&mut cursor)?),
        CONTEXT_EXISTING_PARTITION => {
            let dest_partition_number = cursor.u32()?;
            CloneFinalize::ExistingPartition(ExistingPartitionFinalize {
                dest_partition_number,
            })
        }
        other => {
            return Err(Error::Operation(format!(
                "unknown clone context kind {other}"
            )));
        }
    };
    if cursor.offset != bytes.len() {
        return Err(Error::Operation("trailing data in clone context".into()));
    }
    Ok(CloneContext { source, finalize })
}

struct SourcePartitionDescriptor {
    offset_bytes: u64,
    size_bytes: u64,
    gpt_type_guid: Option<[u8; 16]>,
    attributes: u64,
    name: String,
    mbr_type: Option<u8>,
    boot_indicator: u8,
    logical: bool,
}

fn source_partition_descriptor(
    table: &TableModel,
    number: u32,
    sector_size: u32,
) -> Result<SourcePartitionDescriptor> {
    let ss = sector_size as u64;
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
            Ok(SourcePartitionDescriptor {
                offset_bytes: entry.first_lba * ss,
                size_bytes: (entry.last_lba - entry.first_lba + 1) * ss,
                gpt_type_guid: Some(entry.type_guid),
                attributes: entry.attributes,
                name: entry.name.clone(),
                mbr_type: None,
                boot_indicator: 0,
                logical: false,
            })
        }
        TableModel::Mbr(model) => {
            if number >= 5 {
                let logical = model
                    .logicals
                    .get((number - 5) as usize)
                    .ok_or_else(|| {
                        Error::Operation(format!("la partición lógica {number} no existe"))
                    })?;
                Ok(SourcePartitionDescriptor {
                    offset_bytes: logical.first_lba() * ss,
                    size_bytes: logical.entry.sector_count as u64 * ss,
                    gpt_type_guid: None,
                    attributes: 0,
                    name: String::new(),
                    mbr_type: Some(logical.entry.partition_type),
                    boot_indicator: logical.entry.boot_indicator,
                    logical: true,
                })
            } else {
                if number == 0 {
                    return Err(Error::Operation(
                        "el número de partición debe ser >= 1".into(),
                    ));
                }
                let entry = model
                    .raw
                    .entries
                    .get((number - 1) as usize)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| Error::Operation(format!("la partición {number} no existe")))?;
                if mbr::is_extended_type(entry.partition_type) {
                    return Err(Error::Operation(
                        "no se puede clonar la partición extendida; cloná sus particiones lógicas"
                            .into(),
                    ));
                }
                Ok(SourcePartitionDescriptor {
                    offset_bytes: entry.start_lba as u64 * ss,
                    size_bytes: entry.sector_count as u64 * ss,
                    gpt_type_guid: None,
                    attributes: 0,
                    name: String::new(),
                    mbr_type: Some(entry.partition_type),
                    boot_indicator: entry.boot_indicator,
                    logical: false,
                })
            }
        }
    }
}

struct CloneBlueprint {
    source_offset: u64,
    source_size: u64,
    dest_offset: u64,
    dest_size: u64,
    dest_partition_number: u32,
    sector_size: u32,
    finalize: CloneFinalize,
}

fn plan_clone_blueprint(
    source_device: &mut dyn BlockDevice,
    source_partition: u32,
    dest_device: &mut dyn BlockDevice,
    target: &ClonePartitionTarget,
    same_location: bool,
) -> Result<CloneBlueprint> {
    let source_ss = source_device.sector_size();
    let dest_ss = dest_device.sector_size();
    if source_ss != dest_ss {
        return Err(Error::Operation(format!(
            "los dispositivos origen y destino tienen tamaños de sector distintos ({source_ss} y {dest_ss}); el clonado sector a sector requiere el mismo tamaño"
        )));
    }
    let sector_size = dest_ss;
    let ss = sector_size as u64;
    let source_table = TableModel::read_from(source_device)?;
    let ident = source_partition_descriptor(&source_table, source_partition, sector_size)?;
    let dest_table = TableModel::read_from(dest_device)?;
    let total_sectors = dest_device.size_bytes() / ss;

    match target {
        ClonePartitionTarget::New { name } => {
            let dest_is_mbr = matches!(dest_table, TableModel::Mbr(_));
            let options = CreatePartitionOptions {
                size_bytes: ident.size_bytes,
                name: Some(name.clone().unwrap_or_else(|| ident.name.clone())),
                alignment_bytes: DEFAULT_ALIGNMENT_BYTES,
                gpt_type_guid: ident.gpt_type_guid,
                mbr_type: Some(ident.mbr_type.unwrap_or(DEFAULT_MBR_TYPE)),
                logical: dest_is_mbr && ident.logical,
            };
            let placement =
                plan_partition_placement(&dest_table, total_sectors, sector_size, &options)?;
            let dest_offset = placement.first_lba * ss;
            let dest_size = (placement.last_lba - placement.first_lba + 1) * ss;
            let gpt_type_guid = ident.gpt_type_guid.unwrap_or_else(table::default_gpt_type);
            let unique_guid = if matches!(dest_table, TableModel::Gpt(_)) {
                table::new_guid()
            } else {
                [0u8; 16]
            };
            let finalize = CloneFinalize::NewPartition(NewPartitionFinalize {
                placement,
                gpt_type_guid,
                unique_guid,
                attributes: ident.attributes,
                name: name.clone().unwrap_or_else(|| ident.name.clone()),
                mbr_type: ident.mbr_type.unwrap_or(DEFAULT_MBR_TYPE),
                boot_indicator: ident.boot_indicator,
            });
            Ok(CloneBlueprint {
                source_offset: ident.offset_bytes,
                source_size: ident.size_bytes,
                dest_offset,
                dest_size,
                dest_partition_number: placement.number,
                sector_size,
                finalize,
            })
        }
        ClonePartitionTarget::Existing { partition_number } => {
            let dest = dest_table
                .partitions(sector_size)
                .into_iter()
                .find(|partition| partition.number == *partition_number)
                .ok_or_else(|| {
                    Error::Operation(format!("la partición destino {partition_number} no existe"))
                })?;
            if let Some(hex) = dest.type_id.strip_prefix("0x")
                && let Ok(kind) = u8::from_str_radix(hex, 16)
                && mbr::is_extended_type(kind)
            {
                return Err(Error::Operation(
                    "no se puede clonar sobre la partición extendida; elige una partición de datos"
                        .into(),
                ));
            }
            if same_location && dest.offset_bytes == ident.offset_bytes {
                return Err(Error::Operation(
                    "la partición destino es la misma que la partición origen".into(),
                ));
            }
            if dest.size_bytes < ident.size_bytes {
                return Err(Error::Operation(format!(
                    "la partición destino ({}) es más pequeña que la partición origen ({})",
                    dest.size_bytes, ident.size_bytes
                )));
            }
            let finalize = CloneFinalize::ExistingPartition(ExistingPartitionFinalize {
                dest_partition_number: dest.number,
            });
            Ok(CloneBlueprint {
                source_offset: ident.offset_bytes,
                source_size: ident.size_bytes,
                dest_offset: dest.offset_bytes,
                dest_size: dest.size_bytes,
                dest_partition_number: dest.number,
                sector_size,
                finalize,
            })
        }
    }
}

pub(crate) fn open_source_location(location: &CloneLocation) -> Result<Box<dyn BlockDevice>> {
    open_source_location_with_mode(location, false, None)
}

/// Opens a source device for reading. When `lock_physical` is true, physical
/// disks have their volumes locked and dismounted for consistent raw reads,
/// except when `unlocked_disk` names a disk already locked by the caller.
pub(crate) fn open_source_location_with_mode(
    location: &CloneLocation,
    lock_physical: bool,
    unlocked_disk: Option<u32>,
) -> Result<Box<dyn BlockDevice>> {
    match location {
        CloneLocation::Physical(index) => {
            if lock_physical && unlocked_disk != Some(*index) {
                Ok(Box::new(PhysicalDiskDevice::open_read_only_locked(*index)?))
            } else {
                Ok(Box::new(PhysicalDiskDevice::open_read_only(*index)?))
            }
        }
        CloneLocation::Image(path) => Ok(Box::new(ImageDevice::open(path, IMAGE_SECTOR_SIZE)?)),
    }
}

fn open_partition_source_for_clone(
    source_location: &CloneLocation,
    source_partition: u32,
    unlocked_disk: Option<u32>,
) -> Result<Box<dyn BlockDevice>> {
    match open_source_location_with_mode(source_location, true, unlocked_disk) {
        Ok(device) => Ok(device),
        Err(primary) => {
            if unlocked_disk.is_some() {
                return Err(primary);
            }
            if let CloneLocation::Physical(disk_index) = source_location {
                let mut reader = PhysicalDiskDevice::open_read_only(*disk_index)?;
                let sector_size = reader.sector_size();
                let table = TableModel::read_from(&mut reader)?;
                let descriptor =
                    source_partition_descriptor(&table, source_partition, sector_size)?;
                drop(reader);
                match crate::vss::VssPartitionDevice::open(
                    *disk_index,
                    descriptor.offset_bytes,
                    descriptor.size_bytes,
                ) {
                    Ok(device) => Ok(Box::new(device)),
                    Err(vss_err) => Err(Error::Operation(format!(
                        "{primary}; además falló el snapshot VSS: {vss_err}"
                    ))),
                }
            } else {
                Err(primary)
            }
        }
    }
}

fn open_disk_source_for_clone(source_location: &CloneLocation) -> Result<Box<dyn BlockDevice>> {
    match open_source_location_with_mode(source_location, true, None) {
        Ok(device) => Ok(device),
        Err(primary) => {
            if let CloneLocation::Physical(disk_index) = source_location {
                match crate::vss::VssDiskDevice::open(*disk_index) {
                    Ok(device) => Ok(Box::new(device)),
                    Err(vss_err) => Err(Error::Operation(format!(
                        "{primary}; además falló el snapshot VSS: {vss_err}"
                    ))),
                }
            } else {
                Err(primary)
            }
        }
    }
}

fn open_recovery_source(
    source_location: &CloneLocation,
    dest_disk: Option<u32>,
    source_offset: u64,
    total_bytes: u64,
) -> Result<Box<dyn BlockDevice>> {
    match open_source_location_with_mode(source_location, true, dest_disk) {
        Ok(device) => Ok(device),
        Err(primary) => {
            if let CloneLocation::Physical(disk_index) = source_location
                && dest_disk != Some(*disk_index)
            {
                match crate::vss::VssPartitionDevice::open(*disk_index, source_offset, total_bytes) {
                    Ok(device) => Ok(Box::new(device)),
                    Err(vss_err) => Err(Error::Operation(format!(
                        "{primary}; además falló el snapshot VSS: {vss_err}"
                    ))),
                }
            } else {
                Err(primary)
            }
        }
    }
}

fn run_copy_plan(
    source: &mut dyn BlockDevice,
    dest: &mut dyn BlockDevice,
    plan: &mut CopyPlan,
    plan_path: &Path,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<bool> {
    run_copy_plan_internal(source, dest, plan, plan_path, progress, cancel, None)
}

#[allow(clippy::too_many_arguments)]
fn run_copy_plan_internal(
    source: &mut dyn BlockDevice,
    dest: &mut dyn BlockDevice,
    plan: &mut CopyPlan,
    plan_path: &Path,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
    mut source_hasher: Option<&mut Sha256>,
) -> Result<bool> {
    while plan.next_chunk < plan.total_chunks {
        if cancel() {
            return Ok(false);
        }
        let index = plan.next_chunk;
        let (start, len) = plan.chunk_range(index);
        let mut buffer = vec![0u8; len];
        source.read_at(plan.source_offset + start, &mut buffer)?;
        if let Some(hasher) = source_hasher.as_deref_mut() {
            hasher.update(&buffer);
        }
        dest.write_at(plan.dest_offset + start, &buffer)?;
        dest.flush()?;
        plan.next_chunk += 1;
        plan.save_atomic(plan_path)?;
        let completed = (plan.next_chunk * plan.chunk_size).min(plan.total_bytes);
        progress(completed, plan.total_bytes);
    }
    Ok(true)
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

fn hex_digest(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn finalize_digest(hasher: Sha256) -> [u8; 32] {
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn verify_copy(
    source: &mut dyn BlockDevice,
    dest: &mut dyn BlockDevice,
    plan: &CopyPlan,
    cancel: &dyn Fn() -> bool,
) -> Result<[u8; 32]> {
    let source_hash = sha256_range(
        source,
        plan.source_offset,
        plan.total_bytes,
        plan.chunk_size,
        cancel,
    )?;
    verify_copy_with_digest(source, dest, plan, source_hash, cancel)
}

fn verify_copy_with_digest(
    source: &mut dyn BlockDevice,
    dest: &mut dyn BlockDevice,
    plan: &CopyPlan,
    source_hash: [u8; 32],
    cancel: &dyn Fn() -> bool,
) -> Result<[u8; 32]> {
    let dest_hash = sha256_range(
        dest,
        plan.dest_offset,
        plan.total_bytes,
        plan.chunk_size,
        cancel,
    )?;
    if source_hash != dest_hash {
        let first_diff = first_copy_difference(source, dest, plan, cancel)?;
        return Err(Error::Operation(format!(
            "la verificación del clonado falló: hash origen {} != hash destino {} (primer byte distinto en offset relativo {})",
            hex_digest(&source_hash),
            hex_digest(&dest_hash),
            first_diff
                .map(|offset| offset.to_string())
                .unwrap_or_else(|| "desconocido".into())
        )));
    }
    Ok(source_hash)
}

fn first_copy_difference(
    source: &mut dyn BlockDevice,
    dest: &mut dyn BlockDevice,
    plan: &CopyPlan,
    cancel: &dyn Fn() -> bool,
) -> Result<Option<u64>> {
    let chunk_size = plan.chunk_size as usize;
    let mut source_buf = vec![0u8; chunk_size];
    let mut dest_buf = vec![0u8; chunk_size];
    let mut done = 0u64;
    while done < plan.total_bytes {
        if cancel() {
            return Err(Error::Operation("operación cancelada".into()));
        }
        let len = (plan.total_bytes - done).min(chunk_size as u64) as usize;
        source.read_at(plan.source_offset + done, &mut source_buf[..len])?;
        dest.read_at(plan.dest_offset + done, &mut dest_buf[..len])?;
        if let Some(index) = source_buf[..len]
            .iter()
            .zip(&dest_buf[..len])
            .position(|(a, b)| a != b)
        {
            return Ok(Some(done + index as u64));
        }
        done += len as u64;
    }
    Ok(None)
}

fn clone_entry_present(table: &TableModel, fin: &NewPartitionFinalize) -> bool {
    match table {
        TableModel::Gpt(model) => model.entries.iter().any(|slot| {
            slot.as_ref().is_some_and(|entry| {
                entry.unique_guid == fin.unique_guid
                    || (entry.first_lba == fin.placement.first_lba
                        && entry.last_lba == fin.placement.last_lba)
            })
        }),
        TableModel::Mbr(model) => {
            if fin.placement.logical {
                model.logicals.iter().any(|logical| {
                    logical.ebr_lba == fin.placement.ebr_lba
                        && logical.first_lba() == fin.placement.first_lba
                })
            } else {
                let count = fin.placement.last_lba - fin.placement.first_lba + 1;
                model.raw.entries.iter().any(|slot| {
                    slot.is_some_and(|entry| {
                        entry.start_lba as u64 == fin.placement.first_lba
                            && entry.sector_count as u64 == count
                    })
                })
            }
        }
    }
}

fn insert_clone_entry(table: &mut TableModel, fin: &NewPartitionFinalize) -> Result<()> {
    let count = fin.placement.last_lba - fin.placement.first_lba + 1;
    match table {
        TableModel::Gpt(model) => {
            if fin.placement.slot >= model.entries.len() {
                return Err(Error::Operation(
                    "el slot GPT planificado para el clon está fuera de rango".into(),
                ));
            }
            model.entries[fin.placement.slot] = Some(GptEntry {
                type_guid: fin.gpt_type_guid,
                unique_guid: fin.unique_guid,
                first_lba: fin.placement.first_lba,
                last_lba: fin.placement.last_lba,
                attributes: fin.attributes,
                name: fin.name.clone(),
            });
        }
        TableModel::Mbr(model) => {
            if fin.placement.logical {
                let relative_start = fin
                    .placement
                    .first_lba
                    .checked_sub(fin.placement.ebr_lba)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| {
                        Error::Operation(
                            "desplazamiento relativo de la partición lógica clonada fuera de rango"
                                .into(),
                        )
                    })?;
                let mut entry =
                    MbrEntry::new_lba(fin.mbr_type, relative_start, count as u32);
                entry.boot_indicator = fin.boot_indicator;
                let index = fin.placement.slot.min(model.logicals.len());
                model.logicals.insert(
                    index,
                    MbrLogicalPartition {
                        ebr_lba: fin.placement.ebr_lba,
                        entry,
                    },
                );
            } else {
                if fin.placement.slot >= 4 {
                    return Err(Error::Operation(
                        "el slot MBR planificado para el clon está fuera de rango".into(),
                    ));
                }
                let mut entry = MbrEntry::new_lba(
                    fin.mbr_type,
                    fin.placement.first_lba as u32,
                    count as u32,
                );
                entry.boot_indicator = fin.boot_indicator;
                model.raw.entries[fin.placement.slot] = Some(entry);
            }
        }
    }
    Ok(())
}

/// Inserts a planned new partition entry if it is not already present and
/// flushes the partition table under the engine's journaled session.
pub(crate) fn finalize_new_partition_entry(
    engine: &mut DiskEngine<'_>,
    fin: &NewPartitionFinalize,
) -> Result<u32> {
    if !clone_entry_present(&engine.table, fin) {
        insert_clone_entry(&mut engine.table, fin)?;
    }
    engine.flush_table()?;
    Ok(fin.placement.number)
}

fn finalize_clone(
    engine: &mut DiskEngine<'_>,
    plan: &CopyPlan,
    finalize: &CloneFinalize,
) -> Result<u32> {
    match finalize {
        CloneFinalize::Plain => {
            // Plain copies (disk clone segments) keep the source partition
            // offset and size, so boot sectors need no fixup; also this runs
            // while a blank destination may not have a partition table yet.
            Ok(0)
        }
        CloneFinalize::NewPartition(fin) => {
            let present = clone_entry_present(&engine.table, fin);
            if !present {
                insert_clone_entry(&mut engine.table, fin)?;
            }
            engine.patch_boot_sectors(plan.dest_offset, plan.total_bytes)?;
            engine.flush_table()?;
            Ok(fin.placement.number)
        }
        CloneFinalize::ExistingPartition(fin) => {
            engine.patch_boot_sectors(plan.dest_offset, plan.total_bytes)?;
            Ok(fin.dest_partition_number)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn clone_partition_on_devices(
    source: &mut dyn BlockDevice,
    source_partition_number: u32,
    dest: &mut dyn BlockDevice,
    journal_path: &Path,
    source_location: &CloneLocation,
    dest_location: &CloneLocation,
    target: ClonePartitionTarget,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<ClonePartitionReport> {
    let same_location = locations_equal(source_location, dest_location);
    let blueprint = plan_clone_blueprint(
        source,
        source_partition_number,
        dest,
        &target,
        same_location,
    )?;
    let chunk_size =
        ((1024 * 1024 / blueprint.sector_size as usize).max(1) * blueprint.sector_size as usize)
            as u64;
    let context = encode_context(&CloneContext {
        source: source_location.clone(),
        finalize: blueprint.finalize.clone(),
    });
    let mut plan = CopyPlan::new(
        blueprint.source_offset,
        blueprint.dest_offset,
        blueprint.source_size,
        blueprint.sector_size,
        chunk_size,
        context,
    )?;
    let plan_path = copy_plan_path(journal_path);
    if plan_path.exists() {
        return Err(Error::Operation(
            "ya existe un plan de clonado pendiente para este destino; abre o recupera el destino antes de iniciar otro clonado"
                .into(),
        ));
    }
    plan.save_atomic(&plan_path)?;
    let outcome = (|| -> Result<String> {
        let fresh_copy = plan.next_chunk == 0;
        let mut source_hasher = Sha256::new();
        let completed = if fresh_copy {
            run_copy_plan_internal(
                source,
                dest,
                &mut plan,
                &plan_path,
                progress,
                cancel,
                Some(&mut source_hasher),
            )?
        } else {
            run_copy_plan(source, dest, &mut plan, &plan_path, progress, cancel)?
        };
        if !completed {
            return Err(Error::Operation("operación cancelada".into()));
        }
        // A live VSS snapshot can expose volatile free-space blocks whose
        // shadow storage changes while the copy runs; for a fresh copy verify
        // the destination against the bytes actually read from the source
        // instead of re-reading the live snapshot.
        let digest = if fresh_copy {
            let source_hash = finalize_digest(source_hasher);
            verify_copy_with_digest(source, dest, &plan, source_hash, cancel)?
        } else {
            verify_copy(source, dest, &plan, cancel)?
        };
        let mut engine = DiskEngine::open(dest, Some(journal_path.to_path_buf()))?;
        finalize_clone(&mut engine, &plan, &blueprint.finalize)?;
        engine.commit()?;
        Ok(hex_digest(&digest))
    })();
    match outcome {
        Ok(hash) => {
            let _ = std::fs::remove_file(&plan_path);
            Ok(ClonePartitionReport {
                source_partition: source_partition_number,
                dest_partition: blueprint.dest_partition_number,
                bytes_copied: blueprint.source_size,
                sha256: hash,
            })
        }
        Err(err) => {
            let _ = std::fs::remove_file(&plan_path);
            Err(err)
        }
    }
}

/// Clones a partition between two locations (physical disks or images).
///
/// The destination can receive a new partition in the first fitting free
/// region or overwrite an existing partition. Data is copied in chunks with a
/// resumable plan, verified with SHA-256, and filesystem boot sectors are
/// updated for the destination offset before the partition table entry is
/// committed under the journal.
pub fn clone_partition_between_locations(
    source_location: &CloneLocation,
    source_partition_number: u32,
    dest_location: &CloneLocation,
    target: ClonePartitionTarget,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<ClonePartitionReport> {
    match dest_location {
        CloneLocation::Image(path) => {
            let mut dest = ImageDevice::open(path, IMAGE_SECTOR_SIZE)?;
            let journal = image_journal_path(path);
            let _ = crate::plan::recover_table_and_move(&mut dest, &journal)?;
            recover_clone_plan(&mut dest, &journal)?;
            let mut source =
                open_partition_source_for_clone(source_location, source_partition_number, None)?;
            clone_partition_on_devices(
                &mut *source,
                source_partition_number,
                &mut dest,
                &journal,
                source_location,
                dest_location,
                target,
                progress,
                cancel,
            )
        }
        CloneLocation::Physical(disk_index) => {
            let mut dest = PhysicalDiskDevice::open(*disk_index)?;
            let journal = default_journal_path(*disk_index);
            let _ = crate::plan::recover_table_and_move(&mut dest, &journal)?;
            recover_clone_plan_for_disk(&mut dest, &journal, *disk_index)?;
            let unlocked_disk =
                locations_equal(source_location, dest_location).then_some(*disk_index);
            let mut source = open_partition_source_for_clone(
                source_location,
                source_partition_number,
                unlocked_disk,
            )?;
            let report = clone_partition_on_devices(
                &mut *source,
                source_partition_number,
                &mut dest,
                &journal,
                source_location,
                dest_location,
                target,
                progress,
                cancel,
            )?;
            dest.release_volume_locks();
            dest.update_properties()?;
            Ok(report)
        }
    }
}

/// Previews the geometry of a partition clone without modifying either device.
pub fn preview_clone_partition(
    source_location: &CloneLocation,
    source_partition_number: u32,
    dest_location: &CloneLocation,
    target: &ClonePartitionTarget,
) -> Result<ClonePreview> {
    let mut source = open_source_location(source_location)?;
    let mut dest = open_source_location(dest_location)?;
    let same_location = locations_equal(source_location, dest_location);
    let blueprint = plan_clone_blueprint(
        &mut *source,
        source_partition_number,
        &mut *dest,
        target,
        same_location,
    )?;
    Ok(ClonePreview {
        source_partition: source_partition_number,
        source_offset_bytes: blueprint.source_offset,
        source_size_bytes: blueprint.source_size,
        dest_partition: blueprint.dest_partition_number,
        dest_offset_bytes: blueprint.dest_offset,
        dest_size_bytes: blueprint.dest_size,
        new_partition: matches!(blueprint.finalize, CloneFinalize::NewPartition(_)),
    })
}

/// Completes an interrupted partition clone whose copy plan is still on disk.
///
/// `dest` must be the destination device and `journal_path` its journal path.
/// Returns `true` when a pending clone plan was recovered.
pub fn recover_clone_plan(dest: &mut dyn BlockDevice, journal_path: &Path) -> Result<bool> {
    recover_clone_plan_internal(dest, journal_path, None)
}

/// Like [`recover_clone_plan`], naming the physical destination disk so a
/// pending same-disk partition clone does not try to lock its volumes twice.
pub(crate) fn recover_clone_plan_for_disk(
    dest: &mut dyn BlockDevice,
    journal_path: &Path,
    dest_disk: u32,
) -> Result<bool> {
    recover_clone_plan_internal(dest, journal_path, Some(dest_disk))
}

fn recover_clone_plan_internal(
    dest: &mut dyn BlockDevice,
    journal_path: &Path,
    dest_disk: Option<u32>,
) -> Result<bool> {
    let plan_path = copy_plan_path(journal_path);
    if !plan_path.exists() {
        return Ok(false);
    }
    let mut plan = CopyPlan::load(&plan_path)?;
    let context = decode_context(&plan.context)?;
    let mut source = open_recovery_source(
        &context.source,
        dest_disk,
        plan.source_offset,
        plan.total_bytes,
    )?;
    let mut noop = |_done: u64, _total: u64| {};
    let cancel = || false;
    let completed = run_copy_plan(
        &mut *source,
        dest,
        &mut plan,
        &plan_path,
        &mut noop,
        &cancel,
    )?;
    if !completed {
        return Err(Error::Operation("operación cancelada".into()));
    }
    verify_copy(&mut *source, dest, &plan, &cancel)?;
    drop(source);
    if matches!(context.finalize, CloneFinalize::Plain) {
        // Disk clone segments have no table metadata to finalize; the disk
        // clone manifest writes the destination table after all segments.
        let _ = std::fs::remove_file(&plan_path);
        return Ok(true);
    }
    let mut engine = DiskEngine::open(dest, Some(journal_path.to_path_buf()))?;
    finalize_clone(&mut engine, &plan, &context.finalize)?;
    engine.commit()?;
    let _ = std::fs::remove_file(&plan_path);
    Ok(true)
}

/// Result of a completed whole-disk clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneDiskReport {
    pub partitions_copied: usize,
    pub bytes_copied: u64,
    pub sha256: String,
}

/// Relative weight used to distribute clone expansion/reduction among
/// resizable partitions. A zero weight leaves the partition at source size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneDiskPartitionShare {
    pub partition_number: u32,
    pub weight: u64,
}

/// Options controlling how a whole-disk clone adapts partitions to the
/// destination size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneDiskResizeOptions {
    /// Resize eligible data partitions to use the destination capacity.
    pub resize_partitions: bool,
    /// Optional per-partition weights; empty means proportional to source size.
    pub shares: Vec<CloneDiskPartitionShare>,
}

impl Default for CloneDiskResizeOptions {
    fn default() -> Self {
        Self {
            resize_partitions: true,
            shares: Vec::new(),
        }
    }
}

/// Per-partition source/target geometry for a whole-disk clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneDiskPartitionLayout {
    pub partition_number: u32,
    pub name: Option<String>,
    pub type_id: String,
    pub type_name: Option<String>,
    pub resizable: bool,
    pub source_offset_bytes: u64,
    pub source_size_bytes: u64,
    pub target_offset_bytes: u64,
    pub target_size_bytes: u64,
    pub delta_bytes: i64,
    pub filesystem: String,
    pub resize_issue: Option<String>,
}

/// Geometry preview for a whole-disk clone without writing to the devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneDiskPreview {
    pub partitions: usize,
    pub bytes_copied: u64,
    pub source_size_bytes: u64,
    pub dest_size_bytes: u64,
    pub new_ids: bool,
    /// True when the source disk contains an EFI System Partition or an MBR
    /// active/ESP partition, so regenerating identifiers can break booting.
    pub boot_partitions: bool,
    /// Signed total space added (positive) or removed (negative) from the
    /// resized partitions.
    pub resize_bytes: i64,
    pub layout: Vec<CloneDiskPartitionLayout>,
}

const DISK_CLONE_MAGIC: &[u8; 8] = b"PWDCLN02";
const DISK_CLONE_MAGIC_V1: &[u8; 8] = b"PWDCLN01";

#[derive(Debug, Clone)]
struct DiskCloneSegment {
    source_offset: u64,
    dest_offset: u64,
    source_size: u64,
    dest_size: u64,
    copy_size: u64,
}

/// Virtual view of a cloned partition during a filesystem shrink: bytes below
/// the target size are read from the destination prefix (already copied),
/// bytes beyond it are read from the source partition, and writes are limited
/// to the destination target size.
struct CloneShrinkDevice<'a> {
    source: &'a mut dyn BlockDevice,
    dest: &'a mut dyn BlockDevice,
    source_offset: u64,
    dest_offset: u64,
    source_size: u64,
    dest_size: u64,
    sector_size: u32,
}

impl BlockDevice for CloneShrinkDevice<'_> {
    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn size_bytes(&self) -> u64 {
        self.source_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.source_size)
        {
            return Err(Error::Operation("clone shrink read out of bounds".into()));
        }
        if offset < self.dest_size {
            let prefix_len = buf.len().min((self.dest_size - offset) as usize);
            self.dest.read_at(
                self.dest_offset + offset,
                &mut buf[..prefix_len],
            )?;
            if prefix_len < buf.len() {
                let tail_offset = self.dest_size;
                self.source.read_at(
                    self.source_offset + tail_offset,
                    &mut buf[prefix_len..],
                )?;
            }
        } else {
            self.source
                .read_at(self.source_offset + offset, buf)?;
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.dest_size)
        {
            return Err(Error::Operation(
                "clone shrink attempted to write beyond the target partition".into(),
            ));
        }
        self.dest.write_at(self.dest_offset + offset, buf)
    }

    fn flush(&mut self) -> Result<()> {
        self.dest.flush()
    }
}

fn clone_fs_journal_path(journal_path: &Path) -> PathBuf {
    let name = journal_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("clone");
    journal_path.with_file_name(format!("{name}.clonefs.journal"))
}

fn cleanup_clone_fs_temp(journal_path: &Path) {
    let _ = std::fs::remove_file(journal_path);
    crate::grow_plan::remove_plan_files(journal_path);
    let _ = std::fs::remove_file(crate::fs::fat_relocate::plan_path(journal_path));
    let _ = std::fs::remove_file(journal_path.with_extension("fatconvmeta"));
}

fn patch_cloned_boot_sectors(
    dest: &mut dyn BlockDevice,
    segment: &DiskCloneSegment,
    partition_size_bytes: u64,
    journal_path: &Path,
) -> Result<()> {
    let sector_size = dest.sector_size();
    let mut session = WriteSession::begin(dest, Some(journal_path.to_path_buf()))?;
    crate::engine::patch_moved_filesystem_boot_sectors(
        &mut session,
        sector_size,
        segment.dest_offset,
        partition_size_bytes,
        segment.dest_offset / u64::from(sector_size),
    )?;
    session.commit()
}

fn resize_cloned_segment_filesystem(
    source: &mut dyn BlockDevice,
    dest: &mut dyn BlockDevice,
    segment: &DiskCloneSegment,
    journal_path: &Path,
) -> Result<()> {
    let sector_size = source.sector_size();
    let mut boot = vec![0u8; sector_size as usize];
    source.read_at(segment.source_offset, &mut boot)?;
    let boot512 = &boot[..512.min(boot.len())];
    let kind = crate::fs::detect(boot512);
    let moved = segment.dest_offset != segment.source_offset;
    let resized = segment.dest_size != segment.source_size;

    if !resized {
        if moved {
            let temp = clone_fs_journal_path(journal_path);
            cleanup_clone_fs_temp(&temp);
            let result = patch_cloned_boot_sectors(
                dest,
                segment,
                segment.dest_size,
                &temp,
            );
            cleanup_clone_fs_temp(&temp);
            result?;
        }
        return Ok(());
    }

    let temp = clone_fs_journal_path(journal_path);
    cleanup_clone_fs_temp(&temp);
    let result = (|| -> Result<()> {
        if segment.dest_size > segment.source_size {
            match kind {
                crate::fs::FilesystemKind::Fat => {
                    crate::service::grow_fat_filesystem_on_device(
                        dest,
                        segment.dest_offset,
                        segment.dest_size,
                        boot512,
                        &temp,
                    )?;
                    if moved {
                        patch_cloned_boot_sectors(
                            dest,
                            segment,
                            segment.dest_size,
                            &temp,
                        )?;
                    }
                }
                crate::fs::FilesystemKind::ExFat => {
                    crate::service::grow_exfat_filesystem_on_device(
                        dest,
                        segment.dest_offset,
                        segment.dest_size,
                        boot512,
                        &temp,
                    )?;
                    if moved {
                        patch_cloned_boot_sectors(
                            dest,
                            segment,
                            segment.dest_size,
                            &temp,
                        )?;
                    }
                }
                crate::fs::FilesystemKind::Ntfs => {
                    // Keep hidden sectors correct at the copied location; the
                    // NTFS volume itself is extended after the table commit
                    // when the destination is a physical disk.
                    if moved {
                        patch_cloned_boot_sectors(
                            dest,
                            segment,
                            segment.source_size,
                            &temp,
                        )?;
                    }
                }
                _ => {}
            }
            return Ok(());
        }

        match kind {
            crate::fs::FilesystemKind::Fat => {
                {
                    let mut view = CloneShrinkDevice {
                        source,
                        dest,
                        source_offset: segment.source_offset,
                        dest_offset: segment.dest_offset,
                        source_size: segment.source_size,
                        dest_size: segment.dest_size,
                        sector_size,
                    };
                    crate::service::shrink_fat_filesystem_on_device(
                        &mut view,
                        0,
                        segment.dest_size,
                        boot512,
                        &temp,
                    )?;
                }
                if moved {
                    patch_cloned_boot_sectors(
                        dest,
                        segment,
                        segment.dest_size,
                        &temp,
                    )?;
                }
            }
            crate::fs::FilesystemKind::ExFat => {
                {
                    let mut view = CloneShrinkDevice {
                        source,
                        dest,
                        source_offset: segment.source_offset,
                        dest_offset: segment.dest_offset,
                        source_size: segment.source_size,
                        dest_size: segment.dest_size,
                        sector_size,
                    };
                    crate::service::shrink_exfat_filesystem_on_device(
                        &mut view,
                        0,
                        segment.dest_size,
                        boot512,
                        &temp,
                    )?;
                }
                if moved {
                    patch_cloned_boot_sectors(
                        dest,
                        segment,
                        segment.dest_size,
                        &temp,
                    )?;
                }
            }
            crate::fs::FilesystemKind::Ntfs
            | crate::fs::FilesystemKind::BitLocker
            | crate::fs::FilesystemKind::Refs
            | crate::fs::FilesystemKind::Ext => {
                return Err(Error::Unsupported(format!(
                    "no se puede reducir automáticamente el sistema de archivos {} durante el clonado; reduce la partición desde Windows antes de clonar",
                    kind.label()
                )));
            }
            crate::fs::FilesystemKind::Raw | crate::fs::FilesystemKind::Unknown => {}
        }
        Ok(())
    })();
    cleanup_clone_fs_temp(&temp);
    result
}

#[derive(Debug, Clone)]
struct DiskClonePlan {
    source: CloneLocation,
    sector_size: u32,
    dest_size_bytes: u64,
    table_blob: Vec<u8>,
    segments: Vec<DiskCloneSegment>,
    next_partition: u32,
}

impl DiskClonePlan {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(DISK_CLONE_MAGIC);
        push_location(&mut bytes, &self.source);
        bytes.extend_from_slice(&self.sector_size.to_le_bytes());
        bytes.extend_from_slice(&self.dest_size_bytes.to_le_bytes());
        bytes.extend_from_slice(&(self.table_blob.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&self.table_blob);
        bytes.extend_from_slice(&(self.segments.len() as u32).to_le_bytes());
        for segment in &self.segments {
            bytes.extend_from_slice(&segment.source_offset.to_le_bytes());
            bytes.extend_from_slice(&segment.dest_offset.to_le_bytes());
            bytes.extend_from_slice(&segment.source_size.to_le_bytes());
            bytes.extend_from_slice(&segment.dest_size.to_le_bytes());
            bytes.extend_from_slice(&segment.copy_size.to_le_bytes());
        }
        bytes.extend_from_slice(&self.next_partition.to_le_bytes());
        let crc = crc32(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 + 4 + 1 + 4 + 8 + 4 + 4 + 4 {
            return Err(Error::Operation("disk clone plan is truncated".into()));
        }
        let magic: [u8; 8] = bytes[..8].try_into().unwrap();
        let legacy_segments = if &magic == DISK_CLONE_MAGIC {
            false
        } else if &magic == DISK_CLONE_MAGIC_V1 {
            true
        } else {
            return Err(Error::Operation("invalid disk clone plan magic".into()));
        };
        let body_len = bytes.len() - 4;
        let stored_crc = u32::from_le_bytes(bytes[body_len..].try_into().unwrap());
        if crc32(&bytes[..body_len]) != stored_crc {
            return Err(Error::Operation("disk clone plan checksum mismatch".into()));
        }
        let mut cursor = Cursor::new(&bytes[..body_len]);
        cursor.take(8)?;
        let source = cursor.location()?;
        let sector_size = cursor.u32()?;
        let dest_size_bytes = cursor.u64()?;
        let table_len = cursor.u32()? as usize;
        let table_blob = cursor.take(table_len)?.to_vec();
        let segment_count = cursor.u32()? as usize;
        let mut segments = Vec::with_capacity(segment_count);
        for _ in 0..segment_count {
            if legacy_segments {
                let offset = cursor.u64()?;
                let size = cursor.u64()?;
                segments.push(DiskCloneSegment {
                    source_offset: offset,
                    dest_offset: offset,
                    source_size: size,
                    dest_size: size,
                    copy_size: size,
                });
            } else {
                let source_offset = cursor.u64()?;
                let dest_offset = cursor.u64()?;
                let source_size = cursor.u64()?;
                let dest_size = cursor.u64()?;
                let copy_size = cursor.u64()?;
                if copy_size == 0
                    || copy_size > source_size
                    || copy_size > dest_size
                    || source_size == 0
                    || dest_size == 0
                {
                    return Err(Error::Operation(
                        "invalid disk clone segment sizes".into(),
                    ));
                }
                segments.push(DiskCloneSegment {
                    source_offset,
                    dest_offset,
                    source_size,
                    dest_size,
                    copy_size,
                });
            }
        }
        let next_partition = cursor.u32()?;
        if cursor.offset != body_len {
            return Err(Error::Operation(
                "trailing data in disk clone plan".into(),
            ));
        }
        if next_partition as usize > segments.len() {
            return Err(Error::Operation(
                "invalid disk clone plan progress".into(),
            ));
        }
        Ok(Self {
            source,
            sector_size,
            dest_size_bytes,
            table_blob,
            segments,
            next_partition,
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

/// Path of the persisted whole-disk clone plan for a journal path.
pub fn disk_clone_plan_path(journal_path: &Path) -> PathBuf {
    journal_path.with_extension("diskclone")
}

fn encode_mbr_entry(out: &mut Vec<u8>, entry: Option<&MbrEntry>) {
    match entry {
        None => out.push(0),
        Some(entry) => {
            out.push(1);
            out.push(entry.boot_indicator);
            out.extend_from_slice(&entry.chs_start);
            out.push(entry.partition_type);
            out.extend_from_slice(&entry.chs_end);
            out.extend_from_slice(&entry.start_lba.to_le_bytes());
            out.extend_from_slice(&entry.sector_count.to_le_bytes());
        }
    }
}

fn decode_mbr_entry(cursor: &mut Cursor<'_>) -> Result<Option<MbrEntry>> {
    match cursor.u8()? {
        0 => Ok(None),
        1 => {
            let boot_indicator = cursor.u8()?;
            let chs_start: [u8; 3] = cursor.take(3)?.try_into().unwrap();
            let partition_type = cursor.u8()?;
            let chs_end: [u8; 3] = cursor.take(3)?.try_into().unwrap();
            let start_lba = cursor.u32()?;
            let sector_count = cursor.u32()?;
            Ok(Some(MbrEntry {
                boot_indicator,
                chs_start,
                partition_type,
                chs_end,
                start_lba,
                sector_count,
            }))
        }
        other => Err(Error::Operation(format!(
            "invalid MBR entry marker {other} in table blob"
        ))),
    }
}

pub(crate) fn encode_table_blob(model: &TableModel) -> Vec<u8> {
    let mut out = Vec::new();
    match model {
        TableModel::Gpt(gpt) => {
            out.push(0);
            out.extend_from_slice(&gpt.header.disk_guid);
            out.extend_from_slice(&(gpt.entries.len() as u32).to_le_bytes());
            for slot in &gpt.entries {
                match slot {
                    None => out.push(0),
                    Some(entry) => {
                        out.push(1);
                        out.extend_from_slice(&entry.type_guid);
                        out.extend_from_slice(&entry.unique_guid);
                        out.extend_from_slice(&entry.first_lba.to_le_bytes());
                        out.extend_from_slice(&entry.last_lba.to_le_bytes());
                        out.extend_from_slice(&entry.attributes.to_le_bytes());
                        out.extend_from_slice(&(entry.name.len() as u32).to_le_bytes());
                        out.extend_from_slice(entry.name.as_bytes());
                    }
                }
            }
        }
        TableModel::Mbr(mbr) => {
            out.push(1);
            out.extend_from_slice(&mbr.raw.disk_signature.to_le_bytes());
            out.extend_from_slice(&mbr.raw.boot_code);
            for slot in &mbr.raw.entries {
                encode_mbr_entry(&mut out, slot.as_ref());
            }
            match mbr.extended_slot {
                Some(slot) => {
                    out.push(1);
                    out.extend_from_slice(&(slot as u32).to_le_bytes());
                }
                None => out.push(0),
            }
            out.extend_from_slice(&(mbr.logicals.len() as u32).to_le_bytes());
            for logical in &mbr.logicals {
                out.extend_from_slice(&logical.ebr_lba.to_le_bytes());
                encode_mbr_entry(&mut out, Some(&logical.entry));
            }
        }
    }
    out
}

pub(crate) fn decode_table_blob(bytes: &[u8], dest_size_bytes: u64, sector_size: u32) -> Result<TableModel> {
    let mut cursor = Cursor::new(bytes);
    match cursor.u8()? {
        0 => {
            let disk_guid = cursor.array16()?;
            let count = cursor.u32()? as usize;
            if count > 4096 {
                return Err(Error::Operation(
                    "too many GPT entries in disk clone plan".into(),
                ));
            }
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                if cursor.u8()? == 0 {
                    entries.push(None);
                    continue;
                }
                let type_guid = cursor.array16()?;
                let unique_guid = cursor.array16()?;
                let first_lba = cursor.u64()?;
                let last_lba = cursor.u64()?;
                let attributes = cursor.u64()?;
                let name_len = cursor.u32()? as usize;
                let name = String::from_utf8(cursor.take(name_len)?.to_vec())
                    .map_err(|_| Error::Operation("invalid GPT name in table blob".into()))?;
                entries.push(Some(GptEntry {
                    type_guid,
                    unique_guid,
                    first_lba,
                    last_lba,
                    attributes,
                    name,
                }));
            }
            if cursor.offset != bytes.len() {
                return Err(Error::Operation("trailing data in GPT table blob".into()));
            }
            let mut model = table::GptModel::format(dest_size_bytes, sector_size)?;
            model.header.disk_guid = disk_guid;
            if entries.len() != model.entries.len() {
                return Err(Error::Operation(
                    "GPT entry count does not match destination geometry".into(),
                ));
            }
            model.entries = entries;
            Ok(TableModel::Gpt(model))
        }
        1 => {
            let disk_signature = cursor.u32()?;
            let boot_code: [u8; 440] = cursor.take(440)?.try_into().unwrap();
            let mut entries = [None; 4];
            for slot in &mut entries {
                *slot = decode_mbr_entry(&mut cursor)?;
            }
            let extended_slot = match cursor.u8()? {
                0 => None,
                1 => Some(cursor.u32()? as usize),
                other => {
                    return Err(Error::Operation(format!(
                        "invalid extended slot marker {other}"
                    )));
                }
            };
            let logical_count = cursor.u32()? as usize;
            let mut logicals = Vec::with_capacity(logical_count);
            for _ in 0..logical_count {
                let ebr_lba = cursor.u64()?;
                let entry = decode_mbr_entry(&mut cursor)?.ok_or_else(|| {
                    Error::Operation("missing logical entry in MBR table blob".into())
                })?;
                logicals.push(MbrLogicalPartition { ebr_lba, entry });
            }
            if cursor.offset != bytes.len() {
                return Err(Error::Operation("trailing data in MBR table blob".into()));
            }
            Ok(TableModel::Mbr(Box::new(table::MbrModel {
                raw: mbr::MbrRaw {
                    boot_code,
                    disk_signature,
                    entries,
                },
                logicals,
                extended_slot,
            })))
        }
        other => Err(Error::Operation(format!(
            "unknown table blob kind {other}"
        ))),
    }
}

pub(crate) fn build_disk_clone_table(
    source: &TableModel,
    dest_size_bytes: u64,
    sector_size: u32,
    new_ids: bool,
) -> Result<TableModel> {
    match source {
        TableModel::Gpt(source_gpt) => {
            let mut target = table::GptModel::format(dest_size_bytes, sector_size)?;
            if !new_ids {
                target.header.disk_guid = source_gpt.header.disk_guid;
            }
            if source_gpt.entries.len() != target.entries.len() {
                return Err(Error::Unsupported(
                    "las tablas GPT con una cantidad de entradas distinta a la estándar no se pueden clonar"
                        .into(),
                ));
            }
            for (index, slot) in source_gpt.entries.iter().enumerate() {
                let Some(entry) = slot else {
                    continue;
                };
                if entry.first_lba < target.header.first_usable_lba
                    || entry.last_lba > target.header.last_usable_lba
                    || entry.first_lba > entry.last_lba
                {
                    return Err(Error::Operation(format!(
                        "la partición {} no entra en el disco destino",
                        index + 1
                    )));
                }
                target.entries[index] = Some(GptEntry {
                    type_guid: entry.type_guid,
                    unique_guid: if new_ids {
                        table::new_guid()
                    } else {
                        entry.unique_guid
                    },
                    first_lba: entry.first_lba,
                    last_lba: entry.last_lba,
                    attributes: entry.attributes,
                    name: entry.name.clone(),
                });
            }
            Ok(TableModel::Gpt(target))
        }
        TableModel::Mbr(source_mbr) => {
            let mut target = source_mbr.clone();
            if new_ids {
                let bytes = table::new_guid();
                let mut signature = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                if signature == 0 {
                    signature = 1;
                }
                target.raw.disk_signature = signature;
            }
            Ok(TableModel::Mbr(target))
        }
    }
}

fn source_has_boot_partitions(table: &TableModel) -> bool {
    match table {
        TableModel::Gpt(gpt) => {
            let esp = crate::partition::gpt::parse_guid("C12A7328-F81F-11D2-BA4B-00A0C93EC93B");
            gpt.entries
                .iter()
                .flatten()
                .any(|entry| Some(entry.type_guid) == esp)
        }
        TableModel::Mbr(mbr) => mbr
            .raw
            .entries
            .iter()
            .flatten()
            .any(|entry| entry.boot_indicator == 0x80 || entry.partition_type == 0xEF),
    }
}

fn gpt_partition_is_resizable(entry: &GptEntry) -> bool {
    let type_id = entry.type_id();
    !matches!(
        type_id.as_str(),
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" // EFI System Partition
            | "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" // Microsoft Reserved
            | "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" // Windows Recovery
            | "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3" // LDM metadata
            | "AF9B60A0-1431-4F62-BC68-3311714A69AD" // LDM data
            | "21686148-6449-6E6F-744E-656564454649" // BIOS Boot Partition
    )
}

fn mbr_partition_is_resizable(entry: &MbrEntry, size_bytes: u64) -> bool {
    if matches!(entry.partition_type, 0x05 | 0x0F | 0x85 | 0xEF | 0x27) {
        return false;
    }
    // A small active MBR partition is typically the bootloader/System Reserved
    // partition; larger active partitions (for example C:) stay resizable.
    if entry.boot_indicator == 0x80 && size_bytes < 1024 * 1024 * 1024 {
        return false;
    }
    true
}

struct LayoutPartition {
    number: u32,
    name: Option<String>,
    type_id: String,
    type_name: Option<String>,
    source_offset: u64,
    source_size: u64,
    resizable: bool,
    target_offset: u64,
    target_size: u64,
}

struct DiskCloneLayout {
    table: TableModel,
    segments: Vec<DiskCloneSegment>,
    layout: Vec<CloneDiskPartitionLayout>,
    resize_bytes: i64,
}

fn plan_disk_clone_layout(
    source_table: &TableModel,
    source_size_bytes: u64,
    dest_size_bytes: u64,
    sector_size: u32,
    new_ids: bool,
    options: &CloneDiskResizeOptions,
) -> Result<DiskCloneLayout> {
    let ss = sector_size as u64;
    let alignment = DEFAULT_ALIGNMENT_BYTES;
    if let TableModel::Gpt(source_gpt) = source_table {
        let target = table::GptModel::format(dest_size_bytes, sector_size)?;
        if source_gpt.entries.len() != target.entries.len() {
            return Err(Error::Unsupported(
                "las tablas GPT con una cantidad de entradas distinta a la estándar no se pueden clonar"
                    .into(),
            ));
        }
    }

    let mut partitions: Vec<LayoutPartition> = Vec::new();
    for partition in source_table.partitions(sector_size) {
        if let Some(hex) = partition.type_id.strip_prefix("0x")
            && let Ok(kind) = u8::from_str_radix(hex, 16)
            && mbr::is_extended_type(kind)
        {
            continue;
        }
        if partition.size_bytes == 0 {
            continue;
        }
        if !partition.offset_bytes.is_multiple_of(ss)
            || !partition.size_bytes.is_multiple_of(ss)
        {
            return Err(Error::Operation(format!(
                "la partición {} no está alineada al tamaño de sector",
                partition.number
            )));
        }
        let end = partition
            .offset_bytes
            .checked_add(partition.size_bytes)
            .ok_or_else(|| Error::Operation("rango de partición desbordado".into()))?;
        if end > source_size_bytes {
            return Err(Error::Operation(format!(
                "la partición {} excede el tamaño del disco origen",
                partition.number
            )));
        }
        let resizable = match source_table {
            TableModel::Gpt(gpt) => gpt
                .entries
                .get(partition.number.saturating_sub(1) as usize)
                .and_then(Option::as_ref)
                .is_some_and(gpt_partition_is_resizable),
            TableModel::Mbr(mbr) => {
                if mbr.extended_slot.is_some() || !mbr.logicals.is_empty() {
                    false
                } else {
                    mbr.raw
                        .entries
                        .get(partition.number.saturating_sub(1) as usize)
                        .and_then(Option::as_ref)
                        .is_some_and(|entry| {
                            mbr_partition_is_resizable(entry, partition.size_bytes)
                        })
                }
            }
        };
        partitions.push(LayoutPartition {
            number: partition.number,
            name: partition.name,
            type_id: partition.type_id,
            type_name: partition.type_name,
            source_offset: partition.offset_bytes,
            source_size: partition.size_bytes,
            resizable,
            target_offset: partition.offset_bytes,
            target_size: partition.size_bytes,
        });
    }
    partitions.sort_by_key(|partition| (partition.source_offset, partition.number));

    let (usable_start, usable_end) = match source_table {
        TableModel::Gpt(_) => {
            let target = table::GptModel::format(dest_size_bytes, sector_size)?;
            (
                target.header.first_usable_lba.saturating_mul(ss),
                target
                    .header
                    .last_usable_lba
                    .saturating_add(1)
                    .saturating_mul(ss)
                    .min(dest_size_bytes),
            )
        }
        TableModel::Mbr(_) => (0, dest_size_bytes),
    };

    let source_layout_end = partitions
        .iter()
        .map(|partition| partition.source_offset + partition.source_size)
        .max()
        .unwrap_or(0);
    let mut resize_bytes = 0i64;
    if options.resize_partitions
        && dest_size_bytes != source_size_bytes
        && partitions.iter().any(|partition| partition.resizable)
    {
        let desired_end = usable_end;
        let (grow, units) = if desired_end > source_layout_end {
            (true, (desired_end - source_layout_end) / alignment)
        } else if desired_end < source_layout_end {
            (
                false,
                (source_layout_end - desired_end).div_ceil(alignment),
            )
        } else {
            (true, 0)
        };
        if units > 0 {
            let mut weights = vec![0u64; partitions.len()];
            let default_weights = options.shares.is_empty();
            for (index, partition) in partitions.iter().enumerate() {
                if !partition.resizable {
                    continue;
                }
                weights[index] = if default_weights {
                    (partition.source_size / alignment).max(1)
                } else {
                    options
                        .shares
                        .iter()
                        .find(|share| share.partition_number == partition.number)
                        .map(|share| share.weight)
                        .unwrap_or(0)
                };
            }
            let total_weight: u64 = weights.iter().sum();
            if total_weight == 0 {
                return Err(Error::Operation(
                    "ninguna partición seleccionada para redimensionar".into(),
                ));
            }
            let mut allocations = vec![0u64; partitions.len()];
            if grow {
                let mut assigned = 0u64;
                for index in 0..partitions.len() {
                    if weights[index] == 0 {
                        continue;
                    }
                    let share =
                        ((units as u128 * weights[index] as u128) / total_weight as u128) as u64;
                    allocations[index] = share;
                    assigned += share;
                }
                let remainder = units - assigned;
                if remainder > 0
                    && let Some(index) = (0..partitions.len())
                        .rev()
                        .find(|&index| weights[index] > 0)
                {
                    allocations[index] += remainder;
                }
            } else {
                let mut caps = vec![0u64; partitions.len()];
                for (index, partition) in partitions.iter().enumerate() {
                    if partition.resizable && weights[index] > 0 {
                        caps[index] = if partition.source_size > alignment {
                            (partition.source_size - alignment) / alignment
                        } else {
                            0
                        };
                    }
                }
                let total_cap: u64 = caps.iter().sum();
                if total_cap < units {
                    return Err(Error::Operation(format!(
                        "el destino es más pequeño y las particiones redimensionables no tienen espacio suficiente para reducir {} bytes",
                        units.saturating_mul(alignment)
                    )));
                }
                let mut remaining = units;
                while remaining > 0 {
                    let active_weight: u64 = (0..partitions.len())
                        .filter(|&index| caps[index] > 0 && weights[index] > 0)
                        .map(|index| weights[index])
                        .sum();
                    if active_weight == 0 {
                        return Err(Error::Operation(
                            "el destino es más pequeño y las particiones redimensionables no tienen espacio suficiente para reducir"
                                .into(),
                        ));
                    }
                    let mut grants = vec![0u64; partitions.len()];
                    let mut granted = 0u64;
                    for index in 0..partitions.len() {
                        if caps[index] == 0 || weights[index] == 0 {
                            continue;
                        }
                        let share = ((remaining as u128 * weights[index] as u128)
                            / active_weight as u128) as u64;
                        let grant = share.min(caps[index]);
                        if grant > 0 {
                            grants[index] = grant;
                            granted += grant;
                        }
                    }
                    if granted == 0
                        && let Some(index) = (0..partitions.len())
                            .find(|&index| caps[index] > 0 && weights[index] > 0)
                    {
                        grants[index] = 1;
                        granted = 1;
                    }
                    for index in 0..partitions.len() {
                        if grants[index] > 0 {
                            allocations[index] += grants[index];
                            caps[index] -= grants[index];
                        }
                    }
                    remaining -= granted;
                }
            }

            let mut prev_source_end = 0u64;
            let mut prev_target_end = 0u64;
            for (index, partition) in partitions.iter_mut().enumerate() {
                let gap = if index == 0 {
                    partition.source_offset
                } else {
                    partition
                        .source_offset
                        .saturating_sub(prev_source_end)
                };
                partition.target_offset = if index == 0 {
                    partition.source_offset
                } else {
                    prev_target_end.saturating_add(gap)
                };
                let delta = allocations[index].saturating_mul(alignment);
                partition.target_size = if grow {
                    partition.source_size.saturating_add(delta)
                } else {
                    partition.source_size.saturating_sub(delta)
                };
                prev_source_end = partition.source_offset + partition.source_size;
                prev_target_end = partition.target_offset + partition.target_size;
            }
            resize_bytes = i64::try_from(
                partitions
                    .iter()
                    .map(|partition| {
                        partition.target_size as i128 - partition.source_size as i128
                    })
                    .sum::<i128>(),
            )
            .unwrap_or(if grow { i64::MAX } else { i64::MIN });
        }
    }

    for partition in &partitions {
        if partition.target_offset < usable_start {
            return Err(Error::Operation(format!(
                "la partición {} queda fuera del área utilizable del disco destino",
                partition.number
            )));
        }
        let target_end = partition
            .target_offset
            .checked_add(partition.target_size)
            .ok_or_else(|| Error::Operation("rango de partición desbordado".into()))?;
        if target_end > usable_end {
            return Err(Error::Operation(format!(
                "la partición {} excede el tamaño del disco destino",
                partition.number
            )));
        }
    }

    let table = match source_table {
        TableModel::Gpt(source_gpt) => {
            let mut target = table::GptModel::format(dest_size_bytes, sector_size)?;
            if !new_ids {
                target.header.disk_guid = source_gpt.header.disk_guid;
            }
            for (index, slot) in source_gpt.entries.iter().enumerate() {
                let Some(entry) = slot else {
                    continue;
                };
                let number = (index + 1) as u32;
                let Some(layout) = partitions.iter().find(|partition| partition.number == number)
                else {
                    continue;
                };
                target.entries[index] = Some(GptEntry {
                    type_guid: entry.type_guid,
                    unique_guid: if new_ids {
                        table::new_guid()
                    } else {
                        entry.unique_guid
                    },
                    first_lba: layout.target_offset / ss,
                    last_lba: (layout.target_offset + layout.target_size) / ss - 1,
                    attributes: entry.attributes,
                    name: entry.name.clone(),
                });
            }
            TableModel::Gpt(target)
        }
        TableModel::Mbr(source_mbr) => {
            let mut target = source_mbr.clone();
            if new_ids {
                let bytes = table::new_guid();
                let mut signature = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                if signature == 0 {
                    signature = 1;
                }
                target.raw.disk_signature = signature;
            }
            for (index, slot) in source_mbr.raw.entries.iter().enumerate() {
                let Some(entry) = slot else {
                    continue;
                };
                let number = (index + 1) as u32;
                let Some(layout) = partitions.iter().find(|partition| partition.number == number)
                else {
                    continue;
                };
                let start_lba = layout.target_offset / ss;
                let sector_count = layout.target_size / ss;
                if start_lba != entry.start_lba as u64 || sector_count != entry.sector_count as u64
                {
                    let start_lba = u32::try_from(start_lba).map_err(|_| {
                        Error::Operation("LBA de inicio de partición fuera de rango".into())
                    })?;
                    let sector_count = u32::try_from(sector_count).map_err(|_| {
                        Error::Operation("tamaño de partición fuera de rango".into())
                    })?;
                    let mut updated =
                        MbrEntry::new_lba(entry.partition_type, start_lba, sector_count);
                    updated.boot_indicator = entry.boot_indicator;
                    target.raw.entries[index] = Some(updated);
                }
            }
            TableModel::Mbr(target)
        }
    };

    let segments = partitions
        .iter()
        .map(|partition| DiskCloneSegment {
            source_offset: partition.source_offset,
            dest_offset: partition.target_offset,
            source_size: partition.source_size,
            dest_size: partition.target_size,
            copy_size: partition.source_size.min(partition.target_size),
        })
        .collect();
    let layout = partitions
        .into_iter()
        .map(|partition| CloneDiskPartitionLayout {
            partition_number: partition.number,
            name: partition.name,
            type_id: partition.type_id,
            type_name: partition.type_name,
            resizable: partition.resizable,
            source_offset_bytes: partition.source_offset,
            source_size_bytes: partition.source_size,
            target_offset_bytes: partition.target_offset,
            target_size_bytes: partition.target_size,
            delta_bytes: i64::try_from(
                partition.target_size as i128 - partition.source_size as i128,
            )
            .unwrap_or(if partition.target_size >= partition.source_size {
                i64::MAX
            } else {
                i64::MIN
            }),
            filesystem: String::new(),
            resize_issue: None,
        })
        .collect();
    Ok(DiskCloneLayout {
        table,
        segments,
        layout,
        resize_bytes,
    })
}

struct DiskCloneBlueprint {
    source_size_bytes: u64,
    dest_size_bytes: u64,
    sector_size: u32,
    table_blob: Vec<u8>,
    segments: Vec<DiskCloneSegment>,
    boot_partitions: bool,
    layout: Vec<CloneDiskPartitionLayout>,
    resize_bytes: i64,
}

fn filesystem_key(kind: crate::fs::FilesystemKind) -> &'static str {
    match kind {
        crate::fs::FilesystemKind::Ntfs => "ntfs",
        crate::fs::FilesystemKind::Fat => "fat",
        crate::fs::FilesystemKind::ExFat => "exfat",
        crate::fs::FilesystemKind::BitLocker => "bitlocker",
        crate::fs::FilesystemKind::Refs => "refs",
        crate::fs::FilesystemKind::Ext => "ext",
        crate::fs::FilesystemKind::Raw => "raw",
        crate::fs::FilesystemKind::Unknown => "unknown",
    }
}

fn clone_layout_issue_message(partition_number: u32, issue: &str) -> String {
    match issue {
        "ntfs_shrink" => format!(
            "la partición {partition_number} usa NTFS y no se puede reducir automáticamente el sistema de archivos durante el clonado; reduce la partición desde Windows antes de clonar o desactiva el redimensionado"
        ),
        "ntfs_image_grow" => format!(
            "la partición {partition_number} usa NTFS y no se puede ampliar automáticamente su sistema de archivos en una imagen; usa un disco físico como destino o desactiva el redimensionado"
        ),
        "exfat_tail" => format!(
            "la partición {partition_number} usa exFAT con clusters asignados al final; reduce menos espacio o libera esos datos antes de clonar"
        ),
        "unsupported_filesystem" => format!(
            "el sistema de archivos de la partición {partition_number} no se puede redimensionar automáticamente durante el clonado; desactiva el redimensionado o redimensiona la partición antes"
        ),
        _ => format!(
            "la partición {partition_number} no se puede redimensionar automáticamente durante el clonado"
        ),
    }
}

fn plan_disk_clone_blueprint(
    source: &mut dyn BlockDevice,
    dest: &mut dyn BlockDevice,
    new_ids: bool,
    resize: &CloneDiskResizeOptions,
    dest_is_physical: bool,
) -> Result<DiskCloneBlueprint> {
    let source_ss = source.sector_size();
    let dest_ss = dest.sector_size();
    if source_ss != dest_ss {
        return Err(Error::Operation(format!(
            "los discos origen y destino tienen tamaños de sector distintos ({source_ss} y {dest_ss}); el clonado requiere el mismo tamaño"
        )));
    }
    let sector_size = source_ss;
    let ss = sector_size as u64;
    let source_table = TableModel::read_from(source)?;
    let dest_size_bytes = dest.size_bytes();
    let dest_total_sectors = dest_size_bytes / ss;
    let source_size_bytes = source.size_bytes();
    let mut layout = plan_disk_clone_layout(
        &source_table,
        source_size_bytes,
        dest_size_bytes,
        sector_size,
        new_ids,
        resize,
    )?;
    for partition in &mut layout.layout {
        let mut boot = vec![0u8; sector_size as usize];
        if source
            .read_at(partition.source_offset_bytes, &mut boot)
            .is_err()
        {
            continue;
        }
        let boot512 = &boot[..512.min(boot.len())];
        let kind = crate::fs::detect(boot512);
        partition.filesystem = filesystem_key(kind).to_string();
        if partition.target_size_bytes == partition.source_size_bytes || !partition.resizable {
            continue;
        }
        let growing = partition.target_size_bytes > partition.source_size_bytes;
        partition.resize_issue = match kind {
            crate::fs::FilesystemKind::Ntfs => {
                if growing {
                    if dest_is_physical {
                        None
                    } else {
                        Some("ntfs_image_grow".to_string())
                    }
                } else {
                    Some("ntfs_shrink".to_string())
                }
            }
            crate::fs::FilesystemKind::ExFat if !growing => {
                match crate::service::validate_exfat_shrink_tail_free(
                    source,
                    partition.source_offset_bytes,
                    partition.target_size_bytes,
                    boot512,
                ) {
                    Ok(()) => None,
                    Err(_) => Some("exfat_tail".to_string()),
                }
            }
            crate::fs::FilesystemKind::BitLocker
            | crate::fs::FilesystemKind::Refs
            | crate::fs::FilesystemKind::Ext => {
                Some("unsupported_filesystem".to_string())
            }
            _ => None,
        };
    }
    layout.table.validate(dest_total_sectors, sector_size)?;
    let table_blob = encode_table_blob(&layout.table);
    let boot_partitions = source_has_boot_partitions(&source_table);
    Ok(DiskCloneBlueprint {
        source_size_bytes,
        dest_size_bytes,
        sector_size,
        table_blob,
        segments: layout.segments,
        boot_partitions,
        layout: layout.layout,
        resize_bytes: layout.resize_bytes,
    })
}

#[allow(clippy::too_many_arguments)]
fn copy_disk_segment(
    source: &mut dyn BlockDevice,
    dest: &mut dyn BlockDevice,
    source_location: &CloneLocation,
    journal_path: &Path,
    segment: &DiskCloneSegment,
    sector_size: u32,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
    hasher: &mut Sha256,
) -> Result<()> {
    let chunk_size =
        ((1024 * 1024 / sector_size as usize).max(1) * sector_size as usize) as u64;
    let context = encode_context(&CloneContext {
        source: source_location.clone(),
        finalize: CloneFinalize::Plain,
    });
    let mut plan = CopyPlan::new(
        segment.source_offset,
        segment.dest_offset,
        segment.copy_size,
        sector_size,
        chunk_size,
        context,
    )?;
    let plan_path = copy_plan_path(journal_path);
    if plan_path.exists() {
        return Err(Error::Operation(
            "ya existe un plan de copia pendiente para este destino".into(),
        ));
    }
    plan.save_atomic(&plan_path)?;
    let result = (|| -> Result<[u8; 32]> {
        let mut source_hasher = Sha256::new();
        let completed = run_copy_plan_internal(
            source,
            dest,
            &mut plan,
            &plan_path,
            progress,
            cancel,
            Some(&mut source_hasher),
        )?;
        if !completed {
            return Err(Error::Operation("operación cancelada".into()));
        }
        let source_hash = finalize_digest(source_hasher);
        verify_copy_with_digest(source, dest, &plan, source_hash, cancel)
    })();
    let _ = std::fs::remove_file(&plan_path);
    let digest = result?;
    hasher.update(digest);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn clone_disk_on_devices(
    source: &mut dyn BlockDevice,
    dest: &mut dyn BlockDevice,
    journal_path: &Path,
    source_location: &CloneLocation,
    new_ids: bool,
    force_new_ids: bool,
    resize: &CloneDiskResizeOptions,
    dest_is_physical: bool,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<(CloneDiskReport, Vec<CloneDiskPartitionLayout>)> {
    let blueprint = plan_disk_clone_blueprint(source, dest, new_ids, resize, dest_is_physical)?;
    let layout = blueprint.layout.clone();
    if let Some((partition, issue)) = layout.iter().find_map(|partition| {
        partition
            .resize_issue
            .as_ref()
            .map(|issue| (partition.partition_number, issue.as_str()))
    }) {
        return Err(Error::Unsupported(clone_layout_issue_message(
            partition, issue,
        )));
    }
    if new_ids && !force_new_ids && blueprint.boot_partitions {
        return Err(Error::Operation(
            "el disco origen contiene una partición de arranque (ESP o activa); usa --preserve-ids para conservar los identificadores o --force-new-ids para regenerarlos asumiendo que habrá que reparar el BCD"
                .into(),
        ));
    }
    let total_bytes: u64 = blueprint
        .segments
        .iter()
        .map(|segment| segment.copy_size)
        .sum();
    let plan_path = disk_clone_plan_path(journal_path);
    if plan_path.exists() {
        return Err(Error::Operation(
            "ya existe un plan de clonado de disco pendiente para este destino".into(),
        ));
    }
    let mut manifest = DiskClonePlan {
        source: source_location.clone(),
        sector_size: blueprint.sector_size,
        dest_size_bytes: blueprint.dest_size_bytes,
        table_blob: blueprint.table_blob,
        segments: blueprint.segments,
        next_partition: 0,
    };
    let partition_count = manifest.segments.len();
    manifest.save_atomic(&plan_path)?;
    let mut hasher = Sha256::new();
    let mut base = 0u64;
    let outcome = (|| -> Result<String> {
        for index in 0..manifest.segments.len() {
            if cancel() {
                return Err(Error::Operation("operación cancelada".into()));
            }
            let segment = manifest.segments[index].clone();
            let mut wrapped = |done: u64, _total: u64| progress(base + done, total_bytes);
            copy_disk_segment(
                source,
                dest,
                source_location,
                journal_path,
                &segment,
                manifest.sector_size,
                &mut wrapped,
                cancel,
                &mut hasher,
            )?;
            resize_cloned_segment_filesystem(source, dest, &segment, journal_path)?;
            base += segment.copy_size;
            manifest.next_partition = (index + 1) as u32;
            manifest.save_atomic(&plan_path)?;
        }
        let table = decode_table_blob(
            &manifest.table_blob,
            manifest.dest_size_bytes,
            manifest.sector_size,
        )?;
        let mut engine = DiskEngine::open_for_table_replace(dest, Some(journal_path.to_path_buf()))?;
        engine.replace_partition_table(table)?;
        engine.commit()?;
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Ok(hex_digest(&out))
    })();
    match outcome {
        Ok(hash) => {
            let _ = std::fs::remove_file(&plan_path);
            Ok((
                CloneDiskReport {
                    partitions_copied: partition_count,
                    bytes_copied: total_bytes,
                    sha256: hash,
                },
                layout,
            ))
        }
        Err(err) => {
            let _ = std::fs::remove_file(&plan_path);
            Err(err)
        }
    }
}

fn locations_equal(a: &CloneLocation, b: &CloneLocation) -> bool {
    match (a, b) {
        (CloneLocation::Physical(x), CloneLocation::Physical(y)) => x == y,
        (CloneLocation::Image(x), CloneLocation::Image(y)) => {
            let cx = std::fs::canonicalize(x).unwrap_or_else(|_| x.clone());
            let cy = std::fs::canonicalize(y).unwrap_or_else(|_| y.clone());
            cx == cy
        }
        _ => false,
    }
}

/// Clones the partition table and all partition contents from one disk/image
/// to another, verifying every copied partition with SHA-256.
///
/// The destination may be larger or smaller than the source. Eligible data
/// partitions (excluding EFI, recovery, bootloader and similar system
/// partitions) are resized to adapt to the destination capacity using
/// proportional weights. With `new_ids`, GPT disk/partition GUIDs and the MBR
/// disk signature are regenerated; otherwise identifiers are preserved so
/// existing boot references (BCD) keep pointing at the same disk/partitions.
pub fn clone_disk_between_locations(
    source_location: &CloneLocation,
    dest_location: &CloneLocation,
    new_ids: bool,
    force_new_ids: bool,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<CloneDiskReport> {
    clone_disk_between_locations_with_options(
        source_location,
        dest_location,
        new_ids,
        force_new_ids,
        &CloneDiskResizeOptions::default(),
        progress,
        cancel,
    )
}

/// Like [`clone_disk_between_locations`] with explicit partition resize
/// options and per-partition weights.
pub fn clone_disk_between_locations_with_options(
    source_location: &CloneLocation,
    dest_location: &CloneLocation,
    new_ids: bool,
    force_new_ids: bool,
    resize: &CloneDiskResizeOptions,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &dyn Fn() -> bool,
) -> Result<CloneDiskReport> {
    if locations_equal(source_location, dest_location) {
        return Err(Error::Operation(
            "el disco origen y el destino son el mismo dispositivo".into(),
        ));
    }
    match dest_location {
        CloneLocation::Image(path) => {
            let mut dest = ImageDevice::open(path, IMAGE_SECTOR_SIZE)?;
            let journal = image_journal_path(path);
            let _ = crate::plan::recover_table_and_move(&mut dest, &journal)?;
            recover_clone_plan(&mut dest, &journal)?;
            recover_disk_clone_plan(&mut dest, &journal)?;
            let mut source = open_disk_source_for_clone(source_location)?;
            clone_disk_on_devices(
                &mut *source,
                &mut dest,
                &journal,
                source_location,
                new_ids,
                force_new_ids,
                resize,
                false,
                progress,
                cancel,
            )
            .map(|(report, _)| report)
        }
        CloneLocation::Physical(disk_index) => {
            let mut dest = PhysicalDiskDevice::open(*disk_index)?;
            let journal = default_journal_path(*disk_index);
            let _ = crate::plan::recover_table_and_move(&mut dest, &journal)?;
            recover_clone_plan(&mut dest, &journal)?;
            recover_disk_clone_plan(&mut dest, &journal)?;
            let mut source = open_disk_source_for_clone(source_location)?;
            let (report, layout) = clone_disk_on_devices(
                &mut *source,
                &mut dest,
                &journal,
                source_location,
                new_ids,
                force_new_ids,
                resize,
                true,
                progress,
                cancel,
            )?;
            dest.release_volume_locks();
            dest.update_properties()?;
            drop(dest);
            extend_cloned_ntfs_volumes(*disk_index, &layout)?;
            Ok(report)
        }
    }
}

/// Extends cloned NTFS volumes whose destination partition was grown. This
/// runs after the destination partition table is committed and Windows has
/// been notified about the new layout.
fn extend_cloned_ntfs_volumes(
    disk_index: u32,
    layout: &[CloneDiskPartitionLayout],
) -> Result<()> {
    let mut targets: Vec<(&CloneDiskPartitionLayout, u64)> = Vec::new();
    {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        let sector_size = reader.sector_size() as u64;
        let mut buffer = vec![0u8; sector_size as usize];
        for partition in layout {
            if partition.target_size_bytes <= partition.source_size_bytes {
                continue;
            }
            reader.read_at(partition.target_offset_bytes, &mut buffer)?;
            let Ok(primary) = crate::fs::ntfs::parse_boot_sector(&buffer[..512]) else {
                continue;
            };
            let bytes_per_sector = primary.bytes_per_sector as u64;
            let new_total_sectors = partition.target_size_bytes / bytes_per_sector;
            let current_volume_sectors = primary.total_sectors.saturating_add(1);
            if new_total_sectors > current_volume_sectors {
                targets.push((partition, new_total_sectors));
            }
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    // Let Windows process the disk change and expose the grown NTFS volumes.
    let mut attempts = 0u32;
    let mut volumes = Vec::new();
    while attempts < 50 {
        volumes = crate::physical::volumes_on_disk(disk_index)?;
        if targets.iter().all(|(partition, _)| {
            volumes
                .iter()
                .any(|volume| volume.starting_offset == partition.target_offset_bytes as i64)
        }) {
            break;
        }
        attempts += 1;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    for (partition, new_total_sectors) in targets {
        let Some(volume) = volumes
            .iter()
            .find(|volume| volume.starting_offset == partition.target_offset_bytes as i64)
        else {
            return Err(Error::Operation(format!(
                "la partición {} se amplió pero Windows no expuso su volumen NTFS para extender el sistema de archivos; ejecuta Redimensionar con el mismo tamaño para reintentar",
                partition.partition_number
            )));
        };
        crate::fs::volume::extend_volume(&volume.path, new_total_sectors).map_err(|err| {
            Error::Operation(format!(
                "la partición {} se amplió pero no se pudo extender el sistema de archivos NTFS: {err}; ejecuta Redimensionar con el mismo tamaño para reintentar",
                partition.partition_number
            ))
        })?;
    }
    Ok(())
}

/// Previews a whole-disk clone without modifying either device.
pub fn preview_clone_disk(
    source_location: &CloneLocation,
    dest_location: &CloneLocation,
    new_ids: bool,
) -> Result<CloneDiskPreview> {
    preview_clone_disk_with_options(
        source_location,
        dest_location,
        new_ids,
        &CloneDiskResizeOptions::default(),
    )
}

/// Like [`preview_clone_disk`] with explicit partition resize options.
pub fn preview_clone_disk_with_options(
    source_location: &CloneLocation,
    dest_location: &CloneLocation,
    new_ids: bool,
    resize: &CloneDiskResizeOptions,
) -> Result<CloneDiskPreview> {
    if locations_equal(source_location, dest_location) {
        return Err(Error::Operation(
            "el disco origen y el destino son el mismo dispositivo".into(),
        ));
    }
    let mut source = open_source_location(source_location)?;
    let mut dest = open_source_location(dest_location)?;
    let dest_is_physical = matches!(dest_location, CloneLocation::Physical(_));
    let blueprint =
        plan_disk_clone_blueprint(&mut *source, &mut *dest, new_ids, resize, dest_is_physical)?;
    Ok(CloneDiskPreview {
        partitions: blueprint.segments.len(),
        bytes_copied: blueprint
            .segments
            .iter()
            .map(|segment| segment.copy_size)
            .sum(),
        source_size_bytes: blueprint.source_size_bytes,
        dest_size_bytes: blueprint.dest_size_bytes,
        new_ids,
        boot_partitions: blueprint.boot_partitions,
        resize_bytes: blueprint.resize_bytes,
        layout: blueprint.layout,
    })
}

/// Completes an interrupted whole-disk clone whose manifest is still on disk.
pub fn recover_disk_clone_plan(dest: &mut dyn BlockDevice, journal_path: &Path) -> Result<bool> {
    let plan_path = disk_clone_plan_path(journal_path);
    if !plan_path.exists() {
        return Ok(false);
    }
    recover_clone_plan(dest, journal_path)?;
    let mut manifest = DiskClonePlan::load(&plan_path)?;
    if dest.sector_size() != manifest.sector_size {
        return Err(Error::Operation(
            "el tamaño de sector del destino no coincide con el plan de clonado de disco".into(),
        ));
    }
    let mut source = open_disk_source_for_clone(&manifest.source)?;
    if source.sector_size() != manifest.sector_size {
        return Err(Error::Operation(
            "el tamaño de sector del origen no coincide con el plan de clonado de disco".into(),
        ));
    }
    let cancel = || false;
    let mut noop = |_done: u64, _total: u64| {};
    let mut hasher = Sha256::new();
    for index in manifest.next_partition as usize..manifest.segments.len() {
        let segment = manifest.segments[index].clone();
        copy_disk_segment(
            &mut *source,
            dest,
            &manifest.source,
            journal_path,
            &segment,
            manifest.sector_size,
            &mut noop,
            &cancel,
            &mut hasher,
        )?;
        resize_cloned_segment_filesystem(&mut *source, dest, &segment, journal_path)?;
        manifest.next_partition = (index + 1) as u32;
        manifest.save_atomic(&plan_path)?;
    }
    let table = decode_table_blob(
        &manifest.table_blob,
        manifest.dest_size_bytes,
        manifest.sector_size,
    )?;
    let mut engine = DiskEngine::open_for_table_replace(dest, Some(journal_path.to_path_buf()))?;
    engine.replace_partition_table(table)?;
    engine.commit()?;
    drop(source);
    let _ = std::fs::remove_file(&plan_path);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::WriteSession;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("partwin-clone-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!(
            "{name}-{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn copy_plan_roundtrips_with_context() {
        let plan = CopyPlan::new(4096, 8192, 4096, 512, 2048, b"context".to_vec()).unwrap();
        let decoded = CopyPlan::decode(&plan.encode()).unwrap();
        assert_eq!(decoded.source_offset, 4096);
        assert_eq!(decoded.dest_offset, 8192);
        assert_eq!(decoded.total_bytes, 4096);
        assert_eq!(decoded.total_chunks, 2);
        assert_eq!(decoded.context, b"context");
    }

    #[test]
    fn clone_context_roundtrips() {
        let fin = CloneFinalize::NewPartition(NewPartitionFinalize {
            placement: PlannedPartitionPlacement {
                slot: 2,
                logical: false,
                first_lba: 2048,
                last_lba: 4095,
                number: 3,
                ebr_lba: 0,
            },
            gpt_type_guid: [1u8; 16],
            unique_guid: [2u8; 16],
            attributes: 0x42,
            name: "Datos".into(),
            mbr_type: 0x07,
            boot_indicator: 0x80,
        });
        let encoded = encode_context(&CloneContext {
            source: CloneLocation::Image(PathBuf::from("a.img")),
            finalize: fin,
        });
        let decoded = decode_context(&encoded).unwrap();
        match decoded.finalize {
            CloneFinalize::NewPartition(fin) => {
                assert_eq!(fin.placement.number, 3);
                assert_eq!(fin.name, "Datos");
                assert_eq!(fin.attributes, 0x42);
            }
            _ => panic!("expected new partition finalize"),
        }
        assert_eq!(decoded.source, CloneLocation::Image(PathBuf::from("a.img")));
    }

    #[test]
    fn clone_plan_copy_verifies_and_resumes() {
        let source_path = temp_path("source");
        let dest_path = temp_path("dest");
        let plan_path = temp_path("plan");
        let mut source = ImageDevice::create(&source_path, 1024 * 1024, 512).unwrap();
        let mut dest = ImageDevice::create(&dest_path, 1024 * 1024, 512).unwrap();
        let mut data = vec![0u8; 16 * 1024];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        source.write_at(4096, &data).unwrap();
        let mut plan = CopyPlan::new(
            4096,
            8192,
            data.len() as u64,
            512,
            4096,
            b"ctx".to_vec(),
        )
        .unwrap();
        let mut progress = |_done: u64, _total: u64| {};
        let completed = run_copy_plan(
            &mut source,
            &mut dest,
            &mut plan,
            &plan_path,
            &mut progress,
            &|| false,
        )
        .unwrap();
        assert!(completed);
        let stored = CopyPlan::load(&plan_path).unwrap();
        assert_eq!(stored.next_chunk, plan.total_chunks);
        // Re-running a completed plan is a no-op and verification still passes.
        let completed = run_copy_plan(
            &mut source,
            &mut dest,
            &mut plan,
            &plan_path,
            &mut progress,
            &|| false,
        )
        .unwrap();
        assert!(completed);
        let digest = verify_copy(&mut source, &mut dest, &plan, &|| false).unwrap();
        assert_eq!(digest.len(), 32);
        let mut dest_data = vec![0u8; data.len()];
        dest.read_at(8192, &mut dest_data).unwrap();
        assert_eq!(dest_data, data);
        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(dest_path);
        let _ = std::fs::remove_file(plan_path);
    }

    #[test]
    fn fresh_copy_verifies_against_source_bytes_read_during_copy() {
        let source_path = temp_path("stream-src");
        let dest_path = temp_path("stream-dst");
        let plan_path = temp_path("stream-plan");
        let mut source = ImageDevice::create(&source_path, 1024 * 1024, 512).unwrap();
        let mut dest = ImageDevice::create(&dest_path, 1024 * 1024, 512).unwrap();
        let mut data = vec![0u8; 16 * 1024];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        source.write_at(4096, &data).unwrap();
        let mut plan = CopyPlan::new(
            4096,
            8192,
            data.len() as u64,
            512,
            4096,
            b"ctx".to_vec(),
        )
        .unwrap();
        let mut progress = |_done: u64, _total: u64| {};
        let mut hasher = Sha256::new();
        let completed = run_copy_plan_internal(
            &mut source,
            &mut dest,
            &mut plan,
            &plan_path,
            &mut progress,
            &|| false,
            Some(&mut hasher),
        )
        .unwrap();
        assert!(completed);
        // A live VSS snapshot can change free-space blocks after the copy;
        // verify against the bytes actually read from the source.
        source.write_at(4096, &vec![0xAAu8; data.len()]).unwrap();
        let source_hash = finalize_digest(hasher);
        let digest =
            verify_copy_with_digest(&mut source, &mut dest, &plan, source_hash, &|| false)
                .unwrap();
        assert_eq!(digest, source_hash);
        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(dest_path);
        let _ = std::fs::remove_file(plan_path);
    }

    fn format_gpt_image(path: &Path, size_bytes: u64) {
        let mut device = ImageDevice::create(path, size_bytes, 512).unwrap();
        let journal = image_journal_path(path);
        let total_sectors = size_bytes / 512;
        let table = TableModel::format_gpt(size_bytes, 512).unwrap();
        let mut session = WriteSession::begin(&mut device, Some(journal)).unwrap();
        table.write(&mut session, total_sectors, 512).unwrap();
        session.commit().unwrap();
    }

    fn create_source_partition_image(
        path: &Path,
        size_bytes: u64,
        partition_bytes: u64,
        data: &[u8],
    ) -> u64 {
        format_gpt_image(path, size_bytes);
        let journal = image_journal_path(path);
        let mut device = ImageDevice::open(path, 512).unwrap();
        let mut engine = DiskEngine::open(&mut device, Some(journal)).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(partition_bytes))
            .unwrap();
        engine.commit().unwrap();
        let table = TableModel::read_from(&mut device).unwrap();
        let offset = table.partitions(512)[0].offset_bytes;
        device.write_at(offset, data).unwrap();
        device.flush().unwrap();
        offset
    }

    #[test]
    fn clone_partition_between_images_creates_new_partition() {
        let source_path = temp_path("clone-src");
        let dest_path = temp_path("clone-dst");
        let data: Vec<u8> = (0..(2 * 1024 * 1024))
            .map(|index| ((index * 13 + 7) % 251) as u8)
            .collect();
        create_source_partition_image(&source_path, 8 * 1024 * 1024, 2 * 1024 * 1024, &data);
        format_gpt_image(&dest_path, 8 * 1024 * 1024);

        let report = clone_partition_between_locations(
            &CloneLocation::Image(source_path.clone()),
            1,
            &CloneLocation::Image(dest_path.clone()),
            ClonePartitionTarget::New {
                name: Some("Copia".into()),
            },
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(report.bytes_copied, 2 * 1024 * 1024);
        assert_eq!(report.sha256.len(), 64);

        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let table = TableModel::read_from(&mut dest).unwrap();
        let partitions = table.partitions(512);
        assert_eq!(partitions.len(), 1);
        assert_eq!(partitions[0].number, report.dest_partition);
        assert_eq!(partitions[0].name.as_deref(), Some("Copia"));
        assert_eq!(partitions[0].size_bytes, 2 * 1024 * 1024);
        let mut copied = vec![0u8; data.len()];
        dest.read_at(partitions[0].offset_bytes, &mut copied)
            .unwrap();
        assert_eq!(copied, data);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_partition_overwrites_existing_partition() {
        let source_path = temp_path("clone-existing-src");
        let dest_path = temp_path("clone-existing-dst");
        let data: Vec<u8> = (0..(2 * 1024 * 1024))
            .map(|index| ((index * 7 + 3) % 251) as u8)
            .collect();
        create_source_partition_image(&source_path, 8 * 1024 * 1024, 2 * 1024 * 1024, &data);
        format_gpt_image(&dest_path, 8 * 1024 * 1024);
        let dest_journal = image_journal_path(&dest_path);
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let mut engine = DiskEngine::open(&mut dest, Some(dest_journal.clone())).unwrap();
        engine
            .create_partition(&CreatePartitionOptions::new(3 * 1024 * 1024))
            .unwrap();
        engine.commit().unwrap();
        let offset = TableModel::read_from(&mut dest).unwrap().partitions(512)[0].offset_bytes;
        let original_tail = vec![0xAAu8; 1024 * 1024];
        dest.write_at(offset + 2 * 1024 * 1024, &original_tail).unwrap();
        dest.flush().unwrap();
        drop(dest);

        let report = clone_partition_between_locations(
            &CloneLocation::Image(source_path.clone()),
            1,
            &CloneLocation::Image(dest_path.clone()),
            ClonePartitionTarget::Existing {
                partition_number: 1,
            },
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(report.dest_partition, 1);
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let table = TableModel::read_from(&mut dest).unwrap();
        let partitions = table.partitions(512);
        assert_eq!(partitions[0].size_bytes, 3 * 1024 * 1024);
        let mut copied = vec![0u8; data.len()];
        dest.read_at(partitions[0].offset_bytes, &mut copied)
            .unwrap();
        assert_eq!(copied, data);
        let mut tail = vec![0u8; original_tail.len()];
        dest.read_at(partitions[0].offset_bytes + 2 * 1024 * 1024, &mut tail)
            .unwrap();
        assert_eq!(tail, original_tail);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_plan_recovers_after_crash_before_table_commit() {
        let source_path = temp_path("clone-recover-src");
        let dest_path = temp_path("clone-recover-dst");
        let data: Vec<u8> = (0..(2 * 1024 * 1024))
            .map(|index| ((index * 11 + 5) % 251) as u8)
            .collect();
        create_source_partition_image(&source_path, 8 * 1024 * 1024, 2 * 1024 * 1024, &data);
        format_gpt_image(&dest_path, 8 * 1024 * 1024);
        let dest_journal = image_journal_path(&dest_path);

        let source_location = CloneLocation::Image(source_path.clone());
        let mut source = ImageDevice::open(&source_path, 512).unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let blueprint = plan_clone_blueprint(
            &mut source,
            1,
            &mut dest,
            &ClonePartitionTarget::New {
                name: Some("Recuperada".into()),
            },
            false,
        )
        .unwrap();
        let chunk_size = 512 * 1024u64;
        let mut plan = CopyPlan::new(
            blueprint.source_offset,
            blueprint.dest_offset,
            blueprint.source_size,
            blueprint.sector_size,
            chunk_size,
            encode_context(&CloneContext {
                source: source_location,
                finalize: blueprint.finalize.clone(),
            }),
        )
        .unwrap();
        let plan_path = copy_plan_path(&dest_journal);
        plan.save_atomic(&plan_path).unwrap();
        let completed = run_copy_plan(
            &mut source,
            &mut dest,
            &mut plan,
            &plan_path,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert!(completed);
        // Simulate the crash before finalize: copy plan remains without table entry.
        drop(source);
        drop(dest);

        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        assert!(recover_clone_plan(&mut dest, &dest_journal).unwrap());
        assert!(!plan_path.exists());
        let table = TableModel::read_from(&mut dest).unwrap();
        let partitions = table.partitions(512);
        assert_eq!(partitions.len(), 1);
        assert_eq!(partitions[0].name.as_deref(), Some("Recuperada"));
        let mut copied = vec![0u8; data.len()];
        dest.read_at(partitions[0].offset_bytes, &mut copied)
            .unwrap();
        assert_eq!(copied, data);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    fn create_two_partition_gpt_image(
        path: &Path,
        size_bytes: u64,
        first_bytes: u64,
        second_bytes: u64,
    ) -> (Vec<u8>, Vec<u8>) {
        format_gpt_image(path, size_bytes);
        let journal = image_journal_path(path);
        let mut device = ImageDevice::open(path, 512).unwrap();
        let mut engine = DiskEngine::open(&mut device, Some(journal)).unwrap();
        let mut first_options = CreatePartitionOptions::new(first_bytes);
        first_options.name = Some("Uno".into());
        engine.create_partition(&first_options).unwrap();
        let mut second_options = CreatePartitionOptions::new(second_bytes);
        second_options.name = Some("Dos".into());
        engine.create_partition(&second_options).unwrap();
        engine.commit().unwrap();
        let partitions = TableModel::read_from(&mut device).unwrap().partitions(512);
        let data_one: Vec<u8> = (0..first_bytes)
            .map(|index| ((index * 17 + 1) % 251) as u8)
            .collect();
        let data_two: Vec<u8> = (0..second_bytes)
            .map(|index| ((index * 29 + 9) % 251) as u8)
            .collect();
        device
            .write_at(partitions[0].offset_bytes, &data_one)
            .unwrap();
        device
            .write_at(partitions[1].offset_bytes, &data_two)
            .unwrap();
        device.flush().unwrap();
        (data_one, data_two)
    }

    #[test]
    fn clone_disk_between_images_copies_table_and_data_with_new_ids() {
        let source_path = temp_path("diskcln-src");
        let dest_path = temp_path("diskcln-dst");
        let (data_one, data_two) =
            create_two_partition_gpt_image(&source_path, 16 * 1024 * 1024, 2 * 1024 * 1024, 4 * 1024 * 1024);
        let source_table = {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            TableModel::read_from(&mut source).unwrap()
        };
        let source_gpt = match &source_table {
            TableModel::Gpt(gpt) => gpt.clone(),
            _ => panic!("expected GPT"),
        };
        format_gpt_image(&dest_path, 32 * 1024 * 1024);

        let report = clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            true,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(report.partitions_copied, 2);
        assert_eq!(
            report.bytes_copied,
            6 * 1024 * 1024u64
        );
        assert_eq!(report.sha256.len(), 64);

        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let dest_table = TableModel::read_from(&mut dest).unwrap();
        let dest_gpt = match &dest_table {
            TableModel::Gpt(gpt) => gpt,
            _ => panic!("expected GPT"),
        };
        assert_ne!(dest_gpt.header.disk_guid, source_gpt.header.disk_guid);
        assert_eq!(dest_gpt.header.backup_lba, 32 * 1024 * 1024 / 512 - 1);
        let dest_parts = dest_table.partitions(512);
        assert_eq!(dest_parts.len(), 2);
        assert_eq!(dest_parts[0].name.as_deref(), Some("Uno"));
        assert_eq!(dest_parts[1].name.as_deref(), Some("Dos"));
        assert_eq!(dest_parts[0].offset_bytes, 1024 * 1024);
        assert_eq!(dest_parts[0].size_bytes, 10 * 1024 * 1024);
        assert_eq!(dest_parts[1].offset_bytes, 11 * 1024 * 1024);
        assert_eq!(dest_parts[1].size_bytes, 20 * 1024 * 1024);
        for (source_slot, dest_slot) in source_gpt
            .entries
            .iter()
            .flatten()
            .zip(dest_gpt.entries.iter().flatten())
        {
            assert_ne!(source_slot.unique_guid, dest_slot.unique_guid);
            assert_eq!(source_slot.type_guid, dest_slot.type_guid);
        }
        let mut copied_one = vec![0u8; data_one.len()];
        dest.read_at(dest_parts[0].offset_bytes, &mut copied_one)
            .unwrap();
        assert_eq!(copied_one, data_one);
        let mut copied_two = vec![0u8; data_two.len()];
        dest.read_at(dest_parts[1].offset_bytes, &mut copied_two)
            .unwrap();
        assert_eq!(copied_two, data_two);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    fn create_gpt_partitions_with_types(
        path: &Path,
        size_bytes: u64,
        specs: &[(u64, Option<&str>, &str)],
    ) -> Vec<u64> {
        format_gpt_image(path, size_bytes);
        let journal = image_journal_path(path);
        let mut device = ImageDevice::open(path, 512).unwrap();
        let mut engine = DiskEngine::open(&mut device, Some(journal)).unwrap();
        for (size, type_guid, name) in specs {
            let mut options = CreatePartitionOptions::new(*size);
            options.name = Some((*name).to_string());
            if let Some(guid) = type_guid {
                options.gpt_type_guid =
                    Some(crate::partition::gpt::parse_guid(guid).unwrap());
            }
            engine.create_partition(&options).unwrap();
        }
        engine.commit().unwrap();
        TableModel::read_from(&mut device)
            .unwrap()
            .partitions(512)
            .iter()
            .map(|partition| partition.offset_bytes)
            .collect()
    }

    #[test]
    fn clone_disk_resizes_data_partitions_with_custom_shares() {
        let mib = 1024 * 1024u64;
        let esp = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
        let recovery = "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC";
        let source_path = temp_path("diskcln-resize-src");
        let dest_path = temp_path("diskcln-resize-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            32 * mib,
            &[
                (mib, Some(esp), "EFI"),
                (4 * mib, None, "C"),
                (6 * mib, None, "D"),
                (mib, Some(recovery), "Recovery"),
            ],
        );
        let c_data: Vec<u8> = (0..(4 * mib as usize))
            .map(|index| ((index * 11 + 3) % 251) as u8)
            .collect();
        let d_data: Vec<u8> = (0..(6 * mib as usize))
            .map(|index| ((index * 23 + 7) % 251) as u8)
            .collect();
        {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            source.write_at(offsets[1], &c_data).unwrap();
            source.write_at(offsets[2], &d_data).unwrap();
            source.flush().unwrap();
        }
        format_gpt_image(&dest_path, 64 * mib);
        let options = CloneDiskResizeOptions {
            resize_partitions: true,
            shares: vec![
                CloneDiskPartitionShare {
                    partition_number: 2,
                    weight: 1,
                },
                CloneDiskPartitionShare {
                    partition_number: 3,
                    weight: 3,
                },
            ],
        };
        let preview = preview_clone_disk_with_options(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            &options,
        )
        .unwrap();
        assert_eq!(preview.resize_bytes, 50 * mib as i64);
        let resizable: Vec<u32> = preview
            .layout
            .iter()
            .filter(|partition| partition.resizable)
            .map(|partition| partition.partition_number)
            .collect();
        assert_eq!(resizable, vec![2, 3]);

        clone_disk_between_locations_with_options(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &options,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let table = TableModel::read_from(&mut dest).unwrap();
        let parts = table.partitions(512);
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0].offset_bytes, mib);
        assert_eq!(parts[0].size_bytes, mib);
        assert_eq!(parts[1].offset_bytes, 2 * mib);
        assert_eq!(parts[1].size_bytes, 16 * mib);
        assert_eq!(parts[2].offset_bytes, 18 * mib);
        assert_eq!(parts[2].size_bytes, 44 * mib);
        assert_eq!(parts[3].offset_bytes, 62 * mib);
        assert_eq!(parts[3].size_bytes, mib);
        let mut copied_c = vec![0u8; c_data.len()];
        dest.read_at(parts[1].offset_bytes, &mut copied_c).unwrap();
        assert_eq!(copied_c, c_data);
        let mut copied_d = vec![0u8; d_data.len()];
        dest.read_at(parts[2].offset_bytes, &mut copied_d).unwrap();
        assert_eq!(copied_d, d_data);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    fn synthetic_fat16_boot(total_sectors: u16, fat_size: u16) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
        sector[3..11].copy_from_slice(b"MSDOS5.0");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 1;
        sector[0x0E..0x10].copy_from_slice(&1u16.to_le_bytes());
        sector[0x10] = 2;
        sector[0x11..0x13].copy_from_slice(&512u16.to_le_bytes());
        sector[0x13..0x15].copy_from_slice(&total_sectors.to_le_bytes());
        sector[0x15] = 0xF8;
        sector[0x16..0x18].copy_from_slice(&fat_size.to_le_bytes());
        sector[0x27..0x2B].copy_from_slice(&0x89AB_CDEFu32.to_le_bytes());
        sector[0x36..0x3E].copy_from_slice(b"FAT16   ");
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn write_fat16_partition(
        device: &mut ImageDevice,
        partition_offset: u64,
        total_sectors: u16,
        fat_size: u16,
    ) {
        let bps = 512u64;
        device
            .write_at(partition_offset, &synthetic_fat16_boot(total_sectors, fat_size))
            .unwrap();
        let mut fat = vec![0u8; fat_size as usize * bps as usize];
        fat[0..2].copy_from_slice(&0xFFF8u16.to_le_bytes());
        fat[2..4].copy_from_slice(&0xFFFFu16.to_le_bytes());
        device
            .write_at(partition_offset + bps, &fat)
            .unwrap();
        device
            .write_at(
                partition_offset + (1 + fat_size as u64) * bps,
                &fat,
            )
            .unwrap();
    }

    #[test]
    fn clone_disk_grows_fat16_filesystem_on_larger_destination() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-fatgrow-src");
        let dest_path = temp_path("diskcln-fatgrow-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            8 * mib,
            &[(4 * mib, None, "FAT")],
        );
        let partition_offset = offsets[0];
        let boot_bytes = synthetic_fat16_boot(8192, 32);
        let boot = crate::fs::fat::parse_boot_sector(&boot_bytes).unwrap();
        let root_and_data_sectors =
            boot.root_dir_sectors() as u64 + boot.cluster_count().unwrap() as u64;
        let region: Vec<u8> = (0..root_and_data_sectors as usize * 512)
            .map(|index| ((index * 17 + 5) % 251) as u8)
            .collect();
        {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            write_fat16_partition(&mut source, partition_offset, 8192, 32);
            let root_offset =
                partition_offset + (1 + 2 * 32) * 512;
            source.write_at(root_offset, &region).unwrap();
            source.flush().unwrap();
        }
        format_gpt_image(&dest_path, 16 * mib);
        clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let table = TableModel::read_from(&mut dest).unwrap();
        let parts = table.partitions(512);
        assert_eq!(parts.len(), 1);
        let part = &parts[0];
        assert_eq!(part.offset_bytes, partition_offset);
        assert_eq!(part.size_bytes, 14 * mib);
        let mut new_boot_bytes = vec![0u8; 512];
        dest.read_at(part.offset_bytes, &mut new_boot_bytes).unwrap();
        let new_boot = crate::fs::fat::parse_boot_sector(&new_boot_bytes).unwrap();
        assert_eq!(new_boot.total_sectors(), 14 * mib / 512);
        assert!(new_boot.fat_size_sectors() > 32);
        let mut fat1 = vec![0u8; new_boot.fat_size_sectors() as usize * 512];
        dest.read_at(part.offset_bytes + 512, &mut fat1).unwrap();
        let mut fat2 = vec![0u8; new_boot.fat_size_sectors() as usize * 512];
        dest.read_at(
            part.offset_bytes + (1 + new_boot.fat_size_sectors() as u64) * 512,
            &mut fat2,
        )
        .unwrap();
        assert_eq!(fat1, fat2);
        let new_root_offset = part.offset_bytes + (1 + 2 * new_boot.fat_size_sectors() as u64) * 512;
        let mut copied = vec![0u8; region.len()];
        dest.read_at(new_root_offset, &mut copied).unwrap();
        assert_eq!(copied, region);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_disk_shrinks_fat16_filesystem_and_relocates_tail_clusters() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-fatshrink-src");
        let dest_path = temp_path("diskcln-fatshrink-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            16 * mib,
            &[(8 * mib, None, "FAT")],
        );
        let partition_offset = offsets[0];
        let tail_cluster = 15000u32;
        let data_pattern: Vec<u8> = (0..512)
            .map(|index| ((index * 29 + 11) % 251) as u8)
            .collect();
        {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            write_fat16_partition(&mut source, partition_offset, 16384, 64);
            let mut fat = vec![0u8; 64 * 512];
            fat[0..2].copy_from_slice(&0xFFF8u16.to_le_bytes());
            fat[2..4].copy_from_slice(&0xFFFFu16.to_le_bytes());
            let entry_offset = tail_cluster as usize * 2;
            fat[entry_offset..entry_offset + 2].copy_from_slice(&0xFFFFu16.to_le_bytes());
            source.write_at(partition_offset + 512, &fat).unwrap();
            source
                .write_at(partition_offset + (1 + 64) * 512, &fat)
                .unwrap();
            let mut root = vec![0u8; 32 * 512];
            root[0..11].copy_from_slice(b"A          ");
            root[11] = 0x20;
            root[26..28].copy_from_slice(&(tail_cluster as u16).to_le_bytes());
            source
                .write_at(partition_offset + 129 * 512, &root)
                .unwrap();
            let cluster_offset = partition_offset
                + (161 + (tail_cluster as u64 - 2)) * 512;
            source.write_at(cluster_offset, &data_pattern).unwrap();
            source.flush().unwrap();
        }
        format_gpt_image(&dest_path, 8 * mib);
        clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let table = TableModel::read_from(&mut dest).unwrap();
        let parts = table.partitions(512);
        assert_eq!(parts.len(), 1);
        let part = &parts[0];
        assert_eq!(part.offset_bytes, partition_offset);
        assert_eq!(part.size_bytes, 6 * mib);
        let mut new_boot_bytes = vec![0u8; 512];
        dest.read_at(part.offset_bytes, &mut new_boot_bytes).unwrap();
        let new_boot = crate::fs::fat::parse_boot_sector(&new_boot_bytes).unwrap();
        assert_eq!(new_boot.total_sectors(), 6 * mib / 512);
        let new_cluster_count = new_boot.cluster_count().unwrap();
        let mut root = vec![0u8; 32 * 512];
        dest.read_at(part.offset_bytes + 129 * 512, &mut root).unwrap();
        let new_cluster = u16::from_le_bytes([root[26], root[27]]) as u32;
        assert_ne!(new_cluster, tail_cluster);
        assert!(new_cluster <= new_cluster_count + 1);
        let mut relocated = vec![0u8; 512];
        dest.read_at(
            part.offset_bytes + (161 + (new_cluster as u64 - 2)) * 512,
            &mut relocated,
        )
        .unwrap();
        assert_eq!(relocated, data_pattern);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_disk_shrinks_data_partitions_for_smaller_destination() {
        let mib = 1024 * 1024u64;
        let esp = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
        let source_path = temp_path("diskcln-shrink-src");
        let dest_path = temp_path("diskcln-shrink-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            16 * mib,
            &[
                (mib, Some(esp), "EFI"),
                (8 * mib, None, "C"),
                (2 * mib, None, "D"),
            ],
        );
        let c_data: Vec<u8> = (0..(8 * mib as usize))
            .map(|index| ((index * 13 + 5) % 251) as u8)
            .collect();
        let d_data: Vec<u8> = (0..(2 * mib as usize))
            .map(|index| ((index * 17 + 1) % 251) as u8)
            .collect();
        {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            source.write_at(offsets[1], &c_data).unwrap();
            source.write_at(offsets[2], &d_data).unwrap();
            source.flush().unwrap();
        }
        format_gpt_image(&dest_path, 8 * mib);
        let options = CloneDiskResizeOptions {
            resize_partitions: true,
            shares: vec![
                CloneDiskPartitionShare {
                    partition_number: 2,
                    weight: 1,
                },
                CloneDiskPartitionShare {
                    partition_number: 3,
                    weight: 1,
                },
            ],
        };
        let disabled = CloneDiskResizeOptions {
            resize_partitions: false,
            shares: Vec::new(),
        };
        assert!(
            preview_clone_disk_with_options(
                &CloneLocation::Image(source_path.clone()),
                &CloneLocation::Image(dest_path.clone()),
                false,
                &disabled,
            )
            .is_err()
        );
        let preview = preview_clone_disk_with_options(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            &options,
        )
        .unwrap();
        assert_eq!(preview.resize_bytes, -5 * mib as i64);
        clone_disk_between_locations_with_options(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &options,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let table = TableModel::read_from(&mut dest).unwrap();
        let parts = table.partitions(512);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].offset_bytes, mib);
        assert_eq!(parts[0].size_bytes, mib);
        assert_eq!(parts[1].offset_bytes, 2 * mib);
        assert_eq!(parts[1].size_bytes, 4 * mib);
        assert_eq!(parts[2].offset_bytes, 6 * mib);
        assert_eq!(parts[2].size_bytes, mib);
        let mut copied_c = vec![0u8; (4 * mib) as usize];
        dest.read_at(parts[1].offset_bytes, &mut copied_c).unwrap();
        assert_eq!(copied_c, c_data[..(4 * mib) as usize]);
        let mut copied_d = vec![0u8; mib as usize];
        dest.read_at(parts[2].offset_bytes, &mut copied_d).unwrap();
        assert_eq!(copied_d, d_data[..mib as usize]);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_disk_preserves_ids_into_smaller_destination() {
        let source_path = temp_path("diskcln-preserve-src");
        let dest_path = temp_path("diskcln-preserve-dst");
        let (data_one, data_two) =
            create_two_partition_gpt_image(&source_path, 16 * 1024 * 1024, 2 * 1024 * 1024, 4 * 1024 * 1024);
        let source_gpt = {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            match TableModel::read_from(&mut source).unwrap() {
                TableModel::Gpt(gpt) => gpt,
                _ => panic!("expected GPT"),
            }
        };
        // 8 MiB is smaller than the 16 MiB source but still fits both partitions.
        format_gpt_image(&dest_path, 8 * 1024 * 1024);
        let preview = preview_clone_disk(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
        )
        .unwrap();
        assert_eq!(preview.partitions, 2);
        assert_eq!(preview.dest_size_bytes, 8 * 1024 * 1024);
        assert!(!preview.new_ids);

        let report = clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(report.partitions_copied, 2);
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let dest_table = TableModel::read_from(&mut dest).unwrap();
        let dest_gpt = match &dest_table {
            TableModel::Gpt(gpt) => gpt,
            _ => panic!("expected GPT"),
        };
        assert_eq!(dest_gpt.header.disk_guid, source_gpt.header.disk_guid);
        assert_eq!(dest_gpt.header.backup_lba, 8 * 1024 * 1024 / 512 - 1);
        let dest_parts = dest_table.partitions(512);
        let source_parts = source_gpt.entries.iter().flatten();
        for (source_entry, dest_entry) in source_parts.zip(dest_gpt.entries.iter().flatten()) {
            assert_eq!(source_entry.unique_guid, dest_entry.unique_guid);
        }
        let mut copied_one = vec![0u8; data_one.len()];
        dest.read_at(dest_parts[0].offset_bytes, &mut copied_one)
            .unwrap();
        assert_eq!(copied_one, data_one);
        let mut copied_two = vec![0u8; data_two.len()];
        dest.read_at(dest_parts[1].offset_bytes, &mut copied_two)
            .unwrap();
        assert_eq!(copied_two, data_two);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_disk_mbr_preserves_signature_and_logical_partition() {
        let source_path = temp_path("diskcln-mbr-src");
        let dest_path = temp_path("diskcln-mbr-dst");
        {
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
            let mut logical = CreatePartitionOptions::new(2 * 1024 * 1024);
            logical.mbr_type = Some(0x07);
            logical.logical = true;
            engine.create_partition(&logical).unwrap();
            engine.commit().unwrap();
            let parts = TableModel::read_from(&mut device).unwrap().partitions(512);
            let logical_part = parts.iter().find(|p| p.number == 5).unwrap();
            let data: Vec<u8> = (0..(2 * 1024 * 1024))
                .map(|index| ((index * 19 + 4) % 251) as u8)
                .collect();
            device.write_at(logical_part.offset_bytes, &data).unwrap();
            device.flush().unwrap();
        }
        let source_signature = {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            match TableModel::read_from(&mut source).unwrap() {
                TableModel::Mbr(mbr) => mbr.raw.disk_signature,
                _ => panic!("expected MBR"),
            }
        };
        {
            let mut dest = ImageDevice::create(&dest_path, 10 * 1024 * 1024, 512).unwrap();
            let journal = image_journal_path(&dest_path);
            let table = TableModel::format_mbr();
            let mut session = WriteSession::begin(&mut dest, Some(journal)).unwrap();
            table.write(&mut session, 10 * 1024 * 1024 / 512, 512).unwrap();
            session.commit().unwrap();
        }
        let report = clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(report.partitions_copied, 1);
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let dest_table = TableModel::read_from(&mut dest).unwrap();
        let dest_mbr = match &dest_table {
            TableModel::Mbr(mbr) => mbr,
            _ => panic!("expected MBR"),
        };
        assert_eq!(dest_mbr.raw.disk_signature, source_signature);
        assert_eq!(dest_mbr.logicals.len(), 1);
        let parts = dest_table.partitions(512);
        let logical = parts.iter().find(|p| p.number == 5).unwrap();
        let mut copied = vec![0u8; 2 * 1024 * 1024];
        dest.read_at(logical.offset_bytes, &mut copied).unwrap();
        let expected: Vec<u8> = (0..(2 * 1024 * 1024))
            .map(|index| ((index * 19 + 4) % 251) as u8)
            .collect();
        assert_eq!(copied, expected);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn disk_clone_recovers_on_blank_destination_after_partial_segment_copy() {
        let source_path = temp_path("diskcln-blank-src");
        let dest_path = temp_path("diskcln-blank-dst");
        let (data_one, data_two) =
            create_two_partition_gpt_image(&source_path, 16 * 1024 * 1024, 2 * 1024 * 1024, 4 * 1024 * 1024);
        // Blank destination without any partition table.
        let mut dest = ImageDevice::create(&dest_path, 16 * 1024 * 1024, 512).unwrap();
        let source_location = CloneLocation::Image(source_path.clone());
        let dest_journal = image_journal_path(&dest_path);
        let mut source = ImageDevice::open(&source_path, 512).unwrap();
        let blueprint = plan_disk_clone_blueprint(
            &mut source,
            &mut dest,
            false,
            &CloneDiskResizeOptions::default(),
            false,
        )
        .unwrap();
        let manifest_path = disk_clone_plan_path(&dest_journal);
        let manifest = DiskClonePlan {
            source: source_location.clone(),
            sector_size: blueprint.sector_size,
            dest_size_bytes: blueprint.dest_size_bytes,
            table_blob: blueprint.table_blob.clone(),
            segments: blueprint.segments.clone(),
            next_partition: 0,
        };
        manifest.save_atomic(&manifest_path).unwrap();
        // Simulate a crash during the first segment copy: leave a partial copy
        // plan and the first chunk written into the blank destination.
        let segment = blueprint.segments[0].clone();
        let chunk_size = 512 * 1024u64;
        let mut copy_plan = CopyPlan::new(
            segment.source_offset,
            segment.dest_offset,
            segment.copy_size,
            blueprint.sector_size,
            chunk_size,
            encode_context(&CloneContext {
                source: source_location,
                finalize: CloneFinalize::Plain,
            }),
        )
        .unwrap();
        let copy_path = copy_plan_path(&dest_journal);
        let mut first = vec![0u8; chunk_size as usize];
        source.read_at(segment.source_offset, &mut first).unwrap();
        dest.write_at(segment.dest_offset, &first).unwrap();
        dest.flush().unwrap();
        copy_plan.next_chunk = 1;
        copy_plan.save_atomic(&copy_path).unwrap();
        drop(source);
        drop(dest);

        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        assert!(recover_disk_clone_plan(&mut dest, &dest_journal).unwrap());
        assert!(!manifest_path.exists());
        assert!(!copy_path.exists());
        let table = TableModel::read_from(&mut dest).unwrap();
        let parts = table.partitions(512);
        assert_eq!(parts.len(), 2);
        let mut copied_one = vec![0u8; data_one.len()];
        dest.read_at(parts[0].offset_bytes, &mut copied_one)
            .unwrap();
        assert_eq!(copied_one, data_one);
        let mut copied_two = vec![0u8; data_two.len()];
        dest.read_at(parts[1].offset_bytes, &mut copied_two)
            .unwrap();
        assert_eq!(copied_two, data_two);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn disk_clone_plan_recovers_after_partial_copy() {
        let source_path = temp_path("diskcln-recover-src");
        let dest_path = temp_path("diskcln-recover-dst");
        let (data_one, data_two) =
            create_two_partition_gpt_image(&source_path, 16 * 1024 * 1024, 2 * 1024 * 1024, 4 * 1024 * 1024);
        format_gpt_image(&dest_path, 16 * 1024 * 1024);
        let source_location = CloneLocation::Image(source_path.clone());
        let dest_journal = image_journal_path(&dest_path);
        let mut source = ImageDevice::open(&source_path, 512).unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let blueprint = plan_disk_clone_blueprint(
            &mut source,
            &mut dest,
            false,
            &CloneDiskResizeOptions::default(),
            false,
        )
        .unwrap();
        let manifest_path = disk_clone_plan_path(&dest_journal);
        let manifest = DiskClonePlan {
            source: source_location.clone(),
            sector_size: blueprint.sector_size,
            dest_size_bytes: blueprint.dest_size_bytes,
            table_blob: blueprint.table_blob.clone(),
            segments: blueprint.segments.clone(),
            next_partition: 1,
        };
        // Copy only the first partition, simulating a crash before the second.
        let mut hasher = Sha256::new();
        let first = manifest.segments[0].clone();
        copy_disk_segment(
            &mut source,
            &mut dest,
            &source_location,
            &dest_journal,
            &first,
            manifest.sector_size,
            &mut |_, _| {},
            &|| false,
            &mut hasher,
        )
        .unwrap();
        manifest.save_atomic(&manifest_path).unwrap();
        drop(source);
        drop(dest);

        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        assert!(recover_disk_clone_plan(&mut dest, &dest_journal).unwrap());
        assert!(!manifest_path.exists());
        let table = TableModel::read_from(&mut dest).unwrap();
        let parts = table.partitions(512);
        assert_eq!(parts.len(), 2);
        let mut copied_one = vec![0u8; data_one.len()];
        dest.read_at(parts[0].offset_bytes, &mut copied_one)
            .unwrap();
        assert_eq!(copied_one, data_one);
        let mut copied_two = vec![0u8; data_two.len()];
        dest.read_at(parts[1].offset_bytes, &mut copied_two)
            .unwrap();
        assert_eq!(copied_two, data_two);

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    #[ignore = "requiere administrador y crea una instantánea VSS temporal del volumen C:"]
    fn vss_clone_source_reads_live_system_partition() {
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
        let mut source = open_partition_source_for_clone(
            &CloneLocation::Physical(disk_index),
            partition.number,
            None,
        )
        .unwrap();
        let mut boot = vec![0u8; 512];
        source.read_at(offset, &mut boot).unwrap();
        assert_eq!(&boot[3..7], b"NTFS");
        assert_eq!(&boot[510..512], &[0x55, 0xAA]);
    }

    #[test]
    fn clone_disk_requires_preserve_or_force_for_boot_partitions() {
        let source_path = temp_path("diskcln-boot-src");
        let dest_path = temp_path("diskcln-boot-dst");
        format_gpt_image(&source_path, 8 * 1024 * 1024);
        {
            let journal = image_journal_path(&source_path);
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            let mut engine = DiskEngine::open(&mut source, Some(journal)).unwrap();
            let mut options = CreatePartitionOptions::new(2 * 1024 * 1024);
            options.gpt_type_guid =
                Some(crate::partition::gpt::parse_guid("C12A7328-F81F-11D2-BA4B-00A0C93EC93B").unwrap());
            engine.create_partition(&options).unwrap();
            engine.commit().unwrap();
        }
        format_gpt_image(&dest_path, 8 * 1024 * 1024);
        let preview = preview_clone_disk(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            true,
        )
        .unwrap();
        assert!(preview.boot_partitions);
        let blocked = clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            true,
            false,
            &mut |_, _| {},
            &|| false,
        );
        assert!(blocked.is_err());
        assert!(blocked.unwrap_err().to_string().contains("arranque"));
        let forced = clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            true,
            true,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        assert_eq!(forced.partitions_copied, 1);
        let preserved = clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        );
        assert!(preserved.is_ok());

        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    fn synthetic_exfat_clone_boot(volume_length: u64) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        sector[3..11].copy_from_slice(b"EXFAT   ");
        sector[0x48..0x50].copy_from_slice(&volume_length.to_le_bytes());
        sector[0x50..0x54].copy_from_slice(&24u32.to_le_bytes());
        sector[0x54..0x58].copy_from_slice(&64u32.to_le_bytes());
        sector[0x58..0x5C].copy_from_slice(&88u32.to_le_bytes());
        let cluster_count = volume_length.saturating_sub(88) as u32;
        sector[0x5C..0x60].copy_from_slice(&cluster_count.to_le_bytes());
        sector[0x60..0x64].copy_from_slice(&2u32.to_le_bytes());
        sector[0x64..0x68].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        sector[0x6C] = 9;
        sector[0x6D] = 0;
        sector[0x6E] = 1;
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn write_exfat_clone_volume(
        device: &mut ImageDevice,
        partition_offset: u64,
        mark_tail_cluster: Option<u32>,
    ) -> (Vec<u8>, Vec<u8>) {
        let boot = synthetic_exfat_clone_boot(8192);
        let mut region = vec![0u8; 12 * 512];
        region[..512].copy_from_slice(&boot);
        crate::fs::exfat::write_boot_region_checksum(&mut region, 512).unwrap();
        device
            .write_at(partition_offset, &region)
            .unwrap();
        device
            .write_at(partition_offset + 12 * 512, &region)
            .unwrap();
        let mut fat = vec![0u8; 64 * 512];
        fat[0..4].copy_from_slice(&0xFFFF_FFF8u32.to_le_bytes());
        fat[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        for (cluster, value) in [(2u32, 0xFFFF_FFFFu32), (3, 4), (4, 0xFFFF_FFFF)] {
            let offset = cluster as usize * 4;
            fat[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        device
            .write_at(partition_offset + 24 * 512, &fat)
            .unwrap();
        let heap = partition_offset + 88 * 512;
        let mut root = [0u8; 512];
        root[0] = 0x81;
        root[20..24].copy_from_slice(&3u32.to_le_bytes());
        root[24..32].copy_from_slice(&1013u64.to_le_bytes());
        device.write_at(heap, &root).unwrap();
        let mut bitmap = vec![0u8; 2 * 512];
        bitmap[0] = 0x07;
        if let Some(cluster) = mark_tail_cluster {
            let index = (cluster - 2) as usize;
            bitmap[index / 8] |= 1 << (index % 8);
        }
        device
            .write_at(heap + 512, &bitmap)
            .unwrap();
        let pattern: Vec<u8> = (0..2048).map(|index| ((index * 13 + 5) % 251) as u8).collect();
        device
            .write_at(heap + 3 * 512, &pattern)
            .unwrap();
        (root[..24].to_vec(), pattern)
    }

    #[test]
    fn clone_disk_grows_exfat_filesystem_on_larger_destination() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-exfatgrow-src");
        let dest_path = temp_path("diskcln-exfatgrow-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            8 * mib,
            &[(4 * mib, None, "EXFAT")],
        );
        let partition_offset = offsets[0];
        let (root_prefix, pattern) = {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            let data = write_exfat_clone_volume(&mut source, partition_offset, None);
            source.flush().unwrap();
            data
        };
        format_gpt_image(&dest_path, 16 * mib);
        clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let parts = TableModel::read_from(&mut dest).unwrap().partitions(512);
        assert_eq!(parts.len(), 1);
        let part = &parts[0];
        assert_eq!(part.offset_bytes, partition_offset);
        assert_eq!(part.size_bytes, 14 * mib);
        let mut regions = vec![0u8; 24 * 512];
        dest.read_at(part.offset_bytes, &mut regions).unwrap();
        for region in regions.as_chunks::<{ 12 * 512 }>().0 {
            crate::fs::exfat::verify_boot_region_checksum(region, 512).unwrap();
        }
        let boot = crate::fs::exfat::parse_boot_sector(&regions[..512]).unwrap();
        assert_eq!(boot.volume_length, 14 * mib / 512);
        assert!(boot.fat_length > 64);
        assert!(boot.cluster_heap_offset > 88);
        assert_eq!(
            boot.cluster_count as u64,
            boot.volume_length - boot.cluster_heap_offset as u64
        );
        let new_heap = part.offset_bytes + boot.cluster_heap_offset as u64 * 512;
        let mut root = vec![0u8; 512];
        dest.read_at(new_heap, &mut root).unwrap();
        assert_eq!(&root[..24], root_prefix.as_slice());
        assert!(u64::from_le_bytes(root[24..32].try_into().unwrap()) > 1013);
        let mut copied = vec![0u8; pattern.len()];
        dest.read_at(new_heap + 3 * 512, &mut copied).unwrap();
        assert_eq!(copied, pattern);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_disk_shrinks_exfat_filesystem_when_tail_is_free() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-exfatshrink-src");
        let dest_path = temp_path("diskcln-exfatshrink-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            8 * mib,
            &[(4 * mib, None, "EXFAT")],
        );
        let partition_offset = offsets[0];
        let pattern = {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            let (_, pattern) = write_exfat_clone_volume(&mut source, partition_offset, None);
            source.flush().unwrap();
            pattern
        };
        format_gpt_image(&dest_path, 4 * mib);
        clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let parts = TableModel::read_from(&mut dest).unwrap().partitions(512);
        assert_eq!(parts.len(), 1);
        let part = &parts[0];
        assert_eq!(part.offset_bytes, partition_offset);
        assert_eq!(part.size_bytes, 2 * mib);
        let mut regions = vec![0u8; 24 * 512];
        dest.read_at(part.offset_bytes, &mut regions).unwrap();
        for region in regions.as_chunks::<{ 12 * 512 }>().0 {
            crate::fs::exfat::verify_boot_region_checksum(region, 512).unwrap();
        }
        let boot = crate::fs::exfat::parse_boot_sector(&regions[..512]).unwrap();
        assert_eq!(boot.volume_length, 2 * mib / 512);
        assert_eq!(boot.cluster_count, 4008);
        let mut root = vec![0u8; 512];
        dest.read_at(part.offset_bytes + 88 * 512, &mut root).unwrap();
        assert_eq!(root[0], 0x81);
        assert_eq!(
            u64::from_le_bytes(root[24..32].try_into().unwrap()),
            4008u64.div_ceil(8)
        );
        let mut copied = vec![0u8; pattern.len()];
        dest.read_at(part.offset_bytes + (88 + 3) * 512, &mut copied)
            .unwrap();
        assert_eq!(copied, pattern);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_disk_reports_exfat_tail_issue_in_preview() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-exfattail-src");
        let dest_path = temp_path("diskcln-exfattail-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            8 * mib,
            &[(4 * mib, None, "EXFAT")],
        );
        let partition_offset = offsets[0];
        {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            write_exfat_clone_volume(&mut source, partition_offset, Some(8000));
            source.flush().unwrap();
        }
        format_gpt_image(&dest_path, 4 * mib);
        let preview = preview_clone_disk_with_options(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            &CloneDiskResizeOptions::default(),
        )
        .unwrap();
        assert_eq!(preview.layout[0].filesystem, "exfat");
        assert_eq!(
            preview.layout[0].resize_issue.as_deref(),
            Some("exfat_tail")
        );
        let blocked = clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        );
        assert!(blocked.is_err());
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    fn verify_moved_exfat_partition(
        device: &mut ImageDevice,
        offset: u64,
        size: u64,
        root_prefix: &[u8],
        pattern: &[u8],
    ) {
        let mut regions = vec![0u8; 24 * 512];
        device.read_at(offset, &mut regions).unwrap();
        for region in regions.as_chunks::<{ 12 * 512 }>().0 {
            crate::fs::exfat::verify_boot_region_checksum(region, 512).unwrap();
        }
        let boot = crate::fs::exfat::parse_boot_sector(&regions[..512]).unwrap();
        assert_eq!(boot.partition_offset, offset / 512);
        assert_eq!(boot.volume_length, size / 512);
        assert_eq!(
            boot.cluster_count as u64,
            boot.volume_length - boot.cluster_heap_offset as u64
        );
        let heap = offset + boot.cluster_heap_offset as u64 * 512;
        let mut root = vec![0u8; 512];
        device.read_at(heap, &mut root).unwrap();
        assert_eq!(&root[..24], root_prefix);
        let mut copied = vec![0u8; pattern.len()];
        device.read_at(heap + 3 * 512, &mut copied).unwrap();
        assert_eq!(copied, pattern);
    }

    #[test]
    fn clone_disk_moves_and_grows_exfat_partition() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-exfatmove-grow-src");
        let dest_path = temp_path("diskcln-exfatmove-grow-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            16 * mib,
            &[(2 * mib, None, "RAW"), (4 * mib, None, "EXFAT")],
        );
        let exfat_offset = offsets[1];
        let (root_prefix, pattern) = {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            let data = write_exfat_clone_volume(&mut source, exfat_offset, None);
            source.flush().unwrap();
            data
        };
        format_gpt_image(&dest_path, 32 * mib);
        clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let parts = TableModel::read_from(&mut dest).unwrap().partitions(512);
        assert_eq!(parts.len(), 2);
        let part = &parts[1];
        assert_ne!(part.offset_bytes, exfat_offset);
        assert!(part.size_bytes > 4 * mib);
        verify_moved_exfat_partition(
            &mut dest,
            part.offset_bytes,
            part.size_bytes,
            &root_prefix,
            &pattern,
        );
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_disk_moves_and_shrinks_exfat_partition() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-exfatmove-shrink-src");
        let dest_path = temp_path("diskcln-exfatmove-shrink-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            16 * mib,
            &[(4 * mib, None, "RAW"), (4 * mib, None, "EXFAT")],
        );
        let exfat_offset = offsets[1];
        let (root_prefix, pattern) = {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            let data = write_exfat_clone_volume(&mut source, exfat_offset, None);
            source.flush().unwrap();
            data
        };
        format_gpt_image(&dest_path, 8 * mib);
        clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let parts = TableModel::read_from(&mut dest).unwrap().partitions(512);
        assert_eq!(parts.len(), 2);
        let part = &parts[1];
        assert_ne!(part.offset_bytes, exfat_offset);
        assert!(part.size_bytes < 4 * mib);
        verify_moved_exfat_partition(
            &mut dest,
            part.offset_bytes,
            part.size_bytes,
            &root_prefix,
            &pattern,
        );
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_disk_converts_fat16_to_fat12_when_shrinking() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-fatconv-shrink-src");
        let dest_path = temp_path("diskcln-fatconv-shrink-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            16 * mib,
            &[(8 * mib, None, "FAT")],
        );
        let partition_offset = offsets[0];
        let tail_cluster = 15000u32;
        let data_pattern: Vec<u8> = (0..512)
            .map(|index| ((index * 19 + 3) % 251) as u8)
            .collect();
        {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            write_fat16_partition(&mut source, partition_offset, 16384, 64);
            let mut fat = vec![0u8; 64 * 512];
            fat[0..2].copy_from_slice(&0xFFF8u16.to_le_bytes());
            fat[2..4].copy_from_slice(&0xFFFFu16.to_le_bytes());
            let entry_offset = tail_cluster as usize * 2;
            fat[entry_offset..entry_offset + 2].copy_from_slice(&0xFFFFu16.to_le_bytes());
            source.write_at(partition_offset + 512, &fat).unwrap();
            source
                .write_at(partition_offset + (1 + 64) * 512, &fat)
                .unwrap();
            let mut root = vec![0u8; 32 * 512];
            root[0..11].copy_from_slice(b"A          ");
            root[11] = 0x20;
            root[26..28].copy_from_slice(&(tail_cluster as u16).to_le_bytes());
            source
                .write_at(partition_offset + 129 * 512, &root)
                .unwrap();
            let cluster_offset =
                partition_offset + (161 + (tail_cluster as u64 - 2)) * 512;
            source.write_at(cluster_offset, &data_pattern).unwrap();
            source.flush().unwrap();
        }
        format_gpt_image(&dest_path, 4 * mib);
        clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let parts = TableModel::read_from(&mut dest).unwrap().partitions(512);
        assert_eq!(parts.len(), 1);
        let part = &parts[0];
        assert_eq!(part.offset_bytes, partition_offset);
        assert_eq!(part.size_bytes, 2 * mib);
        let mut boot_bytes = vec![0u8; 512];
        dest.read_at(part.offset_bytes, &mut boot_bytes).unwrap();
        let boot = crate::fs::fat::parse_boot_sector(&boot_bytes).unwrap();
        assert_eq!(boot.fat_type, crate::fs::fat::FatType::Fat12);
        assert_eq!(boot.total_sectors(), 2 * mib / 512);
        let root_sector = 1 + 2 * boot.fat_size_sectors() as u64;
        let mut root = vec![0u8; 32 * 512];
        dest.read_at(part.offset_bytes + root_sector * 512, &mut root)
            .unwrap();
        assert_eq!(&root[0..11], b"A          ");
        let new_cluster = u16::from_le_bytes([root[26], root[27]]) as u32;
        assert_ne!(new_cluster, tail_cluster);
        assert!(new_cluster <= boot.cluster_count().unwrap() + 1);
        let data_offset = part.offset_bytes
            + (boot.data_start_sector() + (new_cluster as u64 - 2)) * 512;
        let mut copied = vec![0u8; data_pattern.len()];
        dest.read_at(data_offset, &mut copied).unwrap();
        assert_eq!(copied, data_pattern);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    #[test]
    fn clone_disk_converts_fat16_to_fat32_when_growing() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-fatconv-grow-src");
        let dest_path = temp_path("diskcln-fatconv-grow-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            8 * mib,
            &[(4 * mib, None, "FAT")],
        );
        let partition_offset = offsets[0];
        let data_pattern: Vec<u8> = (0..512)
            .map(|index| ((index * 23 + 7) % 251) as u8)
            .collect();
        {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            write_fat16_partition(&mut source, partition_offset, 8192, 32);
            let mut fat = vec![0u8; 32 * 512];
            fat[0..2].copy_from_slice(&0xFFF8u16.to_le_bytes());
            fat[2..4].copy_from_slice(&0xFFFFu16.to_le_bytes());
            fat[5 * 2..5 * 2 + 2].copy_from_slice(&0xFFFFu16.to_le_bytes());
            source.write_at(partition_offset + 512, &fat).unwrap();
            source
                .write_at(partition_offset + (1 + 32) * 512, &fat)
                .unwrap();
            let mut root = vec![0u8; 32 * 512];
            root[0..11].copy_from_slice(b"A          ");
            root[11] = 0x20;
            root[26..28].copy_from_slice(&5u16.to_le_bytes());
            source
                .write_at(partition_offset + 65 * 512, &root)
                .unwrap();
            source
                .write_at(
                    partition_offset + (97 + (5 - 2)) * 512,
                    &data_pattern,
                )
                .unwrap();
            source.flush().unwrap();
        }
        format_gpt_image(&dest_path, 40 * mib);
        clone_disk_between_locations(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(dest_path.clone()),
            false,
            false,
            &mut |_, _| {},
            &|| false,
        )
        .unwrap();
        let mut dest = ImageDevice::open(&dest_path, 512).unwrap();
        let parts = TableModel::read_from(&mut dest).unwrap().partitions(512);
        assert_eq!(parts.len(), 1);
        let part = &parts[0];
        assert_eq!(part.offset_bytes, partition_offset);
        assert_eq!(part.size_bytes, 38 * mib);
        let mut boot_bytes = vec![0u8; 512];
        dest.read_at(part.offset_bytes, &mut boot_bytes).unwrap();
        let boot = crate::fs::fat::parse_boot_sector(&boot_bytes).unwrap();
        assert_eq!(boot.fat_type, crate::fs::fat::FatType::Fat32);
        assert_eq!(boot.total_sectors(), 38 * mib / 512);
        let root_sector =
            boot.data_start_sector() + (boot.root_cluster as u64 - 2);
        let root_offset = part.offset_bytes + root_sector * 512;
        let mut root = vec![0u8; 512];
        dest.read_at(root_offset, &mut root).unwrap();
        assert_eq!(&root[0..11], b"A          ");
        let low = u16::from_le_bytes([root[26], root[27]]) as u32;
        let high = u16::from_le_bytes([root[20], root[21]]) as u32;
        let cluster = low | (high << 16);
        assert_eq!(cluster, 5);
        let data_offset = part.offset_bytes
            + (boot.data_start_sector() + (cluster as u64 - 2)) * 512;
        let mut copied = vec![0u8; data_pattern.len()];
        dest.read_at(data_offset, &mut copied).unwrap();
        assert_eq!(copied, data_pattern);
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&dest_path));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&dest_path);
    }

    fn synthetic_ntfs_clone_boot(total_sectors: u64) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        sector[3..11].copy_from_slice(b"NTFS    ");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 8;
        sector[0x15] = 0xF8;
        sector[0x1C..0x20].copy_from_slice(&2048u32.to_le_bytes());
        sector[0x28..0x30].copy_from_slice(&total_sectors.to_le_bytes());
        sector[0x30..0x38].copy_from_slice(&100u64.to_le_bytes());
        sector[0x38..0x40].copy_from_slice(&2u64.to_le_bytes());
        sector[0x40] = 0xF6;
        sector[0x44] = 1;
        sector[0x48..0x50].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    #[test]
    fn preview_reports_ntfs_resize_limitations() {
        let mib = 1024 * 1024u64;
        let source_path = temp_path("diskcln-ntfs-src");
        let grow_dest = temp_path("diskcln-ntfs-grow-dst");
        let shrink_dest = temp_path("diskcln-ntfs-shrink-dst");
        let offsets = create_gpt_partitions_with_types(
            &source_path,
            8 * mib,
            &[(4 * mib, None, "NTFS")],
        );
        let partition_offset = offsets[0];
        {
            let mut source = ImageDevice::open(&source_path, 512).unwrap();
            let boot = synthetic_ntfs_clone_boot(4 * mib / 512);
            source.write_at(partition_offset, &boot).unwrap();
            source
                .write_at(partition_offset + 4 * mib - 512, &boot)
                .unwrap();
            source.flush().unwrap();
        }
        format_gpt_image(&grow_dest, 16 * mib);
        format_gpt_image(&shrink_dest, 4 * mib);
        let grow = preview_clone_disk_with_options(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(grow_dest.clone()),
            false,
            &CloneDiskResizeOptions::default(),
        )
        .unwrap();
        assert_eq!(grow.layout[0].filesystem, "ntfs");
        assert_eq!(
            grow.layout[0].resize_issue.as_deref(),
            Some("ntfs_image_grow")
        );
        let shrink = preview_clone_disk_with_options(
            &CloneLocation::Image(source_path.clone()),
            &CloneLocation::Image(shrink_dest.clone()),
            false,
            &CloneDiskResizeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            shrink.layout[0].resize_issue.as_deref(),
            Some("ntfs_shrink")
        );
        assert!(
            clone_disk_between_locations(
                &CloneLocation::Image(source_path.clone()),
                &CloneLocation::Image(grow_dest.clone()),
                false,
                false,
                &mut |_, _| {},
                &|| false,
            )
            .is_err()
        );
        assert!(
            clone_disk_between_locations(
                &CloneLocation::Image(source_path.clone()),
                &CloneLocation::Image(shrink_dest.clone()),
                false,
                false,
                &mut |_, _| {},
                &|| false,
            )
            .is_err()
        );
        let _ = std::fs::remove_file(image_journal_path(&source_path));
        let _ = std::fs::remove_file(image_journal_path(&grow_dest));
        let _ = std::fs::remove_file(image_journal_path(&shrink_dest));
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&grow_dest);
        let _ = std::fs::remove_file(&shrink_dest);
    }
}
