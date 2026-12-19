# Install the obsidian-agent binary on Windows from a GitHub release.
#
#   irm https://raw.githubusercontent.com/sukovanej/obsidian-agent/main/install.ps1 | iex
#
# Settings, all optional, as environment variables:
#   OA_VERSION         release to install, for example 0.3.0 (default: latest)
#   OA_INSTALL_DIR     where to put obsidian-agent.exe
#                      (default: %LOCALAPPDATA%\Programs\obsidian-agent). The
#                      daemon updates itself, so it needs write access here.
#   OA_NO_MODIFY_PATH  set to 1 to leave the user PATH alone
#   OA_RELEASES_URL    release download base, for testing
#                      (default: https://github.com/sukovanej/obsidian-agent/releases)
#
# Errors throw instead of calling exit, which would close the window that
# ran `irm | iex`.

& {
    $ErrorActionPreference = 'Stop'
    # Invoke-WebRequest's progress bar slows Windows PowerShell 5.1 downloads
    # to a crawl.
    $ProgressPreference = 'SilentlyContinue'
    # Windows PowerShell 5.1 may not offer TLS 1.2 by default; GitHub needs it.
    [Net.ServicePointManager]::SecurityProtocol =
        [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $releases = if ($env:OA_RELEASES_URL) { $env:OA_RELEASES_URL } else { 'https://github.com/sukovanej/obsidian-agent/releases' }
    $version = if ($env:OA_VERSION) { $env:OA_VERSION.TrimStart('v') } else { 'latest' }
    $dir = if ($env:OA_INSTALL_DIR) { $env:OA_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\obsidian-agent' }

    if ($env:OS -ne 'Windows_NT') {
        throw 'install.ps1 is for Windows; on macOS and Linux use install.sh'
    }
    # PROCESSOR_ARCHITEW6432 is set when a 32-bit shell runs on 64-bit Windows.
    $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    switch ($arch) {
        'AMD64' { }
        # Windows 11 on ARM runs x64 binaries under emulation.
        'ARM64' { Write-Host 'note: no ARM64 build yet; installing the x64 one, which Windows runs under emulation' }
        default { throw "no release binary for $arch" }
    }
    $asset = 'obsidian-agent-x86_64-pc-windows-msvc.exe'
    $url = if ($version -eq 'latest') { "$releases/latest/download/$asset" } else { "$releases/download/$version/$asset" }

    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $exe = Join-Path $dir 'obsidian-agent.exe'
    # In the install folder, so the final step is a rename. The daemon
    # deletes files with this prefix that a crash leaves behind.
    $tmp = Join-Path $dir ('.obsidian-agent-update-' + [IO.Path]::GetRandomFileName() + '.exe')
    $sumFile = "$tmp.sha256"
    try {
        Write-Host "downloading $url"
        Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $tmp
        Invoke-WebRequest -UseBasicParsing -Uri "$url.sha256" -OutFile $sumFile

        $expected = ((Get-Content -Raw $sumFile).Trim() -split '\s+')[0].ToLowerInvariant()
        # .NET rather than Get-FileHash, which Windows PowerShell can't load
        # when PSModulePath points at PowerShell 7's modules (for example when
        # started from pwsh).
        $sha = [Security.Cryptography.SHA256]::Create()
        $stream = [IO.File]::OpenRead($tmp)
        try {
            $actual = -join ($sha.ComputeHash($stream) | ForEach-Object { $_.ToString('x2') })
        } finally {
            $stream.Dispose()
            $sha.Dispose()
        }
        if ($expected -ne $actual) {
            throw "checksum mismatch: expected $expected, got $actual"
        }

        $installed = & $tmp --version
        if ($LASTEXITCODE -ne 0) { throw 'the downloaded binary does not run' }

        $old = "$exe.old"
        $movedAside = $false
        if (Test-Path $exe) {
            # A running daemon's binary can't be replaced, only renamed. The
            # daemon removes the .old file when it next starts.
            Remove-Item -Force -ErrorAction SilentlyContinue $old
            Move-Item -Force $exe $old
            $movedAside = $true
        }
        try {
            Move-Item -Force $tmp $exe
        } catch {
            if ($movedAside) { Move-Item -Force $old $exe }
            throw
        }
        Write-Host "installed $installed to $exe"
    } finally {
        Remove-Item -Force -ErrorAction SilentlyContinue $tmp, $sumFile
    }

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $onPath = @($userPath -split ';') -contains $dir
    if (-not $onPath -and $env:OA_NO_MODIFY_PATH -ne '1') {
        $newPath = if ($userPath) { "$userPath;$dir" } else { $dir }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        $env:Path = "$env:Path;$dir"
        Write-Host "added $dir to your user PATH; open a new terminal to use it"
    } elseif (-not $onPath) {
        Write-Host "note: $dir is not on your PATH"
    }
}
