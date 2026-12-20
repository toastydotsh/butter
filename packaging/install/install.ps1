# Installs butter on Windows from its GitHub releases.
#
#   irm https://butter-vcs.com/install.ps1 | iex
#
# Settings, as environment variables:
#   BUTTER_VERSION      a release tag, such as v0.1.0; the latest by default
#   BUTTER_INSTALL_DIR  where butter.exe and btr.exe go;
#                       %LOCALAPPDATA%\Programs\butter\bin by default

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Install-Butter {
    $repo = 'toastydotsh/butter'
    $version = if ($env:BUTTER_VERSION) { $env:BUTTER_VERSION } else { 'latest' }
    $installDir = if ($env:BUTTER_INSTALL_DIR) {
        $env:BUTTER_INSTALL_DIR
    } else {
        Join-Path $env:LOCALAPPDATA 'Programs\butter\bin'
    }

    $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
    $target = switch ($arch) {
        'X64' { 'x86_64-pc-windows-msvc' }
        'Arm64' { 'aarch64-pc-windows-msvc' }
        default { throw "There's no butter build for $arch yet." }
    }
    $asset = "butter-$target.zip"
    $base = if ($version -eq 'latest') {
        "https://github.com/$repo/releases/latest/download"
    } else {
        "https://github.com/$repo/releases/download/$version"
    }

    $tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("butter-" + [guid]::NewGuid())
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Write-Host "Downloading butter ($version) for $target"
        Invoke-WebRequest "$base/$asset" -OutFile (Join-Path $tmp $asset) -UseBasicParsing
        Invoke-WebRequest "$base/SHA256SUMS" -OutFile (Join-Path $tmp 'SHA256SUMS') -UseBasicParsing

        $line = Get-Content (Join-Path $tmp 'SHA256SUMS') | Where-Object { $_ -match "\s\*?$([regex]::Escape($asset))$" }
        if (-not $line) { throw "The checksums don't list $asset." }
        $expected = ($line -split '\s+')[0]
        $actual = (Get-FileHash (Join-Path $tmp $asset) -Algorithm SHA256).Hash
        if ($actual -ne $expected) { throw "$asset doesn't match its checksum." }

        Expand-Archive (Join-Path $tmp $asset) -DestinationPath $tmp
        New-Item -ItemType Directory -Force -Path $installDir | Out-Null
        foreach ($bin in 'butter.exe', 'btr.exe') {
            Copy-Item (Join-Path $tmp "butter-$target\$bin") (Join-Path $installDir $bin) -Force
        }
    } finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not (($userPath -split ';') -contains $installDir)) {
        [Environment]::SetEnvironmentVariable('Path', "$installDir;$userPath", 'User')
        $env:Path = "$installDir;$env:Path"
        Write-Host "Added $installDir to your PATH. Open a new terminal to use it."
    }
    $installed = & (Join-Path $installDir 'butter.exe') --version
    Write-Host "Installed $installed in $installDir"
    Write-Host 'Run `butter setup` to get started.'
}

Install-Butter
