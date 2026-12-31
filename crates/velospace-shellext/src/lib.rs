//! Pure-Rust Windows 11 File Explorer COM Shell Extension (`IExplorerCommand`)
//! for VeloSpace (`Project Chronos-Disk`).
//!
//! Zero .NET / CLR runtime is loaded into `explorer.exe`. Clicking
//! `"Scan with VeloSpace"` resolves the target path from `IShellItemArray` and
//! spawns `<dll_dir>\velospace.exe --scan "<path>"`.

use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CloseHandle, E_INVALIDARG, E_NOTIMPL, E_POINTER, HMODULE,
    MAX_PATH, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{IBindCtx, IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
};
use windows::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    ECF_DEFAULT, ECS_ENABLED, IEnumExplorerCommand, IExplorerCommand, IExplorerCommand_Impl,
    IShellItemArray, SHStrDupW, SIGDN_FILESYSPATH,
};
use windows::core::{
    BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement,
};

/// Canonical COM CLSID for VeloSpace Explorer command:
/// `{7D9E2A4B-8C1F-4E3A-9B5D-2F6A1C8E4D70}`.
pub const CLSID_VELOSPACE_COMMAND: GUID =
    GUID::from_u128(0x7D9E2A4B_8C1F_4E3A_9B5D_2F6A1C8E4D70);

/// Canonical braced string representation of [`CLSID_VELOSPACE_COMMAND`].
pub const CLSID_VELOSPACE_COMMAND_STR: &str = "{7D9E2A4B-8C1F-4E3A-9B5D-2F6A1C8E4D70}";

/// Menu label displayed in Windows 11 File Explorer's primary context menu.
pub const MENU_TITLE: &str = "Scan with VeloSpace";

/// Tooltip displayed for the command.
pub const MENU_TOOLTIP: &str = "Analyze disk space with VeloSpace";

static ACTIVE_OBJECTS_AND_LOCKS: AtomicU32 = AtomicU32::new(0);

/// Returns the canonical CLSID for `VeloSpaceExplorerCommand`.
#[inline]
pub const fn shellext_clsid() -> GUID {
    CLSID_VELOSPACE_COMMAND
}

/// Returns the canonical braced CLSID string.
#[inline]
pub const fn shellext_clsid_braced() -> &'static str {
    CLSID_VELOSPACE_COMMAND_STR
}

/// Returns the current live COM object + `LockServer` count used by `DllCanUnloadNow`.
#[inline]
pub fn active_object_count() -> u32 {
    ACTIVE_OBJECTS_AND_LOCKS.load(Ordering::Acquire)
}

/// Instantiates a fresh [`IExplorerCommand`] COM object for in-process testing or COM activation.
pub fn create_explorer_command() -> IExplorerCommand {
    VeloSpaceExplorerCommand::new().into()
}

/// Quotes an argument following Windows `CommandLineToArgvW` / CRT parsing rules so
/// drive roots like `C:\` and paths with trailing backslashes or spaces never escape
/// the closing quote.
pub fn quote_win32_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 4);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
            }
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Formats command-line arguments passed to `velospace.exe` for scanning `path`.
pub fn format_launch_args(path: &str) -> String {
    format!("--scan {}", quote_win32_arg(path))
}

/// Formats a full command line (`"<exe_path>" --scan "<escaped_path>"`) for `CreateProcessW`.
pub fn format_launch_command_line(exe_path: &Path, target_path: &str) -> String {
    format!(
        "{} {}",
        quote_win32_arg(&exe_path.to_string_lossy()),
        format_launch_args(target_path)
    )
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

fn dup_wide_co_task(s: &str) -> Result<PWSTR> {
    let wide = to_wide_nul(s);
    // SAFETY: `wide` is NUL-terminated UTF-16 valid for the duration of `SHStrDupW`.
    unsafe { SHStrDupW(PCWSTR(wide.as_ptr())) }
}

fn current_module_path() -> Result<PathBuf> {
    let mut hmod = HMODULE::default();
    // SAFETY: Passing the address of a static function inside this module with
    // `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT`
    // yields the borrowed `HMODULE` of the DLL (or host executable in static-linked tests).
    let got_mod = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(current_module_path as *const () as *const u16),
            &mut hmod,
        )
    };
    let module = if got_mod.is_ok() {
        Some(hmod)
    } else {
        None
    };

    let mut buf = vec![0u16; MAX_PATH as usize * 4];
    loop {
        // SAFETY: `buf` is writable for `buf.len()` UTF-16 code units.
        let len = unsafe { GetModuleFileNameW(module, &mut buf) } as usize;
        if len == 0 {
            return Err(windows::core::Error::from_win32());
        }
        if len < buf.len() {
            let s = String::from_utf16_lossy(&buf[..len]);
            return Ok(PathBuf::from(s));
        }
        buf.resize(buf.len() * 2, 0);
    }
}

fn sibling_velospace_exe_path() -> PathBuf {
    if let Ok(mod_path) = current_module_path()
        && let Some(dir) = mod_path.parent()
    {
        return dir.join("velospace.exe");
    }
    PathBuf::from("velospace.exe")
}

/// Returns the `<dir>\velospace.exe,0` icon resource string used by `IExplorerCommand::GetIcon`.
pub fn resolve_icon_location() -> String {
    format!("{},0", sibling_velospace_exe_path().display())
}

fn launch_velospace_scan(target_path: &str) -> Result<()> {
    let exe_path = sibling_velospace_exe_path();
    let exe_wide = to_wide_nul(&exe_path.to_string_lossy());
    let mut cmd_wide = to_wide_nul(&format_launch_command_line(&exe_path, target_path));

    let startup = STARTUPINFOW {
        cb: core::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut proc_info = PROCESS_INFORMATION::default();

    // SAFETY: `exe_wide` is NUL-terminated, `cmd_wide` is mutable NUL-terminated UTF-16 as
    // required by `CreateProcessW`, and `startup.cb` matches `size_of::<STARTUPINFOW>()`.
    unsafe {
        CreateProcessW(
            PCWSTR(exe_wide.as_ptr()),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NEW_PROCESS_GROUP,
            None,
            None,
            &startup,
            &mut proc_info,
        )?;
        if !proc_info.hThread.is_invalid() {
            let _ = CloseHandle(proc_info.hThread);
        }
        if !proc_info.hProcess.is_invalid() {
            let _ = CloseHandle(proc_info.hProcess);
        }
    }
    Ok(())
}

/// COM `IExplorerCommand` implementation for `"Scan with VeloSpace"`.
#[implement(IExplorerCommand)]
pub struct VeloSpaceExplorerCommand;

impl VeloSpaceExplorerCommand {
    pub fn new() -> Self {
        ACTIVE_OBJECTS_AND_LOCKS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Default for VeloSpaceExplorerCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VeloSpaceExplorerCommand {
    fn drop(&mut self) {
        ACTIVE_OBJECTS_AND_LOCKS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl IExplorerCommand_Impl for VeloSpaceExplorerCommand_Impl {
    fn GetTitle(&self, _psiitemarray: Ref<IShellItemArray>) -> Result<PWSTR> {
        dup_wide_co_task(MENU_TITLE)
    }

    fn GetIcon(&self, _psiitemarray: Ref<IShellItemArray>) -> Result<PWSTR> {
        dup_wide_co_task(&resolve_icon_location())
    }

    fn GetToolTip(&self, _psiitemarray: Ref<IShellItemArray>) -> Result<PWSTR> {
        dup_wide_co_task(MENU_TOOLTIP)
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(CLSID_VELOSPACE_COMMAND)
    }

    fn GetState(&self, _psiitemarray: Ref<IShellItemArray>, _foktobeslow: BOOL) -> Result<u32> {
        Ok(ECS_ENABLED.0 as u32)
    }

    fn Invoke(&self, psiitemarray: Ref<IShellItemArray>, _pbc: Ref<IBindCtx>) -> Result<()> {
        let Some(array) = psiitemarray.as_ref() else {
            return Err(E_INVALIDARG.into());
        };
        // SAFETY: `array` is a valid non-null `IShellItemArray` COM pointer from `Ref`.
        let count = unsafe { array.GetCount()? };
        if count == 0 {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: Index `0` is < `count`.
        let item = unsafe { array.GetItemAt(0)? };
        // SAFETY: `SIGDN_FILESYSPATH` allocates a `CoTaskMem` PWSTR returned by `GetDisplayName`.
        let path_pwstr = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)? };
        // SAFETY: `path_pwstr` is a valid NUL-terminated UTF-16 string allocated by Shell.
        let target_path = unsafe {
            let s = path_pwstr.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(path_pwstr.0 as *const c_void));
            s
        };
        if target_path.is_empty() {
            return Err(E_INVALIDARG.into());
        }
        launch_velospace_scan(&target_path)
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_DEFAULT.0 as u32)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOTIMPL.into())
    }
}

/// Keeps `windows::Win32::UI::Shell::Common::ITEMIDLIST` imported if future callers use PIDLs.
const _: usize = core::mem::size_of::<ITEMIDLIST>();

/// COM `IClassFactory` implementation constructing [`VeloSpaceExplorerCommand`].
#[implement(IClassFactory)]
struct VeloSpaceClassFactory;

impl VeloSpaceClassFactory {
    fn new() -> Self {
        ACTIVE_OBJECTS_AND_LOCKS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for VeloSpaceClassFactory {
    fn drop(&mut self) {
        ACTIVE_OBJECTS_AND_LOCKS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl IClassFactory_Impl for VeloSpaceClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if ppvobject.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: `ppvobject` was checked non-null; initialize to null before QueryInterface.
        unsafe { *ppvobject = core::ptr::null_mut() };
        if punkouter.is_some() {
            return Err(windows::Win32::Foundation::CLASS_E_NOAGGREGATION.into());
        }
        if riid.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let cmd: IExplorerCommand = VeloSpaceExplorerCommand::new().into();
        // SAFETY: `riid` and `ppvobject` are non-null COM out-parameters.
        unsafe { cmd.query(riid, ppvobject).ok() }
    }

    fn LockServer(&self, flock: BOOL) -> Result<()> {
        if flock.as_bool() {
            ACTIVE_OBJECTS_AND_LOCKS.fetch_add(1, Ordering::AcqRel);
        } else {
            let _ = ACTIVE_OBJECTS_AND_LOCKS.fetch_update(
                Ordering::AcqRel,
                Ordering::Acquire,
                |cur| Some(cur.saturating_sub(1)),
            );
        }
        Ok(())
    }
}

/// Standard in-proc COM server export returning `IClassFactory` for [`CLSID_VELOSPACE_COMMAND`].
///
/// # Safety
/// `rclsid`, `riid`, and `ppv` must follow standard COM `DllGetClassObject` pointer contracts.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: `ppv` was verified non-null.
    unsafe { *ppv = core::ptr::null_mut() };
    if rclsid.is_null() || riid.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: `rclsid` was verified non-null and aligned for `GUID`.
    let clsid = unsafe { *rclsid };
    if clsid != CLSID_VELOSPACE_COMMAND {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = VeloSpaceClassFactory::new().into();
    // SAFETY: `riid` and `ppv` were verified non-null.
    unsafe { factory.query(riid, ppv) }
}

/// Standard in-proc COM server export reporting whether the DLL can be safely unloaded.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if active_object_count() == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

fn reg_set_sz(root: HKEY, subkey: &str, value_name: Option<&str>, data: &str) -> Result<()> {
    let subkey_w = to_wide_nul(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: `subkey_w` is NUL-terminated UTF-16 and `hkey` receives the opened/created key handle.
    let status = unsafe {
        RegCreateKeyExW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    status.ok()?;

    let data_w = to_wide_nul(data);
    // SAFETY: `data_w` is a contiguous slice of `u16` valid for `data_w.len() * 2` bytes.
    let byte_slice = unsafe {
        core::slice::from_raw_parts(data_w.as_ptr() as *const u8, data_w.len() * 2)
    };
    let name_w = value_name.map(to_wide_nul);
    let name_ptr = name_w
        .as_ref()
        .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    // SAFETY: `hkey` is open for `KEY_WRITE`, `name_ptr` is either null or NUL-terminated, and
    // `byte_slice` holds NUL-terminated UTF-16 bytes.
    let set_status = unsafe { RegSetValueExW(hkey, name_ptr, Some(0), REG_SZ, Some(byte_slice)) };
    // SAFETY: `hkey` was successfully opened by `RegCreateKeyExW`.
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    set_status.ok()
}

fn reg_delete_tree_ignore_missing(root: HKEY, subkey: &str) -> Result<()> {
    let subkey_w = to_wide_nul(subkey);
    // SAFETY: `subkey_w` is NUL-terminated UTF-16.
    let status = unsafe { RegDeleteTreeW(root, PCWSTR(subkey_w.as_ptr())) };
    if status.is_ok() || status == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(status.into())
    }
}

/// Registers the COM server and Explorer context menu keys under `<base_subkey>\...` in
/// `HKEY_CURRENT_USER` (pass `"Software\\Classes"` for standard per-user registration, or a
/// custom test prefix such as `"Software\\VeloSpaceTest\\Classes"` in unit tests).
pub fn register_under_hkcu_prefix(base_subkey: &str, dll_path: &Path) -> Result<()> {
    let prefix = base_subkey.trim_end_matches('\\');
    let clsid_key = format!(r"{prefix}\CLSID\{CLSID_VELOSPACE_COMMAND_STR}");
    let inproc_key = format!(r"{clsid_key}\InprocServer32");
    let dll_str = dll_path.to_string_lossy();

    reg_set_sz(HKEY_CURRENT_USER, &clsid_key, None, MENU_TITLE)?;
    reg_set_sz(HKEY_CURRENT_USER, &inproc_key, None, &dll_str)?;
    reg_set_sz(
        HKEY_CURRENT_USER,
        &inproc_key,
        Some("ThreadingModel"),
        "Apartment",
    )?;

    let icon = resolve_icon_location();
    for shell_scope in [
        r"Directory\shell\VeloSpace",
        r"Directory\Background\shell\VeloSpace",
        r"Drive\shell\VeloSpace",
    ] {
        let full_key = format!(r"{prefix}\{shell_scope}");
        reg_set_sz(HKEY_CURRENT_USER, &full_key, Some("MUIVerb"), MENU_TITLE)?;
        reg_set_sz(HKEY_CURRENT_USER, &full_key, Some("Icon"), &icon)?;
        reg_set_sz(
            HKEY_CURRENT_USER,
            &full_key,
            Some("ExplorerCommandHandler"),
            CLSID_VELOSPACE_COMMAND_STR,
        )?;
    }

    Ok(())
}

/// Removes the COM server and Explorer context menu keys created by [`register_under_hkcu_prefix`].
pub fn unregister_under_hkcu_prefix(base_subkey: &str) -> Result<()> {
    let prefix = base_subkey.trim_end_matches('\\');
    let clsid_key = format!(r"{prefix}\CLSID\{CLSID_VELOSPACE_COMMAND_STR}");
    reg_delete_tree_ignore_missing(HKEY_CURRENT_USER, &clsid_key)?;
    for shell_scope in [
        r"Directory\shell\VeloSpace",
        r"Directory\Background\shell\VeloSpace",
        r"Drive\shell\VeloSpace",
    ] {
        let full_key = format!(r"{prefix}\{shell_scope}");
        reg_delete_tree_ignore_missing(HKEY_CURRENT_USER, &full_key)?;
    }
    Ok(())
}

/// Standard COM self-registration export (per-user `HKCU\Software\Classes`, no elevation needed).
#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    let Ok(dll_path) = current_module_path() else {
        return windows::Win32::Foundation::E_FAIL;
    };
    match register_under_hkcu_prefix(r"Software\Classes", &dll_path) {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

/// Standard COM self-unregistration export (per-user `HKCU\Software\Classes`).
#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    match unregister_under_hkcu_prefix(r"Software\Classes") {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}
