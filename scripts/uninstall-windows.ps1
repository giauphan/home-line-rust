<#
.SYNOPSIS
  Clean uninstall for relay-entry-rs on Windows.
.PARAMETER Purge
  Also remove relay.env and the entire relay-entry-rs folder (zero leftover files).
#>
param(
    [switch]$Purge
)

$ErrorActionPreference = "SilentlyContinue"
$RootDir  = Split-Path -Parent $PSScriptRoot
$TaskName = "FreeHomeLineRelay"

Write-Host "== Stopping & removing Scheduled Task ($TaskName) ==" -ForegroundColor Cyan
Stop-ScheduledTask -TaskName $TaskName
Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
Get-Process -Name "relay-entry-rs" | Stop-Process -Force

if ($Purge) {
    Write-Host "== Purging entire folder: $RootDir ==" -ForegroundColor Yellow
    Set-Location $env:TEMP
    Remove-Item -Recurse -Force -Path $RootDir
    Write-Host "Done. Zero leftover files (no Registry / AppData entries)." -ForegroundColor Green
} else {
    Write-Host "== Removing binaries and build artifacts ==" -ForegroundColor Cyan
    Remove-Item -Recurse -Force -Path (Join-Path $RootDir "bin")
    Remove-Item -Recurse -Force -Path (Join-Path $RootDir "target")
    Remove-Item -Recurse -Force -Path (Join-Path $RootDir "dist")
    Write-Host "Done. Kept source & relay.env. Re-run with -Purge to delete everything." -ForegroundColor Green
}
