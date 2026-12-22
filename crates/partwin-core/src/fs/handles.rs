use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::RestartManager::{
    CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmForceShutdown, RmGetList,
    RmRegisterResources, RmShutdown, RmStartSession,
};

use crate::error::{Error, Result};
use crate::fs::volume::volume_mount_points;
use crate::physical::to_wide;

fn wide_to_string(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

/// Resource paths passed to Restart Manager for a volume.
fn volume_resources(volume_path: &str) -> Result<Vec<String>> {
    let resources = volume_mount_points(volume_path)?
        .into_iter()
        .filter(|mount| mount.len() == 3 && mount.as_bytes()[1] == b':')
        .collect::<Vec<_>>();
    Ok(resources)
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

    let mut status = unsafe { RmShutdown(session.0, 0, None) };
    if status != ERROR_SUCCESS {
        status = unsafe { RmShutdown(session.0, RmForceShutdown as u32, None) };
    }
    if status != ERROR_SUCCESS {
        return Err(Error::Operation(format!(
            "Restart Manager no pudo cerrar las aplicaciones que usan el volumen (código {status}): {}",
            names.join(", ")
        )));
    }
    Ok(names)
}
