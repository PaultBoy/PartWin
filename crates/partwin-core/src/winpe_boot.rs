use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use windows_sys::Win32::System::SystemInformation::GetFirmwareType;

use crate::error::{Error, Result};
use crate::offline::default_offline_queue_path;

const DEFAULT_DESCRIPTION: &str = "PartWin WinPE";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WinpeBootState {
    pub entry_id: String,
    pub staging_dir: PathBuf,
    pub wim_path: PathBuf,
    pub sdi_path: PathBuf,
    pub firmware: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct WinpeBootReport {
    pub entry_id: String,
    pub staging_dir: PathBuf,
    pub wim_path: PathBuf,
    pub sdi_path: PathBuf,
    pub firmware: String,
    pub description: String,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct WinpeBootRemovalReport {
    pub entry_id: String,
    pub removed_entry: bool,
    pub removed_files: Vec<PathBuf>,
    pub dry_run: bool,
}

/// State file recording the BCD entry created by `schedule_winpe_boot`.
pub fn winpe_boot_state_path() -> PathBuf {
    default_offline_queue_path().with_file_name("winpe-boot.json")
}

/// Default staging directory for the WinPE WIM/SDI files.
pub fn default_winpe_staging_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("PartWin").join("winpe")
}

fn firmware_name() -> Result<&'static str> {
    let mut firmware = 0i32;
    let ok = unsafe { GetFirmwareType(&mut firmware) };
    if ok == 0 {
        return Err(Error::Operation(format!(
            "no se pudo detectar el tipo de firmware: {}",
            std::io::Error::last_os_error()
        )));
    }
    match firmware {
        2 => Ok("UEFI"), // FirmwareTypeUefi
        1 => Ok("BIOS"), // FirmwareTypeBios
        _ => Err(Error::Operation(
            "tipo de firmware desconocido para programar el arranque WinPE".into(),
        )),
    }
}

fn drive_and_relative(path: &Path) -> Result<(String, String)> {
    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return Err(Error::Operation(format!(
            "la ruta de staging debe ser absoluta con letra de unidad (por ejemplo C:\\PartWin\\WinPE): {}",
            path.display()
        )));
    }
    let drive = format!("{}:", (bytes[0] as char).to_ascii_uppercase());
    let relative = text[3..]
        .trim_matches(|c| c == '\\' || c == '/')
        .replace('/', "\\");
    if relative.is_empty() {
        return Err(Error::Operation(format!(
            "la ruta de staging no puede ser la raíz de la unidad: {}",
            path.display()
        )));
    }
    Ok((drive, relative))
}

fn run_bcdedit(args: &[&str]) -> Result<String> {
    let output = Command::new("bcdedit")
        .args(args)
        .output()
        .map_err(|err| Error::Operation(format!("no se pudo ejecutar bcdedit: {err}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        let detail = match (stdout.is_empty(), stderr.is_empty()) {
            (true, true) => String::new(),
            (false, true) => stdout,
            (true, false) => stderr,
            (false, false) => format!("{stdout}\n{stderr}"),
        };
        return Err(Error::Operation(format!(
            "bcdedit falló ({}): {}",
            output.status.code().unwrap_or(-1),
            detail
        )));
    }
    Ok(stdout)
}

fn bcdedit_entry_exists(entry_id: &str) -> bool {
    // `bcdedit /enum <id>` exits 0 even when the entry does not exist, so
    // inspect the full store listing for the locale-independent GUID.
    let output = match Command::new("bcdedit").args(["/enum", "all"]).output() {
        Ok(output) if output.status.success() => output,
        _ => return false,
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    text.to_ascii_lowercase()
        .contains(&entry_id.to_ascii_lowercase())
}

fn clear_bootsequence() {
    let _ = run_bcdedit(&["/deletevalue", "{bootmgr}", "bootsequence"]);
}

fn copy_file_atomic(source: &Path, destination: &Path) -> Result<()> {
    if !source.is_file() {
        return Err(Error::Operation(format!(
            "no existe el archivo requerido: {}",
            source.display()
        )));
    }
    let same_file = match (
        std::fs::canonicalize(source),
        std::fs::canonicalize(destination),
    ) {
        (Ok(a), Ok(b)) => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
        _ => false,
    };
    if same_file {
        return Ok(());
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            Error::Operation(format!(
                "nombre de archivo inválido para staging: {}",
                destination.display()
            ))
        })?;
    let temp = destination.with_file_name(format!("{file_name}.tmp"));
    let _ = std::fs::remove_file(&temp);
    std::fs::copy(source, &temp).map_err(|err| {
        Error::Operation(format!(
            "no se pudo copiar {} a {}: {err}",
            source.display(),
            temp.display()
        ))
    })?;
    if destination.exists() {
        let _ = std::fs::remove_file(destination);
    }
    std::fs::rename(&temp, destination).map_err(|err| {
        Error::Operation(format!(
            "no se pudo publicar {}: {err}",
            destination.display()
        ))
    })?;
    Ok(())
}

fn load_state() -> Result<WinpeBootState> {
    let path = winpe_boot_state_path();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::Operation(
                "no hay una entrada de arranque WinPE programada por PartWin".into(),
            ));
        }
        Err(err) => return Err(err.into()),
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(bytes)
        .map_err(|err| Error::Operation(format!("estado de arranque WinPE inválido: {err}")))
}

fn save_state(state: &WinpeBootState) -> Result<()> {
    let path = winpe_boot_state_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|err| Error::Operation(format!("no se pudo serializar el estado WinPE: {err}")))?;
    crate::clone::write_file_atomic(&path, &bytes)
}

/// Prepares the WinPE WIM/SDI files and schedules a one-time BCD boot into
/// WinPE on the next reboot. The current Windows boot entry is left untouched.
pub fn schedule_winpe_boot(
    wim: &Path,
    sdi: &Path,
    staging_dir: Option<&Path>,
    description: Option<&str>,
    dry_run: bool,
) -> Result<WinpeBootReport> {
    if !wim.is_file() {
        return Err(Error::Operation(format!(
            "no existe el archivo boot.wim: {}",
            wim.display()
        )));
    }
    if !sdi.is_file() {
        return Err(Error::Operation(format!(
            "no existe el archivo boot.sdi: {}",
            sdi.display()
        )));
    }
    let staging = staging_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_winpe_staging_dir);
    let (drive, relative_dir) = drive_and_relative(&staging)?;
    let firmware = firmware_name()?.to_string();
    let description = description.unwrap_or(DEFAULT_DESCRIPTION).to_string();
    let wim_dst = staging.join("boot.wim");
    let sdi_dst = staging.join("boot.sdi");
    let entry_id = format!(
        "{{{}}}",
        Uuid::new_v4().hyphenated().to_string().to_uppercase()
    );

    if dry_run {
        return Ok(WinpeBootReport {
            entry_id,
            staging_dir: staging,
            wim_path: wim_dst,
            sdi_path: sdi_dst,
            firmware,
            description,
            dry_run: true,
        });
    }

    // Replace any previous PartWin WinPE entry before creating a new one.
    if let Ok(previous) = load_state() {
        clear_bootsequence();
        let _ = run_bcdedit(&["/delete", &previous.entry_id, "/f"]);
        let _ = std::fs::remove_file(winpe_boot_state_path());
    }

    copy_file_atomic(wim, &wim_dst)?;
    copy_file_atomic(sdi, &sdi_dst)?;

    if !bcdedit_entry_exists("{ramdiskoptions}") {
        run_bcdedit(&["/create", "{ramdiskoptions}", "/d", "Ramdisk Options"])?;
    }
    run_bcdedit(&[
        "/set",
        "{ramdiskoptions}",
        "ramdisksdidevice",
        &format!("partition={drive}"),
    ])?;
    run_bcdedit(&[
        "/set",
        "{ramdiskoptions}",
        "ramdisksdipath",
        &format!("\\{relative_dir}\\boot.sdi"),
    ])?;

    run_bcdedit(&[
        "/create",
        &entry_id,
        "/d",
        &description,
        "/application",
        "osloader",
    ])?;
    let configure = (|| -> Result<()> {
        let ramdisk = format!(
            "ramdisk=[{drive}]\\{relative_dir}\\boot.wim,{{ramdiskoptions}}"
        );
        run_bcdedit(&["/set", &entry_id, "device", &ramdisk])?;
        run_bcdedit(&["/set", &entry_id, "osdevice", &ramdisk])?;
        let loader_path = if firmware == "UEFI" {
            r"\Windows\System32\boot\winload.efi"
        } else {
            r"\Windows\system32\winload.exe"
        };
        run_bcdedit(&["/set", &entry_id, "path", loader_path])?;
        run_bcdedit(&["/set", &entry_id, "systemroot", r"\Windows"])?;
        run_bcdedit(&["/set", &entry_id, "winpe", "Yes"])?;
        if firmware == "BIOS" {
            run_bcdedit(&["/set", &entry_id, "detecthal", "Yes"])?;
        }
        run_bcdedit(&["/bootsequence", &entry_id])?;
        Ok(())
    })();
    if let Err(err) = configure {
        let _ = run_bcdedit(&["/delete", &entry_id, "/f"]);
        return Err(err);
    }

    let state = WinpeBootState {
        entry_id: entry_id.clone(),
        staging_dir: staging.clone(),
        wim_path: wim_dst.clone(),
        sdi_path: sdi_dst.clone(),
        firmware: firmware.clone(),
        description: description.clone(),
    };
    if let Err(err) = save_state(&state) {
        clear_bootsequence();
        let _ = run_bcdedit(&["/delete", &entry_id, "/f"]);
        return Err(err);
    }

    Ok(WinpeBootReport {
        entry_id,
        staging_dir: staging,
        wim_path: wim_dst,
        sdi_path: sdi_dst,
        firmware,
        description,
        dry_run: false,
    })
}

/// Removes the WinPE BCD entry created by `schedule_winpe_boot` and the staged
/// WIM/SDI files.
pub fn remove_winpe_boot(dry_run: bool) -> Result<WinpeBootRemovalReport> {
    let state = load_state()?;
    if dry_run {
        return Ok(WinpeBootRemovalReport {
            entry_id: state.entry_id,
            removed_entry: false,
            removed_files: Vec::new(),
            dry_run: true,
        });
    }
    clear_bootsequence();
    let existed = bcdedit_entry_exists(&state.entry_id);
    if existed {
        run_bcdedit(&["/delete", &state.entry_id, "/f"])?;
    }
    let mut removed_files = Vec::new();
    for path in [&state.wim_path, &state.sdi_path] {
        if path.exists() {
            std::fs::remove_file(path)?;
            removed_files.push(path.clone());
        }
    }
    let _ = std::fs::remove_file(winpe_boot_state_path());
    Ok(WinpeBootRemovalReport {
        entry_id: state.entry_id,
        removed_entry: existed,
        removed_files,
        dry_run: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_drive_and_relative_staging_paths() {
        assert_eq!(
            drive_and_relative(Path::new(r"C:\ProgramData\PartWin\winpe")).unwrap(),
            ("C:".to_string(), r"ProgramData\PartWin\winpe".to_string())
        );
        assert_eq!(
            drive_and_relative(Path::new("d:/PartWin/WinPE")).unwrap(),
            ("D:".to_string(), r"PartWin\WinPE".to_string())
        );
    }

    #[test]
    fn rejects_relative_unc_and_root_staging_paths() {
        assert!(drive_and_relative(Path::new(r"PartWin\WinPE")).is_err());
        assert!(drive_and_relative(Path::new(r"\\server\share\WinPE")).is_err());
        assert!(drive_and_relative(Path::new(r"C:\")).is_err());
    }
}
