# Proceso de release de PartWin

Este documento describe cómo se versiona, empaqueta, firma y valida una release de PartWin.

## Versión y changelog

La versión se mantiene sincronizada en:

- `Cargo.toml` (`[workspace].package.version`)
- `apps/desktop/src-tauri/tauri.conf.json` (`version`)
- `apps/desktop/package.json` y `apps/desktop/package-lock.json`

`CHANGELOG.md` sigue Keep a Changelog y debe tener una sección `[versión]` para la versión actual. `scripts/release.ps1` falla si alguna de estas versiones no coincide o falta la sección del changelog. Para una release con tag, el tag debe ser `v<versión>` (por ejemplo `v0.2.0`).

## Build local de release

Requisitos: Rust stable con MSVC, Node.js/npm, y (la primera vez) acceso a internet para que Tauri descargue NSIS. WebView2 ya suele estar instalado en Windows 10/11.

```powershell
pwsh ./scripts/release.ps1
```

Flags útiles:

- `-SkipTests`: omite `cargo test` y `cargo clippy` (ideal si ya corriste el CI).
- `-SkipDesktop`: no compila Tauri ni instaladores (solo CLI/agente).
- `-SkipPortable`: no arma los zips portables.
- `-SkipWinpe`: no genera la ISO WinPE autoarrancable (por defecto se genera si Windows ADK + WinPE add-on están instalados).
- `-CertificateThumbprint <SHA1>`: firma con un certificado instalado en `Cert:\CurrentUser\My` o `Cert:\LocalMachine\My`.
- `-ExpectedTag v0.2.0`: valida que el tag coincida con la versión actual (usado por el workflow de release).

El script ejecuta por defecto las pruebas y el lint, compila `partwin.exe`, `partwin-agent.exe`, `partwin-winpe-ui.exe` y la app Tauri con `npm run tauri build`, recolecta los artefactos y genera `SHA256SUMS.txt`.

### Artefactos generados

En `release-artifacts/v<versión>/` (ignorado por Git):

- Instalador NSIS unificado: `PartWin_<versión>_x64-setup.exe` (un solo archivo para todos los idiomas; NSIS elige español o inglés según el idioma de la interfaz de Windows y la aplicación detecta el idioma del sistema al iniciar)
- Imagen WinPE autoarrancable: `PartWin_<versión>_x64_WinPE.iso` (incluye `partwin-winpe-ui.exe` con interfaz gráfica Win32 nativa y operaciones de discos físicos equivalentes a la app de escritorio, rollback transaccional del plan encolado y reparación de BCD/arranque, `partwin-agent.exe` y `partwin.exe`; `startnet.cmd` ejecuta `wpeinit` y, si no hay cola offline, autoarranca la GUI, o si existe la cola ejecuta el agente desatendido; al terminar reinicia)
- `partwin-cli-<versión>-win-x64.zip`
- `partwin-agent-<versión>-win-x64.zip`
- `partwin-winpe-scripts-<versión>.zip`
- `SHA256SUMS.txt` con SHA-256 en minúsculas de cada artefacto
- `README.md`, `LICENSE`, `CHANGELOG.md`

El instalador incluye iconos propios generados desde `apps/desktop/src-tauri/app-icon.svg` con `npm run tauri -- icon src-tauri/app-icon.svg`; el bundle usa `publisher: PaultBoy`, licencia MIT, categoría Utility y descripciones en español. El bundle se configura solo con objetivo NSIS (`bundle.targets: ["nsis"]`) para no generar instaladores MSI separados por idioma.

## Firma de código

Por defecto los artefactos salen **sin firma Authenticode** (Tauri no firma si no hay certificado). Para firmar:

1. Importá tu certificado de firma de código (con clave privada) en `CurrentUser\My` o `LocalMachine\My` del equipo de build.
2. Ejecutá `./scripts/release.ps1 -CertificateThumbprint <huella>`. El script pasa un `--config` temporal a Tauri con `bundle.windows.certificateThumbprint`, `digestAlgorithm: sha256` y timestamp `http://timestamp.digicert.com`, y firma también `partwin.exe`/`partwin-agent.exe` con `Set-AuthenticodeSignature`.
3. Verificá la firma con `Get-AuthenticodeSignature` o `signtool verify /pa`.

En GitHub Actions, el workflow `.github/workflows/release.yml` importa automáticamente un `.pfx` si existen los secretos:

- `WINDOWS_CERTIFICATE`: contenido base64 del archivo `.pfx`
- `WINDOWS_CERTIFICATE_PASSWORD`: contraseña del `.pfx`

Si no existen los secretos, el workflow genera una release sin firma. Para publicar una release desde un tag:

```powershell
git tag v0.2.0
git push origin v0.2.0
```

El workflow instala Windows ADK y WinPE add-on con Chocolatey, corre pruebas/lint y el build con `-ExpectedTag` (incluida la ISO WinPE), sube los artefactos y publica una GitHub Release con `CHANGELOG.md` como notas. También se puede ejecutar manualmente con `workflow_dispatch` (solo sube artefactos, sin publicar release).

## Observabilidad y diagnóstico

- La CLI admite `--log-file PATH` (global) para registrar inicio, resultado y errores; los valores de `--recovery-password` se redactan.
- `partwin-agent` admite `--log PATH` y guarda logs/progreso de la cola.
- `partwin diagnose --output PATH [--include-logs] [--json] [--queue PATH]` y el botón **Diagnóstico...** de la UI generan un informe JSON con versión, entorno, discos, cola offline, BitLocker, journals pendientes, herramientas y logs recientes (cola offline, `ProgramData\PartWin\offline`, `ProgramData\PartWin\winpe`, `%LOCALAPPDATA%\PartWin\logs`).
- El informe no incluye contraseñas de recuperación ni claves; conviene revisar rutas antes de compartirlo públicamente.

## Pruebas de hardware real y regresión

- `./scripts/release.ps1` ejecuta `cargo test`, `cargo clippy --all-targets -- -D warnings` y `cargo clippy -p partwin-desktop -- -D warnings`; el CI (`.github/workflows/ci.yml`) hace lo mismo más `npm run build` y un smoke test de `partwin diagnose`.
- `scripts/hardware-smoke.ps1` ejecuta una pasada **de solo lectura** sobre el equipo real: versión, `list --json`, `diagnose --output ... --include-logs` y `bitlocker status --volume C:`. Guarda `discos.json`, `diagnostico.json` y `hardware-smoke.log` en `%LOCALAPPDATA%\PartWin\diagnostics\hardware-smoke` (configurable con `-OutputDir`).

```powershell
pwsh ./scripts/hardware-smoke.ps1
```

- Tests en vivo (requieren administrador y crean/borran solo sus propios artefactos temporales; no ejecutar `suspend` de BitLocker sin planificar el arranque):

```powershell
cargo test -p partwin-core vss_ -- --ignored --test-threads=1
cargo test -p partwin-core bitlocker_live_queries_system_volume -- --ignored
```

  Los tests de disco físico requieren `PARTWIN_TEST_DISK` apuntando a un disco/VHD de prueba y proceso elevado; no los ejecutes contra discos con datos.

- Checklist manual sugerida para una release en hardware real: smoke script, `cargo test`, validación de instaladores en una VM Windows limpia, prueba de actualización/desinstalación, verificación de `SHA256SUMS.txt` y (si aplica) firma de código.
