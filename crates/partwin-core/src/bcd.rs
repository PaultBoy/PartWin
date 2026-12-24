use std::path::Path;
use std::process::Command;

use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

use crate::disk::{DiskInfo, enumerate_disks};
use crate::error::{Error, Result};
use crate::partition::PartitionTable;
use crate::physical::{VolumeInfo, volumes_on_disk};

const ESP_GUID: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";

/// Result of a boot configuration repair performed with `bcdboot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BcdRepairReport {
    pub disk_index: u32,
    pub target_partition: u32,
    pub target_letter: Option<char>,
    pub windows_partition: Option<u32>,
    pub windows_dir: String,
    pub firmware: String,
    pub bcd_path: String,
    pub bcdboot_output: String,
    pub dry_run: bool,
}

/// Chooses the boot/system partition of a disk and the default firmware type.
pub fn detect_boot_target(table: &PartitionTable) -> Result<(u32, &'static str)> {
    match table {
        PartitionTable::Gpt(gpt) => gpt
            .partitions
            .iter()
            .find(|partition| partition.type_id.eq_ignore_ascii_case(ESP_GUID))
            .map(|partition| (partition.number, "UEFI"))
            .ok_or_else(|| {
                Error::Operation(
                    "el disco no tiene una partición EFI System Partition (ESP) para reparar el arranque"
                        .into(),
                )
            }),
        PartitionTable::Mbr(mbr) => {
            let active = mbr
                .partitions
                .iter()
                .filter(|partition| partition.number <= 4)
                .find(|partition| partition.active == Some(true));
            let esp = mbr
                .partitions
                .iter()
                .filter(|partition| partition.number <= 4)
                .find(|partition| partition.type_id.eq_ignore_ascii_case("0xEF"));
            active
                .or(esp)
                .map(|partition| (partition.number, "BIOS"))
                .ok_or_else(|| {
                    Error::Operation(
                        "el disco no tiene una partición activa ni una partición ESP MBR (0xEF) para reparar el arranque"
                            .into(),
                    )
                })
        }
        PartitionTable::Unknown => Err(Error::Operation(
            "no se puede reparar el arranque de un disco sin tabla de particiones reconocida".into(),
        )),
    }
}

fn normalize_firmware(firmware: Option<&str>, default: &str) -> Result<String> {
    match firmware.map(str::to_ascii_lowercase).as_deref() {
        None => Ok(default.to_string()),
        Some("uefi") => Ok("UEFI".into()),
        Some("bios") => Ok("BIOS".into()),
        Some("all") => Ok("ALL".into()),
        Some(other) => Err(Error::Operation(format!(
            "firmware inválido: '{other}' (usá uefi, bios o all)"
        ))),
    }
}

fn free_drive_letter() -> Result<char> {
    let mask = unsafe { GetLogicalDrives() };
    for letter in (b'D'..=b'Z').rev() {
        let bit = 1u32 << (letter - b'A');
        if mask & bit == 0 {
            return Ok(letter as char);
        }
    }
    Err(Error::Operation(
        "no hay una letra de unidad libre para montar temporalmente la partición".into(),
    ))
}

fn acquire_letter(
    volume: &VolumeInfo,
    restores: &mut Vec<(String, Option<char>)>,
) -> Result<char> {
    if let Some(letter) = crate::fs::volume::current_drive_letter(&volume.path)? {
        return Ok(letter);
    }
    let letter = free_drive_letter()?;
    crate::fs::volume::set_drive_letter(&volume.path, Some(letter))?;
    restores.push((volume.path.clone(), None));
    let root = format!("{letter}:\\");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if Path::new(&root).exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Ok(letter)
}

fn find_volume_for_partition(
    disk_index: u32,
    partition_number: u32,
    disk: &DiskInfo,
) -> Result<VolumeInfo> {
    let partition = match &disk.table {
        PartitionTable::Gpt(table) => table
            .partitions
            .iter()
            .find(|partition| partition.number == partition_number)
            .cloned(),
        PartitionTable::Mbr(table) => table
            .partitions
            .iter()
            .find(|partition| partition.number == partition_number)
            .cloned(),
        PartitionTable::Unknown => None,
    }
    .ok_or_else(|| Error::Operation(format!("la partición {partition_number} no existe")))?;
    find_volume_at_offset(disk_index, partition.offset_bytes)
}

fn find_volume_at_offset(disk_index: u32, offset: u64) -> Result<VolumeInfo> {
    for attempt in 0..10 {
        let volumes = volumes_on_disk(disk_index)?;
        if let Some(volume) = volumes
            .into_iter()
            .find(|volume| volume.starting_offset == offset as i64)
        {
            return Ok(volume);
        }
        if attempt < 9 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    Err(Error::Operation(format!(
        "no se encontró un volumen de Windows en la partición con offset {offset}; puede requerir actualizar la tabla"
    )))
}

fn find_windows_volume(
    disk_index: u32,
    target_volume: &VolumeInfo,
) -> Result<VolumeInfo> {
    for volume in volumes_on_disk(disk_index)? {
        if volume.path == target_volume.path {
            continue;
        }
        let candidate = format!("{}Windows\\System32\\ntoskrnl.exe", volume.path);
        if Path::new(&candidate).exists() {
            return Ok(volume);
        }
    }
    // Fall back to the largest non-boot partition containing an NTFS boot
    // sector, useful when the volume GUID path is not directly accessible.
    Err(Error::Operation(format!(
        "no se encontró una instalación de Windows (\\Windows\\System32\\ntoskrnl.exe) en el disco {disk_index}; indicá --windows-partition o --windows-dir"
    )))
}

/// Repairs the boot configuration of a disk with `bcdboot` using the disk's
/// ESP/active partition and a Windows installation directory.
///
/// Temporary drive letters assigned to the target/UEFI and Windows volumes are
/// removed after the operation (also on error).
pub fn repair_boot_on_disk(
    disk_index: u32,
    windows_partition: Option<u32>,
    windows_dir_override: Option<&Path>,
    firmware: Option<&str>,
    dry_run: bool,
) -> Result<BcdRepairReport> {
    let disks = enumerate_disks()?;
    let disk = disks
        .into_iter()
        .find(|disk| disk.index == disk_index)
        .ok_or_else(|| Error::Operation(format!("el disco {disk_index} no existe")))?;
    let (target_partition, default_firmware) = detect_boot_target(&disk.table)?;
    let firmware = normalize_firmware(firmware, default_firmware)?;
    let target_volume = find_volume_for_partition(disk_index, target_partition, &disk)?;

    let (windows_partition, windows_dir, restores) = if let Some(dir) = windows_dir_override {
        if !dir.exists() {
            return Err(Error::Operation(format!(
                "el directorio de Windows indicado no existe: {}",
                dir.display()
            )));
        }
        (
            windows_partition,
            dir.to_string_lossy().into_owned(),
            Vec::new(),
        )
    } else if dry_run {
        let volume = if let Some(number) = windows_partition {
            find_volume_for_partition(disk_index, number, &disk)?
        } else {
            find_windows_volume(disk_index, &target_volume)?
        };
        (
            windows_partition,
            format!("{}Windows", volume.path),
            Vec::new(),
        )
    } else {
        let volume = if let Some(number) = windows_partition {
            find_volume_for_partition(disk_index, number, &disk)?
        } else {
            find_windows_volume(disk_index, &target_volume)?
        };
        let mut restores: Vec<(String, Option<char>)> = Vec::new();
        let letter = acquire_letter(&volume, &mut restores)?;
        (
            windows_partition,
            format!("{letter}:\\Windows"),
            restores,
        )
    };

    if dry_run {
        let target_letter = crate::fs::volume::current_drive_letter(&target_volume.path)?;
        return Ok(BcdRepairReport {
            disk_index,
            target_partition,
            target_letter,
            windows_partition,
            windows_dir,
            firmware,
            bcd_path: format!("{}EFI\\Microsoft\\Boot\\BCD", target_volume.path),
            bcdboot_output: String::new(),
            dry_run: true,
        });
    }

    let mut restores = restores;
    let outcome = (|| -> Result<BcdRepairReport> {
        let target_letter = acquire_letter(&target_volume, &mut restores)?;
        let run_bcdboot = |offline: bool| -> Result<std::process::Output> {
            let mut command = Command::new("bcdboot");
            command
                .arg(&windows_dir)
                .arg("/s")
                .arg(format!("{target_letter}:"))
                .arg("/f")
                .arg(&firmware);
            if offline {
                command.arg("/offline");
            }
            command
                .output()
                .map_err(|err| Error::Operation(format!("no se pudo ejecutar bcdboot: {err}")))
        };
        let mut output = run_bcdboot(false)?;
        // Newer bcdboot builds prefer the *EX boot files when Secure Boot is
        // enabled on the host. Older Windows images don't ship EFI_EX and fail
        // in that case; retry with `/offline` to force the normal 2011-signed
        // binaries. Older bcdboot builds that don't understand `/offline` keep
        // their original successful output because the retry only replaces a
        // failed first attempt when it succeeds.
        let boot_ex = Path::new(&windows_dir)
            .join("Boot")
            .join("EFI_EX")
            .join("bootmgfw_EX.efi");
        if !output.status.success()
            && (firmware.eq_ignore_ascii_case("UEFI") || firmware.eq_ignore_ascii_case("ALL"))
            && !boot_ex.exists()
            && let Ok(retry) = run_bcdboot(true)
            && retry.status.success()
        {
            output = retry;
        }
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let combined = match (stdout.is_empty(), stderr.is_empty()) {
            (true, true) => String::new(),
            (false, true) => stdout,
            (true, false) => stderr,
            (false, false) => format!("{stdout}\n{stderr}"),
        };
        if !output.status.success() {
            return Err(Error::Operation(format!(
                "bcdboot falló (código {}): {}",
                output.status.code().unwrap_or(-1),
                combined
            )));
        }
        let mut candidates = Vec::new();
        if firmware.eq_ignore_ascii_case("UEFI") || firmware.eq_ignore_ascii_case("ALL") {
            candidates.push(format!(
                "{target_letter}:\\EFI\\Microsoft\\Boot\\BCD"
            ));
        }
        if firmware.eq_ignore_ascii_case("BIOS") || firmware.eq_ignore_ascii_case("ALL") {
            candidates.push(format!("{target_letter}:\\Boot\\BCD"));
        }
        let bcd_path = candidates
            .iter()
            .find(|path| Path::new(path).exists())
            .cloned()
            .ok_or_else(|| {
                Error::Operation(format!(
                    "bcdboot terminó pero no se encontró el BCD en la partición destino {target_letter}: {}",
                    candidates.join(", ")
                ))
            })?;
        Ok(BcdRepairReport {
            disk_index,
            target_partition,
            target_letter: Some(target_letter),
            windows_partition,
            windows_dir: windows_dir.clone(),
            firmware,
            bcd_path,
            bcdboot_output: combined,
            dry_run: false,
        })
    })();
    for (path, original) in restores.into_iter().rev() {
        let _ = crate::fs::volume::set_drive_letter(&path, original);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::partition::{GptTable, MbrTable, PartitionInfo};

    fn partition(number: u32, type_id: &str, active: Option<bool>) -> PartitionInfo {
        PartitionInfo {
            number,
            offset_bytes: u64::from(number) * 1024 * 1024,
            size_bytes: 1024 * 1024,
            type_id: type_id.into(),
            type_name: None,
            name: None,
            unique_id: None,
            attributes: None,
            active,
        }
    }

    #[test]
    fn detects_gpt_esp_and_mbr_active_or_efi_targets() {
        let gpt = PartitionTable::Gpt(GptTable {
            disk_guid: "00000000-0000-0000-0000-000000000000".into(),
            first_usable_lba: 34,
            last_usable_lba: 1000,
            partitions: vec![
                partition(1, "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", None),
                partition(2, ESP_GUID, None),
            ],
        });
        assert_eq!(detect_boot_target(&gpt).unwrap(), (2, "UEFI"));

        let mbr_active = PartitionTable::Mbr(MbrTable {
            disk_signature: 1,
            partitions: vec![
                partition(1, "0x07", Some(false)),
                partition(2, "0x07", Some(true)),
            ],
        });
        assert_eq!(detect_boot_target(&mbr_active).unwrap(), (2, "BIOS"));

        let mbr_efi = PartitionTable::Mbr(MbrTable {
            disk_signature: 2,
            partitions: vec![partition(1, "0xEF", Some(false))],
        });
        assert_eq!(detect_boot_target(&mbr_efi).unwrap(), (1, "BIOS"));

        let no_boot = PartitionTable::Gpt(GptTable {
            disk_guid: "00000000-0000-0000-0000-000000000001".into(),
            first_usable_lba: 34,
            last_usable_lba: 1000,
            partitions: vec![partition(1, "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", None)],
        });
        assert!(detect_boot_target(&no_boot).is_err());
    }

    #[test]
    fn normalizes_firmware_values() {
        assert_eq!(normalize_firmware(None, "UEFI").unwrap(), "UEFI");
        assert_eq!(normalize_firmware(Some("bios"), "UEFI").unwrap(), "BIOS");
        assert_eq!(normalize_firmware(Some("ALL"), "BIOS").unwrap(), "ALL");
        assert!(normalize_firmware(Some("other"), "UEFI").is_err());
    }
}
