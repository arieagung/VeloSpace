# VeloSpace Project Rules

## Fast x64 Dev Iteration Workflow
- **x64-Only During Development:** Never build ARM64 targets, self-contained `dotnet publish`, Sparse MSIX, or WiX MSI installers during normal development/bugfix iterations unless the user explicitly requests a release, installer, or ARM64 build.
- **Use Incremental Dev Script:** Build and verify changes with:
  - `pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\dev.ps1` (auto-skips Rust if unchanged; builds only `velospace-ffi` for `x86_64-pc-windows-msvc` + incremental `dotnet build --no-restore` for `win-x64`)
  - Add `-UiOnly` for C#/XAML-only edits, `-FastTest` for fast `velospace-core --lib` unit tests, or `-Run` to launch after building.
- **Targeted Testing:** Run crate-scoped tests (e.g., `cargo test -p velospace-core --lib --target x86_64-pc-windows-msvc`) for routine changes instead of the full workspace stress suite unless core engine/concurrency/FFI contracts were modified.
- **Release Builds:** Only run `scripts\build_all.ps1` (or `scripts\build_all.ps1 -SkipArm64`) when explicitly asked to produce release/MSI artifacts.

## VeloSpace UX & Lifecycle Invariants
- **Elevation:** Switching to Administrator mode (`Elevate` / `Run as Administrator`) must open cleanly on Drives Overview without auto-starting a scan unless explicitly requested.
- **Window Sizing:** Initial window dimensions must fit within `DisplayArea.WorkArea` and restore/persist the user's last size, position, and maximized state via `WindowPlacementStore`.
