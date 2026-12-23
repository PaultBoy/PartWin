use std::fs::File;
use std::io;
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr::{null, null_mut};

use serde::Deserialize;
use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use crate::block::BlockDevice;
use crate::error::{Error, Result};
use crate::physical::{PhysicalDiskDevice, to_wide, volumes_on_disk};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Deserialize)]
struct SnapshotJson {
    id: String,
    device: String,
    original: String,
}

/// A temporary VSS snapshot of a volume. Dropping it deletes the snapshot.
pub struct VssSnapshot {
    id: String,
    device: String,
    original: String,
    released: bool,
}

impl VssSnapshot {
    /// Creates a client-accessible VSS snapshot of `volume` (for example
    /// `C:\` or a volume GUID path) through WMI `Win32_ShadowCopy`.
    pub fn create(volume: &str) -> Result<Self> {
        let escaped = volume.replace('\'', "''");
        let script = format!(
            "$ErrorActionPreference='Stop'; $r = Invoke-CimMethod -ClassName Win32_ShadowCopy -MethodName Create -Arguments @{{ Volume='{escaped}'; Context='ClientAccessible' }}; if ($r.ReturnValue -ne 0) {{ throw \"Win32_ShadowCopy.Create falló con código $($r.ReturnValue)\" }}; $id = [string]$r.ShadowID; $s = Get-CimInstance Win32_ShadowCopy | Where-Object {{ $_.ID -eq $id }} | Select-Object -First 1; if (-not $s) {{ throw 'no se encontró la instantánea recién creada' }}; [pscustomobject]@{{ id=$s.ID; device=$s.DeviceObject; original=$s.VolumeName }} | ConvertTo-Json -Compress"
        );
        let output = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
            ])
            .arg(&script)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|err| {
                Error::Operation(format!("no se pudo ejecutar PowerShell para crear el snapshot VSS: {err}"))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Err(Error::Operation(format!(
                "no se pudo crear el snapshot VSS de '{volume}': {}{}",
                stderr,
                if stdout.is_empty() {
                    String::new()
                } else {
                    format!(" ({stdout})")
                }
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let json_line = stdout
            .lines()
            .rev()
            .find(|line| line.trim_start().starts_with('{'))
            .ok_or_else(|| {
                Error::Operation(format!(
                    "respuesta inesperada al crear el snapshot VSS: {}",
                    stdout.trim()
                ))
            })?;
        let info: SnapshotJson = serde_json::from_str(json_line.trim()).map_err(|err| {
            Error::Operation(format!("no se pudo interpretar la respuesta del snapshot VSS: {err}"))
        })?;
        Ok(Self {
            id: info.id,
            device: info.device,
            original: info.original,
            released: false,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn device_path(&self) -> &str {
        &self.device
    }

    pub fn original_volume(&self) -> &str {
        &self.original
    }

    fn delete_now(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let _ = Command::new("vssadmin")
            .args([
                "delete",
                "shadows",
                &format!("/shadow={}", self.id),
                "/quiet",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
}

impl Drop for VssSnapshot {
    fn drop(&mut self) {
        self.delete_now();
    }
}

fn open_device_file(path: &str) -> Result<File> {
    let wide = to_wide(path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::Operation(format!(
            "no se pudo abrir el dispositivo de snapshot {path}: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn read_file_at(file: &mut File, offset: u64, buf: &mut [u8]) -> Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let read = file
            .seek_read(&mut buf[done..], offset + done as u64)
            .map_err(|err| {
                Error::Operation(format!("error leyendo el snapshot VSS: {err}"))
            })?;
        if read == 0 {
            return Err(Error::Operation(
                "fin de archivo inesperado leyendo el snapshot VSS".into(),
            ));
        }
        done += read;
    }
    Ok(())
}

/// Block device combining the original disk (for partition table metadata
/// below `base_offset`) with a VSS snapshot (for the partition bytes at and
/// above `base_offset`).
pub struct HybridPartitionDevice<D: BlockDevice> {
    original: D,
    snapshot: File,
    sector_size: u32,
    base_offset: u64,
    partition_size: u64,
    original_size: u64,
}

impl<D: BlockDevice> HybridPartitionDevice<D> {
    pub fn new(
        original: D,
        snapshot: File,
        base_offset: u64,
        partition_size: u64,
    ) -> Result<Self> {
        let sector_size = original.sector_size();
        let original_size = original.size_bytes();
        if !base_offset.is_multiple_of(sector_size as u64)
            || !partition_size.is_multiple_of(sector_size as u64)
        {
            return Err(Error::Operation(
                "la geometría del snapshot VSS no está alineada al sector".into(),
            ));
        }
        Ok(Self {
            original,
            snapshot,
            sector_size,
            base_offset,
            partition_size,
            original_size,
        })
    }
}

impl<D: BlockDevice> BlockDevice for HybridPartitionDevice<D> {
    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn size_bytes(&self) -> u64 {
        self.original_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset
                .checked_add(done as u64)
                .ok_or_else(|| Error::Operation("lectura VSS desbordada".into()))?;
            if pos < self.base_offset {
                let len = (self.base_offset - pos).min((buf.len() - done) as u64) as usize;
                self.original
                    .read_at(pos, &mut buf[done..done + len])?;
                done += len;
            } else {
                let end = self
                    .base_offset
                    .checked_add(self.partition_size)
                    .ok_or_else(|| Error::Operation("rango de partición VSS desbordado".into()))?;
                if pos >= end {
                    return Err(Error::Operation("lectura fuera de la partición en snapshot VSS".into()));
                }
                let len = (end - pos).min((buf.len() - done) as u64) as usize;
                read_file_at(&mut self.snapshot, pos - self.base_offset, &mut buf[done..done + len])?;
                done += len;
            }
        }
        Ok(())
    }

    fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> Result<()> {
        Err(Error::Operation(
            "el dispositivo de snapshot VSS es de solo lectura".into(),
        ))
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Read access to a live physical partition using a VSS snapshot for its
/// data and the original disk for partition table metadata.
pub struct VssPartitionDevice {
    inner: HybridPartitionDevice<PhysicalDiskDevice>,
    _snapshot: VssSnapshot,
}

impl VssPartitionDevice {
    pub fn open(disk_index: u32, partition_offset: u64, partition_size: u64) -> Result<Self> {
        let volume_spec = volume_spec_for_offset(disk_index, partition_offset)?;
        let snapshot = VssSnapshot::create(&volume_spec)?;
        let file = open_device_file(snapshot.device_path())?;
        let original = PhysicalDiskDevice::open_read_only(disk_index)?;
        let inner = HybridPartitionDevice::new(original, file, partition_offset, partition_size)?;
        Ok(Self {
            inner,
            _snapshot: snapshot,
        })
    }
}

impl BlockDevice for VssPartitionDevice {
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }

    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<()> {
        self.inner.write_at(offset, buf)
    }

    fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }
}

fn volume_spec_for_offset(disk_index: u32, offset: u64) -> Result<String> {
    let volume = volumes_on_disk(disk_index)?
        .into_iter()
        .find(|volume| volume.starting_offset == offset as i64)
        .ok_or_else(|| {
            Error::Operation(format!(
                "no se encontró un volumen montado en el offset {offset} del disco {disk_index} para crear el snapshot VSS"
            ))
        })?;
    if let Some(letter) = crate::fs::volume::current_drive_letter(&volume.path)? {
        Ok(format!("{letter}:\\"))
    } else {
        Ok(volume.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::ImageDevice;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("partwin-vss-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!(
            "{name}-{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn hybrid_device_maps_table_to_disk_and_partition_to_snapshot() {
        let disk_path = temp_path("disk");
        let snapshot_path = temp_path("snapshot");
        let mut disk = ImageDevice::create(&disk_path, 4 * 1024 * 1024, 512).unwrap();
        let table_data = vec![0x11u8; 512];
        disk.write_at(0, &table_data).unwrap();
        disk.write_at(1024 * 1024 - 512, &table_data).unwrap();
        let mut snapshot_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&snapshot_path)
            .unwrap();
        let partition_data = vec![0x22u8; 1024 * 1024];
        snapshot_file.write_all(&partition_data).unwrap();
        snapshot_file.flush().unwrap();
        drop(snapshot_file);
        let snapshot = File::open(&snapshot_path).unwrap();
        let base = 1024 * 1024u64;
        let mut hybrid =
            HybridPartitionDevice::new(disk, snapshot, base, partition_data.len() as u64).unwrap();
        let mut sector = vec![0u8; 512];
        hybrid.read_at(0, &mut sector).unwrap();
        assert!(sector.iter().all(|&byte| byte == 0x11));
        hybrid.read_at(base + 4096, &mut sector).unwrap();
        assert!(sector.iter().all(|&byte| byte == 0x22));
        // Spanning the boundary reads from both sources.
        let mut spanning = vec![0u8; 1024];
        hybrid.read_at(base - 512, &mut spanning).unwrap();
        assert!(spanning[..512].iter().all(|&byte| byte == 0x11));
        assert!(spanning[512..].iter().all(|&byte| byte == 0x22));
        assert!(hybrid.write_at(0, &sector).is_err());
        assert!(hybrid.read_at(base + partition_data.len() as u64, &mut sector).is_err());
        let _ = std::fs::remove_file(&disk_path);
        let _ = std::fs::remove_file(&snapshot_path);
    }

    #[test]
    #[ignore = "requiere administrador y crea una instantánea VSS temporal en C:"]
    fn vss_live_snapshot_reads_system_volume_boot_sector() {
        let snapshot = VssSnapshot::create("C:\\").unwrap();
        assert!(snapshot.device_path().contains("HarddiskVolumeShadowCopy"));
        let mut file = open_device_file(snapshot.device_path()).unwrap();
        let mut boot = vec![0u8; 512];
        read_file_at(&mut file, 0, &mut boot).unwrap();
        assert_eq!(&boot[510..512], &[0x55, 0xAA]);
        assert_eq!(&boot[3..7], b"NTFS");
        let id = snapshot.id().to_string();
        assert!(!id.is_empty());
        drop(snapshot);
    }
}
