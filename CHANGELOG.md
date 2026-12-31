# Changelog

All notable changes to VeloSpace will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- Initial open-source repository preparation (`LICENSE`, `README.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `SECURITY.md`, `.gitattributes`, `.editorconfig`).
- GitHub Actions CI workflow, Dependabot configuration, and issue/PR templates.

## [0.1.0] - 2026-12-31

### Added
- **Core engine (`velospace-core`)**
  - Zero-copy chunked memory-mapped `.vsp` session arena with double-buffered 4 KB headers (`XXH3-64`), 64-byte cache-aligned `FileNode` layout, 64 MB chunked `StringPool`, and User-SID + `SYSTEM` DACLs.
  - **Engine A:** Raw NTFS `$MFT` streamer using Windows 11 `IoRing` reads and multi-core record parsing.
  - **Engine B:** Lock-free work-stealing `NtQueryDirectoryFileEx` traverser with hard-link deduplication, cloud placeholder handling (`cfapi`), and reparse-point safety.
  - USN Change Journal (`$UsnJrnl`) delta reconciliation across paused/resumed sessions.
  - RCU-backed pre-scan and on-the-fly exclusion engine with dynamic tree subtraction and exclusion ledger.
  - Extension statistics and per-extension top-files drill-down query (`query_files_by_ext`).
- **GPU renderer (`velospace-render-d2d`)**
  - Squarified treemap layout engine and Direct2D 1.3 / DirectWrite / DXGI `SwapChainPanel` renderer.
- **FFI bridge (`velospace-ffi`)**
  - C-ABI exports with automated C# binding generation via `csbindgen` (`NativeMethods.g.cs`).
- **Windows 11 Shell Extension (`velospace-shellext`)**
  - Native Rust COM `IExplorerCommand` implementation for File Explorer top-level context menu integration.
- **Desktop GUI (`VeloSpace.App`)**
  - Unpackaged WinUI 3 (.NET 9) Fluent shell with Mica Alt backdrop, virtualized TreeGrid, Direct2D treemap, extension drill-down with locate-in-tree, copy path, exclusion flyout, session recovery banner, and `SystemDeleteGuardDialog`.
- **Packaging & tooling**
  - Fast x64 incremental dev script (`scripts/dev.ps1`), full release build script (`scripts/build_all.ps1`), elevated test runner (`scripts/verify_admin_tests.ps1`), Sparse MSIX manifest/registration script, and WiX v5 MSI installer (`packaging/Installer/VeloSpace.wxs`).
