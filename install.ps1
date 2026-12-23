# Install Crowmark on Windows (x64). In PowerShell:
#
#   irm https://raw.githubusercontent.com/snehangsude/crowmark/main/install.ps1 | iex
#
# Downloads the latest release (or $env:CROWMARK_VERSION, e.g. v0.1.0), checks
# it against the release's SHA256SUMS and puts crowmark.exe in
# %LOCALAPPDATA%\Programs\crowmark (or $env:CROWMARK_INSTALL_DIR), which is
# added to your user PATH. No admin rights. $env:CROWMARK_RELEASES_URL points
# it at another copy of the releases (for testing).

function Install-Crowmark {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    if ($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) {
        throw 'This installer is for Windows. On macOS and Linux: curl -fsSL https://raw.githubusercontent.com/snehangsude/crowmark/main/install.sh | sh'
    }
    $arch = $null
    try { $arch = [string][System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture } catch { }
    if (-not $arch) {
        $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    }
    if ($arch -notin @('X64', 'AMD64')) {
        throw "Crowmark's Windows release is for x64 only (this is $arch); sbx needs Windows 11 x64."
    }
    # Windows PowerShell 5.1 may not offer TLS 1.2 by default.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $releases = if ($env:CROWMARK_RELEASES_URL) { $env:CROWMARK_RELEASES_URL.TrimEnd('/') } else { 'https://github.com/snehangsude/crowmark/releases' }
    $dir = if ($env:CROWMARK_INSTALL_DIR) { $env:CROWMARK_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\crowmark' }
    $target = 'x86_64-pc-windows-msvc'

    $tag = $env:CROWMARK_VERSION
    if (-not $tag) {
        # releases/latest redirects to releases/tag/<tag>.
        $location = $null
        try {
            $req = [System.Net.WebRequest]::Create("$releases/latest")
            $req.AllowAutoRedirect = $false
            $resp = $req.GetResponse()
            $location = $resp.Headers['Location']
            $resp.Close()
        } catch { }
        if ($location -notmatch '/tag/([^/?#]+)$') {
            throw "Couldn't find the latest release at $releases (none published yet?). Set `$env:CROWMARK_VERSION = 'v0.1.0', or build from source."
        }
        $tag = $Matches[1]
    }
    if (-not $tag.StartsWith('v')) { $tag = "v$tag" }
    if ($tag -notmatch '^v[0-9][A-Za-z0-9._+-]*$') {
        throw "CROWMARK_VERSION should look like v0.1.0 (got $tag)"
    }

    $name = "crowmark-$tag-$target"
    $asset = "$name.zip"
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("crowmark-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Write-Host "Downloading Crowmark $tag for $target"
        $zip = Join-Path $tmp $asset
        $sums = Join-Path $tmp 'SHA256SUMS'
        foreach ($f in @(@($asset, $zip), @('SHA256SUMS', $sums))) {
            try {
                Invoke-WebRequest -UseBasicParsing -Uri "$releases/download/$tag/$($f[0])" -OutFile $f[1]
            } catch {
                throw "Download failed: $releases/download/$tag/$($f[0]) ($($_.Exception.Message))"
            }
        }

        $want = $null
        foreach ($line in Get-Content -LiteralPath $sums) {
            $parts = $line.Trim() -split '\s+', 2
            if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq $asset) { $want = $parts[0].ToLowerInvariant(); break }
        }
        if (-not $want) { throw "$asset isn't listed in SHA256SUMS; not installing it" }
        $got = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant()
        if ($got -ne $want) { throw "Checksum mismatch for $asset (expected $want, got $got); not installing it" }
        Write-Host 'Checksum OK'

        Expand-Archive -LiteralPath $zip -DestinationPath $tmp -Force
        $new = Join-Path $tmp "$name\crowmark.exe"
        if (-not (Test-Path -LiteralPath $new)) { throw "$asset has no $name\crowmark.exe" }

        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $exe = Join-Path $dir 'crowmark.exe'
        $old = Join-Path $dir 'crowmark.exe.old'
        Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
        # A running exe can't be overwritten, but it can be renamed.
        if (Test-Path -LiteralPath $exe) { Move-Item -LiteralPath $exe -Destination $old -Force }
        Copy-Item -LiteralPath $new -Destination $exe -Force
        Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
        $version = & $exe --version
        if ($LASTEXITCODE -ne 0) { throw "Installed $exe, but it doesn't run on this machine" }
        Write-Host "Installed $version to $exe"
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }

    # Add to the user PATH (not the machine's), keeping %VARIABLES% unexpanded.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    try {
        $userPath = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $entries = @($userPath -split ';' | Where-Object { $_ })
        $known = $entries | Where-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -ieq $dir.TrimEnd('\') }
        if (-not $known) {
            $key.SetValue('Path', (($entries + $dir) -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
            # Tell Explorer and new terminals that the environment changed.
            [Environment]::SetEnvironmentVariable('CROWMARK_INSTALL_PING', '1', 'User')
            [Environment]::SetEnvironmentVariable('CROWMARK_INSTALL_PING', $null, 'User')
            Write-Host "Added $dir to your user PATH (new terminals will see it)."
        }
    } finally {
        $key.Close()
    }
    if (-not (($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -ieq $dir.TrimEnd('\') })) {
        $env:Path = "$env:Path;$dir"
    }

    Write-Host ''
    if (-not (Get-Command sbx -ErrorAction SilentlyContinue)) {
        Write-Host "Crowmark needs Docker's sbx: https://docs.docker.com/sandboxes-cli/install/ (then sbx login)"
    }
    Write-Host 'Next:'
    Write-Host '  crowmark doctor            # check sbx, virtualization, git'
    Write-Host '  crowmark service install   # start it now and at every login'
    Write-Host '  crowmark token show        # then open http://127.0.0.1:7878 and paste it'
}

Install-Crowmark
