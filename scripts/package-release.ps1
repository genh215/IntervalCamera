param(
    [string]$Version = "0.1.0",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root

$CargoExe = "cargo"
if (-not (Get-Command $CargoExe -ErrorAction SilentlyContinue)) {
    $FallbackCargo = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (Test-Path $FallbackCargo) {
        $CargoExe = $FallbackCargo
    } else {
        throw "cargo が見つかりません。Rust ツールチェーンをインストールしてください。"
    }
}

if (-not $SkipBuild) {
    Write-Host "==> Running cargo test..."
    & $CargoExe test
    if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }

    Write-Host "==> Building release binary..."
    & $CargoExe build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }
}

$ExePath = Join-Path $Root "target\release\interval-camera.exe"
if (-not (Test-Path $ExePath)) {
    throw "リリースバイナリが見つかりません: $ExePath"
}

# 1. Stage clean GitHub upload folder
$GithubDir = Join-Path $Root "github-upload"
if (Test-Path $GithubDir) {
    Remove-Item -Recurse -Force $GithubDir
}
New-Item -ItemType Directory -Path $GithubDir | Out-Null

$TopFiles = @("Cargo.toml", "Cargo.lock", "README.md", ".gitignore")
foreach ($file in $TopFiles) {
    $src = Join-Path $Root $file
    if (Test-Path $src) {
        Copy-Item $src -Destination (Join-Path $GithubDir $file)
    }
}

Copy-Item (Join-Path $Root "src") -Destination (Join-Path $GithubDir "src") -Recurse
Copy-Item (Join-Path $Root "scripts") -Destination (Join-Path $GithubDir "scripts") -Recurse

# 2. Build Release ZIP archive
$ReleaseDir = Join-Path $Root "release"
if (-not (Test-Path $ReleaseDir)) {
    New-Item -ItemType Directory -Path $ReleaseDir | Out-Null
}

$StagingName = "interval-camera-v$Version-windows-x86_64"
$StageDir = Join-Path $ReleaseDir $StagingName
$ZipPath = Join-Path $ReleaseDir "$StagingName.zip"

if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }

New-Item -ItemType Directory -Path $StageDir | Out-Null
Copy-Item $ExePath -Destination (Join-Path $StageDir "interval-camera.exe")
Copy-Item (Join-Path $Root "README.md") -Destination (Join-Path $StageDir "README.md")

Compress-Archive -Path (Join-Path $StageDir "*") -DestinationPath $ZipPath -CompressionLevel Optimal
Remove-Item -Recurse -Force $StageDir

Write-Host ""
Write-Host "Packaging completed successfully!"
Write-Host "  GitHub upload folder : $GithubDir"
Write-Host "  Release ZIP archive  : $ZipPath"
