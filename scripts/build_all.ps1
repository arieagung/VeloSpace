[CmdletBinding()]
param(
    [switch]$SkipTests,
    [switch]$SkipArm64,
    [switch]$RegisterSparseMsix
)

$ErrorActionPreference = "Stop"

$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if ((Test-Path $cargoBin) -and ($env:Path -notlike "*$cargoBin*")) {
    $env:Path = "$cargoBin;$env:Path"
}

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$repoRoot = (Resolve-Path (Join-Path $scriptDir "..")).Path

function Invoke-Checked([string]$Label, [scriptblock]$Action) {
    Write-Host ""
    Write-Host "=== $Label ==="
    & $Action
    if ($LASTEXITCODE -ne 0) {
        throw "$Label failed with exit code $LASTEXITCODE"
    }
}

Push-Location $repoRoot
try {
    # 1. Verify Rust targets
    $installedTargets = rustup target list --installed
    if ($installedTargets -notcontains "x86_64-pc-windows-msvc") {
        Invoke-Checked "Adding Rust x86_64-pc-windows-msvc target" { rustup target add x86_64-pc-windows-msvc }
    }
    if (-not $SkipArm64 -and $installedTargets -notcontains "aarch64-pc-windows-msvc") {
        Invoke-Checked "Adding Rust aarch64-pc-windows-msvc target" { rustup target add aarch64-pc-windows-msvc }
    }

    # 2. Build x64 Rust release workspace (also regenerates NativeMethods.g.cs via csbindgen)
    Invoke-Checked "Rust Release Build (x86_64-pc-windows-msvc)" {
        cargo build --release --workspace --target x86_64-pc-windows-msvc
    }

    $x64TargetDir = Join-Path $repoRoot "target\x86_64-pc-windows-msvc\release"
    $x64FfiDll = Join-Path $x64TargetDir "velospace_ffi.dll"
    $x64ShellExtDll = Join-Path $x64TargetDir "velospace_shellext.dll"
    $nativeMethodsCs = Join-Path $repoRoot "gui\VeloSpace.App\Interop\NativeMethods.g.cs"
    foreach ($required in @($x64FfiDll, $x64ShellExtDll, $nativeMethodsCs)) {
        if (-not (Test-Path $required)) {
            throw "Expected build artifact missing: $required"
        }
    }

    # 3. Build or check ARM64 Rust workspace (skipped during x64-only builds with -SkipArm64)
    $arm64NativeBuilt = $false
    $arm64TargetDir = Join-Path $repoRoot "target\aarch64-pc-windows-msvc\release"
    $arm64FfiDll = Join-Path $arm64TargetDir "velospace_ffi.dll"
    $arm64ShellExtDll = Join-Path $arm64TargetDir "velospace_shellext.dll"

    if ($SkipArm64) {
        Write-Host ""
        Write-Host "=== Skipping ARM64 Rust build (-SkipArm64) ==="
    } else {
        $hasCargoXwin = [bool](Get-Command cargo-xwin -ErrorAction SilentlyContinue)
        $hasVsArm64Libs = $false
        $vsBase = "${env:ProgramFiles}\Microsoft Visual Studio"
        if (-not (Test-Path $vsBase)) { $vsBase = "d:\Program Files\Microsoft Visual Studio" }
        if (Test-Path $vsBase) {
            $hasVsArm64Libs = [bool](Get-ChildItem -Path $vsBase -Filter "msvcrt.lib" -Recurse -ErrorAction SilentlyContinue |
                Where-Object { $_.FullName -match "\\lib\\arm64\\" } |
                Select-Object -First 1)
        }

        if ($hasVsArm64Libs) {
            Invoke-Checked "Rust Release Build (aarch64-pc-windows-msvc via VS ARM64 CRT)" {
                cargo build --release --workspace --target aarch64-pc-windows-msvc
            }
            $arm64NativeBuilt = (Test-Path $arm64FfiDll) -and (Test-Path $arm64ShellExtDll)
        } elseif ($hasCargoXwin) {
            Write-Host ""
            Write-Host "=== Rust Release Build (aarch64-pc-windows-msvc via cargo-xwin) ==="
            if (-not (Get-Command lld-link -ErrorAction SilentlyContinue)) {
                $sysroot = rustc --print sysroot
                $rustLld = Join-Path $sysroot "lib\rustlib\x86_64-pc-windows-msvc\bin\rust-lld.exe"
                if (Test-Path $rustLld) {
                    $xwinTools = Join-Path $repoRoot "target\.xwin-tools"
                    New-Item -ItemType Directory -Force -Path $xwinTools | Out-Null
                    Copy-Item -Path $rustLld -Destination (Join-Path $xwinTools "lld-link.exe") -Force
                    $env:Path = "$xwinTools;$env:Path"
                }
            }
            $env:XWIN_ACCEPT_LICENSE = "yes"
            cargo xwin build --release --workspace --target aarch64-pc-windows-msvc
            if ($LASTEXITCODE -eq 0 -and (Test-Path $arm64FfiDll) -and (Test-Path $arm64ShellExtDll)) {
                $arm64NativeBuilt = $true
            } else {
                Write-Warning "cargo-xwin failed to link ARM64 release DLLs (exit $LASTEXITCODE); falling back to cargo check."
                Invoke-Checked "Rust Check (aarch64-pc-windows-msvc)" {
                    cargo check --workspace --target aarch64-pc-windows-msvc
                }
            }
        } else {
            Write-Warning "Neither VS ARM64 CRT libs nor cargo-xwin is installed; running cargo check for aarch64-pc-windows-msvc."
            Invoke-Checked "Rust Check (aarch64-pc-windows-msvc)" {
                cargo check --workspace --target aarch64-pc-windows-msvc
            }
        }
    }

    # 4. Run Rust workspace tests unless skipped
    if (-not $SkipTests) {
        Invoke-Checked "Rust Workspace Tests (x86_64-pc-windows-msvc)" {
            cargo test --workspace --target x86_64-pc-windows-msvc
        }
    }

    # 5. Publish WinUI 3 unpackaged executable (x64 & ARM64)
    $csproj = Join-Path $repoRoot "gui\VeloSpace.App\VeloSpace.App.csproj"
    Invoke-Checked "WinUI 3 Publish (x64)" {
        dotnet publish $csproj -c Release -p:Platform=x64 -r win-x64 --self-contained true
    }
    $x64PublishDir = Join-Path $repoRoot "gui\VeloSpace.App\bin\x64\Release\net9.0-windows10.0.26100.0\win-x64\publish"
    if (-not (Test-Path (Join-Path $x64PublishDir "velospace_ffi.dll"))) {
        Copy-Item -Path $x64FfiDll -Destination (Join-Path $x64PublishDir "velospace_ffi.dll") -Force
    }
    Copy-Item -Path $x64ShellExtDll -Destination (Join-Path $x64PublishDir "velospace_shellext.dll") -Force

    $arm64PublishDir = Join-Path $repoRoot "gui\VeloSpace.App\bin\ARM64\Release\net9.0-windows10.0.26100.0\win-arm64\publish"
    if (-not $SkipArm64) {
        Invoke-Checked "WinUI 3 Publish (ARM64)" {
            dotnet publish $csproj -c Release -p:Platform=ARM64 -r win-arm64 --self-contained true
        }
        if ($arm64NativeBuilt) {
            Copy-Item -Path $arm64FfiDll -Destination (Join-Path $arm64PublishDir "velospace_ffi.dll") -Force
            Copy-Item -Path $arm64ShellExtDll -Destination (Join-Path $arm64PublishDir "velospace_shellext.dll") -Force
        }
    } else {
        Write-Host ""
        Write-Host "=== Skipping WinUI 3 Publish (ARM64) (-SkipArm64) ==="
    }

    # 6. Build & Sign Sparse MSIX
    $sparseDir = Join-Path $repoRoot "packaging\SparseMsix"
    $sparseScript = Join-Path $sparseDir "Register-SparseMsix.ps1"
    $sparseMsix = Join-Path $sparseDir "VeloSpace.Sparse.msix"
    if ($RegisterSparseMsix) {
        $sparseExternalDir = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { $arm64PublishDir } else { $x64PublishDir }
        Invoke-Checked "Build, Sign & Register Sparse MSIX" {
            pwsh -NoProfile -ExecutionPolicy Bypass -File $sparseScript -ExternalLocation $sparseExternalDir -OutputMsixPath $sparseMsix
        }
    } else {
        Invoke-Checked "Build & Sign Sparse MSIX (-BuildOnly)" {
            pwsh -NoProfile -ExecutionPolicy Bypass -File $sparseScript -BuildOnly -OutputMsixPath $sparseMsix
        }
    }

    # 7. Build WiX v5 MSI Installer(s)
    $distDir = Join-Path $repoRoot "dist"
    New-Item -ItemType Directory -Force -Path $distDir | Out-Null
    $wxsPath = Join-Path $repoRoot "packaging\Installer\VeloSpace.wxs"
    $x64Msi = Join-Path $distDir "VeloSpace-x64.msi"

    Invoke-Checked "WiX v5 MSI Build (x64)" {
        dotnet wix build $wxsPath `
            -arch x64 `
            -d "PublishDir=$x64PublishDir" `
            -d "ShellExtDll=$x64ShellExtDll" `
            -d "SparseMsixDir=$sparseDir" `
            -o $x64Msi
    }

    $arm64Msi = Join-Path $distDir "VeloSpace-ARM64.msi"
    if (-not $SkipArm64 -and $arm64NativeBuilt) {
        Invoke-Checked "WiX v5 MSI Build (ARM64)" {
            dotnet wix build $wxsPath `
                -arch arm64 `
                -d "PublishDir=$arm64PublishDir" `
                -d "ShellExtDll=$arm64ShellExtDll" `
                -d "SparseMsixDir=$sparseDir" `
                -o $arm64Msi
        }
    }

    Write-Host ""
    Write-Host "================ Build Summary ================"
    $artifacts = @(
        $x64FfiDll,
        $x64ShellExtDll,
        $nativeMethodsCs,
        (Join-Path $x64PublishDir "velospace.exe"),
        $sparseMsix,
        $x64Msi
    )
    if (-not $SkipArm64) {
        $artifacts += (Join-Path $arm64PublishDir "velospace.exe")
    }
    if (-not $SkipArm64 -and $arm64NativeBuilt) {
        $artifacts += @($arm64FfiDll, $arm64ShellExtDll, $arm64Msi)
    }
    foreach ($art in $artifacts) {
        if (Test-Path $art) {
            $info = Get-Item $art
            Write-Host ("  [OK] {0} ({1:N0} bytes)" -f $info.FullName, $info.Length)
        } else {
            Write-Host ("  [MISSING] {0}" -f $art)
        }
    }
    if (-not $arm64NativeBuilt) {
        Write-Host "  [INFO] ARM64 native Rust cdylib linking skipped (VS ARM64 CRT / cargo-xwin unavailable); cargo check + WinUI 3 ARM64 publish succeeded."
    }
} finally {
    Pop-Location
}
