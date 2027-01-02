use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_MORE_DATA, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LUID,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_PRIVILEGES, TOKEN_QUERY, LUID_AND_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FindClose,
    FindFirstFileW, FindNextFileW, GetFileAttributesW, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
    SetFileAttributesW, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_GET_RETRIEVAL_POINTERS, FSCTL_GET_VOLUME_BITMAP, FSCTL_MOVE_FILE, MOVE_FILE_DATA,
    STARTING_LCN_INPUT_BUFFER, STARTING_VCN_INPUT_BUFFER,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::error::{Error, Result};
use crate::physical::to_wide;

const BITMAP_HEADER_SIZE: usize = 16;
const BITMAP_INITIAL_BUFFER: usize = 64 * 1024;
const BITMAP_MAX_BUFFER: usize = 64 * 1024 * 1024;
const RETRIEVAL_INITIAL_BUFFER: usize = 1024 * 1024;

struct VolumeBitmap {
    start_lcn: u64,
    bit_count: u64,
    bits: Vec<u8>,
}

impl VolumeBitmap {
    fn allocated(&self, lcn: u64) -> bool {
        if lcn < self.start_lcn {
            return false;
        }
        let index = (lcn - self.start_lcn) as usize;
        if index as u64 >= self.bit_count {
            return false;
        }
        self.bits[index / 8] & (1 << (index % 8)) != 0
    }

    fn set(&mut self, lcn: u64, count: u64, allocated: bool) {
        if lcn < self.start_lcn {
            return;
        }
        let start = (lcn - self.start_lcn) as usize;
        let end = (start as u64 + count).min(self.bit_count) as usize;
        for index in start..end {
            if allocated {
                self.bits[index / 8] |= 1 << (index % 8);
            } else {
                self.bits[index / 8] &= !(1 << (index % 8));
            }
        }
    }

    fn allocated_at_or_above(&self, lcn: u64) -> u64 {
        let start = lcn.saturating_sub(self.start_lcn);
        let mut count = 0u64;
        let mut index = start;
        while index < self.bit_count {
            if self.allocated(self.start_lcn + index) {
                count += 1;
            }
            index += 1;
        }
        count
    }

    fn free_below(&self, limit: u64) -> u64 {
        let end = limit
            .min(self.start_lcn.saturating_add(self.bit_count))
            .saturating_sub(self.start_lcn);
        let full_bytes = (end / 8) as usize;
        let mut allocated = 0u64;
        for byte in self.bits.iter().take(full_bytes) {
            allocated += byte.count_ones() as u64;
        }
        let remainder = (end % 8) as u32;
        if remainder > 0
            && let Some(byte) = self.bits.get(full_bytes)
        {
            allocated += (byte & ((1u8 << remainder) - 1)).count_ones() as u64;
        }
        end - allocated
    }
}

fn enable_privilege(name: &str) -> bool {
    let wide = to_wide(name);
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    unsafe {
        if LookupPrivilegeValueW(null(), wide.as_ptr(), &mut luid) == 0 {
            return false;
        }
        let mut token = null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return false;
        }
        let state = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let ok = AdjustTokenPrivileges(token, 0, &state, 0, null_mut(), null_mut());
        let last = io::Error::last_os_error();
        CloseHandle(token);
        ok != 0 && last.raw_os_error() == Some(0)
    }
}

fn enable_backup_restore_privileges() {
    let _ = enable_privilege("SeBackupPrivilege");
    let _ = enable_privilege("SeRestorePrivilege");
}

fn open_volume_handle(volume_path: &str) -> Result<HANDLE> {
    let trimmed = volume_path.trim_end_matches('\\');
    let wide = to_wide(trimmed);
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
            "no se pudo abrir el volumen {volume_path} para reubicar clusters: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(handle)
}

fn read_volume_bitmap(volume: HANDLE) -> Result<VolumeBitmap> {
    let mut capacity = BITMAP_INITIAL_BUFFER;
    loop {
        let mut buffer = vec![0u8; capacity];
        let input = STARTING_LCN_INPUT_BUFFER { StartingLcn: 0 };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                volume,
                FSCTL_GET_VOLUME_BITMAP,
                &input as *const STARTING_LCN_INPUT_BUFFER as *const c_void,
                size_of::<STARTING_LCN_INPUT_BUFFER>() as u32,
                buffer.as_mut_ptr() as *mut c_void,
                buffer.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_MORE_DATA as i32) && capacity < BITMAP_MAX_BUFFER {
                capacity = (capacity * 2).min(BITMAP_MAX_BUFFER);
                continue;
            }
            return Err(Error::Operation(format!(
                "no se pudo leer el mapa de clusters del volumen: {err}"
            )));
        }
        let returned = returned as usize;
        if returned < BITMAP_HEADER_SIZE {
            return Err(Error::Operation(
                "respuesta corta de FSCTL_GET_VOLUME_BITMAP".into(),
            ));
        }
        let start_lcn = i64::from_le_bytes(buffer[0..8].try_into().unwrap());
        let bit_count = i64::from_le_bytes(buffer[8..16].try_into().unwrap());
        if start_lcn < 0 || bit_count < 0 {
            return Err(Error::Operation(
                "mapa de clusters del volumen inválido".into(),
            ));
        }
        let bytes = (bit_count as usize).div_ceil(8);
        if bytes > returned - BITMAP_HEADER_SIZE {
            if capacity < BITMAP_MAX_BUFFER {
                capacity = ((BITMAP_HEADER_SIZE + bytes) * 2).min(BITMAP_MAX_BUFFER);
                continue;
            }
            return Err(Error::Operation(
                "el mapa de clusters del volumen es demasiado grande".into(),
            ));
        }
        return Ok(VolumeBitmap {
            start_lcn: start_lcn as u64,
            bit_count: bit_count as u64,
            bits: buffer[BITMAP_HEADER_SIZE..BITMAP_HEADER_SIZE + bytes].to_vec(),
        });
    }
}

/// Allocates the first free run (up to `max_count` clusters) at or after the
/// cursor below `keep_lcn`.
fn allocate_free_chunk(
    bitmap: &mut VolumeBitmap,
    keep_lcn: u64,
    max_count: u64,
    cursor: &mut u64,
) -> Result<(u64, u64)> {
    let limit = keep_lcn.min(bitmap.start_lcn + bitmap.bit_count);
    let mut lcn = (*cursor).max(bitmap.start_lcn);
    while lcn < limit && bitmap.allocated(lcn) {
        lcn += 1;
    }
    if lcn >= limit {
        return Err(Error::Operation(format!(
            "no hay clusters libres suficientes por debajo del límite del volumen para reubicar {max_count} clusters"
        )));
    }
    let run_start = lcn;
    while lcn < limit && !bitmap.allocated(lcn) && lcn - run_start < max_count {
        lcn += 1;
    }
    let count = lcn - run_start;
    bitmap.set(run_start, count, true);
    *cursor = lcn;
    Ok((run_start, count))
}

fn query_extents(handle: HANDLE, path: &str) -> Result<Vec<(i64, i64, i64)>> {
    let mut extents = Vec::new();
    let mut start_vcn = 0i64;
    loop {
        let mut buffer = vec![0u8; RETRIEVAL_INITIAL_BUFFER];
        let input = STARTING_VCN_INPUT_BUFFER {
            StartingVcn: start_vcn,
        };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_GET_RETRIEVAL_POINTERS,
                &input as *const STARTING_VCN_INPUT_BUFFER as *const c_void,
                size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
                buffer.as_mut_ptr() as *mut c_void,
                buffer.len() as u32,
                &mut returned,
                null_mut(),
            )
        };
        let err = io::Error::last_os_error();
        if ok == 0 && err.raw_os_error() == Some(38) {
            // ERROR_HANDLE_EOF: empty files have no extents.
            return Ok(extents);
        }
        let returned = returned as usize;
        if returned < 16 {
            if ok == 0 {
                return Err(Error::Operation(format!(
                    "no se pudieron consultar los clusters de '{path}': {err}"
                )));
            }
            return Err(Error::Operation(format!(
                "respuesta corta al consultar clusters de '{path}'"
            )));
        }
        let count = u32::from_le_bytes(buffer[0..4].try_into().unwrap()) as usize;
        let max_count = (returned - 16) / 16;
        if count == 0 || count > max_count {
            if ok == 0 {
                return Err(Error::Operation(format!(
                    "no se pudieron consultar los clusters de '{path}': {err}"
                )));
            }
            if count == 0 {
                return Ok(extents);
            }
            return Err(Error::Operation(format!(
                "respuesta inconsistente al consultar clusters de '{path}'"
            )));
        }
        let mut current_vcn = start_vcn;
        for index in 0..count {
            let offset = 16 + index * 16;
            let next_vcn = i64::from_le_bytes(buffer[offset..offset + 8].try_into().unwrap());
            let lcn = i64::from_le_bytes(buffer[offset + 8..offset + 16].try_into().unwrap());
            extents.push((current_vcn, next_vcn, lcn));
            current_vcn = next_vcn;
        }
        if ok != 0 {
            return Ok(extents);
        }
        if err.raw_os_error() == Some(ERROR_MORE_DATA as i32) && current_vcn > start_vcn {
            start_vcn = current_vcn;
            continue;
        }
        return Err(Error::Operation(format!(
            "no se pudieron consultar los clusters de '{path}': {err}"
        )));
    }
}

fn collect_entries(directory: &str, out: &mut Vec<(String, bool)>) -> Result<()> {
    let pattern = format!("{}\\*", directory.trim_end_matches('\\'));
    let wide = to_wide(&pattern);
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let search = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if search == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(2) | Some(5)) {
            return Ok(());
        }
        return Err(Error::Operation(format!(
            "no se pudo enumerar '{directory}': {err}"
        )));
    }
    loop {
        let len = data
            .cFileName
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(data.cFileName.len());
        let name = String::from_utf16_lossy(&data.cFileName[..len]);
        if name != "." && name != ".." {
            let attributes = data.dwFileAttributes;
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                let is_dir = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
                let path = format!("{}\\{name}", directory.trim_end_matches('\\'));
                out.push((path.clone(), is_dir));
                if is_dir {
                    collect_entries(&path, out)?;
                }
            }
        }
        let has_next = unsafe { FindNextFileW(search, &mut data) };
        if has_next == 0 {
            break;
        }
    }
    unsafe {
        FindClose(search);
    }
    Ok(())
}

fn open_entry(path: &str, is_dir: bool, writable: bool) -> io::Result<HANDLE> {
    let _ = is_dir;
    let wide = to_wide(path);
    let access = if writable {
        GENERIC_READ | GENERIC_WRITE
    } else {
        GENERIC_READ
    };
    let mut last_error = None;
    for attempt in 0..3 {
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return Ok(handle);
        }
        let error = io::Error::last_os_error();
        let retryable = matches!(error.raw_os_error(), Some(5) | Some(32));
        last_error = Some(error);
        if !retryable || attempt == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("no se pudo abrir el archivo")))
}

struct ExtentMove<'a> {
    path: &'a str,
    vcn_start: i64,
    target_lcn: u64,
    count: u64,
    source_lcn: u64,
}

fn move_extent(
    volume: HANDLE,
    file: HANDLE,
    request: &ExtentMove<'_>,
    bitmap: &mut VolumeBitmap,
) -> Result<()> {
    let input = MOVE_FILE_DATA {
        FileHandle: file,
        StartingVcn: request.vcn_start,
        StartingLcn: request.target_lcn as i64,
        ClusterCount: u32::try_from(request.count).map_err(|_| {
            Error::Operation("demasiados clusters contiguos para reubicar".into())
        })?,
    };
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            volume,
            FSCTL_MOVE_FILE,
            &input as *const MOVE_FILE_DATA as *const c_void,
            size_of::<MOVE_FILE_DATA>() as u32,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        bitmap.set(request.target_lcn, request.count, false);
        return Err(Error::Operation(format!(
            "no se pudieron reubicar {} clusters de '{}' (LCN {}): {err}",
            request.count, request.path, request.source_lcn
        )));
    }
    bitmap.set(request.source_lcn, request.count, false);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn move_extents(
    volume: HANDLE,
    file: HANDLE,
    path: &str,
    keep_lcn: u64,
    bitmap: &mut VolumeBitmap,
    cursor: &mut u64,
    progress: &mut dyn FnMut(u64, u64),
    total_clusters: u64,
    moved_clusters: &mut u64,
) -> Result<()> {
    let extents = query_extents(file, path)?;
    for (vcn_start, vcn_end, lcn) in extents {
        if lcn < 0 || vcn_end <= vcn_start {
            continue;
        }
        let lcn = lcn as u64;
        let length = (vcn_end - vcn_start) as u64;
        let end = lcn
            .checked_add(length)
            .ok_or_else(|| Error::Operation("rango de clusters desbordado".into()))?;
        if end <= keep_lcn {
            continue;
        }
        let source_lcn = lcn.max(keep_lcn);
        let mut remaining = end - source_lcn;
        let mut source = source_lcn;
        let mut starting_vcn = vcn_start + (source_lcn - lcn) as i64;
        while remaining > 0 {
            let (target_lcn, count) =
                allocate_free_chunk(bitmap, keep_lcn, remaining, cursor)?;
            move_extent(
                volume,
                file,
                &ExtentMove {
                    path,
                    vcn_start: starting_vcn,
                    target_lcn,
                    count,
                    source_lcn: source,
                },
                bitmap,
            )?;
            *moved_clusters = moved_clusters.saturating_add(count);
            progress(*moved_clusters, total_clusters);
            remaining -= count;
            source += count;
            starting_vcn += count as i64;
        }
    }
    Ok(())
}

/// Relocates allocations at or above `keep_lcn_exclusive` to free clusters
/// below that limit using the Windows filesystem move-cluster control code.
/// Extents can be split across multiple free runs so a subsequent filesystem
/// shrink succeeds even when free space is fragmented.
pub fn relocate_volume_tail(volume_path: &str, keep_lcn_exclusive: u64) -> Result<()> {
    let mut progress = |_done: u64, _total: u64| {};
    relocate_volume_tail_with_progress(volume_path, keep_lcn_exclusive, &mut progress)
}

/// Like [`relocate_volume_tail`], reporting moved/total clusters.
pub fn relocate_volume_tail_with_progress(
    volume_path: &str,
    keep_lcn_exclusive: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    enable_backup_restore_privileges();
    let volume = open_volume_handle(volume_path)?;
    let result = (|| -> Result<()> {
        let mut bitmap = read_volume_bitmap(volume)?;
        let tail_allocated = bitmap.allocated_at_or_above(keep_lcn_exclusive);
        if tail_allocated == 0 {
            return Ok(());
        }
        let free_below = bitmap.free_below(keep_lcn_exclusive);
        if tail_allocated > free_below {
            return Err(Error::Operation(format!(
                "no hay suficiente espacio libre por debajo del nuevo límite del volumen para reubicar los datos de la cola: hay que mover {tail_allocated} clusters y solo hay {free_below} libres"
            )));
        }

        let mut entries = Vec::new();
        collect_entries(volume_path, &mut entries)?;
        // Move files first, then directories (whose contents stay addressable).
        entries.sort_by_key(|(_, is_dir)| *is_dir);

        progress(0, tail_allocated);
        let skipped = relocate_partial_entries(
            volume,
            entries,
            keep_lcn_exclusive,
            &mut bitmap,
            progress,
            tail_allocated,
        )?;

        let refreshed = read_volume_bitmap(volume)?;
        let remaining = refreshed.allocated_at_or_above(keep_lcn_exclusive);
        if remaining > 0 {
            let detail = if skipped.is_empty() {
                String::new()
            } else {
                format!(
                    "; no se pudieron procesar {} entradas (por ejemplo: {})",
                    skipped.len(),
                    skipped.iter().take(3).cloned().collect::<Vec<_>>().join("; ")
                )
            };
            return Err(Error::Operation(format!(
                "quedan {remaining} clusters asignados en la zona a recortar que no se pudieron reubicar{detail}"
            )));
        }
        Ok(())
    })();
    unsafe {
        CloseHandle(volume);
    }
    result
}

fn relocate_partial_entries(
    volume: HANDLE,
    entries: Vec<(String, bool)>,
    keep_lcn_exclusive: u64,
    bitmap: &mut VolumeBitmap,
    progress: &mut dyn FnMut(u64, u64),
    total_clusters: u64,
) -> Result<Vec<String>> {
    let mut cursor = bitmap.start_lcn;
    let mut moved_clusters = 0u64;
    let mut skipped = Vec::new();
    for (path, is_dir) in entries {
        let (mut file, mut writable) = match open_entry(&path, is_dir, true) {
            Ok(handle) => (handle, true),
            Err(_) => match open_entry(&path, is_dir, false) {
                Ok(handle) => (handle, false),
                Err(err) => {
                    skipped.push(format!("{path} ({err})"));
                    continue;
                }
            },
        };
        let extents = match query_extents(file, &path) {
            Ok(extents) => extents,
            Err(err) => {
                skipped.push(format!("{path} ({err})"));
                unsafe {
                    CloseHandle(file);
                }
                continue;
            }
        };
        let needs_move = extents.iter().any(|(vcn_start, vcn_end, lcn)| {
            *lcn >= 0
                && *vcn_end > *vcn_start
                && (*lcn as u64).saturating_add((*vcn_end - *vcn_start) as u64)
                    > keep_lcn_exclusive
        });
        let mut restore_readonly = None;
        if needs_move && !writable {
            unsafe {
                CloseHandle(file);
            }
            match open_entry(&path, is_dir, true) {
                Ok(handle) => {
                    file = handle;
                    writable = true;
                }
                Err(err) => {
                    let wide = to_wide(&path);
                    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
                    if attrs != INVALID_FILE_ATTRIBUTES
                        && attrs & FILE_ATTRIBUTE_READONLY != 0
                        && unsafe {
                            SetFileAttributesW(wide.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY)
                        } != 0
                    {
                        match open_entry(&path, is_dir, true) {
                            Ok(handle) => {
                                file = handle;
                                writable = true;
                                restore_readonly = Some(attrs);
                            }
                            Err(retry_err) => {
                                unsafe {
                                    SetFileAttributesW(wide.as_ptr(), attrs);
                                }
                                skipped.push(format!("{path} (sin acceso de escritura: {retry_err})"));
                                continue;
                            }
                        }
                    } else {
                        skipped.push(format!("{path} (sin acceso de escritura: {err})"));
                        continue;
                    }
                }
            }
        }
        if needs_move {
            let move_result = move_extents(
                volume,
                file,
                &path,
                keep_lcn_exclusive,
                bitmap,
                &mut cursor,
                progress,
                total_clusters,
                &mut moved_clusters,
            );
            if let Err(err) = move_result {
                skipped.push(format!("{path} ({err})"));
            }
        }
        let _ = writable;
        unsafe {
            CloseHandle(file);
        }
        if let Some(attrs) = restore_readonly {
            let wide = to_wide(&path);
            unsafe {
                SetFileAttributesW(wide.as_ptr(), attrs);
            }
        }
    }
    Ok(skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_bits_are_indexed_by_lcn() {
        let mut bitmap = VolumeBitmap {
            start_lcn: 0,
            bit_count: 16,
            bits: vec![0b0000_0011, 0],
        };
        assert!(bitmap.allocated(0));
        assert!(bitmap.allocated(1));
        assert!(!bitmap.allocated(2));
        bitmap.set(4, 3, true);
        assert!(bitmap.allocated(4));
        assert!(bitmap.allocated(6));
        assert!(!bitmap.allocated(7));
        bitmap.set(4, 3, false);
        assert!(!bitmap.allocated(4));
        assert_eq!(bitmap.allocated_at_or_above(4), 0);
        let mut cursor = 0;
        let (chunk_target, chunk_count) =
            allocate_free_chunk(&mut bitmap, 16, 2, &mut cursor).unwrap();
        assert_eq!((chunk_target, chunk_count), (2, 2));
        let (chunk_target2, chunk_count2) =
            allocate_free_chunk(&mut bitmap, 16, 2, &mut cursor).unwrap();
        assert_eq!((chunk_target2, chunk_count2), (4, 2));
        let (chunk_target3, chunk_count3) =
            allocate_free_chunk(&mut bitmap, 16, 2, &mut cursor).unwrap();
        assert_eq!((chunk_target3, chunk_count3), (6, 2));
    }

    #[test]
    fn free_below_counts_only_unallocated_bits_in_range() {
        let bitmap = VolumeBitmap {
            start_lcn: 0,
            bit_count: 16,
            bits: vec![0b0000_0011, 0b1000_0000],
        };
        assert_eq!(bitmap.free_below(4), 2);
        assert_eq!(bitmap.free_below(10), 8);
        assert_eq!(bitmap.free_below(16), 13);
    }

    #[test]
    fn free_chunk_allocator_respects_limit_and_cursor() {
        let mut bitmap = VolumeBitmap {
            start_lcn: 0,
            bit_count: 16,
            bits: vec![0; 2],
        };
        bitmap.set(2, 2, true);
        bitmap.set(6, 2, true);
        let mut cursor = 0;
        let (target, count) = allocate_free_chunk(&mut bitmap, 10, 3, &mut cursor).unwrap();
        assert_eq!((target, count), (0, 2));
        let (target, count) = allocate_free_chunk(&mut bitmap, 10, 3, &mut cursor).unwrap();
        assert_eq!((target, count), (4, 2));
        let (target, count) = allocate_free_chunk(&mut bitmap, 10, 3, &mut cursor).unwrap();
        assert_eq!((target, count), (8, 2));
        assert!(allocate_free_chunk(&mut bitmap, 10, 1, &mut cursor).is_err());
    }
}