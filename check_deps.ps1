$ErrorActionPreference = "Stop"

$dllLocal = Join-Path $PSScriptRoot "libmpv-2.dll"
$dllAppData = Join-Path $env:LOCALAPPDATA "mpv\libmpv-2.dll"

if (Test-Path $dllLocal) {
    Write-Host "[OK] libmpv-2.dll найден: $dllLocal" -ForegroundColor Green
    exit 0
}
if (Test-Path $dllAppData) {
    Write-Host "[OK] libmpv-2.dll найден: $dllAppData" -ForegroundColor Green
    exit 0
}

Write-Host "[INFO] libmpv-2.dll не найден. Получаю последнюю сборку shinchiro/mpv-winbuild-cmake..." -ForegroundColor Yellow
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$rel = Invoke-RestMethod -Uri "https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest" -Headers @{ "User-Agent" = "LocalBooru" }
$asset = $rel.assets | Where-Object { $_.name -like "mpv-dev-x86_64-*.7z" -and $_.name -notlike "*v3*" } | Select-Object -First 1
if (-not $asset) {
    Write-Host "[ERROR] Не удалось найти архив mpv-dev-x86_64 в релизах GitHub." -ForegroundColor Red
    exit 1
}

$tmpZip = Join-Path $env:TEMP "mpv-dev.7z"
$tmpExt = Join-Path $env:TEMP "mpv-dev-ext"
Write-Host "[INFO] Скачиваю $($asset.name)..." -ForegroundColor Yellow
Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $tmpZip -UseBasicParsing

New-Item -ItemType Directory -Force -Path $tmpExt | Out-Null
tar -xf $tmpZip -C $tmpExt
Copy-Item (Join-Path $tmpExt "libmpv-2.dll") $dllLocal -Force
Remove-Item $tmpZip -ErrorAction SilentlyContinue
Remove-Item $tmpExt -Recurse -Force -ErrorAction SilentlyContinue

Write-Host "[OK] libmpv-2.dll установлен: $dllLocal" -ForegroundColor Green
