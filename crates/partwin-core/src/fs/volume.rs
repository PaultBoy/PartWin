use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DeleteVolumeMountPointW, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetLogicalDrives, GetVolumePathNamesForVolumeNameW, OPEN_EXISTING, SetVolumeLabelW,
    SetVolumeMountPointW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_EXTEND_VOLUME, FSCTL_SHRINK_VOLUME, SHRINK_VOLUME_INFORMATION, ShrinkAbort, ShrinkCommit,
    ShrinkPrepare,
};

use crate::error::{Error, Result};
use crate::physical::{OwnedHandle, to_wide};

fn open_volume_for_fsctl(path: &str) -> Result<OwnedHandle> {
    let wide = to_wide(path.trim_end_matches('\\'));
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::Operation(format!(
            "cannot open volume {path} for filesystem operation: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(OwnedHandle(handle))
}

fn fsctl(
    handle: HANDLE,
    code: u32,
    input: *const c_void,
    input_len: u32,
) -> io::Result<()> {
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            input,
            input_len,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Extends a mounted NTFS volume to `new_size_sectors` logical filesystem
/// sectors.
///
/// The underlying partition must already cover the new size.
pub fn extend_volume(path: &str, new_size_sectors: u64) -> Result<()> {
    let handle = open_volume_for_fsctl(path)?;
    let sectors = i64::try_from(new_size_sectors)
        .map_err(|_| Error::Operation("new volume size is too large".into()))?;
    fsctl(
        handle.0,
        FSCTL_EXTEND_VOLUME,
        &sectors as *const i64 as *const c_void,
        size_of::<i64>() as u32,
    )
    .map_err(|err| {
        Error::Operation(format!(
            "FSCTL_EXTEND_VOLUME failed on {path}: {err}"
        ))
    })
}

/// Prepares and commits a shrink of a mounted NTFS volume to
/// `new_number_of_sectors`.
///
/// If the filesystem cannot shrink because data is allocated near the end of
/// the volume, the shrink is aborted and an error is returned.
pub fn shrink_volume(path: &str, new_number_of_sectors: u64) -> Result<()> {
    let handle = open_volume_for_fsctl(path)?;
    let sectors = i64::try_from(new_number_of_sectors)
        .map_err(|_| Error::Operation("new sector count is too large".into()))?;

    let mut info = SHRINK_VOLUME_INFORMATION {
        ShrinkRequestType: ShrinkPrepare,
        Flags: 0,
        NewNumberOfSectors: sectors,
    };
    fsctl(
        handle.0,
        FSCTL_SHRINK_VOLUME,
        &info as *const SHRINK_VOLUME_INFORMATION as *const c_void,
        size_of::<SHRINK_VOLUME_INFORMATION>() as u32,
    )
    .map_err(|err| {
        Error::Operation(format!(
            "cannot prepare shrink on {path}: {err}"
        ))
    })?;

    info.ShrinkRequestType = ShrinkCommit;
    info.NewNumberOfSectors = 0;
    let mut commit_attempts = 0u32;
    loop {
        let commit_result = fsctl(
            handle.0,
            FSCTL_SHRINK_VOLUME,
            &info as *const SHRINK_VOLUME_INFORMATION as *const c_void,
            size_of::<SHRINK_VOLUME_INFORMATION>() as u32,
        );
        match commit_result {
            Ok(()) => break,
            Err(err)
                if err.raw_os_error() == Some(5) && commit_attempts < 19 =>
            {
                // A just-relocated file can be transiently held open by an
                // antivirus/indexer filter while NTFS commits the shrink.
                commit_attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            Err(err) => {
                let abort_info = SHRINK_VOLUME_INFORMATION {
                    ShrinkRequestType: ShrinkAbort,
                    Flags: 0,
                    NewNumberOfSectors: 0,
                };
                let _ = fsctl(
                    handle.0,
                    FSCTL_SHRINK_VOLUME,
                    &abort_info as *const SHRINK_VOLUME_INFORMATION as *const c_void,
                    size_of::<SHRINK_VOLUME_INFORMATION>() as u32,
                );
                return Err(Error::Operation(format!(
                    "cannot shrink {path}: {err}. There may be data allocated near the end of the volume."
                )));
            }
        }
    }

    Ok(())
}

fn volume_name_with_slash(volume_path: &str) -> String {
    if volume_path.ends_with('\\') {
        volume_path.to_string()
    } else {
        format!("{volume_path}\\")
    }
}

/// Returns the mount points (drive roots and folder mount points) of a volume.
pub fn volume_mount_points(volume_path: &str) -> Result<Vec<String>> {
    let volume_name = volume_name_with_slash(volume_path);
    let wide = to_wide(&volume_name);
    let mut buffer = vec![0u16; 1024];
    let mut needed = 0u32;
    let ok = unsafe {
        GetVolumePathNamesForVolumeNameW(
            wide.as_ptr(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_MORE_DATA as i32) && needed as usize > buffer.len() {
            buffer.resize(needed as usize, 0);
            let mut needed2 = 0u32;
            let ok2 = unsafe {
                GetVolumePathNamesForVolumeNameW(
                    wide.as_ptr(),
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    &mut needed2,
                )
            };
            if ok2 == 0 {
                return Err(Error::Operation(format!(
                    "cannot query mount points for {volume_path}: {}",
                    io::Error::last_os_error()
                )));
            }
        } else {
            return Err(Error::Operation(format!(
                "cannot query mount points for {volume_path}: {err}"
            )));
        }
    }

    let mut mount_points = Vec::new();
    let mut start = 0usize;
    while start < buffer.len() && buffer[start] != 0 {
        let end = buffer[start..]
            .iter()
            .position(|&unit| unit == 0)
            .map(|pos| start + pos)
            .unwrap_or(buffer.len());
        let text = String::from_utf16_lossy(&buffer[start..end]);
        if !text.is_empty() {
            mount_points.push(text);
        }
        start = end + 1;
    }
    Ok(mount_points)
}

fn is_drive_letter_mount(mount_point: &str) -> bool {
    let bytes = mount_point.as_bytes();
    bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn drive_letter_in_use(letter: char) -> bool {
    let drives = unsafe { GetLogicalDrives() };
    let index = (letter.to_ascii_uppercase() as u8).wrapping_sub(b'A') as u32;
    index < 26 && (drives & (1 << index)) != 0
}

/// Assigns a drive letter to a volume, or removes its drive letter when
/// `letter` is `None`.
pub fn set_drive_letter(volume_path: &str, letter: Option<char>) -> Result<()> {
    let volume_name = volume_name_with_slash(volume_path);
    let mount_points = volume_mount_points(&volume_name)?;
    let existing_drive_mounts: Vec<String> = mount_points
        .iter()
        .filter(|mount| is_drive_letter_mount(mount))
        .cloned()
        .collect();

    match letter {
        Some(letter) => {
            let upper = letter.to_ascii_uppercase();
            if !upper.is_ascii_alphabetic() {
                return Err(Error::Operation(format!(
                    "letra de unidad inválida: '{letter}'"
                )));
            }
            let target = format!("{upper}:\\");
            if existing_drive_mounts
                .iter()
                .any(|mount| mount.eq_ignore_ascii_case(&target))
            {
                return Ok(());
            }
            if drive_letter_in_use(upper) {
                return Err(Error::Operation(format!(
                    "la letra {upper}: ya está en uso por otro volumen"
                )));
            }
            // Windows supports only one drive letter per volume: remove the
            // current one first, restoring it if assigning the new one fails.
            let previous = existing_drive_mounts.first().cloned();
            if let Some(previous) = &previous {
                let wide = to_wide(previous);
                if unsafe { DeleteVolumeMountPointW(wide.as_ptr()) } == 0 {
                    return Err(Error::Operation(format!(
                        "no se pudo quitar la letra anterior {previous}: {}",
                        io::Error::last_os_error()
                    )));
                }
            }
            let volume_wide = to_wide(&volume_name);
            let target_wide = to_wide(&target);
            let ok = unsafe { SetVolumeMountPointW(target_wide.as_ptr(), volume_wide.as_ptr()) };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if let Some(previous) = previous {
                    let previous_wide = to_wide(&previous);
                    let _ = unsafe {
                        SetVolumeMountPointW(previous_wide.as_ptr(), volume_wide.as_ptr())
                    };
                }
                return Err(Error::Operation(format!(
                    "no se pudo asignar la letra {upper}: {err}"
                )));
            }
        }
        None => {
            for existing in existing_drive_mounts {
                let wide = to_wide(&existing);
                let ok = unsafe { DeleteVolumeMountPointW(wide.as_ptr()) };
                if ok == 0 {
                    return Err(Error::Operation(format!(
                        "no se pudo quitar la letra {existing}: {}",
                        io::Error::last_os_error()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Returns the drive letter of a volume if it is mounted on one.
pub fn current_drive_letter(volume_path: &str) -> Result<Option<char>> {
    let volume_name = volume_name_with_slash(volume_path);
    Ok(volume_mount_points(&volume_name)?.into_iter().find_map(|mount| {
        if is_drive_letter_mount(&mount) {
            mount
                .chars()
                .next()
                .filter(|letter| letter.is_ascii_alphabetic())
        } else {
            None
        }
    }))
}

/// Changes the filesystem volume label of a mounted volume (empty clears it).
pub fn set_volume_label(volume_path: &str, label: &str) -> Result<()> {
    if label.encode_utf16().count() > 32 {
        return Err(Error::Operation(
            "la etiqueta del volumen no puede superar 32 caracteres".into(),
        ));
    }
    let volume_name = volume_name_with_slash(volume_path);
    let mount_points = volume_mount_points(&volume_name).unwrap_or_default();
    let root = mount_points
        .iter()
        .find(|mount| is_drive_letter_mount(mount))
        .cloned()
        .unwrap_or(volume_name);
    let root_wide = to_wide(&root);
    let label_wide = to_wide(label);
    let ok = unsafe { SetVolumeLabelW(root_wide.as_ptr(), label_wide.as_ptr()) };
    if ok == 0 {
        return Err(Error::Operation(format!(
            "no se pudo cambiar la etiqueta del volumen {volume_path}: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}