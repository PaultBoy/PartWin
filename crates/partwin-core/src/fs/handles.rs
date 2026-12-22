use std::collections::{BTreeSet, HashMap};
use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, ERROR_MORE_DATA, ERROR_SUCCESS, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType,
    GetFinalPathNameByHandleW, GetVolumeInformationW, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::RestartManager::{
    CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmForceShutdown, RmGetList,
    RmRegisterResources, RmShutdown, RmStartSession,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE};

use crate::error::{Error, Result};
use crate::fs::volume::volume_mount_points;
use crate::physical::to_wide;

fn wide_to_string(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

/// Resource paths passed to Restart Manager for a volume: the exact paths of
/// files currently open on the volume (discovered by enumerating system
/// handles), plus the volume mount points as fallback.
fn volume_resources(volume_path: &str) -> Result<Vec<String>> {
    let mut resources: BTreeSet<String> = enumerate_open_files_on_volume(volume_path)
        .unwrap_or_default()
        .into_iter()
        .collect();
    if resources.is_empty() {
        for mount in volume_mount_points(volume_path)? {
            if mount.len() == 3 && mount.as_bytes()[1] == b':' {
                resources.insert(mount);
            }
        }
    }
    Ok(resources.into_iter().collect())
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        class: u32,
        info: *mut c_void,
        len: u32,
        return_len: *mut u32,
    ) -> i32;
}

const SYSTEM_EXTENDED_HANDLE_INFORMATION: u32 = 64;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
const HANDLE_ENTRY_SIZE: usize = 40;

struct RawHandleEntry {
    pid: u32,
    handle: usize,
}

fn enumerate_system_handles() -> Result<Vec<RawHandleEntry>> {
    let mut len = 1usize << 20;
    for _ in 0..8 {
        let mut buffer = vec![0u8; len];
        let mut returned = 0u32;
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_EXTENDED_HANDLE_INFORMATION,
                buffer.as_mut_ptr() as *mut c_void,
                len as u32,
                &mut returned,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH || status == 0xC000_0004u32 as i32 {
            len = (returned as usize).max(len * 2).max(1 << 20);
            continue;
        }
        if status != 0 {
            return Err(Error::Operation(format!(
                "NtQuerySystemInformation falló ({status:#x})"
            )));
        }
        let count = u64::from_le_bytes(buffer[0..8].try_into().unwrap()) as usize;
        let entries_start = 16usize;
        let max_entries = len.saturating_sub(entries_start) / HANDLE_ENTRY_SIZE;
        let count = count.min(max_entries);
        let mut entries = Vec::with_capacity(count);
        for index in 0..count {
            let offset = entries_start + index * HANDLE_ENTRY_SIZE;
            let pid = u64::from_le_bytes(buffer[offset + 8..offset + 16].try_into().unwrap());
            let handle =
                u64::from_le_bytes(buffer[offset + 16..offset + 24].try_into().unwrap());
            if pid == 0 || pid > u32::MAX as u64 {
                continue;
            }
            entries.push(RawHandleEntry {
                pid: pid as u32,
                handle: handle as usize,
            });
        }
        return Ok(entries);
    }
    Err(Error::Operation(
        "no se pudo obtener la lista de handles del sistema".into(),
    ))
}

fn normalize_volume_path(path: &str, volume_path: &str, mount_points: &[String]) -> Option<String> {
    let stripped = path.strip_prefix(r"\\?\").unwrap_or(path);
    for mount in mount_points {
        if stripped.len() >= mount.len()
            && stripped[..mount.len()].eq_ignore_ascii_case(mount)
        {
            return Some(stripped.to_string());
        }
    }
    let volume_name = volume_path.trim_end_matches('\\');
    let volume_tail = volume_name.strip_prefix(r"\\?\").unwrap_or(volume_name);
    let prefix = format!("{volume_tail}\\");
    if stripped.len() >= prefix.len() && stripped[..prefix.len()].eq_ignore_ascii_case(&prefix) {
        let suffix = &stripped[prefix.len()..];
        if let Some(mount) = mount_points
            .iter()
            .find(|mount| mount.len() == 3 && mount.as_bytes()[1] == b':')
        {
            return Some(format!("{mount}{suffix}"));
        }
        return Some(path.to_string());
    }
    None
}

fn get_volume_serial(volume_path: &str, mount_points: &[String]) -> Option<u32> {
    let root = mount_points
        .iter()
        .find(|mount| mount.len() == 3 && mount.as_bytes()[1] == b':')
        .cloned()
        .unwrap_or_else(|| volume_path.to_string());
    let wide = to_wide(&root);
    let mut serial = 0u32;
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            null_mut(),
            0,
            &mut serial,
            null_mut(),
            null_mut(),
            null_mut(),
            0,
        )
    };
    if ok != 0 { Some(serial) } else { None }
}
/// Enumerates all system handles and returns the distinct file paths on the
/// given volume that are currently open by any process.
fn enumerate_open_files_on_volume(volume_path: &str) -> Result<Vec<String>> {
    let mount_points = volume_mount_points(volume_path)?;
    let target_serial = get_volume_serial(volume_path, &mount_points);
    let handles = enumerate_system_handles()?;
    let current_pid = std::process::id();
    let current_process = unsafe { GetCurrentProcess() };
    let mut process_cache: HashMap<u32, HANDLE> = HashMap::new();
    let mut paths: BTreeSet<String> = BTreeSet::new();
    let mut path_buffer = vec![0u16; 1024];

    for entry in handles {
        if entry.pid == current_pid {
            continue;
        }
        let process = *process_cache.entry(entry.pid).or_insert_with(|| unsafe {
            OpenProcess(PROCESS_DUP_HANDLE, 0, entry.pid)
        });
        if process.is_null() {
            continue;
        }
        let mut duplicated: HANDLE = null_mut();
        let ok = unsafe {
            windows_sys::Win32::Foundation::DuplicateHandle(
                process,
                entry.handle as HANDLE,
                current_process,
                &mut duplicated,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 || duplicated.is_null() {
            continue;
        }
        let file_type = unsafe { GetFileType(duplicated) };
        if file_type == FILE_TYPE_DISK {
            let mut matches_volume = target_serial.is_none();
            if let Some(target_serial) = target_serial {
                let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
                let ok = unsafe { GetFileInformationByHandle(duplicated, &mut info) };
                matches_volume = ok != 0 && info.dwVolumeSerialNumber == target_serial;
            }
            if matches_volume {
                let length = unsafe {
                    GetFinalPathNameByHandleW(
                        duplicated,
                        path_buffer.as_mut_ptr(),
                        path_buffer.len() as u32,
                        VOLUME_NAME_DOS,
                    )
                } as usize;
                if length > 0 && length <= path_buffer.len() {
                    let path = String::from_utf16_lossy(&path_buffer[..length]);
                    if let Some(normalized) =
                        normalize_volume_path(&path, volume_path, &mount_points)
                    {
                        paths.insert(normalized);
                    }
                }
            }
        }
        unsafe {
            CloseHandle(duplicated);
        }
    }
    for process in process_cache.values() {
        if !process.is_null() {
            unsafe {
                CloseHandle(*process);
            }
        }
    }
    Ok(paths.into_iter().collect())
}

struct RmSession(u32);

impl Drop for RmSession {
    fn drop(&mut self) {
        unsafe {
            RmEndSession(self.0);
        }
    }
}

fn start_session_with_resources(volume_path: &str) -> Result<RmSession> {
    let resources = volume_resources(volume_path)?;
    if resources.is_empty() {
        return Err(Error::Operation(
            "el volumen no tiene rutas registrables para Restart Manager".into(),
        ));
    }

    let mut session = 0u32;
    let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
    let status = unsafe { RmStartSession(&mut session, 0, key.as_mut_ptr()) };
    if status != ERROR_SUCCESS {
        return Err(Error::Operation(format!(
            "no se pudo iniciar una sesión de Restart Manager (código {status})"
        )));
    }
    let session = RmSession(session);

    let wide_resources: Vec<Vec<u16>> = resources.iter().map(|res| to_wide(res)).collect();
    let pointers: Vec<*const u16> = wide_resources.iter().map(|res| res.as_ptr()).collect();
    let status = unsafe {
        RmRegisterResources(
            session.0,
            pointers.len() as u32,
            pointers.as_ptr(),
            0,
            null(),
            0,
            null(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(Error::Operation(format!(
            "no se pudieron registrar los recursos en Restart Manager (código {status})"
        )));
    }
    Ok(session)
}

fn query_holders(session: &RmSession) -> Result<Vec<RM_PROCESS_INFO>> {
    let mut needed = 0u32;
    let mut count = 0u32;
    let mut reasons = 0u32;
    let status = unsafe {
        RmGetList(
            session.0,
            &mut needed,
            &mut count,
            null_mut(),
            &mut reasons,
        )
    };
    if status == ERROR_SUCCESS {
        return Ok(Vec::new());
    }
    if status != ERROR_MORE_DATA {
        return Err(Error::Operation(format!(
            "no se pudo consultar Restart Manager (código {status})"
        )));
    }
    let mut infos: Vec<RM_PROCESS_INFO> = vec![Default::default(); needed as usize];
    count = needed;
    let mut reasons = 0u32;
    let status = unsafe {
        RmGetList(
            session.0,
            &mut needed,
            &mut count,
            infos.as_mut_ptr(),
            &mut reasons,
        )
    };
    if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
        return Err(Error::Operation(format!(
            "no se pudo consultar Restart Manager (código {status})"
        )));
    }
    infos.truncate(count as usize);
    Ok(infos)
}

fn holder_name(info: &RM_PROCESS_INFO) -> String {
    let app = wide_to_string(&info.strAppName);
    if !app.is_empty() {
        return app;
    }
    let service = wide_to_string(&info.strServiceShortName);
    if !service.is_empty() {
        return service;
    }
    format!("PID {}", info.Process.dwProcessId)
}

/// Lists the applications/services holding handles on a volume according to
/// Restart Manager.
pub fn list_volume_handle_holders(volume_path: &str) -> Result<Vec<String>> {
    let session = start_session_with_resources(volume_path)?;
    let holders = query_holders(&session)?;
    Ok(holders.iter().map(holder_name).collect())
}

/// Closes applications/services holding handles on a volume through Restart
/// Manager and returns their names. Tries a graceful shutdown first and falls
/// back to a forced shutdown if needed.
pub fn close_volume_handle_holders(volume_path: &str) -> Result<Vec<String>> {
    let session = start_session_with_resources(volume_path)?;
    let holders = query_holders(&session)?;
    let names: Vec<String> = holders.iter().map(holder_name).collect();
    if holders.is_empty() {
        return Ok(names);
    }

    // Explicit opt-in: force shutdown avoids waiting indefinitely on
    // applications that do not process graceful close requests.
    let status = unsafe { RmShutdown(session.0, RmForceShutdown as u32, None) };
    if status != ERROR_SUCCESS {
        return Err(Error::Operation(format!(
            "Restart Manager no pudo cerrar las aplicaciones que usan el volumen (código {status}): {}",
            names.join(", ")
        )));
    }
    Ok(names)
}
