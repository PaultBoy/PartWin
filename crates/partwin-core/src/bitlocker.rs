use std::os::windows::process::CommandExt;
use std::process::Command;

use serde::Deserialize;

use crate::error::{Error, Result};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitLockerProtection {
    On,
    Off,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitLockerLock {
    Locked,
    Unlocked,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitLockerVolumeStatus {
    FullyDecrypted,
    FullyEncrypted,
    EncryptionInProgress,
    DecryptionInProgress,
    EncryptionPaused,
    DecryptionPaused,
    Unknown,
}

impl BitLockerVolumeStatus {
    pub fn label(self) -> &'static str {
        match self {
            BitLockerVolumeStatus::FullyDecrypted => "descifrado",
            BitLockerVolumeStatus::FullyEncrypted => "cifrado",
            BitLockerVolumeStatus::EncryptionInProgress => "cifrado en progreso",
            BitLockerVolumeStatus::DecryptionInProgress => "descifrado en progreso",
            BitLockerVolumeStatus::EncryptionPaused => "cifrado pausado",
            BitLockerVolumeStatus::DecryptionPaused => "descifrado pausado",
            BitLockerVolumeStatus::Unknown => "desconocido",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BitLockerVolume {
    pub volume: String,
    pub supported: bool,
    pub exists: bool,
    pub volume_status: BitLockerVolumeStatus,
    pub protection: BitLockerProtection,
    pub lock: BitLockerLock,
    pub encryption_percentage: Option<f64>,
}

impl BitLockerVolume {
    pub fn is_encrypted(&self) -> bool {
        self.exists
            && !matches!(
                self.volume_status,
                BitLockerVolumeStatus::FullyDecrypted | BitLockerVolumeStatus::Unknown
            )
    }

    pub fn is_locked(&self) -> bool {
        self.exists && self.lock == BitLockerLock::Locked
    }

    pub fn is_protected(&self) -> bool {
        self.exists && self.protection == BitLockerProtection::On
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStatus {
    supported: bool,
    #[serde(default)]
    exists: bool,
    #[serde(default)]
    volume_status: Option<String>,
    #[serde(default)]
    protection_status: Option<String>,
    #[serde(default)]
    lock_status: Option<String>,
    #[serde(default)]
    encryption_percentage: Option<f64>,
}

fn normalize_volume(volume: &str) -> Result<String> {
    let trimmed = volume.trim().trim_end_matches('\\');
    let valid = trimmed.len() == 1 || (trimmed.len() == 2 && trimmed.ends_with(':'));
    let letter = if valid { trimmed.chars().next() } else { None };
    match letter {
        Some(c) if c.is_ascii_alphabetic() => Ok(format!("{}:", c.to_ascii_uppercase())),
        _ => Err(Error::Operation(format!(
            "volumen inválido para BitLocker: '{volume}' (indicá una letra de unidad, por ejemplo C:)"
        ))),
    }
}

fn parse_volume_status(text: Option<&str>) -> BitLockerVolumeStatus {
    match text.unwrap_or("").to_ascii_lowercase().as_str() {
        "fullydecrypted" => BitLockerVolumeStatus::FullyDecrypted,
        "fullyencrypted" => BitLockerVolumeStatus::FullyEncrypted,
        "encryptioninprogress" => BitLockerVolumeStatus::EncryptionInProgress,
        "decryptioninprogress" => BitLockerVolumeStatus::DecryptionInProgress,
        "encryptionpaused" => BitLockerVolumeStatus::EncryptionPaused,
        "decryptionpaused" => BitLockerVolumeStatus::DecryptionPaused,
        _ => BitLockerVolumeStatus::Unknown,
    }
}

fn parse_protection(text: Option<&str>) -> BitLockerProtection {
    match text.unwrap_or("").to_ascii_lowercase().as_str() {
        "on" => BitLockerProtection::On,
        "off" => BitLockerProtection::Off,
        _ => BitLockerProtection::Unknown,
    }
}

fn parse_lock(text: Option<&str>) -> BitLockerLock {
    match text.unwrap_or("").to_ascii_lowercase().as_str() {
        "locked" => BitLockerLock::Locked,
        "unlocked" => BitLockerLock::Unlocked,
        _ => BitLockerLock::Unknown,
    }
}

/// Queries BitLocker state for a drive letter using PowerShell's BitLocker
/// cmdlets. Returns a `supported = false` record when the cmdlets are not
/// available (for example in a minimal WinPE).
pub fn query_volume(volume: &str) -> Result<BitLockerVolume> {
    let normalized = normalize_volume(volume)?;
    let script = format!(
        "$ErrorActionPreference='Stop'; if (-not (Get-Command Get-BitLockerVolume -ErrorAction SilentlyContinue)) {{ [pscustomobject]@{{supported=$false}} | ConvertTo-Json -Compress; exit 0 }}; $v = Get-BitLockerVolume -MountPoint '{normalized}' -ErrorAction SilentlyContinue | Select-Object -First 1; if (-not $v) {{ [pscustomobject]@{{supported=$true; exists=$false}} | ConvertTo-Json -Compress; exit 0 }}; [pscustomobject]@{{supported=$true; exists=$true; volumeStatus=[string]$v.VolumeStatus; protectionStatus=[string]$v.ProtectionStatus; lockStatus=[string]$v.LockStatus; encryptionPercentage=$v.EncryptionPercentage}} | ConvertTo-Json -Compress"
    );
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
        ])
        .arg(&script)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| {
            Error::Operation(format!("no se pudo consultar BitLocker con PowerShell: {err}"))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(Error::Operation(format!(
            "no se pudo consultar el estado de BitLocker de {normalized}: {stderr}"
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json_line = stdout
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))
        .ok_or_else(|| {
            Error::Operation(format!(
                "respuesta inesperada al consultar BitLocker: {}",
                stdout.trim()
            ))
        })?;
    let raw: RawStatus = serde_json::from_str(json_line.trim()).map_err(|err| {
        Error::Operation(format!("no se pudo interpretar el estado de BitLocker: {err}"))
    })?;
    Ok(BitLockerVolume {
        volume: normalized,
        supported: raw.supported,
        exists: raw.exists,
        volume_status: parse_volume_status(raw.volume_status.as_deref()),
        protection: parse_protection(raw.protection_status.as_deref()),
        lock: parse_lock(raw.lock_status.as_deref()),
        encryption_percentage: raw.encryption_percentage,
    })
}

fn run_manage_bde(args: &[String]) -> Result<String> {
    let output = Command::new("manage-bde")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| Error::Operation(format!("no se pudo ejecutar manage-bde: {err}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let combined = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout,
        (true, false) => stderr,
        (false, false) => format!("{stdout}\n{stderr}"),
    };
    if !output.status.success() {
        let hint = if combined.contains("0x80310028") {
            " (solo se puede suspender la protección del volumen del sistema operativo)"
        } else {
            ""
        };
        return Err(Error::Operation(format!(
            "manage-bde falló (código {}): {combined}{hint}",
            output.status.code().unwrap_or(-1)
        )));
    }
    Ok(combined)
}

/// Suspends BitLocker protection on an OS volume until it is explicitly
/// re-enabled. Returns `true` when protection was actually suspended.
pub fn suspend_protection(volume: &str) -> Result<bool> {
    let status = query_volume(volume)?;
    if !status.supported {
        return Err(Error::Operation(
            "BitLocker no está disponible en este entorno".into(),
        ));
    }
    if !status.exists
        || status.volume_status == BitLockerVolumeStatus::FullyDecrypted
        || status.protection == BitLockerProtection::Off
    {
        return Ok(false);
    }
    let volume = normalize_volume(volume)?;
    let args = [
        "-protectors".to_string(),
        "-disable".to_string(),
        volume.clone(),
        "-rebootcount".to_string(),
        "0".to_string(),
    ];
    run_manage_bde(&args)?;
    let updated = query_volume(&volume)?;
    if updated.is_protected() {
        return Err(Error::Operation(format!(
            "manage-bde no suspendió la protección de {volume}"
        )));
    }
    Ok(true)
}

/// Re-enables BitLocker protection if it is currently off. Returns `true`
/// when protection changed from off to on.
pub fn resume_protection(volume: &str) -> Result<bool> {
    let status = query_volume(volume)?;
    if !status.supported {
        return Err(Error::Operation(
            "BitLocker no está disponible en este entorno".into(),
        ));
    }
    if !status.exists
        || status.volume_status == BitLockerVolumeStatus::FullyDecrypted
        || status.protection == BitLockerProtection::On
    {
        return Ok(false);
    }
    let volume = normalize_volume(volume)?;
    run_manage_bde(&[
        "-protectors".to_string(),
        "-enable".to_string(),
        volume.clone(),
    ])?;
    let updated = query_volume(&volume)?;
    if !updated.is_protected() {
        return Err(Error::Operation(format!(
            "manage-bde no reactivó la protección de {volume}"
        )));
    }
    Ok(true)
}

/// Unlocks a locked BitLocker volume using its numerical recovery password.
/// The secret is passed to `manage-bde` only for this process and is never
/// persisted or logged.
pub fn unlock_volume(volume: &str, recovery_password: &str) -> Result<()> {
    let volume = normalize_volume(volume)?;
    let status = query_volume(&volume)?;
    if status.supported && status.exists && !status.is_locked() {
        return Ok(());
    }
    let secret = recovery_password.trim();
    if secret.is_empty() {
        return Err(Error::Operation(
            "la contraseña de recuperación no puede estar vacía".into(),
        ));
    }
    run_manage_bde(&[
        "-unlock".to_string(),
        volume.clone(),
        "-RecoveryPassword".to_string(),
        secret.to_string(),
    ])
    .map_err(|err| Error::Operation(err.to_string().replace(secret, "<oculto>")))?;
    let updated = query_volume(&volume)?;
    if updated.supported && updated.exists && updated.is_locked() {
        return Err(Error::Operation(format!(
            "manage-bde no desbloqueó el volumen {volume}"
        )));
    }
    Ok(())
}

/// Locks a BitLocker volume, optionally forcing a dismount when it is in use.
pub fn lock_volume(volume: &str, force_dismount: bool) -> Result<()> {
    let volume = normalize_volume(volume)?;
    let mut args = vec!["-lock".to_string(), volume.clone()];
    if force_dismount {
        args.push("-ForceDismount".to_string());
    }
    run_manage_bde(&args)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_drive_letter_volumes() {
        assert_eq!(normalize_volume("c").unwrap(), "C:");
        assert_eq!(normalize_volume("c:").unwrap(), "C:");
        assert_eq!(normalize_volume("C:\\").unwrap(), "C:");
        assert!(normalize_volume("").is_err());
        assert!(normalize_volume("C:\\Windows").is_err());
        assert!(normalize_volume("1:").is_err());
    }

    #[test]
    fn parses_status_labels() {
        assert_eq!(
            parse_volume_status(Some("FullyEncrypted")),
            BitLockerVolumeStatus::FullyEncrypted
        );
        assert_eq!(
            parse_volume_status(Some("FullyDecrypted")),
            BitLockerVolumeStatus::FullyDecrypted
        );
        assert_eq!(parse_protection(Some("On")), BitLockerProtection::On);
        assert_eq!(parse_protection(Some("Off")), BitLockerProtection::Off);
        assert_eq!(parse_lock(Some("Locked")), BitLockerLock::Locked);
        assert_eq!(parse_lock(Some("Unlocked")), BitLockerLock::Unlocked);
    }

    #[test]
    #[ignore = "requiere administrador y BitLocker disponible en el sistema"]
    fn bitlocker_live_queries_system_volume() {
        let status = query_volume("C:").unwrap();
        assert!(status.supported);
        assert!(status.exists);
        assert_ne!(status.volume_status, BitLockerVolumeStatus::Unknown);
        assert_ne!(status.lock, BitLockerLock::Unknown);
    }
}
