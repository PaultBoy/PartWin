# PartWin WinPE (P6)

Guía para ejecutar `partwin-agent` desde Windows PE y aplicar operaciones encoladas sobre el disco del sistema.

## Requisitos

- Windows ADK + complemento **Windows PE** para la versión de Windows (incluye `copype.cmd` y `MakeWinPEMedia.cmd`).
- `cargo build --release -p partwin-agent`.

## Construir la imagen WinPE

```powershell
cargo build --release -p partwin-agent
powershell -ExecutionPolicy Bypass -File scripts\winpe\build-winpe.ps1
```

El script:

1. Copia los archivos base de WinPE (`copype amd64`).
2. Copia `partwin-agent.exe` a `Windows\System32` y a la raíz del medio.
3. Genera `startnet.cmd`: ejecuta `wpeinit`, busca `ProgramData\PartWin\offline\queue.json` en las unidades disponibles, ejecuta el agente con log en `ProgramData\PartWin\offline\agent.log` y reinicia/shutdown según `-ShutdownCommand` (por defecto `wpeutil reboot`).
4. Genera la ISO `partwin-winpe.iso` (configurable con `-IsoPath`).

Para crear un USB arrancable se puede usar `MakeWinPEMedia /UFD <media> <letra>` con la carpeta `%TEMP%\PartWinWinPE\media` generada por el script.

### Prueba automatizada en Hyper-V

`scripts/winpe/test-vm.ps1` prepara un VHD objetivo y un VHD de cola FAT32, encola un formateo offline, arranca una VM Hyper-V Gen2 desde la ISO WinPE, espera a que `partwin-agent` termine y apague la VM, y verifica que la cola quede en `done` y la partición objetivo formateada como NTFS. Requiere consola elevada, Hyper-V y Windows ADK (`-BuildIso` para construir la ISO con `wpeutil shutdown`). En entornos sin Hyper-V/ADK falla con un mensaje explícito.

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

- La ISO/USB WinPE requiere el ADK instalado en la máquina que la construye; no se incluye una imagen WinPE precompilada en el repositorio.
- La verificación de arranque real en VM y la ejecución del agente en un WinPE real quedan como paso de laboratorio (requiere ADK y Hyper-V/QEMU).
- El backup/clonado en caliente con VSS cubre particiones/volúmenes; el disco completo del sistema se opera offline desde WinPE.
