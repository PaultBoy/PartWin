use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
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
    let commit_result = fsctl(
        handle.0,
        FSCTL_SHRINK_VOLUME,
        &info as *const SHRINK_VOLUME_INFORMATION as *const c_void,
        size_of::<SHRINK_VOLUME_INFORMATION>() as u32,
    );

    if let Err(err) = commit_result {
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

    Ok(())
}
