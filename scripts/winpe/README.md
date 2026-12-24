# PartWin WinPE (P6)

Guía para ejecutar `partwin-agent` desde Windows PE y aplicar operaciones encoladas sobre el disco del sistema.

## Requisitos

- Windows ADK + complemento **Windows PE** para la versión de Windows (incluye `copype.cmd` y `MakeWinPEMedia.cmd`).
- `cargo build --release -p partwin-agent`. El repositorio configura CRT estática para `x86_64-pc-windows-msvc` en `.cargo/config.toml`, de modo que `partwin-agent.exe` no requiere `vcruntime140.dll` ni las API sets UCRT (ausentes en WinPE). `build-winpe.ps1` rechaza un agente con CRT dinámica. Restart Manager (`rstrtmgr.dll`, también ausente en WinPE) se carga dinámicamente solo si se usa `--close-handles`.

## Construir la imagen WinPE

```powershell
cargo build --release -p partwin-agent
powershell -ExecutionPolicy Bypass -File scripts\winpe\build-winpe.ps1
```

El script:

1. Copia los archivos base de WinPE (`copype amd64`).
2. Copia `partwin-agent.exe` y (si existe `-CliPath`, por defecto `target\release\partwin.exe`) `partwin.exe` a `Windows\System32` y a la raíz del medio.
3. Genera `startnet.cmd`: ejecuta `wpeinit`, busca `ProgramData\PartWin\offline\queue.json` en las unidades disponibles (con reintentos y `diskpart rescan` mientras WinPE termina de montar los volúmenes), ejecuta el agente con log en `ProgramData\PartWin\offline\agent.log` y salida de consola en `agent-console.log`, y reinicia/shutdown según `-ShutdownCommand` (por defecto `wpeutil reboot`).
4. Genera la ISO `partwin-winpe.iso` (configurable con `-IsoPath`) y copia `partwin-winpe.wim` y `partwin-boot.sdi` junto a la ISO para programar el arranque.

## Programar el próximo arranque en WinPE

```powershell
partwin boot-winpe --wim partwin-winpe.wim --sdi partwin-boot.sdi --yes
# opcional: elegir un volumen de staging sin BitLocker
partwin boot-winpe --wim partwin-winpe.wim --sdi partwin-boot.sdi --staging-dir D:\PartWin\WinPE --yes
# quitar la entrada y los archivos preparados
partwin boot-winpe --remove --yes
```

`boot-winpe` copia `boot.wim`/`boot.sdi` al staging (por defecto `%ProgramData%\PartWin\winpe`), crea la entrada BCD de arranque WIM por RAM disk (`{ramdiskoptions}` + osloader con `winload.efi` en UEFI o `winload.exe` en BIOS) y la programa como `bootsequence` de un solo uso; Windows sigue siendo la entrada por defecto. El staging debe estar en un volumen accesible por el administrador de arranque (si el volumen del sistema está cifrado con BitLocker, usá `--staging-dir` en un volumen sin cifrar). Validado en VM UEFI Gen2 y BIOS Gen1: el reinicio arranca WinPE, ejecuta el agente y vuelve a Windows al terminar; `--remove` limpia la entrada BCD y los archivos.

Para crear un USB arrancable se puede usar `MakeWinPEMedia /UFD <media> <letra>` con la carpeta `%TEMP%\PartWinWinPE\media` generada por el script.

### Prueba automatizada en Hyper-V

`scripts/winpe/test-vm.ps1` prepara un VHD objetivo y un VHD de cola FAT32, encola un formateo offline, arranca una VM Hyper-V Gen1 (BIOS) desde la ISO WinPE, espera a que `partwin-agent` termine y apague la VM, y verifica que la cola quede en `done` y la partición objetivo formateada como NTFS. Requiere consola elevada, Hyper-V y Windows ADK (`-BuildIso` para construir la ISO con `wpeutil shutdown`). En entornos sin Hyper-V/ADK falla con un mensaje explícito. Validado de punta a punta con Windows ADK + WinPE add-on y Hyper-V: `Cola completada`, `Volumen objetivo: NTFS etiqueta=WPE`, `RESULT=OK`. `-KeepArtifacts` conserva los VHDs para depuración.

## Programar operaciones desde Windows

En Windows (como administrador, para poder escribir en `C:\ProgramData` y identificar discos físicos):

```powershell
# Ejemplos; requieren --yes porque se ejecutan destructivamente en el próximo arranque
partwin offline add-format --disk 0 --partition 3 --fs ntfs --label Datos --yes
partwin offline add-resize --disk 0 --partition 3 --size 64G --yes
partwin offline add-edit --disk 0 --partition 3 --name Datos --yes
partwin offline add-clone-disk --disk 0 --to-disk 1 --preserve-ids --yes
partwin offline add-repair-boot --disk 1 --yes

partwin offline list
partwin offline list --json
```

La cola se guarda en `%ProgramData%\PartWin\offline\queue.json`. Cada operación guarda una referencia estable del disco (GUID GPT, firma MBR y tamaño; o índice + tamaño como fallback) y el agente la resuelve en WinPE, donde la numeración de discos puede cambiar. Las operaciones se ejecutan en orden; una falla detiene la cola (`failed`) y deja las siguientes `pending`. Las entradas `running` que dejó un corte se reintentan al volver a ejecutar el agente. `partwin offline reset --id N` rearma una operación fallida y `remove`/`clear` la quitan.

## Arrancar en WinPE y volver a Windows

1. Arrancar la máquina/VM desde la ISO/USB de WinPE.
2. `startnet.cmd` ejecuta `partwin-agent`, que procesa la cola y escribe progreso en `ProgramData\PartWin\offline\progress.json` y log en `agent.log`.
3. El agente reinicia al terminar (configurable al construir la ISO).
4. De vuelta en Windows, revisar `partwin offline list` para ver el resultado de cada operación.

## BitLocker antes de reiniciar a WinPE

Si el disco del sistema está cifrado con BitLocker, la protección del volumen del sistema debe suspenderse antes de reiniciar para que WinPE pueda operar sobre él:

```powershell
partwin bitlocker status --volume C:
partwin bitlocker suspend --volume C: --yes
```

`suspend` registra el volumen en `ProgramData\PartWin\offline\bitlocker-suspended.json` junto a la cola. Al terminar la cola, `partwin-agent` intenta reactivar la protección con `manage-bde -protectors -enable` y borra el registro si lo logra; si el entorno WinPE no tiene `manage-bde` o falla, deja el aviso en el log y el registro para reintentar manualmente desde Windows:

```powershell
partwin bitlocker resume --volume C: --yes
```

Para un volumen bloqueado, se puede desbloquear en WinPE con la contraseña numérica de recuperación (sin guardarla en la cola ni en logs):

```powershell
partwin bitlocker unlock --volume D: --recovery-password-stdin
# o con --recovery-password <clave>
partwin bitlocker lock --volume D: --force-dismount --yes
```

## Limitaciones actuales de esta entrega

- La ISO/USB WinPE requiere el ADK instalado en la máquina que la construye. La release publicada incluye `PartWin_<versión>_x64_WinPE.iso` ya compilada (autoarrancable, con `partwin-agent.exe` y `partwin.exe`); el script `build-winpe.ps1` sigue siendo necesario para generar WIM/SDI para `partwin boot-winpe` o reconstruir la imagen.
- `test-vm.ps1` usa una VM Gen1 (BIOS) porque el arranque UEFI Gen2 de la ISO WinPE no fue confiable en el entorno de prueba; el agente en sí es independiente del firmware.
- La prueba automatizada `test-vm.ps1` cubre la ejecución real del agente en WinPE y el formateo offline de un VHD. Además se validó aparte el arranque real de clones con `clone-disk --force-new-ids`, BCD borrado y regenerado con `partwin repair-boot`: BIOS Gen1 con VHD MBR y UEFI Gen2 con VHD GPT/ESP (imagen Windows 11 Recovery PE), un escritorio gráfico Mini Windows 10 (WinXShell) desde el clon GPT/UEFI reparado, y `partwin repair-boot` ejecutado dentro de WinPE con su propio `bcdboot`. También se validó un Windows 10 Enterprise Evaluation estándar (instalación offline + unattend con OOBE y auto-logon) clonado con IDs nuevos, BCD borrado y regenerado con `repair-boot --firmware uefi`, arrancando hasta el escritorio en VM Gen2. La programación automática del próximo arranque en WinPE (`partwin boot-winpe`) quedó validada en VM UEFI Gen2 y BIOS Gen1, incluyendo el retorno automático a Windows y la limpieza con `--remove`.
- El backup/clonado en caliente con VSS cubre particiones/volúmenes; para consistencia estricta del disco completo se recomienda el agente offline en WinPE (los snapshots VSS por volumen no son atómicos entre sí).
