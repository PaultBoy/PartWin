use std::process::ExitCode;

use clap::{Parser, Subcommand};
use partwin_core::{DiskInfo, Error, PartitionInfo, PartitionTable, enumerate_disks};

#[derive(Parser)]
#[command(name = "partwin", version, about = "PartWin - gestor de particiones para Windows")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Lista los discos físicos y sus particiones
    List,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::List => match enumerate_disks() {
            Ok(disks) => {
                if disks.is_empty() {
                    println!("No se encontraron discos físicos.");
                }
                for disk in &disks {
                    print_disk(disk);
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Error: {err}");
                if matches!(&err, Error::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied) {
                    eprintln!(
                        "Se requieren privilegios de administrador para acceder a los discos físicos."
                    );
                }
                ExitCode::FAILURE
            }
        },
    }
}

fn print_disk(disk: &DiskInfo) {
    println!("{}", disk.path);
    print!("  Tamaño: {} ({} B/sector)", format_size(disk.size_bytes), disk.sector_size);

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
