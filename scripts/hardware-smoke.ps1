param(
    [string]$CliPath = "",
    [string]$OutputDir = ""
)

$ErrorActionPreference = "Stop"
$scriptRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$root = Split-Path -Parent $scriptRoot

if (-not $CliPath) {
    foreach ($candidate in @(
        (Join-Path $root "target\release\partwin.exe"),
        (Join-Path $root "target\debug\partwin.exe")
    )) {
        if (Test-Path $candidate) {
            $CliPath = $candidate
            break
        }
    }
}
if (-not $CliPath -or -not (Test-Path $CliPath)) {
    throw "No se encontró partwin.exe; compilá con 'cargo build --release -p partwin-cli' o pasá -CliPath"
}
if (-not $OutputDir) {
    $OutputDir = Join-Path $env:LOCALAPPDATA "PartWin\diagnostics\hardware-smoke"
}
New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
$logPath = Join-Path $OutputDir "hardware-smoke.log"
Set-Content -Path $logPath -Value "" -Encoding UTF8
function Log([string]$message) {
    Add-Content -Path $logPath -Value $message -Encoding UTF8
    Write-Host $message
}
function Invoke-Check([string]$label, [string[]]$arguments, [switch]$AllowFailure) {
    $previous = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & $CliPath @arguments 2>&1 | Out-String
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    Log "[$label] exit=$code"
    if ($output.Trim()) {
        Log $output.Trim()
    }
    if ($code -ne 0 -and -not $AllowFailure) {
        throw "$label falló con código $code"
    }
    return [pscustomobject]@{ ExitCode = $code; Output = $output }
}

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
$isAdmin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
Log "PartWin hardware smoke (solo lectura)"
Log "Fecha: $(Get-Date -Format o)"
Log "CLI: $CliPath"
Log "Administrador: $isAdmin"

$version = Invoke-Check "version" @("--version")
Log "OS: $([System.Environment]::OSVersion.VersionString) | Arquitectura: $([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture)"

$list = Invoke-Check "list --json" @("list", "--json")
$listPath = Join-Path $OutputDir "discos.json"
Set-Content -Path $listPath -Value $list.Output -Encoding UTF8
try {
    $disks = $list.Output | ConvertFrom-Json
    $partitionCount = ($disks | ForEach-Object { $_.partitions.Count } | Measure-Object -Sum).Sum
    Log "Discos detectados: $($disks.Count) | particiones: $partitionCount"
} catch {
    Log "No se pudo interpretar list --json: $_"
}

$diagPath = Join-Path $OutputDir "diagnostico.json"
Invoke-Check "diagnose" @("diagnose", "--output", $diagPath, "--include-logs") | Out-Null
Log "Diagnóstico: $diagPath"

$bitlocker = Invoke-Check "bitlocker status C:" @("bitlocker", "status", "--volume", "C:", "--json") -AllowFailure
if ($bitlocker.ExitCode -eq 0) {
    try {
        $bl = $bitlocker.Output | ConvertFrom-Json
        Log "BitLocker C: soportado=$($bl.supported) existe=$($bl.exists) protección=$($bl.protection) bloqueado=$($bl.locked)"
    } catch {
        Log "BitLocker C: salida no interpretable"
    }
}
Log "RESULT=OK"
