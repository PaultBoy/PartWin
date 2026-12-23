param(
    [string]$AgentPath = (Join-Path $PSScriptRoot "..\..\target\release\partwin-agent.exe"),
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
        $makeMedia = Join-Path (Split-Path $root -Parent) "makewinpemedia.cmd"
        break
    }
}
if (-not $copype) {
    throw "No se encontró Windows ADK/WinPE (copype.cmd). Instalá el Windows ADK y el complemento Windows PE para la versión de Windows."
}
if (-not (Test-Path $AgentPath)) {
    throw "No se encontró partwin-agent.exe en $AgentPath. Compilalo con: cargo build --release -p partwin-agent"
}

$mediaDir = Join-Path $WorkDir "media"
if (Test-Path $WorkDir) {
    Remove-Item $WorkDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

Write-Host "Copiando archivos base de WinPE..."
& $copype amd64 $mediaDir
if ($LASTEXITCODE -ne 0) {
    throw "copype falló con código $LASTEXITCODE"
}

$system32 = Join-Path $mediaDir "Windows\System32"
Copy-Item $AgentPath (Join-Path $system32 "partwin-agent.exe") -Force
Copy-Item $AgentPath (Join-Path $mediaDir "partwin-agent.exe") -Force

$startnet = @"
@echo off
wpeinit
set QUEUE=
for %%d in (C D E F G H I J K L M N O P Q R S T U V W Y Z) do (
  if exist "%%d:\ProgramData\PartWin\offline\queue.json" (
    set QUEUE=%%d:\ProgramData\PartWin\offline\queue.json
    goto found
  )
)
:found
if "%QUEUE%"=="" (
  echo No se encontró ProgramData\PartWin\offline\queue.json en ninguna unidad.
  echo Ejecutá partwin offline add-... desde Windows antes de arrancar WinPE.
) else (
  echo Ejecutando cola offline: %QUEUE%
  partwin-agent.exe --queue "%QUEUE%" --log "%%~dpQUEUEagent.log"
  echo Código de salida del agente: %ERRORLEVEL%
)
"@
Set-Content (Join-Path $system32 "startnet.cmd") -Value $startnet -Encoding ASCII

if ($ShutdownCommand) {
    Add-Content (Join-Path $system32 "startnet.cmd") -Value $ShutdownCommand -Encoding ASCII
}

Write-Host "Generando imagen ISO en $IsoPath..."
& $makeMedia /ISO $mediaDir $IsoPath
if ($LASTEXITCODE -ne 0) {
    throw "MakeWinPEMedia falló con código $LASTEXITCODE"
}
Write-Host "Listo: $IsoPath"
