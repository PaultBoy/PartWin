use std::ffi::c_void;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use std::ptr::{null, null_mut};

use crate::error::{Error, Result};
use crate::physical::to_wide;

type FormatCallback = unsafe extern "system" fn(u32, u32, *mut c_void) -> u8;
type FormatExFn = unsafe extern "system" fn(
    drive_name: *const u16,
    media_type: i32,
    file_system_name: *const u16,
    label: *const u16,
    quick_format: u8,
    cluster_size: u32,
    callback: FormatCallback,
);

#[derive(Default)]
struct CallbackState {
    finished: bool,
    success: bool,
    error: Option<String>,
    last_packet: u32,
    lock_failure: bool,
}

static STATE: Mutex<CallbackState> = Mutex::new(CallbackState {
    finished: false,
    success: false,
    error: None,
    last_packet: 0,
    lock_failure: false,
});

unsafe extern "system" fn format_callback(
    packet_type: u32,
    packet_length: u32,
    packet_data: *mut c_void,
) -> u8 {
    if let Ok(mut state) = STATE.lock() {
        state.last_packet = packet_type;
        match packet_type {
            // FmIfsFinished
            11 => {
                state.finished = true;
                if !packet_data.is_null() && packet_length >= 1 {
                    state.success = unsafe { *(packet_data as *const u8) } != 0;
                }
            }
            // Error packet types reported by fmifs.
            3 => state.error = Some("sistema de archivos incompatible".into()),
            5 => state.error = Some("medio incompatible".into()),
            6 => state.error = Some("acceso denegado".into()),
            7 => state.error = Some("medio protegido contra escritura".into()),
            8 => {
                state.error = Some("no se pudo bloquear el volumen".into());
                state.lock_failure = true;
            }
            9 => state.error = Some("no se puede hacer formateo rápido".into()),
            10 => state.error = Some("error de E/S".into()),
            12 => state.error = Some("etiqueta inválida".into()),
            _ => {}
        }
    }
    // Return TRUE to continue the operation.
    1
}

/// Formats a mounted Windows volume using `fmifs.dll!FormatEx`.
///
/// `volume_path` is a volume GUID path (`\\?\Volume{...}\`) or a drive root.
/// `filesystem` should be one of `NTFS`, `FAT32` or `exFAT`.
pub fn format_volume(
    volume_path: &str,
    filesystem: &str,
    label: &str,
    quick: bool,
    cluster_size: u32,
    force_dismount: bool,
) -> Result<()> {
    let drive = to_wide(volume_path.trim_end_matches('\\'));
    let fs = to_wide(filesystem);
    let label = to_wide(label);

    // Resolve FormatEx dynamically because fmifs.lib is not shipped in all SDKs.
    let library_name = to_wide("fmifs.dll");
    let library = unsafe { LoadLibraryW(library_name.as_ptr()) };
    if library.is_null() {
        return Err(Error::Operation("no se pudo cargar fmifs.dll".into()));
    }
    let Some(procedure) =
        (unsafe { GetProcAddress(library, c"FormatEx".as_ptr() as *const u8) })
    else {
        return Err(Error::Operation(
            "FormatEx no está disponible en fmifs.dll".into(),
        ));
    };
    let format_ex: FormatExFn = unsafe { std::mem::transmute(procedure) };

    let mut last_error: Option<String> = None;
    let mut force_attempted = false;
    let mut force_error: Option<String> = None;
    // Transient holders (indexers, antivirus filters, mount settle) can keep a
    // volume locked for a few seconds after the obvious applications close, so
    // retry lock failures with backoff instead of failing on the first try.
    const MAX_ATTEMPTS: u32 = 24;
    for attempt in 0..MAX_ATTEMPTS {
        {
            let mut state = STATE
                .lock()
                .map_err(|_| Error::Operation("format callback state is poisoned".into()))?;
            *state = CallbackState::default();
        }

        // FMIFS_MEDIA_TYPE::FmMediaFixed = 12.
        unsafe {
            format_ex(
                drive.as_ptr(),
                12,
                fs.as_ptr(),
                label.as_ptr(),
                u8::from(quick),
                cluster_size,
                format_callback,
            );
        }

        let state = STATE
            .lock()
            .map_err(|_| Error::Operation("format callback state is poisoned".into()))?;
        if !state.finished {
            return Err(Error::Operation(format!(
                "FormatEx no informó finalización (último paquete {})",
                state.last_packet
            )));
        }
        if state.success {
            return Ok(());
        }
        let message = state
            .error
            .clone()
            .unwrap_or_else(|| "error desconocido de FormatEx".into());
        let lock_failure = state.lock_failure;
        drop(state);
        last_error = Some(message);
        if lock_failure && attempt + 1 < MAX_ATTEMPTS {
            if force_dismount && !force_attempted {
                force_attempted = true;
                if let Err(err) = force_dismount_volume(volume_path) {
                    force_error = Some(err.to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
                continue;
            }
            if attempt % 4 == 1 {
                let _ = try_dismount_volume(volume_path);
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            continue;
        }
        break;
    }

    let mut message = format!(
        "el formateo falló: {}",
        last_error.unwrap_or_else(|| "error desconocido de FormatEx".into())
    );
    if let Some(force_error) = force_error {
        message.push_str(&format!("; desmontaje forzado falló: {force_error}"));
    }
    Err(Error::Operation(message))
}

/// Best-effort lock + dismount of a volume before formatting, used when
/// FormatEx reports that the volume could not be locked.
fn try_dismount_volume(volume_path: &str) -> bool {
    let wide = to_wide(volume_path.trim_end_matches('\\'));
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
        return false;
    }
    let mut returned = 0u32;
    let locked = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_LOCK_VOLUME,
            null(),
            0,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    let mut ok = false;
    if locked != 0 {
        let dismounted = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_DISMOUNT_VOLUME,
                null(),
                0,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        ok = dismounted != 0;
    }
    unsafe {
        windows_sys::Win32::Foundation::CloseHandle(handle);
    }
    ok
}
/// Forced dismount used only when the caller explicitly requests it: first
/// attempts `FSCTL_DISMOUNT_VOLUME` directly, then falls back to lock+dismount.
fn force_dismount_volume(volume_path: &str) -> Result<()> {
    let wide = to_wide(volume_path.trim_end_matches('\\'));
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
            "no se pudo abrir el volumen para desmontarlo: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut returned = 0u32;
    let mut dismounted = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_DISMOUNT_VOLUME,
            null(),
            0,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    if dismounted == 0 {
        let mut returned2 = 0u32;
        let locked = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_LOCK_VOLUME,
                null(),
                0,
                null_mut(),
                0,
                &mut returned2,
                null_mut(),
            )
        };
        if locked != 0 {
            dismounted = unsafe {
                DeviceIoControl(
                    handle,
                    FSCTL_DISMOUNT_VOLUME,
                    null(),
                    0,
                    null_mut(),
                    0,
                    &mut returned,
                    null_mut(),
                )
            };
        }
    }
    let error = std::io::Error::last_os_error();
    unsafe {
        windows_sys::Win32::Foundation::CloseHandle(handle);
    }
    if dismounted == 0 {
        return Err(Error::Operation(format!(
            "FSCTL_DISMOUNT_VOLUME falló: {error}"
        )));
    }
    Ok(())
}