$ErrorActionPreference = "Stop"

$repoRoot = $PSScriptRoot

$targetDir = Join-Path $repoRoot "target"
if (Test-Path -LiteralPath $targetDir) {
    Remove-Item -LiteralPath $targetDir -Recurse -Force
    Write-Output "Removed $targetDir"
}

$staleMoonlightConfig = Join-Path $repoRoot "vendor\moonlight\Moonlight Game Streaming Project"
if (Test-Path -LiteralPath $staleMoonlightConfig) {
    Remove-Item -LiteralPath $staleMoonlightConfig -Recurse -Force
    Write-Output "Removed $staleMoonlightConfig"
}

$rootJunk = Get-ChildItem -LiteralPath $repoRoot -File -ErrorAction SilentlyContinue |
    Where-Object { $_.Extension -in ".tmp", ".log", ".part" }

foreach ($file in $rootJunk) {
    Remove-Item -LiteralPath $file.FullName -Force
    Write-Output "Removed $($file.FullName)"
}

Write-Output "Cleanup complete."
