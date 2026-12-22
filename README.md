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

## Arquitectura

- `crates/partwin-core`: motor de disco y particiones. Expone la enumeración de discos y el parseo de tablas GPT/MBR; aquí vivirán las operaciones sobre disco y el journal de rollback.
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
