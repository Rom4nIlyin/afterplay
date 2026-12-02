[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'

$existing = Get-AppxPackage -Name 'AFTERPLAY.Rust' -ErrorAction SilentlyContinue
if (-not $existing) {
    Write-Host 'Пакет AFTERPLAY.Rust не зарегистрирован.' -ForegroundColor Yellow
    exit 0
}

$existing | Remove-AppxPackage
Write-Host 'Sparse MSIX-пакет AFTERPLAY.Rust удалён. Приложение продолжает работать в обычном портативном режиме.' -ForegroundColor Green
