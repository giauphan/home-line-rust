<#
.SYNOPSIS
  Native Windows setup for free-home-line + relay-entry-rs + Desktop GUI Manager (NO Docker, NO WSL).
.PARAMETER InstallTask
  Register a Windows Scheduled Task that runs relay-entry-rs in the background and auto-restarts on exit.
.PARAMETER CreateShortcut
  Create a Desktop shortcut for Free Home Line Manager (relay-manager.exe).
#>
param(
    [switch]$InstallTask,
    [switch]$CreateShortcut
)

$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent $PSScriptRoot
$BinDir  = Join-Path $RootDir "bin"
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

Write-Host "== [1/4] Checking prerequisites ==" -ForegroundColor Cyan
$py = Get-Command python -ErrorAction SilentlyContinue
if ($py) {
    Write-Host "python: ok ($(& python --version))"
} else {
    Write-Host "NOTE: python 3.10+ not found (only needed if running free-home-line screening scripts)" -ForegroundColor Yellow
}

Write-Host "== [2/4] Ensuring sing-box.exe ==" -ForegroundColor Cyan
$singBoxPath = Join-Path $BinDir "sing-box.exe"
if (Test-Path $singBoxPath) {
    Write-Host "sing-box.exe: already exists"
} else {
    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "arm64" } else { "amd64" }
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/SagerNet/sing-box/releases/latest" -Headers @{ "User-Agent" = "free-home-line-setup" }
    $ver = $release.tag_name
    $num = $ver.TrimStart("v")
    $zipUrl = "https://github.com/SagerNet/sing-box/releases/download/$ver/sing-box-$num-windows-$arch.zip"
    Write-Host "Downloading $zipUrl"
    $tmpZip = Join-Path $env:TEMP "sing-box-$num.zip"
    $tmpDir = Join-Path $env:TEMP "sing-box-$num-extract"
    Invoke-WebRequest -Uri $zipUrl -OutFile $tmpZip
    if (Test-Path $tmpDir) { Remove-Item -Recurse -Force $tmpDir }
    Expand-Archive -Path $tmpZip -DestinationPath $tmpDir -Force
    $exe = Get-ChildItem -Path $tmpDir -Recurse -Filter "sing-box.exe" | Select-Object -First 1
    Copy-Item $exe.FullName $singBoxPath -Force
    Remove-Item $tmpZip -Force
    Remove-Item -Recurse -Force $tmpDir
    Write-Host "Installed $singBoxPath"
}

Write-Host "== [3/4] Building relay-entry-rs.exe & relay-manager.exe ==" -ForegroundColor Cyan
$relayBin   = Join-Path $BinDir "relay-entry-rs.exe"
$managerBin = Join-Path $BinDir "relay-manager.exe"

if ((Test-Path $relayBin) -and (Test-Path $managerBin)) {
    Write-Host "Binaries already in $BinDir"
} elseif (Get-Command cargo -ErrorAction SilentlyContinue) {
    Push-Location $RootDir
    cargo build --release --workspace
    Pop-Location
    Copy-Item (Join-Path $RootDir "target\release\relay-entry-rs.exe") $relayBin -Force
    Copy-Item (Join-Path $RootDir "target\release\relay-manager.exe") $managerBin -Force
    Write-Host "Built $relayBin and $managerBin"
} else {
    Write-Host "NOTE: cargo not found - install Rust (https://rustup.rs) or download prebuilt zip from GitHub Releases." -ForegroundColor Yellow
}

Write-Host "== [4/4] Preparing relay.env ==" -ForegroundColor Cyan
$envFile = Join-Path $RootDir "relay.env"
if (-not (Test-Path $envFile)) {
    Copy-Item (Join-Path $RootDir "relay.env.example") $envFile
    Write-Host "Created $envFile - edit CONFIG_URL before starting."
} else {
    Write-Host "relay.env already exists."
}

if ($CreateShortcut -and (Test-Path $managerBin)) {
    $desktop = [Environment]::GetFolderPath("Desktop")
    $lnkPath = Join-Path $desktop "Free Home Line Manager.lnk"
    $wsh = New-Object -ComObject WScript.Shell
    $sc = $wsh.CreateShortcut($lnkPath)
    $sc.TargetPath = $managerBin
    $sc.WorkingDirectory = $RootDir
    $sc.Description = "Manage Free Home Line relay-entry-rs"
    $sc.Save()
    Write-Host "Created Desktop shortcut: $lnkPath" -ForegroundColor Green
}

if ($InstallTask) {
    if (-not (Test-Path $relayBin)) {
        throw "relay-entry-rs.exe not found at $relayBin. Build or download it first."
    }
    $taskName = "FreeHomeLineRelay"
    $action   = New-ScheduledTaskAction -Execute $relayBin -WorkingDirectory $RootDir
    $trigger  = New-ScheduledTaskTrigger -AtLogOn
    $settings = New-ScheduledTaskSettingsSet `
        -AllowStartIfOnBatteries `
        -DontStopIfGoingOnBatteries `
        -RestartCount 999 `
        -RestartInterval (New-TimeSpan -Minutes 1) `
        -ExecutionTimeLimit ([TimeSpan]::Zero)
    Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Settings $settings -Force | Out-Null
    Start-ScheduledTask -TaskName $taskName
    Write-Host "Registered & started background Scheduled Task: $taskName" -ForegroundColor Green
} else {
    Write-Host ""
    Write-Host "Done! Launch Desktop GUI:" -ForegroundColor Green
    Write-Host "  `"$managerBin`""
    Write-Host "Or create a Desktop shortcut + background task:"
    Write-Host "  .\scripts\setup-windows.ps1 -CreateShortcut -InstallTask"
}
