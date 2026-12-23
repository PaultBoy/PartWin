# PartWin

Gestor de particiones para Windows escrito en Rust.

## Capacidades previstas

- Lectura y visualización de discos físicos y particiones (GPT y MBR)
- Creación, eliminación y formateo de particiones
- Redimensionado y desplazamiento de particiones (incluye moverlas hacia adelante y hacia atrás en el disco)
- Conversión entre MBR y GPT
- Clonado y migración de discos
- Operaciones offline para particiones del sistema (agente de arranque)
- Interfaz de escritorio con Tauri

## Estado

- Lectura de discos físicos (GPT/MBR) y UI Tauri.
- Capa de escritura sobre discos físicos (`PhysicalDiskDevice`): acceso raw con `FILE_FLAG_NO_BUFFERING`, bloqueo y desmontaje de los volúmenes del disco antes de escribir (`FSCTL_LOCK_VOLUME`, `FSCTL_DISMOUNT_VOLUME`) y liberación al cerrar, con reintentos acotados ante bloqueos transitorios de filtros de antivirus/indexador. Los discos con volúmenes en uso o del sistema se rechazan de forma segura (el volumen del sistema falla sin espera).
- Motor de operaciones probado sobre imágenes de disco (`ImageDevice`) y sobre discos físicos virtuales (VHD): formateo GPT/MBR, creación, eliminación, redimensionado y movimiento de particiones, con journal de escritura y recuperación (`WriteSession`, `recover_journal`).
- Operaciones expuestas en la CLI (`list`, `format`, `create`, `delete`, `resize`, `move`, `recover`, `clone`, `clone-disk`, `backup`, `restore`, `repair-boot`, `offline`, `bitlocker`, más el binario `partwin-agent`) y en la UI de escritorio (botones por disco y por partición con diálogo de confirmación; las acciones **Clonar**, **Clonar disco...**, **Backup**, **Backup disco...** y **Restaurar backup...** están también en la UI). La CLI soporta `--dry-run` y `list --json`; los discos con sistemas de archivos no reconocidos o no soportados (BitLocker, ReFS, ext2/3/4 o firmas desconocidas) se rechazan al redimensionar salvo `--table-only`. Los journals pendientes se recuperan al iniciar la UI y con `partwin recover --disk N`.
- Clonado, migración y backup (P5):
  - **Clonar partición** (`partwin clone --disk N|--image PATH --partition P --to-disk M|--to-image PATH [--dest-partition Q] [--name X] [--yes] [--dry-run]`): copia sector a sector a una partición nueva en el primer hueco libre (conserva tipo GPT/MBR, atributos, nombre y flag activa; genera un GUID único nuevo en GPT) o sobrescribe una partición existente de tamaño suficiente. Verifica el contenido con SHA-256, plan de copia persistido por chunks reanudable tras corte y actualiza los metadatos de arranque del sistema de archivos (sectores ocultos NTFS/FAT, `PartitionOffset` y checksums exFAT) a la posición destino antes de publicar la entrada de tabla bajo journal. Permite copiar entre imágenes y discos físicos en cualquier combinación; al leer de un disco físico bloquea y desmonta sus volúmenes para obtener una lectura consistente. Si el origen es una partición de un disco físico que no se puede bloquear online (por ejemplo el volumen del sistema), se usa automáticamente un snapshot VSS del volumen (`Win32_ShadowCopy` + dispositivo híbrido que lee la tabla del disco original y los datos del snapshot) y también al recuperar un plan interrumpido.
  - **Clonar disco / migrar** (`partwin clone-disk --disk N|--image PATH --to-disk M|--to-image PATH [--preserve-ids] [--force-new-ids] [--yes] [--dry-run]`): copia la tabla y todas las particiones (saltando el contenedor extendido MBR y regenerando sus EBR) a un disco o imagen destino de distinto tamaño siempre que las particiones entren; reconstruye el GPT de destino en el tamaño real (encabezado y tabla de respaldo al final) y valida los límites. Por defecto regenera GUIDs de disco/particiones y la firma MBR; `--preserve-ids` conserva identificadores para mantener referencias de arranque (BCD) existentes al reemplazar el disco original. Si el origen contiene una partición de arranque (ESP o activa), el clonado con identificadores nuevos se rechaza salvo `--force-new-ids`, para evitar romper el arranque por accidente. Cada partición se copia con plan redo y verificación SHA-256, con un manifiesto de clonado de disco que reanuda segmentos pendientes y escribe la tabla al final; las lecturas de discos físicos bloquean y desmontan sus volúmenes origen. Si el disco origen no se puede bloquear online (disco del sistema), el clonado completo cae a un fallback VSS por volúmenes con letra (`VssDiskDevice`/`CompositeDiskDevice`): cada volumen con letra se snapshotea (fallo => error claro, sin copia inconsistente), las particiones sin volumen/letra y los huecos se leen del disco original, y si el snapshot es más corto que la partición (p. ej. boot sector de respaldo) el remanente se lee del disco original. Los snapshots por volumen se crean secuencialmente (no son un único snapshot set atómico). Probado en VHD con NTFS/FAT32/exFAT montados y hashes idénticos.
  - **Backup/restore** (`partwin backup --disk N|--image PATH [--partition P] --file archivo.pwb [--compress] [--yes] [--dry-run]` y `partwin restore --file archivo.pwb --to-disk M|--to-image PATH [--partition Q] [--yes] [--dry-run]`): formato propio `PWBACK02` con encabezado CRC, chunks de 1 MiB (deflate opcional por chunk), CRC32 por chunk, SHA-256 del payload completo en el trailer y metadatos de la partición origen (tipo GPT/MBR, nombre, atributos, flag activa) para backups de partición; el archivo se escribe en un temporal y se renombra atómicamente. El backup de discos físicos bloquea y desmonta sus volúmenes para leer sectores consistentes; si el origen es una partición o un disco completo que no se puede bloquear online (disco del sistema), usa automáticamente snapshots VSS (por volumen con letra en disco completo; los volúmenes sin letra y huecos se leen del disco original). Para consistencia estricta de todo el disco, incluidos volúmenes sin letra, se recomienda el agente offline en WinPE. El restore verifica el SHA-256 del destino antes de finalizar, reanuda tras corte mediante un plan persistido, restaura backups de disco sobre discos/imágenes de igual o mayor tamaño (adaptando el GPT al tamaño destino) o sobre un destino más chico si todas las particiones entran (lee la tabla desde el propio backup, copia la tabla y las particiones hasta el final de la última, adapta el GPT al tamaño destino y descarta la cola no particionada; rechaza destinos donde alguna partición no entra o backups sin tabla válida), restaura backups de partición sobre una partición existente de tamaño suficiente (`--partition Q`, actualizando metadatos de arranque del FS) o crea una partición nueva con el tipo/nombre guardados si se omite `--partition`.
- Agente offline y cola WinPE (P6):
  - `partwin-agent` (`crates/partwin-agent`) ejecuta una cola persistente de operaciones offline y puede incluirse en WinPE. `partwin offline [--queue PATH] add-... [--yes]` encola formateo (`add-format`), redimensionado (`add-resize`), movimiento (`add-move`), edición de metadatos (`add-edit`), etiqueta (`add-label`), letra (`add-letter`), conversión MBR/GPT (`add-convert`), creación/eliminación (`add-create`/`add-delete`), clonado de partición/disco (`add-clone`/`add-clone-disk`), backup/restore (`add-backup`/`add-restore`) y reparación de arranque (`add-repair-boot`); `list [--json]`, `remove`, `reset`, `clear` administran la cola. La cola por defecto es `%ProgramData%\PartWin\offline\queue.json`; cada operación guarda una referencia estable del disco (GUID GPT, firma MBR y tamaño, o índice+tamaño como fallback) que el agente resuelve en WinPE donde la numeración de discos puede cambiar. Los estados son `pending`/`running`/`done`/`failed`; una falla detiene la cola, las entradas `running` de un corte se reintentan y `--dry-run`/`--retry-failed` están soportados. El agente escribe `progress.json` y log, y soporta `--close-handles` mediante su propio helper `--partwin-enum-handles`. `scripts/winpe/build-winpe.ps1` arma una ISO WinPE con el agente y `startnet.cmd` (requiere Windows ADK, no incluido en el repo); `scripts/winpe/test-vm.ps1` ejecuta una prueba Hyper-V Gen1 de punta a punta (cola offline `done` y partición objetivo formateada NTFS); validado con ADK+WinPE y Hyper-V. El agente se compila con CRT estática (`.cargo/config.toml`) y carga Restart Manager dinámicamente para no depender de `vcruntime140.dll`/`rstrtmgr.dll` ausentes en WinPE. `scripts/winpe/README.md` documenta el flujo y las limitaciones.
  - **Snapshots VSS para copias en caliente del sistema** (`vss`): crea una instantánea temporal `Win32_ShadowCopy` (`ClientAccessible`) del volumen, expone el dispositivo `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN` como dispositivo de solo lectura (consultando su tamaño real con `GetFileSizeEx`) y lo elimina al terminar (también ante error). `VssPartitionDevice` combina la tabla de particiones del disco original con los datos del snapshot para `clone` de partición y `backup --partition`; `VssDiskDevice`/`CompositeDiskDevice` hacen lo equivalente para **disco completo** mapeando cada partición con volumen y letra a su snapshot, leyendo tabla/huecos/particiones sin letra del disco original y el remanente más allá del tamaño del snapshot también del original. Si el bloqueo/desmontaje online del origen falla (disco del sistema), el fallback VSS es automático para partición y disco completo, y se repite en la recuperación de planes; si falla el snapshot de un volumen con letra, la operación falla con error claro en vez de copiar datos inconsistentes. La lectura de los dispositivos snapshot usa `SetFilePointerEx`+`ReadFile` explícitos (los handles de volumen no respetan de forma confiable el offset de `seek_read`) y tolera EOF antes del tamaño declarado cuando `GetFileSizeEx` falla (p. ej. en VHD): el remanente se lee del disco original. Probado con snapshots reales de C: (sector de arranque NTFS, relectura en offset 0 tras leer otro offset y dispositivo compuesto de disco con C: como volumen snapshoteado, tests `--ignored` elevados), con la fuente VSS de backup/clonado de partición y tests unitarios de mapeo híbrido/compuesto (incluido remanente tras el snapshot). Validación E2E adicional en VHD GPT de 3 GiB (partición NTFS de 2 GiB con letra, partición raw de 512 MiB sin letra y hueco): el backup completo con fallback VSS se restauró a imagen con SHA-256 coincidente con el backup; `clone-disk` con fallback VSS ejecutó copia y verificación y rechazó correctamente el resultado cuando el snapshot VSS de un VHD diskpart no permaneció congelado bajo escrituras de metadatos en vivo. En este entorno los snapshots VSS de VHD no son confiables con escrituras concurrentes y el shadow storage en un VHD separado no se pudo crear; queda pendiente validar backup/clone VSS completo sobre un volumen real de gran tamaño. Limitación: los snapshots por volumen no son atómicos entre sí y los volúmenes sin letra se leen del disco original; para consistencia estricta de disco completo usar el agente offline en WinPE.
  - **BitLocker** (`partwin bitlocker status|suspend|resume|unlock|lock`): consulta estado con `Get-BitLockerVolume` (soporte, existencia, estado de volumen, protección, bloqueo y porcentaje); `suspend --volume C: --yes` suspende la protección del volumen del sistema con `manage-bde -protectors -disable <vol> -rebootcount 0` y registra el volumen en `bitlocker-suspended.json` junto a la cola offline; el agente intenta reactivarla con `manage-bde -protectors -enable` al terminar la cola y borra el registro si tiene éxito (si falla deja el aviso para `partwin bitlocker resume`). `unlock --volume X:` usa la contraseña numérica de recuperación (`--recovery-password` o `--recovery-password-stdin`; no se persiste ni se registra en logs y se limpia tras el uso) y `lock --force-dismount` bloquea el volumen. `suspend` solo aplica al volumen del sistema operativo (los volúmenes de datos se desbloquean/bloquean). Probado en VHD con BitLocker habilitado (`UsedSpaceOnly -RecoveryPassword`): status, lock, unlock con recovery key conservando el hash del archivo, resume no-op, rechazo claro de suspend en volumen de datos y auto-resume del agente con archivo de estado (incluido BOM UTF-8); la suspensión real sobre el volumen del sistema no se ejecutó en el host de pruebas para no alterar el arranque.
  - **Reparación de BCD/arranque** (`partwin repair-boot --disk N [--partition P] [--windows-dir PATH] [--firmware uefi|bios|all] [--yes] [--dry-run]`, también `partwin offline add-repair-boot`): detecta la ESP GPT o la partición activa/0xEF MBR, monta temporalmente las particiones con letras libres, ejecuta `bcdboot` con el firmware elegido (por defecto UEFI en GPT y BIOS en MBR), verifica la existencia del BCD (`\EFI\Microsoft\Boot\BCD` o `\Boot\BCD`) y restaura las letras originales incluso ante error. Probado en VHD con ESP FAT32 y `bcdboot` usando `C:\Windows` del host, con `bcdedit /store ... /enum` exitoso y la misma reparación ejecutada a través de la cola offline.
- Capa de sistemas de archivos: detección y parseo de NTFS, FAT12/FAT16/FAT32 y exFAT. Redimensionado online de NTFS mediante `FSCTL_SHRINK_VOLUME`, `FSCTL_EXTEND_VOLUME` e `IOCTL_DISK_GROW_PARTITION` (con compensación si falla la actualización de la tabla). Reducción de FAT16/FAT32 (boot sector, boot sector de respaldo y FSInfo) y de exFAT (ambas regiones de arranque, checksums, `ClusterCount`/`VolumeLength` y `DataLength` de la allocation bitmap) tras verificar que los clusters finales estén libres. Ampliación de FAT12/FAT16/FAT32 y exFAT dentro de la capacidad ya reservada en las tablas FAT y en la allocation bitmap (actualizando sectores de arranque, FSInfo, checksums y limpiando los bits de los nuevos clusters). Si FAT12/16/32 necesita crecer más allá de la capacidad de la tabla FAT, se calcula iterativamente el nuevo tamaño de FAT, se desplaza la región de datos y el directorio raíz fijo (en FAT12/16) con un plan redo por chunks en disco y journal acotado para los metadatos, se reescriben todas las copias FAT extendidas y se actualizan boot/backup/FSInfo; si exFAT necesita más FAT o más allocation bitmap, se desplaza el cluster heap con el mismo plan redo, se extiende la FAT, se encadena y asigna un cluster nuevo a la allocation bitmap, se actualiza `DataLength` y se reescriben ambas regiones de arranque con sus checksums. La copia por chunks tolera offsets no alineados al sector físico (discos 4Kn con FAT/exFAT de 512 bytes por sector). Si falla la fase de metadatos, el journal restaura el estado y el tamaño de la partición se compensa salvo que quede un plan redo que se reanuda automáticamente en la próxima recuperación. Antes de un shrink, si hay datos al final del volumen, NTFS y exFAT los reubican con `FSCTL_GET_VOLUME_BITMAP`/`FSCTL_GET_RETRIEVAL_POINTERS`/`FSCTL_MOVE_FILE` por tramos en huecos libres, de modo que un extent puede dividirse entre varios huecos si el espacio libre está fragmentado. En NTFS el límite de clusters a evacuar descuenta el cluster reservado del final del volumen (la diferencia de un cluster que antes hacía fallar `ShrinkCommit` con acceso denegado). Si quedan clusters asignados o no hay espacio libre suficiente, la operación se rechaza sin tocar la tabla. FAT12/16/32 reubican clusters asignados de la cola con un plan persistido (`fat_relocate`): copian los datos a clusters libres por debajo del nuevo límite y aplican en una única transacción journalizada la transformación de ambas copias FAT (entradas empaquetadas de 12 bits en FAT12), las entradas de directorio (incluidas `.`/`..`, subdirectorios, nombres largos y la palabra alta de cluster en FAT32), `root_cluster` si se moviera y `next_free` de FSInfo; el plan se reanuda automáticamente tras un corte y recalcula el conteo libre real de FSInfo al recortar. Al ampliar un volumen FAT12/FAT16 por encima del umbral de clusters de su tipo se convierte automáticamente al tipo superior (FAT12→FAT16/FAT32 o FAT16→FAT32) con `fs::fat_convert`: calcula la nueva geometría, desplaza los datos con un plan redo persistido (y el directorio raíz fijo si el destino sigue siendo FAT12/16), convierte las entradas FAT al nuevo ancho, mueve el directorio raíz fijo a una cadena de clusters propia en FAT32 (con boot/backup, FSInfo y checksums/signaturas actualizados) y aplica todo en una transacción journalizada. La reducción por debajo de los umbrales convierte hacia abajo (FAT32→FAT16/FAT12 y FAT16→FAT12): primero reubica la cola con `fat_relocate`, luego desplaza los datos (y el directorio raíz fijo en FAT16→FAT12) hacia atrás con un plan redo que soporta copia en sentido inverso, migra el directorio raíz FAT32 a un directorio raíz fijo (liberando sus clusters), convierte las entradas FAT al ancho menor y actualiza boot/FAT/FSInfo; los metadatos destino se preparan en un archivo auxiliar con CRC antes del desplazamiento para poder reanudar tras un corte. Al mover una partición se actualizan los metadatos que dependen de la posición: sectores ocultos en NTFS/FAT (primario y respaldo en FAT32) y `PartitionOffset` más checksums de ambas regiones de arranque en exFAT. Si la partición movida tenía un volumen montado con letra de unidad, la letra original se reasigna automáticamente tras el cambio (también en planes en cola).
- Formateo de particiones con sistema de archivos (partwin mkfs --partition N --fs ntfs|fat32|exfat --label ... y botón **Formatear FS** en la UI) usando el motor de formato de Windows (mifs.dll!FormatEx), con etiqueta, formateo rápido/completo, reintentos con backoff, opción explícita --force-dismount y --close-handles (checkboxes en la UI) para intentar desmontaje forzado o cierre coordinado de aplicaciones vía Restart Manager (enumerando handles abiertos del volumen en un proceso auxiliar aislado para registrar las rutas exactas) si el volumen está en uso; si Windows mantiene handles que impiden el bloqueo, devuelve error claro listando los procesos detectados y el caso offline queda en P6.
- Gestión de letras de unidad (partwin letter --partition N --drive E|--remove y botón **Letra** en la UI): asignar, cambiar o quitar la letra del volumen de una partición con validación de conflictos y restauración de la letra anterior si falla el cambio.
- Conversión MBR ↔ GPT sin mover datos (`partwin convert --scheme gpt|mbr [--dry-run]` y botón **Convertir a GPT/MBR** en la UI): conserva offsets, tamaños, tipos compatibles y el flag de arranque (activa ↔ atributo GPT *legacy BIOS bootable*; un ESP pasa a MBR como 0xEF activa). Valida el MBR protector, el encabezado y la tabla de particiones GPT de respaldo y las firmas antes de escribir; rechaza de forma segura GPT con más de 4 particiones, MBR con particiones extendidas, tipos sin equivalente, particiones que invaden las áreas reservadas de GPT (p. ej. el final del disco) y discos fuera del límite LBA32 de MBR. Las escrituras sobre la tabla son journalizadas (rollback disponible) y se eliminan las estructuras GPT obsoletas al pasar a MBR.
- Edición de metadatos de particiones (GPT: nombre, tipo, atributos; MBR: tipo, activa) desde CLI (partwin edit) y UI, con --dry-run; alineación seleccionable al crear particiones en la UI.
- Ocultar/mostrar particiones (`partwin edit --hide|--show` y checkbox **Ocultar partición** en la UI): en GPT activa/desactiva el atributo 62; en MBR cambia entre tipos visibles y sus variantes ocultas emparejadas (0x01↔0x11, 0x04↔0x14, 0x06↔0x16, 0x07↔0x17, 0x0B↔0x1B, 0x0C↔0x1C, 0x0E↔0x1E, 0x83↔0x93), con rechazo claro si el tipo no tiene variante oculta. Los atributos GPT se muestran como texto hexadecimal para no perder precisión en la UI.
- Edición de la etiqueta de volumen montado (`partwin label --partition N --label "Nueva" [--dry-run]` y botón **Etiqueta** en la UI): cambia o quita la etiqueta del sistema de archivos (NTFS/FAT32/exFAT) mediante `SetVolumeLabelW` sin formatear ni perder datos; requiere volumen accesible y permisos de administrador.
- Particiones extendidas y lógicas MBR (EBR): lectura/escritura de la cadena de EBR, creación de la partición extendida (`--mbr-type 0x0F|0x05|0x85` / campo **Tipo MBR** en la UI), creación de particiones lógicas con `--logical` / checkbox en la UI (numeradas desde 5), edición de tipo, redimensionado, movimiento con reubicación de datos y actualización de metadatos del sistema de archivos, eliminación (al borrar la primera lógica la cadena se reapunta desde el inicio de la extendida; al quedar vacía se limpia el EBR) y visualización en `list`/UI como contenedor extendido. Para operaciones online que usan `IOCTL_DISK_GROW_PARTITION` (NTFS/FAT/exFAT) se resuelve el número de partición que asigna Windows mediante `IOCTL_DISK_GET_DRIVE_LAYOUT_EX`, porque en MBR las lógicas no usan el mismo número que el slot del EBR. Las particiones con EBR no se convierten a GPT todavía (se rechazan de forma segura).
- Movimientos crash-safe: plan de move con redo y progreso persistido por chunks (staging con CRC y escritura atómica del plan), recuperación automática de journals y planes de move al abrir la UI u operar un disco (ecover_move_plan), y tests de fallo inyectado a mitad de copia y crash antes de commit.\n- Pendiente: ver [ROADMAP.md](ROADMAP.md) para la priorización detallada (formateo de particiones, conversión MBR/GPT, clonado, agente offline, etc.).

- Cola de operaciones en la UI (**Aplicar todo**): las acciones de crear, eliminar, editar y mover particiones se acumulan por disco con vista previa y se ejecutan en orden dentro de una sola transacción journalizada. Si una operación falla o se cancela, se revierte la tabla completa; los movimientos registran los bytes de destino sobrescritos en un journal de deshacer para restaurar también los datos. Durante la copia se emite progreso por chunk y se puede cancelar (botón **Cancelar plan**); un plan admite como máximo un movimiento para mantener la recuperación crash-safe.
- Imágenes de disco en la UI (**Abrir imagen...**): se abren desde un diálogo nativo y se listan junto a los discos físicos para probar formateo, creación/eliminación/edición/movimiento/redimensionado (solo tabla mediante checkbox) y conversión MBR↔GPT sin permisos de administrador. Las operaciones de volumen montado (letra, etiqueta, formatear FS) quedan deshabilitadas en imágenes; también soportan la cola transaccional.

## Roadmap

La priorización por impacto/esfuerzo y los criterios de salida están en [ROADMAP.md](ROADMAP.md).

## Arquitectura

- `crates/partwin-core`:
  - `disk`: enumeración de discos físicos mediante Win32 (`CreateFileW` + `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`) y parseo de tablas GPT/MBR.
  - `block`: abstracción de dispositivo por sectores (`BlockDevice`) e implementación sobre archivos de imagen (`ImageDevice`).
  - `physical`: implementación de `BlockDevice` sobre discos físicos de Windows (`PhysicalDiskDevice`), con bloqueo/desmontaje de volúmenes y enumeración de volúmenes por disco.
  - `journal`: write-ahead journal con rollback automático al soltar la sesión y recuperación tras un cierre inesperado.
  - `engine`: operaciones sobre particiones (crear, eliminar, redimensionar, mover, convertir MBR/GPT) con validación de invariantes antes de cada escritura.
  - `fs`: detección y parseo de sistemas de archivos (NTFS, FAT12/16/32, exFAT), operaciones de redimensionado online sobre volúmenes montados y helpers de checksums/FSInfo.
  - `service`: operaciones de alto nivel sobre discos físicos (formateo, crear, eliminar, redimensionar con sistema de archivos, mover) con recuperación de journal y aviso de cambios a Windows.
  - `clone`: copia sector a sector con plan redo persistido (`CopyPlan`), verificación SHA-256, clonado de particiones y de discos completos, manifiesto reanudable de clonado de disco y actualización de tablas/boot sectors.
  - `backup`: archivo de backup comprimible (`PWBACK02`) con CRC por chunk, metadatos de partición y SHA-256, restore verificada con plan persistido, creación de partición nueva o sobrescritura de existente y adaptación de GPT al tamaño destino.
  - `partition`: modelos y serialización de GPT y MBR, y conversión validada entre ambos esquemas.
  - `offline`: cola offline persistente (`OfflineQueue`), referencias estables de disco (`OfflineDiskRef`), operaciones serializadas y ejecución por el agente con progreso/reanudación.
  - `bcd`: detección de ESP/partición activa y reparación de BCD con `bcdboot`.
  - `vss`: snapshots VSS temporales (`VssSnapshot`), dispositivo híbrido tabla/snapshot (`HybridPartitionDevice`), acceso a particiones en caliente (`VssPartitionDevice`) y dispositivo compuesto para disco completo (`CompositeDiskDevice`/`VssDiskDevice`).
  - `bitlocker`: consulta de estado vía PowerShell/BitLocker, suspensión/reactivación de protección con `manage-bde`, desbloqueo con contraseña de recuperación y bloqueo de volúmenes.
- `crates/partwin-cli`: línea de comandos (`partwin`) para listar y operar sobre discos físicos o imágenes de disco, y administrar la cola offline.
- `crates/partwin-agent`: binario nativo pequeño (`partwin-agent`) para ejecutar la cola offline desde WinPE o Windows.
- `scripts/winpe`: construcción de ISO WinPE con el agente, prueba automatizada en Hyper-V (`test-vm.ps1`) y guía de uso.
- `apps/desktop`: interfaz de escritorio Tauri 2 + React + TypeScript. Consume `partwin-core` a través de comandos Tauri.

## Uso de la CLI

Las operaciones que modifican la tabla de particiones son destructivas y requieren `--yes`; sobre discos físicos hay que ejecutar como administrador.

```sh
# Listar discos físicos
partwin list

# Formatear el disco 1 como GPT (reemplaza la tabla de particiones)
partwin format --disk 1 --scheme gpt --yes

# Crear una partición de 4 GiB en el primer espacio libre
partwin create --disk 1 --size 4G --name Datos --yes

# Redimensionar y mover (desplazamiento con signo)
partwin resize --disk 1 --partition 1 --size 8G --yes
partwin move --disk 1 --partition 1 --delta +1G --yes

# Eliminar la entrada de la partición
partwin delete --disk 1 --partition 1 --yes

# Convertir la tabla de particiones sin mover los datos (MBR -> GPT o GPT -> MBR)
partwin convert --disk 1 --scheme gpt --yes
partwin convert --image disco.img --scheme mbr --dry-run

# Crear una partición extendida y particiones lógicas dentro (MBR)
partwin create --disk 1 --size 100G --mbr-type 0x0F --yes
partwin create --disk 1 --size 40G --mbr-type 0x07 --logical --yes

# Ocultar/mostrar una partición y editar la etiqueta de un volumen montado
partwin edit --disk 1 --partition 1 --hide --yes
partwin edit --disk 1 --partition 1 --show --yes
partwin label --disk 1 --partition 1 --label "Datos" --yes

# Clonar una partición a otra partición existente de otro disco o a una nueva en una imagen
partwin clone --disk 1 --partition 2 --to-disk 2 --yes
partwin clone --image origen.img --partition 1 --to-disk 2 --dest-partition 1 --yes
partwin clone --disk 1 --partition 1 --to-image copia.img --name Copia --yes

# Clonar/migrar un disco completo (por defecto regenera identificadores; --preserve-ids conserva BCD/IDs)
partwin clone-disk --disk 1 --to-disk 2 --yes
partwin clone-disk --disk 1 --to-disk 2 --preserve-ids --yes

# Backup comprimido de una partición o del disco completo y restore
partwin backup --disk 1 --partition 1 --file datos.pwb --compress --yes
partwin backup --disk 1 --file disco.pwb --compress --yes
partwin restore --file datos.pwb --to-disk 2 --yes            # crea una partición nueva
partwin restore --file datos.pwb --to-disk 2 --partition 1 --yes  # sobrescribe la partición 1
partwin restore --file disco.pwb --to-disk 2 --yes
partwin restore --file disco.pwb --to-disk 2 --dry-run

# BitLocker: estado, suspender/reactivar protección del sistema y desbloquear/bloquear volúmenes
partwin bitlocker status --volume C:
partwin bitlocker suspend --volume C: --yes
partwin bitlocker resume --volume C: --yes
partwin bitlocker unlock --volume D: --recovery-password-stdin
partwin bitlocker lock --volume D: --force-dismount --yes

# Las mismas operaciones sobre una imagen de disco (sin tocar discos físicos)
partwin format --image disco.img --scheme gpt --yes
partwin create --image disco.img --size 256M --name Datos --yes
partwin list --image disco.img
```

Los tamaños aceptan sufijos binarios `K`, `M`, `G` y `T` (por ejemplo `512M`, `4G`).

### Automatización y códigos de salida

- `partwin list --json [--image archivo.img]` emite JSON; `--dry-run` valida y describe la operación sin escribir; `partwin recover --disk N` recupera el journal pendiente; `--table-only` limita `resize` a la entrada de la tabla.
- Códigos de salida: `0` éxito; `1` error de operación, validación o permisos; `2` error de argumentos de línea de comandos (lo devuelve clap). Los errores se escriben en `stderr` y los resultados en `stdout`.

## Desarrollo

```sh
cargo test
cargo run -p partwin-cli -- list
cargo build --release -p partwin-agent
```

Tests VSS/BitLocker en vivo (requieren administrador y crean/borran solo sus propios snapshots/volúmenes temporales; no ejecutar `suspend` sobre el volumen del sistema sin planificar el arranque):

```sh
cargo test -p partwin-core bitlocker_live_queries_system_volume -- --ignored
cargo test -p partwin-core vss_live_snapshot_reads_system_volume_boot_sector -- --ignored
cargo test -p partwin-core vss_backup_source_reads_live_system_partition -- --ignored
cargo test -p partwin-core vss_disk_device_reads_live_system_partition -- --ignored
```

La lectura de discos físicos requiere ejecutar como administrador.

La copia de particiones/disco físico y el backup bloquean y desmontan los volúmenes del disco origen para leer sectores consistentes; si el disco del sistema no se puede bloquear online se usa el fallback VSS para particiones y disco completo, o el agente offline en WinPE para consistencia estricta del disco completo. El clonado de disco conserva offsets y tamaños de partición; al restaurar un backup de disco en un destino más grande se reconstruye el GPT para el nuevo tamaño (el espacio adicional queda sin particionar) y en un destino más chico se restauran solo la tabla y las particiones que entran, siempre que todas entren (se descarta la cola no particionada). El arranque de un disco clonado puede requerir reparar el BCD con herramientas de Windows cuando se regeneran identificadores (comportamiento por defecto); `--preserve-ids` conserva los identificadores del origen para mantener el BCD existente y `--force-new-ids` permite regenerarlos aunque el disco tenga particiones de arranque. Un backup de partición se restaura sobre una partición existente del mismo tamaño o mayor (`--partition Q`) o creando una partición nueva si se omite `--partition`.

Los tests `--ignored` de `tests/physical_disk.rs`, `tests/ntfs_disk.rs` y `tests/fat_disk.rs` requieren administrador y un disco scratch (por ejemplo un VHD) indicado por `PARTWIN_TEST_DISK`; son destructivos y no deben apuntarse a un disco con datos.

El redimensionado NTFS requiere un volumen NTFS montado y accesible; antes del shrink se reubican por tramos con `FSCTL_MOVE_FILE` los datos al final del volumen en cualquier hueco libre por debajo del nuevo límite (descontando el cluster reservado del final), por lo que no hace falta un hueco contiguo del tamaño total del extent. Antes de mover se verifica que el espacio libre total bajo el nuevo límite alcance para evacuar la cola (error claro y sin cambios si no alcanza), se habilitan privilegios de backup/restore del proceso, se manejan archivos de solo lectura limpiando/restaurando temporalmente el atributo y se ignoran archivos vacíos sin extents. Si quedan datos inaccesibles/bloqueados en la cola, se aborta sin cambiar la tabla. El shrink FAT12/FAT16/FAT32 requiere suficientes clusters libres por debajo del nuevo límite para reubicar los clusters asignados de la cola y rechaza clusters marcados como dañados en la cola. El shrink exFAT reubica clusters por tramos con `FSCTL_MOVE_FILE` sobre el volumen montado. La ampliación FAT12/16/32 puede extenderse más allá de la tabla FAT existente y convierte automáticamente a FAT16 o FAT32 al cruzar el umbral de clusters (la conversión requiere crecimiento suficiente para el mínimo de clusters del tipo destino y, en FAT32, clusters nuevos para el directorio raíz). La reducción por debajo del umbral convierte automáticamente hacia abajo (FAT32→FAT16/FAT12 o FAT16→FAT12) combinando reubicación de la cola, copia inversa de datos y metadatos preparados con reanudación; el volumen debe reducirse lo suficiente para caer en el rango de clusters del tipo destino (FAT16: 4085..65 524 clusters; FAT12: menos de 4085). La ampliación exFAT puede extender la FAT y la allocation bitmap en volúmenes con una FAT y también en volúmenes TexFAT con dos FAT y dos allocation bitmaps: lee el layout activo según `VolumeFlags.ActiveFat`, actualiza la FAT activa (incluido el traslado de la segunda FAT cuando la longitud crece) y extiende/actualiza ambas allocation bitmaps marcando los nuevos clusters asignados en ambas; la FAT inactiva queda como copia obsoleta según la especificación exFAT.

## Licencia

[MIT](LICENSE)
