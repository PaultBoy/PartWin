use super::gpt::{self, GptEntry};
use super::mbr::{self, MbrEntry};
use super::table::{self, GptModel, MbrModel, TableModel};
use crate::block::BlockDevice;
use crate::error::{Error, Result};

const GUID_EFI_SYSTEM: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
const GUID_MS_RESERVED: &str = "E3C9E316-0B5C-4DB8-817D-F92DF00215AE";
const GUID_BASIC_DATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
const GUID_WINDOWS_RECOVERY: &str = "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC";
const GUID_LDM_METADATA: &str = "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3";
const GUID_LDM_DATA: &str = "AF9B60A0-1431-4F62-BC68-3311714A69AD";
const GUID_LINUX_FILESYSTEM: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
const GUID_LINUX_SWAP: &str = "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F";
const GUID_LINUX_LVM: &str = "E6D6D379-F507-44C2-A23C-238F2A3DF928";

/// GPT attribute bit 2 (value 4): legacy BIOS bootable.
const GPT_ATTRIBUTE_LEGACY_BOOT: u64 = 1 << 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversionOutcome {
    pub from: &'static str,
    pub to: &'static str,
    pub partitions: usize,
}

pub struct ConversionPlan {
    pub table: TableModel,
    pub outcome: ConversionOutcome,
}

/// Validates a target scheme name and returns its canonical lowercase form.
pub fn normalize_scheme(scheme: &str) -> Result<&'static str> {
    match scheme.trim().to_ascii_lowercase().as_str() {
        "gpt" => Ok("gpt"),
        "mbr" => Ok("mbr"),
        other => Err(Error::Operation(format!(
            "esquema de particiones desconocido: {other}"
        ))),
    }
}

pub fn scheme_label(table: &TableModel) -> &'static str {
    match table {
        TableModel::Gpt(_) => "gpt",
        TableModel::Mbr(_) => "mbr",
    }
}

/// Reads the current table and produces a validation-only conversion plan.
pub fn plan_conversion(device: &mut dyn BlockDevice, target_scheme: &str) -> Result<ConversionPlan> {
    let target = normalize_scheme(target_scheme)?;
    let sector_size = device.sector_size();
    let size = device.size_bytes();
    if size == 0 || !size.is_multiple_of(sector_size as u64) {
        return Err(Error::Operation(
            "el tamaño del dispositivo no es un múltiplo del sector".into(),
        ));
    }
    let total_sectors = size / sector_size as u64;
    let current = TableModel::read_from(device)?;
    let from = scheme_label(&current);
    if from == target {
        return Err(Error::Operation(format!(
            "el disco ya usa el esquema {}",
            target.to_uppercase()
        )));
    }

    validate_source(
        &current,
        |offset, buffer| device.read_at(offset, buffer),
        total_sectors,
        sector_size,
    )?;
    let table = convert_table(&current, target, total_sectors, sector_size)?;
    let partitions = table.partitions(sector_size).len();
    Ok(ConversionPlan {
        table,
        outcome: ConversionOutcome {
            from,
            to: target,
            partitions,
        },
    })
}

/// Validates source structures needed for a lossless partition-table switch:
/// GPT backups, protective MBR, primary-table validity and MBR partition types.
pub fn validate_source(
    table: &TableModel,
    mut read: impl FnMut(u64, &mut [u8]) -> Result<()>,
    total_sectors: u64,
    sector_size: u32,
) -> Result<()> {
    match table {
        TableModel::Gpt(model) => {
            table.validate(total_sectors, sector_size)?;
            let ss = sector_size as usize;

            let mut protective = vec![0u8; ss];
            read(0, &mut protective)?;
            validate_protective_mbr(&protective)?;

            let header = &model.header;
            let backup_offset = header
                .backup_lba
                .checked_mul(sector_size as u64)
                .ok_or_else(|| Error::InvalidTable("GPT backup header offset overflow".into()))?;
            let mut backup_sector = vec![0u8; ss];
            read(backup_offset, &mut backup_sector)?;
            let backup_header = gpt::parse_header(&backup_sector).map_err(|err| {
                Error::InvalidTable(format!("GPT de respaldo inválido: {err}"))
            })?;
            if backup_header.current_lba != header.backup_lba
                || backup_header.backup_lba != 1
                || backup_header.disk_guid != header.disk_guid
                || backup_header.first_usable_lba != header.first_usable_lba
                || backup_header.last_usable_lba != header.last_usable_lba
                || backup_header.num_partition_entries != header.num_partition_entries
                || backup_header.size_of_partition_entry != header.size_of_partition_entry
                || backup_header.partition_entry_array_crc32
                    != header.partition_entry_array_crc32
            {
                return Err(Error::InvalidTable(
                    "el GPT de respaldo no coincide con el encabezado GPT primario".into(),
                ));
            }

            let array_len = gpt::entry_array_len(header)?;
            let array_sectors = (array_len as u64).div_ceil(sector_size as u64);
            let backup_entries_end = backup_header
                .partition_entry_lba
                .checked_add(array_sectors)
                .ok_or_else(|| Error::InvalidTable("GPT backup entry array overflow".into()))?;
            if backup_entries_end > header.backup_lba {
                return Err(Error::InvalidTable(
                    "la tabla de particiones GPT de respaldo se solapa con su encabezado".into(),
                ));
            }
            let backup_entries_offset = backup_header
                .partition_entry_lba
                .checked_mul(sector_size as u64)
                .ok_or_else(|| Error::InvalidTable("GPT backup entry array offset overflow".into()))?;
            let mut backup_entries = vec![0u8; array_len];
            read(backup_entries_offset, &mut backup_entries)?;
            if gpt::crc32(&backup_entries) != header.partition_entry_array_crc32 {
                return Err(Error::InvalidTable(
                    "el CRC de la tabla de particiones GPT de respaldo no coincide".into(),
                ));
            }
            let primary_entries =
                gpt::serialize_entries(&model.entries, header.size_of_partition_entry)?;
            if primary_entries.get(..array_len) != Some(backup_entries.as_slice()) {
                return Err(Error::InvalidTable(
                    "la tabla de particiones GPT de respaldo no coincide con la primaria".into(),
                ));
            }
            Ok(())
        }
        TableModel::Mbr(model) => {
            for (index, slot) in model.raw.entries.iter().enumerate() {
                let Some(entry) = slot else {
                    continue;
                };
                if matches!(entry.partition_type, 0x05 | 0x0F | 0x85) {
                    return Err(Error::Unsupported(format!(
                        "la partición {} es extendida; las particiones lógicas MBR no se pueden convertir todavía",
                        index + 1
                    )));
                }
                if entry.partition_type == 0xEE {
                    return Err(Error::Unsupported(format!(
                        "la partición {} es una entrada protectora GPT (0xEE); el disco no tiene un MBR clásico convertible",
                        index + 1
                    )));
                }
            }
            table.validate(total_sectors, sector_size)
        }
    }
}

fn validate_protective_mbr(sector: &[u8]) -> Result<()> {
    let raw = mbr::parse_raw(sector).ok_or_else(|| {
        Error::InvalidTable("el MBR protector no tiene una firma 0x55AA válida".into())
    })?;
    let mut has_protective = false;
    for slot in raw.entries.iter().flatten() {
        if slot.partition_type == 0xEE {
            has_protective = true;
        } else {
            return Err(Error::InvalidTable(
                "el MBR protector contiene entradas adicionales (MBR híbrido); no se puede convertir con seguridad"
                    .into(),
            ));
        }
    }
    if !has_protective {
        return Err(Error::InvalidTable(
            "el MBR protector no contiene la entrada 0xEE".into(),
        ));
    }
    Ok(())
}

/// Converts a validated partition table to the target scheme without touching
/// partition data. All offsets and sizes are preserved in LBA units.
pub fn convert_table(
    current: &TableModel,
    target_scheme: &str,
    total_sectors: u64,
    sector_size: u32,
) -> Result<TableModel> {
    let target = normalize_scheme(target_scheme)?;
    match (current, target) {
        (TableModel::Gpt(model), "mbr") => {
            let mbr = gpt_to_mbr(model, total_sectors, sector_size)?;
            Ok(TableModel::Mbr(Box::new(mbr)))
        }
        (TableModel::Mbr(model), "gpt") => {
            let gpt = mbr_to_gpt(model, total_sectors, sector_size)?;
            Ok(TableModel::Gpt(gpt))
        }
        (TableModel::Gpt(_), "gpt") | (TableModel::Mbr(_), "mbr") => Err(Error::Operation(
            "el disco ya usa ese esquema de particiones".into(),
        )),
        _ => unreachable!("scheme was validated by normalize_scheme"),
    }
}

fn gpt_to_mbr(model: &GptModel, total_sectors: u64, _sector_size: u32) -> Result<MbrModel> {
    // MBR stores start LBA and sector count as 32-bit fields.
    if total_sectors > u32::MAX as u64 + 1 {
        return Err(Error::Unsupported(format!(
            "el disco tiene {total_sectors} sectores y supera el límite de direccionamiento de MBR ({} sectores)",
            u32::MAX as u64 + 1
        )));
    }

    let partitions: Vec<(usize, &GptEntry)> = model
        .entries
        .iter()
        .enumerate()
        .filter_map(|(slot, entry)| entry.as_ref().map(|entry| (slot, entry)))
        .collect();
    if partitions.len() > 4 {
        return Err(Error::Unsupported(format!(
            "el GPT tiene {} particiones y MBR solo admite 4 particiones primarias; eliminá o fusioná particiones antes de convertir",
            partitions.len()
        )));
    }

    let mut active_slot: Option<usize> = None;
    let mut esp_slot: Option<usize> = None;
    let mut converted: Vec<(usize, MbrEntry)> = Vec::with_capacity(partitions.len());

    for &(slot, entry) in &partitions {
        let partition_number = slot + 1;
        let type_id = entry.type_id();
        let mbr_type = gpt_type_to_mbr(&type_id).ok_or_else(|| {
            Error::Unsupported(format!(
                "la partición {partition_number} usa un tipo GPT sin equivalente MBR ({type_id})"
            ))
        })?;
        let start = u32::try_from(entry.first_lba).map_err(|_| {
            Error::Unsupported(format!(
                "la partición {partition_number} comienza en el LBA {}, fuera del rango MBR",
                entry.first_lba
            ))
        })?;
        if entry.last_lba > u32::MAX as u64 {
            return Err(Error::Unsupported(format!(
                "la partición {partition_number} termina en el LBA {}, fuera del rango MBR",
                entry.last_lba
            )));
        }
        let sector_count = u32::try_from(entry.last_lba - entry.first_lba + 1).map_err(|_| {
            Error::Unsupported(format!(
                "la partición {partition_number} tiene un tamaño fuera del rango MBR"
            ))
        })?;
        if active_slot.is_none() && entry.attributes & GPT_ATTRIBUTE_LEGACY_BOOT != 0 {
            active_slot = Some(slot);
        }
        if esp_slot.is_none() && type_id.eq_ignore_ascii_case(GUID_EFI_SYSTEM) {
            esp_slot = Some(slot);
        }
        converted.push((slot, MbrEntry::new_lba(mbr_type, start, sector_count)));
    }
    if active_slot.is_none() {
        active_slot = esp_slot;
    }

    // Preserve partition slot numbers when they already fit in the four MBR slots.
    let preserve_slots = converted.iter().all(|(slot, _)| *slot < 4);
    let mut entries: [Option<MbrEntry>; 4] = [None; 4];
    for (index, (slot, mut entry)) in converted.into_iter().enumerate() {
        let target_slot = if preserve_slots { slot } else { index };
        if active_slot == Some(slot) {
            entry.boot_indicator = 0x80;
        }
        entries[target_slot] = Some(entry);
    }

    let mut mbr = MbrModel::format();
    mbr.raw.entries = entries;
    mbr.validate(total_sectors)?;
    Ok(mbr)
}

fn mbr_to_gpt(model: &MbrModel, total_sectors: u64, sector_size: u32) -> Result<GptModel> {
    let device_size = total_sectors
        .checked_mul(sector_size as u64)
        .ok_or_else(|| Error::Operation("tamaño de dispositivo desbordado".into()))?;
    let mut gpt = GptModel::format(device_size, sector_size)?;
    let first_usable = gpt.header.first_usable_lba;
    let last_usable = gpt.header.last_usable_lba;

    for (slot, slot_entry) in model.raw.entries.iter().enumerate() {
        let Some(entry) = slot_entry else {
            continue;
        };
        let partition_number = slot + 1;
        if matches!(entry.partition_type, 0x05 | 0x0F | 0x85) {
            return Err(Error::Unsupported(format!(
                "la partición {partition_number} es extendida; las particiones lógicas MBR no se pueden convertir todavía"
            )));
        }
        if entry.partition_type == 0xEE {
            return Err(Error::Unsupported(format!(
                "la partición {partition_number} es una entrada protectora GPT (0xEE); no se puede convertir"
            )));
        }
        let type_guid = mbr_type_to_gpt(entry.partition_type).ok_or_else(|| {
            Error::Unsupported(format!(
                "la partición {partition_number} usa un tipo MBR sin equivalente GPT (0x{:02X})",
                entry.partition_type
            ))
        })?;
        let start = entry.start_lba as u64;
        let end = start
            .checked_add(entry.sector_count as u64 - 1)
            .ok_or_else(|| Error::Operation("rango LBA de partición desbordado".into()))?;
        if start < first_usable || end > last_usable {
            return Err(Error::Operation(format!(
                "la partición {partition_number} (LBA {start}..{end}) invade las áreas reservadas de GPT (rango utilizable {first_usable}..{last_usable}); redimensionala o desplazala antes de convertir"
            )));
        }
        let attributes = if entry.boot_indicator == 0x80 {
            GPT_ATTRIBUTE_LEGACY_BOOT
        } else {
            0
        };
        gpt.entries[slot] = Some(GptEntry {
            type_guid,
            unique_guid: table::new_guid(),
            first_lba: start,
            last_lba: end,
            attributes,
            name: String::new(),
        });
    }

    gpt.validate(total_sectors, sector_size)?;
    Ok(gpt)
}

fn gpt_type_to_mbr(type_id: &str) -> Option<u8> {
    match type_id.trim().to_ascii_uppercase().as_str() {
        GUID_EFI_SYSTEM => Some(0xEF),
        GUID_MS_RESERVED => Some(0x27),
        GUID_BASIC_DATA => Some(0x07),
        GUID_WINDOWS_RECOVERY => Some(0x27),
        GUID_LDM_METADATA | GUID_LDM_DATA => Some(0x42),
        GUID_LINUX_FILESYSTEM => Some(0x83),
        GUID_LINUX_SWAP => Some(0x82),
        GUID_LINUX_LVM => Some(0x8E),
        _ => None,
    }
}

fn mbr_type_to_gpt(partition_type: u8) -> Option<[u8; 16]> {
    let guid = match partition_type {
        0xEF => GUID_EFI_SYSTEM,
        0x01 | 0x04 | 0x06 | 0x07 | 0x0B | 0x0C | 0x0E | 0x17 => GUID_BASIC_DATA,
        0x27 => GUID_WINDOWS_RECOVERY,
        0x42 => GUID_LDM_DATA,
        0x82 => GUID_LINUX_SWAP,
        0x83 => GUID_LINUX_FILESYSTEM,
        0x8E => GUID_LINUX_LVM,
        _ => return None,
    };
    gpt::parse_guid(guid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_gpt_larger_than_mbr_lba_limit() {
        let device_size = (u32::MAX as u64 + 2) * 512;
        let gpt = GptModel::format(device_size, 512).unwrap();
        let table = TableModel::Gpt(gpt);
        let err = convert_table(&table, "mbr", device_size / 512, 512).unwrap_err();
        assert!(err.to_string().contains("límite"));
    }

    #[test]
    fn maps_mbr_types_to_gpt_guids() {
        assert_eq!(
            mbr_type_to_gpt(0xEF).unwrap(),
            gpt::parse_guid(GUID_EFI_SYSTEM).unwrap()
        );
        assert_eq!(
            mbr_type_to_gpt(0x07).unwrap(),
            gpt::parse_guid(GUID_BASIC_DATA).unwrap()
        );
        assert_eq!(mbr_type_to_gpt(0x83).unwrap(), gpt::parse_guid(GUID_LINUX_FILESYSTEM).unwrap());
        assert_eq!(mbr_type_to_gpt(0x8E).unwrap(), gpt::parse_guid(GUID_LINUX_LVM).unwrap());
        assert!(mbr_type_to_gpt(0xDA).is_none());
    }

    #[test]
    fn maps_gpt_guids_to_mbr_types() {
        assert_eq!(gpt_type_to_mbr(GUID_EFI_SYSTEM), Some(0xEF));
        assert_eq!(gpt_type_to_mbr(GUID_BASIC_DATA), Some(0x07));
        assert_eq!(gpt_type_to_mbr(GUID_LINUX_FILESYSTEM), Some(0x83));
        assert_eq!(gpt_type_to_mbr(GUID_LINUX_LVM), Some(0x8E));
        assert_eq!(gpt_type_to_mbr("21686148-6449-6E6F-744E-656564454649"), None);
    }
}
