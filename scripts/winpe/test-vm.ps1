param(
    [string]$IsoPath = (Join-Path $PSScriptRoot "..\..\partwin-winpe.iso"),
    [string]$ToolPath = (Join-Path $PSScriptRoot "..\..\target\debug\partwin.exe"),
    [string]$WorkDir = (Join-Path $env:TEMP "PartWinP6Vm"),
    [string]$VmName = "PartWinP6Test",
    [int]$MemoryMB = 1024,
    [int]$TimeoutMinutes = 15,
    [switch]$BuildIso,
    [switch]$KeepArtifacts
)

$ErrorActionPreference = "Stop"

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Este script requiere una consola elevada (administrador)."
}
foreach ($cmd in @("New-VM", "Get-VM", "Start-VM", "Stop-VM", "Add-VMHardDiskDrive", "Add-VMDvdDrive")) {
    if (-not (Get-Command $cmd -ErrorAction SilentlyContinue)) {
        throw "No están disponibles los cmdlets de Hyper-V ($cmd). Habilitá Hyper-V y ejecutá en un host con permisos."
    }
}
if (-not (Test-Path $ToolPath)) {
    throw "No se encontró partwin.exe en $ToolPath"
}
if ($BuildIso -or -not (Test-Path $IsoPath)) {
    & (Join-Path $PSScriptRoot "build-winpe.ps1") -IsoPath $IsoPath -ShutdownCommand "wpeutil shutdown"
    if ($LASTEXITCODE -ne 0) {
        throw "Falló la construcción de la ISO WinPE"
    }
}
if (-not (Test-Path $IsoPath)) {
    throw "No se encontró la ISO WinPE en $IsoPath; instalá Windows ADK y usá -BuildIso."
}

function Used-Letters {
    $used = @()
    foreach ($c in [char[]]([char]'A'..[char]'Z')) {
        if (Test-Path "${c}:\") { $used += $c }
    }
    try { Get-Volume | Where-Object { $_.DriveLetter } | ForEach-Object { $used += $_.DriveLetter } } catch {}
    return $used | Select-Object -Unique
}
function Find-FreeLetter {
    $used = Used-Letters
    foreach ($c in [char[]]([char]'K'..[char]'Z')) {
        if ($used -notcontains $c) { return $c }
    }
    throw "No hay letras de unidad libres"
}
function Create-Vhd([string]$path, [int]$sizeMB, [string]$type) {
    Remove-Item $path -ErrorAction SilentlyContinue
    @"
create vdisk file="$path" maximum=$sizeMB type=$type
"@ | diskpart 2>&1 | Out-Null
}
function Attach-Vhd([string]$path) {
    $before = @(Get-Disk | Select-Object -ExpandProperty Number)
    @"
select vdisk file="$path"
attach vdisk
"@ | diskpart 2>&1 | Out-Null
    $nd = $null
    for ($i = 0; $i -lt 20 -and -not $nd; $i++) {
        Start-Sleep -Milliseconds 500
        $c = @(Get-Disk | Where-Object { $before -notcontains $_.Number })
        if ($c.Count -ge 1) { $nd = $c[0] }
    }
    if (-not $nd) { throw "No se pudo adjuntar $path" }
    if ($nd.IsOffline) { Set-Disk -Number $nd.Number -IsOffline $false }
    if ($nd.IsReadOnly) { Set-Disk -Number $nd.Number -IsReadOnly $false }
    return $nd.Number
}
function Detach-Vhd([string]$path) {
    try {
        @"
select vdisk file="$path"
detach vdisk
"@ | diskpart 2>&1 | Out-Null
        Start-Sleep -Milliseconds 700
    } catch {}
}
function Run-PartWin([string[]]$toolArgs, [string]$label) {
    $out = & $ToolPath @toolArgs *>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        throw "$label falló ($LASTEXITCODE): $out"
    }
    return $out
}

$targetVhd = Join-Path $WorkDir "target.vhd"
$queueVhd = Join-Path $WorkDir "queue.vhd"
$vm = $null
$letters = @()
try {
    if (Test-Path $WorkDir) { Remove-Item $WorkDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
    Create-Vhd $targetVhd 128 fixed
    Create-Vhd $queueVhd 64 fixed

    $targetDisk = Attach-Vhd $targetVhd
    $queueDisk = Attach-Vhd $queueVhd
    $queueLetter = Find-FreeLetter
    Run-PartWin @("format", "--disk", "$targetDisk", "--scheme", "gpt", "--yes") "format target" | Out-Null
    Run-PartWin @("create", "--disk", "$targetDisk", "--size", "64M", "--yes") "create target partition" | Out-Null
    Run-PartWin @("format", "--disk", "$queueDisk", "--scheme", "mbr", "--yes") "format queue disk" | Out-Null
    Run-PartWin @("create", "--disk", "$queueDisk", "--size", "48M", "--yes") "create queue partition" | Out-Null
    Run-PartWin @("letter", "--disk", "$queueDisk", "--partition", "1", "--drive", $queueLetter, "--yes") "letter queue" | Out-Null
    Start-Sleep -Milliseconds 800
    cmd /c "format ${queueLetter}: /FS:FAT32 /Q /Y /V:WPEQ" *>&1 | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "No se pudo formatear el disco de cola" }
    Start-Sleep -Milliseconds 1000
    $offlineDir = "${queueLetter}:\ProgramData\PartWin\offline"
    New-Item -ItemType Directory -Force -Path $offlineDir | Out-Null
    $queuePath = Join-Path $offlineDir "queue.json"
    Run-PartWin @(
        "offline", "--queue", $queuePath, "--yes", "add-format",
        "--disk", "$targetDisk", "--partition", "1", "--fs", "ntfs", "--label", "WPE", "--force-dismount"
    ) "enqueue offline format" | Out-Null
    $targetInfo = (& $ToolPath list --json 2>$null | Out-String | ConvertFrom-Json) | Where-Object { $_.index -eq $targetDisk } | Select-Object -First 1
    if (-not $targetInfo) { throw "No se pudo leer la tabla del VHD objetivo" }
    Detach-Vhd $queueVhd
    Detach-Vhd $targetVhd
    $queueDisk = $null
    $targetDisk = $null

    # Generation 1 (BIOS) boots the WinPE ISO reliably without UEFI secure boot.
    $vm = New-VM -Name $VmName -MemoryStartupBytes ($MemoryMB * 1MB) -Generation 1
    Add-VMHardDiskDrive -VMName $VmName -Path $targetVhd
    Add-VMHardDiskDrive -VMName $VmName -Path $queueVhd
    Add-VMDvdDrive -VMName $VmName -Path $IsoPath
    Start-VM -Name $VmName

    $deadline = (Get-Date).AddMinutes($TimeoutMinutes)
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Seconds 5
        $state = (Get-VM -Name $VmName).State
        if ($state -eq "Off") { break }
    }
    if ((Get-VM -Name $VmName).State -ne "Off") {
        throw "La VM no se apagó en $TimeoutMinutes minutos; revisar la consola de WinPE."
    }
    # Remove the VM before reading the VHDs: while the VM still exists in
    # Hyper-V, the host can see stale cached metadata for its VHDs.
    Remove-VM -Name $VmName -Force
    $vm = $null
    Start-Sleep -Milliseconds 500
    $states = $null
    $lastDescription = "sin lectura"
    for ($attempt = 1; $attempt -le 30; $attempt++) {
        $queueDisk = Attach-Vhd $queueVhd
        $queueVolume = $null
        for ($i = 0; $i -lt 30 -and -not $queueVolume; $i++) {
            $queueVolume = [System.IO.DriveInfo]::GetDrives() | Where-Object { $_.IsReady -and $_.VolumeLabel -eq "WPEQ" } | Select-Object -First 1
            if (-not $queueVolume) { Start-Sleep -Milliseconds 400 }
        }
        if ($queueVolume) {
            $offlineDir = Join-Path $queueVolume.Name "ProgramData\PartWin\offline"
            $resultQueue = Join-Path $offlineDir "queue.json"
            $agentLogPath = Join-Path $offlineDir "agent.log"
            if (Test-Path $resultQueue) {
                $queueJson = (& $ToolPath offline --queue $resultQueue list --json 2>$null | Out-String) | ConvertFrom-Json
                $states = ($queueJson.operations | ForEach-Object { $_.state }) -join ","
                $lastDescription = "intento $attempt, estados=$states"
            }
            if ($states -eq "done") {
                Write-Host "Cola completada en el intento $attempt"
                Get-ChildItem $offlineDir -ErrorAction SilentlyContinue | ForEach-Object {
                    Write-Host "Archivo en cola: $($_.Name) ($($_.Length) bytes)"
                }
                if (Test-Path $agentLogPath) {
                    Write-Host "--- agent.log ---"
                    Get-Content $agentLogPath -Raw -ErrorAction SilentlyContinue | Write-Host
                    Write-Host "--- fin agent.log ---"
                }
                break
            }
        }
        if ($queueDisk) { Detach-Vhd $queueVhd; $queueDisk = $null }
        Start-Sleep -Seconds 2
    }
    Write-Host "Estados de la cola tras WinPE: $states"
    if ($states -ne "done") { throw "Operaciones offline incompletas: $states ($lastDescription)" }
    Detach-Vhd $queueVhd
    $queueDisk = $null

    # Verify the target partition was formatted.
    $targetDisk = Attach-Vhd $targetVhd
    $letter = Find-FreeLetter
    Run-PartWin @("letter", "--disk", "$targetDisk", "--partition", "1", "--drive", $letter, "--yes") "letter target" | Out-Null
    $vol = $null
    for ($i = 0; $i -lt 30 -and -not $vol; $i++) {
        $vol = [System.IO.DriveInfo]::GetDrives() | Where-Object { $_.IsReady -and $_.Name -eq "${letter}:\" } | Select-Object -First 1
        if (-not $vol) { Start-Sleep -Milliseconds 400 }
    }
    if (-not $vol) { throw "No se montó la partición objetivo formateada" }
    Write-Host "Volumen objetivo: $($vol.DriveFormat) etiqueta=$($vol.VolumeLabel)"
    if ($vol.DriveFormat -ne "NTFS" -or $vol.VolumeLabel -ne "WPE") {
        throw "La partición objetivo no quedó formateada como NTFS/WPE"
    }
    Write-Host "RESULT=OK"
} finally {
    try {
        if (Get-VM -Name $VmName -ErrorAction SilentlyContinue) {
            if ((Get-VM -Name $VmName).State -ne "Off") { Stop-VM -Name $VmName -TurnOff -Force }
            Remove-VM -Name $VmName -Force
        }
    } catch {}
    if ($queueDisk) { Detach-Vhd $queueVhd }
    if ($targetDisk) { Detach-Vhd $targetVhd }
    if ($KeepArtifacts) {
        Write-Host "Artefactos conservados en $WorkDir"
    } else {
        Remove-Item $WorkDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
