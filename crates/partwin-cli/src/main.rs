use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use partwin_core::fs::{self, FilesystemKind};
use partwin_core::offline::{
    self, OfflineOperation, OfflineQueue, default_offline_queue_path,
};
use partwin_core::partition::convert;
use partwin_core::partition::gpt;
use partwin_core::partition::table::TableModel;
use partwin_core::service;
use partwin_core::{
    BlockDevice, CreatePartitionOptions, DiskEngine, DiskInfo, Error, ImageDevice, PartitionInfo,
    PartitionMetadataUpdate, PartitionTable, PhysicalDiskDevice, WriteSession, enumerate_disks,
    recover_journal,
    recover_move_plan,
};

#[derive(Parser)]
#[command(name = "partwin", version, about = "PartWin - gestor de particiones para Windows")]
struct Cli {
    /// Escribe un log de ejecución (inicio, resultado y errores) en PATH
    #[arg(long, global = true, value_name = "PATH")]
    log_file: Option<PathBuf>,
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
    /// Recupera el journal pendiente de una operación interrumpida en un disco
    Recover(RecoverArgs),
    /// Edita metadatos de una partición (nombre/tipo/atributos GPT; tipo/activa MBR)
    Edit(EditArgs),
    /// Formatea una partición con NTFS, FAT32 o exFAT
    Mkfs(MkfsArgs),
    /// Asigna o quita la letra de unidad de una partición/volumen
    Letter(LetterArgs),
    /// Convierte la tabla de particiones entre MBR y GPT conservando los datos
    Convert(ConvertArgs),
    /// Cambia la etiqueta de volumen de una partición montada
    Label(LabelArgs),
    /// Clona una partición a una partición nueva o existente de otro disco o imagen
    Clone(CloneArgs),
    /// Clona un disco completo (tabla y particiones) a otro disco o imagen
    CloneDisk(CloneDiskArgs),
    /// Crea un backup de un disco completo o de una partición en un archivo .pwb
    Backup(BackupArgs),
    /// Restaura un backup .pwb sobre un disco/imagen o una partición existente
    Restore(RestoreArgs),
    /// Gestiona la cola de operaciones offline para ejecutar desde WinPE (partwin-agent)
    Offline(OfflineArgs),
    /// Repara el BCD/arranque de un disco con bcdboot sobre su partición ESP/activa
    RepairBoot(RepairBootArgs),
    /// Consulta y gestiona BitLocker (estado, suspender, reanudar, desbloquear, bloquear)
    #[command(name = "bitlocker")]
    BitLocker(BitLockerArgs),
    /// Programa el próximo arranque en WinPE (entrada BCD WIM) o quita la entrada
    BootWinpe(BootWinpeArgs),
    /// Genera un informe de diagnóstico de soporte (sin modificar discos)
    Diagnose(DiagnoseArgs),
}

#[derive(Args)]
struct DiagnoseArgs {
    /// Escribe el informe JSON en PATH en lugar de mostrar el resumen
    #[arg(long, value_name = "PATH")]
    output: Option<PathBuf>,
    /// Incluye el final de los logs conocidos en el informe
    #[arg(long)]
    include_logs: bool,
    /// Imprime el informe JSON por stdout
    #[arg(long)]
    json: bool,
    /// Ruta de la cola offline a inspeccionar (por defecto ProgramData\PartWin\offline\queue.json)
    #[arg(long, value_name = "PATH")]
    queue: Option<PathBuf>,
}

#[derive(Args)]
struct BootWinpeArgs {
    /// Ruta al archivo boot.wim de WinPE
    #[arg(long, value_name = "PATH")]
    wim: Option<PathBuf>,
    /// Ruta al archivo boot.sdi de WinPE
    #[arg(long, value_name = "PATH")]
    sdi: Option<PathBuf>,
    /// Directorio de staging accesible por el administrador de arranque (por defecto ProgramData\PartWin\winpe)
    #[arg(long, value_name = "DIR")]
    staging_dir: Option<PathBuf>,
    /// Descripción de la entrada BCD
    #[arg(long, default_value = "PartWin WinPE")]
    description: String,
    /// Quita la entrada WinPE programada y los archivos preparados
    #[arg(long)]
    remove: bool,
    /// Confirma la modificación del arranque
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar el arranque
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct BitLockerArgs {
    /// Ruta de la cola offline asociada al estado de suspensión de BitLocker
    #[arg(long, global = true, value_name = "PATH")]
    queue: Option<PathBuf>,
    #[command(subcommand)]
    command: BitLockerCommand,
}

#[derive(Subcommand)]
enum BitLockerCommand {
    /// Muestra el estado de BitLocker de un volumen
    Status {
        /// Letra de unidad (por ejemplo C:)
        #[arg(long)]
        volume: String,
        /// Salida JSON
        #[arg(long)]
        json: bool,
    },
    /// Suspende la protección de BitLocker del volumen del sistema antes de operar offline
    Suspend {
        #[arg(long)]
        volume: String,
        #[arg(long)]
        yes: bool,
    },
    /// Reactiva la protección de BitLocker
    Resume {
        #[arg(long)]
        volume: String,
        #[arg(long)]
        yes: bool,
    },
    /// Desbloquea un volumen BitLocker con la contraseña numérica de recuperación
    Unlock {
        #[arg(long)]
        volume: String,
        /// Contraseña numérica de recuperación
        #[arg(long)]
        recovery_password: Option<String>,
        /// Lee la contraseña de recuperación desde stdin (evita verla en la línea de comandos)
        #[arg(long)]
        recovery_password_stdin: bool,
    },
    /// Bloquea un volumen BitLocker
    Lock {
        #[arg(long)]
        volume: String,
        /// Fuerza el desmontaje si el volumen está en uso
        #[arg(long)]
        force_dismount: bool,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Args)]
struct RepairBootArgs {
    /// Número de disco físico
    #[arg(long)]
    disk: u32,
    /// Número de partición que contiene la instalación de Windows (opcional, se autodetecta)
    #[arg(long)]
    partition: Option<u32>,
    /// Directorio de Windows a usar como origen (por ejemplo C:\Windows)
    #[arg(long, value_name = "PATH")]
    windows_dir: Option<PathBuf>,
    /// Firmware: uefi, bios o all (por defecto según la tabla del disco)
    #[arg(long, value_parser = ["uefi", "bios", "all"])]
    firmware: Option<String>,
    /// Confirma la operación destructiva sobre el arranque
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar el arranque
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct OfflineArgs {
    /// Ruta del archivo de cola offline (por defecto ProgramData\PartWin\offline\queue.json)
    #[arg(long, global = true, value_name = "PATH")]
    queue: Option<PathBuf>,
    /// Muestra la operación sin modificar la cola
    #[arg(long, global = true)]
    dry_run: bool,
    /// Confirma que la operación encolada es destructiva al ejecutarse offline
    #[arg(long, global = true)]
    yes: bool,
    #[command(subcommand)]
    command: OfflineCommand,
}

#[derive(Subcommand)]
enum OfflineCommand {
    /// Encola un formateo de partición
    AddFormat(OfflineFormatArgs),
    /// Encola un redimensionado de partición
    AddResize(OfflineResizeArgs),
    /// Encola un movimiento de partición
    AddMove(OfflineMoveArgs),
    /// Encola una edición de metadatos de partición
    AddEdit(OfflineEditArgs),
    /// Encola un cambio de etiqueta de volumen
    AddLabel(OfflineLabelArgs),
    /// Encola un cambio de letra de unidad
    AddLetter(OfflineLetterArgs),
    /// Encola una conversión MBR/GPT
    AddConvert(OfflineConvertArgs),
    /// Encola una creación de partición
    AddCreate(OfflineCreateArgs),
    /// Encola una eliminación de partición
    AddDelete(OfflineDeleteArgs),
    /// Encola un clonado de partición
    AddClone(OfflineCloneArgs),
    /// Encola un clonado de disco completo
    AddCloneDisk(OfflineCloneDiskArgs),
    /// Encola un backup de disco o partición
    AddBackup(OfflineBackupArgs),
    /// Encola un restore de backup
    AddRestore(OfflineRestoreArgs),
    /// Encola una reparación de BCD/arranque con bcdboot
    AddRepairBoot(OfflineRepairBootArgs),
    /// Lista las operaciones de la cola
    List {
        /// Salida JSON
        #[arg(long)]
        json: bool,
    },
    /// Quita una operación de la cola
    Remove {
        /// Id de la operación
        #[arg(long)]
        id: u64,
    },
    /// Vuelve a poner como pendientes operaciones fallidas o interrumpidas
    Reset {
        /// Id de la operación (si se omite, todas las fallidas/en ejecución)
        #[arg(long)]
        id: Option<u64>,
    },
    /// Vacía la cola
    Clear,
}

#[derive(Args)]
struct OfflineFormatArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: u32,
    #[arg(long, value_parser = ["ntfs", "fat32", "exfat"])]
    fs: String,
    #[arg(long, default_value = "")]
    label: String,
    /// Formateo completo (por defecto rápido)
    #[arg(long)]
    full: bool,
    #[arg(long)]
    force_dismount: bool,
    #[arg(long)]
    close_handles: bool,
}

#[derive(Args)]
struct OfflineResizeArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: u32,
    #[arg(long)]
    size: String,
    #[arg(long)]
    table_only: bool,
}

#[derive(Args)]
struct OfflineMoveArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: u32,
    #[arg(long, allow_hyphen_values = true)]
    delta: String,
}

#[derive(Args)]
struct OfflineEditArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: u32,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    gpt_type: Option<String>,
    #[arg(long)]
    attributes: Option<String>,
    #[arg(long)]
    mbr_type: Option<String>,
    #[arg(long)]
    active: bool,
    #[arg(long)]
    inactive: bool,
    #[arg(long)]
    hide: bool,
    #[arg(long)]
    show: bool,
}

#[derive(Args)]
struct OfflineLabelArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: u32,
    #[arg(long, default_value = "")]
    label: String,
}

#[derive(Args)]
struct OfflineLetterArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: u32,
    #[arg(long, allow_hyphen_values = true)]
    drive: Option<String>,
    #[arg(long)]
    remove: bool,
}

#[derive(Args)]
struct OfflineConvertArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long, value_parser = ["gpt", "mbr"])]
    scheme: String,
}

#[derive(Args)]
struct OfflineCreateArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    size: String,
    #[arg(long)]
    name: Option<String>,
    #[arg(long, default_value = "1M")]
    align: String,
    #[arg(long)]
    gpt_type: Option<String>,
    #[arg(long)]
    mbr_type: Option<String>,
    #[arg(long)]
    logical: bool,
}

#[derive(Args)]
struct OfflineDeleteArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: u32,
}

#[derive(Args)]
struct OfflineCloneArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: u32,
    #[arg(long)]
    to_disk: u32,
    #[arg(long)]
    dest_partition: Option<u32>,
    #[arg(long)]
    name: Option<String>,
}

#[derive(Args)]
struct OfflineCloneDiskArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    to_disk: u32,
    #[arg(long)]
    preserve_ids: bool,
    #[arg(long)]
    force_new_ids: bool,
}

#[derive(Args)]
struct OfflineBackupArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: Option<u32>,
    #[arg(long, value_name = "PATH")]
    file: PathBuf,
    #[arg(long)]
    compress: bool,
}

#[derive(Args)]
struct OfflineRestoreArgs {
    #[arg(long, value_name = "PATH")]
    file: PathBuf,
    #[arg(long)]
    to_disk: u32,
    #[arg(long)]
    partition: Option<u32>,
}

#[derive(Args)]
struct OfflineRepairBootArgs {
    #[arg(long)]
    disk: u32,
    #[arg(long)]
    partition: Option<u32>,
    #[arg(long, value_name = "PATH")]
    windows_dir: Option<PathBuf>,
    #[arg(long, value_parser = ["uefi", "bios", "all"])]
    firmware: Option<String>,
}

#[derive(Args)]
struct BackupArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Número de partición a respaldar (si se omite, respalda el disco completo)
    #[arg(long)]
    partition: Option<u32>,
    /// Archivo de backup de salida
    #[arg(long, value_name = "PATH")]
    file: PathBuf,
    /// Comprime los chunks con deflate
    #[arg(long)]
    compress: bool,
    /// Sobrescribe el archivo de backup si ya existe
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin escribir el archivo
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct RestoreArgs {
    /// Archivo de backup a restaurar
    #[arg(long, value_name = "PATH")]
    file: PathBuf,
    /// Disco físico destino
    #[arg(long, value_name = "N")]
    to_disk: Option<u32>,
    /// Imagen destino
    #[arg(long, value_name = "PATH")]
    to_image: Option<PathBuf>,
    /// Partición destino existente (si se omite en un backup de partición, crea una partición nueva)
    #[arg(long)]
    partition: Option<u32>,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar los dispositivos
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct CloneDiskArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Disco físico destino
    #[arg(long, value_name = "N")]
    to_disk: Option<u32>,
    /// Imagen destino
    #[arg(long, value_name = "PATH")]
    to_image: Option<PathBuf>,
    /// Conservar firmas/GUIDs del origen (para arranque con BCD existente)
    #[arg(long)]
    preserve_ids: bool,
    /// Regenerar identificadores aunque el disco contenga particiones de arranque
    #[arg(long)]
    force_new_ids: bool,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar los dispositivos
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct CloneArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Número de partición origen
    #[arg(long)]
    partition: u32,
    /// Disco físico destino
    #[arg(long, value_name = "N")]
    to_disk: Option<u32>,
    /// Imagen destino
    #[arg(long, value_name = "PATH")]
    to_image: Option<PathBuf>,
    /// Número de partición destino existente a sobrescribir (si se omite, crea una partición nueva)
    #[arg(long)]
    dest_partition: Option<u32>,
    /// Nombre de la nueva partición (solo GPT)
    #[arg(long)]
    name: Option<String>,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar los dispositivos
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct LabelArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Número de partición
    #[arg(long)]
    partition: u32,
    /// Nueva etiqueta del volumen (vacía para quitarla)
    #[arg(long, default_value = "")]
    label: String,
    /// Confirma la operación
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar el sistema
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct ConvertArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Esquema de destino: gpt o mbr
    #[arg(long, value_parser = ["gpt", "mbr"])]
    scheme: String,
    /// Confirma la operación destructiva sobre la tabla de particiones
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar el disco
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct ListArgs {
    /// Archivo de imagen de disco a inspeccionar en lugar de los discos físicos
    #[arg(long, value_name = "PATH")]
    image: Option<PathBuf>,
    /// Salida en formato JSON
    #[arg(long)]
    json: bool,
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
            _ => Err("Indica exactamente uno de --disk N o --image PATH.".into()),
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
    /// Valida y describe la operación sin modificar el disco
    #[arg(long)]
    dry_run: bool,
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
    /// Crea una partición lógica dentro de la partición extendida MBR existente
    #[arg(long)]
    logical: bool,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar el disco
    #[arg(long)]
    dry_run: bool,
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
    /// Valida y describe la operación sin modificar el disco
    #[arg(long)]
    dry_run: bool,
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
    /// Valida y describe la operación sin modificar el disco
    #[arg(long)]
    dry_run: bool,
    /// Modifica solo la tabla de particiones (ignora el sistema de archivos)
    #[arg(long)]
    table_only: bool,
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
    /// Valida y describe la operación sin modificar el disco
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct EditArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Número de partición
    #[arg(long)]
    partition: u32,
    /// Nombre GPT (vacío para borrar)
    #[arg(long)]
    name: Option<String>,
    /// GUID de tipo GPT
    #[arg(long)]
    gpt_type: Option<String>,
    /// Atributos GPT (decimal o 0x... hexadecimal)
    #[arg(long)]
    attributes: Option<String>,
    /// Tipo MBR (por ejemplo 0x07 o 0x17)
    #[arg(long)]
    mbr_type: Option<String>,
    /// Marca la partición MBR como activa
    #[arg(long)]
    active: bool,
    /// Quita la marca activa de la partición MBR
    #[arg(long)]
    inactive: bool,
    /// Oculta la partición (subtipo oculto MBR o atributo GPT bit 62)
    #[arg(long)]
    hide: bool,
    /// Muestra la partición (quita el subtipo oculto MBR o el atributo GPT bit 62)
    #[arg(long)]
    show: bool,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar el disco
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct MkfsArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Número de partición
    #[arg(long)]
    partition: u32,
    /// Sistema de archivos: ntfs, fat32 o exfat
    #[arg(long, value_parser = ["ntfs", "fat32", "exfat"])]
    fs: String,
    /// Etiqueta del volumen
    #[arg(long, default_value = "")]
    label: String,
    /// Formateo completo (por defecto rápido)
    #[arg(long)]
    full: bool,
    /// Si el volumen está en uso, intentar desmontaje forzado (puede interrumpir programas)
    #[arg(long)]
    force_dismount: bool,
    /// Cerrar aplicaciones que usan el volumen mediante Restart Manager
    #[arg(long)]
    close_handles: bool,
    /// Confirma la operación destructiva
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar el disco
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct LetterArgs {
    #[command(flatten)]
    device: DeviceArgs,
    /// Número de partición
    #[arg(long)]
    partition: u32,
    /// Letra de unidad a asignar (A-Z)
    #[arg(long, allow_hyphen_values = true)]
    drive: Option<String>,
    /// Quita la letra de unidad actual
    #[arg(long)]
    remove: bool,
    /// Confirma la operación
    #[arg(long)]
    yes: bool,
    /// Valida y describe la operación sin modificar el sistema
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct RecoverArgs {
    /// Número de disco físico cuyo journal se quiere recuperar
    #[arg(long)]
    disk: u32,
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.get(1).map(String::as_str) == Some("--partwin-enum-handles") {
        let volume = raw_args.get(2).map(String::as_str).unwrap_or_default();
        return if partwin_core::fs::handles::run_handle_enumeration_helper(volume).is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let cli = Cli::parse();
    let log_file = cli.log_file.clone();
    if let Some(path) = &log_file {
        append_cli_log(
            path,
            &format!("start args=\"{}\"", redacted_cli_args()),
        );
    }
    match run(cli) {
        Ok(()) => {
            if let Some(path) = &log_file {
                append_cli_log(path, "ok");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            if let Some(path) = &log_file {
                append_cli_log(path, &format!("error: {err}"));
            }
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn redacted_cli_args() -> String {
    let mut output = Vec::new();
    let mut redact_next = false;
    for arg in std::env::args().skip(1) {
        if redact_next {
            output.push("<oculto>".to_string());
            redact_next = false;
            continue;
        }
        if arg == "--recovery-password" {
            output.push(arg);
            redact_next = true;
        } else if arg.starts_with("--recovery-password=") {
            output.push("--recovery-password=<oculto>".to_string());
        } else {
            output.push(arg);
        }
    }
    output.join(" ")
}

fn append_cli_log(path: &Path, message: &str) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{unix}] {message}");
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
        Command::Recover(args) => recover_command(args),
        Command::Edit(args) => edit_command(args),
        Command::Mkfs(args) => mkfs_command(args),
        Command::Letter(args) => letter_command(args),
        Command::Convert(args) => convert_command(args),
        Command::Label(args) => label_command(args),
        Command::Clone(args) => clone_command(args),
        Command::CloneDisk(args) => clone_disk_command(args),
        Command::Backup(args) => backup_command(args),
        Command::Restore(args) => restore_command(args),
        Command::Offline(args) => offline_command(args),
        Command::RepairBoot(args) => repair_boot_command(args),
        Command::BitLocker(args) => bitlocker_command(args),
        Command::BootWinpe(args) => boot_winpe_command(args),
        Command::Diagnose(args) => diagnose_command(args),
    }
}

fn diagnose_command(args: DiagnoseArgs) -> Result<(), String> {
    let report =
        partwin_core::diagnostics::build_diagnostics_report(args.queue.as_deref(), args.include_logs);
    if let Some(path) = &args.output {
        partwin_core::diagnostics::write_diagnostics_report(&report, path)
            .map_err(|err| err.to_string())?;
        println!("Diagnóstico escrito en {}.", path.display());
        return Ok(());
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|err| err.to_string())?
        );
        return Ok(());
    }
    println!("Diagnóstico de PartWin:");
    println!(
        "  Versión: {} | {} {} | administrador: {}",
        report.partwin_version,
        report.os,
        report.arch,
        if report.elevated { "sí" } else { "no" }
    );
    println!(
        "  Cola offline: {} ({})",
        report.queue.path,
        if report.queue.exists {
            "presente"
        } else {
            "no existe"
        }
    );
    if let Some(err) = &report.queue.error {
        println!("    Error al leer la cola: {err}");
    } else {
        println!(
            "    Operaciones: {} (pendientes {}, en ejecución {}, completadas {}, fallidas {})",
            report.queue.total,
            report.queue.pending,
            report.queue.running,
            report.queue.done,
            report.queue.failed
        );
        for operation in &report.queue.operations {
            println!(
                "    #{} [{}] {} (intentos {}){}",
                operation.id,
                operation.state,
                operation.label,
                operation.attempts,
                operation
                    .error
                    .as_ref()
                    .map(|err| format!(" | error: {err}"))
                    .unwrap_or_default()
            );
        }
    }
    if let Some(err) = &report.suspended_bitlocker_error {
        println!("  BitLocker suspendido: error al leer estado: {err}");
    } else if report.suspended_bitlocker_volumes.is_empty() {
        println!("  BitLocker suspendido: ninguno");
    } else {
        println!(
            "  BitLocker suspendido: {}",
            report.suspended_bitlocker_volumes.join(", ")
        );
    }
    if let Some(err) = &report.pending_journal_error {
        println!("  Journals pendientes: error al consultar: {err}");
    } else if report.pending_journal_disks.is_empty() {
        println!("  Journals pendientes: ninguno");
    } else {
        println!(
            "  Journals pendientes en discos: {}",
            report
                .pending_journal_disks
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if let Some(err) = &report.disks_error {
        println!("  Discos: error al enumerar: {err}");
    } else {
        println!("  Discos detectados: {}", report.disks.len());
        for disk in &report.disks {
            println!(
                "    Disco {} {}: {} ({} B/sector, {}), {} partición(es)",
                disk.index,
                disk.path,
                format_size(disk.size_bytes),
                disk.sector_size,
                disk.scheme.to_uppercase(),
                disk.partitions.len()
            );
        }
    }
    let bitlocker = &report.bitlocker_system_volume;
    if let Some(err) = &bitlocker.error {
        println!("  BitLocker C: error al consultar: {err}");
    } else if !bitlocker.supported || !bitlocker.exists {
        println!(
            "  BitLocker C: soporte={} existe={}",
            bitlocker.supported, bitlocker.exists
        );
    } else {
        println!(
            "  BitLocker C: {} | protección {} | {} | {:.0}%",
            bitlocker.volume_status,
            if bitlocker.protection { "activada" } else { "desactivada" },
            if bitlocker.locked { "bloqueado" } else { "desbloqueado" },
            bitlocker.encryption_percentage.unwrap_or(0.0)
        );
    }
    println!(
        "  Herramientas: manage-bde {}, bcdboot {}, powershell {} (SystemRoot {})",
        if report.tools.manage_bde { "sí" } else { "no" },
        if report.tools.bcdboot { "sí" } else { "no" },
        if report.tools.powershell { "sí" } else { "no" },
        report.tools.system_root
    );
    if args.include_logs {
        println!(
            "  Logs incluidos: {} archivo(s) (tail máx. 32 KiB por archivo)",
            report.logs.len()
        );
    }
    Ok(())
}

fn boot_winpe_command(args: BootWinpeArgs) -> Result<(), String> {
    if args.remove {
        if args.wim.is_some() || args.sdi.is_some() || args.staging_dir.is_some() {
            return Err("--remove no se combina con --wim, --sdi ni --staging-dir.".into());
        }
        if !args.dry_run {
            require_yes(args.yes, "quitar la entrada de arranque WinPE")?;
        }
        let report = partwin_core::winpe_boot::remove_winpe_boot(args.dry_run)
            .map_err(describe_error)?;
        if report.dry_run {
            println!(
                "[dry-run] Se quitaría la entrada BCD {} y los archivos preparados.",
                report.entry_id
            );
        } else {
            println!(
                "Entrada WinPE {} quitada (entrada BCD eliminada: {}, archivos eliminados: {}).",
                report.entry_id,
                if report.removed_entry { "sí" } else { "no estaba" },
                report.removed_files.len()
            );
        }
        return Ok(());
    }
    let wim = args
        .wim
        .ok_or_else(|| "Indica --wim PATH o usa --remove.".to_string())?;
    let sdi = args
        .sdi
        .ok_or_else(|| "Indica --sdi PATH.".to_string())?;
    if !args.dry_run {
        require_yes(args.yes, "programar el próximo arranque en WinPE")?;
    }
    let report = partwin_core::winpe_boot::schedule_winpe_boot(
        &wim,
        &sdi,
        args.staging_dir.as_deref(),
        Some(&args.description),
        args.dry_run,
    )
    .map_err(describe_error)?;
    if report.dry_run {
        println!(
            "[dry-run] Se prepararía WinPE ({}) en {} y se programaría la entrada BCD {} para el próximo arranque.",
            report.firmware,
            report.staging_dir.display(),
            report.entry_id
        );
    } else {
        println!(
            "Próximo arranque programado en WinPE ({}): entrada BCD {}, staging {}.",
            report.firmware,
            report.entry_id,
            report.staging_dir.display()
        );
    }
    Ok(())
}

fn bitlocker_command(args: BitLockerArgs) -> Result<(), String> {
    let queue_path = args
        .queue
        .clone()
        .unwrap_or_else(default_offline_queue_path);
    match args.command {
        BitLockerCommand::Status { volume, json } => {
            let status = partwin_core::bitlocker::query_volume(&volume)
                .map_err(|err| err.to_string())?;
            if json {
                let value = serde_json::json!({
                    "volume": status.volume,
                    "supported": status.supported,
                    "exists": status.exists,
                    "volumeStatus": status.volume_status.label(),
                    "protection": status.is_protected(),
                    "locked": status.is_locked(),
                    "encryptionPercentage": status.encryption_percentage,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).map_err(|err| err.to_string())?
                );
            } else if !status.supported {
                println!(
                    "BitLocker no está disponible en este entorno (cmdlets de PowerShell ausentes)."
                );
            } else if !status.exists {
                println!("El volumen {} no tiene BitLocker asociado.", status.volume);
            } else {
                let lock_text = match status.lock {
                    partwin_core::BitLockerLock::Locked => "bloqueado",
                    partwin_core::BitLockerLock::Unlocked => "desbloqueado",
                    partwin_core::BitLockerLock::Unknown => "desconocido",
                };
                println!(
                    "Volumen {}: estado {}, protección {}, {} ({}% cifrado).",
                    status.volume,
                    status.volume_status.label(),
                    if status.is_protected() { "activada" } else { "desactivada" },
                    lock_text,
                    status
                        .encryption_percentage
                        .map(|value| format!("{value:.0}"))
                        .unwrap_or_else(|| "?".into())
                );
            }
        }
        BitLockerCommand::Suspend { volume, yes } => {
            require_yes(yes, "suspender la protección de BitLocker")?;
            let changed = partwin_core::bitlocker::suspend_protection(&volume)
                .map_err(|err| err.to_string())?;
            if changed {
                offline::record_suspended_bitlocker_volume(&queue_path, &volume)
                    .map_err(|err| err.to_string())?;
                println!(
                    "Protección BitLocker suspendida en {volume}; se reactivará al finalizar la cola offline o con 'partwin bitlocker resume --volume {volume}'."
                );
            } else {
                println!("La protección BitLocker de {volume} no estaba activa o el volumen no está cifrado; sin cambios.");
            }
        }
        BitLockerCommand::Resume { volume, yes } => {
            require_yes(yes, "reactivar la protección de BitLocker")?;
            let changed = partwin_core::bitlocker::resume_protection(&volume)
                .map_err(|err| err.to_string())?;
            let _ = offline::remove_suspended_bitlocker_volume(&queue_path, &volume);
            println!(
                "Protección BitLocker de {volume} {}.",
                if changed { "reactivada" } else { "ya estaba activa o el volumen no está cifrado" }
            );
        }
        BitLockerCommand::Unlock {
            volume,
            recovery_password,
            recovery_password_stdin,
        } => {
            if recovery_password.is_some() && recovery_password_stdin {
                return Err("Usa solo uno de --recovery-password o --recovery-password-stdin.".into());
            }
            let mut secret = if recovery_password_stdin {
                let mut line = String::new();
                std::io::stdin()
                    .read_line(&mut line)
                    .map_err(|err| format!("no se pudo leer la contraseña por stdin: {err}"))?;
                line
            } else {
                recovery_password.ok_or_else(|| {
                    "Indica --recovery-password o --recovery-password-stdin.".to_string()
                })?
            };
            let result = partwin_core::bitlocker::unlock_volume(&volume, &secret);
            secret.clear();
            result.map_err(|err| err.to_string())?;
            println!("Volumen BitLocker {volume} desbloqueado.");
        }
        BitLockerCommand::Lock {
            volume,
            force_dismount,
            yes,
        } => {
            require_yes(yes, "bloquear un volumen BitLocker")?;
            partwin_core::bitlocker::lock_volume(&volume, force_dismount)
                .map_err(|err| err.to_string())?;
            println!("Volumen BitLocker {volume} bloqueado.");
        }
    }
    Ok(())
}

fn repair_boot_command(args: RepairBootArgs) -> Result<(), String> {
    if args.dry_run {
        let report = partwin_core::repair_boot_on_disk(
            args.disk,
            args.partition,
            args.windows_dir.as_deref(),
            args.firmware.as_deref(),
            true,
        )
        .map_err(describe_error)?;
        println!(
            "[dry-run] Se repararía el BCD del disco {} (partición destino {}, firmware {}) usando {}; no se realizaron cambios.",
            report.disk_index, report.target_partition, report.firmware, report.windows_dir
        );
        return Ok(());
    }
    require_yes(args.yes, "reparar el BCD/arranque")?;
    let report = partwin_core::repair_boot_on_disk(
        args.disk,
        args.partition,
        args.windows_dir.as_deref(),
        args.firmware.as_deref(),
        false,
    )
    .map_err(describe_error)?;
    println!(
        "BCD reparado en el disco {} (partición {}, firmware {}): {}{}",
        report.disk_index,
        report.target_partition,
        report.firmware,
        report.bcd_path,
        if report.bcdboot_output.is_empty() {
            String::new()
        } else {
            format!(" ({})", report.bcdboot_output.replace('\n', " "))
        }
    );
    Ok(())
}

fn offline_command(args: OfflineArgs) -> Result<(), String> {
    let queue_path = args
        .queue
        .clone()
        .unwrap_or_else(default_offline_queue_path);
    let mut queue = OfflineQueue::load(&queue_path).map_err(|err| err.to_string())?;
    let mut enqueue = |operation: OfflineOperation| -> Result<(), String> {
        let label = operation.label();
        if args.dry_run {
            println!("[dry-run] Se encolaría: {label}");
            return Ok(());
        }
        if !args.yes {
            return Err(
                "encolar una operación offline es destructiva cuando la ejecute el agente; vuelve a ejecutar con --yes para confirmar."
                    .into(),
            );
        }
        let id = queue.enqueue(operation);
        queue
            .save_atomic(&queue_path)
            .map_err(|err| err.to_string())?;
        println!(
            "Operación offline #{id} encolada en {}: {label}",
            queue_path.display()
        );
        Ok(())
    };
    match args.command {
        OfflineCommand::AddFormat(a) => {
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            enqueue(OfflineOperation::FormatPartition {
                disk,
                partition: a.partition,
                filesystem: a.fs,
                label: a.label,
                quick: !a.full,
                force_dismount: a.force_dismount,
                close_handles: a.close_handles,
            })?;
        }
        OfflineCommand::AddResize(a) => {
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            enqueue(OfflineOperation::ResizePartition {
                disk,
                partition: a.partition,
                new_size_bytes: parse_size(&a.size)?,
                table_only: a.table_only,
            })?;
        }
        OfflineCommand::AddMove(a) => {
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            enqueue(OfflineOperation::MovePartition {
                disk,
                partition: a.partition,
                delta_bytes: parse_signed_size(&a.delta)?,
            })?;
        }
        OfflineCommand::AddEdit(a) => {
            if a.active && a.inactive {
                return Err("No se pueden usar --active e --inactive a la vez.".into());
            }
            if a.hide && a.show {
                return Err("No se pueden usar --hide y --show a la vez.".into());
            }
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            let gpt_type_guid = match &a.gpt_type {
                Some(text) => Some(
                    gpt::parse_guid(text)
                        .ok_or_else(|| format!("GUID de tipo GPT inválido: '{text}'"))?,
                ),
                None => None,
            };
            let attributes = match &a.attributes {
                Some(text) => Some(parse_u64_hex(text)?),
                None => None,
            };
            let mbr_type = match &a.mbr_type {
                Some(text) => Some(parse_mbr_type(text)?),
                None => None,
            };
            let active = if a.active {
                Some(true)
            } else if a.inactive {
                Some(false)
            } else {
                None
            };
            let hidden = if a.hide {
                Some(true)
            } else if a.show {
                Some(false)
            } else {
                None
            };
            enqueue(OfflineOperation::EditPartition {
                disk,
                partition: a.partition,
                update: PartitionMetadataUpdate {
                    name: a.name,
                    gpt_type_guid,
                    attributes,
                    mbr_type,
                    active,
                    hidden,
                },
            })?;
        }
        OfflineCommand::AddLabel(a) => {
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            enqueue(OfflineOperation::SetLabel {
                disk,
                partition: a.partition,
                label: a.label,
            })?;
        }
        OfflineCommand::AddLetter(a) => {
            if a.remove && a.drive.is_some() {
                return Err("No se pueden usar --drive y --remove a la vez.".into());
            }
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            let letter = if a.remove { None } else { a.drive };
            enqueue(OfflineOperation::SetLetter {
                disk,
                partition: a.partition,
                letter,
            })?;
        }
        OfflineCommand::AddConvert(a) => {
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            enqueue(OfflineOperation::ConvertScheme {
                disk,
                scheme: a.scheme,
            })?;
        }
        OfflineCommand::AddCreate(a) => {
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            let mut options = CreatePartitionOptions::new(parse_size(&a.size)?);
            options.name = a.name;
            options.alignment_bytes = parse_size(&a.align)?;
            options.gpt_type_guid = match &a.gpt_type {
                Some(text) => Some(
                    gpt::parse_guid(text)
                        .ok_or_else(|| format!("GUID de tipo GPT inválido: '{text}'"))?,
                ),
                None => None,
            };
            options.mbr_type = match &a.mbr_type {
                Some(text) => Some(parse_mbr_type(text)?),
                None => None,
            };
            options.logical = a.logical;
            enqueue(OfflineOperation::CreatePartition { disk, options })?;
        }
        OfflineCommand::AddDelete(a) => {
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            enqueue(OfflineOperation::DeletePartition {
                disk,
                partition: a.partition,
            })?;
        }
        OfflineCommand::AddClone(a) => {
            let source_disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            let dest_disk = offline::capture_disk_ref(a.to_disk).map_err(describe_error)?;
            if a.disk == a.to_disk && a.dest_partition == Some(a.partition) {
                return Err("La partición destino es la misma que la partición origen.".into());
            }
            enqueue(OfflineOperation::ClonePartition {
                source_disk,
                source_partition: a.partition,
                dest_disk,
                dest_partition: a.dest_partition,
                name: a.name,
            })?;
        }
        OfflineCommand::AddCloneDisk(a) => {
            let source_disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            let dest_disk = offline::capture_disk_ref(a.to_disk).map_err(describe_error)?;
            if a.disk == a.to_disk {
                return Err("El disco origen y el destino son el mismo dispositivo.".into());
            }
            enqueue(OfflineOperation::CloneDisk {
                source_disk,
                dest_disk,
                new_ids: !a.preserve_ids,
                force_new_ids: a.force_new_ids,
                resize_partitions: true,
                shares: Vec::new(),
            })?;
        }
        OfflineCommand::AddBackup(a) => {
            let source_disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            enqueue(OfflineOperation::Backup {
                source_disk,
                partition: a.partition,
                file: a.file.to_string_lossy().into_owned(),
                compress: a.compress,
            })?;
        }
        OfflineCommand::AddRestore(a) => {
            let dest_disk = offline::capture_disk_ref(a.to_disk).map_err(describe_error)?;
            enqueue(OfflineOperation::Restore {
                file: a.file.to_string_lossy().into_owned(),
                dest_disk,
                dest_partition: a.partition,
            })?;
        }
        OfflineCommand::AddRepairBoot(a) => {
            let disk = offline::capture_disk_ref(a.disk).map_err(describe_error)?;
            enqueue(OfflineOperation::RepairBoot {
                disk,
                windows_partition: a.partition,
                windows_dir: a
                    .windows_dir
                    .map(|path| path.to_string_lossy().into_owned()),
                firmware: a.firmware,
            })?;
        }
        OfflineCommand::List { json } => {
            if json {
                let text = serde_json::to_string_pretty(&queue)
                    .map_err(|err| format!("no se pudo serializar la cola: {err}"))?;
                println!("{text}");
            } else {
                println!("Cola offline: {}", queue_path.display());
                if queue.operations.is_empty() {
                    println!("  (vacía)");
                }
                for entry in &queue.operations {
                    let detail = entry
                        .error
                        .as_deref()
                        .or(entry.result.as_deref())
                        .unwrap_or("");
                    println!(
                        "  #{} [{}] {} {}",
                        entry.id,
                        entry.state.label(),
                        entry.operation.label(),
                        detail
                    );
                }
            }
        }
        OfflineCommand::Remove { id } => {
            queue.remove(id).map_err(|err| err.to_string())?;
            queue
                .save_atomic(&queue_path)
                .map_err(|err| err.to_string())?;
            println!("Operación offline #{id} quitada de la cola.");
        }
        OfflineCommand::Reset { id } => {
            let count = queue.reset(id).map_err(|err| err.to_string())?;
            queue
                .save_atomic(&queue_path)
                .map_err(|err| err.to_string())?;
            println!("{count} operaciones offline rearmadas como pendientes.");
        }
        OfflineCommand::Clear => {
            let count = queue.clear();
            queue
                .save_atomic(&queue_path)
                .map_err(|err| err.to_string())?;
            println!("{count} operaciones quitadas de la cola offline.");
        }
    }
    Ok(())
}

fn resolve_clone_location(target: &Target) -> partwin_core::CloneLocation {
    match target {
        Target::Disk(index) => partwin_core::CloneLocation::Physical(*index),
        Target::Image(path) => partwin_core::CloneLocation::Image(path.clone()),
    }
}

fn resolve_destination(
    to_disk: &Option<u32>,
    to_image: &Option<PathBuf>,
) -> Result<Target, String> {
    match (to_disk, to_image) {
        (Some(index), None) => Ok(Target::Disk(*index)),
        (None, Some(path)) => Ok(Target::Image(path.clone())),
        _ => Err("Indica exactamente uno de --to-disk N o --to-image PATH.".into()),
    }
}

fn backup_command(args: BackupArgs) -> Result<(), String> {
    let source_target = args.device.resolve()?;
    let source_location = resolve_clone_location(&source_target);
    if args.dry_run {
        let disk = inspect_target(&source_target)?;
        match args.partition {
            Some(number) => {
                let partition = find_partition(&disk, number)?;
                println!(
                    "[dry-run] Se crearía un backup de la partición {} ({}) en {} ({}); no se modificó nada.",
                    number,
                    format_size(partition.size_bytes),
                    args.file.display(),
                    if args.compress {
                        "comprimido"
                    } else {
                        "sin compresión"
                    }
                );
            }
            None => println!(
                "[dry-run] Se crearía un backup del disco completo {} ({}) en {} ({}); no se modificó nada.",
                disk.path,
                format_size(disk.size_bytes),
                args.file.display(),
                if args.compress {
                    "comprimido"
                } else {
                    "sin compresión"
                }
            ),
        }
        return Ok(());
    }
    if args.file.exists() && !args.yes {
        return Err(format!(
            "el archivo de backup {} ya existe; vuelve a ejecutar con --yes para sobrescribirlo.",
            args.file.display()
        ));
    }
    let mut progress = |_done: u64, _total: u64| {};
    let report = partwin_core::backup_between_locations(
        &source_location,
        args.partition,
        &args.file,
        args.compress,
        &mut progress,
        &|| false,
    )
    .map_err(describe_error)?;
    println!(
        "Backup de {} creado en {}: {} de datos, archivo {}, SHA-256 {}.",
        report.info.kind.label(),
        args.file.display(),
        format_size(report.info.payload_bytes),
        format_size(report.archive_bytes),
        report.info.sha256
    );
    Ok(())
}

fn restore_command(args: RestoreArgs) -> Result<(), String> {
    let dest_target = resolve_destination(&args.to_disk, &args.to_image)?;
    let dest_location = resolve_clone_location(&dest_target);
    let info = partwin_core::inspect_backup(&args.file).map_err(|err| err.to_string())?;
    if args.dry_run {
        let preview = partwin_core::preview_restore_backup(
            &args.file,
            &dest_location,
            args.partition,
        )
        .map_err(|err| err.to_string())?;
        match preview.kind {
            partwin_core::BackupKind::Disk => {
                println!(
                    "[dry-run] Se restauraría el backup del disco ({} datos, SHA-256 {}) sobre {} ({}); no se realizaron cambios.",
                    format_size(info.payload_bytes),
                    info.sha256,
                    dest_target_name(&dest_target),
                    format_size(preview.dest_size_bytes)
                );
                if preview.copy_bytes < preview.payload_bytes {
                    println!(
                        "[dry-run] El destino es más pequeño que el disco de origen: se restaurarán {} (tabla y particiones que entran) y se descartará la cola no particionada.",
                        format_size(preview.copy_bytes)
                    );
                }
            }
            partwin_core::BackupKind::Partition => {
                if preview.new_partition {
                    println!(
                        "[dry-run] Se restauraría el backup de la partición ({} datos, SHA-256 {}) creando la partición nueva {} en offset {} de {} ({}); no se realizaron cambios.",
                        format_size(info.payload_bytes),
                        info.sha256,
                        preview.dest_partition,
                        format_size(preview.dest_offset_bytes),
                        dest_target_name(&dest_target),
                        format_size(preview.dest_size_bytes)
                    );
                } else {
                    println!(
                        "[dry-run] Se restauraría el backup de la partición ({} datos, SHA-256 {}) sobre la partición {} (offset {}) de {}; no se realizaron cambios.",
                        format_size(info.payload_bytes),
                        info.sha256,
                        preview.dest_partition,
                        format_size(preview.dest_offset_bytes),
                        dest_target_name(&dest_target)
                    );
                }
            }
        }
        return Ok(());
    }
    require_yes(args.yes, "restaurar un backup")?;
    let mut progress = |_done: u64, _total: u64| {};
    let report = partwin_core::restore_backup_between_locations(
        &args.file,
        &dest_location,
        args.partition,
        &mut progress,
        &|| false,
    )
    .map_err(describe_error)?;
    match report.kind {
        partwin_core::BackupKind::Disk => println!(
            "Backup de disco restaurado en {}: {} escritos, SHA-256 {}.",
            dest_target_name(&dest_target),
            format_size(report.bytes_written),
            report.sha256
        ),
        partwin_core::BackupKind::Partition => println!(
            "Backup de partición restaurado en la partición {} de {} (offset {}): {} escritos, SHA-256 {}.",
            report.dest_partition,
            if report.new_partition {
                format!("{} (partición nueva)", dest_target_name(&dest_target))
            } else {
                dest_target_name(&dest_target)
            },
            format_size(report.dest_offset_bytes),
            format_size(report.bytes_written),
            report.sha256
        ),
    }
    Ok(())
}

fn dest_target_name(target: &Target) -> String {
    match target {
        Target::Disk(index) => format!("el disco {index}"),
        Target::Image(path) => path.display().to_string(),
    }
}

fn clone_disk_command(args: CloneDiskArgs) -> Result<(), String> {
    let source_target = args.device.resolve()?;
    let dest_target = match (&args.to_disk, &args.to_image) {
        (Some(index), None) => Target::Disk(*index),
        (None, Some(path)) => Target::Image(path.clone()),
        _ => return Err("Indica exactamente uno de --to-disk N o --to-image PATH.".into()),
    };
    let source_location = match &source_target {
        Target::Disk(index) => partwin_core::CloneLocation::Physical(*index),
        Target::Image(path) => partwin_core::CloneLocation::Image(path.clone()),
    };
    let dest_location = match &dest_target {
        Target::Disk(index) => partwin_core::CloneLocation::Physical(*index),
        Target::Image(path) => partwin_core::CloneLocation::Image(path.clone()),
    };
    let new_ids = !args.preserve_ids;
    if args.dry_run {
        let preview = partwin_core::preview_clone_disk(&source_location, &dest_location, new_ids)
            .map_err(|err| err.to_string())?;
        println!(
            "[dry-run] Se clonarían {} particiones ({} de datos) desde un disco de {} a un destino de {} con {}; no se realizaron cambios.",
            preview.partitions,
            format_size(preview.bytes_copied),
            format_size(preview.source_size_bytes),
            format_size(preview.dest_size_bytes),
            if preview.new_ids {
                "identificadores nuevos"
            } else {
                "identificadores preservados"
            }
        );
        if preview.boot_partitions {
            println!(
                "[dry-run] Aviso: el disco origen contiene una partición de arranque (ESP o activa).{}",
                if preview.new_ids && !args.force_new_ids {
                    " Con identificadores nuevos habría que reparar el BCD; usa --preserve-ids o --force-new-ids."
                } else {
                    ""
                }
            );
        }
        if preview.boot_partitions && preview.new_ids && !args.force_new_ids {
            return Err("el disco origen contiene una partición de arranque (ESP o activa); usa --preserve-ids para conservar los identificadores o --force-new-ids para regenerarlos asumiendo que habrá que reparar el BCD.".into());
        }
        return Ok(());
    }
    require_yes(args.yes, "clonar un disco completo")?;
    let mut progress = |_done: u64, _total: u64| {};
    let report = partwin_core::clone_disk_between_locations(
        &source_location,
        &dest_location,
        new_ids,
        args.force_new_ids,
        &mut progress,
        &|| false,
    )
    .map_err(|err| err.to_string())?;
    println!(
        "Disco clonado: {} particiones, {} copiados, SHA-256 {}.",
        report.partitions_copied,
        format_size(report.bytes_copied),
        report.sha256
    );
    Ok(())
}

fn clone_command(args: CloneArgs) -> Result<(), String> {
    let source_target = args.device.resolve()?;
    let dest_target = match (&args.to_disk, &args.to_image) {
        (Some(index), None) => Target::Disk(*index),
        (None, Some(path)) => Target::Image(path.clone()),
        _ => return Err("Indica exactamente uno de --to-disk N o --to-image PATH.".into()),
    };
    let source_location = match &source_target {
        Target::Disk(index) => partwin_core::CloneLocation::Physical(*index),
        Target::Image(path) => partwin_core::CloneLocation::Image(path.clone()),
    };
    let dest_location = match &dest_target {
        Target::Disk(index) => partwin_core::CloneLocation::Physical(*index),
        Target::Image(path) => partwin_core::CloneLocation::Image(path.clone()),
    };
    let clone_target = match args.dest_partition {
        Some(partition_number) => partwin_core::ClonePartitionTarget::Existing { partition_number },
        None => partwin_core::ClonePartitionTarget::New {
            name: args.name.clone(),
        },
    };
    if args.dry_run {
        let preview = partwin_core::preview_clone_partition(
            &source_location,
            args.partition,
            &dest_location,
            &clone_target,
        )
        .map_err(|err| err.to_string())?;
        let action = if preview.new_partition {
            format!("se crearía la partición {}", preview.dest_partition)
        } else {
            format!("se sobrescribiría la partición {}", preview.dest_partition)
        };
        println!(
            "[dry-run] Se clonaría la partición {} ({} en offset {}) a la partición destino {} ({} en offset {}): {}; no se realizaron cambios.",
            preview.source_partition,
            format_size(preview.source_size_bytes),
            format_size(preview.source_offset_bytes),
            preview.dest_partition,
            format_size(preview.dest_size_bytes),
            format_size(preview.dest_offset_bytes),
            action
        );
        return Ok(());
    }
    require_yes(args.yes, "clonar una partición")?;
    let mut progress = |_done: u64, _total: u64| {};
    let report = partwin_core::clone_partition_between_locations(
        &source_location,
        args.partition,
        &dest_location,
        clone_target,
        &mut progress,
        &|| false,
    )
    .map_err(|err| err.to_string())?;
    println!(
        "Partición {} clonada en la partición {} ({} copiados, SHA-256 {}).",
        report.source_partition,
        report.dest_partition,
        format_size(report.bytes_copied),
        report.sha256
    );
    Ok(())
}

fn list_command(args: ListArgs) -> Result<(), String> {
    if let Some(path) = args.image {
        let mut device = ImageDevice::open(&path, 512).map_err(|err| err.to_string())?;
        let journal_path = image_journal_path(&path);
        recover_journal(&mut device, &journal_path).map_err(|err| err.to_string())?;
        recover_move_plan(&mut device, &journal_path).map_err(|err| err.to_string())?;
        partwin_core::recover_clone_plan(&mut device, &journal_path)
            .map_err(|err| err.to_string())?;
        partwin_core::recover_disk_clone_plan(&mut device, &journal_path)
            .map_err(|err| err.to_string())?;
        partwin_core::recover_restore_plan(&mut device, &journal_path)
            .map_err(|err| err.to_string())?;
        let sector_size = device.sector_size();
        let table = TableModel::read_from(&mut device).map_err(|err| err.to_string())?;
        let info = DiskInfo {
            index: 0,
            path: path.display().to_string(),
            size_bytes: device.size_bytes(),
            sector_size,
            table: table.to_partition_table(sector_size),
        };
        if args.json {
            print_json(&[info]);
        } else {
            print_disk(&info);
        }
        return Ok(());
    }

    report_pending_recoveries();
    let disks = enumerate_disks().map_err(describe_error)?;
    if args.json {
        print_json(&disks);
    } else {
        if disks.is_empty() {
            println!("No se encontraron discos físicos.");
        }
        for disk in &disks {
            print_disk(disk);
        }
    }
    Ok(())
}

fn format_command(args: FormatArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    if args.dry_run {
        let scheme = args.scheme.to_uppercase();
        match &target {
            Target::Disk(index) => {
                let device = PhysicalDiskDevice::open_read_only(*index).map_err(describe_error)?;
                println!(
                    "[dry-run] Se formatearía el disco {index} ({} B) como {scheme}; no se realizaron cambios.",
                    device.size_bytes()
                );
            }
            Target::Image(path) => {
                let device = ImageDevice::open(path, 512).map_err(|err| err.to_string())?;
                println!(
                    "[dry-run] Se formatearía la imagen {} ({} B) como {scheme}; no se realizaron cambios.",
                    path.display(),
                    device.size_bytes()
                );
            }
        }
        return Ok(());
    }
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
    recover_move_plan(device, &journal_path).map_err(|err| err.to_string())?;
    partwin_core::recover_clone_plan(device, &journal_path).map_err(|err| err.to_string())?;
    partwin_core::recover_disk_clone_plan(device, &journal_path)
        .map_err(|err| err.to_string())?;
    partwin_core::recover_restore_plan(device, &journal_path)
        .map_err(|err| err.to_string())?;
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
    if scheme == "mbr" {
        let zeros = vec![0u8; sector_size as usize];
        session
            .write_at(sector_size as u64, &zeros)
            .map_err(|err| err.to_string())?;
    }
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
    if args.dry_run {
        let disk = inspect_target(&target)?;
        let kind = if args.logical { "lógica " } else { "" };
        println!(
            "[dry-run] Se crearía una partición {kind}de {} en {} ({}); no se realizaron cambios.",
            format_size(size_bytes),
            disk.path,
            describe_scheme(&disk.table)
        );
        if args.logical && !matches!(disk.table, PartitionTable::Mbr(_)) {
            return Err("Las particiones lógicas solo son válidas en tablas MBR.".into());
        }
        return Ok(());
    }
    require_yes(args.yes, "crear una partición")?;

    let mut options = CreatePartitionOptions::new(size_bytes);
    options.name = args.name.clone();
    options.alignment_bytes = alignment_bytes;
    options.gpt_type_guid = gpt_type_guid;
    options.mbr_type = mbr_type;
    options.logical = args.logical;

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
    let partition = args.partition;
    if args.dry_run {
        let disk = inspect_target(&target)?;
        find_partition(&disk, partition)?;
        println!(
            "[dry-run] Se eliminaría la partición {partition} de {}; no se realizaron cambios.",
            disk.path
        );
        return Ok(());
    }
    require_yes(args.yes, "eliminar una partición")?;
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
    let partition = args.partition;
    if args.dry_run {
        let disk = inspect_target(&target)?;
        let part = find_partition(&disk, partition)?;
        let kind = inspect_partition_fs(&target, part.offset_bytes)?;
        if args.table_only {
            println!(
                "[dry-run] Se modificaría solo la tabla de la partición {partition} a {} (--table-only); no se realizaron cambios.",
                format_size(size_bytes)
            );
        } else {
            match kind {
                FilesystemKind::Ntfs | FilesystemKind::Fat | FilesystemKind::ExFat => println!(
                    "[dry-run] Se redimensionaría la partición {partition} y su sistema de archivos {} a {}; no se realizaron cambios.",
                    kind.label(),
                    format_size(size_bytes)
                ),
                FilesystemKind::Raw => println!(
                    "[dry-run] Se redimensionaría solo la tabla de la partición {partition} (sin FS) a {}; no se realizaron cambios.",
                    format_size(size_bytes)
                ),
                other => {
                    return Err(format!(
                        "sistema de archivos no soportado o no reconocido ({}); para modificar solo la tabla de particiones usa --table-only",
                        other.label()
                    ));
                }
            }
        }
        return Ok(());
    }
    require_yes(args.yes, "redimensionar una partición")?;
    match target {
        Target::Disk(index) => {
            service::resize_physical_partition_with_options(index, partition, size_bytes, args.table_only)
                .map_err(|err| err.to_string())?;
        }
        Target::Image(path) => with_image(&path, |device, journal_path| {
            resize_image_partition(device, journal_path, partition, size_bytes, args.table_only)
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
    table_only: bool,
) -> Result<(), String> {
    recover_journal(device, &journal_path).map_err(|err| err.to_string())?;
    recover_move_plan(device, &journal_path).map_err(|err| err.to_string())?;
    partwin_core::recover_clone_plan(device, &journal_path).map_err(|err| err.to_string())?;
    partwin_core::recover_disk_clone_plan(device, &journal_path)
        .map_err(|err| err.to_string())?;
    partwin_core::recover_restore_plan(device, &journal_path)
        .map_err(|err| err.to_string())?;
    let sector_size = device.sector_size();
    let table = TableModel::read_from(device).map_err(|err| err.to_string())?;
    let partition = table
        .partitions(sector_size)
        .into_iter()
        .find(|partition| partition.number == partition_number)
        .ok_or_else(|| format!("la partición {partition_number} no existe"))?;
    let kind = fs::detect_partition(device, partition.offset_bytes)
        .map_err(|err| err.to_string())?;
    if !table_only && kind != FilesystemKind::Raw {
        return Err(format!(
            "sistema de archivos {} no soportado para resize en imágenes; usa --table-only para modificar solo la tabla de particiones",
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
    let partition = args.partition;
    if args.dry_run {
        let disk = inspect_target(&target)?;
        let part = find_partition(&disk, partition)?;
        println!(
            "[dry-run] Se movería la partición {partition} desde {} con delta {}; no se realizaron cambios.",
            format_size(part.offset_bytes),
            format_signed_size(delta_bytes)
        );
        return Ok(());
    }
    require_yes(args.yes, "mover una partición")?;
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
    recover_move_plan(device, &journal_path).map_err(|err| err.to_string())?;
    partwin_core::recover_clone_plan(device, &journal_path).map_err(|err| err.to_string())?;
    partwin_core::recover_disk_clone_plan(device, &journal_path)
        .map_err(|err| err.to_string())?;
    partwin_core::recover_restore_plan(device, &journal_path)
        .map_err(|err| err.to_string())?;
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
            "{action} es una operación destructiva. Vuelve a ejecutar con --yes para confirmar."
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
                "unidad inválida en '{text}' (usa B, K, M, G o T)"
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

fn recover_command(args: RecoverArgs) -> Result<(), String> {
    let restored = service::recover_disk_journal(args.disk).map_err(|err| err.to_string())?;
    if restored == 0 {
        println!("No había journal pendiente para el disco {}.", args.disk);
    } else {
        println!(
            "Journal del disco {} recuperado: {} regiones restauradas.",
            args.disk, restored
        );
    }
    Ok(())
}

fn inspect_target(target: &Target) -> Result<DiskInfo, String> {
    match target {
        Target::Disk(index) => {
            let mut device = PhysicalDiskDevice::open_read_only(*index).map_err(describe_error)?;
            let sector_size = device.sector_size();
            let table = TableModel::read_from(&mut device).map_err(|err| err.to_string())?;
            Ok(DiskInfo {
                index: *index,
                path: format!(r"\\.\PhysicalDrive{index}"),
                size_bytes: device.size_bytes(),
                sector_size,
                table: table.to_partition_table(sector_size),
            })
        }
        Target::Image(path) => {
            let mut device = ImageDevice::open(path, 512).map_err(|err| err.to_string())?;
            let sector_size = device.sector_size();
            let table = TableModel::read_from(&mut device).map_err(|err| err.to_string())?;
            Ok(DiskInfo {
                index: 0,
                path: path.display().to_string(),
                size_bytes: device.size_bytes(),
                sector_size,
                table: table.to_partition_table(sector_size),
            })
        }
    }
}

fn find_partition(disk: &DiskInfo, number: u32) -> Result<PartitionInfo, String> {
    let partitions: &[PartitionInfo] = match &disk.table {
        PartitionTable::Gpt(table) => &table.partitions,
        PartitionTable::Mbr(table) => &table.partitions,
        PartitionTable::Unknown => &[],
    };
    partitions
        .iter()
        .find(|partition| partition.number == number)
        .cloned()
        .ok_or_else(|| format!("la partición {number} no existe"))
}

fn inspect_partition_fs(target: &Target, offset: u64) -> Result<FilesystemKind, String> {
    match target {
        Target::Disk(index) => {
            let mut device = PhysicalDiskDevice::open_read_only(*index).map_err(describe_error)?;
            fs::detect_partition(&mut device, offset).map_err(|err| err.to_string())
        }
        Target::Image(path) => {
            let mut device = ImageDevice::open(path, 512).map_err(|err| err.to_string())?;
            fs::detect_partition(&mut device, offset).map_err(|err| err.to_string())
        }
    }
}

fn describe_scheme(table: &PartitionTable) -> &'static str {
    match table {
        PartitionTable::Gpt(_) => "GPT",
        PartitionTable::Mbr(_) => "MBR",
        PartitionTable::Unknown => "desconocido",
    }
}

fn partitions_json(partitions: &[PartitionInfo]) -> Vec<Value> {
    partitions
        .iter()
        .map(|partition| {
            json!({
                "number": partition.number,
                "offsetBytes": partition.offset_bytes,
                "sizeBytes": partition.size_bytes,
                "typeId": partition.type_id,
                "typeName": partition.type_name,
                "name": partition.name,
                "uniqueId": partition.unique_id,
                "attributes": partition.attributes,
                "active": partition.active,
            })
        })
        .collect()
}

fn disk_to_json(disk: &DiskInfo) -> Value {
    match &disk.table {
        PartitionTable::Gpt(table) => json!({
            "index": disk.index,
            "path": disk.path,
            "sizeBytes": disk.size_bytes,
            "sectorSize": disk.sector_size,
            "scheme": "gpt",
            "diskGuid": table.disk_guid,
            "diskSignature": Value::Null,
            "partitions": partitions_json(&table.partitions),
        }),
        PartitionTable::Mbr(table) => json!({
            "index": disk.index,
            "path": disk.path,
            "sizeBytes": disk.size_bytes,
            "sectorSize": disk.sector_size,
            "scheme": "mbr",
            "diskGuid": Value::Null,
            "diskSignature": table.disk_signature,
            "partitions": partitions_json(&table.partitions),
        }),
        PartitionTable::Unknown => json!({
            "index": disk.index,
            "path": disk.path,
            "sizeBytes": disk.size_bytes,
            "sectorSize": disk.sector_size,
            "scheme": "unknown",
            "diskGuid": Value::Null,
            "diskSignature": Value::Null,
            "partitions": [],
        }),
    }
}

fn print_json(disks: &[DiskInfo]) {
    let value = Value::Array(disks.iter().map(disk_to_json).collect());
    println!("{}", serde_json::to_string_pretty(&value).unwrap_or_else(|_| "[]".into()));
}
fn report_pending_recoveries() {
    match service::recover_pending_journals() {
        Ok(recoveries) => {
            for recovery in recoveries {
                if let Some(error) = recovery.error {
                    eprintln!(
                        "Aviso: no se pudo recuperar el journal del disco {}: {error}",
                        recovery.disk_index
                    );
                } else if recovery.restored_records > 0 {
                    eprintln!(
                        "Disco {}: journal pendiente recuperado ({} pasos restaurados).",
                        recovery.disk_index, recovery.restored_records
                    );
                }
            }
        }
        Err(err) => eprintln!("Aviso: no se pudieron revisar journals pendientes: {err}"),
    }
}
fn edit_command(args: EditArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    if args.active && args.inactive {
        return Err("No se pueden usar --active e --inactive a la vez.".into());
    }
    if args.hide && args.show {
        return Err("No se pueden usar --hide y --show a la vez.".into());
    }
    let partition = args.partition;
    let gpt_type_guid = match &args.gpt_type {
        Some(text) => Some(
            gpt::parse_guid(text)
                .ok_or_else(|| format!("GUID de tipo GPT inválido: '{text}'"))?,
        ),
        None => None,
    };
    let attributes = match &args.attributes {
        Some(text) => Some(parse_u64_hex(text)?),
        None => None,
    };
    let mbr_type = match &args.mbr_type {
        Some(text) => Some(parse_mbr_type(text)?),
        None => None,
    };
    let active = if args.active {
        Some(true)
    } else if args.inactive {
        Some(false)
    } else {
        None
    };
    let hidden = if args.hide {
        Some(true)
    } else if args.show {
        Some(false)
    } else {
        None
    };
    let update = PartitionMetadataUpdate {
        name: args.name.clone(),
        gpt_type_guid,
        attributes,
        mbr_type,
        active,
        hidden,
    };
    if update.name.is_none()
        && update.gpt_type_guid.is_none()
        && update.attributes.is_none()
        && update.mbr_type.is_none()
        && update.active.is_none()
        && update.hidden.is_none()
    {
        return Err("No se indicó ningún cambio para la partición.".into());
    }
    if args.dry_run {
        let disk = inspect_target(&target)?;
        find_partition(&disk, partition)?;
        println!(
            "[dry-run] Se editarían los metadatos de la partición {partition} de {}; no se realizaron cambios.",
            disk.path
        );
        return Ok(());
    }
    require_yes(args.yes, "editar la partición")?;
    match target {
        Target::Disk(index) => {
            service::edit_physical_partition(index, partition, &update)
                .map_err(|err| err.to_string())?;
        }
        Target::Image(path) => with_image(&path, |device, journal_path| {
            run_engine_op(device, journal_path, |engine| {
                engine.update_partition_metadata(partition, &update)
            })
        })?,
    }
    println!("Partición {partition} actualizada.");
    Ok(())
}

fn parse_u64_hex(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    let parsed = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
    } else {
        trimmed.parse::<u64>()
    };
    parsed.map_err(|_| format!("valor numérico inválido: '{text}'"))
}
fn mkfs_command(args: MkfsArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    let partition = args.partition;
    if args.dry_run {
        let disk = inspect_target(&target)?;
        find_partition(&disk, partition)?;
        let mode = if args.full { "completo" } else { "rápido" };
        println!(
            "[dry-run] Se formatearía la partición {partition} de {} como {} (etiqueta '{}', formateo {mode}); no se realizaron cambios.",
            disk.path,
            args.fs.to_uppercase(),
            args.label
        );
        return Ok(());
    }
    require_yes(args.yes, "formatear la partición con un sistema de archivos")?;
    match target {
        Target::Disk(index) => {
            let closed = service::format_partition_filesystem_with_options(
                index,
                partition,
                &args.fs,
                &args.label,
                !args.full,
                args.force_dismount,
                args.close_handles,
            )
            .map_err(|err| err.to_string())?;
            if !closed.is_empty() {
                println!("Aplicaciones cerradas: {}.", closed.join(", "));
            }
        }
        Target::Image(_) => {
            return Err(
                "el formateo con sistema de archivos sobre imágenes todavía no está soportado; usa un disco físico (o un VHD montado)"
                    .into(),
            );
        }
    }
    println!(
        "Partición {partition} formateada como {} (etiqueta '{}').",
        args.fs.to_uppercase(),
        args.label
    );
    Ok(())
}
fn letter_command(args: LetterArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    let partition = args.partition;
    if args.remove && args.drive.is_some() {
        return Err("No se pueden usar --drive y --remove a la vez.".into());
    }
    if !args.remove && args.drive.is_none() {
        return Err("Indica --drive <LETRA> o --remove.".into());
    }
    let letter = match &args.drive {
        Some(text) => {
            let trimmed = text.trim();
            let mut chars = trimmed.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphabetic() => Some(c.to_ascii_uppercase()),
                _ => return Err(format!("letra de unidad inválida: '{text}' (usa una letra A-Z)")),
            }
        }
        None => None,
    };
    if args.dry_run {
        let disk = inspect_target(&target)?;
        find_partition(&disk, partition)?;
        match letter {
            Some(letter) => println!(
                "[dry-run] Se asignaría la letra {letter}: al volumen de la partición {partition} de {}; no se realizaron cambios.",
                disk.path
            ),
            None => println!(
                "[dry-run] Se quitaría la letra de unidad del volumen de la partición {partition} de {}; no se realizaron cambios.",
                disk.path
            ),
        }
        return Ok(());
    }
    require_yes(args.yes, "cambiar la letra de unidad")?;
    match target {
        Target::Disk(index) => {
            service::set_partition_drive_letter(index, partition, letter)
                .map_err(|err| err.to_string())?;
        }
        Target::Image(_) => {
            return Err("la gestión de letras de unidad solo está disponible para discos físicos".into());
        }
    }
    match letter {
        Some(letter) => println!("Letra {letter}: asignada a la partición {partition}."),
        None => println!("Letra de unidad quitada a la partición {partition}."),
    }
    Ok(())
}

fn convert_command(args: ConvertArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    if args.dry_run {
        let plan = match &target {
            Target::Disk(index) => service::plan_physical_disk_conversion(*index, &args.scheme)
                .map_err(describe_error)?,
            Target::Image(path) => {
                let mut device =
                    ImageDevice::open(path, 512).map_err(|err| err.to_string())?;
                convert::plan_conversion(&mut device, &args.scheme)
                    .map_err(|err| err.to_string())?
            }
        };
        let label = match &target {
            Target::Disk(index) => format!("disco {index}"),
            Target::Image(path) => format!("imagen {}", path.display()),
        };
        println!(
            "[dry-run] Se convertiría el {label} de {} a {} conservando {} partición(es); no se realizaron cambios.",
            plan.outcome.from.to_uppercase(),
            plan.outcome.to.to_uppercase(),
            plan.outcome.partitions
        );
        return Ok(());
    }
    require_yes(args.yes, "convertir la tabla de particiones")?;
    let scheme = args.scheme.clone();
    let outcome = match target {
        Target::Disk(index) => service::convert_physical_disk_scheme(index, &scheme)
            .map_err(describe_error)?,
        Target::Image(path) => with_image(&path, |device, journal_path| {
            run_engine_op(device, journal_path, |engine| {
                engine.convert_partition_table(&scheme)
            })
        })?,
    };
    println!(
        "Esquema de particiones convertido de {} a {} ({} particiones conservadas).",
        outcome.from.to_uppercase(),
        outcome.to.to_uppercase(),
        outcome.partitions
    );
    Ok(())
}

fn label_command(args: LabelArgs) -> Result<(), String> {
    let target = args.device.resolve()?;
    let partition = args.partition;
    if let Target::Image(_) = target {
        return Err(
            "la edición de la etiqueta de volumen solo está soportada para discos físicos (volúmenes montados); usa mkfs para formatear con etiqueta en una imagen"
                .into(),
        );
    }
    if args.dry_run {
        let disk = inspect_target(&target)?;
        find_partition(&disk, partition)?;
        if args.label.is_empty() {
            println!(
                "[dry-run] Se quitaría la etiqueta del volumen de la partición {partition} de {}; no se realizaron cambios.",
                disk.path
            );
        } else {
            println!(
                "[dry-run] Se cambiaría la etiqueta del volumen de la partición {partition} de {} a '{}'; no se realizaron cambios.",
                disk.path, args.label
            );
        }
        return Ok(());
    }
    require_yes(args.yes, "cambiar la etiqueta del volumen")?;
    match target {
        Target::Disk(index) => {
            service::set_partition_volume_label(index, partition, &args.label)
                .map_err(|err| err.to_string())?;
        }
        Target::Image(_) => unreachable!("image targets are rejected above"),
    }
    if args.label.is_empty() {
        println!("Etiqueta de volumen de la partición {partition} quitada.");
    } else {
        println!(
            "Etiqueta de volumen de la partición {partition} cambiada a '{}'.",
            args.label
        );
    }
    Ok(())
}