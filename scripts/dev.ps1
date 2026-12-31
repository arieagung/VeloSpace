[CmdletBinding()]
param(
    [switch]$Rust,
    [switch]$UiOnly,
    [switch]$Run,
    [switch]$FastTest,
    [ValidateSet("Debug", "Release")]
    [string]$Configuration = "Release"
)

$ErrorActionPreference = "Stop"
$swTotal = [System.Diagnostics.Stopwatch]::StartNew()

$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if ((Test-Path $cargoBin) -and ($env:Path -notlike "*$cargoBin*")) {
    $env:Path = "$cargoBin;$env:Path"
}

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$repoRoot = (Resolve-Path (Join-Path $scriptDir "..")).Path
$csproj = Join-Path $repoRoot "gui\VeloSpace.App\VeloSpace.App.csproj"
$ffiDll = Join-Path $repoRoot "target\x86_64-pc-windows-msvc\release\velospace_ffi.dll"
$outDir = Join-Path $repoRoot "gui\VeloSpace.App\bin\x64\$Configuration\net9.0-windows10.0.26100.0\win-x64"
$exePath = Join-Path $outDir "velospace.exe"

Push-Location $repoRoot
try {
    # 1. Decide whether Rust FFI DLL needs an incremental x64 rebuild (never builds ARM64/MSIX/MSI).
    $needsRust = $false
    if (-not $UiOnly) {
        if ($Rust -or -not (Test-Path $ffiDll)) {
            $needsRust = $true
        } else {
            $dllTime = (Get-Item $ffiDll).LastWriteTimeUtc
            $newerRust = Get-ChildItem -Path (Join-Path $repoRoot "crates") -Recurse -File -Include *.rs,Cargo.toml |
                Where-Object { $_.FullName -notmatch '\\velospace-shellext\\' -and $_.LastWriteTimeUtc -gt $dllTime } |
                Select-Object -First 1
            if ($null -ne $newerRust) {
                $needsRust = $true
            }
        }
    }

    if ($needsRust) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Write-Host "[dev] Building Rust velospace-ffi (x64 release, incremental)..."
        cargo build --release -p velospace-ffi --target x86_64-pc-windows-msvc
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
        Write-Host ("[dev] Rust FFI ready in {0:F1}s" -f $sw.Elapsed.TotalSeconds)
    } else {
        Write-Host "[dev] Rust unchanged - skipping cargo build."
    }

    if ($FastTest) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Write-Host "[dev] Running fast Rust unit tests (x64)..."
        cargo test -p velospace-core --lib --target x86_64-pc-windows-msvc
        if ($LASTEXITCODE -ne 0) { throw "cargo test failed with exit code $LASTEXITCODE" }
        Write-Host ("[dev] Fast tests passed in {0:F1}s" -f $sw.Elapsed.TotalSeconds)
    }

    # 2. Fast incremental WinUI 3 x64 build (skips self-contained publish copy, ARM64, MSIX, WiX).
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $assetsJson = Join-Path $repoRoot "gui\VeloSpace.App\obj\project.assets.json"
    $dotnetArgs = @(
        "build", $csproj,
        "-c", $Configuration,
        "-p:Platform=x64",
        "-r", "win-x64",
        "-v:minimal"
    )
    if (Test-Path $assetsJson) {
        $dotnetArgs += "--no-restore"
    }

    Write-Host "[dev] Building WinUI 3 app (x64 $Configuration, incremental)..."
    & dotnet @dotnetArgs
    if ($LASTEXITCODE -ne 0) { throw "dotnet build failed with exit code $LASTEXITCODE" }
    Write-Host ("[dev] WinUI 3 ready in {0:F1}s (total {1:F1}s)" -f $sw.Elapsed.TotalSeconds, $swTotal.Elapsed.TotalSeconds)
    Write-Host "[dev] Output: $exePath"

    if ($Run) {
        Write-Host "[dev] Launching $exePath ..."
        Start-Process -FilePath $exePath -WorkingDirectory $outDir
    }
} finally {
    Pop-Location
}
