$ErrorActionPreference = "Stop"

$TargetBin = Join-Path $env:LOCALAPPDATA "ffmpeg\ffmpeg-8.1.1-essentials_build\bin"

function Find-Tool([string]$exeName) {
    $candidates = @(
        (Join-Path $TargetBin $exeName),
        (Join-Path $PSScriptRoot $exeName)
    )
    $ffmpegRoot = Join-Path $env:LOCALAPPDATA "ffmpeg"
    if (Test-Path $ffmpegRoot) {
        $found = Get-ChildItem -Path $ffmpegRoot -Filter $exeName -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($found) { $candidates += $found.FullName }
    }
    foreach ($c in $candidates) {
        if (Test-Path $c) { return $c }
    }
    $cmd = Get-Command $exeName -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

$ffmpeg = Find-Tool "ffmpeg.exe"
$ffplay = Find-Tool "ffplay.exe"

if ($ffmpeg -and $ffplay) {
    Write-Host "[OK] ffmpeg найден: $ffmpeg" -ForegroundColor Green
    Write-Host "[OK] ffplay найден: $ffplay" -ForegroundColor Green
    exit 0
}

Write-Host "[INFO] ffmpeg/ffplay не найдены. Скачиваю ffmpeg-release-essentials.zip..." -ForegroundColor Yellow
$ffmpegDir = Join-Path $env:LOCALAPPDATA "ffmpeg"
New-Item -ItemType Directory -Force -Path $ffmpegDir | Out-Null
$zipPath = Join-Path $env:TEMP "ffmpeg-essentials.zip"
$url = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip"

[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
Invoke-WebRequest -Uri $url -OutFile $zipPath -UseBasicParsing

Write-Host "[INFO] Распаковка в $ffmpegDir..." -ForegroundColor Yellow
Expand-Archive -Path $zipPath -DestinationPath $ffmpegDir -Force
Remove-Item $zipPath -ErrorAction SilentlyContinue

$ffmpeg = Find-Tool "ffmpeg.exe"
$ffplay = Find-Tool "ffplay.exe"
if (-not ($ffmpeg -and $ffplay)) {
    Write-Host "[ERROR] Не удалось найти ffmpeg.exe/ffplay.exe после распаковки." -ForegroundColor Red
    exit 1
}

$binDir = Split-Path $ffmpeg -Parent
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($userPath -notlike "*$binDir*") {
    $newPath = if ([string]::IsNullOrWhiteSpace($userPath)) { $binDir } else { "$userPath;$binDir" }
    [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    Write-Host "[OK] Добавлено в PATH пользователя: $binDir" -ForegroundColor Green
}

Write-Host "[OK] Готово!" -ForegroundColor Green
Write-Host "  ffmpeg: $ffmpeg"
Write-Host "  ffplay: $ffplay"
