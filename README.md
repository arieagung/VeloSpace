<div align="center">
  <img src="packaging/SparseMsix/Assets/Square150x150Logo.png" alt="VeloSpace Logo" width="96" height="96" />

  <h1>VeloSpace</h1>

  <p><strong>High-velocity, native Windows 11 disk space analyzer built with Rust, Direct2D, and WinUI 3.</strong></p>

  <p>
    <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg" /></a>
    <img alt="Platform: Windows 11" src="https://img.shields.io/badge/platform-Windows%2011%20(x64%20%7C%20ARM64)-0078D4.svg" />
    <img alt="Rust Edition 2024" src="https://img.shields.io/badge/Rust-2024%20Edition-orange.svg" />
    <img alt=".NET 9 + WinUI 3" src="https://img.shields.io/badge/.NET%209-WinUI%203-512BD4.svg" />
    <img alt="Status: Alpha" src="https://img.shields.io/badge/status-0.1.0--alpha-informational.svg" />
  </p>
</div>

---

VeloSpace is a native Windows 11 disk space analyzer engineered for raw scanning throughput, accurate system-folder accounting, zero-copy resumable sessions, and smooth GPU-accelerated visualization—without Electron or WebView2 overhead.

It combines a zero-GC **Rust** core engine and **Direct2D 1.3** treemap renderer with a thin **WinUI 3** Fluent Design shell connected through an auto-generated **C-ABI FFI** bridge (`csbindgen`).

## Key Features

- **Hybrid Dual-Engine Scanner**
  - **Engine A (Raw NTFS `$MFT` Streamer):** Reads NTFS volumes directly (`\\.\X:`) using Windows 11 `IoRing` (`IORING_OP_READ`) with pre-registered page-aligned buffers and multi-core record parsing.
  - **Engine B (`NtQueryDirectoryFileEx` Traverser):** Lock-free work-stealing directory traversal (`FileIdExtdDirectoryInfo`) for ReFS / Dev Drive, ExFAT, USB drives, SMB shares, and individual folders.
- **Accurate Storage Accounting**
  - Tracks **logical size** and **allocated size (size on disk)**, respecting NTFS compression and sparse files.
  - Detects **hard links** to avoid double-counting shared physical storage.
  - Handles **cloud placeholders** (OneDrive/Files On-Demand via Windows Cloud Files API) and **reparse points/junctions** safely without infinite loops.
  - Optional Administrator elevation enables `SeBackupPrivilege`, `SeRestorePrivilege`, `SeSecurityPrivilege`, and `SeManageVolumePrivilege` for visibility into protected folders such as `System Volume Information`, `WinSxS`, and `WindowsApps`.
- **Pause & Persistent Resume Across Restarts**
  - Zero-copy memory-mapped `.vsp` session arena with double-buffered 4 KB headers (`XXH3-64` checksums), 64-byte cache-aligned `FileNode` entries, and chunked 64 MB views that never invalidate reader pointers during growth.
  - Resumes unfinished scans across app restarts and reconciles NTFS/ReFS changes via the **USN Change Journal** (`$UsnJrnl`).
  - Session files are protected with strict User-SID + `NT AUTHORITY\SYSTEM` DACLs.
- **Pre-Scan & On-the-Fly Exclusions**
  - Exclude by exact folder, folder name, path prefix, or glob pattern—even **while a scan is actively running**.
  - RCU-backed lock-free exclusion engine prunes queued directories and updates parent totals in real time while tracking excluded space.
- **Synchronized Native Windows 11 UI**
  - **Virtualized TreeGrid** (`ItemsRepeater` backed by Rust viewport slices—no full tree held on the C# heap).
  - **Direct2D GPU Treemap** rendered directly into a `SwapChainPanel` via DXGI from Rust memory.
  - **Extension & File-Type Breakdown** with interactive drill-down to locate and inspect top files per extension.
  - **Native Windows 11 Explorer Context Menu** via a lightweight Rust COM `IExplorerCommand` shell extension (`velospace_shellext.dll`) registered with a Sparse MSIX package.

## Architecture

```mermaid
flowchart TB
    subgraph UI["WinUI 3 Fluent Shell (C# / .NET 9)"]
        TG["Virtualized TreeGrid"]
        SC["SwapChainPanel Host"]
        EX["Exclusion & Session UI"]
    end

    subgraph FFI["Zero-Copy C-ABI Bridge (velospace-ffi + csbindgen)"]
        ABI["extern &quot;C&quot; / NativeMethods.g.cs"]
    end

    subgraph CORE["Rust Core Engine (velospace-core)"]
        SES["Session Manager &amp; .vsp Arena"]
        EXC["RCU Exclusion Engine"]
        USN["USN Journal Delta Sync"]
        EA["Engine A: Raw NTFS $MFT + IoRing"]
        EB["Engine B: NtQueryDirectoryFileEx"]
    end

    subgraph GPU["GPU Renderer (velospace-render-d2d)"]
        D2D["Direct2D 1.3 + DirectWrite + DXGI"]
    end

    SHELL["Explorer Shell Extension (velospace-shellext)"]

    TG <--> ABI
    EX <--> ABI
    ABI <--> SES
    SES --- EXC
    SES --- USN
    SES --- EA
    SES --- EB
    SES --> D2D
    D2D --> SC
    SHELL -. "IExplorerCommand" .-> UI
```

## Design Targets

> Targets defined in the architecture specification (see [`docs/prd_velospace_win11.md`](docs/prd_velospace_win11.md)). Actual numbers vary by hardware, filesystem, and privilege level.

| Metric | Target |
| :--- | :--- |
| Full NTFS scan (NVMe SSD, Raw `$MFT`) | ≤ 2.5 s per 1,000,000 files |
| ReFS / Non-NTFS throughput (`NtQueryDirectoryFileEx`) | ≥ 150,000 files/s on NVMe |
| Capacity accuracy (elevated, incl. system folders) | ≥ 99.8% of allocated clusters |
| Pause / Close state flush | < 150 ms |
| Cold-start resume | < 400 ms |
| On-the-fly exclusion latency | < 50 ms |
| Active RAM footprint | ≤ 140 MB per 1,000,000 file entries |

## Repository Structure

```text
.
├── crates/
│   ├── velospace-core/        # Arena (.vsp), Engine A ($MFT/IoRing), Engine B, USN, exclusions
│   ├── velospace-ffi/         # C-ABI exports + csbindgen codegen for NativeMethods.g.cs
│   ├── velospace-render-d2d/  # Squarified treemap layout + Direct2D/DXGI swapchain renderer
│   └── velospace-shellext/    # Native Windows 11 COM IExplorerCommand shell extension
├── gui/
│   └── VeloSpace.App/         # Unpackaged WinUI 3 (.NET 9) desktop shell
├── packaging/
│   ├── Installer/             # WiX v5 MSI installer definition (VeloSpace.wxs)
│   └── SparseMsix/            # Sparse MSIX manifest, assets, and registration script
├── scripts/
│   ├── dev.ps1                # Fast incremental x64 dev build/test/run script
│   ├── build_all.ps1          # Full release build (x64/ARM64, Sparse MSIX, WiX MSI)
│   └── verify_admin_tests.ps1 # Elevated raw-NTFS integration tests and KPI benchmarks
└── docs/                      # PRD, architecture, binary format, and UI specifications
```

## Prerequisites

- **OS:** Windows 11 (22H2 / build 22000+ minimum; 24H2 / SDK `10.0.26100` targeted)
- **Rust:** Stable toolchain **1.85+** (Edition 2024) with `x86_64-pc-windows-msvc` target (optional: `aarch64-pc-windows-msvc`)
- **.NET SDK:** **.NET 9.0+**
- **Build Tools:** Visual Studio 2022+ Build Tools with **Desktop development with C++** and **Windows 11 SDK** (`10.0.26100` or newer)
- **Packaging (release only):** PowerShell 7 (`pwsh`) and WiX v5 (local tool configured in `.config/dotnet-tools.json` via `dotnet tool restore`)

## Getting Started

### Fast x64 Development Build

Use the incremental dev script—it rebuilds only `velospace-ffi` when Rust files change and performs an incremental `win-x64` WinUI 3 build:

```powershell
# Build Rust FFI (if changed) + WinUI 3 x64
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\dev.ps1

# Build and launch VeloSpace
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\dev.ps1 -Run

# C#/XAML-only edits (skip Rust check)
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\dev.ps1 -UiOnly

# Include fast velospace-core library unit tests
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\dev.ps1 -FastTest
```

### Running Tests

```powershell
# Fast unit tests
cargo test -p velospace-core --lib --target x86_64-pc-windows-msvc

# Full non-elevated workspace test suite
cargo test --workspace --target x86_64-pc-windows-msvc

# Elevated raw-$MFT integration tests & benchmarks (requires Administrator)
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\verify_admin_tests.ps1 -SelfElevate
```

### Release Build & Packaging (MSI + Sparse MSIX)

```powershell
# Restore local WiX v5 tool (first time)
dotnet tool restore

# Full x64 release build (skips ARM64 if ARM64 CRT / cargo-xwin isn't installed)
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\build_all.ps1 -SkipArm64

# Full x64 + ARM64 release build
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\build_all.ps1
```

Outputs are written to `dist/VeloSpace-x64.msi` (and `dist/VeloSpace-ARM64.msi` when ARM64 native libraries are built) and `packaging/SparseMsix/VeloSpace.Sparse.msix`.

### Registering the Windows 11 Context Menu (Dev)

VeloSpace runs unpackaged (`asInvoker`) so it can elevate cleanly on demand. To register the native **"Scan with VeloSpace"** Explorer context menu during development:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File packaging\SparseMsix\Register-SparseMsix.ps1
```

## Documentation

Engineering specs are available in [`docs/`](docs/) (currently written in Indonesian):

- [Product Requirements Document (`prd_velospace_win11.md`)](docs/prd_velospace_win11.md)
- [Tech Stack & Architecture (`tech_stack_architecture.md`)](docs/tech_stack_architecture.md)
- [Low-Level Engine & `.vsp` Binary Spec (`low_level_engine_and_binary_spec.md`)](docs/low_level_engine_and_binary_spec.md)
- [GUI Spec & Playbook (`gui_spec_and_agent_playbook.md`)](docs/gui_spec_and_agent_playbook.md)

## Contributing

Contributions are welcome! Please read [CONTRIBUTING.md](CONTRIBUTING.md) and our [Code of Conduct](CODE_OF_CONDUCT.md) before opening a pull request.

## Security

Please report security vulnerabilities responsibly by following [SECURITY.md](SECURITY.md).

## License

Licensed under the [MIT License](LICENSE).
