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
    $expected = '9D9BEA9517D9FA09C6CFBE7C0C1B76FF1DB6670FD9D958F085EC1C5CE4B8B95F'
    if ((Get-FileHash -LiteralPath $binary).Hash -ne $expected) { throw "Unexpected live encoder binary" }
    if ((Get-FileHash -LiteralPath $sunshineExe).Hash -ne $expected) {
        Copy-Item -LiteralPath $binary -Destination $sunshineExe -Force
    }
}

$ffmpegDir = Join-Path $repoRoot 'vendor\ffmpeg'
function Install-FFmpeg {
    $ffExe = Join-Path $ffmpegDir 'ffmpeg.exe'
    $needed = @('ffmpeg.exe','avcodec-62.dll','avformat-62.dll','avfilter-11.dll','avutil-60.dll','swscale-9.dll','swresample-6.dll','avdevice-62.dll')
    $complete = (Test-Path -LiteralPath $ffExe) -and -not ($needed | Where-Object { -not (Test-Path -LiteralPath (Join-Path $ffmpegDir $_)) })
    if ($complete) { return }
    Write-Output 'Downloading FFmpeg 8.1 shared build (BtbN)...'
    $zipPath = Join-Path $tempRoot 'ffmpeg-shared.zip'
    $extractDir = Join-Path $tempRoot 'ffmpeg-shared'
    Invoke-WebRequest -Uri 'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-n8.1-latest-win64-gpl-shared-8.1.zip' -OutFile $zipPath -UseBasicParsing
    [System.IO.Compression.ZipFile]::ExtractToDirectory($zipPath, $extractDir)
    $bin = Get-ChildItem -LiteralPath $extractDir -Recurse -Directory -Filter bin | Select-Object -First 1
    if (-not $bin) { throw 'FFmpeg bin directory not found after extraction.' }
    if (Test-Path -LiteralPath $ffmpegDir) { Remove-Item -LiteralPath $ffmpegDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $ffmpegDir | Out-Null
    foreach ($f in $needed) {
        $src = Join-Path $bin.FullName $f
        if (-not (Test-Path -LiteralPath $src)) { throw "FFmpeg file missing: $f" }
        Copy-Item -LiteralPath $src -Destination (Join-Path $ffmpegDir $f) -Force
    }
    $lic = Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter 'LICENSE*' | Select-Object -First 1
    if ($lic) { Copy-Item -LiteralPath $lic.FullName -Destination (Join-Path $ffmpegDir 'LICENSE.txt') -Force }
    Write-Output 'FFmpeg ready in vendor\ffmpeg.'
}
if (-not $needMoonlight -and -not $needStreamer) {
    if (-not (Test-Path -LiteralPath (Join-Path $repoRoot 'vendor\ffmpeg\ffmpeg.exe'))) {
        $tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('lanstream-vendor-' + [guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Force -Path $tempRoot | Out-Null
        try { Install-FFmpeg } finally { Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue }
    }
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

    Install-FFmpeg
    Install-LiveEncoder
    Write-Output "Vendor binaries ready."
}
finally {
    if (Test-Path -LiteralPath $tempRoot) {
        Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
