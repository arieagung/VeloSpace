[CmdletBinding()]
param(
    [switch]$SelfElevate,
    [switch]$SkipBenchmarks
)

$ErrorActionPreference = "Stop"

$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if ((Test-Path $cargoBin) -and ($env:Path -notlike "*$cargoBin*")) {
    $env:Path = "$cargoBin;$env:Path"
}

$scriptPath = $MyInvocation.MyCommand.Path
$repoRoot = (Resolve-Path (Join-Path (Split-Path -Parent $scriptPath) "..")).Path

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]$identity
$isAdmin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)

if (-not $isAdmin) {
    if ($SelfElevate) {
        Write-Host "[verify_admin_tests] Relaunching elevated via UAC..."
        $argList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", "`"$scriptPath`"")
        if ($SkipBenchmarks) { $argList += "-SkipBenchmarks" }
        $proc = Start-Process -FilePath "pwsh" -ArgumentList $argList -Verb RunAs -Wait -PassThru
        exit $proc.ExitCode
    }

    Write-Warning "Administrator elevation is required to open raw NTFS volumes (`\\.\X:`) and verify System Volume Information / WinSxS capacity accuracy."
    Write-Host "Run this script from an elevated Administrator PowerShell, or re-run with `-SelfElevate`:"
    Write-Host "  pwsh -NoProfile -ExecutionPolicy Bypass -File `"$scriptPath`" -SelfElevate"
    exit 2
}

Push-Location $repoRoot
try {
    Write-Host "[1/3] Running elevated Engine A (raw `$MFT + IoRing + SVI/WinSxS + >=99.8% capacity accuracy) ignored tests..."
    cargo test --release -p velospace-core --test engine_a_tests -- --ignored --nocapture
    if ($LASTEXITCODE -ne 0) {
        throw "Elevated engine_a_tests failed with exit code $LASTEXITCODE"
    }

    Write-Host "[2/3] Running full workspace release test suite..."
    cargo test --release --workspace
    if ($LASTEXITCODE -ne 0) {
        throw "Workspace release tests failed with exit code $LASTEXITCODE"
    }

    if (-not $SkipBenchmarks) {
        Write-Host "[3/3] Running KPI benchmarks (kpi_bench & treemap_kpi_bench)..."
        cargo bench -p velospace-core --bench kpi_bench
        if ($LASTEXITCODE -ne 0) {
            throw "kpi_bench failed with exit code $LASTEXITCODE"
        }
        cargo bench -p velospace-render-d2d --bench treemap_kpi_bench
        if ($LASTEXITCODE -ne 0) {
            throw "treemap_kpi_bench failed with exit code $LASTEXITCODE"
        }
    } else {
        Write-Host "[3/3] Skipping benchmarks (-SkipBenchmarks)."
    }

    Write-Host "[verify_admin_tests] All elevated tests and benchmarks PASSED."
} finally {
    Pop-Location
}
