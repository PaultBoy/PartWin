# PartWin — Roadmap

Este documento prioriza el trabajo pendiente por **impacto** (valor para el usuario y riesgo de datos) y **esfuerzo** relativo (S < 1 día, M = 1–3 días, L = 1–2 semanas, XL > 2 semanas). Las fases están ordenadas por dependencias: cada una deja una base verificable para la siguiente.

## Estado de partida

Ya funcionan sobre imágenes y discos físicos virtuales (VHD): lectura GPT/MBR, creación/eliminación/formateo de tabla, movimiento de particiones, journal de tabla con recuperación, bloqueo/desmontaje de volúmenes, resize online NTFS, shrink/grow acotado de FAT16/FAT32/exFAT, fixups de metadatos al mover (NTFS/FAT/exFAT), CLI y UI Tauri básica.

## Resumen de prioridades

| Fase | Objetivo | Impacto | Esfuerzo | Depende de |
| --- | --- | --- | --- | --- |
| P0 | Endurecimiento y quick wins de seguridad | Alto | S–M | — |
| P1 | Operaciones crash-safe (redo/resume de copias) | Alto | L | — |
| P2 | Funciones de gestión de particiones | Alto | L–XL | P1 (parcial) |
| P3 | Usabilidad UI/CLI y trabajos en cola | Alto | M–L | P1, P2 |
| P4 | Profundidad de sistemas de archivos | Medio | L–XL | P0, P1 |
| P5 | Clonado, migración y backup | Alto | XL | P1, P2 |
| P6 | Agente offline para particiones del sistema | Alto | XL | P1, P2 |
| P7 | Distribución y calidad de producto | Medio | M | P3 |

## P0 — Endurecimiento y quick wins (hacer primero)

1. **Rechazar resize de sistemas de archivos no reconocidos** (M): hoy un sistema desconocido se trata como “sin FS” y permite resize solo de tabla. Detectar al menos BitLocker (`-FVE-FS-`), ReFS, ext4 y firmas desconocidas no vacías, y exigir un flag explícito `--table-only` para operar sobre ellos. Impacto alto en prevención de pérdida de datos; esfuerzo bajo.
2. **Recuperación automática de journals al iniciar** (M): al abrir la app o listar discos, buscar journals pendientes en `%LOCALAPPDATA%\PartWin\journals`, replay con `recover_journal` y avisar al usuario. Añadir comando CLI `partwin recover --disk N`.
3. **CI en GitHub Actions** (S): `cargo test`, `cargo clippy -D warnings`, `npm run build` y `cargo check -p partwin-desktop` en Windows.
4. **Flags de seguridad en CLI** (S): `--dry-run` (validar y describir la operación sin escribir), salida `--json` para `list`, y prohibir operaciones destructivas si falta `--yes` (ya existe).

Criterio de salida: tests unitarios para la detección de FS desconocidos, CI verde, journal de prueba recuperado al inicio.

## P1 — Operaciones crash-safe

1. **Redo log para movimientos solapados** (L): antes de copiar, persistir un plan (`MovePlan`) con offset origen/destino/tamaño/progreso; escribir progreso por chunks; al reiniciar, continuar la copia y conmutar la tabla, o finalizar de forma idempotente. Diseñar también la idempotencia de la escritura de tabla primaria/backup.
2. **Motor de copia común** (M): extraer la copia por chunks (con dirección según solapamiento) a un módulo reutilizable por move, clone y agente offline.
3. **Journal completo de metadatos de sistemas de archivos** (M): revisar que todas las escrituras de boot sectors/FSInfo/bitmap pasen por `WriteSession` (ya ocurre en su mayoría) y cubrir con tests de fallo inyectado (fallo en write N, rollback y recuperación).
4. **Pruebas de inyección de fallos/crash** (M): dispositivo wrapper que falla tras N escrituras y tests de recuperación para cada operación.

Criterio de salida: matar el proceso durante un move solapado y reiniciar deja datos y tabla consistentes; tests de fallo inyectado verdes.

## P2 — Funciones de gestión de particiones

1. **Formatear una partición con sistema de archivos** (L): NTFS/FAT32/exFAT sobre una partición (crear FS, etiqueta, formateo rápido/completo). Base implementada en Rust con `fmifs.dll!FormatEx` (cargado dinámicamente) y probada sobre VHD; pendiente de esta fase:
   - **Desbloqueo/reintento de volúmenes en uso** (M): implementado (reintentos con backoff tras fallos de bloqueo, intento de lock/dismount y opción explícita de desmontaje forzado `mkfs --force-dismount` / checkbox UI; error claro si sigue bloqueado).
   - **Cierre coordinado de handles (online)** (M): implementado con Restart Manager (`RmStartSession`/`RmGetList`/`RmShutdown`) alimentado por enumeración de handles abiertos del volumen en un proceso auxiliar aislado (así un handle problemático no bloquea al formateador), con espera acotada a que se liberen y `mkfs --close-handles` / checkbox UI. Cubre aplicaciones de usuario en la sesión; handles protegidos del kernel/antivirus o del volumen del sistema derivan a P6 (se resuelven por reintento cuando son transitorios).
   - **Asignación manual de letra de unidad** (M): implementado (partwin letter, comando Tauri y botón **Letra**; asignar/cambiar/quitar con validación de conflictos y rollback de letra anterior).
2. **Editar propiedades de partición** (M): implementado cambio de tipo GPT/MBR, nombre, atributos GPT (hexadecimal sin pérdida de precisión en la UI), flag activa MBR, ocultar/mostrar (`partwin edit --hide|--show`, checkbox UI: atributo GPT 62 o variante oculta MBR emparejada con rechazo si no existe), edición de etiqueta de volumen montado (`partwin label`, botón **Etiqueta** de la UI vía `SetVolumeLabelW`, con `--dry-run`) y selector de alineación (1 MiB/4K) al crear. Probado en VHD con NTFS montado: cambio de etiqueta, ocultar/mostrar MBR y atributo GPT conservando los datos.
3. **Conversión MBR ↔ GPT** (XL): implementada en `partwin convert --scheme gpt|mbr` (con `--dry-run`), servicio, comando Tauri y botón **Convertir a GPT/MBR** en la UI, con escrituras journalizadas. Conserva offsets, tamaños, tipos compatibles y flag de arranque (activa ↔ *legacy BIOS bootable*; ESP→0xEF activa); valida MBR protector, encabezado/tabla GPT de respaldo y firmas; bloquea GPT con >4 particiones, MBR con extendidas, tipos sin equivalente, particiones que invaden áreas reservadas de GPT y discos fuera del límite LBA32 de MBR. Probada en VHD con volumen NTFS montado y datos (ida y vuelta, más rechazo seguro de casos límite y rollback sobre imagen).
4. **Particiones extendidas/lógicas MBR (EBR)** (XL): implementado parseo/escritura de la cadena de EBR, creación de contenedor extendido (`0x0F`/`0x05`/`0x85`), creación de lógicas (`--logical`, numeración 5+), edición de tipo, redimensionado, movimiento con reubicación de datos y metadatos (con recuperación crash-safe del move), eliminación y visualización en CLI/UI. En resize online se resuelve el número de partición de Windows con `IOCTL_DISK_GET_DRIVE_LAYOUT_EX`. La conversión a GPT de discos con extendidas sigue rechazándose de forma segura. Probado en VHD con NTFS montado (mkfs, resize shrink/grow, move y borrado conservando datos).
5. **Gestión de letras de unidad** (M): asignar/cambiar/liberar letras de volúmenes montados vía mount manager de Windows (`\DosDevices\X:`/`SetVolumeMountPoint` o APIs equivalentes), integrándolo con formateo y edición de particiones; para volúmenes del sistema o bloqueados, pasa a P6.

Criterio de salida: crear partición + formatear + etiqueta + letra desde UI/CLI en VHD, verificar con Windows; reformatear un volumen en uso con mensaje claro o desbloqueo exitoso; conversión MBR↔GPT probada en VHD con datos y rechazo seguro de casos límite.

## P3 — Usabilidad UI/CLI

1. **Cola de operaciones y “Aplicar todo”** (L): implementada en core (`plan.rs`: `PlanOperation`, `CancelToken`, `execute_plan`), servicio físico y UI por disco con vista previa de pasos, quitar/descartar, confirmación y aplicación transaccional. Rollback de tabla vía journal y de datos sobrescritos por movimientos mediante journal de deshacer; progreso por chunk vía evento Tauri `plan-progress`, barra de progreso y botón **Cancelar plan** (`cancel_plan`), con cancelación segura entre chunks que restaura los datos. Probado en tests core: rollback de plan fallido, restauración de datos tras movimiento completado y cancelación a mitad de copia con progreso verificado.
2. **Diálogos de operación completos** (M): selector de tipo GPT/MBR (incluye tipo GPT al crear y tipo MBR extendida/lógica), alineación, letra de unidad, etiqueta de volumen, ocultar/mostrar, checkbox de resize solo-tabla en imágenes, mensajes de error localizados y ayuda contextual; avisos de recuperación de journals al refrescar.
3. **CLI para automatización** (M): `list --json`, `--dry-run`, `recover`, `--table-only`, `--yes` y códigos de salida documentados en README (0 éxito, 1 error de operación/validación, 2 error de argumentos).
4. **Imágenes de disco en la UI** (S–M): botón **Abrir imagen...** con diálogo nativo; listado y operaciones de tabla (formatear, crear/eliminar/editar/mover, resize solo-tabla, convertir MBR↔GPT, cola transaccional) sin administrador; acciones de volumen montado deshabilitadas.

Criterio de salida: tarea larga con barra de progreso y cancelación; cola de dos operaciones con rollback verificado.

## P4 — Profundidad de sistemas de archivos

1. **Extender FAT/allocation bitmap para ampliar más allá del slack** (XL): implementado para FAT12/FAT16/FAT32 y exFAT.
   - FAT12/16/32: `grow_fat_partition`/`extend_fat_tables_and_shift_data` calculan iterativamente el nuevo tamaño de FAT, desplazan la región de datos y el directorio raíz fijo (FAT12/16) hacia adelante con un plan redo persistido por chunks (`grow_plan`: staging CRC por chunk, copia de atrás hacia adelante, reanudación tras corte y offsets no alineados al sector físico), reescriben las copias FAT extendidas con entradas nuevas en cero mediante journal por chunks (sin journalizar toda la región de datos), actualizan tamaño de FAT/total de sectores en boot y backup boot FAT32, FSInfo y verifican el backup; si falla la fase de metadatos, compensan el tamaño de partición salvo que quede un plan pendiente que se reanuda en la próxima recuperación. Probado en VHD: FAT32 64M→128M (archivo previo de 4MB con hash intacto y archivo nuevo de 16MB), FAT16 24M→30M (FAT16 real con extensión de FAT, directorio raíz y datos desplazados, archivo previo intacto y archivo nuevo de 4MB), y test de imagen FAT16 (4085→6000 clusters, FAT de 16→24 sectores).
   - exFAT: al superar la capacidad de la FAT o de la allocation bitmap se calcula la nueva geometría (FAT y `ClusterHeapOffset` alineado al cluster), se desplaza el cluster heap con el mismo plan redo, se extiende la FAT con ceros, se encadena y asigna un cluster nuevo a la allocation bitmap, se actualizan `ClusterCount`/`VolumeLength`/`FatLength`/`ClusterHeapOffset` en boot primario y de respaldo con sus checksums, y se verifican la cadena de la bitmap y el byte parcial de bits. Soporte TexFAT (NumberOfFats=2): valida que existan exactamente dos allocation bitmaps (id 0 y 1), usa la FAT activa según `VolumeFlags.ActiveFat` para recorrer cadenas y consultar clusters libres, actualiza la FAT activa (copiando la segunda FAT si crece) y extiende ambas bitmaps con clusters distintos marcando todos los nuevos clusters asignados en ambas; la FAT/bitmap inactiva se trata como obsoleta según la especificación. Probado en VHD exFAT 64M→128M (FAT, cluster heap y allocation bitmap extendidos, archivo previo de 4MB con hash intacto y archivo nuevo de 16MB escrito después) y con tests de imagen exFAT: extensión single-FAT con recuperación de plan parcial y TexFAT con ActiveFat 0 y 1 (FAT activa, segunda FAT desplazada, ambas bitmaps extendidas y datos preservados).
2. **Shrink con reubicación de archivos/clusters** (XL): implementado parcialmente en `fs::relocate`: antes de reducir evacúa clusters asignados en la cola del volumen con `FSCTL_GET_VOLUME_BITMAP` + `FSCTL_GET_RETRIEVAL_POINTERS` + `FSCTL_MOVE_FILE` sobre el volumen montado. NTFS y exFAT mueven extents por tramos en huecos libres; ambos verifican el bitmap final y fallan de forma segura si quedan clusters asignados (metadatos/archivos inaccesibles). Se corrigió un error de un cluster en el límite NTFS: el último cluster del volumen está reservado para el backup boot, por lo que `keep_lcn` debe ser `new_size/cluster_size - 1`; con el límite anterior un extent que terminaba justo en el borde dejaba ese cluster asignado y `ShrinkCommit` devolvía acceso denegado (erróneamente atribuido a los movimientos parciales). Probado en VHD: NTFS 64M→32M con archivo al final reubicado y hash intacto; exFAT 64M→32M con archivo de 20MB parcialmente fuera del nuevo límite, hash intacto. Reubicación raw FAT12/16/32 implementada en `fs::fat_relocate`: plan persistido con pares origen→destino, copia de datos a clusters libres bajos, transformación de ambas copias FAT (12 bits empaquetados, 16 y 32 bits con palabra alta), actualización de entradas de directorio (`.`/`..`, subdirectorios, nombres largos LFN, `root_cluster` si se mueve) y FSInfo con recuento libre exacto, más recuperación tras corte (estado comprometido/pendiente/obsoleto). Probado en VHD con hashes intactos y escritura de archivos nuevos tras el shrink: FAT12 4M→3M (1MB borrado+2.5MB reubicado), FAT16 64M→48M (25MB borrado+30MB reubicado) y FAT32 128M→72M (45MB borrado+55MB reubicado más subdirectorio con nombre largo en la cola). Los movimientos parciales NTFS quedaron habilitados al corregir el cálculo del límite de clusters; en un volumen fragmentado con archivo en la cola se mueve cada tramo a distintos huecos libres sin requerir compactación previa de extents completos. Probado en VHD NTFS 64M→48M (24 archivos de 1MB, 12 borrados para fragmentar el espacio libre, archivo de 12MB en la cola): hash intacto y archivo nuevo escrito; también regresión 64M→44M con archivo de 16MB y prueba con el archivo de la cola marcado solo lectura. Hardening NTFS: preflight de espacio libre total antes de mover, habilitación de `SeBackupPrivilege`/`SeRestorePrivilege`, apertura con `FILE_FLAG_BACKUP_SEMANTICS` y compartir borrado, reintentos acotados, limpieza/restauración temporal del atributo de solo lectura y manejo de `ERROR_HANDLE_EOF` en archivos vacíos. P4.2 completo.
3. **FAT12 resize** (M): implementado shrink/grow dentro del slack/capacidad existente (lectura de entradas FAT12 empaquetadas de 12 bits para verificar clusters libres, actualización de total de sectores y rechazo seguro de cambios de tipo FAT). Probado en VHD con volumen FAT12 montado (shrink 4M→3M, grow 3M→4M conservando archivo, rechazo de grow a 6M por cambio FAT12→FAT16).
4. **Soporte adicional**: detección y rechazo seguro de ReFS/BitLocker/ext/desconocidos ya implementado en `fs::detect_partition` y validaciones de resize/format; soporte real de resize/clonado ReFS o BitLocker queda como XL según demanda.
5. **Preservar letra de unidad al mover particiones MBR** (M–L): implementado en `service::move_physical_partition` y en planes de la cola (`apply_physical_plan`): captura la letra original, espera el volumen reubicado y reasigna con `SetVolumeMountPoint`; probado en VHD moviendo volúmenes FAT12 y NTFS montados conservando letra y datos.

6. **Conversión automática de tipo FAT al cruzar umbrales** (XL): implementada en `fs::fat_convert` e integrada en `grow_fat_partition`/`grow_convert_fat_partition` y `shrink_convert_fat_partition`.
   - Hacia arriba: al superar el umbral calcula geometría destino (reservados FAT32=32, FAT y directorio raíz), valida mínimo de clusters y clusters nuevos para la cadena raíz FAT32, desplaza datos con `grow_plan` (`PlanKind::FatConvert`, copia de atrás hacia adelante, reanudable), convierte entradas FAT al nuevo ancho (FAT12 empaquetada → FAT16/FAT32, EOC/dañados normalizados), migra la raíz fija a cadena de clusters en FAT32 y actualiza boot/respaldo/FSInfo.
   - Hacia abajo: al reducir por debajo del umbral (FAT32→FAT16/FAT12 o FAT16→FAT12) reubica primero la cola con `fat_relocate`, desplaza datos (y raíz fija en FAT16→FAT12) hacia atrás con copia en sentido inverso (`copy_from_end=false`), migra la raíz FAT32 a raíz fija liberando sus clusters, convierte entradas FAT al ancho menor y actualiza boot/FAT; los metadatos destino se preparan antes del desplazamiento en un sidecar con CRC para recuperación. Si la tabla no se puede reducir al final, el sistema de archivos ya reducido es válido y un reintento con el mismo tamaño completa solo la tabla.
   - Probado con tests de imagen (FAT12→FAT16, FAT16→FAT32, FAT16→FAT12, FAT32→FAT16, recuperación parcial con plan/sidecar, rechazo de tamaños insuficientes) y en VHD con hashes intactos y archivos nuevos: FAT16 64M→128M a FAT32; FAT12 4M→16M a FAT16; FAT32 128M→48M a FAT16 (con subdirectorio y nombre largo); FAT16 24M→2M a FAT12.

## P5 — Clonado, migración y backup

1. **Copiar/clonar partición** (L): origen → espacio libre o destino con verificación de checksums, fixups de FS/boot, reutilizando el motor de copia y el journal redo.
2. **Clonar disco / migrar a otro disco** (XL): copiar tabla y particiones, manejar discos de distinto tamaño, actualizar firmas/identificadores, BCD/arranque en Windows (posiblemente con soporte de agente/BCD tools), verificar arrancabilidad.
3. **Backup/restore de particiones o imágenes de disco** (XL): formato propio o compatibilidad con imágenes sector a sector; compresión opcional.

Criterio de salida: clonar un VHD con NTFS/FAT/exFAT y arrancarlo/verificarlo; migración de disco con datos verificados por checksum.

## P6 — Agente offline para particiones del sistema

1. **Servicio/agente de arranque** (XL): cola persistente de operaciones offline, programación de reinicio, entorno WinPE/USB con binario nativo pequeño (`partwin-agent`), comunicación de progreso y recuperación ante cortes.
2. **Operaciones sobre disco del sistema** (XL): resize/move/clonado de particiones bloqueadas, con VSS para copias consistentes y manejo de BitLocker (desbloqueo/suspensión) como fase posterior.
3. **Desbloqueo/desmontaje forzado offline** (L): formateo/reformateo y cambio de metadatos de volúmenes que Windows no permite bloquear/desmontar online (volumen del sistema/boot, handles del kernel o de servicios que no se pueden cerrar coordinadamente), ejecutados desde el agente WinPE o programando la operación para el próximo arranque.

Criterio de salida: operación programada sobre partición del sistema en VHD/VM arrancada desde WinPE, con journal y rollback verificados.

## P7 — Distribución y calidad de producto

1. **Empaquetado release de Tauri** (M): instalador MSI/NSIS, iconos propios, firma de código, versión y changelog.
2. **Documentación de usuario** (M): guía de la CLI/UI, escenarios de recuperación, advertencias de seguridad y matriz de compatibilidad.
3. **Observabilidad y soporte** (M): logs opcionales, exportación de diagnóstico, tests de hardware real y pruebas de regresión por versión.

## No objetivos por ahora

- Volúmenes dinámicos de Windows y Storage Spaces.
- Soporte completo de ReFS/BitLocker/Linux más allá de detección y rechazo seguro.
- Recuperación de particiones borradas o borrado seguro (se evaluará como módulo separado).

## Regla transversal

Toda fase debe mantener: operaciones destructivas con confirmación explícita, journal y rollback o compensación documentada, tests sobre imagen/VHD y actualización del README/estado.
