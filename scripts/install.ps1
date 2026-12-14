param(
    [string]$Repo = "SIgahoga1/agy-turbo",
    [string]$Version = "latest",
    [string]$PluginDir = "",
    [switch]$FromSource,
    [switch]$SkipChecksum,
    [switch]$NoConfigEdit
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

if (-not [Environment]::Is64BitOperatingSystem) {
    throw "agy-turbo requires 64-bit Windows (x64)."
}
if ($Repo -notmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') {
    throw "Invalid GitHub repository format: $Repo"
}

$GeminiDir  = Join-Path $env:USERPROFILE ".gemini\config"
if ([string]::IsNullOrWhiteSpace($PluginDir)) {
    $PluginDir = Join-Path $GeminiDir "plugins\agy-turbo"
}
$BinDir     = Join-Path $PluginDir "bin"
$BinPath    = Join-Path $BinDir "agy-turbo.exe"
$ConfigPath = Join-Path $GeminiDir "config.json"

Write-Host "[agy-turbo] Installing into $PluginDir ..." -ForegroundColor Cyan

$TmpDir   = Join-Path ([System.IO.Path]::GetTempPath()) ("agy-turbo-inst-" + [guid]::NewGuid().ToString("N"))
$StageDir = Join-Path $TmpDir "stage"
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

try {
    if ($FromSource) {
        if ([string]::IsNullOrWhiteSpace($PSScriptRoot)) {
            throw "-FromSource requires running scripts/install.ps1 from a cloned repository."
        }
        $ScriptRoot = Split-Path -Parent $PSScriptRoot
        if (-not (Test-Path (Join-Path $ScriptRoot "Cargo.toml"))) {
            throw "Cargo.toml not found next to scripts/install.ps1. Clone the repository first."
        }
        Write-Host "[agy-turbo] Building from source (--locked --profile dist) ..."
        Push-Location $ScriptRoot
        try {
            cargo build --locked --profile dist
            if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit $LASTEXITCODE)" }
            $TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $ScriptRoot "target" }
            $BuiltExe  = Join-Path $TargetDir "dist\agy-turbo.exe"
            if (-not (Test-Path $BuiltExe)) { throw "Built binary not found at $BuiltExe" }
            New-Item -ItemType Directory -Force -Path (Join-Path $StageDir "bin"), (Join-Path $StageDir "rules"), (Join-Path $StageDir "assets"), (Join-Path $StageDir "scripts") | Out-Null
            Copy-Item -Force $BuiltExe (Join-Path $StageDir "bin\agy-turbo.exe")
            Copy-Item -Force (Join-Path $ScriptRoot "plugin\plugin.json") (Join-Path $StageDir "plugin.json")
            Copy-Item -Force (Join-Path $ScriptRoot "plugin\mcp_config.json") (Join-Path $StageDir "mcp_config.json")
            Copy-Item -Force (Join-Path $ScriptRoot "plugin\hooks.json") (Join-Path $StageDir "hooks.json")
            Copy-Item -Force (Join-Path $ScriptRoot "plugin\rules\AGENTS.md") (Join-Path $StageDir "rules\AGENTS.md")
            Copy-Item -Force (Join-Path $ScriptRoot "plugin\assets\logo.svg") (Join-Path $StageDir "assets\logo.svg")
            Copy-Item -Force (Join-Path $ScriptRoot "scripts\install.ps1") (Join-Path $StageDir "scripts\install.ps1")
            Copy-Item -Force (Join-Path $ScriptRoot "scripts\uninstall.ps1") (Join-Path $StageDir "scripts\uninstall.ps1")
        } finally {
            Pop-Location
        }
    } else {
        $BaseUrl = if ($Version -eq "latest") {
            "https://github.com/$Repo/releases/latest/download"
        } else {
            $Tag = if ($Version.StartsWith("v") -or $Version.StartsWith("V")) { $Version } else { "v$Version" }
            if ($Tag -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+([.-][A-Za-z0-9.]+)?$') {
                throw "Invalid release version tag: $Version"
            }
            "https://github.com/$Repo/releases/download/$Tag"
        }
        $Headers = @{ "User-Agent" = "agy-turbo-installer" }
        $ZipUrl  = "$BaseUrl/agy-turbo-windows-x64.zip"
        $SumUrl  = "$BaseUrl/SHA256SUMS.txt"
        $ZipPath = Join-Path $TmpDir "agy-turbo-windows-x64.zip"

        Write-Host "[agy-turbo] Downloading $ZipUrl ..."
        Invoke-WebRequest -UseBasicParsing -Uri $ZipUrl -OutFile $ZipPath -Headers $Headers

        if (-not $SkipChecksum) {
            $SumPath = Join-Path $TmpDir "SHA256SUMS.txt"
            try {
                Invoke-WebRequest -UseBasicParsing -Uri $SumUrl -OutFile $SumPath -Headers $Headers
            } catch {
                throw "Failed to download SHA256SUMS.txt (fail-closed). Pass -SkipChecksum only if you accept unverified downloads. Error: $_"
            }
            $MatchLine = Get-Content -Path $SumPath | Select-String -SimpleMatch "agy-turbo-windows-x64.zip" | Select-Object -First 1
            if (-not $MatchLine) {
                throw "SHA256SUMS.txt does not contain an entry for agy-turbo-windows-x64.zip"
            }
            $Expected = ($MatchLine.Line.Trim() -split '\s+')[0].ToLowerInvariant()
            if ($Expected -notmatch '^[0-9a-f]{64}$') {
                throw "Malformed SHA256 checksum in SHA256SUMS.txt: '$Expected'"
            }
            $Actual = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLowerInvariant()
            if ($Actual -ne $Expected) {
                throw "SHA256 mismatch! Expected $Expected, got $Actual"
            }
            Write-Host "[agy-turbo] SHA256 verified: $Actual" -ForegroundColor Green
        } else {
            Write-Host "[agy-turbo] WARNING: SHA256 verification skipped (-SkipChecksum)." -ForegroundColor Yellow
        }

        Expand-Archive -Path $ZipPath -DestinationPath $StageDir -Force
    }

    # Verify staged binary before touching live installation
    $StageExe = Join-Path $StageDir "bin\agy-turbo.exe"
    if (-not (Test-Path $StageExe)) { throw "Staged binary missing at $StageExe" }
    $VerOut = & $StageExe --version
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($VerOut)) {
        throw "Staged binary failed --version smoke test"
    }

    New-Item -ItemType Directory -Force -Path $BinDir, (Join-Path $PluginDir "rules"), (Join-Path $PluginDir "assets"), (Join-Path $PluginDir "scripts") | Out-Null

    # Sweep any unlocked old rotated binaries from prior upgrades
    Get-ChildItem -Path $BinDir -Filter "agy-turbo.exe.old*" -ErrorAction SilentlyContinue | ForEach-Object {
        Remove-Item -Force $_.FullName -ErrorAction SilentlyContinue
    }

    $RotatedExe = $null
    try {
        if (Test-Path $BinPath) {
            $RotatedExe = "$BinPath.old.$([DateTime]::UtcNow.Ticks)"
            Move-Item -Force $BinPath $RotatedExe
        }
        Copy-Item -Force $StageExe $BinPath
        foreach ($rel in @("plugin.json", "mcp_config.json", "hooks.json", "rules\AGENTS.md", "assets\logo.svg", "scripts\install.ps1", "scripts\uninstall.ps1")) {
            $srcFile = Join-Path $StageDir $rel
            if (Test-Path $srcFile) {
                Copy-Item -Force $srcFile (Join-Path $PluginDir $rel)
            }
        }
    } catch {
        if ($RotatedExe -and (Test-Path $RotatedExe) -and -not (Test-Path $BinPath)) {
            Move-Item -Force $RotatedExe $BinPath -ErrorAction SilentlyContinue
        }
        throw "Atomic upgrade failed (restored previous binary if rotated): $_"
    }

    # Clean up rotated backup if not locked by a running Antigravity session
    if ($RotatedExe -and (Test-Path $RotatedExe)) {
        Remove-Item -Force $RotatedExe -ErrorAction SilentlyContinue
    }

    # Enable plugin in Antigravity config.json using official map schema plugins."agy-turbo".enabled
    $DefaultPluginDir = Join-Path $GeminiDir "plugins\agy-turbo"
    if ((-not $NoConfigEdit) -and ($PluginDir.TrimEnd('\').ToLowerInvariant() -eq $DefaultPluginDir.TrimEnd('\').ToLowerInvariant())) {
        $CliEnabled = $false
        $AgyCmd = Get-Command "agy" -ErrorAction SilentlyContinue
        if ($AgyCmd) {
            try {
                & $AgyCmd.Source plugin enable agy-turbo 2>$null | Out-Null
                if ($LASTEXITCODE -eq 0) { $CliEnabled = $true }
            } catch {
                $CliEnabled = $false
            }
        }
        if ((-not $CliEnabled) -and (Test-Path $ConfigPath)) {
            $Cfg = Get-Content -Raw -Path $ConfigPath | ConvertFrom-Json
            $Mutated = $false
            if (-not ($Cfg.PSObject.Properties.Name -contains "plugins") -or $null -eq $Cfg.plugins) {
                $Cfg | Add-Member -NotePropertyName "plugins" -NotePropertyValue ([pscustomobject]@{}) -Force
                $Mutated = $true
            }
            # Remove legacy bogus plugins.enabled array written by v0.1.0 installer if present
            if ($Cfg.plugins.PSObject.Properties.Name -contains "enabled") {
                $Cfg.plugins.PSObject.Properties.Remove("enabled")
                $Mutated = $true
            }
            $Entry = $Cfg.plugins.PSObject.Properties["agy-turbo"]
            if ($null -eq $Entry -or $null -eq $Entry.Value) {
                $Cfg.plugins | Add-Member -NotePropertyName "agy-turbo" -NotePropertyValue ([pscustomobject]@{ enabled = $true }) -Force
                $Mutated = $true
            } elseif (-not ($Entry.Value.PSObject.Properties.Name -contains "enabled") -or (-not [bool]$Entry.Value.enabled)) {
                $Entry.Value | Add-Member -NotePropertyName "enabled" -NotePropertyValue $true -Force
                $Mutated = $true
            }
            if ($Mutated) {
                $Stamp = Get-Date -Format "yyyyMMddHHmmss"
                $BakPath = "$ConfigPath.bak.$Stamp"
                Copy-Item -Force $ConfigPath $BakPath
                $TmpCfg = "$ConfigPath.tmp.$PID"
                $JsonOut = $Cfg | ConvertTo-Json -Depth 16
                [System.IO.File]::WriteAllText($TmpCfg, $JsonOut, [System.Text.UTF8Encoding]::new($false))
                Move-Item -Force $TmpCfg $ConfigPath
                Write-Host "[agy-turbo] Enabled in $ConfigPath (backup saved to $BakPath)" -ForegroundColor Green
            }
        }
    }

    Write-Host "[agy-turbo] Installed: $VerOut" -ForegroundColor Green
    Write-Host "[agy-turbo] Self-update anytime with: `"$BinPath`" update" -ForegroundColor Cyan
    Write-Host "[agy-turbo] Restart Antigravity to load the updated MCP server." -ForegroundColor Yellow
} finally {
    if (Test-Path $TmpDir) {
        Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
    }
}
