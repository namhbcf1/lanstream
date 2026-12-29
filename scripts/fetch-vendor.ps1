param(
    [switch]$Force
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
Add-Type -AssemblyName System.IO.Compression.FileSystem

$repoRoot = Split-Path -Parent $PSScriptRoot
$moonlightDir = Join-Path $repoRoot "vendor\moonlight"
$streamerDir = Join-Path $repoRoot "vendor\streamer"
$moonlightExe = Join-Path $moonlightDir "Moonlight.exe"
$sunshineExe = Join-Path $streamerDir "sunshine.exe"

$needMoonlight = $Force -or -not (Test-Path -LiteralPath $moonlightExe)
$needStreamer = $Force -or -not (Test-Path -LiteralPath $sunshineExe)

function Install-LiveEncoder {
    $binary = Join-Path $PSScriptRoot 'abr/sunshine.exe'
    $expected = '6AD217C92FE2CC1B20F5E9430629BB0089392CEEB33FD168D87F95F56AF1DB79'
    if ((Get-FileHash -LiteralPath $binary).Hash -ne $expected) { throw "Unexpected live encoder binary" }
    if ((Get-FileHash -LiteralPath $sunshineExe).Hash -ne $expected) {
        Copy-Item -LiteralPath $binary -Destination $sunshineExe -Force
    }
}

if (-not $needMoonlight -and -not $needStreamer) {
    Install-LiveEncoder
    Write-Output "Vendor binaries already present; skipping download."
    exit 0
}

$apiHeaders = @{
    "User-Agent" = "LANStream-FetchVendor/1.0"
    "Accept"     = "application/vnd.github+json"
}
if (-not [string]::IsNullOrWhiteSpace($env:GITHUB_TOKEN)) {
    $apiHeaders["Authorization"] = "Bearer $($env:GITHUB_TOKEN)"
}

$downloadHeaders = @{
    "User-Agent" = "LANStream-FetchVendor/1.0"
}

function Install-GitHubReleaseVendor {
    param(
        [Parameter(Mandatory = $true)][string]$Repo,
        [Parameter(Mandatory = $true)][string[]]$AssetPatterns,
        [Parameter(Mandatory = $true)][string]$ExeName,
        [Parameter(Mandatory = $true)][string]$DestDir,
        [Parameter(Mandatory = $true)][string]$WorkDir
    )

    $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
    if ($Repo -eq "LizardByte/Sunshine") { $apiUrl = "https://api.github.com/repos/$Repo/releases/tags/v2026.914.233613" }
    $release = Invoke-RestMethod -Uri $apiUrl -Headers $apiHeaders

    $asset = $null
    foreach ($pattern in $AssetPatterns) {
        $asset = $release.assets | Where-Object { $_.name -match $pattern } | Select-Object -First 1
        if ($asset) {
            break
        }
    }

    if (-not $asset) {
        throw "No matching release asset found for $Repo."
    }

    $zipPath = Join-Path $WorkDir $asset.name
    $extractDir = Join-Path $WorkDir ([System.IO.Path]::GetFileNameWithoutExtension($asset.name))

    Write-Output "Downloading $($asset.name) from $Repo..."
    Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath -Headers $downloadHeaders -UseBasicParsing

    if (Test-Path -LiteralPath $extractDir) {
        Remove-Item -LiteralPath $extractDir -Recurse -Force
    }
    [System.IO.Compression.ZipFile]::ExtractToDirectory($zipPath, $extractDir)

    $exeFile = Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter $ExeName | Select-Object -First 1
    if (-not $exeFile) {
        throw "Failed to locate $ExeName inside $($asset.name)."
    }

    $sourceRoot = $exeFile.Directory.FullName
    if (Test-Path -LiteralPath $DestDir) {
        Remove-Item -LiteralPath $DestDir -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null

    Get-ChildItem -LiteralPath $sourceRoot -Force | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $DestDir $_.Name) -Recurse -Force
    }
}

$tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("lanstream-vendor-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tempRoot | Out-Null

try {
    if ($needMoonlight) {
        Install-GitHubReleaseVendor `
            -Repo "moonlight-stream/moonlight-qt" `
            -AssetPatterns @('^MoonlightPortable-x64-.*\.zip$') `
            -ExeName "Moonlight.exe" `
            -DestDir $moonlightDir `
            -WorkDir $tempRoot

        Get-ChildItem -LiteralPath $moonlightDir -Recurse -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -eq "Moonlight Game Streaming Project" -or $_.Name -eq "Moonlight.ini" } |
            ForEach-Object { Remove-Item -LiteralPath $_.FullName -Recurse -Force }

        if (-not (Test-Path -LiteralPath $moonlightExe)) {
            throw "Moonlight.exe not found in $moonlightDir after extraction."
        }
    }

    if ($needStreamer) {
        Install-GitHubReleaseVendor `
            -Repo "LizardByte/Sunshine" `
            -AssetPatterns @(
                '^Sunshine-Windows-AMD64-lite\.zip$',
                'Sunshine.*Windows.*(AMD64|x64).*\.zip$'
            ) `
            -ExeName "sunshine.exe" `
            -DestDir $streamerDir `
            -WorkDir $tempRoot

        Get-ChildItem -LiteralPath $streamerDir -Recurse -Force -Filter "sunshinesvc.exe" -ErrorAction SilentlyContinue |
            ForEach-Object { Remove-Item -LiteralPath $_.FullName -Force }

        if (-not (Test-Path -LiteralPath $sunshineExe)) {
            throw "sunshine.exe not found in $streamerDir after extraction."
        }
    }

    Install-LiveEncoder
    Write-Output "Vendor binaries ready."
}
finally {
    if (Test-Path -LiteralPath $tempRoot) {
        Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
