use crate::block::BlockDevice;
use crate::engine::{CreatePartitionOptions, DiskEngine};
use crate::error::{Error, Result};
use crate::fs::{self, FilesystemKind};
use crate::journal::{default_journal_path, recover_journal};
use crate::partition::table::TableModel;
use crate::physical::{PhysicalDiskDevice, volumes_on_disk};

fn open_writable(disk_index: u32) -> Result<(PhysicalDiskDevice, std::path::PathBuf)> {
    let journal_path = default_journal_path(disk_index);
    let mut device = PhysicalDiskDevice::open(disk_index)?;
    recover_journal(&mut device, &journal_path)?;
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
    session.commit()?;
    device.update_properties()?;
    Ok(())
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
/// NTFS volumes have their boot sector hidden-sectors field updated during the
/// move.
pub fn move_physical_partition(
    disk_index: u32,
    partition_number: u32,
    delta_bytes: i64,
) -> Result<()> {
    with_engine(disk_index, |engine| {
        engine.move_partition(partition_number, delta_bytes)
    })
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
    drop(reader);

    match fs::detect(&boot) {
        FilesystemKind::Ntfs => resize_ntfs_partition(
            disk_index,
            partition_number,
            partition_offset_bytes,
            old_size_bytes,
            new_size_bytes,
            &boot,
        ),
        FilesystemKind::Fat | FilesystemKind::ExFat => Err(Error::Unsupported(format!(
            "redimensionar particiones {} todavía no está soportado; por ahora solo NTFS",
            fs::detect(&boot).label()
        ))),
        FilesystemKind::Raw => {
            if new_size_bytes == old_size_bytes {
                return Ok(());
            }
            with_engine(disk_index, |engine| {
                engine.resize_partition(partition_number, new_size_bytes)
            })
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
        let fs_shrunk = new_sectors < current_volume_sectors;
        if fs_shrunk {
            fs::volume::shrink_volume(&volume.path, new_sectors)?;
        }

        let shrink_bytes = i64::try_from(old_size_bytes - new_size_bytes)
            .map_err(|_| Error::Operation("el tamaño de la partición es demasiado grande".into()))?;
        match grow_partition_live(disk_index, partition_number, -shrink_bytes) {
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
        grow_partition_live(disk_index, partition_number, grow_bytes)?;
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
    bytes_to_grow: i64,
) -> Result<()> {
    let mut device = PhysicalDiskDevice::open_without_volume_locks(disk_index)?;
    device.grow_partition(partition_number, bytes_to_grow)
}
