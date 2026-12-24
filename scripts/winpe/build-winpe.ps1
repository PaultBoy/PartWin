param(
    [string]$AgentPath = (Join-Path $PSScriptRoot "..\..\target\release\partwin-agent.exe"),
    [string]$CliPath = (Join-Path $PSScriptRoot "..\..\target\release\partwin.exe"),
    [string]$UiPath = (Join-Path $PSScriptRoot "..\..\target\release\partwin-winpe-ui.exe"),
    [string]$WorkDir = (Join-Path $env:TEMP "PartWinWinPE"),
    [string]$IsoPath = (Join-Path $PSScriptRoot "..\..\partwin-winpe.iso"),
    [string]$ShutdownCommand = "wpeutil reboot"
)

$ErrorActionPreference = "Stop"

$adkRoots = @(
    "C:\Program Files (x86)\Windows Kits\10\Assessment and Deployment Kit\Windows Preinstallation Environment",
    "C:\Program Files\Windows Kits\10\Assessment and Deployment Kit\Windows Preinstallation Environment"
)
$copype = $null
$makeMedia = $null
foreach ($root in $adkRoots) {
    $candidate = Join-Path $root "copype.cmd"
    if (Test-Path $candidate) {
        $copype = $candidate
        $makeMedia = Join-Path $root "MakeWinPEMedia.cmd"
        break
    }
}
if (-not $copype) {
    throw "No se encontró Windows ADK/WinPE (copype.cmd). Instalá el Windows ADK y el complemento Windows PE para la versión de Windows."
}
if (-not (Test-Path $AgentPath)) {
    throw "No se encontró partwin-agent.exe en $AgentPath. Compilalo con: cargo build --release -p partwin-agent"
}
$agentText = [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes($AgentPath))
if ($agentText -match 'vcruntime140\.dll|api-ms-win-crt-') {
    throw "partwin-agent.exe depende de la CRT dinámica, que WinPE no incluye. Recompilalo con: cargo build --release -p partwin-agent (usa .cargo/config.toml con crt-static)."
}
$includeCli = $CliPath -and (Test-Path $CliPath)
if ($PSBoundParameters.ContainsKey("CliPath") -and -not $includeCli) {
    throw "No se encontró partwin.exe en $CliPath. Compilalo con: cargo build --release -p partwin-cli"
}
if (-not $includeCli) {
    Write-Warning "No se encontró partwin.exe en $CliPath; la ISO incluirá solo partwin-agent.exe."
}
$includeUi = $UiPath -and (Test-Path $UiPath)
if ($PSBoundParameters.ContainsKey("UiPath") -and -not $includeUi) {
    throw "No se encontró partwin-winpe-ui.exe en $UiPath. Compilalo con: cargo build --release -p partwin-winpe-ui"
}
if ($includeUi) {
    $uiText = [System.Text.Encoding]::ASCII.GetString([System.IO.File]::ReadAllBytes($UiPath))
    if ($uiText -match 'vcruntime140\.dll|api-ms-win-crt-') {
        throw "partwin-winpe-ui.exe depende de la CRT dinámica, que WinPE no incluye. Recompilalo con: cargo build --release -p partwin-winpe-ui (usa .cargo/config.toml con crt-static)."
    }
} else {
    Write-Warning "No se encontró partwin-winpe-ui.exe en $UiPath; la ISO arrancará sin interfaz gráfica (solo agente/CLI)."
}

$adkBase = Split-Path $root -Parent
$env:WinPERoot = $root
$env:OSCDImgRoot = Join-Path $adkBase "Deployment Tools\amd64\Oscdimg"
$env:DISMRoot = Join-Path $adkBase "Deployment Tools\amd64\Dism"
if ($env:PATH -notlike "*$($env:OSCDImgRoot)*") {
    $env:PATH = "$($env:OSCDImgRoot);$env:PATH"
}

$mediaDir = Join-Path $WorkDir "media"
if (Test-Path $WorkDir) {
    Remove-Item $WorkDir -Recurse -Force
}

Write-Host "Copiando archivos base de WinPE..."
& $copype amd64 $WorkDir
if ($LASTEXITCODE -ne 0) {
    throw "copype falló con código $LASTEXITCODE"
}

$mountDir = Join-Path $WorkDir "mount"
New-Item -ItemType Directory -Force -Path $mountDir | Out-Null
$bootWim = Join-Path $mediaDir "sources\boot.wim"
$dism = Join-Path $env:DISMRoot "dism.exe"
Write-Host "Montando boot.wim..."
& $dism "/Mount-Image" "/ImageFile:$bootWim" "/Index:1" "/MountDir:$mountDir"
if ($LASTEXITCODE -ne 0) {
    throw "DISM no pudo montar boot.wim (código $LASTEXITCODE)"
}
try {
    $system32 = Join-Path $mountDir "Windows\System32"
    Copy-Item $AgentPath (Join-Path $system32 "partwin-agent.exe") -Force
    Copy-Item $AgentPath (Join-Path $mountDir "partwin-agent.exe") -Force
    if ($includeCli) {
        Copy-Item $CliPath (Join-Path $system32 "partwin.exe") -Force
        Copy-Item $CliPath (Join-Path $mountDir "partwin.exe") -Force
    }
    if ($includeUi) {
        Copy-Item $UiPath (Join-Path $system32 "partwin-winpe-ui.exe") -Force
        Copy-Item $UiPath (Join-Path $mountDir "partwin-winpe-ui.exe") -Force
    }

    $startnet = @"
@echo off
wpeinit
set QUEUE=
set QDIR=
set TRIES=0
:retry
set /a TRIES+=1
for %%d in (C D E F G H I J K L M N O P Q R S T U V W Y Z) do (
  if exist "%%d:\ProgramData\PartWin\offline\queue.json" (
    set QUEUE=%%d:\ProgramData\PartWin\offline\queue.json
    set QDIR=%%d:\ProgramData\PartWin\offline
    goto found
  )
)
if %TRIES% GEQ 30 goto notfound
echo rescan > X:\partwin-wait.txt
diskpart /s X:\partwin-wait.txt >nul 2>&1
goto retry
:notfound
echo No se encontró ProgramData\PartWin\offline\queue.json en ninguna unidad.
if exist "%SystemRoot%\System32\partwin-winpe-ui.exe" (
  echo Iniciando la interfaz gráfica de PartWin...
  "%SystemRoot%\System32\partwin-winpe-ui.exe"
) else (
  echo Ejecutá partwin offline add-... desde Windows antes de arrancar WinPE.
)
goto done
:found
echo Ejecutando cola offline: %QUEUE%
"%SystemRoot%\System32\partwin-agent.exe" --queue "%QUEUE%" --log "%QDIR%\agent.log" > "%QDIR%\agent-console.log" 2>&1
echo Código de salida del agente: %ERRORLEVEL%
:done
"@
    Set-Content (Join-Path $system32 "startnet.cmd") -Value $startnet -Encoding ASCII
    if ($ShutdownCommand) {
        Add-Content (Join-Path $system32 "startnet.cmd") -Value $ShutdownCommand -Encoding ASCII
    }
} catch {
    & $dism "/Unmount-Image" "/MountDir:$mountDir" "/Discard" | Out-Null
    throw
}
Write-Host "Desmontando boot.wim..."
& $dism "/Unmount-Image" "/MountDir:$mountDir" "/Commit"
if ($LASTEXITCODE -ne 0) {
    throw "DISM no pudo desmontar boot.wim (código $LASTEXITCODE)"
}
Copy-Item $AgentPath (Join-Path $mediaDir "partwin-agent.exe") -Force
if ($includeCli) {
    Copy-Item $CliPath (Join-Path $mediaDir "partwin.exe") -Force
}
if ($includeUi) {
    Copy-Item $UiPath (Join-Path $mediaDir "partwin-winpe-ui.exe") -Force
}

Write-Host "Generando imagen ISO en $IsoPath..."
# oscdimg escribe el progreso por stderr; con ErrorActionPreference=Stop
# PowerShell lo trata como error terminal aunque la creación continúe.
$previousErrorAction = $ErrorActionPreference
$ErrorActionPreference = "Continue"
try {
    & $makeMedia /ISO /f $WorkDir $IsoPath
    $mediaExit = $LASTEXITCODE
} finally {
    $ErrorActionPreference = $previousErrorAction
}
if ($mediaExit -ne 0) {
    throw "MakeWinPEMedia falló con código $mediaExit"
}
$outputDir = Split-Path $IsoPath -Parent
$wimOut = Join-Path $outputDir "partwin-winpe.wim"
$sdiOut = Join-Path $outputDir "partwin-boot.sdi"
Copy-Item (Join-Path $mediaDir "sources\boot.wim") $wimOut -Force
Copy-Item (Join-Path $mediaDir "Boot\boot.sdi") $sdiOut -Force
Write-Host "Listo: $IsoPath"
Write-Host "WIM para arranque programado: $wimOut"
Write-Host "SDI para arranque programado: $sdiOut"
