use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, ERROR_MORE_DATA, ERROR_SUCCESS, GENERIC_READ, HANDLE,
    HMODULE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType,
    GetFinalPathNameByHandleW, GetVolumeInformationW, OPEN_EXISTING, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::RestartManager::{
    CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmForceShutdown,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE};

use crate::error::{Error, Result};
use crate::fs::volume::volume_mount_points;
use crate::physical::to_wide;

fn wide_to_string(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

fn debug_log(message: &str) {
    if std::env::var_os("PARTWIN_DEBUG_HANDLES").is_none() {
        return;
    }
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("partwin-handles-debug.log"))
    {
        let _ = writeln!(file, "{message}");
        let _ = file.flush();
    }
}

/// Resource paths passed to Restart Manager for a volume: the exact paths of
/// files currently open on the volume (discovered by enumerating system
/// handles), plus the volume mount points as fallback.
fn volume_resources(volume_path: &str) -> Result<Vec<String>> {
    let mut resources: BTreeSet<String> = enumerate_open_files_isolated(volume_path)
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
    object_type_index: u16,
}

fn enumerate_system_handles() -> Result<Vec<RawHandleEntry>> {
    debug_log("enumerate_system_handles: start");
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
            let object_type_index =
                u16::from_le_bytes(buffer[offset + 30..offset + 32].try_into().unwrap());
            if pid <= 4 || pid > u32::MAX as u64 {
                continue;
            }
            entries.push(RawHandleEntry {
                pid: pid as u32,
                handle: handle as usize,
                object_type_index,
            });
        }
        debug_log(&format!("enumerate_system_handles: end count={}", entries.len()));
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
    debug_log(&format!("enumerate_open_files: serial={target_serial:?} mounts={mount_points:?}"));
    let current_pid = std::process::id();
    let current_process = unsafe { GetCurrentProcess() };
    let mut current_session = 0u32;
    unsafe {
        ProcessIdToSessionId(current_pid, &mut current_session);
    }
    let mut session_cache: HashMap<u32, bool> = HashMap::new();

    // Determine the object type index used for File objects by opening a
    // known file in our own process and locating its handle entry.
    let probe_path_string = std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| r"C:\Windows\System32\kernel32.dll".to_string());
    let probe_path = to_wide(&probe_path_string);
    let probe_handle = unsafe {
        CreateFileW(
            probe_path.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if probe_handle == INVALID_HANDLE_VALUE {
        debug_log(&format!("probe open failed: {}", std::io::Error::last_os_error()));
        return Err(Error::Operation(
            "no se pudo abrir un archivo de sondeo para identificar el tipo File".into(),
        ));
    }
    let probe_value = probe_handle as usize;
    let handles = enumerate_system_handles()?;
    debug_log(&format!("enumerate_open_files: entries={}", handles.len()));
    debug_log(&format!(
        "probe handle={probe_value:#x} pid={current_pid} own_entries={}",
        handles.iter().filter(|entry| entry.pid == current_pid).count()
    ));
    let found_probe = handles
        .iter()
        .find(|entry| entry.pid == current_pid && entry.handle == probe_value);
    if let Some(entry) = found_probe {
        debug_log(&format!(
            "probe found object_type_index={} handle={:#x}",
            entry.object_type_index, entry.handle
        ));
    } else {
        let sample: Vec<String> = handles
            .iter()
            .filter(|entry| entry.pid == current_pid)
            .take(5)
            .map(|entry| format!("{:#x}/{}", entry.handle, entry.object_type_index))
            .collect();
        debug_log(&format!("probe NOT found; own sample={sample:?}"));
    }
    let file_type_index = found_probe.map(|entry| entry.object_type_index);
    unsafe {
        CloseHandle(probe_handle);
    }
    let Some(file_type_index) = file_type_index else {
        return Err(Error::Operation(
            "no se encontró el tipo de objeto File en la tabla de handles".into(),
        ));
    };
    debug_log(&format!("enumerate_open_files: file_type_index={file_type_index}"));
    let mut candidates: Vec<(u32, usize)> = Vec::new();
    for entry in &handles {
        if entry.pid <= 4 || entry.pid == current_pid || entry.object_type_index != file_type_index {
            continue;
        }
        let same_session = *session_cache.entry(entry.pid).or_insert_with(|| {
            let mut session = 0u32;
            let ok = unsafe { ProcessIdToSessionId(entry.pid, &mut session) };
            ok != 0 && session == current_session
        });
        if same_session {
            candidates.push((entry.pid, entry.handle));
        }
    }
    debug_log(&format!("enumerate_open_files: candidates={}", candidates.len()));

    enum WorkerMessage {
        Path(String),
        Done,
    }

    let worker_count = 8usize.min(candidates.len().max(1));
    let candidates = Arc::new(candidates);
    let cursor = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::channel::<WorkerMessage>();
    let current_process_value = current_process as usize;
    let volume_path_owned = volume_path.to_string();
    let mount_points_owned = mount_points.clone();

    for _ in 0..worker_count {
        let candidates = Arc::clone(&candidates);
        let cursor = Arc::clone(&cursor);
        let sender = sender.clone();
        let volume_path = volume_path_owned.clone();
        let mount_points = mount_points_owned.clone();
        std::thread::spawn(move || {
            let mut process_cache: HashMap<u32, usize> = HashMap::new();
            let mut path_buffer = vec![0u16; 1024];
            let current_process = current_process_value as HANDLE;
            loop {
                let index = cursor.fetch_add(1, Ordering::Relaxed);
                let Some(&(pid, handle_value)) = candidates.get(index) else {
                    break;
                };
                let process_value = *process_cache.entry(pid).or_insert_with(|| unsafe {
                    OpenProcess(PROCESS_DUP_HANDLE, 0, pid) as usize
                });
                if process_value == 0 {
                    continue;
                }
                let mut duplicated: HANDLE = null_mut();
                let ok = unsafe {
                    windows_sys::Win32::Foundation::DuplicateHandle(
                        process_value as HANDLE,
                        handle_value as HANDLE,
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
                                normalize_volume_path(&path, &volume_path, &mount_points)
                            {
                                let _ = sender.send(WorkerMessage::Path(normalized));
                            }
                        }
                    }
                }
                unsafe {
                    CloseHandle(duplicated);
                }
            }
            for process in process_cache.values() {
                if *process != 0 {
                    unsafe {
                        CloseHandle(*process as HANDLE);
                    }
                }
            }
            let _ = sender.send(WorkerMessage::Done);
        });
    }
    drop(sender);

    let mut paths: BTreeSet<String> = BTreeSet::new();
    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_secs(3);
    let mut workers_done = 0usize;
    let mut last_worker_grace: Option<std::time::Instant> = None;
    while workers_done < worker_count {
        let now = std::time::Instant::now();
        let mut remaining = deadline.saturating_duration_since(now);
        // All candidates have been fetched once all but one worker finished;
        // a single worker blocked on an unrelated handle must not delay the
        // scan for the full timeout.
        if workers_done + 1 >= worker_count {
            let grace_end = *last_worker_grace.get_or_insert(now)
                + std::time::Duration::from_millis(500);
            remaining = remaining.min(grace_end.saturating_duration_since(now));
        }
        if remaining.is_zero() {
            debug_log("enumerate_open_files: worker deadline exceeded");
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(WorkerMessage::Path(path)) => {
                debug_log(&format!("enumerate_open_files: path {path}"));
                paths.insert(path);
            }
            Ok(WorkerMessage::Done) => workers_done += 1,
            Err(err) => {
                debug_log(&format!(
                    "enumerate_open_files: receive stopped ({err:?}) workers_done={workers_done}/{worker_count} elapsed={:?}",
                    started.elapsed()
                ));
                break;
            }
        }
    }
    debug_log(&format!(
        "enumerate_open_files: done paths={} workers_done={workers_done}/{worker_count} elapsed={:?}",
        paths.len(),
        started.elapsed()
    ));
    Ok(paths.into_iter().collect())
}
type RmStartSessionFn =
    unsafe extern "system" fn(*mut u32, u32, *mut u16) -> u32;
type RmRegisterResourcesFn = unsafe extern "system" fn(
    u32,
    u32,
    *const *const u16,
    u32,
    *const c_void,
    u32,
    *const *const u16,
) -> u32;
type RmGetListFn = unsafe extern "system" fn(
    u32,
    *mut u32,
    *mut u32,
    *mut RM_PROCESS_INFO,
    *mut u32,
) -> u32;
type RmShutdownFn = unsafe extern "system" fn(
    u32,
    u32,
    Option<unsafe extern "system" fn(u32)>,
) -> u32;
type RmEndSessionFn = unsafe extern "system" fn(u32) -> u32;

/// Restart Manager is loaded dynamically so the agent binary does not
/// statically import rstrtmgr.dll, which is absent from WinPE.
struct RestartManagerApi {
    start_session: RmStartSessionFn,
    register_resources: RmRegisterResourcesFn,
    get_list: RmGetListFn,
    shutdown: RmShutdownFn,
    end_session: RmEndSessionFn,
}

unsafe fn load_proc<T: Copy>(module: HMODULE, name: &[u8]) -> Option<T> {
    let address = unsafe { GetProcAddress(module, name.as_ptr()) }?;
    Some(unsafe { std::mem::transmute_copy::<
        unsafe extern "system" fn() -> isize,
        T,
    >(&address) })
}

fn restart_manager_api() -> Result<&'static RestartManagerApi> {
    static API: OnceLock<std::result::Result<RestartManagerApi, String>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let wide = to_wide("rstrtmgr.dll");
        let module = LoadLibraryW(wide.as_ptr());
        if module.is_null() {
            return Err(
                "Restart Manager no está disponible (no se pudo cargar rstrtmgr.dll)".into(),
            );
        }
        let missing = || "Restart Manager no expone las funciones esperadas".to_string();
        Ok(RestartManagerApi {
            start_session: load_proc(module, b"RmStartSession\0").ok_or_else(missing)?,
            register_resources: load_proc(module, b"RmRegisterResources\0")
                .ok_or_else(missing)?,
            get_list: load_proc(module, b"RmGetList\0").ok_or_else(missing)?,
            shutdown: load_proc(module, b"RmShutdown\0").ok_or_else(missing)?,
            end_session: load_proc(module, b"RmEndSession\0").ok_or_else(missing)?,
        })
    })
    .as_ref()
    .map_err(|err| Error::Operation(err.clone()))
}

struct RmSession(u32);

impl Drop for RmSession {
    fn drop(&mut self) {
        if let Ok(api) = restart_manager_api() {
            unsafe {
                (api.end_session)(self.0);
            }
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

    let api = restart_manager_api()?;
    let mut session = 0u32;
    let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
    let status = unsafe { (api.start_session)(&mut session, 0, key.as_mut_ptr()) };
    if status != ERROR_SUCCESS {
        return Err(Error::Operation(format!(
            "no se pudo iniciar una sesión de Restart Manager (código {status})"
        )));
    }
    let session = RmSession(session);

    let wide_resources: Vec<Vec<u16>> = resources.iter().map(|res| to_wide(res)).collect();
    let pointers: Vec<*const u16> = wide_resources.iter().map(|res| res.as_ptr()).collect();
    let status = unsafe {
        (api.register_resources)(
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
    let api = restart_manager_api()?;
    let mut needed = 0u32;
    let mut count = 0u32;
    let mut reasons = 0u32;
    let status = unsafe {
        (api.get_list)(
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
        (api.get_list)(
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
    debug_log("close_volume_handle_holders: start");
    let api = restart_manager_api()?;
    let session = start_session_with_resources(volume_path)?;
    debug_log("close_volume_handle_holders: session started");
    let holders = query_holders(&session)?;
    debug_log(&format!("close_volume_handle_holders: holders={}", holders.len()));
    let names: Vec<String> = holders.iter().map(holder_name).collect();
    if holders.is_empty() {
        return Ok(names);
    }

    // Explicit opt-in: force shutdown avoids waiting indefinitely on
    // applications that do not process graceful close requests.
    debug_log("close_volume_handle_holders: calling RmShutdown");
    let status = unsafe { (api.shutdown)(session.0, RmForceShutdown as u32, None) };
    debug_log(&format!("close_volume_handle_holders: RmShutdown status={status}"));
    if status != ERROR_SUCCESS {
        return Err(Error::Operation(format!(
            "Restart Manager no pudo cerrar las aplicaciones que usan el volumen (código {status}): {}",
            names.join(", ")
        )));
    }
    Ok(names)
}

/// Runs in a short-lived helper process: enumerates open files on the volume
/// and prints one path per line on stdout. Isolating this work in a child
/// process guarantees that any blocked handle-check is terminated by the OS
/// (releasing all duplicated handles) when the parent kills the helper.
pub fn run_handle_enumeration_helper(volume_path: &str) -> Result<()> {
    let paths = enumerate_open_files_on_volume(volume_path)?;
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    for path in paths {
        writeln!(handle, "{path}")?;
    }
    handle.flush()?;
    Ok(())
}

fn enumerate_open_files_isolated(volume_path: &str) -> Result<Vec<String>> {
    use std::io::Read;
    let executable = std::env::current_exe()?;
    let mut child = std::process::Command::new(executable)
        .arg("--partwin-enum-handles")
        .arg(volume_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        match child.try_wait()? {
            Some(_) => break,
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut output);
    }
    Ok(output
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect())
}