[CmdletBinding()]
param(
    [string]$Version = $env:NSHVM_VERSION,
    [string]$InstallDir = $env:NSHVM_INSTALL_DIR,
    [string]$ReleaseBase = $env:NSHVM_RELEASE_BASE
)

$ErrorActionPreference = 'Stop'

$Repo = 'AkaraChen/nshvm'
$BinName = 'nshvm.exe'

function Get-TargetArch {
    $arch = $null
    try {
        $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
        $arch = $env:PROCESSOR_ARCHITECTURE
    }

    switch ($arch.ToLowerInvariant()) {
        'x64'   { return 'x86_64' }
        'amd64' { return 'x86_64' }
        'arm64' { return 'arm64' }
        default { throw "Unsupported Windows architecture: $arch (supported: x64, arm64)" }
    }
}

function Get-ExpectedSha256 {
    param([string]$ShaPath)

    $content = Get-Content -Path $ShaPath -Raw
    if ([string]::IsNullOrWhiteSpace($content)) {
        throw "Empty SHA-256 checksum file: $ShaPath"
    }
    $token = ($content.Trim() -split '\s+')[0].ToLowerInvariant()
    if ($token -notmatch '^[0-9a-f]{64}$') {
        throw "Invalid SHA-256 checksum in ${ShaPath}: $token"
    }
    return $token
}

function Find-Binary {
    param([string]$StageDir)

    $direct = Join-Path $StageDir $BinName
    if (Test-Path -Path $direct -PathType Leaf) {
        return $direct
    }

    $nestedBin = Join-Path (Join-Path $StageDir 'bin') $BinName
    if (Test-Path -Path $nestedBin -PathType Leaf) {
        return $nestedBin
    }

    foreach ($dir in Get-ChildItem -Path $StageDir -Directory) {
        $candidate = Join-Path $dir.FullName $BinName
        if (Test-Path -Path $candidate -PathType Leaf) {
            return $candidate
        }
        $candidateBin = Join-Path (Join-Path $dir.FullName 'bin') $BinName
        if (Test-Path -Path $candidateBin -PathType Leaf) {
            return $candidateBin
        }
    }

    throw "Archive does not contain '$BinName' executable."
}

# Ensure TLS 1.2 on Windows PowerShell 5.1
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # Ignore on newer .NET runtimes where TLS is OS-managed
}

$arch = Get-TargetArch
$asset = "nshvm-windows-$arch.zip"
$shaAsset = "$asset.sha256"

if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        throw 'LOCALAPPDATA is not set; please specify NSHVM_INSTALL_DIR.'
    }
    $InstallDir = Join-Path $env:LOCALAPPDATA 'nshvm\bin'
}

$headers = @{ 'User-Agent' = 'nshvm-installer' }
$authToken = if ($env:GITHUB_TOKEN) { $env:GITHUB_TOKEN } elseif ($env:GH_TOKEN) { $env:GH_TOKEN } else { $null }

if (-not [string]::IsNullOrWhiteSpace($ReleaseBase)) {
    $trimmedBase = $ReleaseBase.TrimEnd('/')
    $latestUrl = "$trimmedBase/releases/latest"
    $dlBase = "$trimmedBase/releases/download"
} else {
    $latestUrl = "https://api.github.com/repos/$Repo/releases/latest"
    $dlBase = "https://github.com/$Repo/releases/download"
    $headers['Accept'] = 'application/vnd.github+json'
    if ($authToken) {
        $headers['Authorization'] = "Bearer $authToken"
    }
}

if ([string]::IsNullOrWhiteSpace($Version)) {
    Write-Host "Fetching latest nshvm release metadata..."
    $release = Invoke-RestMethod -Uri $latestUrl -Headers $headers
    if (-not $release.tag_name) {
        throw "Failed to determine latest release tag from $latestUrl"
    }
    $tag = [string]$release.tag_name
} else {
    $tag = if ($Version.StartsWith('v')) { $Version } else { "v$Version" }
}

$archiveUrl = "$dlBase/$tag/$asset"
$shaUrl = "$dlBase/$tag/$shaAsset"

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("nshvm-install-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null

try {
    $archivePath = Join-Path $tmpDir $asset
    $shaPath = Join-Path $tmpDir $shaAsset

    Write-Host "Downloading nshvm $tag (windows/$arch)..."
    Invoke-WebRequest -Uri $shaUrl -OutFile $shaPath -UseBasicParsing
    Invoke-WebRequest -Uri $archiveUrl -OutFile $archivePath -UseBasicParsing

    $expectedSha = Get-ExpectedSha256 -ShaPath $shaPath
    $actualSha = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()

    if ($actualSha -ne $expectedSha) {
        throw "SHA-256 mismatch for ${asset}: expected $expectedSha, got $actualSha"
    }
    Write-Host "Verified SHA-256 checksum."

    $stageDir = Join-Path $tmpDir 'stage'
    New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
    Expand-Archive -Path $archivePath -DestinationPath $stageDir -Force

    $extractedBin = Find-Binary -StageDir $stageDir

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $targetPath = Join-Path $InstallDir $BinName
    Copy-Item -Path $extractedBin -Destination $targetPath -Force

    Write-Host "Installed nshvm $tag to $targetPath"

    $pathEntries = ($env:PATH -split ';') | ForEach-Object { $_.Trim().TrimEnd('\') }
    $normalizedInstallDir = $InstallDir.Trim().TrimEnd('\')
    $inPath = $pathEntries | Where-Object { $_ -ieq $normalizedInstallDir }

    if (-not $inPath) {
        Write-Host ""
        Write-Host "NOTE: $InstallDir is not currently in your PATH."
        Write-Host "Add it to your User PATH with:"
        Write-Host "  [Environment]::SetEnvironmentVariable('Path', [Environment]::GetEnvironmentVariable('Path', 'User') + ';$InstallDir', 'User')"
        Write-Host "And for the current session:"
        Write-Host "  `$env:Path = `"$InstallDir;`$env:Path`""
    }

    Write-Host ""
    Write-Host "To enable shell integration (automatic version switching on cd), run:"
    Write-Host "  nshvm init --shell powershell --use-on-cd"
} finally {
    if (Test-Path $tmpDir) {
        Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
