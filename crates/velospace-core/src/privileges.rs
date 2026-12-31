//! Windows privilege acquisition, elevation detection, Hybrid P-Core/E-Core QoS,
//! and handle I/O priority control.

use core::mem::size_of;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_BACKUP_NAME, SE_MANAGE_VOLUME_NAME, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, SE_SECURITY_NAME,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenElevation,
    TokenPrivileges,
};
use windows::Win32::Storage::FileSystem::{
    FILE_IO_PRIORITY_HINT_INFO, FileIoPriorityHintInfo, IoPriorityHintLow, IoPriorityHintNormal,
    SetFileInformationByHandle,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, SetThreadInformation,
    THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE, ThreadPowerThrottling,
};
use windows::core::PCWSTR;

use crate::VspError;

struct TokenHandleGuard(HANDLE);

impl Drop for TokenHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` is an owned token handle opened by `OpenProcessToken`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Summary of token elevation and scan-related privileges on the current process.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PrivilegeStatus {
    pub is_elevated: bool,
    pub se_backup: bool,
    pub se_security: bool,
    pub se_manage_volume: bool,
    pub se_restore: bool,
}

impl PrivilegeStatus {
    /// Returns `true` if the process is elevated and holds `SeBackupPrivilege`.
    #[must_use]
    pub const fn is_elevated_with_backup(&self) -> bool {
        self.is_elevated && self.se_backup
    }
}

fn try_enable_single_privilege(token: HANDLE, priv_name: PCWSTR) -> bool {
    let mut luid = LUID::default();
    // SAFETY: `priv_name` is a static NUL-terminated UTF-16 privilege constant and `luid` is a valid out-pointer.
    if unsafe { LookupPrivilegeValueW(PCWSTR::null(), priv_name, &mut luid) }.is_err() {
        return false;
    }

    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };

    // SAFETY: `token` was opened with `TOKEN_ADJUST_PRIVILEGES` and `tp` is a valid single-entry
    // `TOKEN_PRIVILEGES` structure matching `size_of::<TOKEN_PRIVILEGES>()`.
    let adjust_res = unsafe {
        AdjustTokenPrivileges(
            token,
            false,
            Some(&raw const tp),
            size_of::<TOKEN_PRIVILEGES>() as u32,
            None,
            None,
        )
    };
    if adjust_res.is_err() {
        return false;
    }

    // `AdjustTokenPrivileges` returns TRUE even when `ERROR_NOT_ALL_ASSIGNED` occurs.
    // SAFETY: Called immediately after `AdjustTokenPrivileges` on the current thread.
    let err = unsafe { GetLastError() };
    err != ERROR_NOT_ALL_ASSIGNED
}

fn is_token_elevated(token: HANDLE) -> bool {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut ret_len = 0u32;
    // SAFETY: `token` has `TOKEN_QUERY` and `elevation` matches `TokenElevation` size.
    let res = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    };
    res.is_ok() && elevation.TokenIsElevated != 0
}

fn token_has_enabled_privilege(token: HANDLE, priv_name: PCWSTR) -> bool {
    let mut target_luid = LUID::default();
    // SAFETY: `priv_name` is a static NUL-terminated UTF-16 constant.
    if unsafe { LookupPrivilegeValueW(PCWSTR::null(), priv_name, &mut target_luid) }.is_err() {
        return false;
    }

    let mut needed = 0u32;
    // SAFETY: Querying required byte size for `TokenPrivileges` with `None` buffer is standard Win32 usage.
    let first = unsafe { GetTokenInformation(token, TokenPrivileges, None, 0, &mut needed) };
    if let Err(e) = first {
        let code = e.code().0 as u32;
        if code != ERROR_INSUFFICIENT_BUFFER.0 && code != 0x8007_007A {
            return false;
        }
    }
    if needed < size_of::<u32>() as u32 {
        return false;
    }

    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` has byte capacity `needed` for `TOKEN_PRIVILEGES`.
    if unsafe {
        GetTokenInformation(
            token,
            TokenPrivileges,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .is_err()
    {
        return false;
    }

    // SAFETY: `buf` starts with `TOKEN_PRIVILEGES { PrivilegeCount, Privileges[..] }` verified against `needed`.
    unsafe {
        let tp = &*buf.as_ptr().cast::<TOKEN_PRIVILEGES>();
        let count = tp.PrivilegeCount as usize;
        let header_bytes = size_of::<u32>();
        let avail_entries =
            (needed as usize).saturating_sub(header_bytes) / size_of::<LUID_AND_ATTRIBUTES>();
        let safe_count = count.min(avail_entries);
        let entries = core::slice::from_raw_parts(tp.Privileges.as_ptr(), safe_count);
        entries.iter().any(|entry| {
            entry.Luid.LowPart == target_luid.LowPart
                && entry.Luid.HighPart == target_luid.HighPart
                && (entry.Attributes & SE_PRIVILEGE_ENABLED) == SE_PRIVILEGE_ENABLED
        })
    }
}

/// Acquires `SeBackupPrivilege`, `SeSecurityPrivilege`, `SeManageVolumePrivilege`, and
/// `SeRestorePrivilege` on the current process token, gracefully skipping privileges not held
/// by non-admin tokens.
pub fn enable_scan_privileges() -> Result<PrivilegeStatus, VspError> {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle; `token` is closed by `TokenHandleGuard`.
    let open_res = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    };
    if let Err(err) = open_res {
        // Fallback to query-only if `TOKEN_ADJUST_PRIVILEGES` is blocked by restricted token policy.
        let mut q_token = HANDLE::default();
        // SAFETY: `GetCurrentProcess()` is always valid; `q_token` is closed by `TokenHandleGuard`.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut q_token) }.is_ok() {
            let _guard = TokenHandleGuard(q_token);
            return Ok(PrivilegeStatus {
                is_elevated: is_token_elevated(q_token),
                se_backup: token_has_enabled_privilege(q_token, SE_BACKUP_NAME),
                se_security: token_has_enabled_privilege(q_token, SE_SECURITY_NAME),
                se_manage_volume: token_has_enabled_privilege(q_token, SE_MANAGE_VOLUME_NAME),
                se_restore: token_has_enabled_privilege(q_token, SE_RESTORE_NAME),
            });
        }
        return Err(VspError::Security {
            context: "OpenProcessToken(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY)",
            code: err.code().0 as u32,
        });
    }
    let _guard = TokenHandleGuard(token);

    let se_backup = try_enable_single_privilege(token, SE_BACKUP_NAME);
    let se_security = try_enable_single_privilege(token, SE_SECURITY_NAME);
    let se_manage_volume = try_enable_single_privilege(token, SE_MANAGE_VOLUME_NAME);
    let se_restore = try_enable_single_privilege(token, SE_RESTORE_NAME);
    let is_elevated = is_token_elevated(token);

    Ok(PrivilegeStatus {
        is_elevated,
        se_backup,
        se_security,
        se_manage_volume,
        se_restore,
    })
}

/// Alias matching the core specification symbol `vs_security_enable_privileges`.
pub fn vs_security_enable_privileges() -> Result<PrivilegeStatus, VspError> {
    enable_scan_privileges()
}

/// Returns `true` when the current process token is elevated (Administrator).
#[must_use]
pub fn is_process_elevated() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` is a valid pseudo-handle and `token` is closed by `TokenHandleGuard`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let _guard = TokenHandleGuard(token);
    is_token_elevated(token)
}

/// Returns `true` when the current process is elevated and has `SeBackupPrivilege` enabled.
#[must_use]
pub fn is_elevated_with_backup_privilege() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` is a valid pseudo-handle and `token` is closed by `TokenHandleGuard`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let _guard = TokenHandleGuard(token);
    is_token_elevated(token) && token_has_enabled_privilege(token, SE_BACKUP_NAME)
}

/// Configures Windows Hybrid CPU QoS (`ThreadPowerThrottling`) on the calling thread.
///
/// - `enable = true`: marks the thread for **EcoQoS** (efficiency / E-Cores), used by the
///   5-second background checkpoint and USN delta threads.
/// - `enable = false`: clears power throttling (performance / P-Cores), used by scanner workers.
pub fn set_thread_eco_qos(enable: bool) -> Result<(), VspError> {
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if enable {
            THREAD_POWER_THROTTLING_EXECUTION_SPEED
        } else {
            0
        },
    };
    // SAFETY: `GetCurrentThread()` returns the current thread pseudo-handle, and `state` matches
    // `THREAD_POWER_THROTTLING_STATE` expected for `ThreadPowerThrottling`.
    unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&raw const state).cast(),
            size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        )
        .map_err(|e| VspError::Win32 {
            context: "SetThreadInformation(ThreadPowerThrottling)",
            code: e.code().0 as u32,
        })
    }
}

/// Sets handle-level I/O priority (`IoPriorityHintLow` vs `IoPriorityHintNormal`).
pub fn set_handle_io_priority(handle: HANDLE, low_priority: bool) -> Result<(), VspError> {
    if handle.is_invalid() || handle.0.is_null() {
        return Err(VspError::InvalidArgument(
            "invalid HANDLE passed to set_handle_io_priority",
        ));
    }
    let info = FILE_IO_PRIORITY_HINT_INFO {
        PriorityHint: if low_priority {
            IoPriorityHintLow
        } else {
            IoPriorityHintNormal
        },
    };
    // SAFETY: `handle` is validated non-null/non-invalid and `info` matches `FileIoPriorityHintInfo`.
    unsafe {
        SetFileInformationByHandle(
            handle,
            FileIoPriorityHintInfo,
            (&raw const info).cast(),
            size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32,
        )
        .map_err(|e| VspError::Win32 {
            context: "SetFileInformationByHandle(FileIoPriorityHintInfo)",
            code: e.code().0 as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enable_privileges_and_eco_qos_do_not_panic() {
        let status = enable_scan_privileges().expect("OpenProcessToken should succeed");
        // Verify idempotency and consistency with `is_elevated_with_backup_privilege`.
        assert_eq!(
            status.is_elevated_with_backup(),
            is_elevated_with_backup_privilege()
        );
        // EcoQoS toggle should succeed on Windows 11.
        let _ = set_thread_eco_qos(true);
        let _ = set_thread_eco_qos(false);
    }
}
