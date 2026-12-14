param(
    [string]$Repo = "SIgahoga1/agy-turbo",
    [string]$Version = "latest",
    [switch]$FromSource
)

$ErrorActionPreference = "Stop"

$GeminiDir = Join-Path $env:USERPROFILE ".gemini\config"
$PluginDir = Join-Path $GeminiDir "plugins\agy-turbo"
$BinDir    = Join-Path $PluginDir "bin"
$BinPath   = Join-Path $BinDir "agy-turbo.exe"
$ConfigPath = Join-Path $GeminiDir "config.json"

Write-Host "[agy-turbo] Installing into $PluginDir ..." -ForegroundColor Cyan

New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $PluginDir "rules") | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $PluginDir "assets") | Out-Null

if ($FromSource) {
    $ScriptRoot = Split-Path -Parent $PSScriptRoot
    if (-not (Test-Path (Join-Path $ScriptRoot "Cargo.toml"))) {
        throw "Cargo.toml not found next to scripts/install.ps1. Clone the repository first."
    }
    Write-Host "[agy-turbo] Building from source (--profile dist) ..."
    Push-Location $ScriptRoot
    try {
        cargo build --profile dist
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
        $TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $ScriptRoot "target" }
        $BuiltExe = Join-Path $TargetDir "dist\agy-turbo.exe"
        if (-not (Test-Path $BuiltExe)) { throw "Built binary not found at $BuiltExe" }
        if (Test-Path $BinPath) { Move-Item -Force $BinPath "$BinPath.old" -ErrorAction SilentlyContinue }
        Copy-Item -Force $BuiltExe $BinPath
        Copy-Item -Force (Join-Path $ScriptRoot "plugin\plugin.json") (Join-Path $PluginDir "plugin.json")
        Copy-Item -Force (Join-Path $ScriptRoot "plugin\mcp_config.json") (Join-Path $PluginDir "mcp_config.json")
        Copy-Item -Force (Join-Path $ScriptRoot "plugin\rules\AGENTS.md") (Join-Path $PluginDir "rules\AGENTS.md")
        Copy-Item -Force (Join-Path $ScriptRoot "plugin\assets\logo.svg") (Join-Path $PluginDir "assets\logo.svg")
        Copy-Item -Force (Join-Path $ScriptRoot "plugin\assets\icon.jpg") (Join-Path $PluginDir "assets\icon.jpg")
    } finally {
        Pop-Location
    }
} else {
    $ApiUrl = if ($Version -eq "latest") {
        "https://api.github.com/repos/$Repo/releases/latest"
    } else {
        "https://api.github.com/repos/$Repo/releases/tags/$Version"
    }
    $Headers = @{ "User-Agent" = "agy-turbo-installer" }
    $Release = Invoke-RestMethod -Uri $ApiUrl -Headers $Headers
    $ZipAsset = $Release.assets | Where-Object { $_.name -eq "agy-turbo-windows-x64.zip" } | Select-Object -First 1
    $SumAsset = $Release.assets | Where-Object { $_.name -eq "SHA256SUMS.txt" } | Select-Object -First 1
    if (-not $ZipAsset) { throw "Release asset agy-turbo-windows-x64.zip not found in $ApiUrl" }

    $TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("agy-turbo-inst-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
    try {
        $ZipPath = Join-Path $TmpDir "agy-turbo-windows-x64.zip"
        Invoke-WebRequest -Uri $ZipAsset.browser_download_url -OutFile $ZipPath -Headers $Headers
        if ($SumAsset) {
            $SumPath = Join-Path $TmpDir "SHA256SUMS.txt"
            Invoke-WebRequest -Uri $SumAsset.browser_download_url -OutFile $SumPath -Headers $Headers
            $Expected = ((Get-Content $SumPath | Select-String "agy-turbo-windows-x64.zip").ToString().Trim() -split '\s+')[0].ToLowerInvariant()
            $Actual   = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLowerInvariant()
            if ($Actual -ne $Expected) { throw "SHA256 mismatch! Expected $Expected, got $Actual" }
            Write-Host "[agy-turbo] SHA256 verified: $Actual" -ForegroundColor Green
        }
        if (Test-Path $BinPath) { Move-Item -Force $BinPath "$BinPath.old" -ErrorAction SilentlyContinue }
        Expand-Archive -Path $ZipPath -DestinationPath $PluginDir -Force
    } finally {
        Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
    }
}

# Stamp exact binary path in hooks.json to avoid cmd.exe shell wrapper overhead (~6 ms hook)
$EscBin = $BinPath.Replace('\', '\\')
$HooksJson = @"
{
  "agy-turbo-snapshot": {
    "SessionStart": [
      {
        "type": "command",
        "command": "$EscBin snapshot",
        "timeout": 3
      }
    ]
  }
}
"@
[System.IO.File]::WriteAllText((Join-Path $PluginDir "hooks.json"), $HooksJson, [System.Text.UTF8Encoding]::new($false))

# Enable plugin in Antigravity config.json (with backup)
if (Test-Path $ConfigPath) {
    Copy-Item -Force $ConfigPath "$ConfigPath.bak"
    $Cfg = Get-Content -Raw $ConfigPath | ConvertFrom-Json
    if (-not ($Cfg.PSObject.Properties.Name -contains "plugins")) {
        $Cfg | Add-Member -NotePropertyName "plugins" -NotePropertyValue ([pscustomobject]@{})
    }
    if (-not ($Cfg.plugins.PSObject.Properties.Name -contains "enabled")) {
        $Cfg.plugins | Add-Member -NotePropertyName "enabled" -NotePropertyValue @()
    }
    $Enabled = [System.Collections.Generic.List[string]]::new()
    foreach ($item in $Cfg.plugins.enabled) { $Enabled.Add([string]$item) }
    if (-not $Enabled.Contains("agy-turbo")) {
        $Enabled.Add("agy-turbo")
        $Cfg.plugins.enabled = $Enabled.ToArray()
        $JsonOut = $Cfg | ConvertTo-Json -Depth 16
        [System.IO.File]::WriteAllText($ConfigPath, $JsonOut, [System.Text.UTF8Encoding]::new($false))
        Write-Host "[agy-turbo] Enabled in $ConfigPath (backup saved to config.json.bak)" -ForegroundColor Green
    }
}

$VerOut = & $BinPath --version
Write-Host "[agy-turbo] Installed: $VerOut" -ForegroundColor Green
Write-Host "[agy-turbo] Restart Antigravity to activate the plugin." -ForegroundColor Yellow
