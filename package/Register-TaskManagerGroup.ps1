[CmdletBinding()]
param(
    [string]$AppDir = ''
)

$ErrorActionPreference = 'Stop'

if (-not $AppDir) {
    if (Test-Path (Join-Path $PSScriptRoot 'AFTERPLAY-Rust.exe')) {
        $AppDir = $PSScriptRoot
    } else {
        $AppDir = Split-Path -Parent $PSScriptRoot
    }
}

$AppDir = (Resolve-Path -LiteralPath $AppDir).Path
$PkgManifest = Join-Path $AppDir 'package\AppxManifest.xml'
$PkgPri = Join-Path $AppDir 'package\resources.pri'
$RootManifest = Join-Path $AppDir 'AppxManifest.xml'
$RootPri = Join-Path $AppDir 'resources.pri'
$ExePath = Join-Path $AppDir 'AFTERPLAY-Rust.exe'

if (-not (Test-Path -LiteralPath $ExePath)) {
    throw "Не найден AFTERPLAY-Rust.exe по пути: $ExePath"
}
if (-not (Test-Path -LiteralPath $PkgManifest)) {
    throw "Не найден package\AppxManifest.xml по пути: $PkgManifest"
}

Copy-Item -LiteralPath $PkgManifest -Destination $RootManifest -Force
if (Test-Path -LiteralPath $PkgPri) {
    Copy-Item -LiteralPath $PkgPri -Destination $RootPri -Force
}

$unlock = Get-ItemProperty -Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock' -ErrorAction SilentlyContinue
if (-not $unlock -or $unlock.AllowDevelopmentWithoutDevLicense -ne 1) {
    Write-Host ''
    Write-Host 'Для регистрации локального Sparse MSIX-пакета без платного сертификата' -ForegroundColor Yellow
    Write-Host 'нужно включить "Режим разработчика" (Developer Mode) в Windows:' -ForegroundColor Yellow
    Write-Host '  Параметры -> Система -> Дополнительно -> Режим разработчика: Вкл' -ForegroundColor Cyan
    Write-Host ''
    Write-Host 'Открываю страницу настроек Windows...' -ForegroundColor Gray
    Start-Process 'ms-settings:developers'
    exit 2
}

Write-Host "Регистрация Sparse MSIX Package Identity для AFTERPLAY..." -ForegroundColor Cyan
Write-Host "  Манифест: $RootManifest"
Write-Host "  Папка:    $AppDir"

Add-AppxPackage -Register $RootManifest -ExternalLocation $AppDir -ForceApplicationShutdown -ForceUpdateFromAnyVersion

$pkg = Get-AppxPackage -Name 'AFTERPLAY.Rust' -ErrorAction Stop
Write-Host ''
Write-Host "Готово! Зарегистрирован пакет: $($pkg.PackageFullName)" -ForegroundColor Green
Write-Host "PackageFamilyName: $($pkg.PackageFamilyName)" -ForegroundColor Green
Write-Host 'Перезапустите AFTERPLAY-Rust.exe — Windows 11 сгруппирует все дочерние процессы (включая WebView2 и ffmpeg.exe) внутрь одной группы AFTERPLAY со значком AFTERPLAY.' -ForegroundColor Green
