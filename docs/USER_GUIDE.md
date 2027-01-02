# Guía de usuario de PartWin

Versión 0.3.0. PartWin es un gestor de particiones para Windows escrito en Rust, con interfaz de escritorio (Tauri + React), interfaz gráfica nativa para WinPE (`partwin-winpe-ui`), CLI (`partwin`) y un agente offline para WinPE (`partwin-agent`).

## 1. Requisitos y advertencias de seguridad

- Windows 10/11 x64 (probado en Windows 10/11 con edición de 64 bits).
- Para operar sobre **discos físicos** (no imágenes), formatear, cambiar letras, etiquetas montadas, BCD o BitLocker se requiere una terminal o proceso **elevado (administrador)**.
- Las **imágenes de disco** se pueden inspeccionar y operar como archivo sin elevar privilegios.
- El instalador NSIS unificado incluye la aplicación de escritorio y muestra su interfaz en español o inglés según el idioma de Windows; la aplicación detecta automáticamente el idioma del sistema operativo al iniciar. La CLI y el agente se distribuyen como archivos portables `.zip`.
- Para el flujo de WinPE se requiere Windows ADK + WinPE add-on y ejecutar `scripts/winpe/build-winpe.ps1` para generar la ISO (con la interfaz gráfica WinPE incluida), `partwin-winpe.wim` y `partwin-boot.sdi`. La GUI WinPE es Win32 nativa y no requiere WebView2 ni .NET.

> **Advertencia:** las operaciones destructivas (formatear, eliminar, redimensionar, mover, clonar sobre destino, restaurar backups) requieren `--yes` en la CLI o confirmación explícita en la UI. PartWin journaliza las escrituras, pero **hacé un backup verificable antes de cualquier operación arriesgada** y probá primero sobre una imagen o VHD. Verificá dos veces el número de disco: operar sobre el disco equivocado puede destruir datos.

- No interrumpas el equipo durante una operación de escritura o copia; si se corta, PartWin intenta recuperar journals y planes pendientes al iniciar o con `partwin recover`.
- Si `C:` está cifrado con BitLocker, guardá la contraseña numérica de recuperación en un lugar seguro antes de suspender la protección.
- El agente offline/WinPE es la vía recomendada para operaciones sobre particiones del disco del sistema y para consistencia estricta de disco completo.

## 2. Instalación

### Instaladores de escritorio

Desde `release-artifacts/v0.3.0/`:

- `PartWin_0.3.0_x64-setup.exe` (instalador NSIS unificado, español/inglés automático)
- `PartWin_0.3.0_x64_WinPE.iso`: imagen WinPE autoarrancable con `partwin-winpe-ui.exe` (interfaz gráfica nativa), `partwin-agent.exe` y `partwin.exe`. Al arrancar ejecuta `wpeinit`: si no existe `ProgramData\PartWin\offline\queue.json` en ninguna unidad, inicia automáticamente la interfaz gráfica; si existe una cola offline, ejecuta el agente en modo desatendido, procesa la cola y reinicia. Se puede grabar en USB/ISO o usar como medio de arranque en una VM.

El instalador se genera sin firma Authenticode salvo que el build de release se ejecute con un certificado (ver `docs/RELEASE.md`). Verificá los artefactos contra `SHA256SUMS.txt`.

### Portables

- `partwin-cli-0.3.0-win-x64.zip`: `partwin.exe`, README, licencia y changelog.
- `partwin-agent-0.3.0-win-x64.zip`: `partwin-agent.exe` y documentación.
- `partwin-winpe-scripts-0.3.0.zip`: scripts `build-winpe.ps1`, `test-vm.ps1` y README de WinPE.

### Desde el código fuente

```powershell
cargo build --release -p partwin-cli -p partwin-agent
cd apps/desktop
npm ci
npm run tauri build
```

## 3. Interfaz de escritorio

La ventana principal muestra los discos físicos y las imágenes abiertas como una barra proporcional de particiones por disco, y se traduce automáticamente al idioma del sistema operativo (español o inglés).

- **Barra de particiones**: cada disco se dibuja como una barra horizontal con sus particiones en la posición y el tamaño proporcionales al disco, incluyendo el espacio libre. Hacé clic en una partición para seleccionarla y ver sus datos y acciones (clonar, backup, editar, redimensionar, mover, letra, etiqueta, formatear o eliminar).
- **Mover visualmente**: arrastrá una partición dentro de la barra para desplazarla; el movimiento se ajusta a 1 MiB y se limita al espacio libre disponible sin solaparse con otras particiones. Al soltar, el movimiento se agrega al final de la cola del disco (sin reemplazar movimientos anteriores) y la barra muestra la posición propuesta hasta aplicar los cambios; un movimiento posterior puede ocupar el espacio libre liberado por un movimiento anterior. También podés usar las flechas izquierda/derecha con una partición enfocada o el botón **Mover** con desplazamiento numérico.

- **Abrir imagen...**: abre una imagen de disco para inspeccionar y operar su tabla sin administrador.
- **Restaurar backup...**: restaura un archivo `.pwb` sobre un disco/imagen o una partición.
- **Diagnóstico...**: exporta un informe JSON de soporte (versión, entorno, discos, cola offline, BitLocker, journals, herramientas y logs recientes).
- **Actualizar**: refresca discos y recupera journals pendientes, mostrando un aviso si hubo recuperaciones.
- **Cola de operaciones**: las acciones de tabla (crear, eliminar, redimensionar, mover, editar, convertir) se pueden encolar por disco, quitar y aplicar en conjunto con **Aplicar todo**; los movimientos encolados mantienen el orden de prioridad y ejecutan en secuencia. La barra de progreso se actualiza por chunks y **Cancelar plan** detiene la operación de forma segura entre chunks, restaurando los datos sobrescritos cuando corresponde.
- **Reparar BCD...** (discos físicos): repara el BCD/arranque del disco con `bcdboot`; permite indicar partición de Windows, directorio de Windows y firmware (Automático/UEFI/BIOS/Todos) de forma opcional. Requiere permisos de administrador y confirmación.
- **Redimensionar visualmente**: el diálogo de redimensionado muestra una barra gráfica de la partición y el espacio libre contiguo; arrastrá el borde (o usá las flechas del control) para ampliar o reducir, con el campo numérico sincronizado y límites validados al máximo contiguo. El clonado de disco/partición, backup, restauración y redimensionado se ejecutan en segundo plano con barra de progreso y fases en el diálogo.
- **Clonar disco**: si el destino tiene otro tamaño, el diálogo permite activar el redimensionado de particiones de datos y repartir la expansión o reducción con porcentajes por partición; las particiones EFI, MSR, recuperación, arranque/sistema y LDM conservan su tamaño. El sistema de archivos de las particiones redimensionadas se ajusta automáticamente en FAT12/16/32 (ampliar y reducir con reubicación y conversión automática entre tipos FAT), exFAT (ampliar y reducir si la cola está libre) y NTFS en destino físico al ampliar. La vista previa y la validación de WinPE bloquean el clonado antes de copiar datos si alguna partición no puede redimensionarse de forma segura (reducción NTFS, ampliación NTFS sobre imágenes, exFAT con clusters asignados al final o BitLocker/ReFS/ext), mostrando el motivo; la reducción NTFS y la ampliación NTFS sobre imágenes aún requieren usar **Redimensionar**.
- **Diálogos**: los campos de tamaño aceptan unidades (MiB/GiB), alineación, tipo GPT/MBR, nombre, atributos, visibilidad, letra, etiqueta y opciones de formateo (rápido/completo, desmontaje forzado, cierre de handles). Las operaciones destructivas siempre muestran un diálogo de confirmación.
- Las acciones de volumen montado (formateo de sistema de archivos, etiqueta, letra) están orientadas a discos físicos; en imágenes se habilita la operación de tabla correspondiente.
- La versión aparece junto al subtítulo de la ventana.

## 4. Referencia de la CLI

`partwin --help` muestra la lista completa de comandos. Códigos de salida: `0` éxito, `1` error de operación/validación, `2` error de argumentos.

### Opciones globales y utilidades

```powershell
partwin --version
partwin --log-file C:\Temp\partwin.log list --json
partwin diagnose --output C:\Temp\partwin-diagnostico.json --include-logs
partwin diagnose --json --queue C:\Temp\queue.json
```

- `--log-file PATH`: escribe un log opcional de inicio, resultado y errores de la CLI (redacta `--recovery-password`).
- `diagnose`: genera un informe de soporte sin modificar discos; con `--include-logs` agrega el final (máximo 32 KiB) de logs conocidos.
- `--dry-run` está disponible en los comandos que lo soportan para validar y describir sin escribir.
- `--yes` confirma operaciones destructivas o que modifican el arranque/estado.

### Discos, particiones y sistemas de archivos

```powershell
partwin list
partwin list --json
partwin format --disk 2 --scheme gpt --yes
partwin create --disk 2 --size 4G --name Datos --yes
partwin delete --disk 2 --partition 1 --yes
partwin resize --disk 2 --partition 1 --size 8G --yes
partwin move --disk 2 --partition 1 --delta +1M --yes
partwin edit --disk 2 --partition 1 --name Nuevo --yes
partwin mkfs --disk 2 --partition 1 --fs ntfs --label DATOS --quick --yes
partwin letter --disk 2 --partition 1 --drive E --yes
partwin label --disk 2 --partition 1 --label DATOS2 --yes
partwin convert --disk 2 --scheme gpt --yes
```

- `--image PATH` reemplaza a `--disk N` en los comandos que operan sobre imágenes.
- Los sistemas de archivos soportados para resize/formateo son NTFS, FAT12, FAT16, FAT32 y exFAT. Los sistemas no reconocidos o no soportados (BitLocker, ReFS, ext2/3/4, firmas desconocidas) se rechazan al redimensionar salvo `--table-only`.
- `mkfs` admite `--force-dismount` y `--close-handles` para volúmenes en uso; los handles protegidos del kernel/antivirus o del volumen del sistema pueden requerir el flujo offline.
- En discos MBR se soportan particiones extendidas/lógicas (`--logical`).

### Clonado, backup y restauración

```powershell
partwin clone --disk 2 --partition 1 --to-disk 3 --yes
partwin clone-disk --disk 2 --to-disk 3 --preserve-ids --yes
partwin backup --disk 2 --partition 1 --file D:\backup.pwb --compress --yes
partwin restore --file D:\backup.pwb --to-disk 3 --partition 1 --yes
```

- `clone` copia sector a sector con plan reanudable y verificación SHA-256. Si el origen es un disco del sistema y no se puede bloquear online, usa automáticamente VSS.
- `clone-disk` reconstruye el GPT al tamaño destino, adapta las particiones de datos (excluye EFI, MSR, recuperación, arranque/sistema y LDM) al espacio disponible del destino y redimensiona su sistema de archivos cuando está soportado (FAT12/16/32 con conversiones, exFAT sin clusters asignados en la cola y NTFS en destino físico al ampliar); en la app de escritorio y en la GUI WinPE se puede ajustar el porcentaje de expansión/reducción por partición. Por defecto regenera GUIDs/firma MBR; usá `--preserve-ids` para mantener referencias de arranque o `--force-new-ids` si vas a reparar el BCD después.
- `backup`/`restore` usan el formato `PWBACK02` con CRC por encabezado/chunk y SHA-256 del payload; el restore verifica el destino antes de finalizar y reanuda planes interrumpidos.
- Para respaldos consistentes de un disco completo del sistema se recomienda el agente offline en WinPE.

### Reparación de arranque y BitLocker

```powershell
partwin repair-boot --disk 2 --firmware uefi --yes
partwin repair-boot --disk 2 --firmware bios --yes
partwin bitlocker status --volume C:
partwin bitlocker suspend --volume C: --yes
partwin bitlocker resume --volume C: --yes
partwin bitlocker unlock --volume D: --recovery-password-stdin
partwin bitlocker lock --volume D: --force-dismount --yes
```

- `repair-boot` detecta la partición ESP o activa y ejecuta `bcdboot` con firmware UEFI/BIOS/ALL.
- `bitlocker suspend` solo aplica al volumen del sistema operativo; registra el volumen en `bitlocker-suspended.json` junto a la cola offline para que el agente intente reactivarlo al terminar. Siempre verificá con `partwin bitlocker resume --volume C: --yes` si operás manualmente sin cola offline.
- `unlock` usa la contraseña numérica de recuperación por `--recovery-password` o `--recovery-password-stdin`; el secreto no se persiste ni se escribe en logs.

### Flujo offline / WinPE

```powershell
# 1. Encolar operaciones
partwin offline add-format --disk 2 --partition 1 --fs ntfs --label DATOS --yes
partwin offline add-backup --disk 2 --partition 1 --file D:\backup.pwb --compress --yes
partwin offline list

# 2. Preparar WinPE (requiere ADK) y programar el siguiente arranque
# Para la GUI WinPE compilá también: cargo build --release -p partwin-winpe-ui
powershell -ExecutionPolicy Bypass -File scripts\winpe\build-winpe.ps1
partwin boot-winpe --wim partwin-winpe.wim --sdi partwin-boot.sdi --yes
# Si C: está cifrado con BitLocker, suspender antes de reiniciar:
partwin bitlocker suspend --volume C: --yes

# 3. Reiniciar: si hay cola offline, WinPE ejecuta partwin-agent y vuelve a Windows;
#    si no hay cola, se abre la interfaz gráfica WinPE y se reinicia al cerrarla.
# 4. Quitar la entrada WinPE si quedó programada
partwin boot-winpe --remove --yes
```

- `build-winpe.ps1` genera `partwin-winpe.iso`, `partwin-winpe.wim` y `partwin-boot.sdi` e incluye `partwin-winpe-ui.exe` (interfaz gráfica WinPE), `partwin-agent.exe` y `partwin.exe`; el staging por defecto es `%ProgramData%\PartWin\winpe`. Si el volumen del sistema está cifrado con BitLocker, usá un `--staging-dir` en un volumen sin cifrar.
- **Interfaz gráfica WinPE**: si no hay cola offline, `startnet.cmd` inicia `partwin-winpe-ui.exe` automáticamente. Muestra cada disco como una barra proporcional con espacio libre y particiones seleccionables; permite arrastrar particiones para moverlas visualmente o moverlas numéricamente (los movimientos se agregan al final de la cola y pueden ocupar espacio libre liberado por movimientos anteriores), muestra una barra de progreso durante clonado y redimensionado, y ofrece **Clonar**, **Backup**, **Editar**, **Redimensionar**, **Mover**, **Letra**, **Etiqueta**, **Formatear**, **Eliminar**, **Crear partición** (alineación, tipo GPT/MBR, lógica), **Formatear GPT/MBR**, **Convertir MBR↔GPT**, **Clonar disco** (con redimensionado de particiones de datos, porcentajes por partición y ajuste automático del sistema de archivos cuando está soportado; la validación bloquea los casos no seguros con un aviso claro), **Backup disco**, **Reparar BCD**, **Restaurar backup**, **Diagnóstico**, **Actualizar** y **Reiniciar**. Las operaciones de tabla (**Crear**, **Eliminar**, **Editar**, **Mover**) se encolan y al pulsar **Aplicar cambios** se ejecutan como un plan transaccional por disco con rollback completo de tabla y datos movidos ante error o cancelación, igual que en escritorio; los movimientos se agregan al final de la cola y pueden encadenarse para reutilizar espacio liberado; la cola permite quitar operaciones individuales, ver progreso y cancelar. Las acciones de volumen/disco (**Redimensionar**, **Formatear FS**, **Etiqueta**, **Letra**, **Formatear GPT/MBR**, **Convertir**, **Clonar**, **Backup**, **Restaurar backup**, **Reparar BCD**) se ejecutan de forma inmediata con confirmación, como en escritorio. La interfaz se traduce al idioma de WinPE (español/inglés). La cola del plan y el log `gui.log` se guardan en `X:\PartWin\offline\`.
- **Modo desatendido**: si hay `ProgramData\PartWin\offline\queue.json` en alguna unidad (por ejemplo, creada con `partwin offline add-...`), WinPE ejecuta `partwin-agent` y procesa la cola sin abrir la GUI; al terminar reinicia. Para usar la GUI en ese caso, quitá o renombrá primero `queue.json`.
- El agente (`partwin-agent`) admite `--queue PATH`, `--queue-dir DIR`, `--log PATH`, `--list`, `--retry-failed`, `--dry-run` y `--json`. Al terminar intenta reactivar la protección BitLocker de los volúmenes registrados.
- La entrada WinPE es de un solo uso (`bootsequence`); Windows sigue siendo la entrada por defecto.

## 5. Escenarios de recuperación

### Corte de energía o proceso interrumpido

- Al abrir la UI o ejecutar `partwin list`, PartWin revisa journals pendientes en `%LOCALAPPDATA%\PartWin\journals` y los reproduce. En CLI se puede forzar la recuperación por disco con `partwin recover --disk N`.
- Los planes de `move`, `clone`, `clone-disk` y `restore` persistidos se reanudan de forma idempotente al reabrir el destino correspondiente. No borres archivos `*.journal`, `*.undo`, `*.rollback`, `*.move`, `*.copy`, `*.diskclone`, `*.restore`, `*.growplan` o `*.fatreloc` de esa carpeta si necesitás recuperar una operación.

### Restaurar un backup

```powershell
partwin restore --file D:\backup.pwb --to-disk 3 --partition 1 --yes
```

Si el destino es una imagen o un disco nuevo, se puede omitir `--partition` para crear una partición nueva con los metadatos guardados. Si el backup es de disco completo y el destino es más grande, se reconstruye el GPT; si es más chico pero las particiones entran, se restaura el prefijo necesario.

### Cola offline detenida o fallida

```powershell
partwin offline list
partwin offline --help
partwin-agent --queue C:\ProgramData\PartWin\offline\queue.json --retry-failed --log C:\Temp\agent.log
```

- Una operación `failed` detiene la cola para no seguir a ciegas; revisá el error, corregí la causa y reintentá con `--retry-failed`.
- Una operación `running` tras un corte se reintenta al iniciar el agente.
- `bitlocker-suspended.json` junto a la cola registra volúmenes con protección suspendida; el agente intenta reactivarlos al terminar. Si falla, ejecutá `partwin bitlocker resume --volume C: --yes`.

### Arranque roto después de clonar/migrar

Probá primero:

```powershell
partwin repair-boot --disk 3 --firmware uefi --yes
```

Si el firmware es BIOS/MBR usá `--firmware bios`. `repair-boot` usa `bcdboot` y reintenta con `/offline` en imágenes antiguas cuando falta `Boot\EFI_EX\bootmgfw_EX.efi`. También está disponible en la app de escritorio con el botón **Reparar BCD...** de cada disco físico y en la interfaz de WinPE. Si el BCD no se puede reparar online, arrancá desde WinPE o medios de recuperación de Windows.

### Diagnóstico de soporte

```powershell
partwin diagnose --output C:\Temp\partwin-diagnostico.json --include-logs
```

El informe incluye versión, arquitectura, elevación, discos/particiones, cola offline, volúmenes con BitLocker suspendido, journals pendientes, estado de BitLocker de `C:`, herramientas disponibles (`manage-bde`, `bcdboot`, `powershell`) y, opcionalmente, el final de logs. En la UI, el botón **Diagnóstico...** guarda el mismo informe. No incluye contraseñas ni claves de recuperación.

## 6. Matriz de compatibilidad

| Área | Soporte | Notas |
| --- | --- | --- |
| Tablas GPT / MBR | Sí | MBR incluye particiones extendidas/lógicas; conversión MBR↔GPT con validaciones |
| NTFS | Sí | Resize online, shrink/grow con reubicación de clusters, formateo, etiqueta, letra |
| FAT12 / FAT16 / FAT32 | Sí | Resize/grow con extensión de FAT, reubicación, conversión automática entre tipos FAT |
| exFAT / TexFAT | Sí | Resize/grow, bitmap/FAT extendidas, reubicación, TexFAT ActiveFat |
| ReFS, BitLocker, ext2/3/4, firmas desconocidas | Detección y rechazo seguro | No se redimensionan ni formatean; `--table-only` solo cambia la tabla |
| Imágenes de disco crudas | Sí | Operaciones de tabla y volumen según el sistema de archivos; sin elevación para imágenes |
| Discos físicos / VHD | Sí | Se probó en discos NVMe/SATA reales y VHD; VHDX no se validó específicamente |
| Clonado / backup | Sí | Verificación SHA-256, planes reanudables; `clone-disk` con IDs preservados o nuevos |
| VSS en caliente | Sí | Particiones y disco completo por volumen; snapshots por volumen no atómicos entre sí |
| BitLocker | Gestión y suspensión del volumen del sistema | `status`, `suspend`, `resume`, `unlock`, `lock`; no soporta resize/formateo del FS BitLocker |
| Agente offline / WinPE | Sí | Cola offline, agente y GUI WinPE nativa autoarrancable; requiere ADK + WinPE add-on para construir la ISO; probado en Hyper-V BIOS/UEFI |
| BCD / arranque | Reparación con `bcdboot` | Detecta ESP/activa, firmware UEFI/BIOS/ALL; validado en VMs; disponible en CLI, app de escritorio (**Reparar BCD...**) y GUI WinPE |
| Volúmenes dinámicos, Storage Spaces | No soportado | No objetivo por ahora |
| Recuperación de particiones borradas / borrado seguro | No soportado | No objetivo por ahora |

## 7. Limitaciones conocidas

- Los snapshots VSS por volumen no son un snapshot set atómico entre volúmenes; para consistencia estricta de un disco completo usá el agente offline en WinPE.
- En una copia VSS en caliente, los bloques libres del snapshot pueden variar mientras el área diferencial del mismo volumen cambia; la verificación de clones frescos usa el SHA-256 de los bytes leídos durante la copia y los sistemas de archivos permanecen consistentes.
- `suspend` de BitLocker solo se aplica al volumen del sistema operativo; no lo uses sin planificar la reactivación (el agente la intenta al terminar la cola).
- La firma de código de los instaladores/ejecutables es opcional en el proceso de release y requiere un certificado propio; sin firma, SmartScreen puede mostrar advertencias.
- La GUI WinPE cubre las operaciones de discos físicos de la app de escritorio (incluidos clonado, backup/restore, edición, diagnóstico, reparación de BCD/arranque y rollback transaccional del plan encolado); no abre imágenes de disco. Las acciones inmediatas fuera de la cola no se revierten entre sí, igual que en escritorio. Si hay una cola offline en disco, WinPE ejecuta el agente desatendido en lugar de abrir la GUI.
- Los tests de hardware real y las pruebas destructivas deben ejecutarse sobre discos/VHD de prueba, nunca sobre discos con datos sin backup verificado.
