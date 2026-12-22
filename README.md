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
- Capa de escritura sobre discos físicos (`PhysicalDiskDevice`): acceso raw con `FILE_FLAG_NO_BUFFERING`, bloqueo y desmontaje de los volúmenes del disco antes de escribir (`FSCTL_LOCK_VOLUME`, `FSCTL_DISMOUNT_VOLUME`) y liberación al cerrar. Los discos con volúmenes en uso o del sistema se rechazan de forma segura.
- Motor de operaciones probado sobre imágenes de disco (`ImageDevice`) y sobre discos físicos virtuales (VHD): formateo GPT/MBR, creación, eliminación, redimensionado y movimiento de particiones, con journal de escritura y recuperación (`WriteSession`, `recover_journal`).
- Operaciones expuestas en la CLI (`list`, `format`, `create`, `delete`, `resize`, `move`) y en la UI de escritorio (botones por disco y por partición con diálogo de confirmación).
- Capa de sistemas de archivos: detección de NTFS/FAT/exFAT, parseo y validación del boot sector NTFS (primario y de respaldo) y redimensionado online de NTFS mediante `FSCTL_SHRINK_VOLUME`, `FSCTL_EXTEND_VOLUME` e `IOCTL_DISK_GROW_PARTITION` (con compensación si falla la actualización de la tabla). Al mover una partición NTFS se actualizan los sectores ocultos en ambos boot sectors antes de cambiar la tabla.
- Pendiente: redimensionado de FAT/exFAT, mover archivos al final del volumen durante un shrink NTFS (si el sistema de archivos rechaza el shrink se aborta sin cambios; no se reubican archivos automáticamente), fixups de FAT/exFAT al mover, conservación de la letra de unidad en movimientos de particiones MBR y recuperación redo para movimientos con solapamiento.

## Arquitectura

- `crates/partwin-core`:
  - `disk`: enumeración de discos físicos mediante Win32 (`CreateFileW` + `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`) y parseo de tablas GPT/MBR.
  - `block`: abstracción de dispositivo por sectores (`BlockDevice`) e implementación sobre archivos de imagen (`ImageDevice`).
  - `physical`: implementación de `BlockDevice` sobre discos físicos de Windows (`PhysicalDiskDevice`), con bloqueo/desmontaje de volúmenes y enumeración de volúmenes por disco.
  - `journal`: write-ahead journal con rollback automático al soltar la sesión y recuperación tras un cierre inesperado.
  - `engine`: operaciones sobre particiones (crear, eliminar, redimensionar, mover) con validación de invariantes antes de cada escritura.
  - `fs`: detección de sistemas de archivos, parseo/validación del boot sector NTFS y operaciones de redimensionado online sobre volúmenes montados.
  - `service`: operaciones de alto nivel sobre discos físicos (formateo, crear, eliminar, redimensionar con sistema de archivos, mover) con recuperación de journal y aviso de cambios a Windows.
  - `partition`: modelos y serialización de GPT y MBR.
- `crates/partwin-cli`: línea de comandos (`partwin`) para listar y operar sobre discos físicos o imágenes de disco.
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

# Las mismas operaciones sobre una imagen de disco (sin tocar discos físicos)
partwin format --image disco.img --scheme gpt --yes
partwin create --image disco.img --size 256M --name Datos --yes
partwin list --image disco.img
```

Los tamaños aceptan sufijos binarios `K`, `M`, `G` y `T` (por ejemplo `512M`, `4G`).

## Desarrollo

```sh
cargo test
cargo run -p partwin-cli -- list
```

La lectura de discos físicos requiere ejecutar como administrador.

Los tests `--ignored` de `tests/physical_disk.rs` y `tests/ntfs_disk.rs` requieren administrador y un disco scratch (por ejemplo un VHD) indicado por `PARTWIN_TEST_DISK`; son destructivos y no deben apuntarse a un disco con datos.

El redimensionado NTFS requiere un volumen NTFS montado y accesible; el shrink solo procede si Windows puede reducir el sistema de archivos sin mover datos (si hay datos al final del volumen, se aborta sin cambios).

## Licencia

[MIT](LICENSE)
