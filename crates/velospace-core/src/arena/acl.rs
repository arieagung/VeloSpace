//! Strict DACL security enforcement for `%LOCALAPPDATA%\VeloSpace\Sessions\` and `.vsp` files.
//!
//! Ensures only the current process user SID and `NT AUTHORITY\SYSTEM` hold `FILE_ALL_ACCESS`,
//! with inherited ACEs (`BUILTIN\Users`, `Everyone`, etc.) stripped via
//! `PROTECTED_DACL_SECURITY_INFORMATION`.

use core::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use xxhash_rust::xxh3::xxh3_64;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, GetLastError, HANDLE, HLOCAL,
    LocalFree, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT,
    SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
    TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CreateWellKnownSid,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
    GetTokenInformation, INHERITED_ACE, NO_INHERITANCE, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
    TokenUser, WinLocalSystemSid,
};

const ACCESS_ALLOWED_ACE_TYPE_U8: u8 = 0;
use windows::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_CREATE, SHGetKnownFolderPath};
use windows::core::{PCWSTR, PWSTR};

use crate::VspError;

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is a valid Win32 token handle owned by this guard.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct LocalFreeGuard(*mut c_void);

impl Drop for LocalFreeGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by Win32 security APIs (`LocalAlloc` semantics).
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0)));
            }
        }
    }
}

fn to_wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(core::iter::once(0))
        .collect()
}

/// Resolves the canonical VeloSpace sessions directory: `%LOCALAPPDATA%\VeloSpace\Sessions`.
pub fn default_sessions_dir() -> Result<PathBuf, VspError> {
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
        && !local_app_data.is_empty()
    {
        return Ok(PathBuf::from(local_app_data)
            .join("VeloSpace")
            .join("Sessions"));
    }

    // SAFETY: `FOLDERID_LocalAppData` is a valid static GUID; `SHGetKnownFolderPath` allocates
    // a PWSTR via `CoTaskMemAlloc` which we immediately copy and free with `CoTaskMemFree`.
    let raw_pwstr = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_CREATE, None) }
        .map_err(|e| VspError::Win32 {
            context: "SHGetKnownFolderPath(FOLDERID_LocalAppData)",
            code: e.code().0 as u32,
        })?;
    // SAFETY: `raw_pwstr` was allocated by `SHGetKnownFolderPath` via `CoTaskMemAlloc` and is
    // copied to a Rust `String` before being freed once via `CoTaskMemFree`.
    let path_str = unsafe {
        let s = raw_pwstr.to_string().map_err(|_| {
            CoTaskMemFree(Some(raw_pwstr.0.cast()));
            VspError::InvalidFormat("LOCALAPPDATA path is not valid UTF-16")
        })?;
        CoTaskMemFree(Some(raw_pwstr.0.cast()));
        s
    };
    Ok(PathBuf::from(path_str).join("VeloSpace").join("Sessions"))
}

/// Computes the deterministic `.vsp` filename `vol_<serial_hex>_<path_xxh3_hex>.vsp`.
#[must_use]
pub fn session_file_path(sessions_dir: &Path, volume_serial: u64, root_path: &str) -> PathBuf {
    let normalized = root_path.trim().to_ascii_lowercase();
    let path_hash = xxh3_64(normalized.as_bytes());
    sessions_dir.join(format!("vol_{volume_serial:016x}_{path_hash:016x}.vsp"))
}

/// Creates `dir` (and parents if needed) and applies a strict User-SID + `NT AUTHORITY\SYSTEM` DACL.
pub fn ensure_sessions_dir_with_acl(dir: &Path) -> Result<(), VspError> {
    std::fs::create_dir_all(dir)?;
    apply_strict_user_system_dacl(dir)
}

fn current_process_user_sid() -> Result<Vec<u8>, VspError> {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` returns the pseudo-handle for the current process, and `token`
    // is a valid out-pointer initialized on success and closed by `HandleGuard`.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(|e| {
            VspError::Security {
                context: "OpenProcessToken",
                code: e.code().0 as u32,
            }
        })?;
    }
    let _token_guard = HandleGuard(token);

    let mut needed: u32 = 0;
    // SAFETY: Querying required buffer length with `None` buffer and `0` length is documented Win32 usage.
    let first_res = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if let Err(err) = first_res {
        let code = err.code().0 as u32;
        if code != ERROR_INSUFFICIENT_BUFFER.0 && code != 0x8007_007A {
            return Err(VspError::Security {
                context: "GetTokenInformation(TokenUser, size)",
                code,
            });
        }
    }
    if needed == 0 {
        return Err(VspError::Security {
            context: "GetTokenInformation(TokenUser, size == 0)",
            code: 0,
        });
    }

    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` has exact byte capacity `needed` and lives until `TOKEN_USER` is copied out.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .map_err(|e| VspError::Security {
            context: "GetTokenInformation(TokenUser)",
            code: e.code().0 as u32,
        })?;
    }
    Ok(buf)
}

fn local_system_sid() -> Result<[u8; SECURITY_MAX_SID_SIZE as usize], VspError> {
    let mut sid_buf = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut sid_size = sid_buf.len() as u32;
    // SAFETY: `sid_buf` has `SECURITY_MAX_SID_SIZE` capacity, sufficient for any well-known SID.
    unsafe {
        CreateWellKnownSid(
            WinLocalSystemSid,
            None,
            Some(PSID(sid_buf.as_mut_ptr().cast())),
            &mut sid_size,
        )
        .map_err(|e| VspError::Security {
            context: "CreateWellKnownSid(WinLocalSystemSid)",
            code: e.code().0 as u32,
        })?;
    }
    Ok(sid_buf)
}

/// Applies a protected DACL on `path` granting `FILE_ALL_ACCESS` exclusively to the current
/// process user SID and `NT AUTHORITY\SYSTEM`, stripping all inherited ACEs (`Users`/`Everyone`).
pub fn apply_strict_user_system_dacl(path: &Path) -> Result<(), VspError> {
    let token_buf = current_process_user_sid()?;
    // SAFETY: `token_buf` was populated by `GetTokenInformation(TokenUser)` and starts with `TOKEN_USER`.
    let user_sid = unsafe { (*(token_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    let mut sys_sid_buf = local_system_sid()?;
    let sys_sid = PSID(sys_sid_buf.as_mut_ptr().cast());

    // SAFETY: Both `user_sid` and `sys_sid` are valid initialized SIDs.
    let same_sid = unsafe { EqualSid(user_sid, sys_sid).is_ok() };

    let mut entries = [EXPLICIT_ACCESS_W::default(); 2];
    entries[0] = EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_ALL_ACCESS.0,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: NO_INHERITANCE,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: core::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: PWSTR(user_sid.0.cast()),
        },
    };
    let entry_count = if same_sid {
        1
    } else {
        entries[1] = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS.0,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: core::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: PWSTR(sys_sid.0.cast()),
            },
        };
        2
    };

    let mut new_dacl: *mut ACL = core::ptr::null_mut();
    // SAFETY: `entries` points to valid `EXPLICIT_ACCESS_W` records whose `user_sid` and `sys_sid`
    // buffers remain alive across `SetEntriesInAclW`. `new_dacl` is freed by `LocalFreeGuard`.
    let acl_err: WIN32_ERROR =
        unsafe { SetEntriesInAclW(Some(&entries[..entry_count]), None, &mut new_dacl) };
    if acl_err != ERROR_SUCCESS {
        return Err(VspError::Security {
            context: "SetEntriesInAclW",
            code: acl_err.0,
        });
    }
    let _acl_guard = LocalFreeGuard(new_dacl.cast());

    let wide_path = to_wide_null(path);
    // SAFETY: `wide_path` is NUL-terminated UTF-16 and `new_dacl` is a valid `ACL` allocated by
    // `SetEntriesInAclW`. Setting `PROTECTED_DACL_SECURITY_INFORMATION` blocks inheritance.
    let set_err: WIN32_ERROR = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide_path.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(new_dacl),
            None,
        )
    };
    if set_err != ERROR_SUCCESS {
        return Err(VspError::Security {
            context: "SetNamedSecurityInfoW",
            code: set_err.0,
        });
    }

    Ok(())
}

/// Verifies that `path` has a protected DACL with no inherited ACEs and whose ACEs grant access
/// exclusively to the current user SID and `NT AUTHORITY\SYSTEM`.
pub fn verify_strict_user_system_dacl(path: &Path) -> Result<bool, VspError> {
    let token_buf = current_process_user_sid()?;
    // SAFETY: `token_buf` contains a valid `TOKEN_USER` structure.
    let user_sid = unsafe { (*(token_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    let mut sys_sid_buf = local_system_sid()?;
    let sys_sid = PSID(sys_sid_buf.as_mut_ptr().cast());

    let wide_path = to_wide_null(path);
    let mut p_dacl: *mut ACL = core::ptr::null_mut();
    let mut p_sd = PSECURITY_DESCRIPTOR::default();

    // SAFETY: `wide_path` is NUL-terminated UTF-16; `p_sd` is freed by `LocalFreeGuard`.
    let err = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide_path.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut p_dacl),
            None,
            &mut p_sd,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(VspError::Security {
            context: "GetNamedSecurityInfoW",
            code: err.0,
        });
    }
    let _sd_guard = LocalFreeGuard(p_sd.0);

    if p_dacl.is_null() {
        return Ok(false);
    }

    let mut control: u16 = 0;
    let mut revision: u32 = 0;
    // SAFETY: `p_sd` is a valid security descriptor returned by `GetNamedSecurityInfoW`.
    unsafe {
        GetSecurityDescriptorControl(p_sd, &mut control, &mut revision).map_err(|e| {
            VspError::Security {
                context: "GetSecurityDescriptorControl",
                code: e.code().0 as u32,
            }
        })?;
    }
    if (control & SE_DACL_PROTECTED.0) == 0 {
        return Ok(false);
    }

    let mut size_info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `p_dacl` points to a valid `ACL` within `p_sd` and `size_info` matches `AclSizeInformation`.
    unsafe {
        GetAclInformation(
            p_dacl,
            (&raw mut size_info).cast(),
            core::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
        .map_err(|e| VspError::Security {
            context: "GetAclInformation",
            code: e.code().0 as u32,
        })?;
    }

    if size_info.AceCount == 0 {
        return Ok(false);
    }

    let mut saw_user = false;
    let mut saw_system = false;

    for idx in 0..size_info.AceCount {
        let mut p_ace: *mut c_void = core::ptr::null_mut();
        // SAFETY: `idx < size_info.AceCount` and `p_dacl` is valid.
        unsafe {
            GetAce(p_dacl, idx, &mut p_ace).map_err(|_| VspError::Security {
                context: "GetAce",
                code: GetLastError().0,
            })?;
        }
        if p_ace.is_null() {
            return Ok(false);
        }

        // SAFETY: Every ACE begins with `ACE_HEADER`; if `AceType == ACCESS_ALLOWED_ACE_TYPE`,
        // its layout matches `ACCESS_ALLOWED_ACE` with `SidStart` starting a valid SID.
        unsafe {
            let ace = &*p_ace.cast::<ACCESS_ALLOWED_ACE>();
            if (u32::from(ace.Header.AceFlags) & INHERITED_ACE.0) != 0 {
                return Ok(false);
            }
            if ace.Header.AceType != ACCESS_ALLOWED_ACE_TYPE_U8 {
                return Ok(false);
            }
            let ace_sid = PSID((&raw const ace.SidStart).cast_mut().cast());
            let is_user = EqualSid(ace_sid, user_sid).is_ok();
            let is_system = EqualSid(ace_sid, sys_sid).is_ok();
            if !is_user && !is_system {
                return Ok(false);
            }
            if (ace.Mask & FILE_ALL_ACCESS.0) != FILE_ALL_ACCESS.0 {
                return Ok(false);
            }
            if is_user {
                saw_user = true;
            }
            if is_system {
                saw_system = true;
            }
        }
    }

    Ok(saw_user && saw_system)
}
