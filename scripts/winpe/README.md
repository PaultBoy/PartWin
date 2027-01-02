# PartWin WinPE

Guía para usar PartWin desde Windows PE: interfaz gráfica autoarrancable para administrar particiones y `partwin-agent` para aplicar operaciones encoladas desde Windows.

## Requisitos

- Windows ADK + complemento **Windows PE** para la versión de Windows (incluye `copype.cmd` y `MakeWinPEMedia.cmd`).
- `cargo build --release -p partwin-agent -p partwin-cli -p partwin-winpe-ui`. El repositorio configura CRT estática para `x86_64-pc-windows-msvc` en `.cargo/config.toml`, de modo que los ejecutables no requieren `vcruntime140.dll` ni las API sets UCRT (ausentes en WinPE). `build-winpe.ps1` rechaza binarios con CRT dinámica. La interfaz gráfica es una aplicación Win32 nativa (GDI/user32), sin WebView2 ni .NET. Restart Manager (`rstrtmgr.dll`, también ausente en WinPE) se carga dinámicamente solo si se usa `--close-handles`.

## Construir la imagen WinPE

```powershell
cargo build --release -p partwin-agent -p partwin-cli -p partwin-winpe-ui
powershell -ExecutionPolicy Bypass -File scripts\winpe\build-winpe.ps1
```

El script:

1. Copia los archivos base de WinPE (`copype amd64`).
2. Copia `partwin-agent.exe`, `partwin.exe` y `partwin-winpe-ui.exe` a `Windows\System32` y a la raíz del medio (las rutas se pueden cambiar con `-AgentPath`, `-CliPath` y `-UiPath`; si falta la UI se emite una advertencia y la ISO arranca sin interfaz gráfica).
3. Genera `startnet.cmd`: ejecuta `wpeinit` y busca `ProgramData\PartWin\offline\queue.json` en las unidades disponibles (con reintentos y `diskpart rescan` mientras WinPE termina de montar los volúmenes).
   - Si encuentra una cola offline, ejecuta `partwin-agent.exe` como antes (modo desatendido) y reinicia/apaga al terminar.
   - Si no hay cola offline, inicia automáticamente `partwin-winpe-ui.exe` (interfaz gráfica). Al cerrarla o reiniciar desde la UI, `startnet.cmd` reinicia/apaga según `-ShutdownCommand` (por defecto `wpeutil reboot`).
4. Genera la ISO `partwin-winpe.iso` (configurable con `-IsoPath`) y copia `partwin-winpe.wim` y `partwin-boot.sdi` junto a la ISO para programar el arranque.

## Interfaz gráfica en WinPE

La ISO incluye `partwin-winpe-ui.exe`, una interfaz Win32 nativa con el mismo diseño de barras por disco que la aplicación de escritorio:

- Muestra cada disco físico como una barra proporcional con particiones, espacio libre, colores por tipo y particiones MBR extendidas/lógicas.
- Detecta el idioma de Windows PE y muestra la interfaz en español o inglés.
- Hacé clic en una partición para seleccionarla y ver sus datos; **arrastrala** para moverla visualmente (ajuste a 1 MiB, respetando espacio libre y límites del disco; los movimientos se agregan en orden a la cola y pueden ocupar espacio libre liberado por movimientos anteriores) o usá las acciones del panel: **Clonar**, **Backup**, **Editar** (nombre/tipo/atributos GPT; tipo/activa/oculta MBR), **Redimensionar**, **Mover** (numérico), **Letra**, **Etiqueta**, **Formatear** y **Eliminar**.
- Acciones por disco: **Crear partición** (tamaño, nombre GPT, tipo GPT, tipo/lógica MBR y alineación), **Formatear GPT/MBR**, **Convertir a MBR/GPT**, **Clonar disco** (con opciones de conservar/forzar identificadores, validación en discos de arranque, redimensionado de particiones de datos, porcentajes por partición y ajuste automático de sistemas de archivos cuando está soportado; la validación bloquea con un aviso claro los casos no seguros), **Backup disco** y **Reparar BCD** (partición de Windows y directorio opcionales, firmware automático/UEFI/BIOS/todos).
- Cabecera: **Restaurar backup** (inspecciona el `.pwb`, elige disco y partición destino), **Diagnóstico** (exporta el informe JSON), **Actualizar** (F5) y **Reiniciar**; el subtítulo muestra la versión.
- Copias y restauración con selector de archivo nativo (botón `...`), compresión opcional y confirmaciones; el clonado de partición permite destino nuevo o existente.
- Los cambios de tabla (**Crear partición**, **Eliminar**, **Editar** y **Mover**) se agregan a una cola visible con botón **Quitar** por operación, **Descartar cola** y **Aplicar cambios**. Los movimientos se agregan al final de la cola (no reemplazan al anterior) y pueden encadenarse para ocupar espacio liberado por movimientos previos. Al aplicar, se ejecutan como un **plan transaccional** con `apply_physical_plan` (journal + undo de datos sobrescritos por movimientos): si una operación falla o se cancela, se revierte toda la tabla del disco y los datos movidos, igual que en la app de escritorio. La barra de progreso y **Cancelar** reflejan la operación en curso; el redimensionado informa progreso durante la reubicación de datos.
- El resto de acciones (**Redimensionar**, **Formatear FS**, **Etiqueta**, **Letra**, **Formatear GPT/MBR**, **Convertir**, **Clonar**, **Clonar disco**, **Backup**, **Restaurar backup** y **Reparar BCD**) se ejecutan de forma inmediata con confirmación cuando corresponde, fuera de la transacción, igual que en la app de escritorio.
- La cola de plan de la sesión se guarda en `X:\PartWin\offline\queue.json` (los IDs se agrupan por disco para mantener una transacción por disco; si hay operaciones en varios discos se aplican en orden, cada disco como una transacción) y el log de operaciones en `gui.log`.
- **Actualizar** vuelve a leer los discos (F5) y **Reiniciar** reinicia el equipo con confirmación. Al cerrar la ventana con cambios pendientes se pide confirmación.

La interfaz cubre las funciones de gestión de discos físicos de la aplicación de escritorio (crear/eliminar/redimensionar/mover/editar/formatear/convertir/clonar/backup/restore/etiqueta/letra, plan transaccional con rollback, cola y diagnóstico) y suma la reparación de BCD/arranque con `bcdboot`. Las imágenes de archivo siguen siendo exclusivas de la app de escritorio. Si preferís el flujo desatendido, encolá las operaciones con `partwin offline add-...` antes de arrancar: la presencia de `queue.json` hace que WinPE ejecute el agente automáticamente sin abrir la GUI.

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

- **Sin cola offline**: `startnet.cmd` inicia `partwin-winpe-ui.exe`; administrá las particiones desde la interfaz gráfica, aplicá los cambios y reiniciá desde la UI o cerrá la ventana para que WinPE reinicie.
- **Con cola offline** (`partwin offline add-...` desde Windows): `startnet.cmd` ejecuta `partwin-agent`, que procesa la cola y escribe progreso en `ProgramData\PartWin\offline\progress.json` y log en `agent.log`, sin abrir la interfaz gráfica.
- El agente o la interfaz reinician al terminar (configurable al construir la ISO con `-ShutdownCommand`).
- De vuelta en Windows, revisar `partwin offline list` para ver el resultado de cada operación encolada.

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

- La ISO/USB WinPE requiere el ADK instalado en la máquina que la construye. La release publicada incluye `PartWin_<versión>_x64_WinPE.iso` ya compilada (autoarrancable, con `partwin-winpe-ui.exe`, `partwin-agent.exe` y `partwin.exe`); el script `build-winpe.ps1` sigue siendo necesario para generar WIM/SDI para `partwin boot-winpe` o reconstruir la imagen.
- La GUI WinPE es Win32 nativa y no requiere WebView2; cubre las operaciones de discos físicos de la app de escritorio y la reparación de BCD/arranque, pero no abre imágenes de disco (función de la app de escritorio). El rollback transaccional aplica al plan de tabla encolado (crear/eliminar/editar/mover), igual que en escritorio; las acciones inmediatas (formato, clonado, backup/restore, etc.) no forman parte de esa transacción. Si hay `ProgramData\PartWin\offline\queue.json` en alguna unidad, WinPE ejecuta el agente desatendido en lugar de abrir la GUI.
- `test-vm.ps1` usa una VM Gen1 (BIOS) porque el arranque UEFI Gen2 de la ISO WinPE no fue confiable en el entorno de prueba; el agente y la GUI son independientes del firmware. La ruta con cola offline se validó de punta a punta con la ISO que incluye la GUI; además se verificó en Hyper-V que, sin cola offline, la ISO autoarranca la interfaz gráfica y permanece en ejecución en lugar de apagar la VM.
- La prueba automatizada `test-vm.ps1` cubre la ejecución real del agente en WinPE y el formateo offline de un VHD. Además se validó aparte el arranque real de clones con `clone-disk --force-new-ids`, BCD borrado y regenerado con `partwin repair-boot`: BIOS Gen1 con VHD MBR y UEFI Gen2 con VHD GPT/ESP (imagen Windows 11 Recovery PE), un escritorio gráfico Mini Windows 10 (WinXShell) desde el clon GPT/UEFI reparado, y `partwin repair-boot` ejecutado dentro de WinPE con su propio `bcdboot`. También se validó un Windows 10 Enterprise Evaluation estándar (instalación offline + unattend con OOBE y auto-logon) clonado con IDs nuevos, BCD borrado y regenerado con `repair-boot --firmware uefi`, arrancando hasta el escritorio en VM Gen2. La programación automática del próximo arranque en WinPE (`partwin boot-winpe`) quedó validada en VM UEFI Gen2 y BIOS Gen1, incluyendo el retorno automático a Windows y la limpieza con `--remove`.
- El backup/clonado en caliente con VSS cubre particiones/volúmenes; para consistencia estricta del disco completo se recomienda el agente offline en WinPE (los snapshots VSS por volumen no son atómicos entre sí).
