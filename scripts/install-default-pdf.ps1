<#
.SYNOPSIS
Installa FPDF (fpdf.exe) in una cartella stabile per l'utente, lo aggiunge al PATH per la CLI e lo registra su Windows come gestore dei file PDF.

.EXAMPLE
.\scripts\install-default-pdf.ps1

.EXAMPLE
.\scripts\install-default-pdf.ps1 -Uninstall
#>
[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Programs\fpdf"),
    [switch]$SkipBuild,
    [switch]$NoSettings,
    [switch]$NoPath,
    [switch]$Uninstall
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$ExeDst = Join-Path $InstallDir "fpdf.exe"
$IcoDst = Join-Path $InstallDir "fpdf.ico"
$StartMenuShortcut = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\FPDF.lnk"

function Update-UserPath {
    param(
        [string]$AddDir,
        [string[]]$RemoveDirs = @()
    )
    $current = [Environment]::GetEnvironmentVariable("Path", "User")
    $parts = @()
    if ($current) {
        $parts = $current -split ';' | Where-Object { $_ -and $_.Trim() -ne '' }
    }
    $norm = { param($p) $p.Trim().TrimEnd('\').ToLowerInvariant() }
    $removeSet = @{}
    foreach ($r in $RemoveDirs) {
        if ($r) { $removeSet[(& $norm $r)] = $true }
    }
    $filtered = [System.Collections.Generic.List[string]]::new()
    $seen = @{}
    foreach ($p in $parts) {
        $k = & $norm $p
        if ($removeSet.ContainsKey($k)) { continue }
        if (-not $seen.ContainsKey($k)) {
            $seen[$k] = $true
            $filtered.Add($p.Trim())
        }
    }
    if ($AddDir) {
        $ak = & $norm $AddDir
        if (-not $seen.ContainsKey($ak)) {
            $filtered.Add($AddDir)
        }
    }
    $newPath = $filtered -join ';'
    if ($newPath -ne $current) {
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    }
}

function Remove-LegacyFastPdf {
    $legacyInstallDir = Join-Path $env:LOCALAPPDATA "Programs\fast-pdf"
    $legacyShortcut = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Fast PDF.lnk"
    foreach ($p in @(
        "HKCU:\Software\Classes\FastPdf.Document",
        "HKCU:\Software\Classes\Applications\fast-pdf.exe",
        "HKCU:\Software\FastPDF"
    )) {
        if (Test-Path $p) { Remove-Item -Path $p -Recurse -Force }
    }
    Remove-ItemProperty -Path "HKCU:\Software\Classes\.pdf\OpenWithProgids" -Name "FastPdf.Document" -ErrorAction SilentlyContinue
    Remove-ItemProperty -Path "HKCU:\Software\RegisteredApplications" -Name "Fast PDF" -ErrorAction SilentlyContinue
    if (Test-Path $legacyShortcut) { Remove-Item -Path $legacyShortcut -Force }
    if (Test-Path $legacyInstallDir) { Remove-Item -Path $legacyInstallDir -Recurse -Force }
}

if ($Uninstall) {
    if (Test-Path $ExeDst) {
        & $ExeDst --unregister-default | Out-Host
    } else {
        foreach ($p in @(
            "HKCU:\Software\Classes\FPDF.Document",
            "HKCU:\Software\Classes\Applications\fpdf.exe",
            "HKCU:\Software\FPDF"
        )) {
            if (Test-Path $p) { Remove-Item -Path $p -Recurse -Force }
        }
        Remove-ItemProperty -Path "HKCU:\Software\Classes\.pdf\OpenWithProgids" -Name "FPDF.Document" -ErrorAction SilentlyContinue
        Remove-ItemProperty -Path "HKCU:\Software\RegisteredApplications" -Name "FPDF" -ErrorAction SilentlyContinue
    }
    Remove-LegacyFastPdf
    Update-UserPath -RemoveDirs @($InstallDir, (Join-Path $env:LOCALAPPDATA "Programs\fast-pdf"))
    if (Test-Path $StartMenuShortcut) {
        Remove-Item -Path $StartMenuShortcut -Force
    }
    if (Test-Path $InstallDir) {
        Remove-Item -Path $InstallDir -Recurse -Force
    }
    Write-Host "FPDF rimosso correttamente."
    exit 0
}

$ExeSrc = Join-Path $RepoRoot "target\release\fpdf.exe"
$IcoSrc = Join-Path $RepoRoot "assets\fpdf.ico"

if (-not $SkipBuild) {
    Write-Host "Compilazione di FPDF (release)..."
    Push-Location $RepoRoot
    try {
        cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release fallito con codice $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path $ExeSrc)) {
    throw "Eseguibile non trovato in $ExeSrc. Esegui senza -SkipBuild."
}

# Migra eventuali dati utente (recenti, firme, miniature) dal vecchio nome fast-pdf a fpdf senza cancellare l'originale
$LegacyDataDir = Join-Path $env:LOCALAPPDATA "fast-pdf"
$NewDataDir = Join-Path $env:LOCALAPPDATA "fpdf"
if ((Test-Path $LegacyDataDir) -and (-not (Test-Path $NewDataDir))) {
    Copy-Item -Path $LegacyDataDir -Destination $NewDataDir -Recurse -Force
    Write-Host "Dati utente migrati da $LegacyDataDir a $NewDataDir"
}

# Pulisce l'eventuale vecchia installazione/registrazione "Fast PDF"
Remove-LegacyFastPdf

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item -Path $ExeSrc -Destination $ExeDst -Force
if (Test-Path $IcoSrc) {
    Copy-Item -Path $IcoSrc -Destination $IcoDst -Force
}

if (-not $NoPath) {
    Update-UserPath -AddDir $InstallDir -RemoveDirs @((Join-Path $env:LOCALAPPDATA "Programs\fast-pdf"))
    Write-Host "Aggiunto al PATH utente: $InstallDir (comando CLI: fpdf)"
}

# Crea collegamento nel Menu Start (visibile anche nella ricerca di Windows)
$WshShell = New-Object -ComObject WScript.Shell
$Shortcut = $WshShell.CreateShortcut($StartMenuShortcut)
$Shortcut.TargetPath = $ExeDst
$Shortcut.WorkingDirectory = $InstallDir
$Shortcut.IconLocation = "$ExeDst,0"
$Shortcut.Description = "FPDF - Visualizzatore PDF nativo veloce"
$Shortcut.Save()

Write-Host "Installato in: $ExeDst"
Write-Host "Collegamento Menu Start: $StartMenuShortcut"

$RegArgs = @("--register-default")
if ($NoSettings) {
    $RegArgs += "--no-settings"
}
& $ExeDst @RegArgs | Out-Host
if ($LASTEXITCODE -ne 0) {
    throw "Registrazione associazione PDF fallita con codice $LASTEXITCODE"
}
