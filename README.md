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

- Lectura de discos físicos (GPT/MBR), comando `partwin list` y UI Tauri básica.
- Motor de operaciones probado sobre imágenes de disco (`ImageDevice`): formateo GPT/MBR, creación, eliminación, redimensionado y movimiento de particiones, con journal de escritura y recuperación (`WriteSession`, `recover_journal`).
- Pendiente: escritura sobre discos físicos con bloqueo/desmontaje de volúmenes, redimensionado a nivel de sistema de archivos, actualización de los campos de arranque de los sistemas de archivos al mover particiones, recuperación redo para movimientos con solapamiento y exposición de las operaciones en CLI/UI.

## Arquitectura

- `crates/partwin-core`:
  - `disk`: enumeración de discos físicos mediante Win32 (`CreateFileW` + `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`) y parseo de tablas GPT/MBR.
  - `block`: abstracción de dispositivo por sectores (`BlockDevice`) e implementación sobre archivos de imagen (`ImageDevice`).
  - `journal`: write-ahead journal con rollback automático al soltar la sesión y recuperación tras un cierre inesperado.
  - `engine`: operaciones sobre particiones (crear, eliminar, redimensionar, mover) con validación de invariantes antes de cada escritura.
  - `partition`: modelos y serialización de GPT y MBR.
- `crates/partwin-cli`: utilidades de línea de comandos (`partwin list`).
- `apps/desktop`: interfaz de escritorio Tauri 2 + React + TypeScript. Consume `partwin-core` a través de comandos Tauri.

## Desarrollo

```sh
cargo test
cargo run -p partwin-cli -- list
```

La lectura de discos físicos requiere ejecutar como administrador.

## Licencia

[MIT](LICENSE)
