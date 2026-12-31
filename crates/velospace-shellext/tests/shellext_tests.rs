use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;

use velospace_shellext::{
    active_object_count, format_launch_command_line, quote_win32_arg, register_under_hkcu_prefix,
    unregister_under_hkcu_prefix, DllCanUnloadNow, DllGetClassObject, CLSID_VELOSPACE_COMMAND,
    CLSID_VELOSPACE_COMMAND_STR, MENU_TITLE,
};
use windows::core::{Interface, GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_INVALIDARG, E_NOTIMPL, S_FALSE, S_OK};
use windows::Win32::System::Com::{CoTaskMemFree, IClassFactory};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_READ, REG_SZ,
};
use windows::Win32::UI::Shell::{ECF_DEFAULT, ECS_ENABLED, IExplorerCommand};

static COM_REF_MUTEX: Mutex<()> = Mutex::new(());

unsafe fn pwstr_to_string_and_free(pwstr: PWSTR) -> String {
    unsafe {
        let s = pwstr.to_string().expect("PWSTR should be valid UTF-16");
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        s
    }
}

fn read_hkcu_sz(subkey: &str, value_name: Option<&str>) -> String {
    let subkey_w = HSTRING::from(subkey);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    assert!(
        status.is_ok(),
        "RegOpenKeyExW failed for HKCU\\{subkey}: {status:?}"
    );

    let val_w = value_name.map(HSTRING::from);
    let val_ptr = val_w
        .as_ref()
        .map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr()));
    let mut reg_type = REG_SZ;
    let mut buf = vec![0u16; 512];
    let mut byte_len = (buf.len() * 2) as u32;
    let query_status = unsafe {
        RegQueryValueExW(
            hkey,
            val_ptr,
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    assert!(
        query_status.is_ok(),
        "RegQueryValueExW failed for HKCU\\{subkey} ({value_name:?}): {query_status:?}"
    );

    let u16_len = (byte_len as usize) / 2;
    let slice = &buf[..u16_len];
    let trimmed = match slice.iter().position(|&c| c == 0) {
        Some(pos) => &slice[..pos],
        None => slice,
    };
    String::from_utf16_lossy(trimmed)
}

struct HkcuPrefixGuard {
    prefix: String,
}

impl Drop for HkcuPrefixGuard {
    fn drop(&mut self) {
        let _ = unregister_under_hkcu_prefix(&self.prefix);
        let prefix_w = HSTRING::from(self.prefix.as_str());
        let parent_w = HSTRING::from(r"Software\VeloSpaceTest");
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(prefix_w.as_ptr()));
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(parent_w.as_ptr()));
        }
    }
}

#[test]
fn com_class_factory_explorer_command_and_unload_refcounts() {
    let _guard = COM_REF_MUTEX.lock().unwrap();
    assert_eq!(active_object_count(), 0);
    assert_eq!(DllCanUnloadNow(), S_OK);

    // Unknown CLSID must be rejected with CLASS_E_CLASSNOTAVAILABLE.
    let unknown_clsid = GUID::from_u128(0x11111111_2222_3333_4444_555555555555);
    let mut unknown_ppv: *mut c_void = std::ptr::null_mut();
    let hr_unknown =
        unsafe { DllGetClassObject(&unknown_clsid, &IClassFactory::IID, &mut unknown_ppv) };
    assert_eq!(hr_unknown, CLASS_E_CLASSNOTAVAILABLE);
    assert!(unknown_ppv.is_null());

    // Valid CLSID returns IClassFactory and increments refcount -> DllCanUnloadNow == S_FALSE.
    let mut factory_ppv: *mut c_void = std::ptr::null_mut();
    let hr_factory = unsafe {
        DllGetClassObject(
            &CLSID_VELOSPACE_COMMAND,
            &IClassFactory::IID,
            &mut factory_ppv,
        )
    };
    assert_eq!(hr_factory, S_OK);
    assert!(!factory_ppv.is_null());

    let factory: IClassFactory = unsafe { IClassFactory::from_raw(factory_ppv) };
    assert!(active_object_count() >= 1);
    assert_eq!(DllCanUnloadNow(), S_FALSE);

    {
        let cmd: IExplorerCommand = unsafe { factory.CreateInstance(None) }
            .expect("IClassFactory::CreateInstance should succeed for IExplorerCommand");
        assert!(active_object_count() >= 2);
        assert_eq!(DllCanUnloadNow(), S_FALSE);

        let title = unsafe {
            let pwstr = cmd.GetTitle(None).expect("GetTitle should succeed");
            pwstr_to_string_and_free(pwstr)
        };
        assert_eq!(title, MENU_TITLE);
        assert_eq!(title, "Scan with VeloSpace");

        let icon = unsafe {
            let pwstr = cmd.GetIcon(None).expect("GetIcon should succeed");
            pwstr_to_string_and_free(pwstr)
        };
        assert!(
            icon.to_ascii_lowercase().ends_with("velospace.exe,0"),
            "expected icon ending with velospace.exe,0, got: {icon}"
        );

        let canonical = unsafe {
            cmd.GetCanonicalName()
                .expect("GetCanonicalName should succeed")
        };
        assert_eq!(canonical, CLSID_VELOSPACE_COMMAND);

        let state = unsafe {
            cmd.GetState(None, false)
                .expect("GetState should succeed")
        };
        assert_eq!(state, ECS_ENABLED.0 as u32);

        let flags = unsafe { cmd.GetFlags().expect("GetFlags should succeed") };
        assert_eq!(flags, ECF_DEFAULT.0 as u32);

        let enum_res = unsafe { cmd.EnumSubCommands() };
        let enum_err = enum_res.expect_err("EnumSubCommands should return E_NOTIMPL");
        assert_eq!(enum_err.code(), E_NOTIMPL);

        let invoke_res = unsafe { cmd.Invoke(None, None) };
        let invoke_err = invoke_res.expect_err("Invoke(None, None) should return E_INVALIDARG");
        assert_eq!(invoke_err.code(), E_INVALIDARG);
    }

    // Command dropped, factory still alive -> S_FALSE.
    assert_eq!(active_object_count(), 1);
    assert_eq!(DllCanUnloadNow(), S_FALSE);

    drop(factory);
    assert_eq!(active_object_count(), 0);
    assert_eq!(DllCanUnloadNow(), S_OK);
}

#[test]
fn win32_command_line_quoting_handles_backslashes_spaces_and_quotes() {
    assert_eq!(quote_win32_arg(r"C:\"), r#""C:\\""#);
    assert_eq!(
        quote_win32_arg(r"D:\My Folder\Sub"),
        r#""D:\My Folder\Sub""#
    );
    assert_eq!(
        quote_win32_arg(r#"D:\Folder "Quoted"\Sub\"#),
        r#""D:\Folder \"Quoted\"\Sub\\""#
    );

    let exe = PathBuf::from(r"C:\Program Files\VeloSpace\velospace.exe");
    assert_eq!(
        format_launch_command_line(&exe, r"C:\"),
        r#""C:\Program Files\VeloSpace\velospace.exe" --scan "C:\\""#
    );
    assert_eq!(
        format_launch_command_line(&exe, r"D:\My Folder\Sub"),
        r#""C:\Program Files\VeloSpace\velospace.exe" --scan "D:\My Folder\Sub""#
    );
}

#[test]
fn hkcu_prefix_registry_roundtrip_and_cleanup() {
    let unique_id = format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let prefix = format!(r"Software\VeloSpaceTest\ShellExt_{unique_id}");
    let _cleanup = HkcuPrefixGuard {
        prefix: prefix.clone(),
    };

    let dll_path = PathBuf::from(r"C:\Program Files\VeloSpace\velospace_shellext.dll");
    register_under_hkcu_prefix(&prefix, &dll_path)
        .expect("register_under_hkcu_prefix should succeed");

    let clsid_root = format!(r"{prefix}\CLSID\{CLSID_VELOSPACE_COMMAND_STR}");
    let clsid_key = format!(r"{clsid_root}\InprocServer32");
    assert_eq!(read_hkcu_sz(&clsid_root, None), MENU_TITLE);
    assert_eq!(read_hkcu_sz(&clsid_key, None), dll_path.to_string_lossy());
    assert_eq!(read_hkcu_sz(&clsid_key, Some("ThreadingModel")), "Apartment");

    for sub in [
        r"Directory\shell\VeloSpace",
        r"Directory\Background\shell\VeloSpace",
        r"Drive\shell\VeloSpace",
    ] {
        let verb_key = format!(r"{prefix}\{sub}");
        assert_eq!(read_hkcu_sz(&verb_key, Some("MUIVerb")), MENU_TITLE);
        assert_eq!(
            read_hkcu_sz(&verb_key, Some("ExplorerCommandHandler")),
            CLSID_VELOSPACE_COMMAND_STR
        );
        assert!(read_hkcu_sz(&verb_key, Some("Icon"))
            .to_ascii_lowercase()
            .ends_with("velospace.exe,0"));
    }

    unregister_under_hkcu_prefix(&prefix)
        .expect("unregister_under_hkcu_prefix should clean up cleanly");

    let clsid_w = HSTRING::from(clsid_key);
    let mut hkey = HKEY::default();
    let open_after = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(clsid_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    assert!(
        open_after.is_err(),
        "CLSID key should no longer exist after unregister"
    );
}
