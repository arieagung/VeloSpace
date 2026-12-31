## Summary

Describe what this pull request changes and why.

## Type of Change

- [ ] Bug fix (`fix`)
- [ ] New feature (`feat`)
- [ ] Performance improvement (`perf`)
- [ ] Refactor (`refactor`)
- [ ] Documentation (`docs`)
- [ ] Build / CI / Packaging (`build` / `ci` / `chore`)

## Testing

Describe how you verified this change:

- [ ] `cargo test -p velospace-core --lib --target x86_64-pc-windows-msvc`
- [ ] `cargo test --workspace --target x86_64-pc-windows-msvc`
- [ ] `pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\dev.ps1`
- [ ] Elevated raw NTFS tests (`scripts\verify_admin_tests.ps1`), if applicable

**Environment:**
- Windows version / build:
- Architecture: `x64` / `ARM64`
- Mode: Standard / Elevated

## Checklist

- [ ] My changes follow the repository conventions (`.editorconfig`, `.gitattributes`, Conventional Commits).
- [ ] I did not hand-edit `NativeMethods.g.cs` (regenerated via `csbindgen` when FFI changes).
- [ ] I updated documentation or tests where appropriate.
