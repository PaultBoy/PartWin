use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crc32fast::Hasher;

use crate::block::BlockDevice;
use crate::error::{Error, Result};

const PLAN_MAGIC: &[u8; 8] = b"PWGROW01";
const CHUNK_MAGIC: &[u8; 8] = b"PWGRCHK1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKind {
    Fat,
    Exfat,
    FatConvert,
}

impl PlanKind {
    fn encode(self) -> u32 {
        match self {
            PlanKind::Fat => 1,
            PlanKind::Exfat => 2,
            PlanKind::FatConvert => 3,
        }
    }

    fn decode(value: u32) -> Result<Self> {
        match value {
            1 => Ok(PlanKind::Fat),
            2 => Ok(PlanKind::Exfat),
            3 => Ok(PlanKind::FatConvert),
            _ => Err(Error::Operation(
                "plan de crecimiento con tipo desconocido".into(),
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GrowPlan {
    pub kind: PlanKind,
    pub partition_offset: u64,
    pub old_data_offset: u64,
    pub new_data_offset: u64,
    pub copy_bytes: u64,
    pub chunk_size: u64,
    pub next_chunk: u64,
    pub total_chunks: u64,
    pub old_fat_size: u32,
    pub new_fat_size: u32,
    pub new_heap_offset: u32,
    pub new_total_sectors: u64,
    pub added_clusters: u32,
    pub copy_from_end: bool,
    pub old_boot_sector: [u8; 512],
}

impl GrowPlan {
    #[allow(clippy::too_many_arguments)]
    fn build(
        kind: PlanKind,
        partition_offset: u64,
        old_data_offset: u64,
        new_data_offset: u64,
        copy_bytes: u64,
        chunk_size: u64,
        old_fat_size: u32,
        new_fat_size: u32,
        new_heap_offset: u32,
        new_total_sectors: u64,
        added_clusters: u32,
        copy_from_end: bool,
        old_boot_sector: [u8; 512],
    ) -> Result<Self> {
        if chunk_size == 0 || copy_bytes == 0 {
            return Err(Error::Operation("plan de crecimiento inválido".into()));
        }
        if kind != PlanKind::FatConvert && new_fat_size < old_fat_size {
            return Err(Error::Operation(
                "plan de crecimiento con FAT más pequeña que la actual".into(),
            ));
        }
        let total_chunks = copy_bytes.div_ceil(chunk_size);
        Ok(Self {
            kind,
            partition_offset,
            old_data_offset,
            new_data_offset,
            copy_bytes,
            chunk_size,
            next_chunk: 0,
            total_chunks,
            old_fat_size,
            new_fat_size,
            new_heap_offset,
            new_total_sectors,
            added_clusters,
            copy_from_end,
            old_boot_sector,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_fat(
        partition_offset: u64,
        old_data_offset: u64,
        new_data_offset: u64,
        copy_bytes: u64,
        chunk_size: u64,
        old_fat_size: u32,
        new_fat_size: u32,
        new_total_sectors: u64,
        added_clusters: u32,
        old_boot_sector: [u8; 512],
    ) -> Result<Self> {
        Self::build(
            PlanKind::Fat,
            partition_offset,
            old_data_offset,
            new_data_offset,
            copy_bytes,
            chunk_size,
            old_fat_size,
            new_fat_size,
            0,
            new_total_sectors,
            added_clusters,
            true,
            old_boot_sector,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_fat_convert(
        partition_offset: u64,
        old_data_offset: u64,
        new_data_offset: u64,
        copy_bytes: u64,
        chunk_size: u64,
        old_fat_size: u32,
        new_fat_size: u32,
        new_root_cluster: u32,
        new_total_sectors: u64,
        target_type_code: u32,
        copy_from_end: bool,
        old_boot_sector: [u8; 512],
    ) -> Result<Self> {
        Self::build(
            PlanKind::FatConvert,
            partition_offset,
            old_data_offset,
            new_data_offset,
            copy_bytes,
            chunk_size,
            old_fat_size,
            new_fat_size,
            new_root_cluster,
            new_total_sectors,
            target_type_code,
            copy_from_end,
            old_boot_sector,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_exfat(
        partition_offset: u64,
        old_data_offset: u64,
        new_data_offset: u64,
        copy_bytes: u64,
        chunk_size: u64,
        old_fat_size: u32,
        new_fat_size: u32,
        new_heap_offset: u32,
        new_total_sectors: u64,
        old_boot_sector: [u8; 512],
    ) -> Result<Self> {
        Self::build(
            PlanKind::Exfat,
            partition_offset,
            old_data_offset,
            new_data_offset,
            copy_bytes,
            chunk_size,
            old_fat_size,
            new_fat_size,
            new_heap_offset,
            new_total_sectors,
            0,
            true,
            old_boot_sector,
        )
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(609);
        bytes.extend_from_slice(PLAN_MAGIC);
        bytes.extend_from_slice(&self.kind.encode().to_le_bytes());
        bytes.extend_from_slice(&self.partition_offset.to_le_bytes());
        bytes.extend_from_slice(&self.old_data_offset.to_le_bytes());
        bytes.extend_from_slice(&self.new_data_offset.to_le_bytes());
        bytes.extend_from_slice(&self.copy_bytes.to_le_bytes());
        bytes.extend_from_slice(&self.chunk_size.to_le_bytes());
        bytes.extend_from_slice(&self.total_chunks.to_le_bytes());
        bytes.extend_from_slice(&self.next_chunk.to_le_bytes());
        bytes.extend_from_slice(&self.old_fat_size.to_le_bytes());
        bytes.extend_from_slice(&self.new_fat_size.to_le_bytes());
        bytes.extend_from_slice(&self.new_heap_offset.to_le_bytes());
        bytes.extend_from_slice(&self.new_total_sectors.to_le_bytes());
        bytes.extend_from_slice(&self.added_clusters.to_le_bytes());
        bytes.push(u8::from(self.copy_from_end));
        bytes.extend_from_slice(&self.old_boot_sector);
        let crc = crc32(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 609 || &bytes[..8] != PLAN_MAGIC {
            return Err(Error::Operation(
                "plan de crecimiento inválido o truncado".into(),
            ));
        }
        let stored_crc = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap());
        if crc32(&bytes[..bytes.len() - 4]) != stored_crc {
            return Err(Error::Operation(
                "CRC del plan de crecimiento no coincide".into(),
            ));
        }
        let mut offset = 8usize;
        let read_u32 = |offset: &mut usize| -> u32 {
            let value = u32::from_le_bytes(bytes[*offset..*offset + 4].try_into().unwrap());
            *offset += 4;
            value
        };
        let read_u64 = |offset: &mut usize| -> u64 {
            let value = u64::from_le_bytes(bytes[*offset..*offset + 8].try_into().unwrap());
            *offset += 8;
            value
        };
        let kind = PlanKind::decode(read_u32(&mut offset))?;
        let partition_offset = read_u64(&mut offset);
        let old_data_offset = read_u64(&mut offset);
        let new_data_offset = read_u64(&mut offset);
        let copy_bytes = read_u64(&mut offset);
        let chunk_size = read_u64(&mut offset);
        let total_chunks = read_u64(&mut offset);
        let next_chunk = read_u64(&mut offset);
        let old_fat_size = read_u32(&mut offset);
        let new_fat_size = read_u32(&mut offset);
        let new_heap_offset = read_u32(&mut offset);
        let new_total_sectors = read_u64(&mut offset);
        let added_clusters = read_u32(&mut offset);
        let copy_from_end = bytes[offset] != 0;
        offset += 1;
        let mut old_boot_sector = [0u8; 512];
        old_boot_sector.copy_from_slice(&bytes[offset..offset + 512]);
        if chunk_size == 0
            || next_chunk > total_chunks
            || total_chunks != copy_bytes.div_ceil(chunk_size)
            || (kind != PlanKind::FatConvert && new_fat_size < old_fat_size)
        {
            return Err(Error::Operation("plan de crecimiento inconsistente".into()));
        }
        Ok(Self {
            kind,
            partition_offset,
            old_data_offset,
            new_data_offset,
            copy_bytes,
            chunk_size,
            next_chunk,
            total_chunks,
            old_fat_size,
            new_fat_size,
            new_heap_offset,
            new_total_sectors,
            added_clusters,
            copy_from_end,
            old_boot_sector,
        })
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        write_file_atomic(path, &self.encode())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;
        Self::decode(&bytes)
    }

    pub(crate) fn chunk_range(&self, index: u64) -> (u64, u64) {
        if self.copy_from_end {
            let end = self.copy_bytes - index * self.chunk_size;
            let start = end.saturating_sub(self.chunk_size);
            (start, end - start)
        } else {
            let start = (index * self.chunk_size).min(self.copy_bytes);
            let end = (start + self.chunk_size).min(self.copy_bytes);
            (start, end - start)
        }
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
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp_path, path)?;
        }
    }
    Ok(())
}

pub fn plan_paths(journal_path: &Path) -> (PathBuf, PathBuf) {
    (
        journal_path.with_extension("growplan"),
        journal_path.with_extension("growchunk"),
    )
}

pub fn remove_plan_files(journal_path: &Path) {
    let (plan_path, chunk_path) = plan_paths(journal_path);
    let _ = std::fs::remove_file(plan_path);
    let _ = std::fs::remove_file(chunk_path);
}

fn load_staged_chunk(path: &Path, chunk_index: u64, expected_len: u64) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok()?;
    if data.len() < 28 || &data[..8] != CHUNK_MAGIC {
        return None;
    }
    let stored_index = u64::from_le_bytes(data[8..16].try_into().ok()?);
    let stored_len = u64::from_le_bytes(data[16..24].try_into().ok()?);
    if stored_index != chunk_index
        || stored_len != expected_len
        || data.len() as u64 != 28 + expected_len
    {
        return None;
    }
    let stored_crc = u32::from_le_bytes(data[24..28].try_into().ok()?);
    let payload = &data[28..];
    if payload.len() as u64 != expected_len || crc32(payload) != stored_crc {
        return None;
    }
    Some(payload.to_vec())
}

fn store_staged_chunk(path: &Path, chunk_index: u64, payload: &[u8]) -> Result<()> {
    let mut bytes = Vec::with_capacity(28 + payload.len());
    bytes.extend_from_slice(CHUNK_MAGIC);
    bytes.extend_from_slice(&chunk_index.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&crc32(payload).to_le_bytes());
    bytes.extend_from_slice(payload);
    write_file_atomic(path, &bytes)
}

pub(crate) fn read_device_range(
    device: &mut dyn BlockDevice,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>> {
    let dss = device.sector_size() as u64;
    if offset.is_multiple_of(dss) && len.is_multiple_of(dss as usize) {
        let mut data = vec![0u8; len];
        device.read_at(offset, &mut data)?;
        return Ok(data);
    }
    let aligned_start = offset / dss * dss;
    let within = (offset - aligned_start) as usize;
    let total = (within + len).div_ceil(dss as usize) * dss as usize;
    let mut buffer = vec![0u8; total];
    device.read_at(aligned_start, &mut buffer)?;
    Ok(buffer[within..within + len].to_vec())
}

pub(crate) fn write_device_range(
    device: &mut dyn BlockDevice,
    offset: u64,
    data: &[u8],
) -> Result<()> {
    let dss = device.sector_size() as u64;
    if offset.is_multiple_of(dss) && data.len().is_multiple_of(dss as usize) {
        device.write_at(offset, data)?;
        return Ok(());
    }
    let aligned_start = offset / dss * dss;
    let within = (offset - aligned_start) as usize;
    let total = (within + data.len()).div_ceil(dss as usize) * dss as usize;
    let mut buffer = vec![0u8; total];
    device.read_at(aligned_start, &mut buffer)?;
    buffer[within..within + data.len()].copy_from_slice(data);
    device.write_at(aligned_start, &buffer)
}

/// Copies remaining chunks of the data-region shift plan. Chunks are processed
/// from the end of the data region towards the start so a forward shift never
/// overwrites unread source data. Each chunk is staged with CRC before writing
/// its destination and the persisted `next_chunk` advances after the flush.
pub fn run_shift_copy(
    device: &mut dyn BlockDevice,
    plan: &mut GrowPlan,
    plan_path: &Path,
    chunk_path: &Path,
) -> Result<()> {
    while plan.next_chunk < plan.total_chunks {
        let index = plan.next_chunk;
        let (offset_in_data, len) = plan.chunk_range(index);
        let src = plan.old_data_offset + offset_in_data;
        let dst = plan.new_data_offset + offset_in_data;
        let payload = match load_staged_chunk(chunk_path, index, len) {
            Some(data) => data,
            None => {
                let data = read_device_range(device, src, len as usize)?;
                store_staged_chunk(chunk_path, index, &data)?;
                data
            }
        };
        write_device_range(device, dst, &payload)?;
        device.flush()?;
        plan.next_chunk += 1;
        plan.save_atomic(plan_path)?;
    }
    let _ = std::fs::remove_file(chunk_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_roundtrip_and_chunk_ranges() {
        let plan = GrowPlan::new_fat(
            4096,
            1_000_000,
            1_010_000,
            25_000,
            10_000,
            100,
            110,
            20_000,
            5,
            [0x5A; 512],
        )
        .unwrap();
        let decoded = GrowPlan::decode(&plan.encode()).unwrap();
        assert_eq!(decoded.kind, PlanKind::Fat);
        assert_eq!(decoded.next_chunk, 0);
        assert_eq!(decoded.total_chunks, 3);
        assert_eq!(decoded.chunk_range(0), (15_000, 10_000));
        assert_eq!(decoded.chunk_range(1), (5_000, 10_000));
        assert_eq!(decoded.chunk_range(2), (0, 5_000));
    }

    #[test]
    fn shift_copy_handles_unaligned_offsets_and_resume() {
        let dir = std::env::temp_dir().join("partwin-grow-plan-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let image_path = dir.join(format!("image-{}.tmp", std::process::id()));
        let plan_path = dir.join(format!("plan-{}.tmp", std::process::id()));
        let chunk_path = dir.join(format!("chunk-{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&image_path);
        let mut device = crate::block::ImageDevice::create(&image_path, 32 * 1024, 4096).unwrap();
        let old_offset = 4608u64;
        let new_offset = 5120u64;
        let copy_bytes = 1536u64;
        let mut region = vec![0u8; copy_bytes as usize];
        for (index, byte) in region.iter_mut().enumerate() {
            *byte = ((index * 29 + 11) % 251) as u8;
        }
        write_device_range(&mut device, old_offset, &region).unwrap();
        let mut plan = GrowPlan::new_exfat(
            0,
            old_offset,
            new_offset,
            copy_bytes,
            512,
            32,
            40,
            100,
            200,
            [0x42; 512],
        )
        .unwrap();
        plan.save_atomic(&plan_path).unwrap();
        // Simulate a crash after the first (highest) chunk was copied.
        let (offset_in_data, len) = plan.chunk_range(0);
        let chunk0 = read_device_range(
            &mut device,
            plan.old_data_offset + offset_in_data,
            len as usize,
        )
        .unwrap();
        write_device_range(&mut device, plan.new_data_offset + offset_in_data, &chunk0).unwrap();
        plan.next_chunk = 1;
        plan.save_atomic(&plan_path).unwrap();
        run_shift_copy(&mut device, &mut plan, &plan_path, &chunk_path).unwrap();
        assert_eq!(plan.next_chunk, plan.total_chunks);
        assert!(!chunk_path.exists());
        let copied = read_device_range(&mut device, new_offset, copy_bytes as usize).unwrap();
        assert_eq!(copied, region);
        // Bytes outside the copy range in the surrounding device sectors stay untouched.
        let before = read_device_range(&mut device, 0, old_offset as usize).unwrap();
        assert!(before.iter().all(|&byte| byte == 0));
        let after = read_device_range(
            &mut device,
            new_offset + copy_bytes,
            8192 - (new_offset + copy_bytes) as usize,
        )
        .unwrap();
        assert!(after.iter().all(|&byte| byte == 0));
        drop(device);
        let _ = std::fs::remove_file(&image_path);
        let _ = std::fs::remove_file(&plan_path);
        let _ = std::fs::remove_file(&chunk_path);
    }

    #[test]
    fn forward_copy_direction_encodes_and_orders_chunks_from_start() {
        let plan = GrowPlan::new_fat_convert(
            0,
            1_000,
            500,
            300,
            100,
            10,
            8,
            0,
            1_000,
            2,
            false,
            [0x11; 512],
        )
        .unwrap();
        let decoded = GrowPlan::decode(&plan.encode()).unwrap();
        assert_eq!(decoded.kind, PlanKind::FatConvert);
        assert!(!decoded.copy_from_end);
        assert_eq!(decoded.chunk_range(0), (0, 100));
        assert_eq!(decoded.chunk_range(1), (100, 100));
        assert_eq!(decoded.chunk_range(2), (200, 100));
    }

    #[test]
    fn exfat_plan_roundtrip() {
        let plan = GrowPlan::new_exfat(
            1 << 20,
            2_000_000,
            2_100_000,
            64 * 1024,
            32 * 1024,
            128,
            256,
            4000,
            200_000,
            [0xA5; 512],
        )
        .unwrap();
        let decoded = GrowPlan::decode(&plan.encode()).unwrap();
        assert_eq!(decoded.kind, PlanKind::Exfat);
        assert_eq!(decoded.new_heap_offset, 4000);
        assert_eq!(decoded.new_total_sectors, 200_000);
    }
}
