use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crc32fast::Hasher;

use crate::block::BlockDevice;
use crate::error::{Error, Result};
use crate::fs::fat::{self, FatBootSector, FatType};
use crate::grow_plan::{self, GrowPlan, PlanKind};
use crate::journal::WriteSession;

const FAT32_RESERVED_SECTORS: u16 = 32;
const FAT32_FSINFO_SECTOR: u16 = 1;
const FAT32_BACKUP_BOOT_SECTOR: u16 = 6;
const FAT32_BACKUP_FSINFO_SECTOR: u16 = 7;
const JOURNAL_CHUNK_BYTES: usize = 4 * 1024 * 1024;

fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

#[derive(Debug, Clone)]
pub struct FatConversionGeometry {
    pub old_boot_sector: [u8; 512],
    pub old_boot: FatBootSector,
    pub target_type: FatType,
    pub old_cluster_count: u32,
    pub new_cluster_count: u32,
    pub old_fat_size: u32,
    pub new_fat_size: u32,
    pub new_reserved: u16,
    pub new_root_entry_count: u16,
    pub new_root_cluster: Option<u32>,
    pub root_clusters: u32,
    pub old_data_start_sector: u64,
    pub new_data_start_sector: u64,
    pub copy_start_sector: u64,
    pub new_copy_start_sector: u64,
    pub copy_sectors: u64,
    pub new_total_sectors: u64,
    pub bps: u64,
    pub sectors_per_cluster: u64,
    pub num_fats: u64,
}

fn fat_order(kind: FatType) -> u8 {
    match kind {
        FatType::Fat12 => 0,
        FatType::Fat16 => 1,
        FatType::Fat32 => 2,
    }
}

fn target_code(kind: FatType) -> u32 {
    match kind {
        FatType::Fat12 => 1,
        FatType::Fat16 => 2,
        FatType::Fat32 => 3,
    }
}

fn target_from_code(code: u32) -> Result<FatType> {
    match code {
        1 => Ok(FatType::Fat12),
        2 => Ok(FatType::Fat16),
        3 => Ok(FatType::Fat32),
        _ => Err(Error::Operation(
            "plan de conversión FAT con tipo destino desconocido".into(),
        )),
    }
}

fn target_eoc(kind: FatType) -> u32 {
    match kind {
        FatType::Fat12 => 0x0FFF,
        FatType::Fat16 => 0xFFFF,
        FatType::Fat32 => 0x0FFF_FFFF,
    }
}

fn target_bad(kind: FatType) -> u32 {
    match kind {
        FatType::Fat12 => 0x0FF7,
        FatType::Fat16 => 0xFFF7,
        FatType::Fat32 => 0x0FFF_FFF7,
    }
}

fn old_is_bad(kind: FatType, value: u32) -> bool {
    value
        == match kind {
            FatType::Fat12 => 0x0FF7,
            FatType::Fat16 => 0xFFF7,
            FatType::Fat32 => 0x0FFF_FFF7,
        }
}

fn old_is_eoc(kind: FatType, value: u32) -> bool {
    value
        >= match kind {
            FatType::Fat12 => 0x0FF8,
            FatType::Fat16 => 0xFFF8,
            FatType::Fat32 => 0x0FFF_FFF8,
        }
}

pub fn compute_conversion_geometry(
    old_boot_sector: &[u8],
    old_boot: &FatBootSector,
    new_total_sectors: u64,
    target_type: FatType,
) -> Result<FatConversionGeometry> {
    if old_boot_sector.len() < 512 {
        return Err(Error::InvalidTable("FAT boot sector is too small".into()));
    }
    if !matches!(old_boot.fat_type, FatType::Fat12 | FatType::Fat16) {
        return Err(Error::Unsupported(
            "solo se soporta convertir FAT12/FAT16 a un tipo superior".into(),
        ));
    }
    if target_type == FatType::Fat12 || fat_order(target_type) <= fat_order(old_boot.fat_type) {
        return Err(Error::Unsupported(
            "la conversión FAT debe ser hacia un tipo superior (FAT12→FAT16/FAT32 o FAT16→FAT32)"
                .into(),
        ));
    }
    let old_cluster_count = old_boot
        .cluster_count()
        .ok_or_else(|| Error::InvalidTable("FAT data region is empty or inverted".into()))?;
    if new_total_sectors <= old_boot.total_sectors() {
        return Err(Error::Operation(
            "la conversión FAT requiere que el volumen crezca".into(),
        ));
    }
    let bps = old_boot.bytes_per_sector as u64;
    let sectors_per_cluster = old_boot.sectors_per_cluster as u64;
    let reserved_old = old_boot.reserved_sectors as u64;
    let num_fats = old_boot.num_fats as u64;
    let fat_size_old = old_boot.fat_size_sectors() as u64;
    let root_dir_sectors_old = old_boot.root_dir_sectors() as u64;
    let old_root_start = reserved_old + num_fats * fat_size_old;
    let old_data_start = old_root_start + root_dir_sectors_old;
    if old_boot.root_entry_count == 0 {
        return Err(Error::InvalidTable(
            "el volumen FAT12/16 no tiene directorio raíz fijo".into(),
        ));
    }
    let cluster_size = bps * sectors_per_cluster;
    let root_bytes = old_boot.root_entry_count as u64 * 32;
    let new_reserved = if target_type == FatType::Fat32 {
        FAT32_RESERVED_SECTORS
    } else {
        old_boot.reserved_sectors
    };
    let root_dir_sectors_new = if target_type == FatType::Fat32 {
        0
    } else {
        root_dir_sectors_old
    };
    let root_clusters = if target_type == FatType::Fat32 {
        u32::try_from(root_bytes.div_ceil(cluster_size).max(1))
            .map_err(|_| Error::InvalidTable("directorio raíz FAT demasiado grande".into()))?
    } else {
        0
    };

    let entry_size = if target_type == FatType::Fat16 { 2u64 } else { 4u64 };
    let mut new_fat_size = 1u64;
    for _ in 0..64 {
        let data_start = new_reserved as u64 + num_fats * new_fat_size + root_dir_sectors_new;
        if new_total_sectors <= data_start {
            return Err(Error::Operation(
                "el tamaño nuevo es demasiado pequeño para la conversión FAT".into(),
            ));
        }
        let clusters = (new_total_sectors - data_start) / sectors_per_cluster;
        if clusters == 0 {
            return Err(Error::Operation(
                "el tamaño nuevo es demasiado pequeño para la conversión FAT".into(),
            ));
        }
        let required = (clusters + 2)
            .checked_mul(entry_size)
            .map(|bytes| bytes.div_ceil(bps).max(1))
            .ok_or_else(|| Error::Operation("tamaño de FAT destino desbordado".into()))?;
        if required <= new_fat_size {
            break;
        }
        new_fat_size = required;
    }
    let new_data_start = new_reserved as u64 + num_fats * new_fat_size + root_dir_sectors_new;
    if new_total_sectors <= new_data_start {
        return Err(Error::Operation(
            "el tamaño nuevo es demasiado pequeño para la conversión FAT".into(),
        ));
    }
    let new_cluster_count = (new_total_sectors - new_data_start) / sectors_per_cluster;
    let required = (new_cluster_count + 2)
        .checked_mul(entry_size)
        .map(|bytes| bytes.div_ceil(bps).max(1))
        .ok_or_else(|| Error::Operation("tamaño de FAT destino desbordado".into()))?;
    if required > new_fat_size {
        return Err(Error::Operation(
            "no se pudo calcular el tamaño de la tabla FAT destino".into(),
        ));
    }
    match target_type {
        FatType::Fat16 => {
            if new_fat_size > u16::MAX as u64 {
                return Err(Error::Unsupported(
                    "la tabla FAT16 destino supera el campo de 16 bits".into(),
                ));
            }
        }
        FatType::Fat32 => {
            if new_fat_size > u32::MAX as u64 || new_total_sectors > u32::MAX as u64 {
                return Err(Error::Unsupported(
                    "la geometría FAT32 destino supera los campos de 32 bits".into(),
                ));
            }
        }
        FatType::Fat12 => unreachable!(),
    }
    let new_cluster_count_u32 = u32::try_from(new_cluster_count)
        .map_err(|_| Error::Unsupported("demasiados clusters para el volumen FAT destino".into()))?;
    let actual_type = fat::fat_type_for_cluster_count(new_cluster_count_u32);
    if actual_type != target_type {
        let message = if target_type == FatType::Fat32 && new_cluster_count_u32 < 65525 {
            format!(
                "el tamaño nuevo no alcanza el mínimo de FAT32 tras convertir (se necesitan al menos 65525 clusters y quedarían {new_cluster_count_u32}); ampliá más el tamaño"
            )
        } else if target_type == FatType::Fat16 && new_cluster_count_u32 < 4085 {
            format!(
                "el tamaño nuevo no alcanza el mínimo de FAT16 tras convertir (se necesitan al menos 4085 clusters y quedarían {new_cluster_count_u32}); ampliá más el tamaño"
            )
        } else {
            format!(
                "la geometría resultante tendría {new_cluster_count_u32} clusters, incompatible con el tipo FAT destino"
            )
        };
        return Err(Error::Operation(message));
    }
    if target_type == FatType::Fat32 && new_cluster_count_u32 > 0x0FFF_FFF5 {
        return Err(Error::Unsupported(
            "el volumen FAT32 destino supera la cantidad máxima de clusters".into(),
        ));
    }
    if new_cluster_count_u32 < old_cluster_count {
        return Err(Error::Operation(
            "el crecimiento es demasiado pequeño para conservar los clusters actuales al convertir el volumen"
                .into(),
        ));
    }
    let new_root_cluster = if target_type == FatType::Fat32 {
        let required = old_cluster_count
            .checked_add(root_clusters)
            .ok_or_else(|| Error::Operation("cantidad de clusters desbordada".into()))?;
        if new_cluster_count_u32 < required {
            return Err(Error::Operation(format!(
                "el crecimiento no deja suficientes clusters nuevos para alojar el directorio raíz FAT32 ({root_clusters} clusters); ampliá más el tamaño"
            )));
        }
        let root_cluster = old_cluster_count
            .checked_add(2)
            .ok_or_else(|| Error::Operation("número de cluster raíz desbordado".into()))?;
        if root_cluster
            .checked_add(root_clusters - 1)
            .is_none_or(|last| last > new_cluster_count_u32 + 1)
        {
            return Err(Error::Operation(
                "el directorio raíz FAT32 quedaría fuera del volumen".into(),
            ));
        }
        Some(root_cluster)
    } else {
        None
    };

    let (copy_start_sector, new_copy_start_sector, copy_sectors) =
        if target_type == FatType::Fat32 {
            (
                old_data_start,
                new_data_start,
                old_cluster_count as u64 * sectors_per_cluster,
            )
        } else {
            (
                old_root_start,
                new_reserved as u64 + num_fats * new_fat_size,
                root_dir_sectors_old + old_cluster_count as u64 * sectors_per_cluster,
            )
        };
    if new_copy_start_sector < copy_start_sector {
        return Err(Error::Unsupported(
            "la conversión FAT requeriría desplazar los datos hacia atrás; no está soportada"
                .into(),
        ));
    }
    if new_copy_start_sector
        .checked_add(copy_sectors)
        .is_none_or(|end| end > new_total_sectors)
    {
        return Err(Error::Operation(
            "la conversión FAT no deja espacio suficiente para los datos actuales".into(),
        ));
    }
    let mut old_boot_sector_arr = [0u8; 512];
    old_boot_sector_arr.copy_from_slice(&old_boot_sector[..512]);

    let new_root_entry_count = if target_type == FatType::Fat32 {
        0
    } else {
        old_boot.root_entry_count
    };
    Ok(FatConversionGeometry {
        old_boot_sector: old_boot_sector_arr,
        old_boot: old_boot.clone(),
        target_type,
        old_cluster_count,
        new_cluster_count: new_cluster_count_u32,
        old_fat_size: u32::try_from(fat_size_old)
            .map_err(|_| Error::InvalidTable("FAT antigua fuera de rango".into()))?,
        new_fat_size: u32::try_from(new_fat_size)
            .map_err(|_| Error::Unsupported("tabla FAT destino fuera de rango".into()))?,
        new_reserved,
        new_root_entry_count,
        new_root_cluster,
        root_clusters,
        old_data_start_sector: old_data_start,
        new_data_start_sector: new_data_start,
        copy_start_sector,
        new_copy_start_sector,
        copy_sectors,
        new_total_sectors,
        bps,
        sectors_per_cluster,
        num_fats,
    })
}

fn read_root_chain(
    device: &mut dyn BlockDevice,
    partition_offset: u64,
    old_boot: &FatBootSector,
) -> Result<(Vec<u8>, Vec<u32>)> {
    if old_boot.fat_type != FatType::Fat32 {
        return Err(Error::InvalidTable(
            "la cadena de directorio raíz solo aplica a FAT32".into(),
        ));
    }
    let old_cluster_count = old_boot
        .cluster_count()
        .ok_or_else(|| Error::InvalidTable("FAT32 data region is empty or inverted".into()))?;
    let bps = old_boot.bytes_per_sector as u64;
    let cluster_size = old_boot.cluster_size_bytes() as usize;
    let fat1_offset = partition_offset + old_boot.reserved_sectors as u64 * bps;
    let mut visited = HashSet::new();
    let mut clusters = Vec::new();
    let mut bytes = Vec::new();
    let mut cluster = old_boot.root_cluster;
    loop {
        if cluster < 2 || cluster > old_cluster_count + 1 {
            return Err(Error::InvalidTable(format!(
                "cluster del directorio raíz FAT32 fuera de rango: {cluster}"
            )));
        }
        if !visited.insert(cluster) {
            return Err(Error::InvalidTable(
                "la cadena del directorio raíz FAT32 contiene un ciclo".into(),
            ));
        }
        if visited.len() as u64 > old_cluster_count as u64 {
            return Err(Error::InvalidTable(
                "la cadena del directorio raíz FAT32 es demasiado larga".into(),
            ));
        }
        let sector = old_boot.data_start_sector()
            + (cluster as u64 - 2) * old_boot.sectors_per_cluster as u64;
        let data = grow_plan::read_device_range(
            device,
            partition_offset + sector * bps,
            cluster_size,
        )?;
        bytes.extend_from_slice(&data);
        clusters.push(cluster);
        let entry = grow_plan::read_device_range(device, fat1_offset + cluster as u64 * 4, 4)?;
        let value = u32::from_le_bytes(entry.try_into().unwrap()) & 0x0FFF_FFFF;
        if value == 0 || value == 0x0FFF_FFF7 {
            return Err(Error::InvalidTable(
                "la cadena del directorio raíz FAT32 apunta a un cluster libre o dañado".into(),
            ));
        }
        if value >= 0x0FFF_FFF8 {
            break;
        }
        if value < 2 || value > old_cluster_count + 1 {
            return Err(Error::InvalidTable(format!(
                "entrada FAT32 inválida en la cadena del directorio raíz: {value:#x}"
            )));
        }
        cluster = value;
    }
    Ok((bytes, clusters))
}

/// Computes the number of fixed-root directory entries needed to receive the
/// active entries of a FAT32 root directory chain, rounded to a whole sector.
pub fn required_fixed_root_entries(
    device: &mut dyn BlockDevice,
    partition_offset: u64,
    old_boot: &FatBootSector,
) -> Result<u16> {
    let (root_bytes, _) = read_root_chain(device, partition_offset, old_boot)?;
    let entries_per_sector = (old_boot.bytes_per_sector as usize / 32).max(1);
    let capacity_entries = root_bytes.len() / 32;
    let mut required = 0usize;
    for index in 0..capacity_entries {
        if root_bytes[index * 32] == 0x00 {
            break;
        }
        required += 1;
    }
    let required = required.max(1);
    let rounded = required
        .div_ceil(entries_per_sector)
        .checked_mul(entries_per_sector)
        .ok_or_else(|| Error::InvalidTable("directorio raíz FAT demasiado grande".into()))?;
    if rounded > u16::MAX as usize {
        return Err(Error::Unsupported(
            "el directorio raíz no cabe en un directorio raíz fijo FAT12/16".into(),
        ));
    }
    Ok(rounded as u16)
}

pub fn compute_downward_conversion_geometry(
    old_boot_sector: &[u8],
    old_boot: &FatBootSector,
    new_total_sectors: u64,
    target_type: FatType,
    fixed_root_entry_count: u16,
) -> Result<FatConversionGeometry> {
    if old_boot_sector.len() < 512 {
        return Err(Error::InvalidTable("FAT boot sector is too small".into()));
    }
    if !matches!(old_boot.fat_type, FatType::Fat16 | FatType::Fat32) {
        return Err(Error::Unsupported(
            "no se puede convertir un volumen FAT12 a un tipo inferior".into(),
        ));
    }
    if target_type == FatType::Fat32 || fat_order(target_type) >= fat_order(old_boot.fat_type) {
        return Err(Error::Unsupported(
            "la conversión hacia abajo debe ir de FAT32/FAT16 a FAT16/FAT12".into(),
        ));
    }
    let old_cluster_count = old_boot
        .cluster_count()
        .ok_or_else(|| Error::InvalidTable("FAT data region is empty or inverted".into()))?;
    if new_total_sectors >= old_boot.total_sectors() {
        return Err(Error::Operation(
            "la conversión hacia abajo requiere que el volumen se reduzca".into(),
        ));
    }
    let bps = old_boot.bytes_per_sector as u64;
    let sectors_per_cluster = old_boot.sectors_per_cluster as u64;
    let reserved_old = old_boot.reserved_sectors as u64;
    let num_fats = old_boot.num_fats as u64;
    let fat_size_old = old_boot.fat_size_sectors() as u64;
    let root_dir_sectors_old = old_boot.root_dir_sectors() as u64;
    let old_root_start = reserved_old + num_fats * fat_size_old;
    let old_data_start = old_root_start + root_dir_sectors_old;
    let new_reserved = old_boot.reserved_sectors;
    let (new_root_entry_count, root_dir_sectors_new) = if old_boot.fat_type == FatType::Fat32 {
        let entry_size = 32u64;
        if fixed_root_entry_count == 0
            || !(fixed_root_entry_count as u64 * entry_size).is_multiple_of(bps)
        {
            return Err(Error::InvalidTable(
                "cantidad de entradas del directorio raíz FAT fijo inválida".into(),
            ));
        }
        let sectors = fixed_root_entry_count as u64 * entry_size / bps;
        (fixed_root_entry_count, sectors)
    } else {
        if old_boot.root_entry_count == 0 {
            return Err(Error::InvalidTable(
                "el volumen FAT16 no tiene directorio raíz fijo".into(),
            ));
        }
        (old_boot.root_entry_count, root_dir_sectors_old)
    };
    if target_type == FatType::Fat12 && old_boot.fat_type == FatType::Fat16 && new_root_entry_count != old_boot.root_entry_count {
        return Err(Error::InvalidTable(
            "FAT16→FAT12 debe conservar las entradas del directorio raíz".into(),
        ));
    }

    let required_fat_sectors = |clusters: u64| -> Result<u64> {
        let bytes = match target_type {
            FatType::Fat12 => (clusters + 2)
                .checked_mul(3)
                .and_then(|value| value.checked_add(1))
                .map(|value| value / 2),
            FatType::Fat16 => (clusters + 2).checked_mul(2),
            FatType::Fat32 => None,
        }
        .ok_or_else(|| Error::Operation("tamaño de FAT destino desbordado".into()))?;
        Ok(bytes.div_ceil(bps).max(1))
    };
    let mut new_fat_size = 1u64;
    for _ in 0..64 {
        let data_start = new_reserved as u64 + num_fats * new_fat_size + root_dir_sectors_new;
        if new_total_sectors <= data_start {
            return Err(Error::Operation(
                "el tamaño nuevo es demasiado pequeño para la conversión FAT".into(),
            ));
        }
        let clusters = (new_total_sectors - data_start) / sectors_per_cluster;
        if clusters == 0 {
            return Err(Error::Operation(
                "el tamaño nuevo es demasiado pequeño para la conversión FAT".into(),
            ));
        }
        let required = required_fat_sectors(clusters)?;
        if required <= new_fat_size {
            break;
        }
        new_fat_size = required;
    }
    let new_root_start = new_reserved as u64 + num_fats * new_fat_size;
    let new_data_start = new_root_start + root_dir_sectors_new;
    if new_total_sectors <= new_data_start {
        return Err(Error::Operation(
            "el tamaño nuevo es demasiado pequeño para la conversión FAT".into(),
        ));
    }
    let new_cluster_count_u64 = (new_total_sectors - new_data_start) / sectors_per_cluster;
    if new_cluster_count_u64 == 0 {
        return Err(Error::Operation(
            "el tamaño nuevo es demasiado pequeño para la conversión FAT".into(),
        ));
    }
    if required_fat_sectors(new_cluster_count_u64)? > new_fat_size {
        return Err(Error::Operation(
            "no se pudo calcular el tamaño de la tabla FAT destino".into(),
        ));
    }
    if new_fat_size > u16::MAX as u64 {
        return Err(Error::Unsupported(
            "la tabla FAT12/16 destino supera el campo de 16 bits".into(),
        ));
    }
    let new_cluster_count = u32::try_from(new_cluster_count_u64)
        .map_err(|_| Error::Unsupported("demasiados clusters para el volumen FAT destino".into()))?;
    let actual_type = fat::fat_type_for_cluster_count(new_cluster_count);
    if actual_type != target_type {
        let message = match target_type {
            FatType::Fat16 if new_cluster_count < 4085 => format!(
                "el tamaño nuevo no alcanza el mínimo de FAT16 tras convertir (se necesitan al menos 4085 clusters y quedarían {new_cluster_count})"
            ),
            FatType::Fat16 => format!(
                "la geometría resultante tendría {new_cluster_count} clusters, incompatible con FAT16 tras convertir"
            ),
            FatType::Fat12 => format!(
                "el volumen resultante tendría {new_cluster_count} clusters; para reducir a FAT12 deben quedar menos de 4085 clusters"
            ),
            FatType::Fat32 => unreachable!(),
        };
        return Err(Error::Operation(message));
    }
    if new_cluster_count >= old_cluster_count {
        return Err(Error::Operation(
            "la reducción no elimina clusters suficientes para convertir el volumen".into(),
        ));
    }
    let (copy_start_sector, new_copy_start_sector, copy_sectors) =
        if old_boot.fat_type == FatType::Fat16 && target_type == FatType::Fat12 {
            (
                old_root_start,
                new_root_start,
                root_dir_sectors_new + new_cluster_count as u64 * sectors_per_cluster,
            )
        } else {
            (
                old_data_start,
                new_data_start,
                new_cluster_count as u64 * sectors_per_cluster,
            )
        };
    if new_copy_start_sector
        .checked_add(copy_sectors)
        .is_none_or(|end| end > new_total_sectors)
    {
        return Err(Error::Operation(
            "la conversión FAT no deja espacio suficiente para los datos actuales".into(),
        ));
    }
    let mut old_boot_sector_arr = [0u8; 512];
    old_boot_sector_arr.copy_from_slice(&old_boot_sector[..512]);

    Ok(FatConversionGeometry {
        old_boot_sector: old_boot_sector_arr,
        old_boot: old_boot.clone(),
        target_type,
        old_cluster_count,
        new_cluster_count,
        old_fat_size: u32::try_from(fat_size_old)
            .map_err(|_| Error::InvalidTable("FAT antigua fuera de rango".into()))?,
        new_fat_size: u32::try_from(new_fat_size)
            .map_err(|_| Error::Unsupported("tabla FAT destino fuera de rango".into()))?,
        new_reserved,
        new_root_entry_count,
        new_root_cluster: None,
        root_clusters: 0,
        old_data_start_sector: old_data_start,
        new_data_start_sector: new_data_start,
        copy_start_sector,
        new_copy_start_sector,
        copy_sectors,
        new_total_sectors,
        bps,
        sectors_per_cluster,
        num_fats,
    })
}

fn old_entry_from_bytes(
    old_boot: &FatBootSector,
    bytes: &[u8],
    cluster: u32,
) -> Result<u32> {
    let offset = old_boot
        .fat_entry_byte_offset(cluster)
        .ok_or_else(|| Error::InvalidTable("offset de entrada FAT desbordado".into()))?
        as usize;
    match old_boot.fat_type {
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
            Ok(
                u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
                    & 0x0FFF_FFFF,
            )
        }
    }
}

fn read_converted_entries(
    device: &mut dyn BlockDevice,
    partition_offset: u64,
    geom: &FatConversionGeometry,
    free_clusters: &HashSet<u32>,
) -> Result<Vec<u32>> {
    let old_boot = &geom.old_boot;
    let old_count = geom.old_cluster_count;
    let max_cluster = old_count.min(geom.new_cluster_count) + 1;
    let needed_bytes = match old_boot.fat_type {
        FatType::Fat12 => old_boot
            .fat_entry_byte_offset(max_cluster)
            .and_then(|offset| offset.checked_add(2))
            .ok_or_else(|| Error::InvalidTable("offset de FAT12 desbordado".into()))?,
        FatType::Fat16 => (max_cluster as u64 + 1) * 2,
        FatType::Fat32 => (max_cluster as u64 + 1) * 4,
    };
    let old_fat1 =
        partition_offset + old_boot.reserved_sectors as u64 * old_boot.bytes_per_sector as u64;
    let old_bytes = grow_plan::read_device_range(
        device,
        old_fat1,
        usize::try_from(needed_bytes)
            .map_err(|_| Error::InvalidTable("tabla FAT antigua demasiado grande".into()))?,
    )?;
    let mut entries = vec![0u32; max_cluster as usize + 1];
    let target_eoc_value = target_eoc(geom.target_type);
    let target_bad_value = target_bad(geom.target_type);
    for cluster in 2..=max_cluster {
        if free_clusters.contains(&cluster) {
            entries[cluster as usize] = 0;
            continue;
        }
        let value = old_entry_from_bytes(old_boot, &old_bytes, cluster)?;
        let converted = if value == 0 {
            0
        } else if old_is_bad(old_boot.fat_type, value) {
            target_bad_value
        } else if old_is_eoc(old_boot.fat_type, value) {
            target_eoc_value
        } else if value < 2 || value > max_cluster {
            return Err(Error::InvalidTable(format!(
                "entrada FAT inválida para el cluster {cluster} (valor {value:#x})"
            )));
        } else {
            value
        };
        entries[cluster as usize] = converted;
    }
    Ok(entries)
}

fn old_root_bytes(
    device: &mut dyn BlockDevice,
    partition_offset: u64,
    geom: &FatConversionGeometry,
) -> Result<Vec<u8>> {
    let root_start =
        geom.old_boot.reserved_sectors as u64 + geom.num_fats * geom.old_fat_size as u64;
    let root_len = geom.old_boot.root_entry_count as usize * 32;
    grow_plan::read_device_range(
        device,
        partition_offset + root_start * geom.bps,
        root_len,
    )
}

pub fn validate_conversion_source(
    device: &mut dyn BlockDevice,
    partition_offset: u64,
    geom: &FatConversionGeometry,
) -> Result<()> {
    let current = grow_plan::read_device_range(device, partition_offset, 512)?;
    if current[..] != geom.old_boot_sector[..] {
        return Err(Error::Operation(
            "el sector de arranque FAT cambió mientras se preparaba la conversión".into(),
        ));
    }
    let _ = read_converted_entries(device, partition_offset, geom, &HashSet::new())?;
    if geom.target_type == FatType::Fat32 {
        let _ = old_root_bytes(device, partition_offset, geom)?;
    }
    Ok(())
}

fn build_target_boot_sector(geom: &FatConversionGeometry) -> Result<[u8; 512]> {
    let old = &geom.old_boot_sector;
    let mut sector = [0u8; 512];
    match geom.target_type {
        FatType::Fat16 => {
            sector.copy_from_slice(old);
            if geom.new_total_sectors <= u16::MAX as u64 {
                sector[0x13..0x15]
                    .copy_from_slice(&(geom.new_total_sectors as u16).to_le_bytes());
                sector[0x20..0x24].fill(0);
            } else {
                let total = u32::try_from(geom.new_total_sectors)
                    .map_err(|_| Error::Unsupported("volumen FAT16 demasiado grande".into()))?;
                sector[0x13..0x15].fill(0);
                sector[0x20..0x24].copy_from_slice(&total.to_le_bytes());
            }
            sector[0x16..0x18]
                .copy_from_slice(&(geom.new_fat_size as u16).to_le_bytes());
            sector[0x36..0x3E].copy_from_slice(b"FAT16   ");
        }
        FatType::Fat32 => {
            sector[0..11].copy_from_slice(&old[0..11]);
            sector[0x0B..0x0D].copy_from_slice(&old[0x0B..0x0D]);
            sector[0x0D] = old[0x0D];
            sector[0x0E..0x10].copy_from_slice(&geom.new_reserved.to_le_bytes());
            sector[0x10] = old[0x10];
            sector[0x11..0x13].fill(0);
            sector[0x13..0x15].fill(0);
            sector[0x15] = old[0x15];
            sector[0x16..0x18].fill(0);
            sector[0x1C..0x20].copy_from_slice(&old[0x1C..0x20]);
            let total = u32::try_from(geom.new_total_sectors)
                .map_err(|_| Error::Unsupported("volumen FAT32 demasiado grande".into()))?;
            sector[0x20..0x24].copy_from_slice(&total.to_le_bytes());
            sector[0x24..0x28].copy_from_slice(&geom.new_fat_size.to_le_bytes());
            sector[0x28..0x2A].fill(0);
            sector[0x2A..0x2C].fill(0);
            let root_cluster = geom
                .new_root_cluster
                .ok_or_else(|| Error::Operation("cluster raíz FAT32 faltante".into()))?;
            sector[0x2C..0x30].copy_from_slice(&root_cluster.to_le_bytes());
            sector[0x30..0x32].copy_from_slice(&FAT32_FSINFO_SECTOR.to_le_bytes());
            sector[0x32..0x34].copy_from_slice(&FAT32_BACKUP_BOOT_SECTOR.to_le_bytes());
            sector[0x40] = old[0x24];
            sector[0x41] = 0;
            sector[0x42] = 0x29;
            sector[0x43..0x47].copy_from_slice(&old[0x27..0x2B]);
            sector[0x47..0x52].copy_from_slice(&old[0x2B..0x36]);
            sector[0x52..0x5A].copy_from_slice(b"FAT32   ");
        }
        FatType::Fat12 => unreachable!(),
    }
    sector[510..512].copy_from_slice(&[0x55, 0xAA]);
    Ok(sector)
}

fn build_fsinfo(free_count: u32, next_free: u32) -> [u8; 512] {
    let mut sector = [0u8; 512];
    sector[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    sector[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    sector[488..492].copy_from_slice(&free_count.to_le_bytes());
    sector[492..496].copy_from_slice(&next_free.to_le_bytes());
    sector[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());
    sector
}

fn entry_value(
    cluster: u32,
    geom: &FatConversionGeometry,
    converted: &[u32],
    media: u8,
) -> u32 {
    let eoc = target_eoc(geom.target_type);
    if cluster == 0 {
        return match geom.target_type {
            FatType::Fat16 => 0xFF00 | media as u32,
            FatType::Fat32 => 0x0FFF_FF00 | media as u32,
            FatType::Fat12 => 0x0F00 | media as u32,
        };
    }
    if cluster == 1 {
        return eoc;
    }
    if (cluster as usize) < converted.len() {
        return converted[cluster as usize];
    }
    if geom.target_type == FatType::Fat32
        && let Some(root_cluster) = geom.new_root_cluster
        && cluster >= root_cluster
        && cluster < root_cluster + geom.root_clusters
    {
        if cluster + 1 == root_cluster + geom.root_clusters {
            return eoc;
        }
        return cluster + 1;
    }
    0
}

fn write_new_fat_copies(
    session: &mut WriteSession<'_>,
    partition_offset: u64,
    geom: &FatConversionGeometry,
    converted: &[u32],
) -> Result<()> {
    let entry_size = if geom.target_type == FatType::Fat16 {
        2usize
    } else {
        4usize
    };
    let fat_bytes = geom.new_fat_size as u64 * geom.bps;
    let capacity_entries = fat_bytes / entry_size as u64;
    let chunk_entries = (JOURNAL_CHUNK_BYTES / entry_size) as u64;
    let media = geom.old_boot.media;
    for copy in 0..geom.num_fats {
        let copy_abs = partition_offset
            + (geom.new_reserved as u64 + copy * geom.new_fat_size as u64) * geom.bps;
        let mut start = 0u64;
        while start < capacity_entries {
            let count = (capacity_entries - start).min(chunk_entries) as usize;
            let mut buffer = vec![0u8; count * entry_size];
            for index in 0..count {
                let cluster_u64 = start + index as u64;
                let cluster = u32::try_from(cluster_u64).unwrap_or(u32::MAX);
                let value = if cluster_u64 <= geom.new_cluster_count as u64 + 1 {
                    entry_value(cluster, geom, converted, media)
                } else {
                    0
                };
                if entry_size == 2 {
                    buffer[index * 2..index * 2 + 2]
                        .copy_from_slice(&(value as u16).to_le_bytes());
                } else {
                    buffer[index * 4..index * 4 + 4]
                        .copy_from_slice(&(value & 0x0FFF_FFFF).to_le_bytes());
                }
            }
            journal_write_bytes(session, copy_abs + start * entry_size as u64, &buffer)?;
            start += count as u64;
        }
    }
    let _ = fat_bytes;
    Ok(())
}

fn journal_write_bytes(session: &mut WriteSession<'_>, offset: u64, data: &[u8]) -> Result<()> {
    let dss = session.sector_size() as u64;
    for (index, chunk) in data.chunks(JOURNAL_CHUNK_BYTES).enumerate() {
        let abs = offset + (index * JOURNAL_CHUNK_BYTES) as u64;
        let aligned = abs / dss * dss;
        let within = (abs - aligned) as usize;
        let total = (within + chunk.len()).div_ceil(dss as usize) * dss as usize;
        let mut buffer = vec![0u8; total];
        session.read_at(aligned, &mut buffer)?;
        buffer[within..within + chunk.len()].copy_from_slice(chunk);
        session.write_at(aligned, &buffer)?;
    }
    Ok(())
}

fn write_conversion_metadata(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    partition_offset: u64,
    geom: &FatConversionGeometry,
) -> Result<()> {
    let current = grow_plan::read_device_range(device, partition_offset, 512)?;
    if current[..] != geom.old_boot_sector[..] {
        return Err(Error::Operation(
            "el sector de arranque FAT cambió durante la conversión".into(),
        ));
    }
    let converted = read_converted_entries(device, partition_offset, geom, &HashSet::new())?;
    let old_allocated = converted
        .iter()
        .skip(2)
        .filter(|&&value| value != 0)
        .count() as u64;
    let new_boot_sector = build_target_boot_sector(geom)?;
    let old_root = if geom.target_type == FatType::Fat32 {
        Some(old_root_bytes(device, partition_offset, geom)?)
    } else {
        None
    };
    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    write_new_fat_copies(&mut session, partition_offset, geom, &converted)?;
    match geom.target_type {
        FatType::Fat16 => {
            journal_write_bytes(&mut session, partition_offset, &new_boot_sector)?;
        }
        FatType::Fat32 => {
            let root_cluster = geom
                .new_root_cluster
                .ok_or_else(|| Error::Operation("cluster raíz FAT32 faltante".into()))?;
            let cluster_size = usize::try_from(geom.bps * geom.sectors_per_cluster)
                .map_err(|_| Error::InvalidTable("tamaño de cluster demasiado grande".into()))?;
            let root_len = geom.root_clusters as usize * cluster_size;
            let mut root_content = vec![0u8; root_len];
            if let Some(old_root) = &old_root {
                let copy_len = old_root.len().min(root_content.len());
                root_content[..copy_len].copy_from_slice(&old_root[..copy_len]);
            }
            for index in 0..geom.root_clusters as u64 {
                let cluster = root_cluster + index as u32;
                let sector = geom.new_data_start_sector
                    + (cluster as u64 - 2) * geom.sectors_per_cluster;
                let abs = partition_offset + sector * geom.bps;
                let start = index as usize * cluster_size;
                journal_write_bytes(
                    &mut session,
                    abs,
                    &root_content[start..start + cluster_size],
                )?;
            }
            let reserved_len = geom.new_reserved as usize * geom.bps as usize;
            let mut reserved = vec![0u8; reserved_len];
            let bps = geom.bps as usize;
            let free_count = geom
                .new_cluster_count
                .checked_sub(old_allocated as u32)
                .and_then(|value| value.checked_sub(geom.root_clusters))
                .ok_or_else(|| Error::Operation("conteo libre FAT32 fuera de rango".into()))?;
            let fsinfo = build_fsinfo(free_count, 0xFFFF_FFFF);
            reserved[..512].copy_from_slice(&new_boot_sector);
            reserved[FAT32_FSINFO_SECTOR as usize * bps..FAT32_FSINFO_SECTOR as usize * bps + 512]
                .copy_from_slice(&fsinfo);
            reserved[FAT32_BACKUP_BOOT_SECTOR as usize * bps
                ..FAT32_BACKUP_BOOT_SECTOR as usize * bps + 512]
                .copy_from_slice(&new_boot_sector);
            reserved[FAT32_BACKUP_FSINFO_SECTOR as usize * bps
                ..FAT32_BACKUP_FSINFO_SECTOR as usize * bps + 512]
                .copy_from_slice(&fsinfo);
            journal_write_bytes(&mut session, partition_offset, &reserved)?;
        }
        FatType::Fat12 => unreachable!(),
    }
    session.commit()
}

const SIDECAR_MAGIC: &[u8; 8] = b"PWFATDM1";

struct StagedDownwardMetadata {
    boot_sector: [u8; 512],
    fat_bytes: Vec<u8>,
    fixed_root: Option<Vec<u8>>,
}

fn sidecar_path(journal_path: &Path) -> PathBuf {
    journal_path.with_extension("fatconvmeta")
}

fn remove_sidecar(journal_path: &Path) {
    let _ = std::fs::remove_file(sidecar_path(journal_path));
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp_path = PathBuf::from(tmp);
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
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

fn save_downward_sidecar(path: &Path, staged: &StagedDownwardMetadata) -> Result<()> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(SIDECAR_MAGIC);
    bytes.extend_from_slice(&staged.boot_sector);
    bytes.extend_from_slice(&(staged.fat_bytes.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&staged.fat_bytes);
    match &staged.fixed_root {
        Some(root) => {
            bytes.extend_from_slice(&(root.len() as u64).to_le_bytes());
            bytes.extend_from_slice(root);
        }
        None => bytes.extend_from_slice(&0u64.to_le_bytes()),
    }
    let crc = crc32(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    write_file_atomic(path, &bytes)
}

fn load_downward_sidecar(path: &Path) -> Result<StagedDownwardMetadata> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 8 + 512 + 8 + 8 + 4 || &bytes[..8] != SIDECAR_MAGIC {
        return Err(Error::Operation(
            "metadatos de conversión FAT inválidos o truncados".into(),
        ));
    }
    let body_len = bytes.len() - 4;
    let stored_crc = u32::from_le_bytes(bytes[body_len..].try_into().unwrap());
    if crc32(&bytes[..body_len]) != stored_crc {
        return Err(Error::Operation(
            "CRC de metadatos de conversión FAT no coincide".into(),
        ));
    }
    let mut boot_sector = [0u8; 512];
    boot_sector.copy_from_slice(&bytes[8..520]);
    let mut offset = 520usize;
    let fat_len = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap()) as usize;
    offset += 8;
    if offset
        .checked_add(fat_len)
        .is_none_or(|end| end > body_len)
    {
        return Err(Error::Operation(
            "metadatos de conversión FAT con FAT truncada".into(),
        ));
    }
    let fat_bytes = bytes[offset..offset + fat_len].to_vec();
    offset += fat_len;
    if offset + 8 > body_len {
        return Err(Error::Operation(
            "metadatos de conversión FAT truncados".into(),
        ));
    }
    let root_len = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap()) as usize;
    offset += 8;
    if offset
        .checked_add(root_len)
        .is_none_or(|end| end != body_len)
    {
        return Err(Error::Operation(
            "metadatos de conversión FAT con raíz truncada".into(),
        ));
    }
    let fixed_root = if root_len == 0 {
        None
    } else {
        Some(bytes[offset..offset + root_len].to_vec())
    };
    Ok(StagedDownwardMetadata {
        boot_sector,
        fat_bytes,
        fixed_root,
    })
}

fn build_downward_boot_sector(geom: &FatConversionGeometry) -> Result<[u8; 512]> {
    let old = &geom.old_boot_sector;
    let mut sector = [0u8; 512];
    match geom.target_type {
        FatType::Fat12 if geom.old_boot.fat_type == FatType::Fat16 => {
            sector.copy_from_slice(old);
            if geom.new_total_sectors <= u16::MAX as u64 {
                sector[0x13..0x15]
                    .copy_from_slice(&(geom.new_total_sectors as u16).to_le_bytes());
                sector[0x20..0x24].fill(0);
            } else {
                let total = u32::try_from(geom.new_total_sectors)
                    .map_err(|_| Error::Unsupported("volumen FAT12 demasiado grande".into()))?;
                sector[0x13..0x15].fill(0);
                sector[0x20..0x24].copy_from_slice(&total.to_le_bytes());
            }
            sector[0x16..0x18]
                .copy_from_slice(&(geom.new_fat_size as u16).to_le_bytes());
            sector[0x36..0x3E].copy_from_slice(b"FAT12   ");
        }
        FatType::Fat16 | FatType::Fat12 => {
            sector[0..11].copy_from_slice(&old[0..11]);
            sector[0x0B..0x0D].copy_from_slice(&old[0x0B..0x0D]);
            sector[0x0D] = old[0x0D];
            sector[0x0E..0x10].copy_from_slice(&geom.new_reserved.to_le_bytes());
            sector[0x10] = old[0x10];
            sector[0x11..0x13].copy_from_slice(&geom.new_root_entry_count.to_le_bytes());
            if geom.new_total_sectors <= u16::MAX as u64 {
                sector[0x13..0x15]
                    .copy_from_slice(&(geom.new_total_sectors as u16).to_le_bytes());
                sector[0x20..0x24].fill(0);
            } else {
                let total = u32::try_from(geom.new_total_sectors)
                    .map_err(|_| Error::Unsupported("volumen FAT12/16 demasiado grande".into()))?;
                sector[0x13..0x15].fill(0);
                sector[0x20..0x24].copy_from_slice(&total.to_le_bytes());
            }
            sector[0x15] = old[0x15];
            sector[0x16..0x18]
                .copy_from_slice(&(geom.new_fat_size as u16).to_le_bytes());
            sector[0x1C..0x20].copy_from_slice(&old[0x1C..0x20]);
            sector[0x24] = old[0x40];
            sector[0x25] = 0;
            sector[0x26] = 0x29;
            sector[0x27..0x2B].copy_from_slice(&old[0x43..0x47]);
            sector[0x2B..0x36].copy_from_slice(&old[0x47..0x52]);
            let label = if geom.target_type == FatType::Fat12 {
                b"FAT12   "
            } else {
                b"FAT16   "
            };
            sector[0x36..0x3E].copy_from_slice(label);
        }
        _ => {
            return Err(Error::Unsupported(
                "boot sector para conversión hacia abajo no soportado".into(),
            ));
        }
    }
    sector[510..512].copy_from_slice(&[0x55, 0xAA]);
    Ok(sector)
}

fn set_fat12_entry_bytes(bytes: &mut [u8], cluster: u32, value: u32) -> Result<()> {
    let offset = (cluster + cluster / 2) as usize;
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
    Ok(())
}

fn build_downward_fat_bytes(
    geom: &FatConversionGeometry,
    converted: &[u32],
    media: u8,
) -> Result<Vec<u8>> {
    let len = usize::try_from(geom.new_fat_size as u64 * geom.bps)
        .map_err(|_| Error::InvalidTable("tabla FAT destino demasiado grande".into()))?;
    let mut bytes = vec![0u8; len];
    let total_entries = geom.new_cluster_count as u64 + 2;
    for cluster_u64 in 0..total_entries {
        let cluster = u32::try_from(cluster_u64)
            .map_err(|_| Error::Operation("índice de cluster desbordado".into()))?;
        let value = entry_value(cluster, geom, converted, media);
        match geom.target_type {
            FatType::Fat16 => {
                let offset = cluster as usize * 2;
                if offset + 2 > bytes.len() {
                    return Err(Error::InvalidTable("tabla FAT16 truncada".into()));
                }
                bytes[offset..offset + 2].copy_from_slice(&(value as u16).to_le_bytes());
            }
            FatType::Fat12 => set_fat12_entry_bytes(&mut bytes, cluster, value)?,
            FatType::Fat32 => unreachable!(),
        }
    }
    Ok(bytes)
}

fn build_downward_staging(
    device: &mut dyn BlockDevice,
    partition_offset: u64,
    geom: &FatConversionGeometry,
) -> Result<StagedDownwardMetadata> {
    let (free_clusters, fixed_root) = if geom.old_boot.fat_type == FatType::Fat32 {
        let (root_bytes, chain) = read_root_chain(device, partition_offset, &geom.old_boot)?;
        for &cluster in &chain {
            if cluster > geom.new_cluster_count + 1 {
                return Err(Error::Operation(format!(
                    "el cluster raíz {cluster} quedó fuera del nuevo límite; la reubicación previa está incompleta"
                )));
            }
        }
        let root_len = geom.new_root_entry_count as usize * 32;
        let mut fixed = vec![0u8; root_len];
        let copy_len = root_bytes.len().min(fixed.len());
        fixed[..copy_len].copy_from_slice(&root_bytes[..copy_len]);
        let free: HashSet<u32> = chain.into_iter().collect();
        (free, Some(fixed))
    } else {
        (HashSet::new(), None)
    };
    let converted = read_converted_entries(device, partition_offset, geom, &free_clusters)?;
    let boot_sector = build_downward_boot_sector(geom)?;
    let fat_bytes = build_downward_fat_bytes(geom, &converted, geom.old_boot.media)?;
    Ok(StagedDownwardMetadata {
        boot_sector,
        fat_bytes,
        fixed_root,
    })
}

fn write_staged_downward_metadata(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    partition_offset: u64,
    geom: &FatConversionGeometry,
    staged: &StagedDownwardMetadata,
) -> Result<()> {
    let current = grow_plan::read_device_range(device, partition_offset, 512)?;
    if current[..] != geom.old_boot_sector[..] {
        return Err(Error::Operation(
            "el sector de arranque FAT cambió durante la conversión".into(),
        ));
    }
    let expected_fat_len = usize::try_from(geom.new_fat_size as u64 * geom.bps)
        .map_err(|_| Error::InvalidTable("tabla FAT destino demasiado grande".into()))?;
    if staged.fat_bytes.len() != expected_fat_len {
        return Err(Error::InvalidTable(
            "los metadatos preparados de la FAT tienen un tamaño incorrecto".into(),
        ));
    }
    let root_sectors = if geom.old_boot.fat_type == FatType::Fat32 {
        geom.new_root_entry_count as u64 * 32 / geom.bps
    } else {
        0
    };
    if geom.old_boot.fat_type == FatType::Fat32 {
        let expected_root_len = root_sectors as usize * geom.bps as usize;
        if staged
            .fixed_root
            .as_ref()
            .is_none_or(|root| root.len() != expected_root_len)
        {
            return Err(Error::InvalidTable(
                "los metadatos preparados del directorio raíz tienen un tamaño incorrecto"
                    .into(),
            ));
        }
    }
    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    for copy in 0..geom.num_fats {
        let copy_abs = partition_offset
            + (geom.new_reserved as u64 + copy * geom.new_fat_size as u64) * geom.bps;
        journal_write_bytes(&mut session, copy_abs, &staged.fat_bytes)?;
    }
    if geom.old_boot.fat_type == FatType::Fat32
        && let Some(root) = &staged.fixed_root
    {
        let root_start = geom.new_reserved as u64 + geom.num_fats * geom.new_fat_size as u64;
        journal_write_bytes(&mut session, partition_offset + root_start * geom.bps, root)?;
    }
    if geom.old_boot.fat_type == FatType::Fat32 {
        let reserved_len = geom.new_reserved as usize * geom.bps as usize;
        let mut reserved = vec![0u8; reserved_len];
        reserved[..512].copy_from_slice(&staged.boot_sector);
        journal_write_bytes(&mut session, partition_offset, &reserved)?;
    } else {
        journal_write_bytes(&mut session, partition_offset, &staged.boot_sector)?;
    }
    session.commit()
}

pub fn execute_downward_conversion(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    partition_offset: u64,
    geom: &FatConversionGeometry,
) -> Result<()> {
    let current = grow_plan::read_device_range(device, partition_offset, 512)?;
    if current[..] != geom.old_boot_sector[..] {
        return Err(Error::Operation(
            "el sector de arranque FAT cambió mientras se preparaba la conversión".into(),
        ));
    }
    let staged = build_downward_staging(device, partition_offset, geom)?;
    let copy_bytes = geom
        .copy_sectors
        .checked_mul(geom.bps)
        .ok_or_else(|| Error::Operation("tamaño de copia de conversión desbordado".into()))?;
    let old_copy_abs = partition_offset + geom.copy_start_sector * geom.bps;
    let new_copy_abs = partition_offset + geom.new_copy_start_sector * geom.bps;
    if copy_bytes > 0 && old_copy_abs != new_copy_abs {
        let sidecar = sidecar_path(journal_path);
        let _ = std::fs::remove_file(&sidecar);
        save_downward_sidecar(&sidecar, &staged)?;
        let dss = device.sector_size() as u64;
        let (plan_path, chunk_path) = grow_plan::plan_paths(journal_path);
        let _ = std::fs::remove_file(&chunk_path);
        let chunk_size = ((4 * 1024 * 1024) / dss).max(1) * dss;
        let mut plan = GrowPlan::new_fat_convert(
            partition_offset,
            old_copy_abs,
            new_copy_abs,
            copy_bytes,
            chunk_size,
            geom.old_fat_size,
            geom.new_fat_size,
            geom.new_root_entry_count as u32,
            geom.new_total_sectors,
            target_code(geom.target_type),
            new_copy_abs > old_copy_abs,
            geom.old_boot_sector,
        )?;
        plan.save_atomic(&plan_path)?;
        grow_plan::run_shift_copy(device, &mut plan, &plan_path, &chunk_path)?;
        write_staged_downward_metadata(device, journal_path, partition_offset, geom, &staged)?;
        grow_plan::remove_plan_files(journal_path);
        remove_sidecar(journal_path);
    } else {
        write_staged_downward_metadata(device, journal_path, partition_offset, geom, &staged)?;
    }
    Ok(())
}

pub fn execute_conversion(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    partition_offset: u64,
    geom: &FatConversionGeometry,
) -> Result<()> {
    if fat_order(geom.target_type) < fat_order(geom.old_boot.fat_type) {
        return execute_downward_conversion(device, journal_path, partition_offset, geom);
    }
    validate_conversion_source(device, partition_offset, geom)?;
    let copy_bytes = geom
        .copy_sectors
        .checked_mul(geom.bps)
        .ok_or_else(|| Error::Operation("tamaño de copia de conversión desbordado".into()))?;
    let old_copy_abs = partition_offset + geom.copy_start_sector * geom.bps;
    let new_copy_abs = partition_offset + geom.new_copy_start_sector * geom.bps;
    if copy_bytes > 0 && old_copy_abs != new_copy_abs {
        let dss = device.sector_size() as u64;
        let (plan_path, chunk_path) = grow_plan::plan_paths(journal_path);
        let _ = std::fs::remove_file(&chunk_path);
        let chunk_size = ((4 * 1024 * 1024) / dss).max(1) * dss;
        let mut plan = GrowPlan::new_fat_convert(
            partition_offset,
            old_copy_abs,
            new_copy_abs,
            copy_bytes,
            chunk_size,
            geom.old_fat_size,
            geom.new_fat_size,
            geom.new_root_cluster.unwrap_or(0),
            geom.new_total_sectors,
            target_code(geom.target_type),
            geom.new_copy_start_sector >= geom.copy_start_sector,
            geom.old_boot_sector,
        )?;
        plan.save_atomic(&plan_path)?;
        grow_plan::run_shift_copy(device, &mut plan, &plan_path, &chunk_path)?;
        write_conversion_metadata(device, journal_path, partition_offset, geom)?;
        grow_plan::remove_plan_files(journal_path);
    } else {
        write_conversion_metadata(device, journal_path, partition_offset, geom)?;
    }
    Ok(())
}

pub fn recover_conversion_plan(
    device: &mut dyn BlockDevice,
    journal_path: &Path,
    plan: &mut GrowPlan,
    plan_path: &Path,
    chunk_path: &Path,
) -> Result<()> {
    if plan.kind != PlanKind::FatConvert {
        return Err(Error::Operation(
            "plan de conversión FAT con tipo incorrecto".into(),
        ));
    }
    let old_boot = fat::parse_boot_sector(&plan.old_boot_sector)?;
    let target_type = target_from_code(plan.added_clusters)?;
    let downward = fat_order(target_type) < fat_order(old_boot.fat_type);
    let geom = if downward {
        let root_entries = u16::try_from(plan.new_heap_offset)
            .map_err(|_| Error::Operation("plan de conversión FAT con raíz inválida".into()))?;
        compute_downward_conversion_geometry(
            &plan.old_boot_sector,
            &old_boot,
            plan.new_total_sectors,
            target_type,
            root_entries,
        )?
    } else {
        compute_conversion_geometry(
            &plan.old_boot_sector,
            &old_boot,
            plan.new_total_sectors,
            target_type,
        )?
    };
    let old_copy_abs = plan.partition_offset + geom.copy_start_sector * geom.bps;
    let new_copy_abs = plan.partition_offset + geom.new_copy_start_sector * geom.bps;
    let copy_bytes = geom.copy_sectors * geom.bps;
    let expected_copy_from_end = geom.new_copy_start_sector >= geom.copy_start_sector;
    if geom.old_fat_size != plan.old_fat_size
        || geom.new_fat_size != plan.new_fat_size
        || old_copy_abs != plan.old_data_offset
        || new_copy_abs != plan.new_data_offset
        || copy_bytes != plan.copy_bytes
        || plan.copy_from_end != expected_copy_from_end
        || if downward {
            geom.new_root_entry_count as u32 != plan.new_heap_offset
        } else {
            geom.new_root_cluster.unwrap_or(0) != plan.new_heap_offset
        }
    {
        return Err(Error::Operation(
            "el plan de conversión FAT no coincide con la geometría calculada".into(),
        ));
    }
    let current_bytes = grow_plan::read_device_range(device, plan.partition_offset, 512)?;
    let current = fat::parse_boot_sector(&current_bytes).ok();
    if let Some(current) = current
        && current.fat_type == geom.target_type
        && current.total_sectors() == geom.new_total_sectors
        && current.fat_size_sectors() == geom.new_fat_size
        && (geom.target_type != FatType::Fat32
            || Some(current.root_cluster) == geom.new_root_cluster)
        && (downward
            && old_boot.fat_type != FatType::Fat32
            || current.root_entry_count == geom.new_root_entry_count)
    {
        remove_sidecar(journal_path);
        return Ok(());
    }
    if current_bytes[..] != plan.old_boot_sector[..] {
        return Err(Error::InvalidTable(
            "el sector de arranque FAT no coincide con el plan de conversión pendiente".into(),
        ));
    }
    grow_plan::run_shift_copy(device, plan, plan_path, chunk_path)?;
    if downward {
        let sidecar = sidecar_path(journal_path);
        let staged = load_downward_sidecar(&sidecar)?;
        write_staged_downward_metadata(
            device,
            journal_path,
            plan.partition_offset,
            &geom,
            &staged,
        )?;
        remove_sidecar(journal_path);
    } else {
        write_conversion_metadata(device, journal_path, plan.partition_offset, &geom)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::ImageDevice;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("partwin-fat-convert-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!(
            "{name}-{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn pattern(cluster: u32, index: usize) -> u8 {
        ((cluster as usize * 41 + index * 13 + 7) % 251) as u8
    }

    fn cluster_bytes(cluster: u32) -> Vec<u8> {
        (0..512).map(|index| pattern(cluster, index)).collect()
    }

    fn fat16_boot(total: u16, fat_size: u16) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
        sector[3..11].copy_from_slice(b"MSDOS5.0");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 1;
        sector[0x0E..0x10].copy_from_slice(&1u16.to_le_bytes());
        sector[0x10] = 2;
        sector[0x11..0x13].copy_from_slice(&512u16.to_le_bytes());
        sector[0x13..0x15].copy_from_slice(&total.to_le_bytes());
        sector[0x15] = 0xF8;
        sector[0x16..0x18].copy_from_slice(&fat_size.to_le_bytes());
        sector[0x24] = 0x80;
        sector[0x27..0x2B].copy_from_slice(&0x89AB_CDEFu32.to_le_bytes());
        sector[0x2B..0x36].copy_from_slice(b"CONVERT16  ");
        sector[0x36..0x3E].copy_from_slice(b"FAT16   ");
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn fat12_boot(total: u16, fat_size: u16) -> [u8; 512] {
        let mut sector = fat16_boot(total, fat_size);
        sector[0x11..0x13].copy_from_slice(&224u16.to_le_bytes());
        sector[0x2B..0x36].copy_from_slice(b"CONVERT12  ");
        sector[0x36..0x3E].copy_from_slice(b"FAT12   ");
        sector
    }

    fn set_fat12_entry(bytes: &mut [u8], cluster: u32, value: u16) {
        let offset = (cluster + cluster / 2) as usize;
        let raw = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
        let updated = if cluster.is_multiple_of(2) {
            (raw & 0xF000) | (value & 0x0FFF)
        } else {
            (raw & 0x000F) | ((value & 0x0FFF) << 4)
        };
        bytes[offset..offset + 2].copy_from_slice(&updated.to_le_bytes());
    }

    fn set_fat16_entry(bytes: &mut [u8], cluster: u32, value: u16) {
        let offset = cluster as usize * 2;
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn root_entry(name: &[u8], attr: u8, cluster: u32) -> [u8; 32] {
        let mut entry = [0u8; 32];
        entry[..name.len().min(11)].copy_from_slice(&name[..name.len().min(11)]);
        entry[11] = attr;
        entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        entry
    }

    #[test]
    fn converts_fat16_to_fat32_preserving_data_and_root() {
        let journal_path = temp_path("fat16-to-32.journal");
        let old_boot_bytes = fat16_boot(5073, 20);
        let old_boot = fat::parse_boot_sector(&old_boot_bytes).unwrap();
        let image_path = temp_path("fat16-to-32.img");
        let mut device = ImageDevice::create(&image_path, 40 * 1024 * 1024, 512).unwrap();
        device.write_at(0, &old_boot_bytes).unwrap();
        let mut fat = vec![0u8; 20 * 512];
        set_fat16_entry(&mut fat, 0, 0xFFF8);
        set_fat16_entry(&mut fat, 1, 0xFFFF);
        for (cluster, value) in [
            (2u32, 3u16),
            (3, 0xFFFF),
            (4200, 4201),
            (4201, 0xFFFF),
            (4300, 0xFFFF),
            (4400, 0xFFFF),
        ] {
            set_fat16_entry(&mut fat, cluster, value);
        }
        device.write_at(512, &fat).unwrap();
        device.write_at(21 * 512, &fat).unwrap();
        let mut root = vec![0u8; 512 * 32];
        root[0..32].copy_from_slice(&root_entry(b"FILEA   TXT", 0x20, 2));
        root[32..64].copy_from_slice(&root_entry(b"FILEB   TXT", 0x20, 4200));
        root[64..96].copy_from_slice(&root_entry(b"DIRC       ", 0x10, 4300));
        device.write_at(41 * 512, &root).unwrap();
        for cluster in [2u32, 3, 4200, 4201] {
            let offset = (73 + (cluster as u64 - 2)) * 512;
            device
                .write_at(offset, &cluster_bytes(cluster))
                .unwrap();
        }
        let mut dir = vec![0u8; 512];
        dir[0..11].fill(b' ');
        dir[0] = b'.';
        dir[11] = 0x10;
        dir[26..28].copy_from_slice(&4300u16.to_le_bytes());
        dir[32..43].fill(b' ');
        dir[32] = b'.';
        dir[33] = b'.';
        dir[32 + 11] = 0x10;
        dir[64..96].copy_from_slice(&root_entry(b"FILED   TXT", 0x20, 4400));
        device.write_at((73 + 4298) * 512, &dir).unwrap();
        device
            .write_at((73 + 4398) * 512, &cluster_bytes(4400))
            .unwrap();

        let geometry =
            compute_conversion_geometry(&old_boot_bytes, &old_boot, 70_000, FatType::Fat32)
                .unwrap();
        assert_eq!(geometry.target_type, FatType::Fat32);
        assert_eq!(geometry.new_reserved, 32);
        assert_eq!(geometry.root_clusters, 32);
        assert!(geometry.new_cluster_count >= 65_525);
        assert_eq!(geometry.new_root_cluster, Some(5002));
        execute_conversion(&mut device, &journal_path, 0, &geometry).unwrap();
        assert!(!grow_plan::plan_paths(&journal_path).0.exists());

        let mut new_boot_bytes = vec![0u8; 32 * 512];
        device.read_at(0, &mut new_boot_bytes).unwrap();
        let primary = fat::parse_boot_sector(&new_boot_bytes[..512]).unwrap();
        let backup = fat::parse_boot_sector(&new_boot_bytes[6 * 512..6 * 512 + 512]).unwrap();
        assert_eq!(primary.fat_type, FatType::Fat32);
        assert!(fat::same_volume(&primary, &backup));
        assert_eq!(primary.total_sectors(), 70_000);
        assert_eq!(primary.fat_size_sectors(), geometry.new_fat_size);
        assert_eq!(primary.root_cluster, 5002);
        assert_eq!(primary.volume_id, old_boot.volume_id);
        let fsinfo = fat::parse_fsinfo(&new_boot_bytes[512..1024]).unwrap();
        assert_eq!(fsinfo.next_free, 0xFFFF_FFFF);
        assert_eq!(
            fsinfo.free_count,
            geometry.new_cluster_count - 6 - geometry.root_clusters
        );
        let backup_fsinfo = fat::parse_fsinfo(&new_boot_bytes[7 * 512..7 * 512 + 512]).unwrap();
        assert_eq!(backup_fsinfo.free_count, fsinfo.free_count);

        let fat_bytes = geometry.new_fat_size as usize * 512;
        for copy in 0..2u64 {
            let offset =
                (32 + copy * geometry.new_fat_size as u64) * 512;
            let bytes = grow_plan::read_device_range(&mut device, offset, fat_bytes).unwrap();
            let value = |cluster: u32| -> u32 {
                let index = cluster as usize * 4;
                u32::from_le_bytes(bytes[index..index + 4].try_into().unwrap())
            };
            assert_eq!(value(0), 0x0FFF_FFF8);
            assert_eq!(value(1), 0x0FFF_FFFF);
            assert_eq!(value(2), 3);
            assert_eq!(value(3), 0x0FFF_FFFF);
            assert_eq!(value(4200), 4201);
            assert_eq!(value(4201), 0x0FFF_FFFF);
            assert_eq!(value(4300), 0x0FFF_FFFF);
            assert_eq!(value(4400), 0x0FFF_FFFF);
            assert_eq!(value(4), 0);
            assert_eq!(value(5002), 5003);
            assert_eq!(value(5002 + geometry.root_clusters - 1), 0x0FFF_FFFF);
            assert_eq!(value(5002 + geometry.root_clusters), 0);
        }

        let root_offset = (geometry.new_data_start_sector + (5002 - 2)) * 512;
        let new_root = grow_plan::read_device_range(
            &mut device,
            root_offset,
            geometry.root_clusters as usize * 512,
        )
        .unwrap();
        assert_eq!(&new_root[..512 * 32], &root[..]);
        for (cluster, expected) in [(2u32, cluster_bytes(2)), (3, cluster_bytes(3)), (4200, cluster_bytes(4200)), (4201, cluster_bytes(4201)), (4400, cluster_bytes(4400))] {
            let offset = (geometry.new_data_start_sector + (cluster as u64 - 2)) * 512;
            let bytes = grow_plan::read_device_range(&mut device, offset, 512).unwrap();
            assert_eq!(bytes, expected);
        }
        assert_eq!(
            grow_plan::read_device_range(
                &mut device,
                (geometry.new_data_start_sector + (4300 - 2)) * 512,
                512
            )
            .unwrap(),
            dir
        );
        let _ = std::fs::remove_file(&image_path);
        let _ = std::fs::remove_file(&journal_path);
    }

    #[test]
    fn converts_fat12_to_fat16_shifting_root_and_data() {
        let journal_path = temp_path("fat12-to-16.journal");
        let old_boot_bytes = fat12_boot(1021, 3);
        let old_boot = fat::parse_boot_sector(&old_boot_bytes).unwrap();
        let image_path = temp_path("fat12-to-16.img");
        let mut device = ImageDevice::create(&image_path, 4 * 1024 * 1024, 512).unwrap();
        device.write_at(0, &old_boot_bytes).unwrap();
        let mut fat = vec![0u8; 3 * 512];
        set_fat12_entry(&mut fat, 0, 0xFF8);
        set_fat12_entry(&mut fat, 1, 0xFFF);
        for (cluster, value) in [(2u32, 700u16), (700, 0xFFF), (800, 801), (801, 0xFFF)] {
            set_fat12_entry(&mut fat, cluster, value);
        }
        device.write_at(512, &fat).unwrap();
        device.write_at(4 * 512, &fat).unwrap();
        let mut root = vec![0u8; 224 * 32];
        root[0..32].copy_from_slice(&root_entry(b"FILEA   TXT", 0x20, 2));
        root[32..64].copy_from_slice(&root_entry(b"FILEB   TXT", 0x20, 800));
        device.write_at(7 * 512, &root).unwrap();
        for cluster in [2u32, 700, 800, 801] {
            let offset = (21 + (cluster as u64 - 2)) * 512;
            device.write_at(offset, &cluster_bytes(cluster)).unwrap();
        }
        let geometry =
            compute_conversion_geometry(&old_boot_bytes, &old_boot, 5055, FatType::Fat16)
                .unwrap();
        assert_eq!(geometry.target_type, FatType::Fat16);
        assert_eq!(geometry.new_fat_size, 20);
        assert_eq!(geometry.new_data_start_sector, 55);
        assert_eq!(geometry.copy_start_sector, 7);
        assert_eq!(geometry.new_copy_start_sector, 41);
        execute_conversion(&mut device, &journal_path, 0, &geometry).unwrap();

        let mut boot_bytes = vec![0u8; 512];
        device.read_at(0, &mut boot_bytes).unwrap();
        let new_boot = fat::parse_boot_sector(&boot_bytes).unwrap();
        assert_eq!(new_boot.fat_type, FatType::Fat16);
        assert_eq!(new_boot.total_sectors(), 5055);
        assert_eq!(new_boot.fat_size_sectors(), 20);
        assert_eq!(new_boot.root_entry_count, 224);
        for copy in 0..2u64 {
            let fat = grow_plan::read_device_range(
                &mut device,
                (1 + copy * 20) * 512,
                20 * 512,
            )
            .unwrap();
            let value = |cluster: u32| -> u16 {
                u16::from_le_bytes([fat[cluster as usize * 2], fat[cluster as usize * 2 + 1]])
            };
            assert_eq!(value(0), 0xFFF8);
            assert_eq!(value(1), 0xFFFF);
            assert_eq!(value(2), 700);
            assert_eq!(value(700), 0xFFFF);
            assert_eq!(value(800), 801);
            assert_eq!(value(801), 0xFFFF);
            assert_eq!(value(3), 0);
            assert_eq!(value(5001), 0);
        }
        let new_root = grow_plan::read_device_range(&mut device, 41 * 512, 224 * 32).unwrap();
        assert_eq!(new_root, root);
        for cluster in [2u32, 700, 800, 801] {
            let offset = (55 + (cluster as u64 - 2)) * 512;
            let bytes = grow_plan::read_device_range(&mut device, offset, 512).unwrap();
            assert_eq!(bytes, cluster_bytes(cluster));
        }
        let _ = std::fs::remove_file(&image_path);
        let _ = std::fs::remove_file(&journal_path);
    }

    #[test]
    fn rejects_growth_too_small_for_target_type() {
        let old_boot_bytes = fat16_boot(5073, 20);
        let old_boot = fat::parse_boot_sector(&old_boot_bytes).unwrap();
        let error = compute_conversion_geometry(&old_boot_bytes, &old_boot, 65_598, FatType::Fat32)
            .unwrap_err();
        assert!(error.to_string().contains("FAT32"));
        let error = compute_conversion_geometry(&old_boot_bytes, &old_boot, 6000, FatType::Fat16)
            .unwrap_err();
        assert!(error.to_string().contains("superior"));
    }

    #[test]
    fn recovers_fat16_to_fat32_plan_after_partial_copy() {
        let journal_path = temp_path("fat16-to-32-recover.journal");
        let old_boot_bytes = fat16_boot(5073, 20);
        let old_boot = fat::parse_boot_sector(&old_boot_bytes).unwrap();
        let image_path = temp_path("fat16-to-32-recover.img");
        let mut device = ImageDevice::create(&image_path, 40 * 1024 * 1024, 512).unwrap();
        device.write_at(0, &old_boot_bytes).unwrap();
        let mut fat = vec![0u8; 20 * 512];
        set_fat16_entry(&mut fat, 0, 0xFFF8);
        set_fat16_entry(&mut fat, 1, 0xFFFF);
        set_fat16_entry(&mut fat, 2, 0xFFFF);
        device.write_at(512, &fat).unwrap();
        device.write_at(21 * 512, &fat).unwrap();
        let mut root = vec![0u8; 512 * 32];
        root[0..32].copy_from_slice(&root_entry(b"FILEA   TXT", 0x20, 2));
        device.write_at(41 * 512, &root).unwrap();
        device.write_at(73 * 512, &cluster_bytes(2)).unwrap();
        let geometry =
            compute_conversion_geometry(&old_boot_bytes, &old_boot, 70_000, FatType::Fat32)
                .unwrap();
        let copy_bytes = geometry.copy_sectors * geometry.bps;
        let old_copy = geometry.copy_start_sector * geometry.bps;
        let new_copy = geometry.new_copy_start_sector * geometry.bps;
        let mut plan = GrowPlan::new_fat_convert(
            0,
            old_copy,
            new_copy,
            copy_bytes,
            4096,
            geometry.old_fat_size,
            geometry.new_fat_size,
            geometry.new_root_cluster.unwrap(),
            geometry.new_total_sectors,
            target_code(geometry.target_type),
            true,
            geometry.old_boot_sector,
        )
        .unwrap();
        let (plan_path, chunk_path) = grow_plan::plan_paths(&journal_path);
        let copied = 3u64;
        for index in 0..copied {
            let end = plan.copy_bytes - index * plan.chunk_size;
            let start = end.saturating_sub(plan.chunk_size);
            let len = end - start;
            let data = grow_plan::read_device_range(
                &mut device,
                plan.old_data_offset + start,
                len as usize,
            )
            .unwrap();
            grow_plan::write_device_range(&mut device, plan.new_data_offset + start, &data)
                .unwrap();
        }
        plan.next_chunk = copied;
        plan.save_atomic(&plan_path).unwrap();
        let geom_recomputed =
            compute_conversion_geometry(&old_boot_bytes, &old_boot, 70_000, FatType::Fat32)
                .unwrap();
        recover_conversion_plan(
            &mut device,
            &journal_path,
            &mut plan,
            &plan_path,
            &chunk_path,
        )
        .unwrap();
        grow_plan::remove_plan_files(&journal_path);
        assert!(!plan_path.exists());
        let boot_bytes = grow_plan::read_device_range(&mut device, 0, 512).unwrap();
        let new_boot = fat::parse_boot_sector(&boot_bytes).unwrap();
        assert_eq!(new_boot.fat_type, FatType::Fat32);
        assert_eq!(new_boot.root_cluster, geom_recomputed.new_root_cluster.unwrap());
        let root_offset =
            (geom_recomputed.new_data_start_sector + (new_boot.root_cluster as u64 - 2)) * 512;
        let new_root = grow_plan::read_device_range(&mut device, root_offset, 512).unwrap();
        assert_eq!(&new_root[..32], &root[..32]);
        let file_offset = (geom_recomputed.new_data_start_sector) * 512;
        let file_data = grow_plan::read_device_range(&mut device, file_offset, 512).unwrap();
        assert_eq!(file_data, cluster_bytes(2));
        let _ = std::fs::remove_file(&image_path);
        let _ = std::fs::remove_file(&journal_path);
    }

    fn fat32_boot(total: u32, fat_size: u32) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        sector[3..11].copy_from_slice(b"MSWIN4.1");
        sector[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        sector[0x0D] = 1;
        sector[0x0E..0x10].copy_from_slice(&32u16.to_le_bytes());
        sector[0x10] = 2;
        sector[0x15] = 0xF8;
        sector[0x1C..0x20].copy_from_slice(&0u32.to_le_bytes());
        sector[0x20..0x24].copy_from_slice(&total.to_le_bytes());
        sector[0x24..0x28].copy_from_slice(&fat_size.to_le_bytes());
        sector[0x2C..0x30].copy_from_slice(&2u32.to_le_bytes());
        sector[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        sector[0x32..0x34].copy_from_slice(&6u16.to_le_bytes());
        sector[0x40] = 0x80;
        sector[0x42] = 0x29;
        sector[0x43..0x47].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        sector[0x47..0x52].copy_from_slice(b"CONVERT32  ");
        sector[0x52..0x5A].copy_from_slice(b"FAT32   ");
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn get_fat12_entry(bytes: &[u8], cluster: u32) -> u16 {
        let offset = (cluster + cluster / 2) as usize;
        let raw = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
        if cluster.is_multiple_of(2) {
            raw & 0x0FFF
        } else {
            (raw >> 4) & 0x0FFF
        }
    }

    fn get_fat16_entry(bytes: &[u8], cluster: u32) -> u16 {
        let offset = cluster as usize * 2;
        u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
    }

    #[test]
    fn converts_fat16_to_fat12_moving_root_and_data_backwards() {
        let journal_path = temp_path("fat16-to-12.journal");
        let old_boot_bytes = fat16_boot(5073, 20);
        let old_boot = fat::parse_boot_sector(&old_boot_bytes).unwrap();
        let image_path = temp_path("fat16-to-12.img");
        let mut device = ImageDevice::create(&image_path, 8 * 1024 * 1024, 512).unwrap();
        device.write_at(0, &old_boot_bytes).unwrap();
        let mut fat = vec![0u8; 20 * 512];
        set_fat16_entry(&mut fat, 0, 0xFFF8);
        set_fat16_entry(&mut fat, 1, 0xFFFF);
        for (cluster, value) in [(2u32, 3u16), (3, 0xFFFF), (2500, 2501), (2501, 0xFFFF)] {
            set_fat16_entry(&mut fat, cluster, value);
        }
        device.write_at(512, &fat).unwrap();
        device.write_at(21 * 512, &fat).unwrap();
        let mut root = vec![0u8; 512 * 32];
        root[0..32].copy_from_slice(&root_entry(b"FILEA   TXT", 0x20, 2));
        root[32..64].copy_from_slice(&root_entry(b"FILEB   TXT", 0x20, 2500));
        device.write_at(41 * 512, &root).unwrap();
        for cluster in [2u32, 3, 2500, 2501] {
            let offset = (73 + (cluster as u64 - 2)) * 512;
            device.write_at(offset, &cluster_bytes(cluster)).unwrap();
        }
        let geometry = compute_downward_conversion_geometry(
            &old_boot_bytes,
            &old_boot,
            3051,
            FatType::Fat12,
            0,
        )
        .unwrap();
        assert_eq!(geometry.target_type, FatType::Fat12);
        assert_eq!(geometry.new_fat_size, 9);
        assert_eq!(geometry.new_data_start_sector, 51);
        assert_eq!(geometry.copy_start_sector, 41);
        assert_eq!(geometry.new_copy_start_sector, 19);
        assert_eq!(geometry.copy_sectors, 32 + 3000);
        execute_conversion(&mut device, &journal_path, 0, &geometry).unwrap();
        assert!(!sidecar_path(&journal_path).exists());
        assert!(!grow_plan::plan_paths(&journal_path).0.exists());
        let mut boot_bytes = vec![0u8; 512];
        device.read_at(0, &mut boot_bytes).unwrap();
        let new_boot = fat::parse_boot_sector(&boot_bytes).unwrap();
        assert_eq!(new_boot.fat_type, FatType::Fat12);
        assert_eq!(new_boot.total_sectors(), 3051);
        assert_eq!(new_boot.fat_size_sectors(), 9);
        assert_eq!(new_boot.root_entry_count, 512);
        for copy in 0..2u64 {
            let fat = grow_plan::read_device_range(&mut device, (1 + copy * 9) * 512, 9 * 512).unwrap();
            assert_eq!(get_fat12_entry(&fat, 0), 0xFF8);
            assert_eq!(get_fat12_entry(&fat, 1), 0xFFF);
            assert_eq!(get_fat12_entry(&fat, 2), 3);
            assert_eq!(get_fat12_entry(&fat, 3), 0xFFF);
            assert_eq!(get_fat12_entry(&fat, 2500), 2501);
            assert_eq!(get_fat12_entry(&fat, 2501), 0xFFF);
            assert_eq!(get_fat12_entry(&fat, 4), 0);
        }
        let new_root = grow_plan::read_device_range(&mut device, 19 * 512, 32 * 512).unwrap();
        assert_eq!(new_root, root);
        for cluster in [2u32, 3, 2500, 2501] {
            let actual = grow_plan::read_device_range(
                &mut device,
                (51 + (cluster as u64 - 2)) * 512,
                512,
            )
            .unwrap();
            assert_eq!(actual, cluster_bytes(cluster));
        }
        let _ = std::fs::remove_file(&image_path);
        let _ = std::fs::remove_file(&journal_path);
    }

    #[test]
    fn converts_fat32_to_fat16_migrating_root_to_fixed_directory() {
        let journal_path = temp_path("fat32-to-16.journal");
        let old_boot_bytes = fat32_boot(67072, 520);
        let old_boot = fat::parse_boot_sector(&old_boot_bytes).unwrap();
        let image_path = temp_path("fat32-to-16.img");
        let old_total_bytes = 67072u64 * 512;
        let mut device = ImageDevice::create(&image_path, old_total_bytes, 512).unwrap();
        device.write_at(0, &old_boot_bytes).unwrap();
        let mut fat = vec![0u8; 520 * 512];
        set_fat16_entry(&mut fat, 0, 0xFFF8);
        let set32 = |bytes: &mut [u8], cluster: u32, value: u32| {
            let offset = cluster as usize * 4;
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        set32(&mut fat, 2, 0xFFFF_FFFF);
        set32(&mut fat, 4, 5);
        set32(&mut fat, 5, 0xFFFF_FFFF);
        set32(&mut fat, 1000, 0xFFFF_FFFF);
        device.write_at(32 * 512, &fat).unwrap();
        device.write_at(552 * 512, &fat).unwrap();
        let data_start = 1072u64;
        let mut root = vec![0u8; 512];
        root[0..32].copy_from_slice(&root_entry(b"FILEA   TXT", 0x20, 4));
        root[32..64].copy_from_slice(&root_entry(b"FILEB   TXT", 0x20, 1000));
        device.write_at(data_start * 512, &root).unwrap();
        for cluster in [4u32, 5, 1000] {
            let offset = (data_start + (cluster as u64 - 2)) * 512;
            device.write_at(offset, &cluster_bytes(cluster)).unwrap();
        }
        let root_entries = required_fixed_root_entries(&mut device, 0, &old_boot).unwrap();
        assert_eq!(root_entries, 16);
        let geometry = compute_downward_conversion_geometry(
            &old_boot_bytes,
            &old_boot,
            20_000,
            FatType::Fat16,
            root_entries,
        )
        .unwrap();
        assert_eq!(geometry.target_type, FatType::Fat16);
        assert_eq!(geometry.new_root_entry_count, 16);
        assert_eq!(geometry.new_fat_size, 78);
        assert_eq!(geometry.new_data_start_sector, 189);
        assert_eq!(geometry.copy_start_sector, 1072);
        assert_eq!(geometry.new_copy_start_sector, 189);
        execute_conversion(&mut device, &journal_path, 0, &geometry).unwrap();
        assert!(!sidecar_path(&journal_path).exists());
        let mut boot_bytes = vec![0u8; 512];
        device.read_at(0, &mut boot_bytes).unwrap();
        let new_boot = fat::parse_boot_sector(&boot_bytes).unwrap();
        assert_eq!(new_boot.fat_type, FatType::Fat16);
        assert_eq!(new_boot.total_sectors(), 20_000);
        assert_eq!(new_boot.fat_size_sectors(), 78);
        assert_eq!(new_boot.root_entry_count, 16);
        for copy in 0..2u64 {
            let fat = grow_plan::read_device_range(
                &mut device,
                (32 + copy * 78) * 512,
                78 * 512,
            )
            .unwrap();
            assert_eq!(get_fat16_entry(&fat, 0), 0xFFF8);
            assert_eq!(get_fat16_entry(&fat, 1), 0xFFFF);
            assert_eq!(get_fat16_entry(&fat, 2), 0);
            assert_eq!(get_fat16_entry(&fat, 4), 5);
            assert_eq!(get_fat16_entry(&fat, 5), 0xFFFF);
            assert_eq!(get_fat16_entry(&fat, 1000), 0xFFFF);
            assert_eq!(get_fat16_entry(&fat, 3), 0);
        }
        let fixed_root = grow_plan::read_device_range(&mut device, 188 * 512, 512).unwrap();
        assert_eq!(&fixed_root[..64], &root[..64]);
        assert!(fixed_root[64..].iter().all(|&byte| byte == 0));
        for cluster in [4u32, 5, 1000] {
            let actual = grow_plan::read_device_range(
                &mut device,
                (189 + (cluster as u64 - 2)) * 512,
                512,
            )
            .unwrap();
            assert_eq!(actual, cluster_bytes(cluster));
        }
        let _ = std::fs::remove_file(&image_path);
        let _ = std::fs::remove_file(&journal_path);
    }

    #[test]
    fn recovers_fat16_to_fat12_plan_with_sidecar_after_partial_copy() {
        let journal_path = temp_path("fat16-to-12-recover.journal");
        let old_boot_bytes = fat16_boot(5073, 20);
        let old_boot = fat::parse_boot_sector(&old_boot_bytes).unwrap();
        let image_path = temp_path("fat16-to-12-recover.img");
        let mut device = ImageDevice::create(&image_path, 8 * 1024 * 1024, 512).unwrap();
        device.write_at(0, &old_boot_bytes).unwrap();
        let mut fat = vec![0u8; 20 * 512];
        set_fat16_entry(&mut fat, 0, 0xFFF8);
        set_fat16_entry(&mut fat, 1, 0xFFFF);
        set_fat16_entry(&mut fat, 2, 0xFFFF);
        device.write_at(512, &fat).unwrap();
        device.write_at(21 * 512, &fat).unwrap();
        let mut root = vec![0u8; 512 * 32];
        root[0..32].copy_from_slice(&root_entry(b"FILEA   TXT", 0x20, 2));
        device.write_at(41 * 512, &root).unwrap();
        device.write_at(73 * 512, &cluster_bytes(2)).unwrap();
        let geometry = compute_downward_conversion_geometry(
            &old_boot_bytes,
            &old_boot,
            3051,
            FatType::Fat12,
            0,
        )
        .unwrap();
        let staged = build_downward_staging(&mut device, 0, &geometry).unwrap();
        let sidecar = sidecar_path(&journal_path);
        save_downward_sidecar(&sidecar, &staged).unwrap();
        let copy_bytes = geometry.copy_sectors * geometry.bps;
        let old_copy = geometry.copy_start_sector * geometry.bps;
        let new_copy = geometry.new_copy_start_sector * geometry.bps;
        let mut plan = GrowPlan::new_fat_convert(
            0,
            old_copy,
            new_copy,
            copy_bytes,
            geometry.bps,
            geometry.old_fat_size,
            geometry.new_fat_size,
            geometry.new_root_entry_count as u32,
            geometry.new_total_sectors,
            target_code(geometry.target_type),
            false,
            geometry.old_boot_sector,
        )
        .unwrap();
        let (plan_path, chunk_path) = grow_plan::plan_paths(&journal_path);
        let copied = 4u64;
        for index in 0..copied {
            let (offset, len) = plan.chunk_range(index);
            let data = grow_plan::read_device_range(
                &mut device,
                plan.old_data_offset + offset,
                len as usize,
            )
            .unwrap();
            grow_plan::write_device_range(&mut device, plan.new_data_offset + offset, &data)
                .unwrap();
        }
        plan.next_chunk = copied;
        plan.save_atomic(&plan_path).unwrap();
        recover_conversion_plan(
            &mut device,
            &journal_path,
            &mut plan,
            &plan_path,
            &chunk_path,
        )
        .unwrap();
        grow_plan::remove_plan_files(&journal_path);
        assert!(!plan_path.exists());
        assert!(!sidecar.exists());
        let boot_bytes = grow_plan::read_device_range(&mut device, 0, 512).unwrap();
        let new_boot = fat::parse_boot_sector(&boot_bytes).unwrap();
        assert_eq!(new_boot.fat_type, FatType::Fat12);
        assert_eq!(new_boot.total_sectors(), 3051);
        let root_bytes = grow_plan::read_device_range(&mut device, 19 * 512, 512).unwrap();
        assert_eq!(&root_bytes[..32], &root[..32]);
        let data = grow_plan::read_device_range(&mut device, 51 * 512, 512).unwrap();
        assert_eq!(data, cluster_bytes(2));
        let _ = std::fs::remove_file(&image_path);
        let _ = std::fs::remove_file(&journal_path);
    }
}

