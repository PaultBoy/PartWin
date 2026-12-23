use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use partwin_core::offline::{
    OfflineQueue, OfflineRunOptions, default_offline_queue_path, find_agent_queue_path,
    run_offline_queue,
};

#[derive(Default)]
struct Args {
    queue: Option<PathBuf>,
    queue_dir: Option<PathBuf>,
    progress: Option<PathBuf>,
    log: Option<PathBuf>,
    retry_failed: bool,
    dry_run: bool,
    list: bool,
    help: bool,
    json: bool,
}

fn usage() -> &'static str {
    "Uso: partwin-agent [--queue PATH | --queue-dir DIR] [--progress PATH] [--log PATH]\n\
     \x20                  [--retry-failed] [--dry-run] [--list [--json]] [--help]\n\n\
     Ejecuta las operaciones pendientes de la cola offline de PartWin. Si no se indica\n\
     --queue, busca ProgramData\\PartWin\\offline\\queue.json en las unidades disponibles\n\
     (o usa la variable PARTWIN_OFFLINE_QUEUE)."
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--queue" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--queue requiere una ruta".to_string())?;
                args.queue = Some(PathBuf::from(value));
            }
            "--queue-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--queue-dir requiere una ruta".to_string())?;
                args.queue_dir = Some(PathBuf::from(value));
            }
            "--progress" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--progress requiere una ruta".to_string())?;
                args.progress = Some(PathBuf::from(value));
            }
            "--log" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--log requiere una ruta".to_string())?;
                args.log = Some(PathBuf::from(value));
            }
            "--retry-failed" => args.retry_failed = true,
            "--dry-run" => args.dry_run = true,
            "--list" => args.list = true,
            "--json" => args.json = true,
            "--help" | "-h" => args.help = true,
            "--version" | "-V" => {
                println!("partwin-agent {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => return Err(format!("argumento desconocido: {other}")),
        }
    }
    if args.queue.is_some() && args.queue_dir.is_some() {
        return Err("indicá solo uno de --queue o --queue-dir".into());
    }
    Ok(args)
}

fn queue_path(args: &Args) -> Option<PathBuf> {
    if let Some(path) = &args.queue {
        return Some(path.clone());
    }
    if let Some(dir) = &args.queue_dir {
        return Some(dir.join("queue.json"));
    }
    find_agent_queue_path()
}

fn run() -> Result<ExitCode, String> {
    let args = parse_args()?;
    if args.help {
        println!("{}", usage());
        return Ok(ExitCode::SUCCESS);
    }
    let Some(queue_path) = queue_path(&args) else {
        eprintln!(
            "No se encontró una cola offline ({}); no hay operaciones para ejecutar.",
            default_offline_queue_path().display()
        );
        return Ok(ExitCode::SUCCESS);
    };
    if args.list {
        let queue = OfflineQueue::load(&queue_path).map_err(|err| err.to_string())?;
        if args.json {
            let json = serde_json::to_string_pretty(&queue)
                .map_err(|err| format!("no se pudo serializar la cola: {err}"))?;
            println!("{json}");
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
        return Ok(ExitCode::SUCCESS);
    }
    let progress_path = args
        .progress
        .clone()
        .or_else(|| Some(queue_path.with_file_name("progress.json")));
    let mut log_file = match &args.log {
        Some(path) => Some(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|err| format!("no se pudo abrir el log {}: {err}", path.display()))?,
        ),
        None => None,
    };
    let mut log = |message: &str| {
        println!("{message}");
        if let Some(file) = log_file.as_mut() {
            let _ = writeln!(file, "{message}");
            let _ = file.flush();
        }
    };
    let report = run_offline_queue(
        &OfflineRunOptions {
            queue_path: queue_path.clone(),
            progress_path,
            retry_failed: args.retry_failed,
            dry_run: args.dry_run,
        },
        &mut log,
    )
    .map_err(|err| err.to_string())?;
    println!(
        "Agente offline: {} procesadas, {} completadas, {} fallidas, {} pendientes (cola {}).",
        report.processed,
        report.succeeded,
        report.failed,
        report.pending,
        queue_path.display()
    );
    if report.failed > 0 {
        Ok(ExitCode::FAILURE)
    } else {
        Ok(ExitCode::SUCCESS)
    }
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
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}
