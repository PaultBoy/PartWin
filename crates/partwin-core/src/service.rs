use std::time::{Duration, Instant};

use crate::block::BlockDevice;
use crate::engine::{CreatePartitionOptions, DiskEngine, PartitionMetadataUpdate};
use crate::error::{Error, Result};
use crate::fs::{self, FilesystemKind};
use crate::journal::{WriteSession, default_journal_path, pending_journal_paths};
use crate::partition::convert::{self, ConversionOutcome};
use crate::partition::table::TableModel;
use crate::physical::{PhysicalDiskDevice, VolumeInfo, volumes_on_disk};

fn open_writable(disk_index: u32) -> Result<(PhysicalDiskDevice, std::path::PathBuf)> {
    let journal_path = default_journal_path(disk_index);
    let mut device = PhysicalDiskDevice::open(disk_index)?;
    let _ = crate::plan::recover_table_and_move(&mut device, &journal_path)?;
    crate::clone::recover_clone_plan_for_disk(&mut device, &journal_path, disk_index)?;
    crate::clone::recover_disk_clone_plan(&mut device, &journal_path)?;
    crate::backup::recover_restore_plan(&mut device, &journal_path)?;
    recover_grow_plan(&mut device, &journal_path)?;
    fs::fat_relocate::recover_fat_relocation_plan(&mut device, &journal_path)?;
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
    let mut deltas: Vec<(u32, i128)> = Vec::new();
    for (partition_number, delta_bytes) in moves {
        if delta_bytes == 0 {
            continue;
        }
        if let Some((_, total)) = deltas
            .iter_mut()
            .find(|(number, _)| *number == partition_number)
        {
            *total += delta_bytes as i128;
        } else {
            deltas.push((partition_number, delta_bytes as i128));
        }
    }
    let mut result = Vec::new();
    for (partition_number, delta_bytes) in deltas {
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
        let Ok(new_offset) = u64::try_from(partition.offset_bytes as i128 + delta_bytes) else {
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
pub fn convert_physical_disk_scheme(disk_index: u32, scheme: &str) -> Result<ConversionOutcome> {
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
pub fn create_physical_partition(disk_index: u32, options: &CreatePartitionOptions) -> Result<u32> {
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
            .ok_or_else(|| Error::Operation(format!("la partición {partition_number} no existe")))?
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

fn restore_drive_letter_at_offset(disk_index: u32, new_offset: u64, letter: char) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(volume) = volumes_on_disk(disk_index)?
            .into_iter()
            .find(|volume| volume.starting_offset == new_offset as i64)
        {
            if crate::fs::volume::current_drive_letter(&volume.path)
                .ok()
                .flatten()
                == Some(letter)
            {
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
    let mut progress = |_phase: &'static str, _done: u64, _total: u64| {};
    resize_physical_partition_with_progress(
        disk_index,
        partition_number,
        new_size_bytes,
        table_only,
        &mut progress,
    )
}

/// Like [`resize_physical_partition_with_options`], reporting phase and
/// progress units (bytes when a data relocation provides a total).
pub fn resize_physical_partition_with_progress(
    disk_index: u32,
    partition_number: u32,
    new_size_bytes: u64,
    table_only: bool,
    progress: &mut dyn FnMut(&'static str, u64, u64),
) -> Result<()> {
    progress("preparing", 0, 0);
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
            progress("done", 1, 1);
            return Ok(());
        }
        progress("updatingTable", 0, 0);
        with_engine(disk_index, |engine| {
            engine.resize_partition(partition_number, new_size_bytes)
        })?;
        progress("done", 1, 1);
        return Ok(());
    }

    let result = match filesystem {
        FilesystemKind::Ntfs => resize_ntfs_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            &boot,
            progress,
        ),
        FilesystemKind::Fat => resize_fat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            &boot,
            progress,
        ),
        FilesystemKind::ExFat => resize_exfat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            &boot,
            progress,
        ),
        FilesystemKind::Raw => {
            if new_size_bytes == old_size_bytes {
                return Ok(());
            }
            progress("updatingTable", 0, 0);
            with_engine(disk_index, |engine| {
                engine.resize_partition(partition_number, new_size_bytes)
            })
        }
        FilesystemKind::BitLocker
        | FilesystemKind::Refs
        | FilesystemKind::Ext
        | FilesystemKind::Unknown => Err(Error::Unsupported(format!(
            "sistema de archivos no soportado o no reconocido ({}); para modificar solo la tabla de particiones usa --table-only",
            filesystem.label()
        ))),
    };
    result?;
    progress("done", 1, 1);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resize_ntfs_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
    progress: &mut dyn FnMut(&'static str, u64, u64),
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
        let partition_clusters = new_size_bytes / ntfs.cluster_size_bytes() as u64;
        if partition_clusters <= 1 {
            return Err(Error::Operation(
                "el tamaño nuevo es demasiado pequeño para el volumen NTFS".into(),
            ));
        }
        // NTFS reserves the last cluster of the volume for the backup boot
        // region, so the usable cluster count is one less than the partition
        // cluster count.
        let keep_lcn = partition_clusters - 1;
        let cluster_size = ntfs.cluster_size_bytes() as u64;
        {
            let mut relocation_progress = |done: u64, total: u64| {
                progress(
                    "relocating",
                    done.saturating_mul(cluster_size),
                    total.saturating_mul(cluster_size),
                );
            };
            fs::relocate::relocate_volume_tail_with_progress(
                &volume.path,
                keep_lcn,
                &mut relocation_progress,
            )?;
        }
        progress("shrinking", 0, 0);
        let fs_shrunk = new_sectors < current_volume_sectors;
        if fs_shrunk {
            fs::volume::shrink_volume(&volume.path, new_sectors)?;
        }

        let shrink_bytes = i64::try_from(old_size_bytes - new_size_bytes).map_err(|_| {
            Error::Operation("el tamaño de la partición es demasiado grande".into())
        })?;
        progress("updatingTable", 0, 0);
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
        let grow_bytes = i64::try_from(new_size_bytes - old_size_bytes).map_err(|_| {
            Error::Operation("el tamaño de la partición es demasiado grande".into())
        })?;
        progress("updatingTable", 0, 0);
        grow_partition_live(
            disk_index,
            partition_number,
            partition_offset_bytes,
            grow_bytes,
        )?;
        if new_sectors > current_volume_sectors {
            progress("extendingFilesystem", 0, 0);
            fs::volume::extend_volume(&volume.path, new_sectors).map_err(|err| {
                Error::Operation(format!(
                    "la partición se amplió a {new_size_bytes} bytes pero falló extender el sistema de archivos NTFS: {err}. Vuelve a ejecutar resize con el mismo tamaño para reintentar."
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

fn read_device_bytes(device: &mut dyn BlockDevice, abs_offset: u64, len: usize) -> Result<Vec<u8>> {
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
    let entry_size = boot
        .fat_entry_size()
        .ok_or_else(|| Error::Unsupported("tamaño de entrada FAT desconocido".into()))?
        as usize;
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
    progress: &mut dyn FnMut(&'static str, u64, u64),
) -> Result<()> {
    let mut boot = fs::fat::parse_boot_sector(boot_sector)?;
    if new_size_bytes == old_size_bytes {
        return Ok(());
    }
    if new_size_bytes > old_size_bytes {
        progress("growing", 0, 0);
        return grow_fat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            boot_sector,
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
    if new_total_sectors == old_total_sectors {
        // A previous conversion/shrink may have resized the filesystem but not
        // the partition table yet. Finish only the partition table step.
        let mut device = PhysicalDiskDevice::open(disk_index)?;
        let journal_path = default_journal_path(disk_index);
        let _ = crate::plan::recover_table_and_move(&mut device, &journal_path)?;
        let shrink_bytes = i64::try_from(old_size_bytes - new_size_bytes)
            .map_err(|_| Error::Operation("el tamaño de la partición es demasiado grande".into()))?;
        let windows_partition_number = device
            .resolve_partition_number(partition_offset_bytes)
            .map_err(|err| {
                Error::Operation(format!(
                    "no se pudo resolver el número de partición de Windows para la partición {partition_number}: {err}"
                ))
            })?;
        device.grow_partition(windows_partition_number, -shrink_bytes)?;
        return Ok(());
    }
    let old_cluster_count = boot
        .cluster_count()
        .ok_or_else(|| Error::Operation("el volumen FAT no tiene clusters válidos".into()))?;
    let new_cluster_count = boot
        .cluster_count_for_total(new_total_sectors)
        .ok_or_else(|| {
            Error::Operation(
                "el tamaño nuevo es demasiado pequeño para el sistema de archivos".into(),
            )
        })?;
    if new_cluster_count == 0 || new_total_sectors > old_total_sectors {
        return Err(Error::Operation(
            "el tamaño nuevo debe ser menor que el volumen actual".into(),
        ));
    }
    if new_cluster_count > old_cluster_count {
        return Err(Error::Operation(
            "el tamaño nuevo requiere más clusters que el volumen actual".into(),
        ));
    }
    let target_type = fs::fat::fat_type_for_cluster_count(new_cluster_count);
    if target_type != boot.fat_type {
        return shrink_convert_fat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            boot_sector,
            &boot,
            new_total_sectors,
            progress,
        );
    }
    let removed_clusters = old_cluster_count - new_cluster_count;

    let mut device = PhysicalDiskDevice::open(disk_index)?;
    let journal_path = default_journal_path(disk_index);
    let _ = crate::plan::recover_table_and_move(&mut device, &journal_path)?;
    let mut relocated = false;
    if removed_clusters > 0
        && let Some(plan) = fs::fat_relocate::plan_shrink_relocation(
            &mut device,
            partition_offset_bytes,
            new_cluster_count,
        )?
    {
        let plan_path = fs::fat_relocate::plan_path(&journal_path);
        fs::fat_relocate::save_relocation_plan(&plan_path, &plan)?;
        let relocation_result = {
            let mut relocation_progress = |done: u64, total: u64| {
                progress("relocating", done, total);
            };
            fs::fat_relocate::execute_relocation_with_progress(
                &mut device,
                &journal_path,
                &plan,
                &mut relocation_progress,
            )
        };
        if let Err(err) = relocation_result {
            if plan_path.exists() {
                return Err(Error::Operation(format!(
                    "{err}; quedó un plan de reubicación FAT pendiente que se reanudará en la próxima recuperación del disco"
                )));
            }
            return Err(err);
        }
        let refreshed = read_device_bytes(&mut device, partition_offset_bytes, 512)?;
        boot = fs::fat::parse_boot_sector(&refreshed)?;
        relocated = true;
    }
    progress("shrinking", 0, 0);
    let fsinfo_free_count = if relocated && boot.fat_type == fs::fat::FatType::Fat32 {
        Some(fs::fat_relocate::count_free_clusters(
            &mut device,
            partition_offset_bytes,
            new_cluster_count,
        )?)
    } else {
        None
    };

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
                        return Err(Error::InvalidTable("sector FSInfo FAT32 inválido".into()));
                    }
                    if let Some(free_count) = fsinfo_free_count {
                        fs::fat::set_fsinfo_free_count(sector, free_count)
                    } else {
                        fs::fat::update_fsinfo_after_shrink(
                            sector,
                            removed_clusters,
                            new_cluster_count + 1,
                        )
                    }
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
                let backup_fsinfo_offset = partition_offset_bytes + backup_fsinfo_sector * bps;
                prepare_sector_patch(
                    &mut device,
                    backup_fsinfo_offset,
                    512,
                    |sector| {
                        if fs::fat::parse_fsinfo(sector).is_some() {
                            if let Some(free_count) = fsinfo_free_count {
                                fs::fat::set_fsinfo_free_count(sector, free_count)?;
                            } else {
                                fs::fat::update_fsinfo_after_shrink(
                                    sector,
                                    removed_clusters,
                                    new_cluster_count + 1,
                                )?;
                            }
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
/// Grows a FAT filesystem in place on `device` without changing the partition
/// table. Used by whole-disk clone when the destination partition is larger.
pub(crate) fn grow_fat_filesystem_on_device(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
    journal_path: &std::path::Path,
) -> Result<()> {
    let boot = fs::fat::parse_boot_sector(boot_sector)?;
    let label = fat_type_label(boot.fat_type);
    let bps = boot.bytes_per_sector as u64;
    if !new_size_bytes.is_multiple_of(bps) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bps} bytes"
        )));
    }
    let old_total_sectors = boot.total_sectors();
    let new_total_sectors = new_size_bytes / bps;
    if new_total_sectors < old_total_sectors {
        return Err(Error::Operation(
            "el tamaño nuevo debe ser mayor que el volumen actual".into(),
        ));
    }
    if new_total_sectors == old_total_sectors {
        return Ok(());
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
    let rough_clusters = new_total_sectors.saturating_sub(boot.data_start_sector())
        / sectors_per_cluster;
    let target_type = if rough_clusters < 4085 {
        fs::fat::FatType::Fat12
    } else if rough_clusters < 65525 {
        fs::fat::FatType::Fat16
    } else {
        fs::fat::FatType::Fat32
    };
    if target_type != boot.fat_type {
        let geometry = fs::fat_convert::compute_conversion_geometry(
            boot_sector,
            &boot,
            new_total_sectors,
            target_type,
        )?;
        return fs::fat_convert::execute_conversion(
            device,
            journal_path,
            partition_offset_bytes,
            &geometry,
        );
    }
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
        let required = fat_required_size_sectors(&boot, clusters)?;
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
    let new_cluster_count = u32::try_from((new_total_sectors - final_data_start) / sectors_per_cluster)
        .map_err(|_| Error::Operation("demasiados clusters para FAT".into()))?;
    if fat_required_size_sectors(&boot, new_cluster_count)? > new_fat_size {
        return Err(Error::Operation(
            "no se pudo calcular un tamaño de tabla FAT suficiente".into(),
        ));
    }
    if new_cluster_count < old_cluster_count {
        return Err(Error::Operation(
            "no hay espacio suficiente para extender la tabla FAT y conservar los clusters actuales"
                .into(),
        ));
    }
    if !boot.matches_fat_type(new_cluster_count) {
        return Err(Error::Operation(format!(
            "el nuevo tamaño produce {new_cluster_count} clusters, incompatible con el tipo FAT {label}"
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
            check_fat_clusters_free(
                device,
                partition_offset_bytes,
                &boot,
                first_new as u32,
                last_new as u32,
            )?;
        }
    }
    if needs_extension {
        return extend_fat_tables_and_shift_data(
            device,
            journal_path,
            partition_offset_bytes,
            boot_sector,
            &boot,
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
        device,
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
                device,
                backup_offset,
                512,
                |sector| {
                    let backup = fs::fat::parse_boot_sector(sector).map_err(|err| {
                        Error::Operation(format!(
                            "sector de arranque de respaldo FAT32 inválido: {err}"
                        ))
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
            let offset = partition_offset_bytes + fsinfo_sector as u64 * bps;
            prepare_sector_patch(
                device,
                offset,
                512,
                |sector| {
                    if fs::fat::parse_fsinfo(sector).is_none() {
                        return Err(Error::InvalidTable("sector FSInfo FAT32 inválido".into()));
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
                    device,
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
    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    for (offset, buffer) in &patches {
        session.write_at(*offset, buffer)?;
    }
    session.commit()
}

/// Shrinks a FAT filesystem in place on `device` without changing the
/// partition table. Used by whole-disk clone when the destination partition
/// is smaller.
pub(crate) fn shrink_fat_filesystem_on_device(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
    journal_path: &std::path::Path,
) -> Result<()> {
    let mut boot = fs::fat::parse_boot_sector(boot_sector)?;
    let bps = boot.bytes_per_sector as u64;
    if !new_size_bytes.is_multiple_of(bps) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bps} bytes"
        )));
    }
    let old_total_sectors = boot.total_sectors();
    let new_total_sectors = new_size_bytes / bps;
    if new_total_sectors >= old_total_sectors {
        return Ok(());
    }
    let old_cluster_count = boot
        .cluster_count()
        .ok_or_else(|| Error::Operation("el volumen FAT no tiene clusters válidos".into()))?;
    let new_cluster_count = boot
        .cluster_count_for_total(new_total_sectors)
        .ok_or_else(|| {
            Error::Operation(
                "el tamaño nuevo es demasiado pequeño para el sistema de archivos".into(),
            )
        })?;
    if new_cluster_count == 0 || new_cluster_count > old_cluster_count {
        return Err(Error::Operation(
            "el tamaño nuevo requiere más clusters que el volumen actual".into(),
        ));
    }
    let target_type = fs::fat::fat_type_for_cluster_count(new_cluster_count);
    if target_type != boot.fat_type {
        return shrink_convert_fat_filesystem_on_device(
            device,
            partition_offset_bytes,
            new_total_sectors,
            boot_sector,
            &boot,
            journal_path,
        );
    }
    let removed_clusters = old_cluster_count - new_cluster_count;
    let mut relocated = false;
    if removed_clusters > 0
        && let Some(plan) = fs::fat_relocate::plan_shrink_relocation(
            device,
            partition_offset_bytes,
            new_cluster_count,
        )?
    {
        let plan_path = fs::fat_relocate::plan_path(journal_path);
        fs::fat_relocate::save_relocation_plan(&plan_path, &plan)?;
        if let Err(err) =
            fs::fat_relocate::execute_relocation_with_progress(device, journal_path, &plan, &mut |_, _| {})
        {
            if plan_path.exists() {
                return Err(Error::Operation(format!(
                    "{err}; quedó un plan de reubicación FAT pendiente"
                )));
            }
            return Err(err);
        }
        let refreshed = read_device_bytes(device, partition_offset_bytes, 512)?;
        boot = fs::fat::parse_boot_sector(&refreshed)?;
        relocated = true;
    }
    let fsinfo_free_count = if relocated && boot.fat_type == fs::fat::FatType::Fat32 {
        Some(fs::fat_relocate::count_free_clusters(
            device,
            partition_offset_bytes,
            new_cluster_count,
        )?)
    } else {
        None
    };
    let mut originals: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
    prepare_sector_patch(
        device,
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
                device,
                backup_offset,
                512,
                |sector| {
                    let backup = fs::fat::parse_boot_sector(sector).map_err(|err| {
                        Error::Operation(format!(
                            "sector de arranque de respaldo FAT32 inválido: {err}"
                        ))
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
            let offset = partition_offset_bytes + fsinfo_sector as u64 * bps;
            prepare_sector_patch(
                device,
                offset,
                512,
                |sector| {
                    if fs::fat::parse_fsinfo(sector).is_none() {
                        return Err(Error::InvalidTable("sector FSInfo FAT32 inválido".into()));
                    }
                    if let Some(free_count) = fsinfo_free_count {
                        fs::fat::set_fsinfo_free_count(sector, free_count)
                    } else {
                        fs::fat::update_fsinfo_after_shrink(
                            sector,
                            removed_clusters,
                            new_cluster_count + 1,
                        )
                    }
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
                    device,
                    offset,
                    512,
                    |sector| {
                        if fs::fat::parse_fsinfo(sector).is_some() {
                            if let Some(free_count) = fsinfo_free_count {
                                fs::fat::set_fsinfo_free_count(sector, free_count)?;
                            } else {
                                fs::fat::update_fsinfo_after_shrink(
                                    sector,
                                    removed_clusters,
                                    new_cluster_count + 1,
                                )?;
                            }
                        }
                        Ok(())
                    },
                    &mut originals,
                    &mut patches,
                )?;
            }
        }
    }
    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    for (offset, buffer) in &patches {
        session.write_at(*offset, buffer)?;
    }
    session.commit()
}

fn shrink_convert_fat_filesystem_on_device(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    new_total_sectors: u64,
    boot_sector: &[u8],
    boot: &fs::fat::FatBootSector,
    journal_path: &std::path::Path,
) -> Result<()> {
    let _ = boot_sector;
    let fresh_bytes = read_device_bytes(device, partition_offset_bytes, 512)?;
    let fresh_boot = fs::fat::parse_boot_sector(&fresh_bytes)?;
    if fresh_boot.fat_type != boot.fat_type || fresh_boot.total_sectors() != boot.total_sectors() {
        return Err(Error::Operation(
            "el volumen FAT cambió mientras se preparaba la conversión; reintenta la operación"
                .into(),
        ));
    }
    let rough_clusters = fresh_boot
        .cluster_count_for_total(new_total_sectors)
        .ok_or_else(|| {
            Error::Operation(
                "el tamaño nuevo es demasiado pequeño para el sistema de archivos".into(),
            )
        })?;
    if rough_clusters == 0 {
        return Err(Error::Operation(
            "el tamaño nuevo es demasiado pequeño para el sistema de archivos".into(),
        ));
    }
    let root_entries_required = if fresh_boot.fat_type == fs::fat::FatType::Fat32 {
        Some(fs::fat_convert::required_fixed_root_entries(
            device,
            partition_offset_bytes,
            &fresh_boot,
        )?)
    } else {
        None
    };
    let candidates: Vec<fs::fat::FatType> = match fresh_boot.fat_type {
        fs::fat::FatType::Fat32 => {
            if rough_clusters >= 4085 {
                vec![fs::fat::FatType::Fat16, fs::fat::FatType::Fat12]
            } else {
                vec![fs::fat::FatType::Fat12, fs::fat::FatType::Fat16]
            }
        }
        fs::fat::FatType::Fat16 => vec![fs::fat::FatType::Fat12],
        fs::fat::FatType::Fat12 => {
            return Err(Error::Unsupported(
                "un volumen FAT12 no puede convertirse a un tipo FAT inferior".into(),
            ));
        }
    };
    let mut selected = None;
    let mut last_error = None;
    for target in candidates {
        match fs::fat_convert::compute_downward_conversion_geometry(
            &fresh_bytes,
            &fresh_boot,
            new_total_sectors,
            target,
            root_entries_required.unwrap_or(0),
        ) {
            Ok(geometry) => {
                selected = Some(geometry);
                break;
            }
            Err(err) => last_error = Some(err),
        }
    }
    let mut geometry = selected.ok_or_else(|| {
        last_error.unwrap_or_else(|| {
            Error::Operation("no se encontró una geometría FAT válida para el nuevo tamaño".into())
        })
    })?;
    if let Some(plan) = fs::fat_relocate::plan_shrink_relocation(
        device,
        partition_offset_bytes,
        geometry.new_cluster_count,
    )? {
        let plan_path = fs::fat_relocate::plan_path(journal_path);
        fs::fat_relocate::save_relocation_plan(&plan_path, &plan)?;
        if let Err(err) = fs::fat_relocate::execute_relocation_with_progress(
            device,
            journal_path,
            &plan,
            &mut |_, _| {},
        ) {
            if plan_path.exists() {
                return Err(Error::Operation(format!(
                    "{err}; quedó un plan de reubicación FAT pendiente"
                )));
            }
            return Err(err);
        }
    }
    let refreshed_bytes = read_device_bytes(device, partition_offset_bytes, 512)?;
    let refreshed_boot = fs::fat::parse_boot_sector(&refreshed_bytes)?;
    if refreshed_boot.fat_type != fresh_boot.fat_type
        || refreshed_boot.total_sectors() != fresh_boot.total_sectors()
    {
        return Err(Error::Operation(
            "el volumen FAT cambió durante la reubicación previa a la conversión".into(),
        ));
    }
    let recomputed = fs::fat_convert::compute_downward_conversion_geometry(
        &refreshed_bytes,
        &refreshed_boot,
        new_total_sectors,
        geometry.target_type,
        geometry.new_root_entry_count,
    )?;
    if recomputed.new_cluster_count != geometry.new_cluster_count
        || recomputed.new_fat_size != geometry.new_fat_size
        || recomputed.new_root_entry_count != geometry.new_root_entry_count
        || recomputed.new_data_start_sector != geometry.new_data_start_sector
    {
        return Err(Error::Operation(
            "la geometría de la conversión FAT cambió durante la reubicación".into(),
        ));
    }
    geometry = recomputed;
    fs::fat_convert::execute_downward_conversion(
        device,
        journal_path,
        partition_offset_bytes,
        &geometry,
    )
}

/// Grows an exFAT filesystem in place on `device` without changing the
/// partition table. Used by whole-disk clone when the destination partition
/// is larger.
pub(crate) fn grow_exfat_filesystem_on_device(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
    journal_path: &std::path::Path,
) -> Result<()> {
    let boot = fs::exfat::parse_boot_sector(boot_sector)?;
    let bps = boot.bytes_per_sector() as u64;
    if !new_size_bytes.is_multiple_of(bps) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bps} bytes"
        )));
    }
    let new_total_sectors = new_size_bytes / bps;
    if new_total_sectors < boot.volume_length {
        return Err(Error::Operation(
            "el tamaño nuevo debe ser mayor que el volumen actual".into(),
        ));
    }
    if new_total_sectors == boot.volume_length {
        return Ok(());
    }
    let geometry = solve_exfat_grow_geometry(&boot, new_total_sectors)?;
    let new_cluster_count = geometry.new_cluster_count;
    let cluster_size = boot.cluster_size_bytes();
    let bitmaps = find_exfat_bitmaps(device, partition_offset_bytes, &boot)?;
    let max_old_bitmap_bytes = bitmaps
        .iter()
        .map(|bitmap| bitmap.data_length)
        .max()
        .unwrap_or(0);
    let new_bitmap_bytes = (new_cluster_count as u64)
        .div_ceil(8)
        .max(max_old_bitmap_bytes);
    let needed_clusters = new_bitmap_bytes.div_ceil(cluster_size);
    let mut total_extra = 0u64;
    for bitmap in &bitmaps {
        let chain_len = exfat_bitmap_chain_length(
            device,
            partition_offset_bytes,
            &boot,
            bitmap.first_cluster,
        )? as u64;
        let existing_capacity = chain_len.checked_mul(cluster_size).ok_or_else(|| {
            Error::Operation("tamaño de la allocation bitmap exFAT desbordado".into())
        })?;
        if bitmap.data_length > existing_capacity {
            return Err(Error::InvalidTable(
                "el tamaño de la allocation bitmap exFAT no coincide con su cadena de clusters"
                    .into(),
            ));
        }
        total_extra = total_extra
            .checked_add(needed_clusters.saturating_sub(chain_len))
            .ok_or_else(|| Error::Operation("extensión de bitmaps exFAT desbordada".into()))?;
    }
    let added_clusters = new_cluster_count as u64 - boot.cluster_count as u64;
    if total_extra > 0 && total_extra > added_clusters {
        return Err(Error::Operation(
            "el crecimiento es demasiado pequeño para extender las allocation bitmaps exFAT"
                .into(),
        ));
    }
    if new_cluster_count > boot.cluster_count {
        check_exfat_fat_clusters_free(
            device,
            partition_offset_bytes,
            &boot,
            boot.cluster_count + 2,
            new_cluster_count + 1,
        )?;
    }
    let fat_extends = geometry.new_fat_length > boot.fat_length
        || geometry.new_heap_offset != boot.cluster_heap_offset;
    let needs_extension = fat_extends || total_extra > 0;
    if needs_extension && fat_extends && new_cluster_count <= boot.cluster_count {
        return Err(Error::Operation(
            "el crecimiento es demasiado pequeño para extender la FAT exFAT y conservar los clusters actuales"
                .into(),
        ));
    }
    if needs_extension {
        return extend_exfat_volume(
            device,
            journal_path,
            partition_offset_bytes,
            boot_sector,
            &boot,
            &geometry,
        );
    }
    let mut originals: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
    let region_len = 24 * bps as usize;
    prepare_sector_patch(
        device,
        partition_offset_bytes,
        region_len,
        |region| {
            let bps_usize = bps as usize;
            let (primary_region, backup_region) = region.split_at_mut(12 * bps_usize);
            fs::exfat::verify_boot_region_checksum(primary_region, bps_usize)?;
            fs::exfat::verify_boot_region_checksum(backup_region, bps_usize)?;
            let primary = fs::exfat::parse_boot_sector(&primary_region[..512])?;
            let backup = fs::exfat::parse_boot_sector(&backup_region[..512]).map_err(|err| {
                Error::Operation(format!(
                    "sector de arranque de respaldo exFAT inválido: {err}"
                ))
            })?;
            if !fs::exfat::same_volume(&primary, &backup) {
                return Err(Error::Operation(
                    "el sector de arranque de respaldo exFAT no coincide con el primario".into(),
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
    for bitmap in &bitmaps {
        if new_bitmap_bytes != bitmap.data_length {
            prepare_sector_patch(
                device,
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
    }
    if new_cluster_count > boot.cluster_count {
        for bitmap in &bitmaps {
            prepare_exfat_bitmap_clear_patches(
                device,
                partition_offset_bytes,
                &boot,
                bitmap,
                boot.cluster_count,
                new_cluster_count,
                &mut originals,
                &mut patches,
            )?;
        }
    }
    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    for (offset, buffer) in &patches {
        session.write_at(*offset, buffer)?;
    }
    session.commit()
}

/// Checks whether an exFAT volume could be shrunk to `new_size_bytes` without
/// relocating allocated tail clusters.
pub(crate) fn validate_exfat_shrink_tail_free(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
) -> Result<()> {
    let boot = fs::exfat::parse_boot_sector(boot_sector)?;
    let bps = boot.bytes_per_sector() as u64;
    if !new_size_bytes.is_multiple_of(bps) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bps} bytes"
        )));
    }
    let new_total_sectors = new_size_bytes / bps;
    if new_total_sectors >= boot.volume_length {
        return Ok(());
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
    let bitmaps = find_exfat_bitmaps(device, partition_offset_bytes, &boot)?;
    let active = exfat_active_fat_index(&boot) as usize;
    check_exfat_trailing_clusters_free(
        device,
        partition_offset_bytes,
        &boot,
        &bitmaps[active],
        new_cluster_count,
        boot.cluster_count,
    )
}

/// Shrinks an exFAT filesystem in place on `device` without changing the
/// partition table. Only possible when the trailing clusters are free.
pub(crate) fn shrink_exfat_filesystem_on_device(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
    journal_path: &std::path::Path,
) -> Result<()> {
    let boot = fs::exfat::parse_boot_sector(boot_sector)?;
    let bps = boot.bytes_per_sector() as u64;
    if !new_size_bytes.is_multiple_of(bps) {
        return Err(Error::Operation(format!(
            "el tamaño nuevo debe ser un múltiplo de {bps} bytes"
        )));
    }
    let new_total_sectors = new_size_bytes / bps;
    if new_total_sectors >= boot.volume_length {
        return Ok(());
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
    let bitmaps = find_exfat_bitmaps(device, partition_offset_bytes, &boot)?;
    let active = exfat_active_fat_index(&boot) as usize;
    check_exfat_trailing_clusters_free(
        device,
        partition_offset_bytes,
        &boot,
        &bitmaps[active],
        new_cluster_count,
        boot.cluster_count,
    )?;
    let new_bitmap_bytes = (new_cluster_count as u64).div_ceil(8);
    for bitmap in &bitmaps {
        if new_bitmap_bytes > bitmap.data_length {
            return Err(Error::InvalidTable(
                "exFAT allocation bitmap is smaller than required".into(),
            ));
        }
    }
    let mut originals: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut patches: Vec<(u64, Vec<u8>)> = Vec::new();
    let region_len = 24 * bps as usize;
    prepare_sector_patch(
        device,
        partition_offset_bytes,
        region_len,
        |region| {
            let bps_usize = bps as usize;
            let (primary_region, backup_region) = region.split_at_mut(12 * bps_usize);
            fs::exfat::verify_boot_region_checksum(primary_region, bps_usize)?;
            fs::exfat::verify_boot_region_checksum(backup_region, bps_usize)?;
            let primary = fs::exfat::parse_boot_sector(&primary_region[..512])?;
            let backup = fs::exfat::parse_boot_sector(&backup_region[..512]).map_err(|err| {
                Error::Operation(format!(
                    "sector de arranque de respaldo exFAT inválido: {err}"
                ))
            })?;
            if !fs::exfat::same_volume(&primary, &backup) {
                return Err(Error::Operation(
                    "el sector de arranque de respaldo exFAT no coincide con el primario".into(),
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
    for bitmap in &bitmaps {
        if new_bitmap_bytes != bitmap.data_length {
            prepare_sector_patch(
                device,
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
    }
    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    for (offset, buffer) in &patches {
        session.write_at(*offset, buffer)?;
    }
    session.commit()
}

#[derive(Debug, Clone, Copy)]
struct ExfatBitmap {
    bitmap_id: u8,
    first_cluster: u32,
    data_length: u64,
    entry_offset: u64,
}

/// Returns the index (0 or 1) of the active FAT and allocation bitmap.
fn exfat_active_fat_index(boot: &fs::exfat::ExfatBootSector) -> u64 {
    if boot.number_of_fats == 2 && boot.volume_flags & 1 != 0 {
        1
    } else {
        0
    }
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
    let relative_sector =
        boot.cluster_heap_offset as u64 + (cluster - 2) as u64 * boot.sectors_per_cluster() as u64;
    partition_offset_bytes
        .checked_add(
            relative_sector
                .checked_mul(bps)
                .ok_or_else(|| Error::Operation("exFAT cluster offset overflow".into()))?,
        )
        .ok_or_else(|| Error::Operation("exFAT cluster offset overflow".into()))
}

fn exfat_fat_next_layout(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    fat_length: u32,
    fat_index: u64,
    cluster: u32,
) -> Result<Option<u32>> {
    let bps = boot.bytes_per_sector() as u64;
    let fat_start =
        partition_offset_bytes + (boot.fat_offset as u64 + fat_index * fat_length as u64) * bps;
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

fn exfat_fat_next(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    cluster: u32,
) -> Result<Option<u32>> {
    exfat_fat_next_layout(
        device,
        partition_offset_bytes,
        boot,
        boot.fat_length,
        exfat_active_fat_index(boot),
        cluster,
    )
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

fn find_exfat_bitmaps_with_fat(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    data_boot: &fs::exfat::ExfatBootSector,
    fat_boot: &fs::exfat::ExfatBootSector,
) -> Result<Vec<ExfatBitmap>> {
    let mut bitmaps: Vec<ExfatBitmap> = Vec::new();
    let mut cluster = data_boot.root_cluster;
    let mut visited = 0u32;
    loop {
        let cluster_offset = exfat_cluster_abs_offset(partition_offset_bytes, data_boot, cluster)?;
        let data = exfat_read_cluster(device, partition_offset_bytes, data_boot, cluster)?;
        let mut end_of_directory = false;
        for (index, entry) in data.as_chunks::<32>().0.iter().enumerate() {
            if entry[0] == 0x00 {
                end_of_directory = true;
                break;
            }
            if entry[0] == 0x81 {
                let bitmap_id = entry[1] & 1;
                if bitmaps.iter().any(|bitmap| bitmap.bitmap_id == bitmap_id) {
                    return Err(Error::InvalidTable(format!(
                        "entrada de allocation bitmap exFAT duplicada (id {bitmap_id})"
                    )));
                }
                let first_cluster = u32::from_le_bytes(entry[20..24].try_into().unwrap());
                let data_length = u64::from_le_bytes(entry[24..32].try_into().unwrap());
                if first_cluster < 2 || first_cluster > data_boot.cluster_count + 1 {
                    return Err(Error::InvalidTable(
                        "exFAT allocation bitmap starts outside the cluster heap".into(),
                    ));
                }
                if data_length == 0 {
                    return Err(Error::InvalidTable(
                        "exFAT allocation bitmap is empty".into(),
                    ));
                }
                bitmaps.push(ExfatBitmap {
                    bitmap_id,
                    first_cluster,
                    data_length,
                    entry_offset: cluster_offset + index as u64 * 32,
                });
            }
        }
        if end_of_directory {
            break;
        }
        visited += 1;
        if visited > data_boot.cluster_count {
            return Err(Error::InvalidTable(
                "exFAT root directory cluster chain loops".into(),
            ));
        }
        match exfat_fat_next(device, partition_offset_bytes, fat_boot, cluster)? {
            Some(next) => cluster = next,
            None => break,
        }
    }
    bitmaps.sort_by_key(|bitmap| bitmap.bitmap_id);
    let expected = data_boot.number_of_fats as usize;
    if bitmaps.len() != expected
        || bitmaps
            .iter()
            .enumerate()
            .any(|(index, bitmap)| bitmap.bitmap_id as usize != index)
    {
        return Err(Error::InvalidTable(format!(
            "el volumen exFAT con NumberOfFats={} requiere {} allocation bitmaps (id 0{}) y se encontraron {}",
            expected,
            expected,
            if expected == 2 { " y 1" } else { "" },
            bitmaps.len()
        )));
    }
    Ok(bitmaps)
}

fn find_exfat_bitmaps(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
) -> Result<Vec<ExfatBitmap>> {
    find_exfat_bitmaps_with_fat(device, partition_offset_bytes, boot, boot)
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
                            "no se puede reducir el volumen exFAT: el cluster {cluster_number} al final está asignado; mueve o elimina los datos antes de reducir"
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
    progress: &mut dyn FnMut(&'static str, u64, u64),
) -> Result<()> {
    let boot = fs::exfat::parse_boot_sector(boot_sector)?;
    if new_size_bytes == old_size_bytes {
        return Ok(());
    }
    if new_size_bytes > old_size_bytes {
        progress("growing", 0, 0);
        return grow_exfat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            boot_sector,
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
        let cluster_size = boot.cluster_size_bytes();
        let mut relocation_progress = |done: u64, total: u64| {
            progress(
                "relocating",
                done.saturating_mul(cluster_size),
                total.saturating_mul(cluster_size),
            );
        };
        fs::relocate::relocate_volume_tail_with_progress(
            &volume.path,
            new_cluster_count as u64,
            &mut relocation_progress,
        )?;
    }
    progress("shrinking", 0, 0);
    let bitmaps = {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        let bitmaps = find_exfat_bitmaps(&mut reader, partition_offset_bytes, &boot)?;
        let active = exfat_active_fat_index(&boot) as usize;
        check_exfat_trailing_clusters_free(
            &mut reader,
            partition_offset_bytes,
            &boot,
            &bitmaps[active],
            new_cluster_count,
            boot.cluster_count,
        )?;
        bitmaps
    };
    let new_bitmap_bytes = (new_cluster_count as u64).div_ceil(8);
    for bitmap in &bitmaps {
        if new_bitmap_bytes > bitmap.data_length {
            return Err(Error::InvalidTable(
                "exFAT allocation bitmap is smaller than required".into(),
            ));
        }
    }

    let mut device = PhysicalDiskDevice::open(disk_index)?;
    let journal_path = default_journal_path(disk_index);
    let _ = crate::plan::recover_table_and_move(&mut device, &journal_path)?;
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
                Error::Operation(format!(
                    "sector de arranque de respaldo exFAT inválido: {err}"
                ))
            })?;
            if !fs::exfat::same_volume(&primary, &backup) {
                return Err(Error::Operation(
                    "el sector de arranque de respaldo exFAT no coincide con el primario".into(),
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

    for bitmap in &bitmaps {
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
#[allow(clippy::too_many_arguments)]
fn shrink_convert_fat_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
    boot: &fs::fat::FatBootSector,
    new_total_sectors: u64,
    progress: &mut dyn FnMut(&'static str, u64, u64),
) -> Result<()> {
    let _ = boot_sector;
    let mut device = PhysicalDiskDevice::open(disk_index)?;
    let journal_path = default_journal_path(disk_index);
    let _ = crate::plan::recover_table_and_move(&mut device, &journal_path)?;
    let fresh_bytes = read_device_bytes(&mut device, partition_offset_bytes, 512)?;
    let fresh_boot = fs::fat::parse_boot_sector(&fresh_bytes)?;
    if fresh_boot.fat_type != boot.fat_type || fresh_boot.total_sectors() != boot.total_sectors() {
        return Err(Error::Operation(
            "el volumen FAT cambió mientras se preparaba la conversión; reintenta la operación"
                .into(),
        ));
    }

    let rough_clusters = fresh_boot
        .cluster_count_for_total(new_total_sectors)
        .ok_or_else(|| {
            Error::Operation(
                "el tamaño nuevo es demasiado pequeño para el sistema de archivos".into(),
            )
        })?;
    if rough_clusters == 0 {
        return Err(Error::Operation(
            "el tamaño nuevo es demasiado pequeño para el sistema de archivos".into(),
        ));
    }
    let root_entries_required = if fresh_boot.fat_type == fs::fat::FatType::Fat32 {
        Some(fs::fat_convert::required_fixed_root_entries(
            &mut device,
            partition_offset_bytes,
            &fresh_boot,
        )?)
    } else {
        None
    };
    let candidates: Vec<fs::fat::FatType> = match fresh_boot.fat_type {
        fs::fat::FatType::Fat32 => {
            if rough_clusters >= 4085 {
                vec![fs::fat::FatType::Fat16, fs::fat::FatType::Fat12]
            } else {
                vec![fs::fat::FatType::Fat12, fs::fat::FatType::Fat16]
            }
        }
        fs::fat::FatType::Fat16 => vec![fs::fat::FatType::Fat12],
        fs::fat::FatType::Fat12 => {
            return Err(Error::Unsupported(
                "un volumen FAT12 no puede convertirse a un tipo FAT inferior".into(),
            ));
        }
    };
    let mut selected = None;
    let mut last_error = None;
    for target in candidates {
        match fs::fat_convert::compute_downward_conversion_geometry(
            &fresh_bytes,
            &fresh_boot,
            new_total_sectors,
            target,
            root_entries_required.unwrap_or(0),
        ) {
            Ok(geometry) => {
                selected = Some(geometry);
                break;
            }
            Err(err) => last_error = Some(err),
        }
    }
    let mut geometry = selected.ok_or_else(|| {
        last_error.unwrap_or_else(|| {
            Error::Operation("no se encontró una geometría FAT válida para el nuevo tamaño".into())
        })
    })?;

    // Phase 1: relocate allocated clusters of the tail using the current FAT layout.
    if let Some(plan) = fs::fat_relocate::plan_shrink_relocation(
        &mut device,
        partition_offset_bytes,
        geometry.new_cluster_count,
    )? {
        let plan_path = fs::fat_relocate::plan_path(&journal_path);
        fs::fat_relocate::save_relocation_plan(&plan_path, &plan)?;
        let relocation_result = {
            let mut relocation_progress = |done: u64, total: u64| {
                progress("relocating", done, total);
            };
            fs::fat_relocate::execute_relocation_with_progress(
                &mut device,
                &journal_path,
                &plan,
                &mut relocation_progress,
            )
        };
        if let Err(err) = relocation_result {
            if plan_path.exists() {
                return Err(Error::Operation(format!(
                    "{err}; quedó un plan de reubicación FAT pendiente que se reanudará en la próxima recuperación del disco"
                )));
            }
            return Err(err);
        }
    }

    progress("shrinking", 0, 0);
    // Reload the boot sector because tail relocation can move root_cluster.
    let refreshed_bytes = read_device_bytes(&mut device, partition_offset_bytes, 512)?;
    let refreshed_boot = fs::fat::parse_boot_sector(&refreshed_bytes)?;
    if refreshed_boot.fat_type != fresh_boot.fat_type
        || refreshed_boot.total_sectors() != fresh_boot.total_sectors()
    {
        return Err(Error::Operation(
            "el volumen FAT cambió durante la reubicación previa a la conversión".into(),
        ));
    }
    let recomputed = fs::fat_convert::compute_downward_conversion_geometry(
        &refreshed_bytes,
        &refreshed_boot,
        new_total_sectors,
        geometry.target_type,
        geometry.new_root_entry_count,
    )?;
    if recomputed.new_cluster_count != geometry.new_cluster_count
        || recomputed.new_fat_size != geometry.new_fat_size
        || recomputed.new_root_entry_count != geometry.new_root_entry_count
        || recomputed.new_data_start_sector != geometry.new_data_start_sector
    {
        return Err(Error::Operation(
            "la geometría de la conversión FAT cambió durante la reubicación".into(),
        ));
    }
    geometry = recomputed;

    // Phase 2: shift the retained data/root and apply the converted metadata.
    if let Err(err) = fs::fat_convert::execute_downward_conversion(
        &mut device,
        &journal_path,
        partition_offset_bytes,
        &geometry,
    ) {
        let (plan_path, _) = crate::grow_plan::plan_paths(&journal_path);
        if plan_path.exists() {
            return Err(Error::Operation(format!(
                "{err}; quedó un plan de conversión FAT pendiente que se reanudará en la próxima recuperación del disco"
            )));
        }
        return Err(err);
    }

    let shrink_bytes = i64::try_from(old_size_bytes - new_size_bytes)
        .map_err(|_| Error::Operation("el tamaño de la partición es demasiado grande".into()))?;
    let windows_partition_number = device
        .resolve_partition_number(partition_offset_bytes)
        .map_err(|err| {
            Error::Operation(format!(
                "no se pudo resolver el número de partición de Windows para la partición {partition_number}: {err}"
            ))
        })?;
    if let Err(err) = device.grow_partition(windows_partition_number, -shrink_bytes) {
        return Err(Error::Operation(format!(
            "el sistema de archivos se convirtió y redujo pero no se pudo actualizar la tabla de particiones: {err}; reintenta resize con el mismo tamaño para completar la reducción"
        )));
    }
    Ok(())
}

fn grow_fat_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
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
    let rough_clusters = new_total_sectors.saturating_sub(boot.data_start_sector())
        / sectors_per_cluster;
    let target_type = if rough_clusters < 4085 {
        fs::fat::FatType::Fat12
    } else if rough_clusters < 65525 {
        fs::fat::FatType::Fat16
    } else {
        fs::fat::FatType::Fat32
    };
    if target_type != boot.fat_type {
        return grow_convert_fat_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            boot_sector,
            boot,
            new_total_sectors,
            target_type,
        );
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
    let new_cluster_count =
        u32::try_from((new_total_sectors - final_data_start) / sectors_per_cluster)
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
        return Err(Error::Operation(format!(
            "el nuevo tamaño produce {new_cluster_count} clusters, incompatible con el tipo FAT {}",
            label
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
        let _ = crate::plan::recover_table_and_move(&mut device, &journal_path)?;
        if needs_extension {
            return extend_fat_tables_and_shift_data(
                &mut device,
                &journal_path,
                partition_offset_bytes,
                boot_sector,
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
                            return Err(Error::InvalidTable("sector FSInfo FAT32 inválido".into()));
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
        let journal_path = default_journal_path(disk_index);
        let (plan_path, _) = crate::grow_plan::plan_paths(&journal_path);
        if plan_path.exists() {
            return Err(Error::Operation(format!(
                "{err}; quedó un plan de crecimiento pendiente que se reanudará en la próxima recuperación del disco"
            )));
        }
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

fn fat_required_size_sectors(boot: &fs::fat::FatBootSector, cluster_count: u32) -> Result<u64> {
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
    let sectors = bytes.div_ceil(boot.bytes_per_sector as u64).max(1);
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

const JOURNAL_PATCH_CHUNK: usize = 4 * 1024 * 1024;

fn patch_journal_bytes(
    session: &mut WriteSession<'_>,
    abs_offset: u64,
    len: usize,
    transform: impl FnOnce(&mut [u8]) -> Result<()>,
) -> Result<()> {
    let dss = session.sector_size() as u64;
    let aligned_start = abs_offset / dss * dss;
    let within = (abs_offset - aligned_start) as usize;
    let total = (within + len).div_ceil(dss as usize) * dss as usize;
    let mut buffer = vec![0u8; total];
    session.read_at(aligned_start, &mut buffer)?;
    transform(&mut buffer[within..within + len])?;
    session.write_at(aligned_start, &buffer)
}

fn patch_journal_sector(
    session: &mut WriteSession<'_>,
    abs_offset: u64,
    transform: impl FnOnce(&mut [u8]) -> Result<()>,
) -> Result<()> {
    patch_journal_bytes(session, abs_offset, 512, transform)
}

fn journal_zero_range(session: &mut WriteSession<'_>, abs_offset: u64, len: u64) -> Result<()> {
    let mut pos = 0u64;
    while pos < len {
        let chunk = (len - pos).min(JOURNAL_PATCH_CHUNK as u64) as usize;
        patch_journal_bytes(session, abs_offset + pos, chunk, |buffer| {
            buffer.fill(0);
            Ok(())
        })?;
        pos += chunk as u64;
    }
    Ok(())
}

fn journal_copy_range(
    session: &mut WriteSession<'_>,
    src_offset: u64,
    dst_offset: u64,
    len: u64,
) -> Result<()> {
    let dss = session.sector_size() as u64;
    let mut pos = 0u64;
    while pos < len {
        let chunk = (len - pos).min(JOURNAL_PATCH_CHUNK as u64);
        let src = src_offset + pos;
        let aligned_start = src / dss * dss;
        let within = (src - aligned_start) as usize;
        let total = (within + chunk as usize).div_ceil(dss as usize) * dss as usize;
        let mut buffer = vec![0u8; total];
        session.read_at(aligned_start, &mut buffer)?;
        let payload = buffer[within..within + chunk as usize].to_vec();
        patch_journal_bytes(session, dst_offset + pos, chunk as usize, |out| {
            out.copy_from_slice(&payload);
            Ok(())
        })?;
        pos += chunk;
    }
    Ok(())
}

fn write_fat_extension_metadata(
    device: &mut dyn BlockDevice,
    journal_path: &std::path::Path,
    partition_offset: u64,
    old_boot_sector: &[u8; 512],
    new_fat_size: u64,
    new_total_sectors: u64,
    added_clusters: u32,
) -> Result<()> {
    let boot = fs::fat::parse_boot_sector(old_boot_sector)?;
    let bps = boot.bytes_per_sector as u64;
    let old_fat_size = boot.fat_size_sectors() as u64;
    let old_fat_bytes = old_fat_size
        .checked_mul(bps)
        .ok_or_else(|| Error::Unsupported("tabla FAT demasiado grande".into()))?;
    let new_fat_bytes = new_fat_size
        .checked_mul(bps)
        .ok_or_else(|| Error::Unsupported("tabla FAT demasiado grande".into()))?;
    if new_fat_bytes < old_fat_bytes {
        return Err(Error::InvalidTable(
            "la nueva tabla FAT sería más pequeña que la actual".into(),
        ));
    }

    if boot.fat_type == fs::fat::FatType::Fat32 {
        if let Some(backup_sector) = boot.backup_boot_sector_sector() {
            let sector = read_device_bytes(device, partition_offset + backup_sector * bps, 512)?;
            let backup = fs::fat::parse_boot_sector(&sector).map_err(|err| {
                Error::Operation(format!(
                    "sector de arranque de respaldo FAT32 inválido: {err}"
                ))
            })?;
            if !fs::fat::same_volume(&boot, &backup) {
                return Err(Error::Operation(
                    "el sector de arranque de respaldo FAT32 no coincide con el primario".into(),
                ));
            }
        }
        if boot.fsinfo_sector != 0 && boot.fsinfo_sector != 0xFFFF {
            let offset = partition_offset + boot.fsinfo_sector as u64 * bps;
            let sector = read_device_bytes(device, offset, 512)?;
            if fs::fat::parse_fsinfo(&sector).is_none() {
                return Err(Error::InvalidTable("sector FSInfo FAT32 inválido".into()));
            }
        }
    }

    let source_fat_offset = partition_offset + boot.reserved_sectors as u64 * bps;
    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    for copy in 0..boot.num_fats as u64 {
        let offset = partition_offset + (boot.reserved_sectors as u64 + copy * new_fat_size) * bps;
        if copy == 0 {
            journal_zero_range(
                &mut session,
                offset + old_fat_bytes,
                new_fat_bytes - old_fat_bytes,
            )?;
        } else {
            journal_copy_range(&mut session, source_fat_offset, offset, old_fat_bytes)?;
            journal_zero_range(
                &mut session,
                offset + old_fat_bytes,
                new_fat_bytes - old_fat_bytes,
            )?;
        }
    }
    let new_fat_size_u32 = u32::try_from(new_fat_size)
        .map_err(|_| Error::Unsupported("tabla FAT fuera de rango".into()))?;

    if boot.fat_type == fs::fat::FatType::Fat32 {
        if let Some(backup_sector) = boot.backup_boot_sector_sector() {
            let offset = partition_offset + backup_sector * bps;
            patch_journal_sector(&mut session, offset, |sector| {
                let backup = fs::fat::parse_boot_sector(sector).map_err(|err| {
                    Error::Operation(format!(
                        "sector de arranque de respaldo FAT32 inválido: {err}"
                    ))
                })?;
                if !fs::fat::same_volume(&boot, &backup) {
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
            let offset = partition_offset + fsinfo_sector as u64 * bps;
            patch_journal_sector(&mut session, offset, |sector| {
                if fs::fat::parse_fsinfo(sector).is_none() {
                    return Err(Error::InvalidTable("sector FSInfo FAT32 inválido".into()));
                }
                fs::fat::update_fsinfo_after_grow(sector, added_clusters)
            })?;
        }
        if let Some(backup_sector) = boot.backup_boot_sector_sector() {
            let backup_fsinfo_sector = backup_sector + 1;
            if backup_fsinfo_sector < boot.reserved_sectors as u64
                && backup_fsinfo_sector != fsinfo_sector as u64
            {
                let offset = partition_offset + backup_fsinfo_sector * bps;
                patch_journal_sector(&mut session, offset, |sector| {
                    if fs::fat::parse_fsinfo(sector).is_some() {
                        fs::fat::update_fsinfo_after_grow(sector, added_clusters)?;
                    }
                    Ok(())
                })?;
            }
        }
    }

    patch_journal_sector(&mut session, partition_offset, |sector| {
        let primary = fs::fat::parse_boot_sector(sector)?;
        if primary.volume_id != boot.volume_id || primary.total_sectors() != boot.total_sectors() {
            return Err(Error::Operation(
                "el sector de arranque FAT cambió mientras se preparaba la operación".into(),
            ));
        }
        fs::fat::set_total_sectors(sector, new_total_sectors)?;
        fs::fat::set_fat_size(sector, new_fat_size_u32)
    })?;
    session.commit()
}

#[allow(clippy::too_many_arguments)]
fn extend_fat_tables_and_shift_data(
    device: &mut dyn BlockDevice,
    journal_path: &std::path::Path,
    partition_offset_bytes: u64,
    boot_sector: &[u8],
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
    let reserved = boot.reserved_sectors as u64;
    let num_fats = boot.num_fats as u64;
    let root_dir_sectors = boot.root_dir_sectors() as u64;
    // The fixed FAT12/16 root directory sits right after the FAT copies and
    // moves together with the data region when the FAT copies grow.
    let old_region_start = reserved + num_fats * old_fat_size;
    let new_region_start = reserved + num_fats * new_fat_size;
    let old_data_offset = partition_offset_bytes
        .checked_add(
            old_region_start
                .checked_mul(bps)
                .ok_or_else(|| Error::Operation("offset de datos FAT desbordado".into()))?,
        )
        .ok_or_else(|| Error::Operation("offset de datos FAT desbordado".into()))?;
    let new_data_offset = partition_offset_bytes
        .checked_add(
            new_region_start
                .checked_mul(bps)
                .ok_or_else(|| Error::Operation("offset de datos FAT desbordado".into()))?,
        )
        .ok_or_else(|| Error::Operation("offset de datos FAT desbordado".into()))?;
    let copy_bytes = root_dir_sectors
        .checked_add(
            (old_cluster_count as u64)
                .checked_mul(sector_count)
                .ok_or_else(|| {
                    Error::Operation("tamaño de la región de datos FAT desbordado".into())
                })?,
        )
        .and_then(|sectors| sectors.checked_mul(bps))
        .ok_or_else(|| Error::Operation("tamaño de la región de datos FAT desbordado".into()))?;
    if boot_sector.len() < 512 {
        return Err(Error::InvalidTable("FAT boot sector is too small".into()));
    }
    let mut old_boot_sector = [0u8; 512];
    old_boot_sector.copy_from_slice(&boot_sector[..512]);

    let (plan_path, chunk_path) = crate::grow_plan::plan_paths(journal_path);
    let _ = std::fs::remove_file(&chunk_path);
    let chunk_size = ((4 * 1024 * 1024) / dss).max(1) * dss;
    let mut plan = crate::grow_plan::GrowPlan::new_fat(
        partition_offset_bytes,
        old_data_offset,
        new_data_offset,
        copy_bytes,
        chunk_size,
        u32::try_from(old_fat_size)
            .map_err(|_| Error::Unsupported("FAT antigua fuera de rango".into()))?,
        u32::try_from(new_fat_size)
            .map_err(|_| Error::Unsupported("tabla FAT fuera de rango".into()))?,
        new_total_sectors,
        added_clusters,
        old_boot_sector,
    )?;
    plan.save_atomic(&plan_path)?;
    crate::grow_plan::run_shift_copy(device, &mut plan, &plan_path, &chunk_path)?;
    write_fat_extension_metadata(
        device,
        journal_path,
        partition_offset_bytes,
        &plan.old_boot_sector,
        new_fat_size,
        new_total_sectors,
        added_clusters,
    )?;
    crate::grow_plan::remove_plan_files(journal_path);
    Ok(())
}

pub fn recover_grow_plan(
    device: &mut dyn BlockDevice,
    journal_path: &std::path::Path,
) -> Result<bool> {
    let (plan_path, chunk_path) = crate::grow_plan::plan_paths(journal_path);
    if !plan_path.exists() {
        return Ok(false);
    }
    let mut plan = crate::grow_plan::GrowPlan::load(&plan_path)?;
    match plan.kind {
        crate::grow_plan::PlanKind::Fat => {
            let boot_sector = read_device_bytes(device, plan.partition_offset, 512)?;
            let current = fs::fat::parse_boot_sector(&boot_sector)?;
            let old_boot = fs::fat::parse_boot_sector(&plan.old_boot_sector)?;
            if current.total_sectors() == plan.new_total_sectors
                && current.fat_size_sectors() == plan.new_fat_size
            {
                crate::grow_plan::remove_plan_files(journal_path);
                return Ok(true);
            }
            if current.total_sectors() != old_boot.total_sectors()
                || current.fat_size_sectors() != plan.old_fat_size
            {
                return Err(Error::InvalidTable(
                    "el sector de arranque FAT no coincide con el plan de extensión pendiente"
                        .into(),
                ));
            }
            crate::grow_plan::run_shift_copy(device, &mut plan, &plan_path, &chunk_path)?;
            write_fat_extension_metadata(
                device,
                journal_path,
                plan.partition_offset,
                &plan.old_boot_sector,
                plan.new_fat_size as u64,
                plan.new_total_sectors,
                plan.added_clusters,
            )?;
        }
        crate::grow_plan::PlanKind::Exfat => {
            recover_exfat_grow_plan_impl(device, journal_path, &mut plan, &plan_path, &chunk_path)?;
        }
        crate::grow_plan::PlanKind::FatConvert => {
            fs::fat_convert::recover_conversion_plan(
                device,
                journal_path,
                &mut plan,
                &plan_path,
                &chunk_path,
            )?;
        }
    }
    crate::grow_plan::remove_plan_files(journal_path);
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn grow_convert_fat_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
    boot: &fs::fat::FatBootSector,
    new_total_sectors: u64,
    target_type: fs::fat::FatType,
) -> Result<()> {
    let geometry = fs::fat_convert::compute_conversion_geometry(
        boot_sector,
        boot,
        new_total_sectors,
        target_type,
    )?;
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
        let _ = crate::plan::recover_table_and_move(&mut device, &journal_path)?;
        fs::fat_convert::execute_conversion(
            &mut device,
            &journal_path,
            partition_offset_bytes,
            &geometry,
        )
    })();
    if let Err(err) = metadata_result {
        let journal_path = default_journal_path(disk_index);
        let (plan_path, _) = crate::grow_plan::plan_paths(&journal_path);
        if plan_path.exists() {
            return Err(Error::Operation(format!(
                "{err}; quedó un plan de conversión FAT pendiente que se reanudará en la próxima recuperación del disco"
            )));
        }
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
    let old_capacity_entries = fat_capacity_bytes / 4;
    // Entries beyond the existing FAT capacity live in the extended, zeroed
    // part of the FAT table and are free by construction.
    if first_cluster as u64 >= old_capacity_entries {
        return Ok(());
    }
    let capped_last = (last_cluster as u64).min(old_capacity_entries - 1) as u32;
    let start_byte = first_cluster as u64 * 4;
    let end_byte = (capped_last as u64 + 1) * 4;
    let fat_index = exfat_active_fat_index(boot);
    let fat_start = partition_offset_bytes
        + (boot.fat_offset as u64 + fat_index * boot.fat_length as u64) * bps;
    let chunk_limit = 1024 * 1024u64;
    let mut position = start_byte;
    while position < end_byte {
        let chunk_len = (end_byte - position).min(chunk_limit) as usize;
        let bytes = read_device_bytes(device, fat_start + position, chunk_len)?;
        for (offset, entry) in bytes.as_chunks::<4>().0.iter().enumerate() {
            let value = u32::from_le_bytes(*entry);
            if value != 0 {
                let cluster = first_cluster as u64 + (position - start_byte) / 4 + offset as u64;
                return Err(Error::Operation(format!(
                    "la entrada FAT del cluster {cluster} no está libre; no se puede ampliar el volumen"
                )));
            }
        }
        position += chunk_len as u64;
    }
    Ok(())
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

#[derive(Debug, Clone, Copy)]
struct ExfatGrowGeometry {
    new_total_sectors: u64,
    new_cluster_count: u32,
    new_fat_length: u32,
    new_heap_offset: u32,
}

fn solve_exfat_grow_geometry(
    boot: &fs::exfat::ExfatBootSector,
    new_total_sectors: u64,
) -> Result<ExfatGrowGeometry> {
    let bps = boot.bytes_per_sector() as u64;
    let spc = boot.sectors_per_cluster() as u64;
    let num_fats = boot.number_of_fats as u64;
    let fat_offset = boot.fat_offset as u64;
    let old_fat_length = boot.fat_length as u64;
    let old_heap_offset = boot.cluster_heap_offset as u64;
    let old_cluster_count = boot.cluster_count;
    if new_total_sectors <= old_heap_offset {
        return Err(Error::Operation(
            "el tamaño nuevo es demasiado pequeño para el volumen exFAT".into(),
        ));
    }

    let mut new_fat_length = old_fat_length;
    let mut new_heap_offset = old_heap_offset;
    let mut new_cluster_count: Option<u32> = None;
    for _ in 0..64 {
        if new_total_sectors <= new_heap_offset {
            return Err(Error::Operation(
                "el tamaño nuevo es demasiado pequeño para el volumen exFAT".into(),
            ));
        }
        let clusters = (new_total_sectors - new_heap_offset) / spc;
        if clusters == 0 {
            return Err(Error::Operation(
                "el tamaño nuevo es demasiado pequeño para el volumen exFAT".into(),
            ));
        }
        let clusters_u32 = u32::try_from(clusters)
            .map_err(|_| Error::Operation("demasiados clusters para el volumen exFAT".into()))?;
        let entries = clusters_u32 as u64 + 2;
        let required = (entries * 4).div_ceil(bps).max(1);
        if required <= new_fat_length {
            new_cluster_count = Some(clusters_u32);
            break;
        }
        new_fat_length = required;
        let fat_end = fat_offset + num_fats * required;
        if fat_end <= new_heap_offset {
            // The existing gap between the FAT and the cluster heap is large
            // enough; the heap stays in place.
            continue;
        }
        let mut shifted = fat_end;
        let rem = shifted % spc;
        if rem != 0 {
            shifted += spc - rem;
        }
        new_heap_offset = shifted;
        if new_fat_length > u32::MAX as u64 || new_heap_offset > u32::MAX as u64 {
            return Err(Error::Unsupported("geometría exFAT fuera de rango".into()));
        }
    }
    let Some(new_cluster_count) = new_cluster_count else {
        return Err(Error::Operation(
            "no se pudo calcular la geometría exFAT para el nuevo tamaño".into(),
        ));
    };
    if new_cluster_count < old_cluster_count {
        return Err(Error::Operation(
            "el crecimiento es demasiado pequeño para extender la FAT exFAT y conservar los clusters actuales"
                .into(),
        ));
    }
    let new_fat_length = u32::try_from(new_fat_length)
        .map_err(|_| Error::Unsupported("tabla FAT exFAT fuera de rango".into()))?;
    let new_heap_offset = u32::try_from(new_heap_offset)
        .map_err(|_| Error::Unsupported("cluster heap exFAT fuera de rango".into()))?;
    let fat_end = fat_offset + num_fats * new_fat_length as u64;
    if fat_end > new_heap_offset as u64 {
        return Err(Error::InvalidTable(
            "la geometría exFAT calculada superpone la FAT y el cluster heap".into(),
        ));
    }
    Ok(ExfatGrowGeometry {
        new_total_sectors,
        new_cluster_count,
        new_fat_length,
        new_heap_offset,
    })
}

fn exfat_bitmap_chain_length(
    device: &mut dyn BlockDevice,
    partition_offset_bytes: u64,
    boot: &fs::exfat::ExfatBootSector,
    first_cluster: u32,
) -> Result<u32> {
    let mut cluster = first_cluster;
    let mut count = 0u32;
    loop {
        count += 1;
        if count > boot.cluster_count {
            return Err(Error::InvalidTable(
                "exFAT allocation bitmap cluster chain loops".into(),
            ));
        }
        match exfat_fat_next(device, partition_offset_bytes, boot, cluster)? {
            Some(next) => cluster = next,
            None => break,
        }
    }
    Ok(count)
}

fn journal_write_bytes(session: &mut WriteSession<'_>, abs_offset: u64, data: &[u8]) -> Result<()> {
    for (index, chunk) in data.chunks(JOURNAL_PATCH_CHUNK).enumerate() {
        let offset = abs_offset + (index * JOURNAL_PATCH_CHUNK) as u64;
        patch_journal_bytes(session, offset, chunk.len(), |buffer| {
            buffer.copy_from_slice(chunk);
            Ok(())
        })?;
    }
    Ok(())
}

fn write_exfat_grow_metadata(
    device: &mut dyn BlockDevice,
    journal_path: &std::path::Path,
    partition_offset: u64,
    old_boot_sector: &[u8; 512],
    new_fat_length: u32,
    new_heap_offset: u32,
    new_total_sectors: u64,
) -> Result<()> {
    let old_boot = fs::exfat::parse_boot_sector(old_boot_sector)?;
    let bps = old_boot.bytes_per_sector() as u64;
    let cluster_size = old_boot.cluster_size_bytes();
    let old_fat_length = old_boot.fat_length;
    let old_heap_offset = old_boot.cluster_heap_offset;
    let old_cluster_count = old_boot.cluster_count;
    if new_fat_length < old_fat_length || new_heap_offset < old_heap_offset {
        return Err(Error::InvalidTable(
            "geometría exFAT de crecimiento inválida".into(),
        ));
    }
    let mut new_boot = old_boot.clone();
    new_boot.fat_length = new_fat_length;
    new_boot.cluster_heap_offset = new_heap_offset;
    new_boot.volume_length = new_total_sectors;
    let new_cluster_count = new_boot
        .cluster_count_for_volume_length(new_total_sectors)
        .ok_or_else(|| Error::Operation("tamaño de volumen exFAT inválido".into()))?;
    new_boot.cluster_count = new_cluster_count;
    if new_cluster_count < old_cluster_count {
        return Err(Error::Operation(
            "el nuevo tamaño reduce la cantidad de clusters exFAT".into(),
        ));
    }
    let required_fat_bytes = (new_cluster_count as u64 + 2) * 4;
    if required_fat_bytes > new_fat_length as u64 * bps {
        return Err(Error::InvalidTable(
            "la FAT exFAT extendida no cubre la nueva cantidad de clusters".into(),
        ));
    }
    if old_boot.fat_offset as u64 + old_boot.number_of_fats as u64 * new_fat_length as u64
        > new_heap_offset as u64
    {
        return Err(Error::InvalidTable(
            "la FAT exFAT extendida se superpone con el cluster heap".into(),
        ));
    }
    let heap_end =
        new_heap_offset as u64 + new_cluster_count as u64 * old_boot.sectors_per_cluster() as u64;
    if heap_end > new_total_sectors {
        return Err(Error::InvalidTable(
            "el cluster heap exFAT excede el nuevo tamaño del volumen".into(),
        ));
    }

    let region_len = 24 * bps as usize;
    let region = read_device_bytes(device, partition_offset, region_len)?;
    {
        let bps_usize = bps as usize;
        let (primary_region, backup_region) = region.split_at(12 * bps_usize);
        fs::exfat::verify_boot_region_checksum(primary_region, bps_usize)?;
        fs::exfat::verify_boot_region_checksum(backup_region, bps_usize)?;
        let primary = fs::exfat::parse_boot_sector(&primary_region[..512])?;
        let backup = fs::exfat::parse_boot_sector(&backup_region[..512]).map_err(|err| {
            Error::Operation(format!(
                "sector de arranque de respaldo exFAT inválido: {err}"
            ))
        })?;
        if !fs::exfat::same_volume(&primary, &backup) {
            return Err(Error::Operation(
                "el sector de arranque de respaldo exFAT no coincide con el primario".into(),
            ));
        }
        if primary.volume_length != old_boot.volume_length
            || primary.fat_length != old_boot.fat_length
            || primary.cluster_heap_offset != old_boot.cluster_heap_offset
            || primary.cluster_count != old_boot.cluster_count
            || primary.fat_offset != old_boot.fat_offset
            || primary.volume_serial != old_boot.volume_serial
        {
            return Err(Error::Operation(
                "el volumen exFAT cambió mientras se preparaba la operación".into(),
            ));
        }
    }

    // Root directory data already lives at the new heap location, while FAT
    // chains still use the old FAT layout until this transaction commits.
    let bitmaps =
        find_exfat_bitmaps_with_fat(device, partition_offset, &new_boot, &old_boot)?;
    let old_min_bytes = (old_cluster_count as u64).div_ceil(8);
    let new_bitmap_bytes = (new_cluster_count as u64)
        .div_ceil(8)
        .max(bitmaps.iter().map(|bitmap| bitmap.data_length).max().unwrap_or(0));
    let needed_bitmap_clusters = new_bitmap_bytes.div_ceil(cluster_size);
    let mut chain_infos: Vec<(ExfatBitmap, Vec<u32>, u64)> = Vec::with_capacity(bitmaps.len());
    let mut total_extra = 0u64;
    for bitmap in bitmaps {
        let mut chain = Vec::new();
        let mut cluster = bitmap.first_cluster;
        loop {
            chain.push(cluster);
            if chain.len() as u64 > old_cluster_count as u64 {
                return Err(Error::InvalidTable(
                    "exFAT allocation bitmap cluster chain loops".into(),
                ));
            }
            match exfat_fat_next(device, partition_offset, &old_boot, cluster)? {
                Some(next) => cluster = next,
                None => break,
            }
        }
        let chain_len = chain.len() as u64;
        let capacity = chain_len.checked_mul(cluster_size).ok_or_else(|| {
            Error::Operation("tamaño de la allocation bitmap exFAT desbordado".into())
        })?;
        if bitmap.data_length < old_min_bytes || bitmap.data_length > capacity {
            return Err(Error::InvalidTable(
                "el tamaño de la allocation bitmap exFAT no coincide con su cadena de clusters"
                    .into(),
            ));
        }
        let extra = needed_bitmap_clusters.saturating_sub(chain_len);
        total_extra = total_extra
            .checked_add(extra)
            .ok_or_else(|| Error::Operation("extensión de bitmaps exFAT desbordada".into()))?;
        chain_infos.push((bitmap, chain, extra));
    }
    let added_clusters = new_cluster_count as u64 - old_cluster_count as u64;
    if total_extra > added_clusters {
        return Err(Error::Operation(
            "el crecimiento es demasiado pequeño para extender las allocation bitmaps exFAT"
                .into(),
        ));
    }
    let first_extra_cluster = if total_extra > 0 {
        let value = new_cluster_count as u64 + 2 - total_extra;
        if value < old_cluster_count as u64 + 2 || value > new_cluster_count as u64 + 1 {
            return Err(Error::Operation(
                "los clusters para extender las allocation bitmaps exFAT están fuera de rango"
                    .into(),
            ));
        }
        Some(value as u32)
    } else {
        None
    };

    let mut fat_links: Vec<(u32, u32)> = Vec::new();
    let mut next_extra_cluster = first_extra_cluster.unwrap_or(0);
    for (_, chain, extra) in &mut chain_infos {
        if *extra > 0 {
            let mut last = *chain.last().unwrap();
            for _ in 0..*extra {
                let next_cluster = next_extra_cluster;
                next_extra_cluster += 1;
                fat_links.push((last, next_cluster));
                last = next_cluster;
                chain.push(next_cluster);
            }
            fat_links.push((last, 0xFFFF_FFFF));
        }
    }

    let affected_start = old_cluster_count as u64 / 8;
    let old_bit_mod = old_cluster_count as u64 % 8;
    let mut bitmap_writes = Vec::with_capacity(chain_infos.len());
    for (bitmap, chain, _) in chain_infos {
        let old_first_byte = if old_bit_mod != 0 {
            let cluster_index = (affected_start / cluster_size) as usize;
            let cluster_number = chain[cluster_index];
            let cluster_offset =
                exfat_cluster_abs_offset(partition_offset, &new_boot, cluster_number)?;
            let byte_offset = affected_start - cluster_index as u64 * cluster_size;
            read_device_bytes(device, cluster_offset + byte_offset, 1)?[0]
        } else {
            0
        };
        bitmap_writes.push((bitmap, chain, old_first_byte));
    }

    let active_fat_index = exfat_active_fat_index(&old_boot);
    let fat_base = partition_offset + old_boot.fat_offset as u64 * bps;
    let active_old_fat_start = fat_base + active_fat_index * old_fat_length as u64 * bps;
    let active_new_fat_start = fat_base + active_fat_index * new_fat_length as u64 * bps;
    let relocated_active_fat =
        if active_fat_index == 1 && new_fat_length > old_fat_length {
            let old_len = usize::try_from(old_fat_length as u64 * bps)
                .map_err(|_| Error::Unsupported("tabla FAT exFAT demasiado grande".into()))?;
            Some(read_device_bytes(device, active_old_fat_start, old_len)?)
        } else {
            None
        };

    let mut session = WriteSession::begin(device, Some(journal_path.to_path_buf()))?;
    if let Some(old_bytes) = relocated_active_fat {
        let new_len = usize::try_from(new_fat_length as u64 * bps)
            .map_err(|_| Error::Unsupported("tabla FAT exFAT demasiado grande".into()))?;
        let mut content = vec![0u8; new_len];
        content[..old_bytes.len()].copy_from_slice(&old_bytes);
        for (cluster, value) in &fat_links {
            let offset = *cluster as usize * 4;
            if offset + 4 > content.len() {
                return Err(Error::Operation(
                    "enlace de FAT exFAT fuera de la tabla extendida".into(),
                ));
            }
            content[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        journal_write_bytes(&mut session, active_new_fat_start, &content)?;
    } else {
        if active_fat_index == 0 && new_fat_length > old_fat_length {
            let fat_ext_start = fat_base + old_fat_length as u64 * bps;
            let fat_ext_len = (new_fat_length as u64 - old_fat_length as u64) * bps;
            journal_zero_range(&mut session, fat_ext_start, fat_ext_len)?;
        }
        for (cluster, value) in &fat_links {
            let offset = active_new_fat_start + *cluster as u64 * 4;
            patch_journal_bytes(&mut session, offset, 4, |buffer| {
                buffer.copy_from_slice(&value.to_le_bytes());
                Ok(())
            })?;
        }
    }

    let ext_bits =
        first_extra_cluster.map(|first_extra| (first_extra as u64 - 2, new_cluster_count as u64));
    for (bitmap, chain, old_first_byte) in &bitmap_writes {
        for (index, &cluster) in chain.iter().enumerate() {
            let global_start = index as u64 * cluster_size;
            let global_end = global_start + cluster_size;
            let range_start = affected_start.max(global_start);
            let range_end = new_bitmap_bytes.min(global_end);
            if range_start >= range_end {
                continue;
            }
            let cluster_offset = exfat_cluster_abs_offset(partition_offset, &new_boot, cluster)?;
            let mut bytes = vec![0u8; (range_end - range_start) as usize];
            if old_bit_mod != 0 && range_start == affected_start {
                bytes[0] = *old_first_byte & ((1u8 << old_bit_mod) - 1);
            }
            if let Some((ext_start, ext_end)) = ext_bits {
                let byte_bit_start = range_start * 8;
                let byte_bit_end = range_end * 8;
                let lo = ext_start.max(byte_bit_start);
                let hi = ext_end.min(byte_bit_end);
                for bit in lo..hi {
                    let byte_index = (bit / 8 - range_start) as usize;
                    bytes[byte_index] |= 1u8 << (bit % 8);
                }
            }
            let write_offset = cluster_offset + (range_start - global_start);
            journal_write_bytes(&mut session, write_offset, &bytes)?;
        }
        if bitmap.data_length != new_bitmap_bytes {
            patch_journal_bytes(&mut session, bitmap.entry_offset + 24, 8, |buffer| {
                buffer.copy_from_slice(&new_bitmap_bytes.to_le_bytes());
                Ok(())
            })?;
        }
    }

    patch_journal_bytes(&mut session, partition_offset, region_len, |region| {
        let bps_usize = bps as usize;
        let (primary_region, backup_region) = region.split_at_mut(12 * bps_usize);
        fs::exfat::verify_boot_region_checksum(primary_region, bps_usize)?;
        fs::exfat::verify_boot_region_checksum(backup_region, bps_usize)?;
        let primary = fs::exfat::parse_boot_sector(&primary_region[..512])?;
        let backup = fs::exfat::parse_boot_sector(&backup_region[..512]).map_err(|err| {
            Error::Operation(format!(
                "sector de arranque de respaldo exFAT inválido: {err}"
            ))
        })?;
        if !fs::exfat::same_volume(&primary, &backup) {
            return Err(Error::Operation(
                "el sector de arranque de respaldo exFAT no coincide con el primario".into(),
            ));
        }
        if primary.volume_length != old_boot.volume_length
            || primary.fat_length != old_boot.fat_length
            || primary.cluster_heap_offset != old_boot.cluster_heap_offset
            || primary.cluster_count != old_boot.cluster_count
            || primary.fat_offset != old_boot.fat_offset
            || primary.volume_serial != old_boot.volume_serial
        {
            return Err(Error::Operation(
                "el volumen exFAT cambió mientras se preparaba la operación".into(),
            ));
        }
        for sector in [&mut primary_region[..512], &mut backup_region[..512]] {
            fs::exfat::set_volume_length(sector, new_total_sectors)?;
            fs::exfat::set_fat_length(sector, new_fat_length)?;
            fs::exfat::set_cluster_heap_offset(sector, new_heap_offset)?;
            fs::exfat::set_cluster_count(sector, new_cluster_count)?;
        }
        fs::exfat::write_boot_region_checksum(primary_region, bps_usize)?;
        fs::exfat::write_boot_region_checksum(backup_region, bps_usize)?;
        Ok(())
    })?;
    session.commit()
}
#[allow(clippy::too_many_arguments)]
fn extend_exfat_volume(
    device: &mut dyn BlockDevice,
    journal_path: &std::path::Path,
    partition_offset_bytes: u64,
    boot_sector: &[u8],
    boot: &fs::exfat::ExfatBootSector,
    geometry: &ExfatGrowGeometry,
) -> Result<()> {
    if boot_sector.len() < 512 {
        return Err(Error::InvalidTable("exFAT boot sector is too small".into()));
    }
    let mut old_boot_sector = [0u8; 512];
    old_boot_sector.copy_from_slice(&boot_sector[..512]);
    if geometry.new_heap_offset != boot.cluster_heap_offset {
        let bps = boot.bytes_per_sector() as u64;
        let dss = device.sector_size() as u64;
        let old_data_offset = partition_offset_bytes
            .checked_add(
                (boot.cluster_heap_offset as u64)
                    .checked_mul(bps)
                    .ok_or_else(|| Error::Operation("offset del heap exFAT desbordado".into()))?,
            )
            .ok_or_else(|| Error::Operation("offset del heap exFAT desbordado".into()))?;
        let new_data_offset = partition_offset_bytes
            .checked_add(
                (geometry.new_heap_offset as u64)
                    .checked_mul(bps)
                    .ok_or_else(|| Error::Operation("offset del heap exFAT desbordado".into()))?,
            )
            .ok_or_else(|| Error::Operation("offset del heap exFAT desbordado".into()))?;
        let copy_bytes = (boot.cluster_count as u64)
            .checked_mul(boot.sectors_per_cluster() as u64)
            .and_then(|sectors| sectors.checked_mul(bps))
            .ok_or_else(|| Error::Operation("tamaño del heap exFAT desbordado".into()))?;
        let (plan_path, chunk_path) = crate::grow_plan::plan_paths(journal_path);
        let _ = std::fs::remove_file(&chunk_path);
        let chunk_size = ((4 * 1024 * 1024) / dss).max(1) * dss;
        let mut plan = crate::grow_plan::GrowPlan::new_exfat(
            partition_offset_bytes,
            old_data_offset,
            new_data_offset,
            copy_bytes,
            chunk_size,
            boot.fat_length,
            geometry.new_fat_length,
            geometry.new_heap_offset,
            geometry.new_total_sectors,
            old_boot_sector,
        )?;
        plan.save_atomic(&plan_path)?;
        crate::grow_plan::run_shift_copy(device, &mut plan, &plan_path, &chunk_path)?;
        write_exfat_grow_metadata(
            device,
            journal_path,
            partition_offset_bytes,
            &plan.old_boot_sector,
            geometry.new_fat_length,
            geometry.new_heap_offset,
            geometry.new_total_sectors,
        )?;
        crate::grow_plan::remove_plan_files(journal_path);
    } else {
        write_exfat_grow_metadata(
            device,
            journal_path,
            partition_offset_bytes,
            &old_boot_sector,
            geometry.new_fat_length,
            geometry.new_heap_offset,
            geometry.new_total_sectors,
        )?;
    }
    Ok(())
}

fn recover_exfat_grow_plan_impl(
    device: &mut dyn BlockDevice,
    journal_path: &std::path::Path,
    plan: &mut crate::grow_plan::GrowPlan,
    plan_path: &std::path::Path,
    chunk_path: &std::path::Path,
) -> Result<()> {
    let old_boot = fs::exfat::parse_boot_sector(&plan.old_boot_sector)?;
    let current_sector = read_device_bytes(device, plan.partition_offset, 512)?;
    let current = fs::exfat::parse_boot_sector(&current_sector)?;
    let mut target_boot = old_boot.clone();
    target_boot.fat_length = plan.new_fat_size;
    target_boot.cluster_heap_offset = plan.new_heap_offset;
    target_boot.volume_length = plan.new_total_sectors;
    let new_cluster_count = target_boot
        .cluster_count_for_volume_length(plan.new_total_sectors)
        .ok_or_else(|| Error::Operation("tamaño de volumen exFAT inválido".into()))?;
    target_boot.cluster_count = new_cluster_count;
    if current.volume_length == target_boot.volume_length
        && current.fat_length == target_boot.fat_length
        && current.cluster_heap_offset == target_boot.cluster_heap_offset
        && current.cluster_count == target_boot.cluster_count
    {
        return Ok(());
    }
    if current.volume_length != old_boot.volume_length
        || current.fat_length != old_boot.fat_length
        || current.cluster_heap_offset != old_boot.cluster_heap_offset
        || current.cluster_count != old_boot.cluster_count
        || current.fat_offset != old_boot.fat_offset
        || current.volume_serial != old_boot.volume_serial
    {
        return Err(Error::InvalidTable(
            "el sector de arranque exFAT no coincide con el plan de crecimiento pendiente".into(),
        ));
    }
    crate::grow_plan::run_shift_copy(device, plan, plan_path, chunk_path)?;
    write_exfat_grow_metadata(
        device,
        journal_path,
        plan.partition_offset,
        &plan.old_boot_sector,
        plan.new_fat_size,
        plan.new_heap_offset,
        plan.new_total_sectors,
    )?;
    Ok(())
}

fn grow_exfat_partition(
    disk_index: u32,
    partition_number: u32,
    partition_offset_bytes: u64,
    old_size_bytes: u64,
    new_size_bytes: u64,
    boot_sector: &[u8],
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
    let geometry = solve_exfat_grow_geometry(boot, new_total_sectors)?;
    let new_cluster_count = geometry.new_cluster_count;
    let cluster_size = boot.cluster_size_bytes();
    let (bitmaps, new_bitmap_bytes, total_extra_bitmap_clusters) = {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        let bitmaps = find_exfat_bitmaps(&mut reader, partition_offset_bytes, boot)?;
        let max_old_bitmap_bytes = bitmaps
            .iter()
            .map(|bitmap| bitmap.data_length)
            .max()
            .unwrap_or(0);
        let new_bitmap_bytes = (new_cluster_count as u64)
            .div_ceil(8)
            .max(max_old_bitmap_bytes);
        let needed_clusters = new_bitmap_bytes.div_ceil(cluster_size);
        let mut total_extra = 0u64;
        for bitmap in &bitmaps {
            let chain_len = exfat_bitmap_chain_length(
                &mut reader,
                partition_offset_bytes,
                boot,
                bitmap.first_cluster,
            )? as u64;
            let existing_capacity = chain_len.checked_mul(cluster_size).ok_or_else(|| {
                Error::Operation("tamaño de la allocation bitmap exFAT desbordado".into())
            })?;
            if bitmap.data_length > existing_capacity {
                return Err(Error::InvalidTable(
                    "el tamaño de la allocation bitmap exFAT no coincide con su cadena de clusters"
                        .into(),
                ));
            }
            let extra = needed_clusters.saturating_sub(chain_len);
            total_extra = total_extra
                .checked_add(extra)
                .ok_or_else(|| Error::Operation("extensión de bitmaps exFAT desbordada".into()))?;
        }
        if total_extra > 0 {
            let added_clusters = new_cluster_count as u64 - boot.cluster_count as u64;
            if total_extra > added_clusters {
                return Err(Error::Operation(
                    "el crecimiento es demasiado pequeño para extender las allocation bitmaps exFAT"
                        .into(),
                ));
            }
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
        (bitmaps, new_bitmap_bytes, total_extra)
    };

    let fat_extends = geometry.new_fat_length > boot.fat_length
        || geometry.new_heap_offset != boot.cluster_heap_offset;
    let needs_extension = fat_extends || total_extra_bitmap_clusters > 0;
    if needs_extension && fat_extends && new_cluster_count <= boot.cluster_count {
        return Err(Error::Operation(
            "el crecimiento es demasiado pequeño para extender la FAT exFAT y conservar los clusters actuales"
                    .into(),
        ));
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
        let _ = crate::plan::recover_table_and_move(&mut device, &journal_path)?;
        recover_grow_plan(&mut device, &journal_path)?;
        if needs_extension {
            return extend_exfat_volume(
                &mut device,
                &journal_path,
                partition_offset_bytes,
                boot_sector,
                boot,
                &geometry,
            );
        }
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

        for bitmap in &bitmaps {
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
        }

        if new_cluster_count > boot.cluster_count {
            for bitmap in &bitmaps {
                prepare_exfat_bitmap_clear_patches(
                    &mut device,
                    partition_offset_bytes,
                    boot,
                    bitmap,
                    boot.cluster_count,
                    new_cluster_count,
                    &mut originals,
                    &mut patches,
                )?;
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
        let journal_path = default_journal_path(disk_index);
        let (plan_path, _) = crate::grow_plan::plan_paths(&journal_path);
        if plan_path.exists() {
            return Err(Error::Operation(format!(
                "{err}; quedó un plan de crecimiento pendiente que se reanudará en la próxima recuperación del disco"
            )));
        }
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
            let (records, moved) =
                crate::plan::recover_table_and_move(&mut device, &path)?;
            let grew = recover_grow_plan(&mut device, &path)?;
            let relocated = fs::fat_relocate::recover_fat_relocation_plan(&mut device, &path)?;
            Ok(records + usize::from(moved) + usize::from(grew) + usize::from(relocated))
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
    let undo_path = crate::plan::undo_journal_path(&path);
    let (grow_path, _) = crate::grow_plan::plan_paths(&path);
    let relocation_path = fs::fat_relocate::plan_path(&path);
    if !path.exists()
        && !undo_path.exists()
        && !move_path.exists()
        && !grow_path.exists()
        && !relocation_path.exists()
    {
        return Ok(0);
    }
    let mut device = PhysicalDiskDevice::open(disk_index)?;
    let (restored, moved) = crate::plan::recover_table_and_move(&mut device, &path)?;
    let grew = recover_grow_plan(&mut device, &path)?;
    let relocated = fs::fat_relocate::recover_fat_relocation_plan(&mut device, &path)?;
    device.release_volume_locks();
    let _ = device.update_properties();
    Ok(restored + usize::from(moved) + usize::from(grew) + usize::from(relocated))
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

    match crate::fs::format::format_volume(&volume.path, fs_name, label, quick, 0, force_dismount) {
        Ok(()) => Ok(closed_apps),
        Err(err) => {
            let mut message = err.to_string();
            if message.contains("bloquear")
                && let Ok(holders) = crate::fs::handles::list_volume_handle_holders(&volume.path)
                && !holders.is_empty()
            {
                message.push_str(&format!(
                    "; procesos que usan el volumen: {} (puedes usar --close-handles o cerrarlos manualmente)",
                    holders.join(", ")
                ));
            }
            Err(Error::Operation(message))
        }
    }
}
fn find_volume_for_partition(disk_index: u32, partition_number: u32) -> Result<VolumeInfo> {
    let partition_offset = {
        let mut reader = PhysicalDiskDevice::open_read_only(disk_index)?;
        let sector_size = reader.sector_size();
        let table = TableModel::read_from(&mut reader)?;
        table
            .partitions(sector_size)
            .into_iter()
            .find(|partition| partition.number == partition_number)
            .ok_or_else(|| Error::Operation(format!("la partición {partition_number} no existe")))?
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::ImageDevice;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("partwin-service-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!(
            "{name}-{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn synthetic_exfat_boot(
        volume_length: u64,
        fat_length: u32,
        heap_offset: u32,
        cluster_count: u32,
    ) -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        sector[3..11].copy_from_slice(b"EXFAT   ");
        sector[0x48..0x50].copy_from_slice(&volume_length.to_le_bytes());
        sector[0x50..0x54].copy_from_slice(&24u32.to_le_bytes());
        sector[0x54..0x58].copy_from_slice(&fat_length.to_le_bytes());
        sector[0x58..0x5C].copy_from_slice(&heap_offset.to_le_bytes());
        sector[0x5C..0x60].copy_from_slice(&cluster_count.to_le_bytes());
        sector[0x60..0x64].copy_from_slice(&2u32.to_le_bytes());
        sector[0x64..0x68].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        sector[0x6C] = 9;
        sector[0x6D] = 0;
        sector[0x6E] = 1;
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        sector
    }

    fn synthetic_exfat_region(boot: &[u8; 512]) -> Vec<u8> {
        let mut region = vec![0u8; 12 * 512];
        region[..512].copy_from_slice(boot);
        fs::exfat::write_boot_region_checksum(&mut region, 512).unwrap();
        region
    }

    fn exfat_pattern(cluster: u32, index: usize) -> u8 {
        ((cluster as usize * 31 + index * 17 + 7) % 251) as u8
    }

    struct ExfatFixture {
        image_path: std::path::PathBuf,
        journal_path: std::path::PathBuf,
        old_boot_bytes: [u8; 512],
        geometry: ExfatGrowGeometry,
        data: Vec<u8>,
        old_clusters: u32,
        old_fat_length: u32,
        old_heap_offset: u32,
    }

    fn create_exfat_fixture(name: &str) -> (ImageDevice, ExfatFixture) {
        let bps = 512u64;
        let old_clusters = 4100u32;
        let old_fat_length = 33u32;
        let fat_offset = 24u64;
        let old_heap_offset = 57u32;
        let old_volume_length = old_heap_offset as u64 + old_clusters as u64;
        let old_boot_bytes = synthetic_exfat_boot(
            old_volume_length,
            old_fat_length,
            old_heap_offset,
            old_clusters,
        );
        let old_boot = fs::exfat::parse_boot_sector(&old_boot_bytes).unwrap();
        let geometry = solve_exfat_grow_geometry(&old_boot, 8389).unwrap();
        let image_path = temp_path(&format!("{name}.img"));
        let journal_path = temp_path(&format!("{name}.journal"));
        let mut device = ImageDevice::create(&image_path, 8 * 1024 * 1024, 512).unwrap();

        let region = synthetic_exfat_region(&old_boot_bytes);
        device.write_at(0, &region).unwrap();
        device.write_at(12 * bps, &region).unwrap();
        let mut fat = vec![0u8; old_fat_length as usize * bps as usize];
        fat[0..4].copy_from_slice(&0xFFFF_FFF8u32.to_le_bytes());
        fat[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        for (cluster, value) in [(2u32, 0xFFFF_FFFFu32), (3, 4), (4, 0xFFFF_FFFF)] {
            let offset = cluster as usize * 4;
            fat[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        device.write_at(fat_offset * bps, &fat).unwrap();

        let heap_offset = old_heap_offset as u64 * bps;
        let mut root = vec![0u8; bps as usize];
        root[0] = 0x81;
        root[20..24].copy_from_slice(&3u32.to_le_bytes());
        root[24..32].copy_from_slice(&513u64.to_le_bytes());
        device.write_at(heap_offset, &root).unwrap();
        let mut bitmap_first = vec![0u8; bps as usize];
        bitmap_first[0] = 0x07;
        device.write_at(heap_offset + bps, &bitmap_first).unwrap();
        device
            .write_at(heap_offset + 2 * bps, &vec![0u8; bps as usize])
            .unwrap();
        let mut data = vec![0u8; (old_clusters as usize - 3) * bps as usize];
        for (cluster_index, cluster) in (5u32..=old_clusters + 1).enumerate() {
            for index in 0..bps as usize {
                data[cluster_index * bps as usize + index] = exfat_pattern(cluster, index);
            }
        }
        device.write_at(heap_offset + 3 * bps, &data).unwrap();
        (
            device,
            ExfatFixture {
                image_path,
                journal_path,
                old_boot_bytes,
                geometry,
                data,
                old_clusters,
                old_fat_length,
                old_heap_offset,
            },
        )
    }

    #[test]
    fn recovers_exfat_grow_plan_after_partial_copy() {
        let (mut device, fixture) = create_exfat_fixture("exfat-recover");
        let bps = 512u64;
        let chunk_size = 512 * 512u64;
        let mut plan = crate::grow_plan::GrowPlan::new_exfat(
            0,
            fixture.old_heap_offset as u64 * bps,
            fixture.geometry.new_heap_offset as u64 * bps,
            fixture.old_clusters as u64 * bps,
            chunk_size,
            fixture.old_fat_length,
            fixture.geometry.new_fat_length,
            fixture.geometry.new_heap_offset,
            fixture.geometry.new_total_sectors,
            fixture.old_boot_bytes,
        )
        .unwrap();
        let (plan_path, _) = crate::grow_plan::plan_paths(&fixture.journal_path);
        let copied_chunks = 4u64;
        for index in 0..copied_chunks {
            let end = plan.copy_bytes - index * plan.chunk_size;
            let start = end.saturating_sub(plan.chunk_size);
            let len = end - start;
            let mut buffer = vec![0u8; len as usize];
            device
                .read_at(plan.old_data_offset + start, &mut buffer)
                .unwrap();
            device
                .write_at(plan.new_data_offset + start, &buffer)
                .unwrap();
        }
        plan.next_chunk = copied_chunks;
        plan.save_atomic(&plan_path).unwrap();
        drop(device);

        let mut device = ImageDevice::open(&fixture.image_path, 512).unwrap();
        assert!(recover_grow_plan(&mut device, &fixture.journal_path).unwrap());
        assert!(!plan_path.exists());
        assert!(!fixture.journal_path.exists());

        let mut boot_bytes = vec![0u8; 512];
        device.read_at(0, &mut boot_bytes).unwrap();
        let boot = fs::exfat::parse_boot_sector(&boot_bytes).unwrap();
        assert_eq!(boot.volume_length, fixture.geometry.new_total_sectors);
        assert_eq!(boot.fat_length, fixture.geometry.new_fat_length);
        assert_eq!(boot.cluster_heap_offset, fixture.geometry.new_heap_offset);
        assert_eq!(boot.cluster_count, fixture.geometry.new_cluster_count);

        let new_heap = fixture.geometry.new_heap_offset as u64 * bps;
        let mut root = vec![0u8; bps as usize];
        device.read_at(new_heap, &mut root).unwrap();
        assert_eq!(u64::from_le_bytes(root[24..32].try_into().unwrap()), 1038);
        let mut bitmap_extra = vec![0u8; bps as usize];
        device
            .read_at(new_heap + (8300 - 2) * bps, &mut bitmap_extra)
            .unwrap();
        assert_eq!(bitmap_extra[13], 0x04);
        let mut new_data = vec![0u8; fixture.data.len()];
        device.read_at(new_heap + 3 * bps, &mut new_data).unwrap();
        assert_eq!(new_data, fixture.data);

        drop(device);
        let _ = std::fs::remove_file(&fixture.journal_path);
        let _ = std::fs::remove_file(&fixture.image_path);
    }

    #[test]
    fn exfat_grow_extends_fat_and_bitmap_and_shifts_heap() {
        let image_path = temp_path("exfat-grow.img");
        let journal_path = temp_path("exfat-grow.journal");
        let image_size = 8 * 1024 * 1024u64;
        let bps = 512u64;
        let old_clusters = 4100u32;
        let old_fat_length = 33u32;
        let fat_offset = 24u64;
        let old_heap_offset = 57u32;
        let old_volume_length = old_heap_offset as u64 + old_clusters as u64;
        let old_boot_bytes = synthetic_exfat_boot(
            old_volume_length,
            old_fat_length,
            old_heap_offset,
            old_clusters,
        );
        let old_boot = fs::exfat::parse_boot_sector(&old_boot_bytes).unwrap();
        let mut device = ImageDevice::create(&image_path, image_size, 512).unwrap();

        let region = synthetic_exfat_region(&old_boot_bytes);
        device.write_at(0, &region).unwrap();
        device.write_at(12 * bps, &region).unwrap();

        let mut fat = vec![0u8; old_fat_length as usize * bps as usize];
        fat[0..4].copy_from_slice(&0xFFFF_FFF8u32.to_le_bytes());
        fat[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        for (cluster, value) in [(2u32, 0xFFFF_FFFFu32), (3, 4), (4, 0xFFFF_FFFF)] {
            let offset = cluster as usize * 4;
            fat[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        device.write_at(fat_offset * bps, &fat).unwrap();

        let heap_offset = old_heap_offset as u64 * bps;
        let mut root = vec![0u8; bps as usize];
        root[0] = 0x81;
        root[20..24].copy_from_slice(&3u32.to_le_bytes());
        root[24..32].copy_from_slice(&513u64.to_le_bytes());
        device.write_at(heap_offset, &root).unwrap();

        let mut bitmap_first = vec![0u8; bps as usize];
        bitmap_first[0] = 0x07;
        device.write_at(heap_offset + bps, &bitmap_first).unwrap();
        device
            .write_at(heap_offset + 2 * bps, &vec![0u8; bps as usize])
            .unwrap();

        let mut data = vec![0u8; (old_clusters as usize - 3) * bps as usize];
        for (cluster_index, cluster) in (5u32..=old_clusters + 1).enumerate() {
            for index in 0..bps as usize {
                data[cluster_index * bps as usize + index] = exfat_pattern(cluster, index);
            }
        }
        device.write_at(heap_offset + 3 * bps, &data).unwrap();

        let new_total_sectors = 8389u64;
        let geometry = solve_exfat_grow_geometry(&old_boot, new_total_sectors).unwrap();
        assert_eq!(geometry.new_cluster_count, 8299);
        assert_eq!(geometry.new_fat_length, 66);
        assert_eq!(geometry.new_heap_offset, 90);

        extend_exfat_volume(
            &mut device,
            &journal_path,
            0,
            &old_boot_bytes,
            &old_boot,
            &geometry,
        )
        .unwrap();
        let (plan_path, _) = crate::grow_plan::plan_paths(&journal_path);
        assert!(!plan_path.exists());
        assert!(!journal_path.exists());

        let mut new_region = vec![0u8; 24 * 512];
        device.read_at(0, &mut new_region).unwrap();
        let bps_usize = 512;
        let (primary_region, backup_region) = new_region.split_at(12 * bps_usize);
        fs::exfat::verify_boot_region_checksum(primary_region, bps_usize).unwrap();
        fs::exfat::verify_boot_region_checksum(backup_region, bps_usize).unwrap();
        let primary = fs::exfat::parse_boot_sector(primary_region).unwrap();
        let backup = fs::exfat::parse_boot_sector(backup_region).unwrap();
        assert!(fs::exfat::same_volume(&primary, &backup));
        assert_eq!(primary.volume_length, new_total_sectors);
        assert_eq!(primary.fat_length, geometry.new_fat_length);
        assert_eq!(primary.cluster_heap_offset, geometry.new_heap_offset);
        assert_eq!(primary.cluster_count, geometry.new_cluster_count);
        assert_eq!(backup.volume_length, new_total_sectors);

        let new_heap = geometry.new_heap_offset as u64 * bps;
        let mut new_root = vec![0u8; bps as usize];
        device.read_at(new_heap, &mut new_root).unwrap();
        assert_eq!(new_root[0], 0x81);
        assert_eq!(u32::from_le_bytes(new_root[20..24].try_into().unwrap()), 3);
        assert_eq!(
            u64::from_le_bytes(new_root[24..32].try_into().unwrap()),
            1038
        );

        let mut bitmap_cluster3 = vec![0u8; bps as usize];
        device
            .read_at(new_heap + bps, &mut bitmap_cluster3)
            .unwrap();
        assert_eq!(bitmap_cluster3[0], 0x07);
        assert!(bitmap_cluster3[1..].iter().all(|&byte| byte == 0));

        let mut bitmap_cluster4 = vec![0u8; bps as usize];
        device
            .read_at(new_heap + 2 * bps, &mut bitmap_cluster4)
            .unwrap();
        assert!(bitmap_cluster4.iter().all(|&byte| byte == 0));

        let mut bitmap_extra = vec![0u8; bps as usize];
        device
            .read_at(new_heap + (8300 - 2) * bps, &mut bitmap_extra)
            .unwrap();
        assert_eq!(bitmap_extra[13], 0x04);
        assert!(bitmap_extra[..13].iter().all(|&byte| byte == 0));
        assert!(bitmap_extra[14..].iter().all(|&byte| byte == 0));

        let mut new_fat = vec![0u8; geometry.new_fat_length as usize * bps as usize];
        device.read_at(fat_offset * bps, &mut new_fat).unwrap();
        let fat_value = |cluster: u32| -> u32 {
            let offset = cluster as usize * 4;
            u32::from_le_bytes(new_fat[offset..offset + 4].try_into().unwrap())
        };
        assert_eq!(fat_value(2), 0xFFFF_FFFF);
        assert_eq!(fat_value(3), 4);
        assert_eq!(fat_value(4), 8300);
        assert_eq!(fat_value(8300), 0xFFFF_FFFF);
        assert_eq!(fat_value(8301), 0);

        let mut new_data = vec![0u8; data.len()];
        device.read_at(new_heap + 3 * bps, &mut new_data).unwrap();
        assert_eq!(new_data, data);

        drop(device);
        let _ = std::fs::remove_file(&journal_path);
        let _ = std::fs::remove_file(&image_path);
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

    #[test]
    fn fat16_grow_shifts_root_directory_and_extends_both_fats() {
        let image_path = temp_path("fat16-grow.img");
        let journal_path = temp_path("fat16-grow.journal");
        let image_size = 8 * 1024 * 1024u64;
        let bps = 512u64;
        let old_fat_size = 16u64;
        let new_fat_size = 24u64;
        let old_cluster_count = 4085u32;
        let new_cluster_count = 6000u32;
        let root_dir_sectors = 32u64;
        let new_total_sectors = 6081u64;
        let boot_bytes = synthetic_fat16_boot(4150, old_fat_size as u16);
        let boot = fs::fat::parse_boot_sector(&boot_bytes).unwrap();
        assert_eq!(boot.cluster_count(), Some(old_cluster_count));
        assert_eq!(boot.fat_type, fs::fat::FatType::Fat16);

        let mut device = ImageDevice::create(&image_path, image_size, 512).unwrap();
        device.write_at(0, &boot_bytes).unwrap();
        let fat_bytes = old_fat_size as usize * bps as usize;
        let fat_pattern: Vec<u8> = (0..fat_bytes)
            .map(|index| ((index * 7 + 3) % 251) as u8)
            .collect();
        device.write_at(bps, &fat_pattern).unwrap();
        device
            .write_at((1 + old_fat_size) * bps, &vec![0u8; fat_bytes])
            .unwrap();
        let old_region_start = 1 + 2 * old_fat_size;
        let copy_sectors = root_dir_sectors + old_cluster_count as u64;
        let region: Vec<u8> = (0..copy_sectors as usize * bps as usize)
            .map(|index| ((index * 13 + 5) % 253) as u8)
            .collect();
        device.write_at(old_region_start * bps, &region).unwrap();

        extend_fat_tables_and_shift_data(
            &mut device,
            &journal_path,
            0,
            &boot_bytes,
            &boot,
            old_cluster_count,
            old_fat_size,
            new_fat_size,
            new_total_sectors,
            new_cluster_count - old_cluster_count,
        )
        .unwrap();
        let (plan_path, _) = crate::grow_plan::plan_paths(&journal_path);
        assert!(!plan_path.exists());
        assert!(!journal_path.exists());

        let mut new_boot_bytes = vec![0u8; 512];
        device.read_at(0, &mut new_boot_bytes).unwrap();
        let new_boot = fs::fat::parse_boot_sector(&new_boot_bytes).unwrap();
        assert_eq!(new_boot.total_sectors(), new_total_sectors);
        assert_eq!(new_boot.fat_size_sectors(), new_fat_size as u32);
        assert_eq!(new_boot.cluster_count(), Some(new_cluster_count));

        let mut new_fat1 = vec![0u8; new_fat_size as usize * bps as usize];
        device.read_at(bps, &mut new_fat1).unwrap();
        assert_eq!(&new_fat1[..fat_bytes], &fat_pattern[..]);
        assert!(new_fat1[fat_bytes..].iter().all(|&byte| byte == 0));
        let new_fat2_offset = (1 + new_fat_size) * bps;
        let mut new_fat2 = vec![0u8; new_fat_size as usize * bps as usize];
        device.read_at(new_fat2_offset, &mut new_fat2).unwrap();
        assert_eq!(new_fat2, new_fat1);

        let new_region_start = 1 + 2 * new_fat_size;
        let mut new_region = vec![0u8; region.len()];
        device
            .read_at(new_region_start * bps, &mut new_region)
            .unwrap();
        assert_eq!(new_region, region);

        drop(device);
        let _ = std::fs::remove_file(&journal_path);
        let _ = std::fs::remove_file(&image_path);
    }

    fn synthetic_exfat_texfat_boot(
        volume_length: u64,
        fat_length: u32,
        heap_offset: u32,
        cluster_count: u32,
        active_second: bool,
    ) -> [u8; 512] {
        let mut sector = synthetic_exfat_boot(
            volume_length,
            fat_length,
            heap_offset,
            cluster_count,
        );
        sector[0x6A..0x6C].copy_from_slice(&(u16::from(active_second)).to_le_bytes());
        sector[0x6E] = 2;
        sector
    }

    fn create_exfat_texfat_fixture(
        name: &str,
        active_second: bool,
    ) -> (
        crate::block::ImageDevice,
        std::path::PathBuf,
        [u8; 512],
        fs::exfat::ExfatBootSector,
        Vec<u8>,
    ) {
        let image_path = temp_path(&format!("{name}.img"));
        let journal_path = temp_path(&format!("{name}.journal"));
        let old_boot_bytes =
            synthetic_exfat_texfat_boot(4190, 33, 90, 4100, active_second);
        let old_boot = fs::exfat::parse_boot_sector(&old_boot_bytes).unwrap();
        let mut device =
            crate::block::ImageDevice::create(&image_path, 8 * 1024 * 1024, 512).unwrap();
        let region = synthetic_exfat_region(&old_boot_bytes);
        device.write_at(0, &region).unwrap();
        device.write_at(12 * 512, &region).unwrap();

        let active_fat_sector = 24u64 + if active_second { 33 } else { 0 };
        let mut fat = vec![0u8; 33 * 512];
        let set_fat = |bytes: &mut [u8], cluster: u32, value: u32| {
            let offset = cluster as usize * 4;
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        for (cluster, value) in [
            (2u32, 0xFFFF_FFFFu32),
            (3, 4),
            (4, 0xFFFF_FFFF),
            (5, 6),
            (6, 0xFFFF_FFFF),
        ] {
            set_fat(&mut fat, cluster, value);
        }
        device.write_at(active_fat_sector * 512, &fat).unwrap();

        let heap_sector = 90u64;
        let mut root = vec![0u8; 512];
        root[0] = 0x81;
        root[1] = 0;
        root[20..24].copy_from_slice(&3u32.to_le_bytes());
        root[24..32].copy_from_slice(&513u64.to_le_bytes());
        root[32] = 0x81;
        root[33] = 1;
        root[52..56].copy_from_slice(&5u32.to_le_bytes());
        root[56..64].copy_from_slice(&513u64.to_le_bytes());
        device.write_at(heap_sector * 512, &root).unwrap();
        for (cluster, allocated) in [(3u32, true), (4, false), (5, true), (6, false)] {
            let mut bitmap_cluster = vec![0u8; 512];
            if allocated {
                bitmap_cluster[0] = 0x1F;
            }
            let offset = (heap_sector + cluster as u64 - 2) * 512;
            device.write_at(offset, &bitmap_cluster).unwrap();
        }
        let mut data = vec![0u8; (4101u32 - 7 + 1) as usize * 512];
        for (index, cluster) in (7u32..=4101).enumerate() {
            for byte_index in 0..512 {
                data[index * 512 + byte_index] = exfat_pattern(cluster, byte_index);
            }
        }
        device
            .write_at((heap_sector + 5) * 512, &data)
            .unwrap();
        (device, journal_path, old_boot_bytes, old_boot, data)
    }

    fn run_exfat_texfat_extension_test(active_second: bool) {
        let name = if active_second {
            "exfat-texfat-active1"
        } else {
            "exfat-texfat-active0"
        };
        let (mut device, journal_path, old_boot_bytes, old_boot, expected_data) =
            create_exfat_texfat_fixture(name, active_second);
        let geometry = solve_exfat_grow_geometry(&old_boot, 9166).unwrap();
        assert_eq!(geometry.new_cluster_count, 9000);
        assert_eq!(geometry.new_fat_length, 71);
        assert_eq!(geometry.new_heap_offset, 166);
        extend_exfat_volume(
            &mut device,
            &journal_path,
            0,
            &old_boot_bytes,
            &old_boot,
            &geometry,
        )
        .unwrap();
        assert!(!crate::grow_plan::plan_paths(&journal_path).0.exists());
        assert!(!journal_path.exists());

        let mut region = vec![0u8; 24 * 512];
        device.read_at(0, &mut region).unwrap();
        let (primary_region, backup_region) = region.split_at(12 * 512);
        fs::exfat::verify_boot_region_checksum(primary_region, 512).unwrap();
        fs::exfat::verify_boot_region_checksum(backup_region, 512).unwrap();
        let primary = fs::exfat::parse_boot_sector(primary_region).unwrap();
        let backup = fs::exfat::parse_boot_sector(backup_region).unwrap();
        assert!(fs::exfat::same_volume(&primary, &backup));
        assert_eq!(primary.number_of_fats, 2);
        assert_eq!(primary.volume_flags & 1, u16::from(active_second));
        assert_eq!(primary.volume_length, 9166);
        assert_eq!(primary.fat_length, 71);
        assert_eq!(primary.cluster_heap_offset, 166);
        assert_eq!(primary.cluster_count, 9000);

        let active_fat_sector = 24 + if active_second { 71 } else { 0 };
        let fat_bytes = read_device_bytes(
            &mut device,
            active_fat_sector as u64 * 512,
            71 * 512,
        )
        .unwrap();
        let fat_value = |cluster: u32| -> u32 {
            let offset = cluster as usize * 4;
            u32::from_le_bytes(fat_bytes[offset..offset + 4].try_into().unwrap())
        };
        assert_eq!(fat_value(2), 0xFFFF_FFFF);
        assert_eq!(fat_value(3), 4);
        assert_eq!(fat_value(4), 9000);
        assert_eq!(fat_value(9000), 0xFFFF_FFFF);
        assert_eq!(fat_value(5), 6);
        assert_eq!(fat_value(6), 9001);
        assert_eq!(fat_value(9001), 0xFFFF_FFFF);
        assert_eq!(fat_value(7), 0);
        assert_eq!(fat_value(9002), 0);

        let mut new_boot = primary.clone();
        new_boot.volume_length = 9166;
        let bitmaps = find_exfat_bitmaps(&mut device, 0, &new_boot).unwrap();
        assert_eq!(bitmaps.len(), 2);
        assert_eq!(bitmaps[0].bitmap_id, 0);
        assert_eq!(bitmaps[0].first_cluster, 3);
        assert_eq!(bitmaps[0].data_length, 1125);
        assert_eq!(bitmaps[1].bitmap_id, 1);
        assert_eq!(bitmaps[1].first_cluster, 5);
        assert_eq!(bitmaps[1].data_length, 1125);
        assert_eq!(
            exfat_bitmap_chain_length(&mut device, 0, &new_boot, 3).unwrap(),
            3
        );
        assert_eq!(
            exfat_bitmap_chain_length(&mut device, 0, &new_boot, 5).unwrap(),
            3
        );

        let new_heap_sector = 166u64;
        let read_cluster = |device: &mut crate::block::ImageDevice, cluster: u32| -> Vec<u8> {
            read_device_bytes(
                device,
                (new_heap_sector + cluster as u64 - 2) * 512,
                512,
            )
            .unwrap()
        };
        for (first, second, extra) in [(3u32, 4u32, 9000u32), (5, 6, 9001)] {
            let first_bytes = read_cluster(&mut device, first);
            assert_eq!(first_bytes[0], 0x1F);
            assert!(first_bytes[1..].iter().all(|&byte| byte == 0));
            let second_bytes = read_cluster(&mut device, second);
            assert!(second_bytes.iter().all(|&byte| byte == 0));
            let extra_bytes = read_cluster(&mut device, extra);
            assert!(extra_bytes[..100].iter().all(|&byte| byte == 0));
            assert_eq!(extra_bytes[100], 0xC0);
            assert!(extra_bytes[101..].iter().all(|&byte| byte == 0));
        }

        let root = read_cluster(&mut device, 2);
        assert_eq!(
            u64::from_le_bytes(root[24..32].try_into().unwrap()),
            1125
        );
        assert_eq!(
            u64::from_le_bytes(root[56..64].try_into().unwrap()),
            1125
        );
        let actual_data = read_device_bytes(
            &mut device,
            (new_heap_sector + 5) * 512,
            expected_data.len(),
        )
        .unwrap();
        assert_eq!(actual_data, expected_data);
        drop(device);
        let _ = std::fs::remove_file(&journal_path);
    }

    #[test]
    fn exfat_texfat_grow_extends_active_fat_and_both_bitmaps() {
        run_exfat_texfat_extension_test(false);
        run_exfat_texfat_extension_test(true);
    }
}
