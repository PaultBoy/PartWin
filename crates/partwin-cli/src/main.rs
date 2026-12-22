use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use partwin_core::fs::{self, FilesystemKind};
use partwin_core::partition::gpt;
use partwin_core::partition::table::TableModel;
use partwin_core::service;
use partwin_core::{
    BlockDevice, CreatePartitionOptions, DiskEngine, DiskInfo, Error, ImageDevice, PartitionInfo,
    PartitionTable, WriteSession, enumerate_disks, recover_journal,
};

#[derive(Parser)]
#[command(name = "partwin", version, about = "PartWin - gestor de particiones para Windows")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Lista los discos físicos (o una imagen) y sus particiones
    List(ListArgs),
    /// Formatea un disco o imagen como GPT o MBR (destructivo)
    Format(FormatArgs),
    /// Crea una partición en el primer espacio libre
    Create(CreateArgs),
    /// Elimina una partición (sin borrar sus datos)
    Delete(DeleteArgs),
    /// Cambia el tamaño de una partición en la tabla
    Resize(ResizeArgs),
    /// Mueve una partición y sus datos (delta positiva: hacia el final; negativa: hacia el inicio)
    Move(MoveArgs),
}

#[derive(Args)]
struct ListArgs {
    /// Archivo de imagen de disco a inspeccionar en lugar de los discos físicos
    #[arg(long, value_name = "PATH")]
    image: Option<PathBuf>,
}

#[derive(Args, Clone)]
struct DeviceArgs {
    /// Número de disco físico (por ejemplo 1)
    #[arg(long, value_name = "N")]
    disk: Option<u32>,
    /// Archivo de imagen de disco sobre el que operar (en lugar de un disco físico)
    #[arg(long, value_name = "PATH")]
    image: Option<PathBuf>,
}

enum Target {
    Disk(u32),
    Image(PathBuf),
}

impl DeviceArgs {
    fn resolve(&self) -> Result<Target, String> {
        match (&self.disk, &self.image) {
            (Some(index), None) => Ok(Target::Disk(*index)),
            (None, Some(path)) => Ok(Target::Image(path.clone())),
            _ => Err("Indicá exactamente uno de --disk N o --image PATH.".into()),
        }
    }
}

#[derive(Args)]
struct FormatArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Esquema de particiones: gpt o mbr
    #[arg(long, value_parser = ["gpt", "mbr"])]
    scheme: String,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
}

#[derive(Args)]
struct CreateArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Tamaño de la partición (por ejemplo 512M, 4G, 1T; unidades binarias)
    #[arg(long)]
    size: String,
    /// Nombre de la partición (solo GPT)
    #[arg(long)]
    name: Option<String>,
    /// Alineación inicial (por defecto 1M)
    #[arg(long, default_value = "1M")]
    align: String,
    /// GUID de tipo GPT para la nueva partición
    #[arg(long)]
    gpt_type: Option<String>,
    /// Tipo MBR para la nueva partición (por ejemplo 0x07 o 0x83)
    #[arg(long)]
    mbr_type: Option<String>,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
}

#[derive(Args)]
struct DeleteArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Número de partición (1 a 4 en MBR, 1 a 128 en GPT)
    #[arg(long)]
    partition: u32,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
}

#[derive(Args)]
struct ResizeArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Número de partición
    #[arg(long)]
    partition: u32,
    /// Tamaño nuevo (por ejemplo 8G)
    #[arg(long)]
    size: String,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
}

#[derive(Args)]
struct MoveArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Número de partición
    #[arg(long)]
    partition: u32,
    /// Desplazamiento con signo (por ejemplo +1G o -512M)
    #[arg(long, allow_hyphen_values = true)]
    delta: String,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::List(args) => list_command(args),
        Command::Format(args) => format_command(args),
        Command::Create(args) => create_command(args),
        Command::Delete(args) => delete_command(args),
        Command::Resize(args) => resize_command(args),
        Command::Move(args) => move_command(args),
    }
}

fn list_command(args: ListArgs) -> Result<(), String> {
    if let Some(path) = args.image {
        let mut device = ImageDevice::open(&path, 512).map_err(|err| err.to_string())?;
        let sector_size = device.sector_size();
        let table = TableModel::read_from(&mut device).map_err(|err| err.to_string())?;
        let info = DiskInfo {
            index: 0,
            path: path.display().to_string(),
            size_bytes: device.size_bytes(),
            sector_size,
            table: table.to_partition_table(sector_size),
        };
        print_disk(&info);
        return Ok(());
    }

    let disks = enumerate_disks().map_err(describe_error)?;
    if disks.is_empty() {
        println!("No se encontraron discos físicos.");
    }
    for disk in &disks {
        print_disk(disk);
    }
    Ok(())
}

fn format_command(args: FormatArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    require_yes(args.yes, "formatear el disco")?;
    let scheme = args.scheme.clone();

    match target {
        Target::Disk(index) => {
            service::format_physical_disk(index, &scheme).map_err(|err| err.to_string())?;
        }
        Target::Image(path) => {
            with_image(&path, |device, journal_path| {
                format_image(device, journal_path, &scheme)
            })?;
        }
    }
    println!("Dispositivo formateado como {}.", args.scheme.to_uppercase());
    Ok(())
}

fn format_image(
    device: &mut ImageDevice,
    journal_path: PathBuf,
    scheme: &str,
) -> Result<(), String> {
    recover_journal(device, &journal_path).map_err(|err| err.to_string())?;
    let sector_size = device.sector_size();
    let size_bytes = device.size_bytes();
    if size_bytes == 0 || !size_bytes.is_multiple_of(sector_size as u64) {
        return Err("el tamaño de la imagen no es un múltiplo del sector".into());
    }
    let total_sectors = size_bytes / sector_size as u64;
    let table = match scheme {
        "gpt" => TableModel::format_gpt(size_bytes, sector_size),
        "mbr" => Ok(TableModel::format_mbr()),
        other => return Err(format!("esquema de particiones desconocido: {other}")),
    }
    .map_err(|err| err.to_string())?;

    let mut session =
        WriteSession::begin(device, Some(journal_path)).map_err(|err| err.to_string())?;
    table
        .validate(total_sectors, sector_size)
        .map_err(|err| err.to_string())?;
    table
        .write(&mut session, total_sectors, sector_size)
        .map_err(|err| err.to_string())?;
    session.commit().map_err(|err| err.to_string())?;
    Ok(())
}

fn create_command(args: CreateArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    let size_bytes = parse_size(&args.size)?;
    let alignment_bytes = parse_size(&args.align)?;
    let gpt_type_guid = match &args.gpt_type {
        Some(text) => Some(
            gpt::parse_guid(text)
                .ok_or_else(|| format!("GUID de tipo GPT inválido: '{text}'"))?,
        ),
        None => None,
    };
    let mbr_type = match &args.mbr_type {
        Some(text) => Some(parse_mbr_type(text)?),
        None => None,
    };
    require_yes(args.yes, "crear una partición")?;

    let mut options = CreatePartitionOptions::new(size_bytes);
    options.name = args.name.clone();
    options.alignment_bytes = alignment_bytes;
    options.gpt_type_guid = gpt_type_guid;
    options.mbr_type = mbr_type;

    let number = match target {
        Target::Disk(index) => service::create_physical_partition(index, &options)
            .map_err(|err| err.to_string())?,
        Target::Image(path) => with_image(&path, |device, journal_path| {
            run_engine_op(device, journal_path, |engine| {
                engine.create_partition(&options)
            })
        })?,
    };
    println!(
        "Partición {number} creada ({}).",
        format_size(size_bytes)
    );
    Ok(())
}

fn delete_command(args: DeleteArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    require_yes(args.yes, "eliminar una partición")?;
    let partition = args.partition;
    match target {
        Target::Disk(index) => service::delete_physical_partition(index, partition)
            .map_err(|err| err.to_string())?,
        Target::Image(path) => with_image(&path, |device, journal_path| {
            run_engine_op(device, journal_path, |engine| {
                engine.delete_partition(partition)
            })
        })?,
    }
    println!("Partición {partition} eliminada.");
    Ok(())
}

fn resize_command(args: ResizeArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    let size_bytes = parse_size(&args.size)?;
    require_yes(args.yes, "redimensionar una partición")?;
    let partition = args.partition;
    match target {
        Target::Disk(index) => {
            service::resize_physical_partition(index, partition, size_bytes)
                .map_err(|err| err.to_string())?;
        }
        Target::Image(path) => with_image(&path, |device, journal_path| {
            resize_image_partition(device, journal_path, partition, size_bytes)
        })?,
    }
    println!(
        "Partición {partition} redimensionada a {}.",
        format_size(size_bytes)
    );
    Ok(())
}

fn resize_image_partition(
    device: &mut ImageDevice,
    journal_path: PathBuf,
    partition_number: u32,
    new_size_bytes: u64,
) -> Result<(), String> {
    recover_journal(device, &journal_path).map_err(|err| err.to_string())?;
    let sector_size = device.sector_size();
    let table = TableModel::read_from(device).map_err(|err| err.to_string())?;
    let partition = table
        .partitions(sector_size)
        .into_iter()
        .find(|partition| partition.number == partition_number)
        .ok_or_else(|| format!("la partición {partition_number} no existe"))?;
    let boot = fs::read_partition_boot_sector(device, partition.offset_bytes)
        .map_err(|err| err.to_string())?;
    let kind = fs::detect(&boot);
    if kind != FilesystemKind::Raw {
        return Err(format!(
            "redimensionar una partición con {} en una imagen todavía no está soportado; solo se pueden redimensionar particiones sin sistema de archivos o discos físicos (NTFS, reducción de FAT16/FAT32 y exFAT)",
            kind.label()
        ));
    }

    let mut engine =
        DiskEngine::open(device, Some(journal_path)).map_err(|err| err.to_string())?;
    engine
        .resize_partition(partition_number, new_size_bytes)
        .map_err(|err| err.to_string())?;
    engine.commit().map_err(|err| err.to_string())?;
    Ok(())
}

fn move_command(args: MoveArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    let delta_bytes = parse_signed_size(&args.delta)?;
    require_yes(args.yes, "mover una partición")?;
    let partition = args.partition;
    match target {
        Target::Disk(index) => service::move_physical_partition(index, partition, delta_bytes)
            .map_err(|err| err.to_string())?,
        Target::Image(path) => with_image(&path, |device, journal_path| {
            run_engine_op(device, journal_path, |engine| {
                engine.move_partition(partition, delta_bytes)
            })
        })?,
    }
    println!(
        "Partición {partition} movida {}.",
        format_signed_size(delta_bytes)
    );
    Ok(())
}

fn with_image<T>(
    path: &Path,
    operation: impl FnOnce(&mut ImageDevice, PathBuf) -> Result<T, String>,
) -> Result<T, String> {
    let mut device = ImageDevice::open(path, 512).map_err(|err| err.to_string())?;
    operation(&mut device, image_journal_path(path))
}
fn image_journal_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".partwin.journal");
    PathBuf::from(os)
}

fn run_engine_op<T>(
    device: &mut dyn BlockDevice,
    journal_path: PathBuf,
    operation: impl FnOnce(&mut DiskEngine<'_>) -> partwin_core::Result<T>,
) -> Result<T, String> {
    recover_journal(device, &journal_path).map_err(|err| err.to_string())?;
    let mut engine =
        DiskEngine::open(device, Some(journal_path)).map_err(|err| err.to_string())?;
    let value = operation(&mut engine).map_err(|err| err.to_string())?;
    engine.commit().map_err(|err| err.to_string())?;
    Ok(value)
}

fn require_yes(yes: bool, action: &str) -> Result<(), String> {
    if yes {
        Ok(())
    } else {
        Err(format!(
            "{action} es una operación destructiva. Volvé a ejecutar con --yes para confirmar."
        ))
    }
}

fn describe_error(err: Error) -> String {
    if let Error::Io(io) = &err
        && io.kind() == std::io::ErrorKind::PermissionDenied
    {
        return "se requieren privilegios de administrador para acceder a los discos físicos."
            .to_string();
    }
    err.to_string()
}

fn parse_size(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("el tamaño no puede estar vacío".into());
    }
    let digits_end = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    if digits_end == 0 {
        return Err(format!("tamaño inválido: '{text}'"));
    }
    let number: u64 = trimmed[..digits_end]
        .parse()
        .map_err(|_| format!("tamaño inválido: '{text}'"))?;
    let suffix = trimmed[digits_end..].trim().to_ascii_uppercase();
    let multiplier: u64 = match suffix.as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024u64.pow(2),
        "G" | "GB" | "GIB" => 1024u64.pow(3),
        "T" | "TB" | "TIB" => 1024u64.pow(4),
        _ => {
            return Err(format!(
                "unidad inválida en '{text}' (usá B, K, M, G o T)"
            ));
        }
    };
    number
        .checked_mul(multiplier)
        .ok_or_else(|| format!("tamaño demasiado grande: '{text}'"))
}

fn parse_signed_size(text: &str) -> Result<i64, String> {
    let trimmed = text.trim();
    let (sign, rest) = if let Some(rest) = trimmed.strip_prefix('-') {
        (-1i64, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix('+') {
        (1i64, rest.trim())
    } else {
        (1i64, trimmed)
    };
    let magnitude = parse_size(rest)?;
    let magnitude = i64::try_from(magnitude).map_err(|_| "desplazamiento demasiado grande".to_string())?;
    Ok(sign * magnitude)
}

fn parse_mbr_type(text: &str) -> Result<u8, String> {
    let trimmed = text.trim();
    let parsed = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u8::from_str_radix(hex, 16)
    } else {
        trimmed.parse::<u8>()
    };
    let value = parsed.map_err(|_| format!("tipo MBR inválido: '{text}'"))?;
    if value == 0 {
        return Err("el tipo MBR no puede ser 0".into());
    }
    Ok(value)
}

fn print_disk(disk: &DiskInfo) {
    println!("{}", disk.path);
    print!(
        "  Tamaño: {} ({} B/sector)",
        format_size(disk.size_bytes),
        disk.sector_size
    );

    match &disk.table {
        PartitionTable::Gpt(table) => {
            println!(" | Esquema: GPT");
            println!("  GUID de disco: {}", table.disk_guid);
            println!("  Particiones: {}", table.partitions.len());
            for partition in &table.partitions {
                print_partition(partition);
            }
        }
        PartitionTable::Mbr(table) => {
            println!(" | Esquema: MBR");
            println!("  Firma de disco: 0x{:08X}", table.disk_signature);
            println!("  Particiones: {}", table.partitions.len());
            for partition in &table.partitions {
                print_partition(partition);
            }
        }
        PartitionTable::Unknown => {
            println!(" | Esquema: desconocido");
        }
    }
    println!();
}

fn print_partition(partition: &PartitionInfo) {
    let kind = partition.type_name.as_deref().unwrap_or(&partition.type_id);
    let name = partition
        .name
        .as_deref()
        .map(|name| format!(" [{}]", name))
        .unwrap_or_default();
    println!(
        "    #{:<2} {:<28} inicio {:>12}  tamaño {:>12}  {}{}",
        partition.number,
        kind,
        format_size(partition.offset_bytes),
        format_size(partition.size_bytes),
        partition.type_id,
        name
    );
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}

fn format_signed_size(bytes: i64) -> String {
    if bytes < 0 {
        format!("-{}", format_size(bytes.unsigned_abs()))
    } else {
        format!("+{}", format_size(bytes as u64))
    }
}
