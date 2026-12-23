use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_MORE_DATA, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FindClose, FindFirstFileW, FindNextFileW, OPEN_EXISTING,
    WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_GET_RETRIEVAL_POINTERS, FSCTL_GET_VOLUME_BITMAP, FSCTL_MOVE_FILE, MOVE_FILE_DATA,
    STARTING_LCN_INPUT_BUFFER, STARTING_VCN_INPUT_BUFFER,
};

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

fn allocate_contiguous_run(
    bitmap: &mut VolumeBitmap,
    keep_lcn: u64,
    count: u64,
) -> Result<u64> {
    let limit = keep_lcn.min(bitmap.start_lcn + bitmap.bit_count);
    let mut lcn = bitmap.start_lcn;
    let mut best_run = 0u64;
    while lcn < limit {
        while lcn < limit && bitmap.allocated(lcn) {
            lcn += 1;
        }
        let run_start = lcn;
        while lcn < limit && !bitmap.allocated(lcn) {
            lcn += 1;
        }
        best_run = best_run.max(lcn - run_start);
        if lcn - run_start >= count {
            bitmap.set(run_start, count, true);
            return Ok(run_start);
        }
    }
    Err(Error::Operation(format!(
        "no hay {count} clusters libres contiguos por debajo del límite del volumen para reubicar datos (mayor hueco libre: {best_run})"
    )))
}

/// Allocates the first free run (up to `max_count` clusters) at or after the
/// cursor below `keep_lcn`. Used for partial extent moves on FAT/exFAT.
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
    let wide = to_wide(path);
    let access = if writable {
        GENERIC_READ | GENERIC_WRITE
    } else {
        GENERIC_READ
    };
    let flags = if is_dir { FILE_FLAG_BACKUP_SEMANTICS } else { 0 };
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(handle)
    }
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

fn move_extents(
    volume: HANDLE,
    file: HANDLE,
    path: &str,
    keep_lcn: u64,
    bitmap: &mut VolumeBitmap,
    allow_partial: bool,
    cursor: &mut u64,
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
        if !allow_partial {
            // NTFS requires moving the whole extent so its allocation
            // structures stay consistent for a later shrink.
            let target_lcn =
                allocate_contiguous_run(bitmap, keep_lcn, length).map_err(|err| {
                    Error::Operation(format!(
                        "no se pudo reubicar el extent de '{path}' (LCN {lcn}): {err}"
                    ))
                })?;
            move_extent(
                volume,
                file,
                &ExtentMove {
                    path,
                    vcn_start,
                    target_lcn,
                    count: length,
                    source_lcn: lcn,
                },
                bitmap,
            )?;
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
            remaining -= count;
            source += count;
            starting_vcn += count as i64;
        }
    }
    Ok(())
}

/// Relocates allocations at or above `keep_lcn_exclusive` to free clusters
/// below that limit using the Windows filesystem move-cluster control code.
/// This lets a subsequent filesystem shrink succeed when files or directories
/// occupy clusters near the end of the volume.
///
/// NTFS requires moving complete extents (`allow_partial = false`) and
/// consolidates fragmented free space by relocating whole extents of other
/// files when no single free run is large enough. exFAT accepts partial extent
/// moves into multiple free runs (`allow_partial = true`).
pub fn relocate_volume_tail(
    volume_path: &str,
    keep_lcn_exclusive: u64,
    allow_partial: bool,
) -> Result<()> {
    let volume = open_volume_handle(volume_path)?;
    let result = (|| -> Result<()> {
        let mut bitmap = read_volume_bitmap(volume)?;
        if bitmap.allocated_at_or_above(keep_lcn_exclusive) == 0 {
            return Ok(());
        }

        let mut entries = Vec::new();
        collect_entries(volume_path, &mut entries)?;
        // Move files first, then directories (whose contents stay addressable).
        entries.sort_by_key(|(_, is_dir)| *is_dir);

        let relocated = if allow_partial {
            relocate_partial_entries(volume, entries, keep_lcn_exclusive, &mut bitmap)?
        } else {
            relocate_whole_extents(volume, entries, keep_lcn_exclusive, &mut bitmap)?
        };

        let refreshed = read_volume_bitmap(volume)?;
        let remaining = refreshed.allocated_at_or_above(keep_lcn_exclusive);
        if remaining > 0 {
            let detail = if relocated.skipped.is_empty() {
                String::new()
            } else {
                format!(
                    "; no se pudieron procesar {} entradas (por ejemplo: {})",
                    relocated.skipped.len(),
                    relocated
                        .skipped
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ")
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

struct RelocationOutcome {
    skipped: Vec<String>,
}

fn relocate_partial_entries(
    volume: HANDLE,
    entries: Vec<(String, bool)>,
    keep_lcn_exclusive: u64,
    bitmap: &mut VolumeBitmap,
) -> Result<RelocationOutcome> {
    let mut cursor = bitmap.start_lcn;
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
                    skipped.push(format!("{path} (sin acceso de escritura: {err})"));
                    continue;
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
                true,
                &mut cursor,
            );
            if let Err(err) = move_result {
                skipped.push(format!("{path} ({err})"));
            }
        }
        let _ = writable;
        unsafe {
            CloseHandle(file);
        }
    }
    Ok(RelocationOutcome { skipped })
}

#[derive(Debug, Clone)]
struct FreeRuns {
    runs: Vec<(u64, u64)>,
}

impl FreeRuns {
    fn from_bitmap(bitmap: &VolumeBitmap, keep_lcn: u64) -> Self {
        let limit = keep_lcn.min(bitmap.start_lcn.saturating_add(bitmap.bit_count));
        let mut lcn = bitmap.start_lcn;
        let mut runs = Vec::new();
        while lcn < limit {
            while lcn < limit && bitmap.allocated(lcn) {
                lcn += 1;
            }
            let start = lcn;
            while lcn < limit && !bitmap.allocated(lcn) {
                lcn += 1;
            }
            if lcn > start {
                runs.push((start, lcn - start));
            }
        }
        Self { runs }
    }

    fn allocate_prefix(&mut self, index: usize, count: u64) -> u64 {
        let (start, len) = self.runs[index];
        if count >= len {
            self.runs.remove(index);
        } else {
            self.runs[index] = (start + count, len - count);
        }
        start
    }

    fn free_range(&mut self, start: u64, length: u64, keep_lcn: u64) {
        let end = start.saturating_add(length).min(keep_lcn);
        if start >= end {
            return;
        }
        let mut new_start = start;
        let mut new_end = end;
        let index = self
            .runs
            .partition_point(|&(run_start, run_len)| run_start.saturating_add(run_len) < new_start);
        while index < self.runs.len() && self.runs[index].0 <= new_end {
            let (run_start, run_len) = self.runs[index];
            new_start = new_start.min(run_start);
            new_end = new_end.max(run_start.saturating_add(run_len));
            self.runs.remove(index);
        }
        self.runs.insert(index, (new_start, new_end - new_start));
    }
}

#[derive(Debug, Clone)]
struct FileExtent {
    path: String,
    is_dir: bool,
    vcn_start: i64,
    lcn: u64,
    length: u64,
    movable: bool,
}

fn find_destination_run(
    runs: &[(u64, u64)],
    need: u64,
    skip_index: usize,
    is_right_adjacent: bool,
    source_lcn: u64,
) -> Option<usize> {
    for (index, &(start, len)) in runs.iter().enumerate() {
        if index == skip_index || len < need {
            continue;
        }
        if is_right_adjacent {
            if start >= source_lcn {
                continue;
            }
        } else if start <= source_lcn {
            continue;
        }
        return Some(index);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn consolidate_free_space_once(
    volume: HANDLE,
    keep_lcn: u64,
    bitmap: &mut VolumeBitmap,
    runs: &mut FreeRuns,
    below_extents: &mut [FileExtent],
    skipped: &mut Vec<String>,
) -> Result<bool> {
    let mut order: Vec<usize> = (0..runs.runs.len()).collect();
    order.sort_by_key(|&index| std::cmp::Reverse(runs.runs[index].1));
    below_extents.sort_unstable_by_key(|extent| extent.lcn);

    for &run_index in &order {
        if run_index >= runs.runs.len() {
            continue;
        }
        let (start, len) = runs.runs[run_index];
        let end = start.saturating_add(len);
        let mut candidates = Vec::new();
        if let Some(index) = below_extents
            .iter()
            .position(|extent| extent.movable && extent.lcn.saturating_add(extent.length) == start)
        {
            candidates.push((index, false));
        }
        if let Some(index) = below_extents
            .iter()
            .position(|extent| extent.movable && extent.lcn == end)
        {
            candidates.push((index, true));
        }

        for (extent_index, is_right_adjacent) in candidates {
            if extent_index >= below_extents.len() || !below_extents[extent_index].movable {
                continue;
            }
            let path = below_extents[extent_index].path.clone();
            let is_dir = below_extents[extent_index].is_dir;
            let vcn_start = below_extents[extent_index].vcn_start;
            let source_lcn = below_extents[extent_index].lcn;
            let length = below_extents[extent_index].length;
            let Some(destination_index) = find_destination_run(
                &runs.runs,
                length,
                run_index,
                is_right_adjacent,
                source_lcn,
            ) else {
                continue;
            };
            let file = match open_entry(&path, is_dir, true) {
                Ok(handle) => handle,
                Err(err) => {
                    below_extents[extent_index].movable = false;
                    skipped.push(format!("{path} (sin acceso de escritura: {err})"));
                    continue;
                }
            };
            let destination = runs.runs[destination_index].0;
            let allocated = runs.allocate_prefix(destination_index, length);
            debug_assert_eq!(allocated, destination);
            bitmap.set(destination, length, true);
            let request = ExtentMove {
                path: &path,
                vcn_start,
                target_lcn: destination,
                count: length,
                source_lcn,
            };
            let move_result = move_extent(volume, file, &request, bitmap);
            unsafe {
                CloseHandle(file);
            }
            match move_result {
                Ok(()) => {
                    runs.free_range(source_lcn, length, keep_lcn);
                    below_extents[extent_index].movable = false;
                    return Ok(true);
                }
                Err(err) => {
                    runs.free_range(destination, length, keep_lcn);
                    below_extents[extent_index].movable = false;
                    skipped.push(format!("{path} ({err})"));
                    continue;
                }
            }
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn allocate_contiguous_with_compaction(
    volume: HANDLE,
    keep_lcn: u64,
    need: u64,
    bitmap: &mut VolumeBitmap,
    runs: &mut FreeRuns,
    below_extents: &mut [FileExtent],
    skipped: &mut Vec<String>,
) -> Result<u64> {
    let mut moves = 0usize;
    loop {
        if let Some(index) = runs.runs.iter().position(|&(_, len)| len >= need) {
            let start = runs.allocate_prefix(index, need);
            bitmap.set(start, need, true);
            return Ok(start);
        }
        let largest = runs.runs.iter().map(|&(_, len)| len).max().unwrap_or(0);
        if !consolidate_free_space_once(volume, keep_lcn, bitmap, runs, below_extents, skipped)? {
            return Err(Error::Operation(format!(
                "no hay {need} clusters libres contiguos por debajo del límite del volumen para reubicar datos (mayor hueco libre: {largest})"
            )));
        }
        moves += 1;
        if moves > 100_000 {
            return Err(Error::Operation(
                "demasiados movimientos para consolidar el espacio libre del volumen".into(),
            ));
        }
    }
}

fn relocate_whole_extents(
    volume: HANDLE,
    entries: Vec<(String, bool)>,
    keep_lcn_exclusive: u64,
    bitmap: &mut VolumeBitmap,
) -> Result<RelocationOutcome> {
    let mut tail_extents = Vec::new();
    let mut below_extents = Vec::new();
    let mut skipped = Vec::new();
    for (path, is_dir) in entries {
        let file = match open_entry(&path, is_dir, true) {
            Ok(handle) => handle,
            Err(_) => match open_entry(&path, is_dir, false) {
                Ok(handle) => handle,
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
        unsafe {
            CloseHandle(file);
        }
        for (vcn_start, vcn_end, lcn) in extents {
            if lcn < 0 || vcn_end <= vcn_start {
                continue;
            }
            let lcn = lcn as u64;
            let length = (vcn_end - vcn_start) as u64;
            let end = lcn
                .checked_add(length)
                .ok_or_else(|| Error::Operation("rango de clusters desbordado".into()))?;
            let extent = FileExtent {
                path: path.clone(),
                is_dir,
                vcn_start,
                lcn,
                length,
                movable: true,
            };
            if end <= keep_lcn_exclusive {
                below_extents.push(extent);
            } else {
                tail_extents.push(extent);
            }
        }
    }

    below_extents.sort_unstable_by_key(|extent| extent.lcn);
    let mut runs = FreeRuns::from_bitmap(bitmap, keep_lcn_exclusive);
    tail_extents.sort_by(|left, right| {
        right
            .length
            .cmp(&left.length)
            .then(left.lcn.cmp(&right.lcn))
    });

    for extent in tail_extents {
        let target = allocate_contiguous_with_compaction(
            volume,
            keep_lcn_exclusive,
            extent.length,
            bitmap,
            &mut runs,
            &mut below_extents,
            &mut skipped,
        )
        .map_err(|err| {
            Error::Operation(format!(
                "no se pudo reubicar el extent de '{}' (LCN {}): {err}",
                extent.path, extent.lcn
            ))
        })?;
        let file = match open_entry(&extent.path, extent.is_dir, true) {
            Ok(handle) => handle,
            Err(err) => {
                bitmap.set(target, extent.length, false);
                runs.free_range(target, extent.length, keep_lcn_exclusive);
                skipped.push(format!(
                    "{} (sin acceso de escritura: {err})",
                    extent.path
                ));
                continue;
            }
        };
        let request = ExtentMove {
            path: &extent.path,
            vcn_start: extent.vcn_start,
            target_lcn: target,
            count: extent.length,
            source_lcn: extent.lcn,
        };
        let move_result = move_extent(volume, file, &request, bitmap);
        unsafe {
            CloseHandle(file);
        }
        match move_result {
            Ok(()) => runs.free_range(extent.lcn, extent.length, keep_lcn_exclusive),
            Err(err) => {
                runs.free_range(target, extent.length, keep_lcn_exclusive);
                skipped.push(format!("{} ({err})", extent.path));
            }
        }
    }

    Ok(RelocationOutcome { skipped })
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
        let target = allocate_contiguous_run(&mut bitmap, 16, 3).unwrap();
        assert_eq!(target, 2);
        assert!(bitmap.allocated(2));
        assert!(bitmap.allocated(4));
        assert!(!bitmap.allocated(5));
        let target2 = allocate_contiguous_run(&mut bitmap, 16, 3).unwrap();
        assert_eq!(target2, 5);
        let target3 = allocate_contiguous_run(&mut bitmap, 16, 5).unwrap();
        assert_eq!(target3, 8);
        assert!(allocate_contiguous_run(&mut bitmap, 16, 4).is_err());
        let mut cursor = 0;
        let (chunk_target, chunk_count) = allocate_free_chunk(&mut bitmap, 16, 2, &mut cursor).unwrap();
        assert_eq!(chunk_target, 13);
        assert_eq!(chunk_count, 2);
    }

    #[test]
    fn free_runs_merge_and_allocate_prefixes() {
        let mut bitmap = VolumeBitmap {
            start_lcn: 0,
            bit_count: 32,
            bits: vec![0; 4],
        };
        bitmap.set(4, 4, true);
        bitmap.set(12, 4, true);
        bitmap.set(20, 4, true);
        let mut runs = FreeRuns::from_bitmap(&bitmap, 28);
        assert_eq!(runs.runs, vec![(0, 4), (8, 4), (16, 4), (24, 4)]);
        let start = runs.allocate_prefix(1, 2);
        assert_eq!(start, 8);
        assert_eq!(runs.runs, vec![(0, 4), (10, 2), (16, 4), (24, 4)]);
        runs.free_range(4, 8, 28);
        assert_eq!(runs.runs, vec![(0, 12), (16, 4), (24, 4)]);
        runs.free_range(18, 6, 28);
        assert_eq!(runs.runs, vec![(0, 12), (16, 12)]);
    }

    #[test]
    fn destination_run_respects_direction_and_skips_target() {
        let runs = vec![(0, 4), (8, 4), (16, 4), (24, 4)];
        assert_eq!(find_destination_run(&runs, 4, 3, true, 30), Some(0));
        assert_eq!(find_destination_run(&runs, 4, 0, false, 2), Some(1));
        assert_eq!(find_destination_run(&runs, 5, 0, true, 30), None);
        assert_eq!(find_destination_run(&runs, 4, 0, true, 0), None);
    }
}
