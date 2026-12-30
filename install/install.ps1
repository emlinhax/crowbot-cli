# Installs crowbot for this user on Windows: the newest release's .exe, checked against the
# release's SHA256SUMS, then `crowbot install` (%LOCALAPPDATA%\Programs\crowbot, the user PATH,
# Apps & Features). Run it in PowerShell as
#   irm https://github.com/emlinhax/crowbot-cli/releases/latest/download/install.ps1 | iex
# CROWBOT_DOWNLOAD_URL fetches the files from elsewhere instead.
# CEILING: verifying the release signature needs minisign on the machine; when it is missing the
# script says so and prints the pinned key (data/release.toml [signature] keys) instead of failing.

# A script block, so `irm | iex` leaves no variables behind; errors throw, as `exit` would close
# the user's shell.
& {
    $ErrorActionPreference = 'Stop'
    # Windows PowerShell draws a progress bar per chunk, which makes a download crawl.
    $ProgressPreference = 'SilentlyContinue'
    # Windows PowerShell 5 may not offer TLS 1.2, which GitHub requires.
    [Net.ServicePointManager]::SecurityProtocol =
        [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $base = $env:CROWBOT_DOWNLOAD_URL
    if (-not $base) { $base = 'https://github.com/emlinhax/crowbot-cli/releases/latest/download' }
    $releaseKey = 'RWSNmPrBe2CCfeQes8FVEwo92i2aTq+AFUHjHwv8gMG7Wl4CuSfgXABQ'

    # A 32-bit PowerShell on 64-bit Windows names the machine in PROCESSOR_ARCHITEW6432.
    $arch = $env:PROCESSOR_ARCHITEW6432
    if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    # Windows 11 on ARM runs the x64 build under emulation.
    if ($arch -ne 'AMD64' -and $arch -ne 'ARM64') {
        throw "crowbot: no release runs on $arch Windows yet; there is a build for Windows x64"
    }
    $file = 'crowbot-x86_64-pc-windows-msvc.exe'

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('crowbot-' + [Guid]::NewGuid())
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        $exe = Join-Path $tmp $file
        $sums = Join-Path $tmp 'SHA256SUMS'
        $sig = Join-Path $tmp 'SHA256SUMS.minisig'
        Write-Host "crowbot: downloading $file"
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$file" -OutFile $exe
        Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums
        $haveSig = $true
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS.minisig" -OutFile $sig
        } catch {
            $haveSig = $false
        }
        if (Get-Command minisign -ErrorAction SilentlyContinue) {
            if (-not $haveSig) {
                throw 'crowbot: SHA256SUMS.minisig is missing; nothing was installed'
            }
            & minisign -V -q -P $releaseKey -m $sums -x $sig
            if ($LASTEXITCODE -ne 0) {
                throw 'crowbot: SHA256SUMS signature check failed; nothing was installed'
            }
        } else {
            Write-Host 'crowbot: minisign not found; SHA256SUMS signature was not verified.'
            Write-Host "crowbot: pinned release key: $releaseKey"
        }

        $want = Get-Content $sums | ForEach-Object {
            $hex, $name = $_ -split '\s+', 2
            if ($name -and $name.TrimStart('*') -eq $file) { $hex.ToLower() }
        } | Select-Object -First 1
        $got = (Get-FileHash -Algorithm SHA256 -Path $exe).Hash.ToLower()
        if (-not $want -or $want -ne $got) {
            throw "crowbot: $file does not match SHA256SUMS; nothing was installed"
        }

        & $exe install
        if ($LASTEXITCODE -ne 0) { throw 'crowbot: the install did not finish' }
    } finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }
}
