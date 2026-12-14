param(
    [string]$PluginDir = "",
    [switch]$StopProcess,
    [switch]$NoConfigEdit
)

$ErrorActionPreference = "Stop"

$GeminiDir  = Join-Path $env:USERPROFILE ".gemini\config"
if ([string]::IsNullOrWhiteSpace($PluginDir)) {
    $PluginDir = Join-Path $GeminiDir "plugins\agy-turbo"
}
$BinPath    = Join-Path $PluginDir "bin\agy-turbo.exe"
$ConfigPath = Join-Path $GeminiDir "config.json"

# Preflight: fail fast before deleting manifests if our exact binary is still running
if (Test-Path $BinPath) {
    $NormBin = (Resolve-Path $BinPath).Path.ToLowerInvariant()
    $Running = @(Get-CimInstance Win32_Process -Filter "Name='agy-turbo.exe'" -ErrorAction SilentlyContinue | Where-Object {
        $_.ExecutablePath -and ($_.ExecutablePath.ToLowerInvariant() -eq $NormBin)
    })
    if ($Running.Count -gt 0) {
        if ($StopProcess) {
            foreach ($p in $Running) {
                Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
            }
            Start-Sleep -Milliseconds 300
        } else {
            Write-Error "[agy-turbo] Binary $BinPath is currently running (PID: $(($Running.ProcessId) -join ', ')). Close Antigravity or re-run with -StopProcess."
            exit 1
        }
    }
}

# Remove plugin entry from Antigravity config.json using official map schema
if ((-not $NoConfigEdit) -and (Test-Path $ConfigPath)) {
    $CliDone = $false
    $AgyCmd = Get-Command "agy" -ErrorAction SilentlyContinue
    if ($AgyCmd) {
        try {
            & $AgyCmd.Source plugin disable agy-turbo 2>$null | Out-Null
            if ($LASTEXITCODE -eq 0) { $CliDone = $true }
        } catch {
            $CliDone = $false
        }
    }
    $Cfg = Get-Content -Raw -Path $ConfigPath | ConvertFrom-Json
    $Mutated = $false
    if (($Cfg.PSObject.Properties.Name -contains "plugins") -and ($null -ne $Cfg.plugins)) {
        if ($Cfg.plugins.PSObject.Properties.Name -contains "agy-turbo") {
            $Cfg.plugins.PSObject.Properties.Remove("agy-turbo")
            $Mutated = $true
        }
        if ($Cfg.plugins.PSObject.Properties.Name -contains "enabled") {
            $Cfg.plugins.PSObject.Properties.Remove("enabled")
            $Mutated = $true
        }
    }
    if ($Mutated) {
        $Stamp = Get-Date -Format "yyyyMMddHHmmss"
        $BakPath = "$ConfigPath.bak.$Stamp"
        Copy-Item -Force $ConfigPath $BakPath
        $TmpCfg = "$ConfigPath.tmp.$PID"
        $JsonOut = $Cfg | ConvertTo-Json -Depth 16
        [System.IO.File]::WriteAllText($TmpCfg, $JsonOut, [System.Text.UTF8Encoding]::new($false))
        Move-Item -Force $TmpCfg $ConfigPath
        Write-Host "[agy-turbo] Removed from $ConfigPath (backup saved to $BakPath)" -ForegroundColor Green
    } elseif ($CliDone) {
        Write-Host "[agy-turbo] Disabled via agy CLI." -ForegroundColor Green
    }
}

if (Test-Path $PluginDir) {
    Remove-Item -Recurse -Force $PluginDir
    Write-Host "[agy-turbo] Removed $PluginDir" -ForegroundColor Green
} else {
    Write-Host "[agy-turbo] Plugin directory not found (already uninstalled)."
}
