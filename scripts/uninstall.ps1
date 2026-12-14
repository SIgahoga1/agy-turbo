$ErrorActionPreference = "Stop"

$GeminiDir  = Join-Path $env:USERPROFILE ".gemini\config"
$PluginDir  = Join-Path $GeminiDir "plugins\agy-turbo"
$ConfigPath = Join-Path $GeminiDir "config.json"

if (Test-Path $ConfigPath) {
    Copy-Item -Force $ConfigPath "$ConfigPath.bak"
    $Cfg = Get-Content -Raw $ConfigPath | ConvertFrom-Json
    if (($Cfg.PSObject.Properties.Name -contains "plugins") -and ($Cfg.plugins.PSObject.Properties.Name -contains "enabled")) {
        $Cfg.plugins.enabled = @($Cfg.plugins.enabled | Where-Object { $_ -ne "agy-turbo" })
        $JsonOut = $Cfg | ConvertTo-Json -Depth 16
        [System.IO.File]::WriteAllText($ConfigPath, $JsonOut, [System.Text.UTF8Encoding]::new($false))
        Write-Host "[agy-turbo] Removed from $ConfigPath (backup saved to config.json.bak)" -ForegroundColor Green
    }
}

if (Test-Path $PluginDir) {
    Remove-Item -Recurse -Force $PluginDir -ErrorAction SilentlyContinue
    if (Test-Path $PluginDir) {
        Write-Host "[agy-turbo] Binary is currently in use. Close Antigravity and delete $PluginDir." -ForegroundColor Yellow
    } else {
        Write-Host "[agy-turbo] Removed $PluginDir" -ForegroundColor Green
    }
} else {
    Write-Host "[agy-turbo] Plugin directory not found (already uninstalled)."
}
