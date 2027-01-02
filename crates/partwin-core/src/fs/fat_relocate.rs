use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crc32fast::Hasher;

use crate::block::BlockDevice;
use crate::error::{Error, Result};
use crate::fs::fat::{self, FatBootSector, FatType};
use crate::grow_plan::{read_device_range, write_device_range};
use crate::journal::WriteSession;

const PLAN_MAGIC: &[u8; 8] = b"PWFATRL1";
const FAT_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const COPY_CHUNK_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FatRelocationPlan {
    pub partition_offset: u64,
    pub new_cluster_count: u32,
    pub old_boot_sector: [u8; 512],
    pub pairs: Vec<(u32, u32)>,
}

impl FatRelocationPlan {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + 8 + 4 + 4 + 512 + self.pairs.len() * 8 + 4);
        bytes.extend_from_slice(PLAN_MAGIC);
        bytes.extend_from_slice(&self.partition_offset.to_le_bytes());
        bytes.extend_from_slice(&self.new_cluster_count.to_le_bytes());
        bytes.extend_from_slice(&(self.pairs.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&self.old_boot_sector);
        for (old, new) in &self.pairs {
            bytes.extend_from_slice(&old.to_le_bytes());
            bytes.extend_from_slice(&new.to_le_bytes());
        }
        let crc = crc32(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let header_len = 8 + 8 + 4 + 4 + 512;
        if bytes.len() < header_len + 4 || &bytes[..8] != PLAN_MAGIC {
            return Err(Error::Operation(
                "plan de reubicación FAT inválido o truncado".into(),
            ));
        }
        let body_len = bytes.len() - 4;
        let stored_crc = u32::from_le_bytes(bytes[body_len..].try_into().unwrap());
        if crc32(&bytes[..body_len]) != stored_crc {
            return Err(Error::Operation(
                "CRC del plan de reubicación FAT no coincide".into(),
            ));
        }
        let partition_offset = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let new_cluster_count = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
        let pair_count = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
        let expected_len = header_len
            .checked_add(pair_count.checked_mul(8).ok_or_else(|| {
                Error::Operation("plan de reubicación FAT demasiado grande".into())
            })?)
            .and_then(|len| len.checked_add(4))
            .ok_or_else(|| Error::Operation("plan de reubicación FAT demasiado grande".into()))?;
        if bytes.len() != expected_len {
            return Err(Error::Operation(
                "plan de reubicación FAT con longitud inconsistente".into(),
            ));
        }
        let mut old_boot_sector = [0u8; 512];
        old_boot_sector.copy_from_slice(&bytes[24..536]);
        let mut pairs = Vec::with_capacity(pair_count);
        let mut offset = header_len;
        for _ in 0..pair_count {
            let old = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
            let new = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());
            pairs.push((old, new));
            offset += 8;
        }
        Ok(Self {
            partition_offset,
            new_cluster_count,
            old_boot_sector,
            pairs,
        })
    }

    fn save_atomic(&self, path: &Path) -> Result<()> {
        write_file_atomic(path, &self.encode())
    }

    fn load(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;
        Self::decode(&bytes)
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

pub fn plan_path(journal_path: &Path) -> PathBuf {
    journal_path.with_extension("fatreloc")
}

pub fn remove_plan_file(journal_path: &Path) {
    let _ = std::fs::remove_file(plan_path(journal_path));
}

struct Geometry {
    partition_offset: u64,
    bps: u64,
    sectors_per_cluster: u64,
    cluster_size: u64,
    reserved_sectors: u64,
    num_fats: u64,
    fat_size_sectors: u64,
    data_start_sector: u64,
    old_cluster_count: u32,
    first_tail: u32,
    last_cluster: u32,
}

impl Geometry {
    fn new(
        boot: &FatBootSector,
        partition_offset: u64,
        new_cluster_count: u32,
    ) -> Result<Self> {
        let old_cluster_count = boot
            .cluster_count()
            .ok_or_else(|| Error::InvalidTable("FAT data region is empty or inverted".into()))?;
        let bps = boot.bytes_per_sector as u64;
        let sectors_per_cluster = boot.sectors_per_cluster as u64;
        let reserved_sectors = boot.reserved_sectors as u64;
        let num_fats = boot.num_fats as u64;
        let root_dir_sectors = boot.root_dir_sectors() as u64;
        let fat_size_sectors = boot.fat_size_sectors() as u64;
        let data_start_sector =
            reserved_sectors + num_fats * fat_size_sectors + root_dir_sectors;
        let first_tail = new_cluster_count
            .checked_add(2)
            .ok_or_else(|| Error::Operation("límite de clusters FAT desbordado".into()))?;
        let last_cluster = old_cluster_count
            .checked_add(1)
            .ok_or_else(|| Error::Operation("cantidad de clusters FAT desbordada".into()))?;
        let fat_size_bytes = fat_size_sectors * bps;
        let needed_fat_bytes = match boot.fat_type {
            FatType::Fat12 => boot
                .fat_entry_byte_offset(last_cluster)
                .and_then(|offset| offset.checked_add(2))
                .ok_or_else(|| Error::InvalidTable("offset de FAT12 desbordado".into()))?,
            FatType::Fat16 => (last_cluster as u64 + 1) * 2,
            FatType::Fat32 => (last_cluster as u64 + 1) * 4,
        };
        if needed_fat_bytes > fat_size_bytes {
            return Err(Error::InvalidTable(
                "la tabla FAT es demasiado pequeña para la cantidad de clusters".into(),
            ));
        }
        Ok(Self {
            partition_offset,
            bps,
            sectors_per_cluster,
            cluster_size: bps * sectors_per_cluster,
            reserved_sectors,
            num_fats,
            fat_size_sectors,
            data_start_sector,
            old_cluster_count,
            first_tail,
            last_cluster,
        })
    }

    fn fat1_offset(&self) -> u64 {
        self.partition_offset + self.reserved_sectors * self.bps
    }

    fn fat_copy_offset(&self, copy: u64) -> u64 {
        self.partition_offset
            + (self.reserved_sectors + copy * self.fat_size_sectors) * self.bps
    }

    fn cluster_abs(&self, cluster: u32) -> Result<u64> {
        if cluster < 2 || cluster > self.last_cluster {
            return Err(Error::InvalidTable(format!(
                "cluster FAT {cluster} fuera del rango válido (2..={})",
                self.last_cluster
            )));
        }
        let sector = self
            .data_start_sector
            .checked_add((cluster - 2) as u64 * self.sectors_per_cluster)
            .ok_or_else(|| Error::Operation("offset de cluster FAT desbordado".into()))?;
        self.partition_offset
            .checked_add(
                sector
                    .checked_mul(self.bps)
                    .ok_or_else(|| Error::Operation("offset de cluster FAT desbordado".into()))?,
            )
            .ok_or_else(|| Error::Operation("offset de cluster FAT desbordado".into()))
    }
}

fn eoc_threshold(boot: &FatBootSector) -> u32 {
    match boot.fat_type {
        FatType::Fat12 => 0x0FF8,
        FatType::Fat16 => 0xFFF8,
        FatType::Fat32 => 0x0FFF_FFF8,
    }
}

fn bad_marker(boot: &FatBootSector) -> u32 {
    match boot.fat_type {
        FatType::Fat12 => 0x0FF7,
        FatType::Fat16 => 0xFFF7,
        FatType::Fat32 => 0x0FFF_FFF7,
    }
}

fn is_eoc(boot: &FatBootSector, value: u32) -> bool {
    value >= eoc_threshold(boot)
}

fn is_bad(boot: &FatBootSector, value: u32) -> bool {
    value == bad_marker(boot)
}

fn read_fat_entry(
    device: &mut dyn BlockDevice,
    fat_offset: u64,
    boot: &FatBootSector,
    cluster: u32,
) -> Result<u32> {
    let byte_offset = boot
        .fat_entry_byte_offset(cluster)
        .ok_or_else(|| Error::InvalidTable("offset de entrada FAT desbordado".into()))?;
    match boot.fat_type {
        FatType::Fat12 => {
            let bytes = read_device_range(device, fat_offset + byte_offset, 2)?;
            let raw = u16::from_le_bytes([bytes[0], bytes[1]]);
            Ok(if cluster.is_multiple_of(2) {
                (raw & 0x0FFF) as u32
            } else {
                ((raw >> 4) & 0x0FFF) as u32
            })
        }
        FatType::Fat16 => {
            let bytes = read_device_range(device, fat_offset + byte_offset, 2)?;
            Ok(u16::from_le_bytes([bytes[0], bytes[1]]) as u32)
        }
        FatType::Fat32 => {
            let bytes = read_device_range(device, fat_offset + byte_offset, 4)?;
            Ok(u32::from_le_bytes(bytes.try_into().unwrap()) & 0x0FFF_FFFF)
        }
    }
}

fn scan_fat_entries(
    device: &mut dyn BlockDevice,
    fat_offset: u64,
    boot: &FatBootSector,
    first_cluster: u32,
    end_cluster_exclusive: u32,
    mut callback: impl FnMut(u32, u32) -> Result<bool>,
) -> Result<()> {
    if first_cluster >= end_cluster_exclusive {
        return Ok(());
    }
    let fat_size_bytes = boot.fat_size_sectors() as u64 * boot.bytes_per_sector as u64;
    match boot.fat_type {
        FatType::Fat12 => {
            let start_byte = boot
                .fat_entry_byte_offset(first_cluster)
                .ok_or_else(|| Error::InvalidTable("offset de FAT12 desbordado".into()))?;
            let end_byte = boot
                .fat_entry_byte_offset(end_cluster_exclusive - 1)
                .and_then(|offset| offset.checked_add(2))
                .ok_or_else(|| Error::InvalidTable("offset de FAT12 desbordado".into()))?;
            if end_byte > fat_size_bytes {
                return Err(Error::InvalidTable(
                    "la tabla FAT12 es demasiado pequeña para la cantidad de clusters".into(),
                ));
            }
            let bytes = read_device_range(
                device,
                fat_offset + start_byte,
                usize::try_from(end_byte - start_byte)
                    .map_err(|_| Error::InvalidTable("FAT12 demasiado grande".into()))?,
            )?;
            for cluster in first_cluster..end_cluster_exclusive {
                let offset = (boot
                    .fat_entry_byte_offset(cluster)
                    .ok_or_else(|| Error::InvalidTable("offset de FAT12 desbordado".into()))?
                    - start_byte) as usize;
                let raw = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
                let value = if cluster.is_multiple_of(2) {
                    (raw & 0x0FFF) as u32
                } else {
                    ((raw >> 4) & 0x0FFF) as u32
                };
                if !callback(cluster, value)? {
                    break;
                }
            }
        }
        FatType::Fat16 | FatType::Fat32 => {
            let entry_size = if boot.fat_type == FatType::Fat16 { 2usize } else { 4usize };
            let end_byte = end_cluster_exclusive as u64 * entry_size as u64;
            if end_byte > fat_size_bytes {
                return Err(Error::InvalidTable(
                    "la tabla FAT es demasiado pequeña para la cantidad de clusters".into(),
                ));
            }
            let entries_per_chunk = (FAT_CHUNK_BYTES / entry_size) as u32;
            let mut cluster = first_cluster;
            while cluster < end_cluster_exclusive {
                let count = (end_cluster_exclusive - cluster).min(entries_per_chunk);
                let bytes = read_device_range(
                    device,
                    fat_offset + cluster as u64 * entry_size as u64,
                    count as usize * entry_size,
                )?;
                for index in 0..count as usize {
                    let value = if entry_size == 2 {
                        u16::from_le_bytes(
                            bytes[index * 2..index * 2 + 2].try_into().unwrap(),
                        ) as u32
                    } else {
                        u32::from_le_bytes(
                            bytes[index * 4..index * 4 + 4].try_into().unwrap(),
                        ) & 0x0FFF_FFFF
                    };
                    if !callback(cluster + index as u32, value)? {
                        return Ok(());
                    }
                }
                cluster += count;
            }
        }
    }
    Ok(())
}

struct Mapping<'a> {
    pairs: &'a [(u32, u32)],
    first_tail: u32,
    last_cluster: u32,
}

impl<'a> Mapping<'a> {
    fn new(pairs: &'a [(u32, u32)], first_tail: u32, last_cluster: u32) -> Self {
        Self {
            pairs,
            first_tail,
            last_cluster,
        }
    }

    fn lookup(&self, cluster: u32) -> Option<u32> {
        if cluster < self.first_tail || cluster > self.last_cluster {
            return None;
        }
        self.pairs
            .binary_search_by_key(&cluster, |&(old, _)| old)
            .ok()
            .map(|index| self.pairs[index].1)
    }

    fn resolve(&self, cluster: u32) -> Result<u32> {
        if cluster < self.first_tail || cluster > self.last_cluster {
            return Ok(cluster);
        }
        self.lookup(cluster).ok_or_else(|| {
            Error::InvalidTable(format!(
                "el volumen referencia al cluster {cluster} de la cola sin que esté asignado en el plan de reubicación"
            ))
        })
    }
}

fn validate_plan(plan: &FatRelocationPlan, boot: &FatBootSector, geom: &Geometry) -> Result<()> {
    if plan.pairs.is_empty() {
        return Err(Error::Operation(
            "plan de reubicación FAT sin clusters para mover".into(),
        ));
    }
    if plan.new_cluster_count == 0 || plan.new_cluster_count >= geom.old_cluster_count {
        return Err(Error::Operation(
            "plan de reubicación FAT con límite de clusters inválido".into(),
        ));
    }
    let low_limit = plan
        .new_cluster_count
        .checked_add(1)
        .ok_or_else(|| Error::Operation("límite de clusters FAT desbordado".into()))?;
    let mut previous_old = 0u32;
    let mut previous_new = 0u32;
    for &(old, new) in &plan.pairs {
        if old < geom.first_tail || old > geom.last_cluster {
            return Err(Error::Operation(format!(
                "plan de reubicación FAT con cluster origen {old} fuera de la cola"
            )));
        }
        if new < 2 || new > low_limit {
            return Err(Error::Operation(format!(
                "plan de reubicación FAT con cluster destino {new} fuera de la zona conservada"
            )));
        }
        if old <= previous_old || new <= previous_new {
            return Err(Error::Operation(
                "plan de reubicación FAT con pares desordenados o duplicados".into(),
            ));
        }
        previous_old = old;
        previous_new = new;
    }
    let _ = boot;
    Ok(())
}

fn classify_tail_entry(
    boot: &FatBootSector,
    cluster: u32,
    value: u32,
    old_cluster_count: u32,
) -> Result<bool> {
    if value == 0 {
        return Ok(false);
    }
    if is_bad(boot, value) {
        return Err(Error::Operation(format!(
            "el cluster {cluster} de la zona a recortar está marcado como dañado; no se puede reducir el volumen"
        )));
    }
    if is_eoc(boot, value) {
        return Ok(true);
    }
    if value < 2 || value > old_cluster_count + 1 {
        return Err(Error::InvalidTable(format!(
            "entrada FAT inválida para el cluster {cluster} de la cola (valor {value:#x})"
        )));
    }
    Ok(true)
}

/// Builds a relocation plan for clusters allocated in the part of a FAT
/// filesystem that would be removed by shrinking to `new_cluster_count`.
/// Returns `None` when the tail is already free.
pub fn plan_shrink_relocation(
    device: &mut dyn BlockDevice,
    partition_offset: u64,
    new_cluster_count: u32,
) -> Result<Option<FatRelocationPlan>> {
    let boot_bytes = read_device_range(device, partition_offset, 512)?;
    let boot = fat::parse_boot_sector(&boot_bytes)?;
    let old_cluster_count = boot
        .cluster_count()
        .ok_or_else(|| Error::InvalidTable("el volumen FAT no tiene clusters válidos".into()))?;
    if new_cluster_count == 0 || new_cluster_count >= old_cluster_count {
        return Ok(None);
    }
    let mut old_boot_sector = [0u8; 512];
    old_boot_sector.copy_from_slice(&boot_bytes[..512]);
    let geom = Geometry::new(&boot, partition_offset, new_cluster_count)?;
    if geom.first_tail > geom.last_cluster {
        return Ok(None);
    }

    let mut tail_allocated = Vec::new();
    scan_fat_entries(
        device,
        geom.fat1_offset(),
        &boot,
        geom.first_tail,
        geom.last_cluster + 1,
        |cluster, value| {
            if classify_tail_entry(&boot, cluster, value, old_cluster_count)? {
                tail_allocated.push(cluster);
            }
            Ok(true)
        },
    )?;
    if tail_allocated.is_empty() {
        return Ok(None);
    }

    let needed = tail_allocated.len();
    let low_end = new_cluster_count
        .checked_add(2)
        .ok_or_else(|| Error::Operation("límite de clusters FAT desbordado".into()))?;
    let mut free_clusters = Vec::with_capacity(needed);
    scan_fat_entries(
        device,
        geom.fat1_offset(),
        &boot,
        2,
        low_end,
        |cluster, value| {
            if value == 0 {
                free_clusters.push(cluster);
                if free_clusters.len() >= needed {
                    return Ok(false);
                }
            }
            Ok(true)
        },
    )?;
    if free_clusters.len() < needed {
        return Err(Error::Operation(format!(
            "no hay suficientes clusters libres por debajo del nuevo límite para reubicar {} clusters de la cola (faltan {})",
            needed,
            needed - free_clusters.len()
        )));
    }
    let pairs: Vec<(u32, u32)> = tail_allocated
        .into_iter()
        .zip(free_clusters)
        .collect();
    let plan = FatRelocationPlan {
        partition_offset,
        new_cluster_count,
        old_boot_sector,
        pairs,
    };
    validate_plan(&plan, &boot, &geom)?;
    let mapping = Mapping::new(&plan.pairs, geom.first_tail, geom.last_cluster);
    // Validate the directory tree and references before any write happens.
    let _ = collect_directory_updates(device, &geom, &boot, &mapping)?;
    Ok(Some(plan))
}

#[derive(Debug, Clone, Copy)]
enum EntryLocation {
    Fixed { abs_offset: u64 },
    Cluster {
        cluster: u32,
        offset_in_cluster: u64,
    },
}

#[derive(Debug, Clone, Copy)]
struct DirectoryUpdate {
    location: EntryLocation,
    old_first: u32,
    new_first: u32,
}

struct DirectoryScanState {
    updates: Vec<DirectoryUpdate>,
    visited_dirs: HashSet<u32>,
    pending: Vec<u32>,
}

fn is_dot_entry(entry: &[u8]) -> bool {
    entry[0] == b'.'
        && (entry[1..11].iter().all(|&byte| byte == b' ')
            || (entry[1] == b'.' && entry[2..11].iter().all(|&byte| byte == b' ')))
}

fn process_directory_entry(
    entry: &[u8],
    location: EntryLocation,
    boot: &FatBootSector,
    geom: &Geometry,
    mapping: &Mapping<'_>,
    state: &mut DirectoryScanState,
) -> Result<bool> {
    if entry[0] == 0x00 {
        return Ok(true);
    }
    if entry[0] == 0xE5 {
        return Ok(false);
    }
    let attributes = entry[11];
    if attributes == 0x0F || attributes & 0x08 != 0 {
        return Ok(false);
    }
    let low = u16::from_le_bytes([entry[26], entry[27]]) as u32;
    let high = if boot.fat_type == FatType::Fat32 {
        u16::from_le_bytes([entry[20], entry[21]]) as u32
    } else {
        0
    };
    let first = low | (high << 16);
    let dot = is_dot_entry(entry);
    if first != 0 {
        if first < 2 || first > geom.last_cluster {
            return Err(Error::InvalidTable(format!(
                "entrada de directorio FAT con cluster inicial inválido {first}"
            )));
        }
        let mapped = mapping.resolve(first)?;
        if mapped != first {
            state.updates.push(DirectoryUpdate {
                location,
                old_first: first,
                new_first: mapped,
            });
        }
    }
    if !dot && attributes & 0x10 != 0 && first != 0 {
        if !state.visited_dirs.insert(first) {
            return Err(Error::InvalidTable(format!(
                "directorio FAT con cluster {first} referenciado más de una vez o en ciclo"
            )));
        }
        state.pending.push(first);
    }
    Ok(false)
}

fn scan_fixed_root(
    device: &mut dyn BlockDevice,
    geom: &Geometry,
    boot: &FatBootSector,
    mapping: &Mapping<'_>,
    state: &mut DirectoryScanState,
) -> Result<()> {
    let root_start_sector =
        geom.reserved_sectors + geom.num_fats * geom.fat_size_sectors;
    let root_abs = geom.partition_offset + root_start_sector * geom.bps;
    let root_entries = boot.root_entry_count as usize;
    let root_bytes = root_entries
        .checked_mul(32)
        .ok_or_else(|| Error::InvalidTable("directorio raíz FAT demasiado grande".into()))?;
    let bytes = read_device_range(device, root_abs, root_bytes)?;
    for index in 0..root_entries {
        let entry = &bytes[index * 32..(index + 1) * 32];
        let location = EntryLocation::Fixed {
            abs_offset: root_abs + index as u64 * 32,
        };
        if process_directory_entry(entry, location, boot, geom, mapping, state)? {
            break;
        }
    }
    Ok(())
}

fn scan_directory_chain(
    device: &mut dyn BlockDevice,
    geom: &Geometry,
    boot: &FatBootSector,
    mapping: &Mapping<'_>,
    state: &mut DirectoryScanState,
    dir_start: u32,
) -> Result<()> {
    let cluster_size = usize::try_from(geom.cluster_size)
        .map_err(|_| Error::InvalidTable("tamaño de cluster FAT demasiado grande".into()))?;
    let entries_per_cluster = cluster_size / 32;
    let mut visited_chain = HashSet::new();
    let mut current = dir_start;
    loop {
        if current < 2 || current > geom.last_cluster {
            return Err(Error::InvalidTable(format!(
                "cadena de directorio FAT con cluster fuera de rango {current}"
            )));
        }
        if !visited_chain.insert(current) {
            return Err(Error::InvalidTable(format!(
                "cadena del directorio FAT {dir_start} contiene un ciclo en el cluster {current}"
            )));
        }
        if visited_chain.len() as u64 > geom.old_cluster_count as u64 {
            return Err(Error::InvalidTable(
                "cadena de directorio FAT demasiado larga".into(),
            ));
        }
        let destination_cluster = mapping.resolve(current)?;
        let bytes = read_device_range(device, geom.cluster_abs(current)?, cluster_size)?;
        for index in 0..entries_per_cluster {
            let entry = &bytes[index * 32..(index + 1) * 32];
            let location = EntryLocation::Cluster {
                cluster: destination_cluster,
                offset_in_cluster: index as u64 * 32,
            };
            if process_directory_entry(entry, location, boot, geom, mapping, state)? {
                return Ok(());
            }
        }
        let next = read_fat_entry(device, geom.fat1_offset(), boot, current)?;
        if is_bad(boot, next) {
            return Err(Error::Operation(format!(
                "la cadena del directorio FAT {dir_start} referencia un cluster dañado"
            )));
        }
        if next == 0 {
            return Err(Error::InvalidTable(format!(
                "la cadena del directorio FAT {dir_start} referencia un cluster libre"
            )));
        }
        if is_eoc(boot, next) {
            break;
        }
        if next < 2 || next > geom.last_cluster {
            return Err(Error::InvalidTable(format!(
                "la cadena del directorio FAT {dir_start} apunta al cluster inválido {next}"
            )));
        }
        current = next;
    }
    Ok(())
}

fn collect_directory_updates(
    device: &mut dyn BlockDevice,
    geom: &Geometry,
    boot: &FatBootSector,
    mapping: &Mapping<'_>,
) -> Result<Vec<DirectoryUpdate>> {
    let mut state = DirectoryScanState {
        updates: Vec::new(),
        visited_dirs: HashSet::new(),
        pending: Vec::new(),
    };
    if boot.fat_type == FatType::Fat32 {
        if boot.root_cluster < 2 || boot.root_cluster > geom.last_cluster {
            return Err(Error::InvalidTable(
                "cluster raíz FAT32 fuera del rango válido".into(),
            ));
        }
        state.visited_dirs.insert(boot.root_cluster);
        state.pending.push(boot.root_cluster);
    } else {
        scan_fixed_root(device, geom, boot, mapping, &mut state)?;
    }
    while let Some(dir_start) = state.pending.pop() {
        scan_directory_chain(device, geom, boot, mapping, &mut state, dir_start)?;
    }
    Ok(state.updates)
}

fn get_entry_slice(boot: &FatBootSector, bytes: &[u8], cluster: u32) -> Result<u32> {
    let offset = boot
        .fat_entry_byte_offset(cluster)
        .ok_or_else(|| Error::InvalidTable("offset de entrada FAT desbordado".into()))?
        as usize;
    match boot.fat_type {
        FatType::Fat12 => {
            if offset + 2 > bytes.len() {
                return Err(Error::InvalidTable("tabla FAT12 truncada".into()));
            }
            let raw = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
            Ok(if cluster.is_multiple_of(2) {
                (raw & 0x0FFF) as u32
            } else {
                ((raw >> 4) & 0x0FFF) as u32
            })
        }
        FatType::Fat16 => {
            if offset + 2 > bytes.len() {
                return Err(Error::InvalidTable("tabla FAT16 truncada".into()));
            }
            Ok(u16::from_le_bytes([bytes[offset], bytes[offset + 1]]) as u32)
        }
        FatType::Fat32 => {
            if offset + 4 > bytes.len() {
                return Err(Error::InvalidTable("tabla FAT32 truncada".into()));
            }
            Ok(u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) & 0x0FFF_FFFF)
        }
    }
}

fn set_entry_slice(boot: &FatBootSector, bytes: &mut [u8], cluster: u32, value: u32) -> Result<()> {
    let offset = boot
        .fat_entry_byte_offset(cluster)
        .ok_or_else(|| Error::InvalidTable("offset de entrada FAT desbordado".into()))?
        as usize;
    match boot.fat_type {
        FatType::Fat12 => {
            if offset + 2 > bytes.len() {
                return Err(Error::InvalidTable("tabla FAT12 truncada".into()));
            }
            let raw = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
            let updated = if cluster.is_multiple_of(2) {
                (raw & 0xF000) | ((value as u16) & 0x0FFF)
            } else {
                (raw & 0x000F) | ((value as u16 & 0x0FFF) << 4)
            };
            bytes[offset..offset + 2].copy_from_slice(&updated.to_le_bytes());
        }
        FatType::Fat16 => {
            if offset + 2 > bytes.len() {
                return Err(Error::InvalidTable("tabla FAT16 truncada".into()));
            }
            bytes[offset..offset + 2].copy_from_slice(&(value as u16).to_le_bytes());
        }
        FatType::Fat32 => {
            if offset + 4 > bytes.len() {
                return Err(Error::InvalidTable("tabla FAT32 truncada".into()));
            }
            bytes[offset..offset + 4]
                .copy_from_slice(&(value & 0x0FFF_FFFF).to_le_bytes());
        }
    }
    Ok(())
}

fn transform_entry_value(
    cluster: u32,
    old_value: u32,
    pair_index: &mut usize,
    new_index: &mut usize,
    pairs: &[(u32, u32)],
    new_entries: &[(u32, u32)],
    mapping: &Mapping<'_>,
) -> Result<u32> {
    if *pair_index < pairs.len() && pairs[*pair_index].0 == cluster {
        *pair_index += 1;
        return Ok(0);
    }
    if *new_index < new_entries.len() && new_entries[*new_index].0 == cluster {
        let value = new_entries[*new_index].1;
        *new_index += 1;
        return Ok(value);
    }
    mapping.resolve(old_value)
}

fn read_session_range(
    session: &mut WriteSession<'_>,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>> {
    let dss = session.sector_size() as u64;
    if offset.is_multiple_of(dss) && len.is_multiple_of(dss as usize) {
        let mut buffer = vec![0u8; len];
        session.read_at(offset, &mut buffer)?;
        return Ok(buffer);
    }
    let aligned_start = offset / dss * dss;
    let within = (offset - aligned_start) as usize;
    let total = (within + len).div_ceil(dss as usize) * dss as usize;
    let mut buffer = vec![0u8; total];
    session.read_at(aligned_start, &mut buffer)?;
    Ok(buffer[within..within + len].to_vec())
}

fn journal_write_bytes(session: &mut WriteSession<'_>, offset: u64, data: &[u8]) -> Result<()> {
    let dss = session.sector_size() as u64;
    let aligned_start = offset / dss * dss;
    let within = (offset - aligned_start) as usize;
    let total = (within + data.len()).div_ceil(dss as usize) * dss as usize;
    let mut buffer = vec![0u8; total];
    session.read_at(aligned_start, &mut buffer)?;
    buffer[within..within + data.len()].copy_from_slice(data);
    session.write_at(aligned_start, &buffer)
}

fn journal_transform_bytes(
    session: &mut WriteSession<'_>,
    offset: u64,
    len: usize,
    transform: impl FnOnce(&mut [u8]) -> Result<()>,
) -> Result<()> {
    let dss = session.sector_size() as u64;
    let aligned_start = offset / dss * dss;
    let within = (offset - aligned_start) as usize;
    let total = (within + len).div_ceil(dss as usize) * dss as usize;
    let mut buffer = vec![0u8; total];
    session.read_at(aligned_start, &mut buffer)?;
    transform(&mut buffer[within..within + len])?;
    session.write_at(aligned_start, &buffer)
}

fn transform_fat32_copy(
    session: &mut WriteSession<'_>,
    copy_offset: u64,
    boot: &FatBootSector,
    geom: &Geometry,
    mapping: &Mapping<'_>,
    pairs: &[(u32, u32)],
    new_entries: &[(u32, u32)],
) -> Result<()> {
    let total_entries = geom.old_cluster_count as u64 + 2;
    let chunk_entries = (FAT_CHUNK_BYTES / 4) as u64;
    let mut pair_index = 0usize;
    let mut new_index = 0usize;
    let mut start = 0u64;
    while start < total_entries {
        let count = (total_entries - start).min(chunk_entries) as usize;
        let len = count * 4;
        let abs = copy_offset + start * 4;
        let old_bytes = read_session_range(session, abs, len)?;
        let mut new_bytes = old_bytes.clone();
        let mut changed = false;
        for index in 0..count {
            let cluster = (start + index as u64) as u32;
            let raw = u32::from_le_bytes(old_bytes[index * 4..index * 4 + 4].try_into().unwrap());
            let old_value = raw & 0x0FFF_FFFF;
            let new_value = transform_entry_value(
                cluster,
                old_value,
                &mut pair_index,
                &mut new_index,
                pairs,
                new_entries,
                mapping,
            )?;
            if new_value != old_value {
                new_bytes[index * 4..index * 4 + 4]
                    .copy_from_slice(&(new_value & 0x0FFF_FFFF).to_le_bytes());
                changed = true;
            }
        }
        if changed {
            journal_write_bytes(session, abs, &new_bytes)?;
        }
        start += count as u64;
    }
    if pair_index != pairs.len() || new_index != new_entries.len() {
        return Err(Error::Operation(
            "plan de reubicación FAT inconsistente al transformar FAT32".into(),
        ));
    }
    let _ = boot;
    Ok(())
}

fn transform_small_fat_copy(
    session: &mut WriteSession<'_>,
    copy_offset: u64,
    boot: &FatBootSector,
    geom: &Geometry,
    mapping: &Mapping<'_>,
    pairs: &[(u32, u32)],
    new_entries: &[(u32, u32)],
) -> Result<()> {
    let total_entries = geom.old_cluster_count + 2;
    let last_cluster = total_entries - 1;
    let needed_bytes = match boot.fat_type {
        FatType::Fat12 => boot
            .fat_entry_byte_offset(last_cluster)
            .and_then(|offset| offset.checked_add(2))
            .ok_or_else(|| Error::InvalidTable("offset de FAT12 desbordado".into()))?,
        FatType::Fat16 => total_entries as u64 * 2,
        FatType::Fat32 => {
            return Err(Error::Operation(
                "transformación FAT32 invocada sobre una tabla FAT32".into(),
            ));
        }
    };
    let needed_len = usize::try_from(needed_bytes)
        .map_err(|_| Error::InvalidTable("tabla FAT pequeña demasiado grande".into()))?;
    let old_bytes = read_session_range(session, copy_offset, needed_len)?;
    let mut new_bytes = old_bytes.clone();
    let mut pair_index = 0usize;
    let mut new_index = 0usize;
    let mut changed = false;
    for cluster in 0..total_entries {
        let old_value = get_entry_slice(boot, &old_bytes, cluster)?;
        let new_value = transform_entry_value(
            cluster,
            old_value,
            &mut pair_index,
            &mut new_index,
            pairs,
            new_entries,
            mapping,
        )?;
        if new_value != old_value {
            set_entry_slice(boot, &mut new_bytes, cluster, new_value)?;
            changed = true;
        }
    }
    if pair_index != pairs.len() || new_index != new_entries.len() {
        return Err(Error::Operation(
            "plan de reubicación FAT inconsistente al transformar la FAT".into(),
        ));
    }
    if changed {
        journal_write_bytes(session, copy_offset, &new_bytes)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelocationState {
    Uncommitted,
    Committed,
    Stale,
    Mixed,
}

fn check_state(
    device: &mut dyn BlockDevice,
    boot: &FatBootSector,
    geom: &Geometry,
    pairs: &[(u32, u32)],
) -> Result<RelocationState> {
    let mut pair_index = 0usize;
    let mut pair_old_nonzero = 0usize;
    let mut pair_old_zero = 0usize;
    let mut tail_nonzero = 0u64;
    scan_fat_entries(
        device,
        geom.fat1_offset(),
        boot,
        geom.first_tail,
        geom.last_cluster + 1,
        |cluster, value| {
            if value != 0 {
                tail_nonzero += 1;
            }
            if pair_index < pairs.len() && pairs[pair_index].0 == cluster {
                if value != 0 {
                    pair_old_nonzero += 1;
                } else {
                    pair_old_zero += 1;
                }
                pair_index += 1;
            }
            Ok(true)
        },
    )?;
    if pair_index != pairs.len() {
        return Err(Error::Operation(
            "plan de reubicación FAT no coincide con los clusters de la cola".into(),
        ));
    }

    let max_new = pairs
        .iter()
        .map(|&(_, new)| new)
        .max()
        .ok_or_else(|| Error::Operation("plan de reubicación FAT vacío".into()))?;
    let mut new_index = 0usize;
    let mut pair_new_zero = 0usize;
    let mut pair_new_nonzero = 0usize;
    scan_fat_entries(
        device,
        geom.fat1_offset(),
        boot,
        2,
        max_new + 1,
        |cluster, value| {
            if new_index < pairs.len() && pairs[new_index].1 == cluster {
                if value == 0 {
                    pair_new_zero += 1;
                } else {
                    pair_new_nonzero += 1;
                }
                new_index += 1;
                if new_index >= pairs.len() {
                    return Ok(false);
                }
            }
            Ok(true)
        },
    )?;
    if new_index != pairs.len() {
        return Err(Error::Operation(
            "plan de reubicación FAT no coincide con los clusters destino".into(),
        ));
    }

    let old_all_zero = pair_old_zero == pairs.len();
    let old_all_nonzero = pair_old_nonzero == pairs.len();
    let new_all_zero = pair_new_zero == pairs.len();
    let new_all_nonzero = pair_new_nonzero == pairs.len();
    if old_all_zero {
        if tail_nonzero == 0 {
            return Ok(RelocationState::Committed);
        }
        return Ok(RelocationState::Stale);
    }
    if old_all_nonzero {
        if tail_nonzero as usize != pairs.len() {
            return Ok(RelocationState::Stale);
        }
        if new_all_zero {
            return Ok(RelocationState::Uncommitted);
        }
        return Ok(RelocationState::Mixed);
    }
    if new_all_nonzero || new_all_zero {
        return Ok(RelocationState::Mixed);
    }
    Ok(RelocationState::Mixed)
}

fn copy_clusters(
    device: &mut dyn BlockDevice,
    geom: &Geometry,
    pairs: &[(u32, u32)],
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    let cluster_size = geom.cluster_size;
    if cluster_size == 0 {
        return Err(Error::InvalidTable("tamaño de cluster FAT en cero".into()));
    }
    let total_bytes = pairs.len() as u64 * cluster_size;
    let mut completed_bytes = 0u64;
    if total_bytes > 0 {
        progress(0, total_bytes);
    }
    for &(old, new) in pairs {
        let src = geom.cluster_abs(old)?;
        let dst = geom.cluster_abs(new)?;
        if src
            .checked_add(cluster_size)
            .is_none_or(|end| end > device.size_bytes())
            || dst
                .checked_add(cluster_size)
                .is_none_or(|end| end > device.size_bytes())
        {
            return Err(Error::Operation(
                "la reubicación FAT excede el tamaño del dispositivo".into(),
            ));
        }
        let mut position = 0u64;
        while position < cluster_size {
            let chunk = (cluster_size - position).min(COPY_CHUNK_BYTES);
            let data = read_device_range(device, src + position, chunk as usize)?;
            write_device_range(device, dst + position, &data)?;
            position += chunk;
        }
        completed_bytes = completed_bytes.saturating_add(cluster_size);
        progress(completed_bytes, total_bytes);
    }
    device.flush()?;
    Ok(())
}

fn apply_relocation_metadata(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    plan: &FatRelocationPlan,
    boot: &FatBootSector,
    geom: &Geometry,
    mapping: &Mapping<'_>,
) -> Result<()> {
    let pairs = &plan.pairs;
    let mut tail_values = vec![0u32; pairs.len()];
    let mut pair_index = 0usize;
    scan_fat_entries(
        device,
        geom.fat1_offset(),
        boot,
        geom.first_tail,
        geom.last_cluster + 1,
        |cluster, value| {
            if pair_index < pairs.len() && pairs[pair_index].0 == cluster {
                tail_values[pair_index] = value;
                pair_index += 1;
            }
            Ok(true)
        },
    )?;
    if pair_index != pairs.len() {
        return Err(Error::Operation(
            "plan de reubicación FAT no coincide con los clusters de la cola".into(),
        ));
    }
    let mut new_entries = Vec::with_capacity(pairs.len());
    for (index, &(old, new)) in pairs.iter().enumerate() {
        let old_value = tail_values[index];
        if old_value == 0 || is_bad(boot, old_value) {
            return Err(Error::Operation(format!(
                "el cluster {old} de la cola no está asignado de forma válida"
            )));
        }
        new_entries.push((new, mapping.resolve(old_value)?));
    }
    if !new_entries.windows(2).all(|window| window[0].0 < window[1].0) {
        return Err(Error::InvalidTable(
            "plan de reubicación FAT con destinos desordenados".into(),
        ));
    }

    let dir_updates = collect_directory_updates(device, geom, boot, mapping)?;
    let root_update = if boot.fat_type == FatType::Fat32 {
        mapping.lookup(boot.root_cluster)
    } else {
        None
    };

    let mut fsinfo_offsets = Vec::new();
    if boot.fat_type == FatType::Fat32 {
        let fsinfo_sector = boot.fsinfo_sector;
        if fsinfo_sector != 0 && fsinfo_sector != 0xFFFF {
            let abs = geom.partition_offset + fsinfo_sector as u64 * geom.bps;
            let sector = read_device_range(device, abs, 512)?;
            if fat::parse_fsinfo(&sector).is_none() {
                return Err(Error::InvalidTable("sector FSInfo FAT32 inválido".into()));
            }
            fsinfo_offsets.push(abs);
        }
        if let Some(backup) = boot.backup_boot_sector_sector() {
            let backup_fsinfo = backup + 1;
            if backup_fsinfo < boot.reserved_sectors as u64 {
                let abs = geom.partition_offset + backup_fsinfo * geom.bps;
                let sector = read_device_range(device, abs, 512)?;
                if fat::parse_fsinfo(&sector).is_some() && !fsinfo_offsets.contains(&abs) {
                    fsinfo_offsets.push(abs);
                }
            }
        }
    }
    if root_update.is_some()
        && let Some(backup) = boot.backup_boot_sector_sector()
    {
        let abs = geom.partition_offset + backup * geom.bps;
        let sector = read_device_range(device, abs, 512)?;
        let backup_boot = fat::parse_boot_sector(&sector).map_err(|err| {
            Error::Operation(format!(
                "sector de arranque de respaldo FAT32 inválido: {err}"
            ))
        })?;
        if !fat::same_volume(boot, &backup_boot) {
            return Err(Error::Operation(
                "el sector de arranque de respaldo FAT32 no coincide con el primario".into(),
            ));
        }
    }

    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    for copy in 0..geom.num_fats {
        let copy_offset = geom.fat_copy_offset(copy);
        match boot.fat_type {
            FatType::Fat32 => transform_fat32_copy(
                &mut session,
                copy_offset,
                boot,
                geom,
                mapping,
                pairs,
                &new_entries,
            )?,
            FatType::Fat12 | FatType::Fat16 => transform_small_fat_copy(
                &mut session,
                copy_offset,
                boot,
                geom,
                mapping,
                pairs,
                &new_entries,
            )?,
        }
    }
    for update in &dir_updates {
        let abs = match update.location {
            EntryLocation::Fixed { abs_offset } => abs_offset,
            EntryLocation::Cluster {
                cluster,
                offset_in_cluster,
            } => geom.cluster_abs(cluster)? + offset_in_cluster,
        };
        journal_transform_bytes(&mut session, abs, 32, |entry| {
            if entry[0] == 0xE5 || entry[0] == 0x00 {
                return Err(Error::Operation(
                    "una entrada de directorio cambió durante la reubicación FAT".into(),
                ));
            }
            let low = u16::from_le_bytes([entry[26], entry[27]]) as u32;
            let high = if boot.fat_type == FatType::Fat32 {
                u16::from_le_bytes([entry[20], entry[21]]) as u32
            } else {
                0
            };
            let current = low | (high << 16);
            if current != update.old_first {
                return Err(Error::Operation(
                    "una entrada de directorio cambió durante la reubicación FAT".into(),
                ));
            }
            entry[26..28].copy_from_slice(&(update.new_first as u16).to_le_bytes());
            if boot.fat_type == FatType::Fat32 {
                entry[20..22]
                    .copy_from_slice(&((update.new_first >> 16) as u16).to_le_bytes());
            }
            Ok(())
        })?;
    }
    if let Some(new_root) = root_update {
        let old_root = boot.root_cluster;
        journal_transform_bytes(&mut session, geom.partition_offset, 512, |sector| {
            let parsed = fat::parse_boot_sector(sector)?;
            if parsed.root_cluster != old_root || parsed.volume_id != boot.volume_id {
                return Err(Error::Operation(
                    "el sector de arranque FAT cambió durante la reubicación".into(),
                ));
            }
            sector[0x2C..0x30].copy_from_slice(&new_root.to_le_bytes());
            Ok(())
        })?;
        if let Some(backup) = boot.backup_boot_sector_sector() {
            let abs = geom.partition_offset + backup * geom.bps;
            journal_transform_bytes(&mut session, abs, 512, |sector| {
                let parsed = fat::parse_boot_sector(sector).map_err(|err| {
                    Error::Operation(format!(
                        "sector de arranque de respaldo FAT32 inválido: {err}"
                    ))
                })?;
                if !fat::same_volume(boot, &parsed) || parsed.root_cluster != old_root {
                    return Err(Error::Operation(
                        "el sector de arranque de respaldo FAT32 cambió durante la reubicación"
                            .into(),
                    ));
                }
                sector[0x2C..0x30].copy_from_slice(&new_root.to_le_bytes());
                Ok(())
            })?;
        }
    }
    for abs in fsinfo_offsets {
        journal_transform_bytes(&mut session, abs, 512, |sector| {
            if fat::parse_fsinfo(sector).is_none() {
                return Err(Error::InvalidTable("sector FSInfo FAT32 inválido".into()));
            }
            sector[492..496].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            Ok(())
        })?;
    }
    session.commit()
}

fn boot_matches_plan(
    device: &mut dyn BlockDevice,
    plan: &FatRelocationPlan,
    boot: &FatBootSector,
    mapping: &Mapping<'_>,
) -> Result<()> {
    let mut current = read_device_range(device, plan.partition_offset, 512)?;
    let expected = plan.old_boot_sector;
    if boot.fat_type == FatType::Fat32
        && let Some(new_root) = mapping.lookup(boot.root_cluster)
    {
        let current_root = u32::from_le_bytes(current[0x2C..0x30].try_into().unwrap());
        if current_root == new_root {
            current[0x2C..0x30].copy_from_slice(&boot.root_cluster.to_le_bytes());
        }
    }
    if current[..] != expected[..] {
        return Err(Error::Operation(
            "el sector de arranque FAT cambió desde el plan de reubicación pendiente".into(),
        ));
    }
    Ok(())
}

fn prepare_plan(plan: &FatRelocationPlan) -> Result<(FatBootSector, Geometry)> {
    let boot = fat::parse_boot_sector(&plan.old_boot_sector)?;
    let geom = Geometry::new(&boot, plan.partition_offset, plan.new_cluster_count)?;
    validate_plan(plan, &boot, &geom)?;
    Ok((boot, geom))
}

fn resume_or_apply(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    plan: &FatRelocationPlan,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    let (boot, geom) = prepare_plan(plan)?;
    let mapping = Mapping::new(&plan.pairs, geom.first_tail, geom.last_cluster);
    boot_matches_plan(device, plan, &boot, &mapping)?;
    match check_state(device, &boot, &geom, &plan.pairs)? {
        RelocationState::Uncommitted => {
            copy_clusters(device, &geom, &plan.pairs, progress)?;
            apply_relocation_metadata(device, journal_path, plan, &boot, &geom, &mapping)?;
            remove_plan_file(journal_path);
            Ok(())
        }
        RelocationState::Committed => {
            remove_plan_file(journal_path);
            Ok(())
        }
        RelocationState::Stale => {
            remove_plan_file(journal_path);
            Err(Error::Operation(
                "el volumen cambió desde que se preparó la reubicación FAT; se descartó el plan, reintentá la operación"
                    .into(),
            ))
        }
        RelocationState::Mixed => Err(Error::InvalidTable(
            "estado inconsistente de la reubicación FAT; no se modificó el sistema de archivos"
                .into(),
        )),
    }
}

/// Executes a previously persisted relocation plan: copies each tail cluster to
/// its free destination, flushes the data, and applies the metadata changes in
/// a single journaled transaction.
pub fn execute_relocation(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    plan: &FatRelocationPlan,
) -> Result<()> {
    let mut progress = |_done: u64, _total: u64| {};
    execute_relocation_with_progress(device, journal_path, plan, &mut progress)
}

/// Like [`execute_relocation`], reporting copied/total bytes.
pub fn execute_relocation_with_progress(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    plan: &FatRelocationPlan,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    resume_or_apply(device, journal_path, plan, progress)
}

/// Replays a persisted FAT relocation plan left by an interrupted shrink.
pub fn recover_fat_relocation_plan(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
) -> Result<bool> {
    let path = plan_path(journal_path);
    if !path.exists() {
        return Ok(false);
    }
    let plan = FatRelocationPlan::load(&path)?;
    let mut progress = |_done: u64, _total: u64| {};
    resume_or_apply(device, journal_path, &plan, &mut progress)?;
    Ok(true)
}

pub fn save_relocation_plan(path: &Path, plan: &FatRelocationPlan) -> Result<()> {
    plan.save_atomic(path)
}

/// Counts free clusters inside the first `cluster_count` clusters of a volume.
pub fn count_free_clusters(
    device: &mut dyn BlockDevice,
    partition_offset: u64,
    cluster_count: u32,
) -> Result<u32> {
    let boot_bytes = read_device_range(device, partition_offset, 512)?;
    let boot = fat::parse_boot_sector(&boot_bytes)?;
    let fat_offset = partition_offset + boot.reserved_sectors as u64 * boot.bytes_per_sector as u64;
    let end = cluster_count
        .checked_add(2)
        .ok_or_else(|| Error::Operation("cantidad de clusters FAT desbordada".into()))?;
    let mut free = 0u32;
    scan_fat_entries(device, fat_offset, &boot, 2, end, |_, value| {
        if value == 0 {
            free += 1;
        }
        Ok(true)
    })?;
    Ok(free)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::ImageDevice;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("partwin-fat-relocate-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!(
            "{name}-{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn cluster_pattern(cluster: u32, index: usize) -> u8 {
        ((cluster as usize * 37 + index * 11 + 5) % 251) as u8
    }

    fn cluster_bytes(cluster: u32) -> Vec<u8> {
        (0..512).map(|index| cluster_pattern(cluster, index)).collect()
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

    fn synthetic_fat12_boot(total_sectors: u16, fat_size: u16) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
        sector[3..11].copy_from_slice(b"MSDOS5.0");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 1;
        sector[0x0E..0x10].copy_from_slice(&1u16.to_le_bytes());
        sector[0x10] = 2;
        sector[0x11..0x13].copy_from_slice(&224u16.to_le_bytes());
        sector[0x13..0x15].copy_from_slice(&total_sectors.to_le_bytes());
        sector[0x15] = 0xF8;
        sector[0x16..0x18].copy_from_slice(&fat_size.to_le_bytes());
        sector[0x27..0x2B].copy_from_slice(&0x89AB_CDEFu32.to_le_bytes());
        sector[0x36..0x3E].copy_from_slice(b"FAT12   ");
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn synthetic_fat32_boot(total_sectors: u32, fat_size: u32) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        sector[3..11].copy_from_slice(b"MSWIN4.1");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 1;
        sector[0x0E..0x10].copy_from_slice(&32u16.to_le_bytes());
        sector[0x10] = 2;
        sector[0x13..0x15].copy_from_slice(&0u16.to_le_bytes());
        sector[0x15] = 0xF8;
        sector[0x16..0x18].copy_from_slice(&0u16.to_le_bytes());
        sector[0x20..0x24].copy_from_slice(&total_sectors.to_le_bytes());
        sector[0x24..0x28].copy_from_slice(&fat_size.to_le_bytes());
        sector[0x2C..0x30].copy_from_slice(&2u32.to_le_bytes());
        sector[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        sector[0x32..0x34].copy_from_slice(&6u16.to_le_bytes());
        sector[0x43..0x47].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        sector[0x52..0x5A].copy_from_slice(b"FAT32   ");
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn synthetic_fsinfo(free_count: u32, next_free: u32) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
        sector[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
        sector[488..492].copy_from_slice(&free_count.to_le_bytes());
        sector[492..496].copy_from_slice(&next_free.to_le_bytes());
        sector[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
        sector
    }

    fn entry_first_cluster(entry: &[u8], boot: &FatBootSector) -> u32 {
        let low = u16::from_le_bytes([entry[26], entry[27]]) as u32;
        let high = if boot.fat_type == FatType::Fat32 {
            u16::from_le_bytes([entry[20], entry[21]]) as u32
        } else {
            0
        };
        low | (high << 16)
    }

    fn set_root_entry_first(bytes: &mut [u8], index: usize, cluster: u32) {
        let entry = &mut bytes[index * 32..(index + 1) * 32];
        entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    }

    fn create_fat16_fixture(name: &str) -> (ImageDevice, PathBuf, FatBootSector) {
        let image_path = temp_path(&format!("{name}.img"));
        let journal_path = temp_path(&format!("{name}.journal"));
        let boot_bytes = synthetic_fat16_boot(5073, 20);
        let boot = fat::parse_boot_sector(&boot_bytes).unwrap();
        let mut device = ImageDevice::create(&image_path, 8 * 1024 * 1024, 512).unwrap();
        device.write_at(0, &boot_bytes).unwrap();
        let bos = fat::parse_boot_sector(&boot_bytes).unwrap();
        let mut fat = vec![0u8; 20 * 512];
        for (cluster, value) in [
            (2u32, 4203u32),
            (4203, 4204),
            (4204, 0xFFFF),
            (4300, 4301),
            (4301, 0xFFFF),
            (4400, 0xFFFF),
            (4500, 0xFFFF),
        ] {
            set_entry_slice(&bos, &mut fat, cluster, value).unwrap();
        }
        write_device_range(&mut device, 512, &fat).unwrap();
        write_device_range(&mut device, 21 * 512, &fat).unwrap();
        let mut root = vec![0u8; 512 * 32];
        root[0] = b'A';
        root[11] = 0x20;
        set_root_entry_first(&mut root, 0, 2);
        root[32] = b'B';
        root[32 + 11] = 0x20;
        set_root_entry_first(&mut root, 1, 4300);
        root[64] = b'C';
        root[64 + 11] = 0x10;
        set_root_entry_first(&mut root, 2, 4400);
        write_device_range(&mut device, 41 * 512, &root).unwrap();
        for cluster in [2u32, 4203, 4204, 4300, 4301, 4500] {
            let offset = (73 + (cluster - 2) as u64) * 512;
            write_device_range(&mut device, offset, &cluster_bytes(cluster)).unwrap();
        }
        let mut dir = vec![0u8; 512];
        dir[0..11].fill(b' ');
        dir[0] = b'.';
        dir[11] = 0x10;
        set_root_entry_first(&mut dir, 0, 4400);
        dir[32..43].fill(b' ');
        dir[32] = b'.';
        dir[33] = b'.';
        dir[32 + 11] = 0x10;
        set_root_entry_first(&mut dir, 1, 0);
        dir[64] = b'D';
        dir[64 + 11] = 0x20;
        set_root_entry_first(&mut dir, 2, 4500);
        write_device_range(&mut device, (73 + (4400 - 2) as u64) * 512, &dir).unwrap();
        (device, journal_path, boot)
    }

    fn verify_fat16_relocated(device: &mut ImageDevice, boot: &FatBootSector) {
        let fat1 = read_device_range(device, 512, 20 * 512).unwrap();
        let fat2 = read_device_range(device, 21 * 512, 20 * 512).unwrap();
        let expected = [
            (2u32, 3u32),
            (3, 4),
            (4, 0xFFFF),
            (5, 6),
            (6, 0xFFFF),
            (7, 0xFFFF),
            (8, 0xFFFF),
        ];
        for fat in [&fat1, &fat2] {
            for (cluster, value) in expected {
                assert_eq!(get_entry_slice(boot, fat, cluster).unwrap(), value);
            }
            for freed in [4203u32, 4204, 4300, 4301, 4400, 4500] {
                assert_eq!(get_entry_slice(boot, fat, freed).unwrap(), 0);
            }
        }
        let root = read_device_range(device, 41 * 512, 512 * 32).unwrap();
        assert_eq!(entry_first_cluster(&root[0..32], boot), 2);
        assert_eq!(entry_first_cluster(&root[32..64], boot), 5);
        assert_eq!(entry_first_cluster(&root[64..96], boot), 7);
        let dir = read_device_range(device, (73 + 5) * 512, 512).unwrap();
        assert_eq!(entry_first_cluster(&dir[0..32], boot), 7);
        assert_eq!(entry_first_cluster(&dir[32..64], boot), 0);
        assert_eq!(entry_first_cluster(&dir[64..96], boot), 8);
        for (old, new) in [(4203u32, 3u32), (4204, 4), (4300, 5), (4301, 6), (4500, 8)] {
            let data =
                read_device_range(device, (73 + (new - 2) as u64) * 512, 512).unwrap();
            assert_eq!(data, cluster_bytes(old));
        }
    }

    #[test]
    fn relocates_fat16_tail_with_directories_both_fats_and_recovery() {
        let (mut device, journal_path, _boot) = create_fat16_fixture("fat16");
        let plan = plan_shrink_relocation(&mut device, 0, 4200)
            .unwrap()
            .expect("tail has allocated clusters");
        assert_eq!(
            plan.pairs,
            vec![(4203, 3), (4204, 4), (4300, 5), (4301, 6), (4400, 7), (4500, 8)]
        );
        let plan_file = plan_path(&journal_path);
        save_relocation_plan(&plan_file, &plan).unwrap();
        let mut progress_events = Vec::new();
        execute_relocation_with_progress(
            &mut device,
            &journal_path,
            &plan,
            &mut |done, total| progress_events.push((done, total)),
        )
        .unwrap();
        assert!(!progress_events.is_empty());
        assert_eq!(progress_events.first().unwrap().0, 0);
        let (done, total) = *progress_events.last().unwrap();
        assert!(total > 0);
        assert_eq!(done, total);
        assert!(!plan_file.exists());
        verify_fat16_relocated(&mut device, &_boot);

        // Recovery after a crash that only copied the first two clusters.
        let (mut device, journal_path, boot) = create_fat16_fixture("fat16-recover");
        let plan = plan_shrink_relocation(&mut device, 0, 4200)
            .unwrap()
            .unwrap();
        let plan_file = plan_path(&journal_path);
        save_relocation_plan(&plan_file, &plan).unwrap();
        for &(old, new) in plan.pairs.iter().take(2) {
            let geom = Geometry::new(&boot, 0, plan.new_cluster_count).unwrap();
            let data =
                read_device_range(&mut device, geom.cluster_abs(old).unwrap(), 512).unwrap();
            write_device_range(&mut device, geom.cluster_abs(new).unwrap(), &data).unwrap();
        }
        assert!(recover_fat_relocation_plan(&mut device, &journal_path).unwrap());
        assert!(!plan_file.exists());
        verify_fat16_relocated(&mut device, &boot);
        let _ = std::fs::remove_file(&journal_path);
    }

    #[test]
    fn relocates_fat12_tail_with_packed_entries() {
        let journal_path = temp_path("fat12.journal");
        let boot_bytes = synthetic_fat12_boot(1021, 3);
        let boot = fat::parse_boot_sector(&boot_bytes).unwrap();
        let mut device = ImageDevice::create(&temp_path("fat12.img"), 2 * 1024 * 1024, 512).unwrap();
        device.write_at(0, &boot_bytes).unwrap();
        let mut fat = vec![0u8; 3 * 512];
        for (cluster, value) in [
            (2u32, 700u32),
            (700, 0x0FFF),
            (800, 801),
            (801, 0x0FFF),
        ] {
            set_entry_slice(&boot, &mut fat, cluster, value).unwrap();
        }
        write_device_range(&mut device, 512, &fat).unwrap();
        write_device_range(&mut device, 4 * 512, &fat).unwrap();
        let mut root = vec![0u8; 224 * 32];
        root[0] = b'A';
        root[11] = 0x20;
        set_root_entry_first(&mut root, 0, 2);
        root[32] = b'B';
        root[32 + 11] = 0x20;
        set_root_entry_first(&mut root, 1, 800);
        write_device_range(&mut device, 7 * 512, &root).unwrap();
        let data_start = 21u64;
        for cluster in [2u32, 700, 800, 801] {
            let offset = (data_start + (cluster - 2) as u64) * 512;
            write_device_range(&mut device, offset, &cluster_bytes(cluster)).unwrap();
        }
        let plan = plan_shrink_relocation(&mut device, 0, 600)
            .unwrap()
            .unwrap();
        assert_eq!(plan.pairs, vec![(700, 3), (800, 4), (801, 5)]);
        let plan_file = plan_path(&journal_path);
        save_relocation_plan(&plan_file, &plan).unwrap();
        execute_relocation(&mut device, &journal_path, &plan).unwrap();
        assert!(!plan_file.exists());
        for copy_offset in [512, 4 * 512] {
            let fat = read_device_range(&mut device, copy_offset, 3 * 512).unwrap();
            assert_eq!(get_entry_slice(&boot, &fat, 2).unwrap(), 3);
            assert_eq!(get_entry_slice(&boot, &fat, 3).unwrap(), 0x0FFF);
            assert_eq!(get_entry_slice(&boot, &fat, 700).unwrap(), 0);
            assert_eq!(get_entry_slice(&boot, &fat, 4).unwrap(), 5);
            assert_eq!(get_entry_slice(&boot, &fat, 5).unwrap(), 0x0FFF);
            assert_eq!(get_entry_slice(&boot, &fat, 800).unwrap(), 0);
            assert_eq!(get_entry_slice(&boot, &fat, 801).unwrap(), 0);
        }
        let root = read_device_range(&mut device, 7 * 512, 224 * 32).unwrap();
        assert_eq!(entry_first_cluster(&root[0..32], &boot), 2);
        assert_eq!(entry_first_cluster(&root[32..64], &boot), 4);
        for (old, new) in [(700u32, 3u32), (800, 4), (801, 5)] {
            let data = read_device_range(
                &mut device,
                (data_start + (new - 2) as u64) * 512,
                512,
            )
            .unwrap();
            assert_eq!(data, cluster_bytes(old));
        }
        let _ = std::fs::remove_file(&journal_path);
    }

    #[test]
    fn relocates_fat32_tail_clearing_high_cluster_word_and_updating_fsinfo() {
        let journal_path = temp_path("fat32.journal");
        let boot_bytes = synthetic_fat32_boot(67072, 520);
        let boot = fat::parse_boot_sector(&boot_bytes).unwrap();
        let image_size = 67072u64 * 512;
        let mut device = ImageDevice::create(&temp_path("fat32.img"), image_size, 512).unwrap();
        device.write_at(0, &boot_bytes).unwrap();
        device.write_at(6 * 512, &boot_bytes).unwrap();
        device.write_at(512, &synthetic_fsinfo(1000, 10)).unwrap();
        device.write_at(7 * 512, &synthetic_fsinfo(1000, 10)).unwrap();
        let mut fat = vec![0u8; 520 * 512];
        for (cluster, value) in [
            (2u32, 0x0FFF_FFFFu32),
            (4, 65700),
            (65700, 0x0FFF_FFFF),
            (65800, 65801),
            (65801, 0x0FFF_FFFF),
        ] {
            set_entry_slice(&boot, &mut fat, cluster, value).unwrap();
        }
        write_device_range(&mut device, 32 * 512, &fat).unwrap();
        write_device_range(&mut device, 552 * 512, &fat).unwrap();
        let data_start = 1072u64;
        let mut root = vec![0u8; 512];
        root[0] = b'E';
        root[11] = 0x20;
        set_root_entry_first(&mut root, 0, 4);
        root[32] = b'F';
        root[32 + 11] = 0x20;
        set_root_entry_first(&mut root, 1, 65800);
        write_device_range(&mut device, data_start * 512, &root).unwrap();
        for cluster in [4u32, 65700, 65800, 65801] {
            let offset = (data_start + (cluster - 2) as u64) * 512;
            write_device_range(&mut device, offset, &cluster_bytes(cluster)).unwrap();
        }
        let plan = plan_shrink_relocation(&mut device, 0, 65600)
            .unwrap()
            .unwrap();
        assert_eq!(plan.pairs, vec![(65700, 3), (65800, 5), (65801, 6)]);
        let plan_file = plan_path(&journal_path);
        save_relocation_plan(&plan_file, &plan).unwrap();
        execute_relocation(&mut device, &journal_path, &plan).unwrap();
        assert!(!plan_file.exists());
        for copy_offset in [32u64 * 512, 552 * 512] {
            let fat = read_device_range(&mut device, copy_offset, 520 * 512).unwrap();
            assert_eq!(get_entry_slice(&boot, &fat, 2).unwrap(), 0x0FFF_FFFF);
            assert_eq!(get_entry_slice(&boot, &fat, 4).unwrap(), 3);
            assert_eq!(get_entry_slice(&boot, &fat, 3).unwrap(), 0x0FFF_FFFF);
            assert_eq!(get_entry_slice(&boot, &fat, 5).unwrap(), 6);
            assert_eq!(get_entry_slice(&boot, &fat, 6).unwrap(), 0x0FFF_FFFF);
            for freed in [65700u32, 65800, 65801] {
                assert_eq!(get_entry_slice(&boot, &fat, freed).unwrap(), 0);
            }
        }
        let root = read_device_range(&mut device, data_start * 512, 512).unwrap();
        assert_eq!(entry_first_cluster(&root[0..32], &boot), 4);
        assert_eq!(entry_first_cluster(&root[32..64], &boot), 5);
        for (old, new) in [(65700u32, 3u32), (65800, 5), (65801, 6)] {
            let data = read_device_range(
                &mut device,
                (data_start + (new - 2) as u64) * 512,
                512,
            )
            .unwrap();
            assert_eq!(data, cluster_bytes(old));
        }
        for sector in 1u64..=7 {
            if sector == 7 || sector == 1 {
                let bytes = read_device_range(&mut device, sector * 512, 512).unwrap();
                let info = fat::parse_fsinfo(&bytes).unwrap();
                assert_eq!(info.free_count, 1000);
                assert_eq!(info.next_free, 0xFFFF_FFFF);
            }
        }
        let _ = std::fs::remove_file(&journal_path);
    }
}
