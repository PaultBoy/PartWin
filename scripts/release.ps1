param(
    [string]$CertificateThumbprint = "",
    [switch]$SkipTests,
    [switch]$SkipDesktop,
    [switch]$SkipPortable,
    [switch]$SkipWinpe,
    [string]$ExpectedTag = ""
)

$ErrorActionPreference = "Stop"
$scriptRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$root = Split-Path -Parent $scriptRoot
Set-Location $root

function Write-Step([string]$message) {
    Write-Host "==> $message"
}

function Invoke-External([string]$label, [scriptblock]$action) {
    Write-Host "-- $label"
    & $action
    if ($LASTEXITCODE -ne 0) {
        throw "$label falló con código $LASTEXITCODE"
    }
}

function Read-WorkspaceVersion {
    $text = Get-Content (Join-Path $root "Cargo.toml") -Raw
    $match = [regex]::Match($text, '(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"')
    if (-not $match.Success) {
        throw "No se encontró workspace.package.version en Cargo.toml"
    }
    return $match.Groups[1].Value
}

function Read-Protector {
    param([string]$Thumbprint)
    $clean = ($Thumbprint -replace '\s', '').ToUpperInvariant()
    foreach ($store in @("Cert:\CurrentUser\My", "Cert:\LocalMachine\My")) {
        $cert = Get-Item (Join-Path $store $clean) -ErrorAction SilentlyContinue
        if ($cert) {
            return $cert
        }
    }
    return $null
}

Write-Step "Validando versión y changelog"
$version = Read-WorkspaceVersion
$tauriConfig = Get-Content (Join-Path $root "apps\desktop\src-tauri\tauri.conf.json") -Raw | ConvertFrom-Json
$package = Get-Content (Join-Path $root "apps\desktop\package.json") -Raw | ConvertFrom-Json
$packageLockText = Get-Content (Join-Path $root "apps\desktop\package-lock.json") -Raw
$lockVersionMatch = [regex]::Match($packageLockText, '"version"\s*:\s*"([^"]+)"')
$lockVersion = if ($lockVersionMatch.Success) { $lockVersionMatch.Groups[1].Value } else { "" }
$versions = [ordered]@{
    "Cargo.toml (workspace)" = $version
    "tauri.conf.json" = [string]$tauriConfig.version
    "package.json" = [string]$package.version
    "package-lock.json" = $lockVersion
}
$mismatch = $versions.GetEnumerator() | Where-Object { $_.Value -ne $version }
if ($mismatch) {
    $detail = ($versions.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }) -join ", "
    throw "Las versiones no coinciden (esperado $version): $detail"
}
if ($ExpectedTag) {
    if (-not $ExpectedTag.StartsWith("v") -or $ExpectedTag -ne "v$version") {
        throw "El tag $ExpectedTag no coincide con la versión v$version"
    }
}
$changelogPath = Join-Path $root "CHANGELOG.md"
if (-not (Test-Path $changelogPath)) {
    throw "Falta CHANGELOG.md"
}
$changelog = Get-Content $changelogPath -Raw
if ($changelog -notmatch [regex]::Escape("[$version]")) {
    throw "CHANGELOG.md no tiene una sección [$version]"
}
Write-Host "Versión: $version"

if (-not $SkipTests) {
    Write-Step "Tests y lint"
    Invoke-External "cargo test" { cargo test }
    Invoke-External "cargo clippy" { cargo clippy --all-targets -- -D warnings }
    Invoke-External "cargo clippy desktop" { cargo clippy -p partwin-desktop -- -D warnings }
}

if (-not $SkipPortable) {
    Write-Step "Compilando CLI, agente y UI WinPE (release)"
    Invoke-External "cargo build release CLI/agente/UI WinPE" { cargo build --release -p partwin-cli -p partwin-agent -p partwin-winpe-ui }
}

$cert = $null
if ($CertificateThumbprint) {
    $cert = Read-Protector $CertificateThumbprint
    if (-not $cert) {
        throw "No se encontró el certificado de firma con huella $CertificateThumbprint en CurrentUser\\My ni LocalMachine\\My"
    }
    Write-Host "Firma habilitada con certificado $($cert.Thumbprint)"
}

$signingConfigPath = $null
if (-not $SkipDesktop) {
    Write-Step "Compilando aplicación de escritorio (Tauri: instalador NSIS unificado)"
    $desktopDir = Join-Path $root "apps\desktop"
    $tauriCmd = Join-Path $desktopDir "node_modules\.bin\tauri.cmd"
    if (-not (Test-Path $tauriCmd)) {
        Push-Location $desktopDir
        try {
            Invoke-External "npm ci" { npm ci }
        } finally {
            Pop-Location
        }
    }
    $tauriArgs = @("build")
    if ($cert) {
        $signingConfig = @{
            bundle = @{
                windows = @{
                    certificateThumbprint = $cert.Thumbprint
                    digestAlgorithm = "sha256"
                    timestampUrl = "http://timestamp.digicert.com"
                }
            }
        } | ConvertTo-Json -Depth 6
        $signingConfigPath = Join-Path ([System.IO.Path]::GetTempPath()) ("partwin-signing-" + [guid]::NewGuid().ToString("N") + ".json")
        Set-Content -Path $signingConfigPath -Value $signingConfig -Encoding UTF8
        $tauriArgs += @("--config", $signingConfigPath)
    }
    Push-Location $desktopDir
    try {
        & $tauriCmd @tauriArgs
        if ($LASTEXITCODE -ne 0) {
            throw "tauri build falló con código $LASTEXITCODE"
        }
    } finally {
        Pop-Location
        if ($signingConfigPath -and (Test-Path $signingConfigPath)) {
            Remove-Item $signingConfigPath -Force -ErrorAction SilentlyContinue
        }
    }
}

if ($cert -and -not $SkipPortable) {
    Write-Step "Firmando ejecutables portables"
    $timestampServer = "http://timestamp.digicert.com"
    foreach ($name in @("partwin.exe", "partwin-agent.exe")) {
        $exe = Join-Path $root "target\release\$name"
        if (-not (Test-Path $exe)) {
            throw "No existe $exe para firmar"
        }
        $signature = Set-AuthenticodeSignature -FilePath $exe -Certificate $cert -TimestampServer $timestampServer -HashAlgorithm SHA256 -ErrorAction Stop
        if ($signature.Status -ne "Valid" -and $signature.Status -ne "UnknownError") {
            throw "La firma de $name quedó en estado $($signature.Status): $($signature.StatusMessage)"
        }
        Write-Host "Firmado: $name ($($signature.Status))"
    }
}

$winpeTemp = $null
$winpeIsoPath = $null
if (-not $SkipWinpe) {
    Write-Step "Generando imagen WinPE autoarrancable"
    $agentExe = Join-Path $root "target\release\partwin-agent.exe"
    $cliExe = Join-Path $root "target\release\partwin.exe"
    $uiExe = Join-Path $root "target\release\partwin-winpe-ui.exe"
    if (-not (Test-Path $agentExe) -or -not (Test-Path $cliExe) -or -not (Test-Path $uiExe)) {
        throw "Faltan partwin-agent.exe/partwin.exe/partwin-winpe-ui.exe en target\release para generar la imagen WinPE"
    }
    $winpeTemp = Join-Path ([System.IO.Path]::GetTempPath()) ("PartWinReleaseWinPE-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $winpeTemp | Out-Null
    $winpeIsoName = "PartWin_${version}_x64_WinPE.iso"
    $isoTarget = Join-Path $winpeTemp $winpeIsoName
    & (Join-Path $root "scripts\winpe\build-winpe.ps1") -AgentPath $agentExe -CliPath $cliExe -UiPath $uiExe -WorkDir (Join-Path $winpeTemp "work") -IsoPath $isoTarget -ShutdownCommand "wpeutil reboot"
    if ($LASTEXITCODE -ne 0) {
        throw "build-winpe.ps1 falló con código $LASTEXITCODE"
    }
    if (-not (Test-Path $isoTarget)) {
        throw "No se generó la ISO WinPE en $isoTarget"
    }
    $winpeIsoPath = $isoTarget
    Write-Host "ISO WinPE generada: $winpeIsoName"
}

Write-Step "Recolectando artefactos"
$outDir = Join-Path $root "release-artifacts\v$version"
if (Test-Path $outDir) {
    Remove-Item $outDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $outDir | Out-Null

$docsToCopy = @("README.md", "LICENSE", "CHANGELOG.md") | Where-Object { Test-Path (Join-Path $root $_) }

if (-not $SkipDesktop) {
    $bundleCandidates = @(
        (Join-Path $root "target\release\bundle"),
        (Join-Path $root "apps\desktop\src-tauri\target\release\bundle")
    )
    $bundleDir = $bundleCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $bundleDir) {
        throw "No se encontró el directorio de bundles de Tauri (target/release/bundle)"
    }
    $installers = @(Get-ChildItem $bundleDir -Recurse -File | Where-Object {
        ($_.Extension -eq ".exe") -and ($_.Name -match "^PartWin_.*-setup\.exe$")
    })
    if ($installers.Count -eq 0) {
        throw "No se encontró el instalador NSIS unificado de PartWin en $bundleDir"
    }
    if ($installers.Count -gt 1) {
        throw "Se encontraron múltiples instaladores NSIS en $bundleDir; se esperaba uno solo"
    }
    foreach ($installer in $installers) {
        Copy-Item $installer.FullName (Join-Path $outDir $installer.Name) -Force
        Write-Host "Instalador NSIS: $($installer.Name)"
    }
}

if (-not $SkipPortable) {
    $cliExe = Join-Path $root "target\release\partwin.exe"
    $agentExe = Join-Path $root "target\release\partwin-agent.exe"
    if (-not (Test-Path $cliExe) -or -not (Test-Path $agentExe)) {
        throw "Faltan ejecutables portables en target\release"
    }
    $stage = Join-Path $outDir "_staging"
    New-Item -ItemType Directory -Force -Path (Join-Path $stage "cli") | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $stage "agent") | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $stage "winpe") | Out-Null
    Copy-Item $cliExe (Join-Path $stage "cli\partwin.exe") -Force
    Copy-Item $agentExe (Join-Path $stage "agent\partwin-agent.exe") -Force
    foreach ($doc in $docsToCopy) {
        Copy-Item (Join-Path $root $doc) (Join-Path $stage "cli\$doc") -Force
        Copy-Item (Join-Path $root $doc) (Join-Path $stage "agent\$doc") -Force
    }
    if (Test-Path (Join-Path $root "docs")) {
        New-Item -ItemType Directory -Force -Path (Join-Path $stage "cli\docs") | Out-Null
        Copy-Item (Join-Path $root "docs\*") (Join-Path $stage "cli\docs") -Recurse -Force
    }
    if (Test-Path (Join-Path $root "scripts\winpe")) {
        Copy-Item (Join-Path $root "scripts\winpe\*") (Join-Path $stage "winpe") -Recurse -Force
    }
    Compress-Archive -Path (Join-Path $stage "cli\*") -DestinationPath (Join-Path $outDir "partwin-cli-$version-win-x64.zip") -Force
    Compress-Archive -Path (Join-Path $stage "agent\*") -DestinationPath (Join-Path $outDir "partwin-agent-$version-win-x64.zip") -Force
    Compress-Archive -Path (Join-Path $stage "winpe\*") -DestinationPath (Join-Path $outDir "partwin-winpe-scripts-$version.zip") -Force
    Remove-Item $stage -Recurse -Force
    Write-Host "Portables: partwin-cli-$version-win-x64.zip, partwin-agent-$version-win-x64.zip, partwin-winpe-scripts-$version.zip"
}

if ($winpeIsoPath) {
    $isoName = Split-Path $winpeIsoPath -Leaf
    Copy-Item $winpeIsoPath (Join-Path $outDir $isoName) -Force
    Write-Host "ISO WinPE: $isoName"
    if ($winpeTemp -and (Test-Path $winpeTemp)) {
        Remove-Item $winpeTemp -Recurse -Force -ErrorAction SilentlyContinue
    }
    $winpeTemp = $null
}

foreach ($doc in $docsToCopy) {
    Copy-Item (Join-Path $root $doc) (Join-Path $outDir $doc) -Force
}
if (Test-Path (Join-Path $root "docs")) {
    Copy-Item (Join-Path $root "docs") (Join-Path $outDir "docs") -Recurse -Force
}

$artifactFiles = @(Get-ChildItem $outDir -Recurse -File | Sort-Object FullName)
$checksumLines = foreach ($file in $artifactFiles) {
    $hash = (Get-FileHash $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    $relative = $file.FullName.Substring($outDir.Length + 1).Replace('\', '/')
    "$hash  $relative"
}
Set-Content -Path (Join-Path $outDir "SHA256SUMS.txt") -Value $checksumLines -Encoding ASCII

Write-Step "Release listo"
Write-Host "Versión: $version"
Write-Host "Firma: $(if ($cert) { 'firmada' } else { 'sin firma (configurá un certificado con -CertificateThumbprint)' })"
Write-Host "Directorio: $outDir"
Get-ChildItem $outDir -File | Sort-Object Name | ForEach-Object {
    Write-Host ("  {0} ({1:N0} bytes)" -f $_.Name, $_.Length)
}
