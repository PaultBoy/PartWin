use std::path::{Path, PathBuf};

use crate::block::{BlockDevice, ImageDevice};
use crate::disk::DiskInfo;
use crate::engine::{CreatePartitionOptions, DiskEngine, PartitionMetadataUpdate};
use crate::error::{Error, Result};
use crate::fs::{self, FilesystemKind};
use crate::journal::{WriteSession, recover_journal};
use crate::partition::convert::{self, ConversionOutcome};
use crate::partition::table::TableModel;
use crate::plan::{self, CancelToken, PlanOperation, PlanProgress};
use crate::recover_move_plan;

pub const IMAGE_SECTOR_SIZE: u32 = 512;

/// Journal file placed next to a disk image.
pub fn journal_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".partwin.journal");
    PathBuf::from(os)
}

fn open_and_recover(path: &Path) -> Result<(ImageDevice, PathBuf)> {
    let mut device = ImageDevice::open(path, IMAGE_SECTOR_SIZE)?;
    let journal = journal_path(path);
    recover_journal(&mut device, &journal)?;
    recover_move_plan(&mut device, &journal)?;
    crate::clone::recover_clone_plan(&mut device, &journal)?;
    crate::clone::recover_disk_clone_plan(&mut device, &journal)?;
    crate::backup::recover_restore_plan(&mut device, &journal)?;
    Ok((device, journal))
}

/// Reads an image partition table (recovering pending operations first).
pub fn list_image(path: &Path) -> Result<DiskInfo> {
    let (mut device, _) = open_and_recover(path)?;
    let sector_size = device.sector_size();
    let size_bytes = device.size_bytes();
    let table = TableModel::read_from(&mut device)?;
    Ok(DiskInfo {
        index: 0,
        path: path.display().to_string(),
        size_bytes,
        sector_size,
        table: table.to_partition_table(sector_size),
    })
}

/// Formats an image with an empty GPT or MBR table.
pub fn format_image(path: &Path, scheme: &str) -> Result<()> {
    if scheme != "gpt" && scheme != "mbr" {
        return Err(Error::Operation(format!(
            "esquema de particiones desconocido: {scheme}"
        )));
    }
    let (mut device, journal) = open_and_recover(path)?;
    let sector_size = device.sector_size();
    let size_bytes = device.size_bytes();
    if size_bytes == 0 || !size_bytes.is_multiple_of(sector_size as u64) {
        return Err(Error::Operation(
            "el tamaño de la imagen no es un múltiplo del sector".into(),
        ));
    }
    let total_sectors = size_bytes / sector_size as u64;
    let table = match scheme {
        "gpt" => TableModel::format_gpt(size_bytes, sector_size)?,
        _ => TableModel::format_mbr(),
    };
    let mut session = WriteSession::begin(&mut device, Some(journal))?;
    table.validate(total_sectors, sector_size)?;
    table.write(&mut session, total_sectors, sector_size)?;
    if scheme == "mbr" {
        let zeros = vec![0u8; sector_size as usize];
        session.write_at(sector_size as u64, &zeros)?;
    }
    session.commit()
}

fn run_engine_op<T>(
    path: &Path,
    operation: impl FnOnce(&mut DiskEngine<'_>) -> Result<T>,
) -> Result<T> {
    let (mut device, journal) = open_and_recover(path)?;
    let mut engine = DiskEngine::open(&mut device, Some(journal))?;
    let value = operation(&mut engine)?;
    engine.commit()?;
    Ok(value)
}

pub fn create_image_partition(path: &Path, options: &CreatePartitionOptions) -> Result<u32> {
    run_engine_op(path, |engine| engine.create_partition(options))
}

pub fn delete_image_partition(path: &Path, partition_number: u32) -> Result<()> {
    run_engine_op(path, |engine| engine.delete_partition(partition_number))
}

pub fn move_image_partition(path: &Path, partition_number: u32, delta_bytes: i64) -> Result<()> {
    run_engine_op(path, |engine| {
        engine.move_partition(partition_number, delta_bytes)
    })
}

pub fn edit_image_partition(
    path: &Path,
    partition_number: u32,
    update: &PartitionMetadataUpdate,
) -> Result<()> {
    run_engine_op(path, |engine| {
        engine.update_partition_metadata(partition_number, update)
    })
}

pub fn convert_image_scheme(path: &Path, scheme: &str) -> Result<ConversionOutcome> {
    convert::normalize_scheme(scheme)?;
    run_engine_op(path, |engine| engine.convert_partition_table(scheme))
}

/// Resizes a partition table entry in an image. Non-raw filesystems require
/// `table_only` because online filesystem resizing is not available offline.
pub fn resize_image_partition(
    path: &Path,
    partition_number: u32,
    new_size_bytes: u64,
    table_only: bool,
) -> Result<()> {
    let (mut device, journal) = open_and_recover(path)?;
    let sector_size = device.sector_size();
    let table = TableModel::read_from(&mut device)?;
    let partition = table
        .partitions(sector_size)
        .into_iter()
        .find(|partition| partition.number == partition_number)
        .ok_or_else(|| {
            Error::Operation(format!("la partición {partition_number} no existe"))
        })?;
    let kind = fs::detect_partition(&mut device, partition.offset_bytes)?;
    if !table_only && kind != FilesystemKind::Raw {
        return Err(Error::Operation(format!(
            "sistema de archivos {} no soportado para resize en imágenes; usá --table-only para modificar solo la tabla de particiones",
            kind.label()
        )));
    }
    let mut engine = DiskEngine::open(&mut device, Some(journal))?;
    engine.resize_partition(partition_number, new_size_bytes)?;
    engine.commit()
}

/// Applies a transactional plan to an image device.
pub fn apply_image_plan(
    path: &Path,
    operations: &[PlanOperation],
    progress: &mut dyn FnMut(PlanProgress),
    cancel: &CancelToken,
) -> Result<()> {
    let (mut device, journal) = open_and_recover(path)?;
    plan::execute_plan(&mut device, &journal, operations, progress, cancel)
}
