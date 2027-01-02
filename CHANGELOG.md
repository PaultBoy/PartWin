# Changelog

Todos los cambios notables de PartWin se documentan en este archivo. El formato se basa en [Keep a Changelog](https://keepachangelog.com/es-ES/1.1.0/) y el proyecto sigue [Versionado Semántico](https://semver.org/lang/es/).

## [Unreleased]

### Agregado

- `clone-disk` adapta las particiones de datos al tamaño del disco o imagen destino: excluye particiones EFI, MSR, recuperación, arranque/sistema y LDM, y distribuye la expansión o reducción según porcentajes configurables por partición en la app de escritorio y en la GUI WinPE. En MBR con particiones lógicas se conserva la geometría original.
- El clonado con redimensionado ajusta también el sistema de archivos de las particiones de datos: FAT12/16/32 crece y se reduce (con reubicación de clusters y conversión automática entre tipos FAT) y exFAT crece y se reduce si la cola está libre, actualizando los sectores de arranque al mover la partición. En destino físico, NTFS se amplía con Windows tras confirmar la tabla. La vista previa de escritorio y la validación de WinPE bloquean el clonado con un aviso claro cuando el redimensionado no puede hacerse de forma segura (reducción NTFS, ampliación NTFS sobre imágenes, reducción exFAT con clusters asignados al final o sistemas BitLocker/ReFS/ext). La reducción NTFS y la ampliación NTFS sobre imágenes siguen requiriendo usar **Redimensionar**.

## [0.3.0] - 2027-01-02

### Agregado

- La app de escritorio ejecuta clonado de disco/partición, backup, restauración y redimensionado fuera del hilo de la UI y muestra una barra de progreso con fases y bytes transferidos; el redimensionado informa progreso de reubicación de datos y la GUI WinPE también muestra avance al redimensionar.

### Cambiado

- El diálogo **Redimensionar** de escritorio incluye una barra gráfica arrastrable limitada al espacio libre contiguo de la partición, sincronizada con el campo numérico y con validación del rango máximo.
- Traducciones de la interfaz y mensajes de la aplicación pasados a español de España, sin voseo ni términos rioplatenses.

## [0.2.1] - 2026-12-31

### Corregido

- Los movimientos de particiones ahora se agregan en orden a la cola (en la app de escritorio y en la GUI WinPE) en lugar de reemplazar el movimiento anterior, permitiendo que un movimiento posterior ocupe el espacio libre liberado por uno anterior; los planes transaccionales ejecutan y revierten correctamente múltiples movimientos encadenados.

## [0.2.0] - 2026-12-24

### Cambiado

- Instalador único NSIS que elige español o inglés según el idioma de Windows (se eliminan los instaladores MSI separados por idioma); la aplicación de escritorio detecta el idioma del sistema operativo al iniciar y traduce toda la interfaz automáticamente.
- Interfaz de escritorio basada en barras proporcionales por disco con espacio libre, selección de partición y movimiento visual de particiones mediante arrastre (ajuste a 1 MiB, límites de espacio libre y cola transaccional), manteniendo los diálogos numéricos existentes.
- Reparación de BCD/arranque desde la app de escritorio (**Reparar BCD...** en cada disco físico), con partición y directorio de Windows opcionales y firmware Automático/UEFI/BIOS/Todos; los avisos de éxito de operaciones directas ahora se conservan tras actualizar la lista de discos.
- Interfaz gráfica nativa Win32 para WinPE (`partwin-winpe-ui.exe`) incluida en la ISO y autoarrancable cuando no hay cola offline: barras por disco, selección y arrastre visual de particiones, creación/eliminación/redimensionado/formateo/etiqueta/letra/conversión, edición de metadatos, clonado de partición/disco, backup/restore con selector de archivo, formateo de tabla, reparación de BCD/arranque, diagnóstico, plan transaccional con rollback igual que en escritorio para las operaciones de tabla encoladas, acciones inmediatas para el resto, cola con quitar/aplicar/progreso/cancelar y aplicación en segundo plano, UI en español/inglés según WinPE. Cubre las operaciones de discos físicos de la app de escritorio; las imágenes de disco siguen siendo exclusivas de la app de escritorio. Si existe `ProgramData\PartWin\offline\queue.json`, WinPE mantiene el flujo desatendido con `partwin-agent`.

## [0.1.0] - 2026-12-24

Primera versión pública. Incluye:

### Añadido

- Núcleo Rust con lectura/escritura de discos físicos e imágenes, tablas GPT/MBR (incluidas particiones extendidas/lógicas MBR), journalizar de escritura y recuperación tras corte.
- Operaciones de particiones: formatear tabla, crear/eliminar, redimensionar, mover con reubicación de datos, editar metadatos, etiqueta, letras de unidad, conversión MBR/GPT y formateo NTFS/FAT12/FAT16/FAT32/exFAT.
- Soporte profundo de NTFS, FAT12/FAT16/FAT32 y exFAT: shrink/grow con reubicación de clusters y conversión automática entre tipos FAT.
- Clonado de partición y de disco completo (con preservación o regeneración de identificadores), backup/restore `PWBACK02` comprimido o sin comprimir con verificación SHA-256 y planes reanudables.
- Copias en caliente con VSS (`Win32_ShadowCopy`) para particiones y discos del sistema, con lectura sin búfer coherente y verificación de clones basada en los bytes copiados.
- Agente offline (`partwin-agent`), cola persistente (`partwin offline`), scripts de compilación WinPE y programación del arranque WinPE (`partwin boot-winpe`), validado en VM BIOS y UEFI.
- Reparación de BCD con `bcdboot` (`partwin repair-boot`) y gestión de BitLocker (`status`, `suspend`, `resume`, `unlock`, `lock`), incluida la suspensión real del volumen del sistema y auto-reactivación desde el agente.
- CLI completa con `--dry-run`, `list --json`, recuperación de journals, diagnóstico exportable (`partwin diagnose`) y log opcional (`--log-file`).
- Aplicación de escritorio Tauri 2 + React con cola de operaciones, cancelación, progreso, imágenes de disco, backup/restore y exportación de diagnóstico.
- Empaquetado release: iconos propios, instaladores MSI y NSIS, imagen WinPE autoarrancable (`PartWin_0.1.0_x64_WinPE.iso`), artefactos portables, changelog y workflow de release.

[0.3.0]: https://github.com/PaultBoy/PartWin/releases/tag/v0.3.0
[0.2.1]: https://github.com/PaultBoy/PartWin/releases/tag/v0.2.1
[0.2.0]: https://github.com/PaultBoy/PartWin/releases/tag/v0.2.0
[0.1.0]: https://github.com/PaultBoy/PartWin/releases/tag/v0.1.0
