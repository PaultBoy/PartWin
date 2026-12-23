use std::time::{Duration, Instant};

use crate::block::BlockDevice;
use crate::engine::{
    CreatePartitionOptions, DiskEngine, PartitionMetadataUpdate, recover_move_plan,
};
use crate::error::{Error, Result};
use crate::fs::{self, FilesystemKind};
use crate::journal::{
    WriteSession, default_journal_path, pending_journal_paths, recover_journal,
};
use crate::partition::convert::{self, ConversionOutcome};
use crate::partition::table::TableModel;
use crate::physical::{PhysicalDiskDevice, VolumeInfo, volumes_on_disk};

fn open_writable(disk_index: u32) -> Result<(PhysicalDiskDevice, std::path::PathBuf)> {
    let journal_path = default_journal_path(disk_index);
    let mut device = PhysicalDiskDevice::open(disk_index)?;
    recover_journal(&mut device, &journal_path)?;
    recover_move_plan(&mut device, &journal_path)?;
    Ok((device, journal_path))
}

fn with_engine<T>(
    disk_index: u32,
    operation: impl FnOnce(&mut DiskEngine<'_>) -> Result<T>,
) -> Result<T> {
    let (mut device, journal_path) = open_writable(disk_index)?;
    let mut engine = DiskEngine::open(&mut device, Some(journal_path))?;
    let value = operation(&mut engine)?;
    engine.commit()?;
    // Let volumes remount before invalidating the cached partition table so
    // Windows keeps their drive letters, then notify it of the new layout.
    device.release_volume_locks();
    device.update_properties()?;
    Ok(value)
}

/// Applies a transactional plan of partition-table operations to a physical
/// disk. Any error or cancellation rolls back the whole plan. If the plan
/// moves a mounted volume, its original drive letter is reassigned after the
/// table commit.
pub fn apply_physical_plan(
    disk_index: u32,
    operations: &[crate::plan::PlanOperation],
    progress: &mut dyn FnMut(crate::plan::PlanProgress),
    cancel: &crate::plan::CancelToken,
) -> Result<()> {
    let move_letters = collect_plan_move_letters(disk_index, operations)?;
    let (mut device, journal_path) = open_writable(disk_index)?;
    crate::plan::execute_plan(&mut device, &journal_path, operations, progress, cancel)?;
    device.release_volume_locks();
    device.update_properties()?;
    drop(device);
    for (new_offset, letter) in move_letters {
        restore_drive_letter_at_offset(disk_index, new_offset, letter)?;
    }
    Ok(())
}

fn collect_plan_move_letters(
    disk_index: u32,
    operations: &[crate::plan::PlanOperation],
) -> Result<Vec<(u64, char)>> {
    let moves: Vec<(u32, i64)> = operations
        .iter()
        .filter_map(|operation| match operation {
            crate::plan::PlanOperation::Move {
                partition_number,
                delta_bytes,
            } => Some((*partition_number, *delta_bytes)),
            _ => None,
        })
        .collect();
    if moves.is_empty() {
        return Ok(Vec::new());
    }
    let (partitions, volumes) = {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        let sector_size = reader.sector_size();
        let table = TableModel::read_from(&mut reader)?;
        (table.partitions(sector_size), volumes_on_disk(disk_index)?)
    };
    let mut result = Vec::new();
    for (partition_number, delta_bytes) in moves {
        if delta_bytes == 0 {
            continue;
        }
        let Some(partition) = partitions
            .iter()
            .find(|partition| partition.number == partition_number)
        else {
            continue;
        };
        let Some(volume) = volumes
            .iter()
            .find(|volume| volume.starting_offset == partition.offset_bytes as i64)
        else {
            continue;
        };
        let Ok(Some(letter)) = crate::fs::volume::current_drive_letter(&volume.path) else {
            continue;
        };
        let Ok(new_offset) = u64::try_from(partition.offset_bytes as i128 + delta_bytes as i128)
        else {
            continue;
        };
        result.push((new_offset, letter));
    }
    Ok(result)
}

/// Formats a physical disk with an empty GPT or MBR partition table.
pub fn format_physical_disk(disk_index: u32, scheme: &str) -> Result<()> {
    if scheme != "gpt" && scheme != "mbr" {
        return Err(Error::Operation(format!(
            "esquema de particiones desconocido: {scheme}"
        )));
    }

    let (mut device, journal_path) = open_writable(disk_index)?;
    let sector_size = device.sector_size();
    let size_bytes = device.size_bytes();
    if size_bytes == 0 || !size_bytes.is_multiple_of(sector_size as u64) {
        return Err(Error::Operation(
            "el tamaño del dispositivo no es un múltiplo del sector".into(),
        ));
    }
    let total_sectors = size_bytes / sector_size as u64;
    let table = match scheme {
        "gpt" => TableModel::format_gpt(size_bytes, sector_size)?,
        _ => TableModel::format_mbr(),
    };

    let mut session = crate::journal::WriteSession::begin(&mut device, Some(journal_path))?;
    table.validate(total_sectors, sector_size)?;
    table.write(&mut session, total_sectors, sector_size)?;
    if scheme == "mbr" {
        // Remove a stale GPT primary header so the disk is unambiguous.
        let zeros = vec![0u8; sector_size as usize];
        session.write_at(sector_size as u64, &zeros)?;
    }
    session.commit()?;
    device.update_properties()?;
    Ok(())
}

/// Converts a physical disk between MBR and GPT without disturbing partition
/// data. The disk's volumes are locked and dismounted while the table changes.
pub fn convert_physical_disk_scheme(
    disk_index: u32,
    scheme: &str,
) -> Result<ConversionOutcome> {
    convert::normalize_scheme(scheme)?;
    with_engine(disk_index, |engine| engine.convert_partition_table(scheme))
}

/// Validates a conversion on a physical disk without modifying it.
pub fn plan_physical_disk_conversion(
    disk_index: u32,
    scheme: &str,
) -> Result<convert::ConversionPlan> {
    let mut device = PhysicalDiskDevice::open_read_only(disk_index)?;
    convert::plan_conversion(&mut device, scheme)
}

/// Creates a partition on a physical disk and returns its partition number.
pub fn create_physical_partition(
    disk_index: u32,
    options: &CreatePartitionOptions,
) -> Result<u32> {
    with_engine(disk_index, |engine| engine.create_partition(options))
}

/// Deletes a partition entry from a physical disk.
pub fn delete_physical_partition(disk_index: u32, partition_number: u32) -> Result<()> {
    with_engine(disk_index, |engine| {
        engine.delete_partition(partition_number)
    })
}

/// Moves a partition and its raw contents on a physical disk.
///
/// Filesystem boot sectors are updated during the move. If the moved partition
/// had a mounted volume with a drive letter, the same letter is reassigned to
/// the relocated volume after Windows rescans the disk.
pub fn move_physical_partition(
    disk_index: u32,
    partition_number: u32,
    delta_bytes: i64,
) -> Result<()> {
    let _ = recover_disk_journal(disk_index)?;
    let old_offset = {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        let sector_size = reader.sector_size();
        let table = TableModel::read_from(&mut reader)?;
        table
            .partitions(sector_size)
            .into_iter()
            .find(|partition| partition.number == partition_number)
            .ok_or_else(|| {
                Error::Operation(format!("la partición {partition_number} no existe"))
            })?
            .offset_bytes
    };
    let old_letter = volumes_on_disk(disk_index)?
        .into_iter()
        .find(|volume| volume.starting_offset == old_offset as i64)
        .and_then(|volume| {
            crate::fs::volume::current_drive_letter(&volume.path)
                .ok()
                .flatten()
        });

    with_engine(disk_index, |engine| {
        engine.move_partition(partition_number, delta_bytes)
    })?;

    let Some(letter) = old_letter else {
        return Ok(());
    };
    if delta_bytes == 0 {
        return Ok(());
    }
    let new_offset = u64::try_from(old_offset as i128 + delta_bytes as i128).map_err(|_| {
        Error::Operation("el desplazamiento deja la partición fuera del rango del disco".into())
    })?;
    restore_drive_letter_at_offset(disk_index, new_offset, letter)
}

fn restore_drive_letter_at_offset(
    disk_index: u32,
    new_offset: u64,
    letter: char,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(volume) = volumes_on_disk(disk_index)?
            .into_iter()
            .find(|volume| volume.starting_offset == new_offset as i64)
        {
            if crate::fs::volume::current_drive_letter(&volume.path).ok().flatten() == Some(letter) {
                return Ok(());
            }
            return crate::fs::volume::set_drive_letter(&volume.path, Some(letter)).map_err(
                |err| {
                    Error::Operation(format!(
                        "la partición se movió pero no se pudo conservar la letra {letter}: {err}"
                    ))
                },
            );
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(Error::Operation(format!(
        "la partición se movió pero no se encontró su volumen en el nuevo offset; reasigná manualmente la letra {letter}"
    )))
}

/// Resizes a partition on a physical disk, keeping filesystem metadata in sync
/// when the partition contains a supported filesystem.
///
/// NTFS volumes are resized online through Windows filesystem control codes:
/// grow resizes the partition first and then extends the filesystem; shrink
/// shrinks the filesystem first and then the partition (rolling back the
/// filesystem grow if the table update fails). Guide-level FAT/exFAT resizing is
/// not implemented yet, and raw/unformatted partitions are resized at the
/// partition-table level.
pub fn resize_physical_partition(
    disk_index: u32,
    partition_number: u32,
    new_size_bytes: u64,
) -> Result<()> {
    resize_physical_partition_with_options(disk_index, partition_number, new_size_bytes, false)
}

/// Resizes a physical partition with an explicit override for unrecognized or
/// unsupported filesystems. `table_only` skips all filesystem handling and only
/// modifies the partition table entry, which can corrupt a filesystem.
pub fn resize_physical_partition_with_options(
    disk_index: u32,
    partition_number: u32,
    new_size_bytes: u64,
    table_only: bool,
) -> Result<()> {
    let _ = recover_disk_journal(disk_index)?;
    let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
    let device_sector_size = reader.sector_size();
    if new_size_bytes == 0 || !new_size_bytes.is_multiple_of(device_sector_size as u64) {
        return Err(Error::Operation(
            "el tamaño nuevo debe ser un múltiplo positivo del tamaño de sector".into(),
        ));
    }

    let table = TableModel::read_from(&mut reader)?;
    let partition = table
        .partitions(device_sector_size)
        .into_iter()
        .find(|partition| partition.number == partition_number)
        .ok_or_else(|| Error::Operation(format!("la partición {partition_number} no existe")))?;
    let old_size_bytes = partition.size_bytes;
    let partition_offset_bytes = partition.offset_bytes;
    let boot = fs::read_partition_boot_sector(&mut reader, partition_offset_bytes)?;
    let filesystem = fs::detect_partition(&mut reader, partition_offset_bytes)?;
    drop(reader);

    if table_only {
        if new_size_bytes == old_size_bytes {
            return Ok(());
        }
        return with_engine(disk_index, |engine| {
            engine.resize_partition(partition_number, new_size_bytes)
        });
    }

    match filesystem {
        FilesystemKind::Ntfs => resize_ntfs_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            &boot,
        ),
        FilesystemKind::Fat => resize_fat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            &boot,
        ),
        FilesystemKind::ExFat => resize_exfat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            &boot,
        ),
        FilesystemKind::Raw => {
            if new_size_bytes == old_size_bytes {
                return Ok(());
            }
            with_engine(disk_index, |engine| {
                engine.resize_partition(partition_number, new_size_bytes)
            })
        }
        FilesystemKind::BitLocker | FilesystemKind::Refs | FilesystemKind::Ext | FilesystemKind::Unknown => {
            Err(Error::Unsupported(format!(
                "sistema de archivos no soportado o no reconocido ({}); para modificar solo la tabla de particiones usá --table-only",
                filesystem.label()
            )))
        }
    }
}

fn resize_ntfs_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
) -> Result<()> {
    let ntfs = fs::ntfs::parse_boot_sector(boot_sector)?;
    let bytes_per_sector = ntfs.bytes_per_sector as u64;
    if !new_size_bytes.is_multiple_of(bytes_per_sector) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bytes_per_sector} bytes"
        )));
    }
    let new_sectors = new_size_bytes / bytes_per_sector;
    let current_volume_sectors = ntfs
        .total_sectors
        .checked_add(1)
        .ok_or_else(|| Error::Operation("tamaño de volumen NTFS inválido".into()))?;

    let volumes = volumes_on_disk(disk_index)?;
    let volume = volumes
        .iter()
        .find(|volume| volume.starting_offset == partition_offset_bytes as i64)
        .ok_or_else(|| {
            Error::Operation(format!(
                "no se encontró un volumen montado para la partición {partition_number}; el redimensionado NTFS requiere un volumen accesible"
            ))
        })?;

    if new_size_bytes == old_size_bytes {
        if new_sectors > current_volume_sectors {
            // Retry of a previous grow whose partition table update succeeded
            // but whose filesystem extension failed.
            fs::volume::extend_volume(&volume.path, new_sectors)?;
        } else if new_sectors < current_volume_sectors {
            return Err(Error::Operation(
                "el volumen NTFS es más grande que la partición; la tabla de particiones es inconsistente"
                    .into(),
            ));
        }
        return Ok(());
    }

    if new_size_bytes < old_size_bytes {
        let keep_lcn = new_size_bytes / ntfs.cluster_size_bytes() as u64;
        fs::relocate::relocate_volume_tail(&volume.path, keep_lcn, false)?;
        let fs_shrunk = new_sectors < current_volume_sectors;
        if fs_shrunk {
            fs::volume::shrink_volume(&volume.path, new_sectors)?;
        }

        let shrink_bytes = i64::try_from(old_size_bytes - new_size_bytes)
            .map_err(|_| Error::Operation("el tamaño de la partición es demasiado grande".into()))?;
        match grow_partition_live(
            disk_index,
            partition_number,
            partition_offset_bytes,
            -shrink_bytes,
        ) {
            Ok(()) => Ok(()),
            Err(err) => {
                if fs_shrunk {
                    match fs::volume::extend_volume(&volume.path, current_volume_sectors) {
                        Ok(()) => Err(Error::Operation(format!(
                            "{err}; se restauró el sistema de archivos a su tamaño anterior y la partición no cambió"
                        ))),
                        Err(compensation_err) => Err(Error::Operation(format!(
                            "{err}; además falló la restauración del sistema de archivos: {compensation_err}"
                        ))),
                    }
                } else {
                    Err(err)
                }
            }
        }
    } else {
        // Growing: grow the partition first so the filesystem has room to
        // extend into.
        let grow_bytes = i64::try_from(new_size_bytes - old_size_bytes)
            .map_err(|_| Error::Operation("el tamaño de la partición es demasiado grande".into()))?;
        grow_partition_live(
            disk_index,
            partition_number,
            partition_offset_bytes,
            grow_bytes,
        )?;
        if new_sectors > current_volume_sectors {
            fs::volume::extend_volume(&volume.path, new_sectors).map_err(|err| {
                Error::Operation(format!(
                    "la partición se amplió a {new_size_bytes} bytes pero falló extender el sistema de archivos NTFS: {err}. Volvé a ejecutar resize con el mismo tamaño para reintentar."
                ))
            })?;
        }
        Ok(())
    }
}

fn grow_partition_live(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    bytes_to_grow: i64,
) -> Result<()> {
    let mut device = PhysicalDiskDevice::open_without_volume_locks(disk_index)?;
    let windows_partition_number = device.resolve_partition_number(partition_offset_bytes)
        .map_err(|err| {
            Error::Operation(format!(
                "no se pudo resolver el número de partición de Windows para la partición {partition_number}: {err}"
            ))
        })?;
    device.grow_partition(windows_partition_number, bytes_to_grow)
}

fn fat_type_label(fat_type: fs::fat::FatType) -> &'static str {
    match fat_type {
        fs::fat::FatType::Fat12 => "FAT12",
        fs::fat::FatType::Fat16 => "FAT16",
        fs::fat::FatType::Fat32 => "FAT32",
    }
}

fn read_device_bytes(
    device: &mut dyn BlockDevice,
    abs_offset: u64,
    len: usize,
) -> Result<Vec<u8>> {
    let dss = device.sector_size() as u64;
    let aligned_start = abs_offset / dss * dss;
    let within = (abs_offset - aligned_start) as usize;
    let total = (within + len).div_ceil(dss as usize) * dss as usize;
    let mut buffer = vec![0u8; total];
    device.read_at(aligned_start, &mut buffer)?;
    Ok(buffer[within..within + len].to_vec())
}

fn prepare_sector_patch(
    device: &mut dyn BlockDevice,
    abs_offset: u64,
    len: usize,
    transform: impl FnOnce(&mut [u8]) -> Result<()>,
    originals: &mut Vec<(u64, Vec<u8>)>,
    patches: &mut Vec<(u64, Vec<u8>)>,
) -> Result<()> {
    let dss = device.sector_size() as u64;
    let aligned_start = abs_offset / dss * dss;
    let within = (abs_offset - aligned_start) as usize;
    let total = (within + len).div_ceil(dss as usize) * dss as usize;
    let mut original = vec![0u8; total];
    device.read_at(aligned_start, &mut original)?;
    let mut patched = original.clone();
    transform(&mut patched[within..within + len])?;
    originals.push((aligned_start, original));
    patches.push((aligned_start, patched));
    Ok(())
}

fn check_fat_clusters_free(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::fat::FatBootSector,
    first_cluster: u32,
    last_cluster: u32,
) -> Result<()> {
    if first_cluster > last_cluster {
        return Ok(());
    }
    let bps = boot.bytes_per_sector as u64;
    let fat_start = partition_offset_bytes + boot.reserved_sectors as u64 * bps;
    if boot.fat_type == fs::fat::FatType::Fat12 {
        if last_cluster as u64 >= boot.fat_capacity_entries() {
            return Err(Error::Operation(format!(
                "el cluster {last_cluster} queda fuera de la tabla FAT12 ({})",
                boot.fat_capacity_entries()
            )));
        }
        let mut cluster = first_cluster;
        while cluster <= last_cluster {
            let chunk_last = cluster.saturating_add(65_535).min(last_cluster);
            let start_byte = boot
                .fat_entry_byte_offset(cluster)
                .ok_or_else(|| Error::Operation("offset de entrada FAT12 desbordado".into()))?;
            let end_byte = boot
                .fat_entry_byte_offset(chunk_last)
                .and_then(|offset| offset.checked_add(2))
                .ok_or_else(|| Error::Operation("offset de entrada FAT12 desbordado".into()))?;
            let chunk_len = usize::try_from(end_byte - start_byte)
                .map_err(|_| Error::Operation("bloque FAT12 demasiado grande".into()))?;
            let bytes = read_device_bytes(device, fat_start + start_byte, chunk_len)?;
            for current in cluster..=chunk_last {
                let offset = boot
                    .fat_entry_byte_offset(current)
                    .ok_or_else(|| Error::Operation("offset de entrada FAT12 desbordado".into()))?
                    - start_byte;
                let offset = offset as usize;
                let raw = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
                let value = if current % 2 == 0 {
                    raw & 0x0FFF
                } else {
                    (raw >> 4) & 0x0FFF
                };
                if value != 0 {
                    return Err(Error::Operation(format!(
                        "el cluster {current} está asignado y se requiere libre para redimensionar el volumen"
                    )));
                }
            }
            if chunk_last == last_cluster {
                break;
            }
            cluster = chunk_last + 1;
        }
        return Ok(());
    }
    let entry_size = boot.fat_entry_size().ok_or_else(|| {
        Error::Unsupported("tamaño de entrada FAT desconocido".into())
    })? as usize;
    let start_byte = first_cluster as u64 * entry_size as u64;
    let end_byte = (last_cluster as u64 + 1) * entry_size as u64;

    let chunk_limit = 1024 * 1024u64;
    let mut position = start_byte;
    while position < end_byte {
        let chunk_len = (end_byte - position).min(chunk_limit) as usize;
        let bytes = read_device_bytes(device, fat_start + position, chunk_len)?;
        for (offset, entry) in bytes.chunks_exact(entry_size).enumerate() {
            let value = if entry_size == 4 {
                u32::from_le_bytes(entry.try_into().unwrap())
            } else {
                u16::from_le_bytes(entry.try_into().unwrap()) as u32
            };
            if value != 0 {
                let cluster = first_cluster as u64
                    + (position - start_byte) / entry_size as u64
                    + offset as u64;
                return Err(Error::Operation(format!(
                    "el cluster {cluster} está asignado y se requiere libre para redimensionar el volumen"
                )));
            }
        }
        position += chunk_len as u64;
    }
    Ok(())
}

fn resize_fat_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
) -> Result<()> {
    let boot = fs::fat::parse_boot_sector(boot_sector)?;
    if new_size_bytes == old_size_bytes {
        return Ok(());
    }
    if new_size_bytes > old_size_bytes {
        return grow_fat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            &boot,
        );
    }
    let bps = boot.bytes_per_sector as u64;
    if !new_size_bytes.is_multiple_of(bps) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bps} bytes"
        )));
    }
    let old_total_sectors = boot.total_sectors();
    let new_total_sectors = new_size_bytes / bps;
    let old_cluster_count = boot
        .cluster_count()
        .ok_or_else(|| Error::Operation("el volumen FAT no tiene clusters válidos".into()))?;
    let new_cluster_count = boot
        .cluster_count_for_total(new_total_sectors)
        .ok_or_else(|| Error::Operation("el tamaño nuevo es demasiado pequeño para el sistema de archivos".into()))?;
    if new_cluster_count == 0 || new_total_sectors >= old_total_sectors {
        return Err(Error::Operation(
            "el tamaño nuevo debe ser menor que el volumen actual".into(),
        ));
    }
    if new_cluster_count > old_cluster_count {
        return Err(Error::Operation(
            "el tamaño nuevo requiere más clusters que el volumen actual".into(),
        ));
    }
    if !boot.matches_fat_type(new_cluster_count) {
        return Err(Error::Unsupported(format!(
            "el nuevo tamaño cambia el tipo de FAT ({} → {} clusters); convertir entre FAT12/16/32 no está soportado",
            fat_type_label(boot.fat_type),
            new_cluster_count
        )));
    }
    let removed_clusters = old_cluster_count - new_cluster_count;
    if removed_clusters > 0 {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        check_fat_clusters_free(
            &mut reader,
            partition_offset_bytes,
            &boot,
            new_cluster_count + 2,
            old_cluster_count + 1,
        )?;
    }

    let mut device = PhysicalDiskDevice::open(disk_index)?;
    let journal_path = default_journal_path(disk_index);
    recover_journal(&mut device, &journal_path)?;

    let mut originals: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();

    prepare_sector_patch(
        &mut device,
        partition_offset_bytes,
        512,
        |sector| fs::fat::set_total_sectors(sector, new_total_sectors),
        &mut originals,
        &mut patches,
    )?;

    if boot.fat_type == fs::fat::FatType::Fat32 {
        if let Some(backup_sector) = boot.backup_boot_sector_sector() {
            let backup_offset = partition_offset_bytes + backup_sector * bps;
            prepare_sector_patch(
                &mut device,
                backup_offset,
                512,
                |sector| {
                    let backup = fs::fat::parse_boot_sector(sector).map_err(|err| {
                        Error::Operation(format!("sector de arranque de respaldo FAT32 inválido: {err}"))
                    })?;
                    if !fs::fat::same_volume(&boot, &backup) {
                        return Err(Error::Operation(
                            "el sector de arranque de respaldo FAT32 no coincide con el primario"
                                .into(),
                        ));
                    }
                    fs::fat::set_total_sectors(sector, new_total_sectors)
                },
                &mut originals,
                &mut patches,
            )?;
        }

        let fsinfo_sector = boot.fsinfo_sector;
        if fsinfo_sector != 0 && fsinfo_sector != 0xFFFF {
            let fsinfo_offset = partition_offset_bytes + fsinfo_sector as u64 * bps;
            prepare_sector_patch(
                &mut device,
                fsinfo_offset,
                512,
                |sector| {
                    if fs::fat::parse_fsinfo(sector).is_none() {
                        return Err(Error::InvalidTable(
                            "sector FSInfo FAT32 inválido".into(),
                        ));
                    }
                    fs::fat::update_fsinfo_after_shrink(
                        sector,
                        removed_clusters,
                        new_cluster_count + 1,
                    )
                },
                &mut originals,
                &mut patches,
            )?;
        }

        if let Some(backup_sector) = boot.backup_boot_sector_sector() {
            let backup_fsinfo_sector = backup_sector + 1;
            if backup_fsinfo_sector < boot.reserved_sectors as u64
                && backup_fsinfo_sector != fsinfo_sector as u64
            {
                let backup_fsinfo_offset =
                    partition_offset_bytes + backup_fsinfo_sector * bps;
                prepare_sector_patch(
                    &mut device,
                    backup_fsinfo_offset,
                    512,
                    |sector| {
                        if fs::fat::parse_fsinfo(sector).is_some() {
                            fs::fat::update_fsinfo_after_shrink(
                                sector,
                                removed_clusters,
                                new_cluster_count + 1,
                            )?;
                        }
                        Ok(())
                    },
                    &mut originals,
                    &mut patches,
                )?;
            }
        }
    }

    {
        let mut session = WriteSession::begin(&mut device, Some(journal_path.clone()))?;
        for (offset, buffer) in &patches {
            session.write_at(*offset, buffer)?;
        }
        session.commit()?;
    }

    let shrink_bytes = i64::try_from(old_size_bytes - new_size_bytes)
        .map_err(|_| Error::Operation("el tamaño de la partición es demasiado grande".into()))?;
    let windows_partition_number = device.resolve_partition_number(partition_offset_bytes)
        .map_err(|err| {
            Error::Operation(format!(
                "no se pudo resolver el número de partición de Windows para la partición {partition_number}: {err}"
            ))
        })?;
    if let Err(err) = device.grow_partition(windows_partition_number, -shrink_bytes) {
        // Compensate: restore the original filesystem metadata.
        let restore_result = (|| -> Result<()> {
            let mut session = WriteSession::begin(&mut device, Some(journal_path.clone()))?;
            for (offset, buffer) in &originals {
                session.write_at(*offset, buffer)?;
            }
            session.commit()?;
            Ok(())
        })();
        return match restore_result {
            Ok(()) => Err(Error::Operation(format!(
                "{err}; se restauraron los metadatos del sistema de archivos y la partición no cambió"
            ))),
            Err(restore_err) => Err(Error::Operation(format!(
                "{err}; además falló la restauración de los metadatos del sistema de archivos: {restore_err}"
            ))),
        };
    }

    Ok(())
}
struct ExfatBitmap {
    first_cluster: u32,
    data_length: u64,
    entry_offset: u64,
}

fn exfat_cluster_abs_offset(
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    cluster: u32,
) -> Result<u64> {
    if cluster < 2 || cluster > boot.cluster_count + 1 {
        return Err(Error::InvalidTable(format!(
            "exFAT cluster {cluster} is outside the cluster heap"
        )));
    }
    let bps = boot.bytes_per_sector() as u64;
    let relative_sector = boot.cluster_heap_offset as u64
        + (cluster - 2) as u64 * boot.sectors_per_cluster() as u64;
    partition_offset_bytes
        .checked_add(relative_sector.checked_mul(bps).ok_or_else(|| {
            Error::Operation("exFAT cluster offset overflow".into())
        })?)
        .ok_or_else(|| Error::Operation("exFAT cluster offset overflow".into()))
}

fn exfat_fat_next(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    cluster: u32,
) -> Result<Option<u32>> {
    let bps = boot.bytes_per_sector() as u64;
    let fat_start = partition_offset_bytes + boot.fat_offset as u64 * bps;
    let entry_offset = fat_start + cluster as u64 * 4;
    let bytes = read_device_bytes(device, entry_offset, 4)?;
    let value = u32::from_le_bytes(bytes.try_into().unwrap());
    if value == 0xFFFF_FFFF {
        Ok(None)
    } else if (2..=boot.cluster_count + 1).contains(&value) {
        Ok(Some(value))
    } else {
        Err(Error::InvalidTable(format!(
            "invalid exFAT FAT entry for cluster {cluster}: {value:#010x}"
        )))
    }
}

fn exfat_read_cluster(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    cluster: u32,
) -> Result<Vec<u8>> {
    let offset = exfat_cluster_abs_offset(partition_offset_bytes, boot, cluster)?;
    let len = usize::try_from(boot.cluster_size_bytes())
        .map_err(|_| Error::Operation("exFAT cluster is too large".into()))?;
    read_device_bytes(device, offset, len)
}

fn find_exfat_primary_bitmap(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
) -> Result<ExfatBitmap> {
    let mut cluster = boot.root_cluster;
    let mut visited = 0u32;
    loop {
        let cluster_offset = exfat_cluster_abs_offset(partition_offset_bytes, boot, cluster)?;
        let data = exfat_read_cluster(device, partition_offset_bytes, boot, cluster)?;
        for (index, entry) in data.as_chunks::<32>().0.iter().enumerate() {
            if entry[0] == 0x00 {
                break;
            }
            if entry[0] == 0x81 && (entry[1] & 1) == 0 {
                let first_cluster = u32::from_le_bytes(entry[20..24].try_into().unwrap());
                let data_length = u64::from_le_bytes(entry[24..32].try_into().unwrap());
                if first_cluster < 2 || first_cluster > boot.cluster_count + 1 {
                    return Err(Error::InvalidTable(
                        "exFAT allocation bitmap starts outside the cluster heap".into(),
                    ));
                }
                if data_length == 0 {
                    return Err(Error::InvalidTable(
                        "exFAT allocation bitmap is empty".into(),
                    ));
                }
                return Ok(ExfatBitmap {
                    first_cluster,
                    data_length,
                    entry_offset: cluster_offset + index as u64 * 32,
                });
            }
        }
        visited += 1;
        if visited > boot.cluster_count {
            return Err(Error::InvalidTable(
                "exFAT root directory cluster chain loops".into(),
            ));
        }
        match exfat_fat_next(device, partition_offset_bytes, boot, cluster)? {
            Some(next) => cluster = next,
            None => break,
        }
    }
    Err(Error::InvalidTable(
        "exFAT primary allocation bitmap entry not found in the root directory".into(),
    ))
}

fn check_exfat_trailing_clusters_free(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    bitmap: &ExfatBitmap,
    new_cluster_count: u32,
    old_cluster_count: u32,
) -> Result<()> {
    if new_cluster_count >= old_cluster_count {
        return Ok(());
    }
    // Bit index i in the allocation bitmap represents cluster i + 2.
    let bit_start = new_cluster_count as u64;
    let bit_end = old_cluster_count as u64; // exclusive
    let byte_start = bit_start / 8;
    let byte_end = bit_end.div_ceil(8);
    if byte_end > bitmap.data_length {
        return Err(Error::InvalidTable(
            "exFAT allocation bitmap is smaller than the cluster count".into(),
        ));
    }

    let mut stream_offset = 0u64;
    let mut cluster = bitmap.first_cluster;
    let mut visited = 0u32;
    let mut covered_until = 0u64;
    while stream_offset < byte_end {
        let data = exfat_read_cluster(device, partition_offset_bytes, boot, cluster)?;
        let cluster_end = stream_offset + data.len() as u64;
        let range_start = byte_start.max(stream_offset);
        let range_end = byte_end.min(cluster_end);
        if range_start < range_end {
            for global_byte in range_start..range_end {
                let value = data[(global_byte - stream_offset) as usize];
                if value == 0 {
                    continue;
                }
                for bit in 0..8u64 {
                    if (value >> bit) & 1 == 0 {
                        continue;
                    }
                    let bit_index = global_byte * 8 + bit;
                    if (bit_start..bit_end).contains(&bit_index) {
                        let cluster_number = bit_index + 2;
                        return Err(Error::Operation(format!(
                            "no se puede reducir el volumen exFAT: el cluster {cluster_number} al final está asignado; mové o eliminá los datos antes de reducir"
                        )));
                    }
                }
            }
        }
        covered_until = cluster_end;
        if cluster_end >= byte_end {
            break;
        }
        stream_offset = cluster_end;
        visited += 1;
        if visited > boot.cluster_count {
            return Err(Error::InvalidTable(
                "exFAT allocation bitmap cluster chain loops".into(),
            ));
        }
        match exfat_fat_next(device, partition_offset_bytes, boot, cluster)? {
            Some(next) => cluster = next,
            None => break,
        }
    }
    if covered_until < byte_end {
        return Err(Error::InvalidTable(
            "exFAT allocation bitmap is truncated".into(),
        ));
    }
    Ok(())
}

fn resize_exfat_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
) -> Result<()> {
    let boot = fs::exfat::parse_boot_sector(boot_sector)?;
    if new_size_bytes == old_size_bytes {
        return Ok(());
    }
    if new_size_bytes > old_size_bytes {
        return grow_exfat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            &boot,
        );
    }
    let bps = boot.bytes_per_sector() as u64;
    if !new_size_bytes.is_multiple_of(bps) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bps} bytes"
        )));
    }
    let new_total_sectors = new_size_bytes / bps;
    if new_total_sectors >= boot.volume_length {
        return Err(Error::Operation(
            "el tamaño nuevo debe ser menor que el volumen actual".into(),
        ));
    }
    let new_cluster_count = boot
        .cluster_count_for_volume_length(new_total_sectors)
        .ok_or_else(|| {
            Error::Operation(
                "el tamaño nuevo es demasiado pequeño para el sistema de archivos exFAT".into(),
            )
        })?;
    if new_cluster_count > boot.cluster_count {
        return Err(Error::Operation(
            "el tamaño nuevo requiere más clusters que el volumen actual".into(),
        ));
    }
    if boot.root_cluster > new_cluster_count + 1 {
        return Err(Error::Operation(
            "el directorio raíz exFAT quedaría fuera del volumen reducido".into(),
        ));
    }

    if new_cluster_count < boot.cluster_count
        && let Some(volume) = volumes_on_disk(disk_index)?
            .into_iter()
            .find(|volume| volume.starting_offset == partition_offset_bytes as i64)
    {
        fs::relocate::relocate_volume_tail(&volume.path, new_cluster_count as u64, true)?;
    }
    let bitmap = {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        let bitmap = find_exfat_primary_bitmap(&mut reader, partition_offset_bytes, &boot)?;
        check_exfat_trailing_clusters_free(
            &mut reader,
            partition_offset_bytes,
            &boot,
            &bitmap,
            new_cluster_count,
            boot.cluster_count,
        )?;
        bitmap
    };
    let new_bitmap_bytes = (new_cluster_count as u64).div_ceil(8);
    if new_bitmap_bytes > bitmap.data_length {
        return Err(Error::InvalidTable(
            "exFAT allocation bitmap is smaller than required".into(),
        ));
    }

    let mut device = PhysicalDiskDevice::open(disk_index)?;
    let journal_path = default_journal_path(disk_index);
    recover_journal(&mut device, &journal_path)?;
    let mut originals: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();

    let region_len = 24 * bps as usize;
    prepare_sector_patch(
        &mut device,
        partition_offset_bytes,
        region_len,
        |region| {
            let bps_usize = bps as usize;
            let (primary_region, backup_region) = region.split_at_mut(12 * bps_usize);
            fs::exfat::verify_boot_region_checksum(primary_region, bps_usize)?;
            fs::exfat::verify_boot_region_checksum(backup_region, bps_usize)?;
            let primary = fs::exfat::parse_boot_sector(&primary_region[..512])?;
            let backup = fs::exfat::parse_boot_sector(&backup_region[..512]).map_err(|err| {
                Error::Operation(format!("sector de arranque de respaldo exFAT inválido: {err}"))
            })?;
            if !fs::exfat::same_volume(&primary, &backup) {
                return Err(Error::Operation(
                    "el sector de arranque de respaldo exFAT no coincide con el primario"
                        .into(),
                ));
            }
            if primary.volume_length != boot.volume_length
                || primary.cluster_count != boot.cluster_count
            {
                return Err(Error::Operation(
                    "el volumen exFAT cambió mientras se preparaba la operación".into(),
                ));
            }
            fs::exfat::set_volume_length(&mut primary_region[..512], new_total_sectors)?;
            fs::exfat::set_cluster_count(&mut primary_region[..512], new_cluster_count)?;
            fs::exfat::set_volume_length(&mut backup_region[..512], new_total_sectors)?;
            fs::exfat::set_cluster_count(&mut backup_region[..512], new_cluster_count)?;
            fs::exfat::write_boot_region_checksum(primary_region, bps_usize)?;
            fs::exfat::write_boot_region_checksum(backup_region, bps_usize)?;
            Ok(())
        },
        &mut originals,
        &mut patches,
    )?;

    if new_bitmap_bytes != bitmap.data_length {
        prepare_sector_patch(
            &mut device,
            bitmap.entry_offset + 24,
            8,
            |buffer| {
                buffer.copy_from_slice(&new_bitmap_bytes.to_le_bytes());
                Ok(())
            },
            &mut originals,
            &mut patches,
        )?;
    }

    {
        let mut session = WriteSession::begin(&mut device, Some(journal_path.clone()))?;
        for (offset, buffer) in &patches {
            session.write_at(*offset, buffer)?;
        }
        session.commit()?;
    }

    let shrink_bytes = i64::try_from(old_size_bytes - new_size_bytes)
        .map_err(|_| Error::Operation("el tamaño de la partición es demasiado grande".into()))?;
    let windows_partition_number = device.resolve_partition_number(partition_offset_bytes)
        .map_err(|err| {
            Error::Operation(format!(
                "no se pudo resolver el número de partición de Windows para la partición {partition_number}: {err}"
            ))
        })?;
    if let Err(err) = device.grow_partition(windows_partition_number, -shrink_bytes) {
        let restore_result = (|| -> Result<()> {
            let mut session = WriteSession::begin(&mut device, Some(journal_path.clone()))?;
            for (offset, buffer) in &originals {
                session.write_at(*offset, buffer)?;
            }
            session.commit()?;
            Ok(())
        })();
        return match restore_result {
            Ok(()) => Err(Error::Operation(format!(
                "{err}; se restauraron los metadatos del sistema de archivos y la partición no cambió"
            ))),
            Err(restore_err) => Err(Error::Operation(format!(
                "{err}; además falló la restauración de los metadatos del sistema de archivos: {restore_err}"
            ))),
        };
    }

    Ok(())
}
fn grow_fat_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot: &fs::fat::FatBootSector,
) -> Result<()> {
    let label = fat_type_label(boot.fat_type);
    let bps = boot.bytes_per_sector as u64;
    if !new_size_bytes.is_multiple_of(bps) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bps} bytes"
        )));
    }
    let old_total_sectors = boot.total_sectors();
    let new_total_sectors = new_size_bytes / bps;
    if new_total_sectors <= old_total_sectors {
        return Err(Error::Operation(
            "el tamaño nuevo debe ser mayor que el volumen actual".into(),
        ));
    }
    let old_cluster_count = boot
        .cluster_count()
        .ok_or_else(|| Error::Operation("el volumen FAT no tiene clusters válidos".into()))?;
    let old_fat_size = boot.fat_size_sectors() as u64;
    let reserved = boot.reserved_sectors as u64;
    let num_fats = boot.num_fats as u64;
    let root_dir_sectors = boot.root_dir_sectors() as u64;
    let sectors_per_cluster = boot.sectors_per_cluster as u64;
    if num_fats == 0 || sectors_per_cluster == 0 {
        return Err(Error::InvalidTable(
            "parámetros FAT inválidos (FATs o sectores por cluster en cero)".into(),
        ));
    }

    // Solve for the FAT size and resulting cluster count. Growing beyond the
    // current FAT capacity increases each FAT, which shifts the data region
    // forward by delta sectors and slightly reduces the cluster count.
    let mut new_fat_size = old_fat_size;
    for _ in 0..16 {
        let data_start = reserved + num_fats * new_fat_size + root_dir_sectors;
        if new_total_sectors <= data_start {
            return Err(Error::Operation(
                "el tamaño nuevo es demasiado pequeño para el sistema de archivos FAT".into(),
            ));
        }
        let clusters = (new_total_sectors - data_start) / sectors_per_cluster;
        let clusters = u32::try_from(clusters)
            .map_err(|_| Error::Operation("demasiados clusters para FAT".into()))?;
        let required = fat_required_size_sectors(boot, clusters)?;
        if required <= new_fat_size {
            break;
        }
        new_fat_size = required;
    }
    let final_data_start = reserved + num_fats * new_fat_size + root_dir_sectors;
    if new_total_sectors <= final_data_start {
        return Err(Error::Operation(
            "el tamaño nuevo es demasiado pequeño para el sistema de archivos FAT".into(),
        ));
    }
    let new_cluster_count = u32::try_from(
        (new_total_sectors - final_data_start) / sectors_per_cluster,
    )
    .map_err(|_| Error::Operation("demasiados clusters para FAT".into()))?;
    if fat_required_size_sectors(boot, new_cluster_count)? > new_fat_size {
        return Err(Error::Operation(
            "no se pudo calcular un tamaño de tabla FAT suficiente".into(),
        ));
    }
    if new_cluster_count < old_cluster_count {
        return Err(Error::Operation(
            "no hay espacio suficiente para extender la tabla FAT y conservar los clusters actuales".into(),
        ));
    }
    if !boot.matches_fat_type(new_cluster_count) {
        return Err(Error::Unsupported(format!(
            "el nuevo tamaño cambia el tipo de FAT ({} → {} clusters); convertir entre FAT12/16/32 no está soportado",
            label, new_cluster_count
        )));
    }
    let needs_extension = new_fat_size > old_fat_size;
    let added_clusters = new_cluster_count - old_cluster_count;
    if needs_extension || added_clusters > 0 {
        let first_new = old_cluster_count as u64 + 2;
        let last_new = if needs_extension {
            let old_capacity_last = boot.fat_capacity_entries().saturating_sub(1);
            (new_cluster_count as u64 + 1).min(old_capacity_last)
        } else {
            new_cluster_count as u64 + 1
        };
        if first_new <= last_new {
            let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
            check_fat_clusters_free(
                &mut reader,
                partition_offset_bytes,
                boot,
                first_new as u32,
                last_new as u32,
            )?;
        }
    }

    let grow_bytes = i64::try_from(new_size_bytes - old_size_bytes)
        .map_err(|_| Error::Operation("el tamaño de la partición es demasiado grande".into()))?;
    grow_partition_live(
        disk_index,
        partition_number,
        partition_offset_bytes,
        grow_bytes,
    )?;

    let metadata_result = (|| -> Result<()> {
        let mut device = PhysicalDiskDevice::open(disk_index)?;
        let journal_path = default_journal_path(disk_index);
        recover_journal(&mut device, &journal_path)?;
        if needs_extension {
            return extend_fat_tables_and_shift_data(
                &mut device,
                &journal_path,
                partition_offset_bytes,
                boot,
                old_cluster_count,
                old_fat_size,
                new_fat_size,
                new_total_sectors,
                added_clusters,
            );
        }
        let mut originals: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();

        prepare_sector_patch(
            &mut device,
            partition_offset_bytes,
            512,
            |sector| fs::fat::set_total_sectors(sector, new_total_sectors),
            &mut originals,
            &mut patches,
        )?;

        if boot.fat_type == fs::fat::FatType::Fat32 {
            if let Some(backup_sector) = boot.backup_boot_sector_sector() {
                let backup_offset = partition_offset_bytes + backup_sector * bps;
                prepare_sector_patch(
                    &mut device,
                    backup_offset,
                    512,
                    |sector| {
                        let backup = fs::fat::parse_boot_sector(sector).map_err(|err| {
                            Error::Operation(format!(
                                "sector de arranque de respaldo FAT32 inválido: {err}"
                            ))
                        })?;
                        if !fs::fat::same_volume(boot, &backup) {
                            return Err(Error::Operation(
                                "el sector de arranque de respaldo FAT32 no coincide con el primario"
                                    .into(),
                            ));
                        }
                        fs::fat::set_total_sectors(sector, new_total_sectors)
                    },
                    &mut originals,
                    &mut patches,
                )?;
            }
            let fsinfo_sector = boot.fsinfo_sector;
            if fsinfo_sector != 0 && fsinfo_sector != 0xFFFF {
                let offset = partition_offset_bytes + fsinfo_sector as u64 * bps;
                prepare_sector_patch(
                    &mut device,
                    offset,
                    512,
                    |sector| {
                        if fs::fat::parse_fsinfo(sector).is_none() {
                            return Err(Error::InvalidTable(
                                "sector FSInfo FAT32 inválido".into(),
                            ));
                        }
                        fs::fat::update_fsinfo_after_grow(sector, added_clusters)
                    },
                    &mut originals,
                    &mut patches,
                )?;
            }
            if let Some(backup_sector) = boot.backup_boot_sector_sector() {
                let backup_fsinfo_sector = backup_sector + 1;
                if backup_fsinfo_sector < boot.reserved_sectors as u64
                    && backup_fsinfo_sector != fsinfo_sector as u64
                {
                    let offset = partition_offset_bytes + backup_fsinfo_sector * bps;
                    prepare_sector_patch(
                        &mut device,
                        offset,
                        512,
                        |sector| {
                            if fs::fat::parse_fsinfo(sector).is_some() {
                                fs::fat::update_fsinfo_after_grow(sector, added_clusters)?;
                            }
                            Ok(())
                        },
                        &mut originals,
                        &mut patches,
                    )?;
                }
            }
        }

        let mut session = WriteSession::begin(&mut device, Some(journal_path))?;
        for (offset, buffer) in &patches {
            session.write_at(*offset, buffer)?;
        }
        session.commit()?;
        Ok(())
    })();

    if let Err(err) = metadata_result {
        let rollback = grow_partition_live(
            disk_index,
            partition_number,
            partition_offset_bytes,
            -grow_bytes,
        );
        return match rollback {
            Ok(()) => Err(Error::Operation(format!(
                "{err}; se restauró el tamaño original de la partición"
            ))),
            Err(rollback_err) => Err(Error::Operation(format!(
                "{err}; además falló restaurar el tamaño de la partición: {rollback_err}"
            ))),
        };
    }
    Ok(())
}

fn fat_required_size_sectors(
    boot: &fs::fat::FatBootSector,
    cluster_count: u32,
) -> Result<u64> {
    let entries = cluster_count as u64 + 2;
    let bytes = match boot.fat_type {
        fs::fat::FatType::Fat12 => entries
            .checked_mul(3)
            .and_then(|value| value.checked_add(1))
            .map(|value| value / 2)
            .ok_or_else(|| Error::Operation("tamaño de FAT12 desbordado".into()))?,
        fs::fat::FatType::Fat16 => entries
            .checked_mul(2)
            .ok_or_else(|| Error::Operation("tamaño de FAT16 desbordado".into()))?,
        fs::fat::FatType::Fat32 => entries
            .checked_mul(4)
            .ok_or_else(|| Error::Operation("tamaño de FAT32 desbordado".into()))?,
    };
    let sectors = bytes
        .div_ceil(boot.bytes_per_sector as u64)
        .max(1);
    match boot.fat_type {
        fs::fat::FatType::Fat12 | fs::fat::FatType::Fat16 => {
            if sectors > u16::MAX as u64 {
                return Err(Error::Unsupported(
                    "la tabla FAT12/16 requerida supera el campo de 16 bits del BPB".into(),
                ));
            }
        }
        fs::fat::FatType::Fat32 => {
            if sectors > u32::MAX as u64 {
                return Err(Error::Unsupported(
                    "la tabla FAT32 requerida supera el campo de 32 bits del BPB".into(),
                ));
            }
        }
    }
    Ok(sectors)
}

fn patch_journal_sector(
    session: &mut WriteSession<'_>,
    abs_offset: u64,
    transform: impl FnOnce(&mut [u8]) -> Result<()>,
) -> Result<()> {
    let dss = session.sector_size() as u64;
    let aligned_start = abs_offset / dss * dss;
    let within = (abs_offset - aligned_start) as usize;
    let total = (within + 512).div_ceil(dss as usize) * dss as usize;
    let mut buffer = vec![0u8; total];
    session.read_at(aligned_start, &mut buffer)?;
    transform(&mut buffer[within..within + 512])?;
    session.write_at(aligned_start, &buffer)
}

#[allow(clippy::too_many_arguments)]
fn extend_fat_tables_and_shift_data(
    device: &mut PhysicalDiskDevice,
    journal_path: &std::path::Path,
    partition_offset_bytes: u64,
    boot: &fs::fat::FatBootSector,
    old_cluster_count: u32,
    old_fat_size: u64,
    new_fat_size: u64,
    new_total_sectors: u64,
    added_clusters: u32,
) -> Result<()> {
    let bps = boot.bytes_per_sector as u64;
    let dss = device.sector_size() as u64;
    let sector_count = boot.sectors_per_cluster as u64;
    let old_data_start = boot.data_start_sector();
    let new_data_start = boot.reserved_sectors as u64
        + boot.num_fats as u64 * new_fat_size
        + boot.root_dir_sectors() as u64;
    let old_data_offset = partition_offset_bytes
        .checked_add(
            old_data_start
                .checked_mul(bps)
                .ok_or_else(|| Error::Operation("offset de datos FAT desbordado".into()))?,
        )
        .ok_or_else(|| Error::Operation("offset de datos FAT desbordado".into()))?;
    let new_data_offset = partition_offset_bytes
        .checked_add(
            new_data_start
                .checked_mul(bps)
                .ok_or_else(|| Error::Operation("offset de datos FAT desbordado".into()))?,
        )
        .ok_or_else(|| Error::Operation("offset de datos FAT desbordado".into()))?;
    let copy_bytes = (old_cluster_count as u64)
        .checked_mul(sector_count)
        .and_then(|sectors| sectors.checked_mul(bps))
        .ok_or_else(|| Error::Operation("tamaño de la región de datos FAT desbordado".into()))?;
    let new_fat_bytes = new_fat_size
        .checked_mul(bps)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or_else(|| Error::Unsupported("tabla FAT demasiado grande".into()))?;
    if !old_data_offset.is_multiple_of(dss)
        || !new_data_offset.is_multiple_of(dss)
        || !copy_bytes.is_multiple_of(dss)
        || !(new_fat_bytes as u64).is_multiple_of(dss)
    {
        return Err(Error::Unsupported(
            "extender la FAT requiere offsets y tamaños alineados al sector físico del dispositivo"
                .into(),
        ));
    }
    for copy in 0..boot.num_fats as u64 {
        let offset = partition_offset_bytes
            + (boot.reserved_sectors as u64 + copy * new_fat_size) * bps;
        if !offset.is_multiple_of(dss) {
            return Err(Error::Unsupported(
                "extender la FAT requiere copias FAT alineadas al sector físico del dispositivo"
                    .into(),
            ));
        }
    }

    if boot.fat_type == fs::fat::FatType::Fat32 {
        if let Some(backup_sector) = boot.backup_boot_sector_sector() {
            let offset = partition_offset_bytes + backup_sector * bps;
            let sector = read_device_bytes(device, offset, 512)?;
            let backup = fs::fat::parse_boot_sector(&sector).map_err(|err| {
                Error::Operation(format!(
                    "sector de arranque de respaldo FAT32 inválido: {err}"
                ))
            })?;
            if !fs::fat::same_volume(boot, &backup) {
                return Err(Error::Operation(
                    "el sector de arranque de respaldo FAT32 no coincide con el primario"
                        .into(),
                ));
            }
        }
        if boot.fsinfo_sector != 0 && boot.fsinfo_sector != 0xFFFF {
            let offset = partition_offset_bytes + boot.fsinfo_sector as u64 * bps;
            let sector = read_device_bytes(device, offset, 512)?;
            if fs::fat::parse_fsinfo(&sector).is_none() {
                return Err(Error::InvalidTable(
                    "sector FSInfo FAT32 inválido".into(),
                ));
            }
        }
    }

    let old_fat_bytes = read_device_bytes(
        device,
        partition_offset_bytes + boot.reserved_sectors as u64 * bps,
        usize::try_from(old_fat_size * bps)
            .map_err(|_| Error::Unsupported("tabla FAT demasiado grande".into()))?,
    )?;
    let mut fat_content = vec![0u8; new_fat_bytes];
    if old_fat_bytes.len() > fat_content.len() {
        return Err(Error::InvalidTable(
            "la nueva tabla FAT sería más pequeña que la actual".into(),
        ));
    }
    fat_content[..old_fat_bytes.len()].copy_from_slice(&old_fat_bytes);

    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    let chunk_size = ((4 * 1024 * 1024) / dss).max(1) * dss;
    let mut remaining = copy_bytes;
    while remaining > 0 {
        let chunk = remaining.min(chunk_size);
        let offset_in_data = remaining - chunk;
        let mut buffer = vec![0u8; chunk as usize];
        session.read_at(old_data_offset + offset_in_data, &mut buffer)?;
        session.write_at(new_data_offset + offset_in_data, &buffer)?;
        remaining = offset_in_data;
    }
    for copy in 0..boot.num_fats as u64 {
        let offset = partition_offset_bytes
            + (boot.reserved_sectors as u64 + copy * new_fat_size) * bps;
        session.write_at(offset, &fat_content)?;
    }
    let new_fat_size_u32 = u32::try_from(new_fat_size)
        .map_err(|_| Error::Unsupported("tabla FAT fuera de rango".into()))?;

    if boot.fat_type == fs::fat::FatType::Fat32 {
        if let Some(backup_sector) = boot.backup_boot_sector_sector() {
            let offset = partition_offset_bytes + backup_sector * bps;
            patch_journal_sector(&mut session, offset, |sector| {
                let backup = fs::fat::parse_boot_sector(sector).map_err(|err| {
                    Error::Operation(format!(
                        "sector de arranque de respaldo FAT32 inválido: {err}"
                    ))
                })?;
                if !fs::fat::same_volume(boot, &backup) {
                    return Err(Error::Operation(
                        "el sector de arranque de respaldo FAT32 no coincide con el primario"
                            .into(),
                    ));
                }
                fs::fat::set_total_sectors(sector, new_total_sectors)?;
                fs::fat::set_fat_size(sector, new_fat_size_u32)
            })?;
        }
        let fsinfo_sector = boot.fsinfo_sector;
        if fsinfo_sector != 0 && fsinfo_sector != 0xFFFF {
            let offset = partition_offset_bytes + fsinfo_sector as u64 * bps;
            patch_journal_sector(&mut session, offset, |sector| {
                if fs::fat::parse_fsinfo(sector).is_none() {
                    return Err(Error::InvalidTable(
                        "sector FSInfo FAT32 inválido".into(),
                    ));
                }
                fs::fat::update_fsinfo_after_grow(sector, added_clusters)
            })?;
        }
        if let Some(backup_sector) = boot.backup_boot_sector_sector() {
            let backup_fsinfo_sector = backup_sector + 1;
            if backup_fsinfo_sector < boot.reserved_sectors as u64
                && backup_fsinfo_sector != fsinfo_sector as u64
            {
                let offset = partition_offset_bytes + backup_fsinfo_sector * bps;
                patch_journal_sector(&mut session, offset, |sector| {
                    if fs::fat::parse_fsinfo(sector).is_some() {
                        fs::fat::update_fsinfo_after_grow(sector, added_clusters)?;
                    }
                    Ok(())
                })?;
            }
        }
    }

    patch_journal_sector(&mut session, partition_offset_bytes, |sector| {
        let primary = fs::fat::parse_boot_sector(sector)?;
        if primary.volume_id != boot.volume_id
            || primary.total_sectors() != boot.total_sectors()
        {
            return Err(Error::Operation(
                "el sector de arranque FAT cambió mientras se preparaba la operación".into(),
            ));
        }
        fs::fat::set_total_sectors(sector, new_total_sectors)?;
        fs::fat::set_fat_size(sector, new_fat_size_u32)
    })?;
    session.commit()
}

fn check_exfat_fat_clusters_free(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    first_cluster: u32,
    last_cluster: u32,
) -> Result<()> {
    if first_cluster > last_cluster {
        return Ok(());
    }
    let bps = boot.bytes_per_sector() as u64;
    let fat_capacity_bytes = boot.fat_length as u64 * bps;
    let start_byte = first_cluster as u64 * 4;
    let end_byte = (last_cluster as u64 + 1) * 4;
    if end_byte > fat_capacity_bytes {
        return Err(Error::Unsupported(
            "la FAT exFAT no tiene capacidad para los nuevos clusters".into(),
        ));
    }
    let fat_start = partition_offset_bytes + boot.fat_offset as u64 * bps;
    let chunk_limit = 1024 * 1024u64;
    let mut position = start_byte;
    while position < end_byte {
        let chunk_len = (end_byte - position).min(chunk_limit) as usize;
        let bytes = read_device_bytes(device, fat_start + position, chunk_len)?;
        for (offset, entry) in bytes.as_chunks::<4>().0.iter().enumerate() {
            let value = u32::from_le_bytes(*entry);
            if value != 0 {
                let cluster = first_cluster as u64
                    + (position - start_byte) / 4
                    + offset as u64;
                return Err(Error::Operation(format!(
                    "la entrada FAT del cluster {cluster} no está libre; no se puede ampliar el volumen"
                )));
            }
        }
        position += chunk_len as u64;
    }
    Ok(())
}

fn exfat_bitmap_capacity_bytes(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    bitmap: &ExfatBitmap,
) -> Result<u64> {
    let mut cluster = bitmap.first_cluster;
    let mut cluster_count = 0u64;
    let mut visited = 0u32;
    loop {
        cluster_count += 1;
        visited += 1;
        if visited > boot.cluster_count {
            return Err(Error::InvalidTable(
                "exFAT allocation bitmap cluster chain loops".into(),
            ));
        }
        match exfat_fat_next(device, partition_offset_bytes, boot, cluster)? {
            Some(next) => cluster = next,
            None => break,
        }
    }
    cluster_count
        .checked_mul(boot.cluster_size_bytes())
        .ok_or_else(|| Error::Operation("exFAT bitmap capacity overflow".into()))
}

#[allow(clippy::too_many_arguments)]
fn prepare_exfat_bitmap_clear_patches(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    bitmap: &ExfatBitmap,
    old_cluster_count: u32,
    new_cluster_count: u32,
    originals: &mut Vec<(u64, Vec<u8>)>,
    patches: &mut Vec<(u64, Vec<u8>)>,
) -> Result<()> {
    let new_bitmap_bytes = (new_cluster_count as u64).div_ceil(8);
    let start_byte = old_cluster_count as u64 / 8;
    let end_byte = new_bitmap_bytes;
    if start_byte >= end_byte {
        return Ok(());
    }

    let old_mod = old_cluster_count as u64 % 8;
    let old_last_byte = old_cluster_count as u64 / 8;
    let mut stream_offset = 0u64;
    let mut covered_until = 0u64;
    let mut cluster = bitmap.first_cluster;
    let mut visited = 0u32;
    while stream_offset < end_byte {
        let cluster_offset = exfat_cluster_abs_offset(partition_offset_bytes, boot, cluster)?;
        let data = exfat_read_cluster(device, partition_offset_bytes, boot, cluster)?;
        let cluster_end = stream_offset + data.len() as u64;
        let overlap_start = start_byte.max(stream_offset);
        let overlap_end = end_byte.min(cluster_end);
        if overlap_start < overlap_end {
            let local_start = (overlap_start - stream_offset) as usize;
            let len = (overlap_end - overlap_start) as usize;
            let global_byte_start = overlap_start;
            prepare_sector_patch(
                device,
                cluster_offset + local_start as u64,
                len,
                |buffer| {
                    for (i, byte) in buffer.iter_mut().enumerate() {
                        let global_byte = global_byte_start + i as u64;
                        let keep = if old_mod != 0 && global_byte == old_last_byte {
                            (1u8 << old_mod) - 1
                        } else {
                            0
                        };
                        *byte &= keep;
                    }
                    Ok(())
                },
                originals,
                patches,
            )?;
        }
        covered_until = cluster_end;
        if cluster_end >= end_byte {
            break;
        }
        stream_offset = cluster_end;
        visited += 1;
        if visited > boot.cluster_count {
            return Err(Error::InvalidTable(
                "exFAT allocation bitmap cluster chain loops".into(),
            ));
        }
        match exfat_fat_next(device, partition_offset_bytes, boot, cluster)? {
            Some(next) => cluster = next,
            None => break,
        }
    }
    if covered_until < end_byte {
        return Err(Error::InvalidTable(
            "exFAT allocation bitmap is truncated".into(),
        ));
    }
    Ok(())
}

fn grow_exfat_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
) -> Result<()> {
    let bps = boot.bytes_per_sector() as u64;
    if !new_size_bytes.is_multiple_of(bps) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bps} bytes"
        )));
    }
    let new_total_sectors = new_size_bytes / bps;
    if new_total_sectors <= boot.volume_length {
        return Err(Error::Operation(
            "el tamaño nuevo debe ser mayor que el volumen actual".into(),
        ));
    }
    let new_cluster_count = boot
        .cluster_count_for_volume_length(new_total_sectors)
        .ok_or_else(|| Error::Operation("tamaño de volumen exFAT inválido".into()))?;
    if new_cluster_count < boot.cluster_count {
        return Err(Error::Operation(
            "el tamaño nuevo reduciría la cantidad de clusters".into(),
        ));
    }
    let fat_capacity_entries = boot.fat_length as u64 * bps / 4;
    if new_cluster_count as u64 + 2 > fat_capacity_entries {
        return Err(Error::Unsupported(format!(
            "la FAT exFAT existente no tiene capacidad para {} clusters (capacidad {}); ampliar más allá de ese límite requiere extender la FAT y no está soportado",
            new_cluster_count,
            fat_capacity_entries.saturating_sub(2)
        )));
    }
    let new_bitmap_bytes = (new_cluster_count as u64).div_ceil(8);

    let bitmap = {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        let bitmap = find_exfat_primary_bitmap(&mut reader, partition_offset_bytes, boot)?;
        let capacity_bytes =
            exfat_bitmap_capacity_bytes(&mut reader, partition_offset_bytes, boot, &bitmap)?;
        if new_bitmap_bytes > capacity_bytes {
            return Err(Error::Unsupported(
                "la allocation bitmap existente no tiene espacio para más clusters; ampliar más allá de ese límite requiere extender la allocation bitmap y no está soportado"
                    .into(),
            ));
        }
        if new_cluster_count > boot.cluster_count {
            check_exfat_fat_clusters_free(
                &mut reader,
                partition_offset_bytes,
                boot,
                boot.cluster_count + 2,
                new_cluster_count + 1,
            )?;
        }
        bitmap
    };

    let grow_bytes = i64::try_from(new_size_bytes - old_size_bytes)
        .map_err(|_| Error::Operation("el tamaño de la partición es demasiado grande".into()))?;
    grow_partition_live(
        disk_index,
        partition_number,
        partition_offset_bytes,
        grow_bytes,
    )?;

    let metadata_result = (|| -> Result<()> {
        let mut device = PhysicalDiskDevice::open(disk_index)?;
        let journal_path = default_journal_path(disk_index);
        recover_journal(&mut device, &journal_path)?;
        let mut originals: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();

        let region_len = 24 * bps as usize;
        prepare_sector_patch(
            &mut device,
            partition_offset_bytes,
            region_len,
            |region| {
                let bps_usize = bps as usize;
                let (primary_region, backup_region) = region.split_at_mut(12 * bps_usize);
                fs::exfat::verify_boot_region_checksum(primary_region, bps_usize)?;
                fs::exfat::verify_boot_region_checksum(backup_region, bps_usize)?;
                let primary = fs::exfat::parse_boot_sector(&primary_region[..512])?;
                let backup =
                    fs::exfat::parse_boot_sector(&backup_region[..512]).map_err(|err| {
                        Error::Operation(format!(
                            "sector de arranque de respaldo exFAT inválido: {err}"
                        ))
                    })?;
                if !fs::exfat::same_volume(&primary, &backup) {
                    return Err(Error::Operation(
                        "el sector de arranque de respaldo exFAT no coincide con el primario"
                            .into(),
                    ));
                }
                if primary.volume_length != boot.volume_length
                    || primary.cluster_count != boot.cluster_count
                {
                    return Err(Error::Operation(
                        "el volumen exFAT cambió mientras se preparaba la operación".into(),
                    ));
                }
                fs::exfat::set_volume_length(&mut primary_region[..512], new_total_sectors)?;
                fs::exfat::set_cluster_count(&mut primary_region[..512], new_cluster_count)?;
                fs::exfat::set_volume_length(&mut backup_region[..512], new_total_sectors)?;
                fs::exfat::set_cluster_count(&mut backup_region[..512], new_cluster_count)?;
                fs::exfat::write_boot_region_checksum(primary_region, bps_usize)?;
                fs::exfat::write_boot_region_checksum(backup_region, bps_usize)?;
                Ok(())
            },
            &mut originals,
            &mut patches,
        )?;

        if new_bitmap_bytes != bitmap.data_length {
            prepare_sector_patch(
                &mut device,
                bitmap.entry_offset + 24,
                8,
                |buffer| {
                    buffer.copy_from_slice(&new_bitmap_bytes.to_le_bytes());
                    Ok(())
                },
                &mut originals,
                &mut patches,
            )?;
        }

        if new_cluster_count > boot.cluster_count {
            prepare_exfat_bitmap_clear_patches(
                &mut device,
                partition_offset_bytes,
                boot,
                &bitmap,
                boot.cluster_count,
                new_cluster_count,
                &mut originals,
                &mut patches,
            )?;
        }

        let mut session = WriteSession::begin(&mut device, Some(journal_path))?;
        for (offset, buffer) in &patches {
            session.write_at(*offset, buffer)?;
        }
        session.commit()?;
        Ok(())
    })();

    if let Err(err) = metadata_result {
        let rollback = grow_partition_live(
            disk_index,
            partition_number,
            partition_offset_bytes,
            -grow_bytes,
        );
        return match rollback {
            Ok(()) => Err(Error::Operation(format!(
                "{err}; se restauró el tamaño original de la partición"
            ))),
            Err(rollback_err) => Err(Error::Operation(format!(
                "{err}; además falló restaurar el tamaño de la partición: {rollback_err}"
            ))),
        };
    }
    Ok(())
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalRecovery {
    pub disk_index: u32,
    pub restored_records: usize,
    pub error: Option<String>,
}

/// Replays every pending per-disk journal left by an interrupted operation.
/// Each disk is reported independently so one failure does not block others.
pub fn recover_pending_journals() -> Result<Vec<JournalRecovery>> {
    let pending = pending_journal_paths()?;
    let mut results = Vec::with_capacity(pending.len());
    for (disk_index, path) in pending {
        let outcome = (|| -> Result<usize> {
            let mut device = PhysicalDiskDevice::open(disk_index)?;
            let records = recover_journal(&mut device, &path)?;
            let moved = recover_move_plan(&mut device, &path)?;
            Ok(records + usize::from(moved))
        })();
        match outcome {
            Ok(restored_records) => results.push(JournalRecovery {
                disk_index,
                restored_records,
                error: None,
            }),
            Err(err) => results.push(JournalRecovery {
                disk_index,
                restored_records: 0,
                error: Some(err.to_string()),
            }),
        }
    }
    Ok(results)
}

/// Replays a pending journal for one specific disk, if any.
pub fn recover_disk_journal(disk_index: u32) -> Result<usize> {
    let path = default_journal_path(disk_index);
    let (move_path, _) = crate::move_plan::move_paths(&path);
    if !path.exists() && !move_path.exists() {
        return Ok(0);
    }
    let mut device = PhysicalDiskDevice::open(disk_index)?;
    let restored = recover_journal(&mut device, &path)?;
    let moved = recover_move_plan(&mut device, &path)?;
    device.release_volume_locks();
    let _ = device.update_properties();
    Ok(restored + usize::from(moved))
}
/// Edits partition metadata (GPT name/type/attributes or MBR type/active flag)
/// on a physical disk.
pub fn edit_physical_partition(
    disk_index: u32,
    partition_number: u32,
    update: &PartitionMetadataUpdate,
) -> Result<()> {
    with_engine(disk_index, |engine| {
        engine.update_partition_metadata(partition_number, update)
    })
}
/// Formats a partition on a physical disk with NTFS, FAT32 or exFAT using the
/// Windows format engine. The partition must currently have a Windows volume.
pub fn format_partition_filesystem(
    disk_index: u32,
    partition_number: u32,
    filesystem: &str,
    label: &str,
    quick: bool,
) -> Result<()> {
    format_partition_filesystem_with_options(
        disk_index,
        partition_number,
        filesystem,
        label,
        quick,
        false,
        false,
    )
    .map(|_| ())
}

/// Formats a partition, optionally forcing a dismount or coordinating the
/// closure of applications holding handles on the volume via Restart Manager.
/// Returns the names of applications/services closed, if any.
pub fn format_partition_filesystem_with_options(
    disk_index: u32,
    partition_number: u32,
    filesystem: &str,
    label: &str,
    quick: bool,
    force_dismount: bool,
    close_handles: bool,
) -> Result<Vec<String>> {
    let fs_name = match filesystem.to_ascii_lowercase().as_str() {
        "ntfs" => "NTFS",
        "fat32" => "FAT32",
        "exfat" => "exFAT",
        other => {
            return Err(Error::Operation(format!(
                "sistema de archivos no soportado: {other}"
            )));
        }
    };
    let _ = recover_disk_journal(disk_index)?;
    let volume = find_volume_for_partition(disk_index, partition_number)?;

    let mut closed_apps = Vec::new();
    if close_handles {
        closed_apps = crate::fs::handles::close_volume_handle_holders(&volume.path)?;
        if !closed_apps.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(300));
            // Wait until the closed processes release their handles (bounded).
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                match crate::fs::handles::list_volume_handle_holders(&volume.path) {
                    Ok(holders) if holders.is_empty() => break,
                    _ => std::thread::sleep(std::time::Duration::from_millis(250)),
                }
            }
        }
    }

    match crate::fs::format::format_volume(
        &volume.path,
        fs_name,
        label,
        quick,
        0,
        force_dismount,
    ) {
        Ok(()) => Ok(closed_apps),
        Err(err) => {
            let mut message = err.to_string();
            if message.contains("bloquear")
                && let Ok(holders) =
                    crate::fs::handles::list_volume_handle_holders(&volume.path)
                && !holders.is_empty()
            {
                message.push_str(&format!(
                    "; procesos que usan el volumen: {} (podés usar --close-handles o cerrarlos manualmente)",
                    holders.join(", ")
                ));
            }
            Err(Error::Operation(message))
        }
    }
}fn find_volume_for_partition(disk_index: u32, partition_number: u32) -> Result<VolumeInfo> {
    let partition_offset = {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        let sector_size = reader.sector_size();
        let table = TableModel::read_from(&mut reader)?;
        table
            .partitions(sector_size)
            .into_iter()
            .find(|partition| partition.number == partition_number)
            .ok_or_else(|| {
                Error::Operation(format!("la partición {partition_number} no existe"))
            })?
            .offset_bytes
    };
    for attempt in 0..10 {
        let volumes = volumes_on_disk(disk_index)?;
        if let Some(found) = volumes
            .into_iter()
            .find(|volume| volume.starting_offset == partition_offset as i64)
        {
            return Ok(found);
        }
        if attempt < 9 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    Err(Error::Operation(format!(
        "no se encontró un volumen de Windows para la partición {partition_number}; puede requerir actualizar la tabla"
    )))
}

/// Changes the filesystem volume label of a mounted partition volume.
pub fn set_partition_volume_label(
    disk_index: u32,
    partition_number: u32,
    label: &str,
) -> Result<()> {
    let _ = recover_disk_journal(disk_index)?;
    let volume = find_volume_for_partition(disk_index, partition_number)?;
    crate::fs::volume::set_volume_label(&volume.path, label)
}

/// Assigns a drive letter to the volume of a partition, or removes its drive
/// letter when `letter` is `None`.
pub fn set_partition_drive_letter(
    disk_index: u32,
    partition_number: u32,
    letter: Option<char>,
) -> Result<()> {
    let _ = recover_disk_journal(disk_index)?;
    let volume = find_volume_for_partition(disk_index, partition_number)?;
    crate::fs::volume::set_drive_letter(&volume.path, letter)
}