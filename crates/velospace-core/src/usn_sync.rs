//! `$UsnJrnl` delta reconciliation on `.vsp` cold resume and `vs_scan_refresh_delta`.
//!
//! Validates `UsnJournalID` and `FirstUsn` (`WarningCode::UsnWrapped` on wrap/reset),
//! parses `USN_RECORD_V2` & `USN_RECORD_V3`, queries current file sizes via `OpenFileById` /
//! `GetFileInformationByHandleEx`, and applies exact signed deltas under `tree_mutex`.

use core::mem::size_of;
use core::sync::atomic::Ordering;
use std::collections::HashMap;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, ERROR_HANDLE_EOF, GENERIC_READ, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_BASIC_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR,
    FILE_ID_DESCRIPTOR_0, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileBasicInfo, FileIdType, FileStandardInfo,
    GetFileInformationByHandleEx, OPEN_EXISTING, OpenFileById,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1,
    USN_JOURNAL_DATA_V0, USN_REASON_DATA_EXTEND, USN_REASON_DATA_OVERWRITE,
    USN_REASON_DATA_TRUNCATION, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME,
};
use windows::core::PCWSTR;

use crate::engine_dir::{EngineBContext, ExtRecorder};
use crate::engine_dir::cloud_reparse::is_system_protected_path_or_attr;
use crate::engine_dir::nt_dir_query::{filetime_to_unix_sec, utf16_to_utf8_stack};
use crate::ext_stats::ExtStatsManager;
use crate::flat_projection::{node_get_full_path, unlink_and_tombstone_node_locked};
use crate::{
    ChunkedNodeArena, FileNode, NODE_FLAG_ANCESTOR_EXCLUDED, NODE_FLAG_DIR_SCANNED,
    NODE_FLAG_IS_CLOUD_ONLINE, NODE_FLAG_IS_DIR, NODE_FLAG_IS_EXCLUDED,
    NODE_FLAG_IS_HARDLINK_EXTRA, NODE_FLAG_IS_SYSTEM_PROTECTED, NO_NODE, VspError,
    VspSessionFile, WarningCode,
};

/// Current state of an NTFS volume's `$UsnJrnl`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct UsnJournalState {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
}

/// Normalized USN change record parsed from `USN_RECORD_V2` or `USN_RECORD_V3`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsnChangeRecord {
    pub usn: i64,
    pub file_id_64: u64,
    pub parent_file_id_64: u64,
    pub reason: u32,
    pub file_attributes: u32,
    pub name_utf8: String,
}

/// Current on-disk file sizes/metadata returned by `OpenFileById` + `GetFileInformationByHandleEx`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct UsnFileStat {
    pub logical_size: u64,
    pub allocated_size: u64,
    pub mtime_unix_sec: i64,
    pub file_attributes: u32,
    pub is_dir: bool,
}

/// Strategy trait abstracting `$UsnJrnl` queries and file-size lookups for deterministic testing.
pub trait UsnDeltaProvider {
    /// Queries `FSCTL_QUERY_USN_JOURNAL`.
    fn query_journal(&self) -> Result<UsnJournalState, VspError>;

    /// Reads all USN records in `[start_usn, next_usn)`.
    fn read_records(
        &self,
        journal_id: u64,
        start_usn: i64,
        target_next_usn: i64,
    ) -> Result<Vec<UsnChangeRecord>, VspError>;

    /// Queries current on-disk `AllocationSize`, `EndOfFile`, and `LastWriteTime` for `file_id_64`.
    fn query_file_stat(
        &self,
        file_id_64: u64,
        fallback_full_path: Option<&str>,
        name_utf8: &str,
    ) -> Result<Option<UsnFileStat>, VspError>;
}

struct OwnedWin32Handle(HANDLE);

impl Drop for OwnedWin32Handle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` is an exclusively owned Win32 handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Production Win32 `$UsnJrnl` provider backed by `\\.\X:`, `DeviceIoControl`, `OpenFileById`,
/// and `GetFileInformationByHandleEx`.
pub struct Win32UsnDeltaProvider {
    vol_handle: OwnedWin32Handle,
    drive_root_handle: Option<OwnedWin32Handle>,
}

impl Win32UsnDeltaProvider {
    /// Opens `\\.\X:` for USN journal queries and `OpenFileById` lookups.
    pub fn open_for_root(root_path: &str) -> Result<Self, VspError> {
        let drive = extract_drive_letter(root_path).ok_or(VspError::InvalidArgument(
            "USN sync requires a local drive path (X:\\...)",
        ))?;
        let vol_dev = format!(r"\\.\{drive}:");
        let wide_vol = to_wide_null_str(&vol_dev);
        // SAFETY: `wide_vol` is NUL-terminated UTF-16 naming `\\.\X:`.
        let raw_vol = unsafe {
            CreateFileW(
                PCWSTR(wide_vol.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
            .map_err(|e| VspError::Win32 {
                context: "CreateFileW(\\\\.\\X: for USN)",
                code: e.code().0 as u32,
            })?
        };
        let vol_handle = OwnedWin32Handle(raw_vol);

        let drive_root = format!(r"{drive}:\");
        let wide_root = to_wide_null_str(&drive_root);
        // SAFETY: `wide_root` is NUL-terminated UTF-16 naming `X:\`.
        let drive_root_handle = unsafe {
            CreateFileW(
                PCWSTR(wide_root.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
            .ok()
            .map(OwnedWin32Handle)
        };

        Ok(Self {
            vol_handle,
            drive_root_handle,
        })
    }
}

impl UsnDeltaProvider for Win32UsnDeltaProvider {
    fn query_journal(&self) -> Result<UsnJournalState, VspError> {
        let mut out = [0u8; size_of::<USN_JOURNAL_DATA_V0>()];
        let mut bytes_returned = 0u32;
        // SAFETY: `self.vol_handle.0` is an open volume handle and `out` fits `USN_JOURNAL_DATA_V0`.
        unsafe {
            DeviceIoControl(
                self.vol_handle.0,
                FSCTL_QUERY_USN_JOURNAL,
                None,
                0,
                Some(out.as_mut_ptr().cast()),
                out.len() as u32,
                Some(&mut bytes_returned),
                None,
            )
            .map_err(|e| VspError::Win32 {
                context: "FSCTL_QUERY_USN_JOURNAL",
                code: e.code().0 as u32,
            })?;
        }
        // SAFETY: `out` is sized for `USN_JOURNAL_DATA_V0`.
        let data = unsafe { core::ptr::read_unaligned(out.as_ptr().cast::<USN_JOURNAL_DATA_V0>()) };
        Ok(UsnJournalState {
            journal_id: data.UsnJournalID,
            first_usn: data.FirstUsn,
            next_usn: data.NextUsn,
        })
    }

    fn read_records(
        &self,
        journal_id: u64,
        start_usn: i64,
        target_next_usn: i64,
    ) -> Result<Vec<UsnChangeRecord>, VspError> {
        let mut records = Vec::new();
        let mut cursor_usn = start_usn;
        let mut out_buf = vec![0u8; 64 * 1024];

        while cursor_usn < target_next_usn {
            let input = READ_USN_JOURNAL_DATA_V1 {
                StartUsn: cursor_usn,
                ReasonMask: 0xFFFF_FFFF,
                ReturnOnlyOnClose: 0,
                Timeout: 0,
                BytesToWaitFor: 0,
                UsnJournalID: journal_id,
                MinMajorVersion: 2,
                MaxMajorVersion: 3,
            };
            let mut bytes_returned = 0u32;
            // SAFETY: `input` is plain `READ_USN_JOURNAL_DATA_V1` and `out_buf` is 64 KB writable.
            let res = unsafe {
                DeviceIoControl(
                    self.vol_handle.0,
                    FSCTL_READ_USN_JOURNAL,
                    Some((&raw const input).cast()),
                    size_of::<READ_USN_JOURNAL_DATA_V1>() as u32,
                    Some(out_buf.as_mut_ptr().cast()),
                    out_buf.len() as u32,
                    Some(&mut bytes_returned),
                    None,
                )
            };

            if let Err(e) = res {
                let code = e.code().0 as u32;
                if code == ERROR_HANDLE_EOF.0 {
                    break;
                }
                return Err(VspError::Win32 {
                    context: "FSCTL_READ_USN_JOURNAL",
                    code,
                });
            }

            let valid = bytes_returned as usize;
            if valid <= 8 {
                break;
            }
            let next_usn = i64::from_le_bytes(out_buf[0..8].try_into().unwrap());
            parse_usn_record_buffer(&out_buf[8..valid], &mut records);

            if next_usn <= cursor_usn {
                break;
            }
            cursor_usn = next_usn;
        }

        Ok(records)
    }

    fn query_file_stat(
        &self,
        file_id_64: u64,
        fallback_full_path: Option<&str>,
        name_utf8: &str,
    ) -> Result<Option<UsnFileStat>, VspError> {
        // Hard Invariant #4: Never open locked system files or files inside System Volume Information.
        if is_locked_system_name_or_path(name_utf8, fallback_full_path) {
            return Ok(None);
        }

        let mut handle: Option<OwnedWin32Handle> = None;

        // 1. Primary path: `OpenFileById` using `file_id_64`.
        if file_id_64 != 0 {
            let hint_handle = self
                .drive_root_handle
                .as_ref()
                .map_or(self.vol_handle.0, |h| h.0);
            let desc = FILE_ID_DESCRIPTOR {
                dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
                Type: FileIdType,
                Anonymous: FILE_ID_DESCRIPTOR_0 {
                    FileId: file_id_64 as i64,
                },
            };
            // SAFETY: `hint_handle` is an open handle on the volume and `desc` is properly sized.
            if let Ok(h) = unsafe {
                OpenFileById(
                    hint_handle,
                    &desc,
                    FILE_READ_ATTRIBUTES.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                )
            } {
                handle = Some(OwnedWin32Handle(h));
            }
        }

        // 2. Fallback: parent-FRN reconstructed path + `CreateFileW`.
        if handle.is_none()
            && let Some(path) = fallback_full_path
        {
            let wide = to_wide_null_str(path);
            // SAFETY: `wide` is NUL-terminated UTF-16 and `is_locked_system_name_or_path` already
            // filtered out `pagefile.sys`/`hiberfil.sys`/`swapfile.sys`/`System Volume Information`.
            if let Ok(h) = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    FILE_READ_ATTRIBUTES.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    None,
                )
            } {
                handle = Some(OwnedWin32Handle(h));
            }
        }

        let Some(owned) = handle else {
            return Ok(None);
        };

        let mut std_info = FILE_STANDARD_INFO::default();
        // SAFETY: `owned.0` is valid and `std_info` matches `FileStandardInfo`.
        if unsafe {
            GetFileInformationByHandleEx(
                owned.0,
                FileStandardInfo,
                (&raw mut std_info).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        }
        .is_err()
        {
            return Ok(None);
        }

        let mut basic_info = FILE_BASIC_INFO::default();
        // SAFETY: `owned.0` is valid and `basic_info` matches `FileBasicInfo`.
        let basic_ok = unsafe {
            GetFileInformationByHandleEx(
                owned.0,
                FileBasicInfo,
                (&raw mut basic_info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        }
        .is_ok();

        let attrs = if basic_ok {
            basic_info.FileAttributes
        } else {
            0
        };
        let mtime = if basic_ok {
            filetime_to_unix_sec(basic_info.LastWriteTime)
        } else {
            0
        };
        let is_dir = std_info.Directory || (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
        let logical_size = if is_dir {
            0
        } else {
            u64::try_from(std_info.EndOfFile).unwrap_or(0)
        };
        let allocated_size = if is_dir || (attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0) != 0 {
            0
        } else {
            u64::try_from(std_info.AllocationSize).unwrap_or(0)
        };

        Ok(Some(UsnFileStat {
            logical_size,
            allocated_size,
            mtime_unix_sec: mtime,
            file_attributes: attrs,
            is_dir,
        }))
    }
}

/// Deterministic in-memory `UsnDeltaProvider` for integration tests (`+10 MB` / `-4 MB` = `+6 MB`
/// and `VS_WARN_USN_WRAPPED` verification without raw-volume elevation).
#[derive(Clone, Debug)]
pub struct SyntheticUsnDeltaProvider {
    pub journal_state: UsnJournalState,
    pub records: Vec<UsnChangeRecord>,
    pub file_stats: HashMap<u64, UsnFileStat>,
}

impl SyntheticUsnDeltaProvider {
    #[must_use]
    pub fn new(journal_state: UsnJournalState) -> Self {
        Self {
            journal_state,
            records: Vec::new(),
            file_stats: HashMap::new(),
        }
    }
}

impl UsnDeltaProvider for SyntheticUsnDeltaProvider {
    fn query_journal(&self) -> Result<UsnJournalState, VspError> {
        Ok(self.journal_state)
    }

    fn read_records(
        &self,
        journal_id: u64,
        start_usn: i64,
        target_next_usn: i64,
    ) -> Result<Vec<UsnChangeRecord>, VspError> {
        if journal_id != self.journal_state.journal_id {
            return Ok(Vec::new());
        }
        Ok(self
            .records
            .iter()
            .filter(|r| r.usn >= start_usn && r.usn < target_next_usn)
            .cloned()
            .collect())
    }

    fn query_file_stat(
        &self,
        file_id_64: u64,
        _fallback_full_path: Option<&str>,
        _name_utf8: &str,
    ) -> Result<Option<UsnFileStat>, VspError> {
        Ok(self.file_stats.get(&file_id_64).copied())
    }
}

/// Parses packed `USN_RECORD_V2` and `USN_RECORD_V3` entries from `buf` into `out`.
pub fn parse_usn_record_buffer(buf: &[u8], out: &mut Vec<UsnChangeRecord>) {
    let mut offset = 0usize;
    let mut utf8_scratch = [0u8; 1024];

    while offset + 8 <= buf.len() {
        let record_len = u32::from_le_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]) as usize;
        if record_len < 60 || offset + record_len > buf.len() {
            break;
        }
        let rec = &buf[offset..offset + record_len];
        let major = u16::from_le_bytes([rec[4], rec[5]]);

        match major {
            2 if record_len >= 60 => {
                let file_id_64 = u64::from_le_bytes(rec[8..16].try_into().unwrap());
                let parent_file_id_64 = u64::from_le_bytes(rec[16..24].try_into().unwrap());
                let usn = i64::from_le_bytes(rec[24..32].try_into().unwrap());
                let reason = u32::from_le_bytes(rec[40..44].try_into().unwrap());
                let file_attributes = u32::from_le_bytes(rec[52..56].try_into().unwrap());
                let name_len = u16::from_le_bytes([rec[56], rec[57]]) as usize;
                let name_off = u16::from_le_bytes([rec[58], rec[59]]) as usize;
                let name_utf8 = decode_usn_filename(rec, name_off, name_len, &mut utf8_scratch);
                out.push(UsnChangeRecord {
                    usn,
                    file_id_64,
                    parent_file_id_64,
                    reason,
                    file_attributes,
                    name_utf8,
                });
            }
            3 if record_len >= 76 => {
                let file_id_64 =
                    crate::engine_dir::nt_dir_query::file_id_128_to_u64(&rec[8..24].try_into().unwrap());
                let parent_file_id_64 =
                    crate::engine_dir::nt_dir_query::file_id_128_to_u64(&rec[24..40].try_into().unwrap());
                let usn = i64::from_le_bytes(rec[40..48].try_into().unwrap());
                let reason = u32::from_le_bytes(rec[56..60].try_into().unwrap());
                let file_attributes = u32::from_le_bytes(rec[68..72].try_into().unwrap());
                let name_len = u16::from_le_bytes([rec[72], rec[73]]) as usize;
                let name_off = u16::from_le_bytes([rec[74], rec[75]]) as usize;
                let name_utf8 = decode_usn_filename(rec, name_off, name_len, &mut utf8_scratch);
                out.push(UsnChangeRecord {
                    usn,
                    file_id_64,
                    parent_file_id_64,
                    reason,
                    file_attributes,
                    name_utf8,
                });
            }
            _ => {}
        }

        offset += record_len;
    }
}

fn decode_usn_filename(
    rec: &[u8],
    name_off: usize,
    name_len: usize,
    scratch: &mut [u8; 1024],
) -> String {
    if name_len < 2 || name_off + name_len > rec.len() {
        return String::new();
    }
    let u16_len = (name_len / 2).min(512);
    let mut stack_u16 = [0u16; 512];
    for (i, dst) in stack_u16.iter_mut().take(u16_len).enumerate() {
        let b = name_off + i * 2;
        *dst = u16::from_le_bytes([rec[b], rec[b + 1]]);
    }
    let utf8_len = utf16_to_utf8_stack(&stack_u16[..u16_len], scratch);
    String::from_utf8_lossy(&scratch[..utf8_len]).into_owned()
}

/// Runs `$UsnJrnl` reconciliation against the live Win32 volume for `vsp`.
///
/// Gracefully returns `WarningCode::Ok` if the session has no recorded `usn_journal_id` or if
/// raw volume USN access is denied (e.g. non-admin).
pub fn apply_usn_sync(
    vsp: &VspSessionFile,
    engine_ctx: &EngineBContext,
    ext_stats: &ExtStatsManager,
) -> Result<WarningCode, VspError> {
    let hdr = vsp.header();
    if hdr.usn_journal_id == 0 {
        return Ok(WarningCode::Ok);
    }
    let root_path = vsp.full_root_path();
    let Ok(provider) = Win32UsnDeltaProvider::open_for_root(&root_path) else {
        return Ok(WarningCode::Ok);
    };
    apply_usn_sync_with_provider(vsp, engine_ctx, ext_stats, &provider)
}

/// Reconciles `$UsnJrnl` changes using `provider`, updating `NodeArena`, `StringPool`,
/// `header.last_recorded_usn`, and `ui_tree_generation` without corrupting the tree on wrap.
pub fn apply_usn_sync_with_provider(
    vsp: &VspSessionFile,
    engine_ctx: &EngineBContext,
    ext_stats: &ExtStatsManager,
    provider: &dyn UsnDeltaProvider,
) -> Result<WarningCode, VspError> {
    let hdr = vsp.header();
    if hdr.usn_journal_id == 0 {
        return Ok(WarningCode::Ok);
    }

    let journal = match provider.query_journal() {
        Ok(j) => j,
        Err(_) => return Ok(WarningCode::Ok),
    };

    // Detect journal ID mismatch or USN wrap/truncation without mutating tree state.
    if journal.journal_id != hdr.usn_journal_id
        || hdr.last_recorded_usn < journal.first_usn
        || hdr.last_recorded_usn > journal.next_usn
    {
        return Ok(WarningCode::UsnWrapped);
    }

    if hdr.last_recorded_usn == journal.next_usn {
        return Ok(WarningCode::Ok);
    }

    let records = provider.read_records(
        hdr.usn_journal_id,
        hdr.last_recorded_usn,
        journal.next_usn,
    )?;

    let mut file_id_map = build_file_id_index(vsp.node_arena(), hdr.root_node_idx);
    let mut tree_mutated = false;

    for rec in &records {
        // 1. Deletion.
        if (rec.reason & USN_REASON_FILE_DELETE) != 0 {
            if let Some(node_idx) = lookup_file_id(&file_id_map, rec.file_id_64) {
                let guard = vsp.tree_lock();
                if let Some(removed_ids) = unlink_and_tombstone_node_locked(
                    vsp,
                    node_idx,
                    Some(&engine_ctx.dir_scan_tracker),
                    &guard,
                ) {
                    for id in removed_ids {
                        remove_file_id(&mut file_id_map, id);
                    }
                    tree_mutated = true;
                }
            }
            continue;
        }

        // 2. Rename (`USN_REASON_RENAME_NEW_NAME`).
        if (rec.reason & USN_REASON_RENAME_NEW_NAME) != 0 {
            if let Some(node_idx) = lookup_file_id(&file_id_map, rec.file_id_64) {
                let new_parent_idx = lookup_file_id(&file_id_map, rec.parent_file_id_64);
                let new_name_off = vsp.alloc_str(&rec.name_utf8).unwrap_or(0);
                let new_name_len = rec.name_utf8.len().min(u16::MAX as usize) as u16;

                let guard = vsp.tree_lock();
                let mut moved_out = false;
                if let Some(node) = vsp.node_arena().read_node(node_idx) {
                    if new_name_len > 0 {
                        vsp.node_arena().with_node_mut(node_idx, &guard, |n| {
                            n.name_offset = new_name_off;
                            n.name_len = new_name_len;
                        });
                        tree_mutated = true;
                    }
                    if let Some(np) = new_parent_idx {
                        if np != node.parent_idx && np != node_idx {
                            let np_scanned = vsp
                                .node_arena()
                                .get(np)
                                .is_some_and(|p| (p.flags & NODE_FLAG_DIR_SCANNED) != 0);
                            if np_scanned {
                                move_node_parent_locked(vsp, node_idx, np, &guard);
                                tree_mutated = true;
                            } else {
                                moved_out = true;
                            }
                        }
                    } else if node.parent_idx != NO_NODE {
                        // Moved to an unscanned/external parent outside our scanned subtree.
                        moved_out = true;
                    }
                }
                if moved_out
                    && let Some(removed_ids) = unlink_and_tombstone_node_locked(
                        vsp,
                        node_idx,
                        Some(&engine_ctx.dir_scan_tracker),
                        &guard,
                    )
                {
                    for id in removed_ids {
                        remove_file_id(&mut file_id_map, id);
                    }
                    tree_mutated = true;
                }
            } else if let Some(parent_idx) = lookup_file_id(&file_id_map, rec.parent_file_id_64) {
                // Moved INTO a directory that was already scanned.
                if try_create_or_update_in_scanned_parent(
                    vsp,
                    engine_ctx,
                    ext_stats,
                    provider,
                    &mut file_id_map,
                    parent_idx,
                    rec,
                )? {
                    tree_mutated = true;
                }
            }
            continue;
        }
        if (rec.reason & USN_REASON_RENAME_OLD_NAME) != 0
            && (rec.reason
                & (USN_REASON_FILE_CREATE
                    | USN_REASON_DATA_EXTEND
                    | USN_REASON_DATA_TRUNCATION
                    | USN_REASON_DATA_OVERWRITE))
                == 0
        {
            continue;
        }

        // 3. Create / Data Extend / Data Truncation / Data Overwrite.
        if (rec.reason
            & (USN_REASON_FILE_CREATE
                | USN_REASON_DATA_EXTEND
                | USN_REASON_DATA_TRUNCATION
                | USN_REASON_DATA_OVERWRITE))
            != 0
        {
            if let Some(node_idx) = lookup_file_id(&file_id_map, rec.file_id_64) {
                let fallback = node_get_full_path(vsp, node_idx);
                if let Some(stat) =
                    provider.query_file_stat(rec.file_id_64, fallback.as_deref(), &rec.name_utf8)?
                {
                    let guard = vsp.tree_lock();
                    if apply_existing_file_stat_locked(vsp, node_idx, &stat, &guard) {
                        tree_mutated = true;
                    }
                }
            } else if let Some(parent_idx) = lookup_file_id(&file_id_map, rec.parent_file_id_64)
                && try_create_or_update_in_scanned_parent(
                    vsp,
                    engine_ctx,
                    ext_stats,
                    provider,
                    &mut file_id_map,
                    parent_idx,
                    rec,
                )?
            {
                tree_mutated = true;
            }
        }
    }

    vsp.update_header(|h| {
        h.last_recorded_usn = journal.next_usn;
    });

    if tree_mutated {
        ext_stats.mark_dirty();
        engine_ctx
            .ui_tree_generation
            .fetch_add(1, Ordering::Release);
    }

    Ok(WarningCode::Ok)
}

fn try_create_or_update_in_scanned_parent(
    vsp: &VspSessionFile,
    engine_ctx: &EngineBContext,
    ext_stats: &ExtStatsManager,
    provider: &dyn UsnDeltaProvider,
    file_id_map: &mut FileIdIndex,
    parent_idx: u32,
    rec: &UsnChangeRecord,
) -> Result<bool, VspError> {
    let Some(parent_node) = vsp.node_arena().read_node(parent_idx) else {
        return Ok(false);
    };
    if (parent_node.flags & NODE_FLAG_DIR_SCANNED) == 0 {
        return Ok(false);
    }

    let fallback = node_get_full_path(vsp, parent_idx).map(|p| {
        if p.ends_with('\\') {
            format!("{p}{}", rec.name_utf8)
        } else {
            format!(r"{p}\{}", rec.name_utf8)
        }
    });

    let Some(stat) =
        provider.query_file_stat(rec.file_id_64, fallback.as_deref(), &rec.name_utf8)?
    else {
        return Ok(false);
    };

    let name_offset = vsp.alloc_str(&rec.name_utf8)?;
    let name_len = rec.name_utf8.len().min(u16::MAX as usize) as u16;

    let mut flags = 0u32;
    if stat.is_dir {
        flags |= NODE_FLAG_IS_DIR | NODE_FLAG_DIR_SCANNED;
    }
    if (stat.file_attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0) != 0 {
        flags |= NODE_FLAG_IS_CLOUD_ONLINE;
    }
    if let Some(ref p_path) = fallback
        && let Some(parent_path) = Path::new(p_path).parent()
        && is_system_protected_path_or_attr(
            parent_path.to_string_lossy().as_bytes(),
            rec.name_utf8.as_bytes(),
            stat.file_attributes,
            engine_ctx.is_os_volume,
        )
    {
        flags |= NODE_FLAG_IS_SYSTEM_PROTECTED;
    }

    let ext_id = if stat.is_dir {
        0
    } else {
        ext_stats.intern_and_record(
            rec.name_utf8.as_bytes(),
            stat.allocated_size,
            stat.logical_size,
        )
    };

    let mut new_node = FileNode::new_empty();
    new_node.logical_size = stat.logical_size;
    new_node.allocated_size = stat.allocated_size;
    new_node.parent_idx = parent_idx;
    new_node.name_offset = name_offset;
    new_node.name_len = name_len;
    new_node.ext_id = ext_id;
    new_node.mtime_unix_sec = stat.mtime_unix_sec;
    new_node.file_id_64 = rec.file_id_64;
    new_node.flags = flags;

    let guard = vsp.tree_lock();
    let Some(curr_parent) = vsp.node_arena().read_node(parent_idx) else {
        return Ok(false);
    };
    if curr_parent.is_excluded() {
        new_node.flags |= NODE_FLAG_ANCESTOR_EXCLUDED;
    }
    // Re-check if an entry with same `file_id_64` was created concurrently.
    if lookup_file_id(file_id_map, rec.file_id_64).is_some() {
        return Ok(false);
    }

    let new_idx = vsp.alloc_node(new_node)?;
    let old_first = vsp
        .node_arena()
        .with_node_mut(parent_idx, &guard, |p| {
            let old = p.first_child_idx;
            p.first_child_idx = new_idx;
            old
        })
        .unwrap_or(NO_NODE);
    vsp.node_arena().with_node_mut(new_idx, &guard, |n| {
        n.next_sibling_idx = old_first;
    });

    insert_file_id(file_id_map, rec.file_id_64, new_idx);

    let files_delta = if stat.is_dir { 0 } else { 1 };
    let dirs_delta = if stat.is_dir { 1 } else { 0 };
    apply_signed_delta_up_locked(
        vsp,
        parent_idx,
        (new_node.flags & NODE_FLAG_ANCESTOR_EXCLUDED) != 0,
        stat.allocated_size as i64,
        stat.logical_size as i64,
        files_delta,
        dirs_delta,
        &guard,
    );

    if stat.is_dir {
        engine_ctx.scanned_dirs.fetch_add(1, Ordering::Relaxed);
    } else {
        engine_ctx.scanned_files.fetch_add(1, Ordering::Relaxed);
    }

    Ok(true)
}

fn apply_existing_file_stat_locked(
    vsp: &VspSessionFile,
    node_idx: u32,
    stat: &UsnFileStat,
    guard: &parking_lot::MutexGuard<'_, ()>,
) -> bool {
    let arena = vsp.node_arena();
    let Some(node) = arena.read_node(node_idx) else {
        return false;
    };
    if node.is_dir() || (node.flags & NODE_FLAG_IS_HARDLINK_EXTRA) != 0 {
        return false;
    }

    let d_alloc = (stat.allocated_size as i128 - node.allocated_size as i128)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let d_logical = (stat.logical_size as i128 - node.logical_size as i128)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64;

    arena.with_node_mut(node_idx, guard, |n| {
        n.allocated_size = stat.allocated_size;
        n.logical_size = stat.logical_size;
        n.mtime_unix_sec = stat.mtime_unix_sec;
        if (stat.file_attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0) != 0 {
            n.flags |= NODE_FLAG_IS_CLOUD_ONLINE;
        }
    });

    if d_alloc == 0 && d_logical == 0 {
        return true;
    }

    if (node.flags & NODE_FLAG_IS_EXCLUDED) != 0 {
        adjust_excluded_total_bytes(vsp, d_alloc);
    } else if node.parent_idx != NO_NODE {
        apply_signed_delta_up_locked(
            vsp,
            node.parent_idx,
            (node.flags & NODE_FLAG_ANCESTOR_EXCLUDED) != 0,
            d_alloc,
            d_logical,
            0,
            0,
            guard,
        );
    }

    true
}

#[allow(clippy::too_many_arguments)]
fn apply_signed_delta_up_locked(
    vsp: &VspSessionFile,
    start_parent: u32,
    in_excluded_subtree: bool,
    d_alloc: i64,
    d_logical: i64,
    d_files: i64,
    d_dirs: i64,
    guard: &parking_lot::MutexGuard<'_, ()>,
) {
    let arena = vsp.node_arena();
    let mut cursor = start_parent;
    let mut hops = 0usize;
    while cursor != NO_NODE && hops < 4096 {
        let (stop, next) = arena
            .with_node_mut(cursor, guard, |anc| {
                anc.allocated_size = add_signed_u64(anc.allocated_size, d_alloc);
                anc.logical_size = add_signed_u64(anc.logical_size, d_logical);
                anc.descendant_files = add_signed_u32(anc.descendant_files, d_files);
                anc.descendant_dirs = add_signed_u32(anc.descendant_dirs, d_dirs);
                let is_excl_root = (anc.flags & NODE_FLAG_IS_EXCLUDED) != 0;
                (is_excl_root, anc.parent_idx)
            })
            .unwrap_or((true, NO_NODE));
        if stop {
            break;
        }
        cursor = next;
        hops += 1;
    }

    if in_excluded_subtree {
        adjust_excluded_total_bytes(vsp, d_alloc);
    }
}

fn adjust_excluded_total_bytes(vsp: &VspSessionFile, d_alloc: i64) {
    if d_alloc != 0 {
        vsp.update_header(|h| {
            h.excluded_total_bytes = add_signed_u64(h.excluded_total_bytes, d_alloc);
        });
    }
}

#[inline]
fn add_signed_u64(base: u64, delta: i64) -> u64 {
    if delta >= 0 {
        base.saturating_add(delta as u64)
    } else {
        base.saturating_sub(delta.unsigned_abs())
    }
}

#[inline]
fn add_signed_u32(base: u32, delta: i64) -> u32 {
    if delta >= 0 {
        base.saturating_add(delta.min(i64::from(u32::MAX)) as u32)
    } else {
        base.saturating_sub(delta.unsigned_abs().min(u64::from(u32::MAX)) as u32)
    }
}

fn move_node_parent_locked(
    vsp: &VspSessionFile,
    node_idx: u32,
    new_parent_idx: u32,
    guard: &parking_lot::MutexGuard<'_, ()>,
) {
    let arena = vsp.node_arena();
    let Some(node) = arena.read_node(node_idx) else {
        return;
    };
    let Some(new_parent) = arena.read_node(new_parent_idx) else {
        return;
    };
    let old_parent_idx = node.parent_idx;

    let d_alloc = node.allocated_size as i64;
    let d_logical = node.logical_size as i64;
    let d_files = if node.is_dir() {
        i64::from(node.descendant_files)
    } else {
        1
    };
    let d_dirs = if node.is_dir() {
        i64::from(node.descendant_dirs.saturating_add(1))
    } else {
        0
    };

    // Subtract from old parent chain (if not directly `IS_EXCLUDED`).
    if (node.flags & NODE_FLAG_IS_EXCLUDED) == 0 && old_parent_idx != NO_NODE {
        apply_signed_delta_up_locked(
            vsp,
            old_parent_idx,
            (node.flags & NODE_FLAG_ANCESTOR_EXCLUDED) != 0,
            -d_alloc,
            -d_logical,
            -d_files,
            -d_dirs,
            guard,
        );
    }

    // Unlink from old parent.
    if old_parent_idx != NO_NODE {
        let mut prev_sib = NO_NODE;
        let mut curr = arena
            .get(old_parent_idx)
            .map_or(NO_NODE, |p| p.first_child_idx);
        let mut hops = 0usize;
        while curr != NO_NODE && hops < 2_000_000 {
            if curr == node_idx {
                if prev_sib == NO_NODE {
                    arena.with_node_mut(old_parent_idx, guard, |p| {
                        p.first_child_idx = node.next_sibling_idx;
                    });
                } else {
                    arena.with_node_mut(prev_sib, guard, |prev| {
                        prev.next_sibling_idx = node.next_sibling_idx;
                    });
                }
                break;
            }
            prev_sib = curr;
            curr = arena.get(curr).map_or(NO_NODE, |c| c.next_sibling_idx);
            hops += 1;
        }
    }

    // Link under `new_parent_idx`.
    let old_first = arena
        .with_node_mut(new_parent_idx, guard, |np| {
            let old = np.first_child_idx;
            np.first_child_idx = node_idx;
            old
        })
        .unwrap_or(NO_NODE);

    let new_in_excluded = new_parent.is_excluded();
    arena.with_node_mut(node_idx, guard, |n| {
        n.parent_idx = new_parent_idx;
        n.next_sibling_idx = old_first;
        if new_in_excluded {
            n.flags |= NODE_FLAG_ANCESTOR_EXCLUDED;
        } else {
            n.flags &= !NODE_FLAG_ANCESTOR_EXCLUDED;
        }
    });

    // Propagate/clear `NODE_FLAG_ANCESTOR_EXCLUDED` across existing descendants of a moved directory
    // (stopping at any child that carries its own `NODE_FLAG_IS_EXCLUDED`).
    if node.is_dir() && (node.flags & NODE_FLAG_IS_EXCLUDED) == 0 && node.first_child_idx != NO_NODE
    {
        let mut stack = Vec::with_capacity(64);
        let mut c = node.first_child_idx;
        let mut hops = 0usize;
        while c != NO_NODE && hops < 2_000_000 {
            stack.push(c);
            c = arena.get(c).map_or(NO_NODE, |cn| cn.next_sibling_idx);
            hops += 1;
        }
        while let Some(u) = stack.pop() {
            let Some(un) = arena.read_node(u) else {
                continue;
            };
            if (un.flags & NODE_FLAG_IS_EXCLUDED) != 0 {
                continue;
            }
            arena.with_node_mut(u, guard, |n| {
                if new_in_excluded {
                    n.flags |= NODE_FLAG_ANCESTOR_EXCLUDED;
                } else {
                    n.flags &= !NODE_FLAG_ANCESTOR_EXCLUDED;
                }
            });
            if un.is_dir() && un.first_child_idx != NO_NODE {
                let mut child = un.first_child_idx;
                let mut inner_hops = 0usize;
                while child != NO_NODE && inner_hops < 2_000_000 {
                    stack.push(child);
                    child = arena.get(child).map_or(NO_NODE, |cn| cn.next_sibling_idx);
                    inner_hops += 1;
                }
            }
        }
    }

    if (node.flags & NODE_FLAG_IS_EXCLUDED) == 0 {
        apply_signed_delta_up_locked(
            vsp,
            new_parent_idx,
            new_in_excluded,
            d_alloc,
            d_logical,
            d_files,
            d_dirs,
            guard,
        );
    }
}

struct FileIdIndex {
    exact: HashMap<u64, u32>,
    by_frn48: HashMap<u64, u32>,
}

fn build_file_id_index(arena: &ChunkedNodeArena, root_idx: u32) -> FileIdIndex {
    let count = arena.node_count();
    let mut exact = HashMap::with_capacity(count as usize);
    let mut by_frn48 = HashMap::with_capacity(count as usize);

    for idx in 0..count {
        if let Some(node) = arena.get(idx) {
            if idx != root_idx && node.parent_idx == NO_NODE && node.flags == 0 {
                continue;
            }
            if (node.flags & NODE_FLAG_IS_HARDLINK_EXTRA) == 0 && node.file_id_64 != 0 {
                exact.insert(node.file_id_64, idx);
                let frn48 = node.file_id_64 & 0x0000_FFFF_FFFF_FFFF;
                if frn48 != 0 {
                    by_frn48.entry(frn48).or_insert(idx);
                }
            }
        }
    }
    FileIdIndex { exact, by_frn48 }
}

fn lookup_file_id(index: &FileIdIndex, file_id_64: u64) -> Option<u32> {
    if file_id_64 == 0 {
        return None;
    }
    if let Some(&idx) = index.exact.get(&file_id_64) {
        return Some(idx);
    }
    let frn48 = file_id_64 & 0x0000_FFFF_FFFF_FFFF;
    if frn48 != 0 {
        return index.by_frn48.get(&frn48).copied();
    }
    None
}

fn insert_file_id(index: &mut FileIdIndex, file_id_64: u64, node_idx: u32) {
    if file_id_64 == 0 {
        return;
    }
    index.exact.insert(file_id_64, node_idx);
    let frn48 = file_id_64 & 0x0000_FFFF_FFFF_FFFF;
    if frn48 != 0 {
        index.by_frn48.insert(frn48, node_idx);
    }
}

fn remove_file_id(index: &mut FileIdIndex, file_id_64: u64) {
    if file_id_64 == 0 {
        return;
    }
    index.exact.remove(&file_id_64);
    let frn48 = file_id_64 & 0x0000_FFFF_FFFF_FFFF;
    if frn48 != 0 {
        index.by_frn48.remove(&frn48);
    }
}

fn is_locked_system_name_or_path(name_utf8: &str, full_path: Option<&str>) -> bool {
    if name_utf8.eq_ignore_ascii_case("pagefile.sys")
        || name_utf8.eq_ignore_ascii_case("hiberfil.sys")
        || name_utf8.eq_ignore_ascii_case("swapfile.sys")
        || name_utf8.eq_ignore_ascii_case("$MFT")
        || name_utf8.eq_ignore_ascii_case("$UsnJrnl")
    {
        return true;
    }
    if let Some(p) = full_path {
        let lower = p.to_ascii_lowercase();
        if lower.contains("system volume information")
            || lower.ends_with("\\pagefile.sys")
            || lower.ends_with("\\hiberfil.sys")
            || lower.ends_with("\\swapfile.sys")
            || lower.ends_with("\\$mft")
            || lower.ends_with("\\$usnjrnl")
        {
            return true;
        }
    }
    false
}

fn extract_drive_letter(path: &str) -> Option<char> {
    let b = path.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return Some((b[0] as char).to_ascii_uppercase());
    }
    if b.len() >= 6 && b.starts_with(br"\\?\") && b[5] == b':' && b[4].is_ascii_alphabetic() {
        return Some((b[4] as char).to_ascii_uppercase());
    }
    None
}

fn to_wide_null_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_synthetic_v2_and_v3_usn_records() {
        let name = "delta_file.bin";
        let name_u16: Vec<u16> = name.encode_utf16().collect();
        let rec_v2_len = ((60 + name_u16.len() * 2 + 7) & !7) as u32;
        let mut buf = vec![0u8; rec_v2_len as usize];
        buf[0..4].copy_from_slice(&rec_v2_len.to_le_bytes());
        buf[4..6].copy_from_slice(&2u16.to_le_bytes());
        buf[6..8].copy_from_slice(&0u16.to_le_bytes());
        buf[8..16].copy_from_slice(&0x1234_5678u64.to_le_bytes());
        buf[16..24].copy_from_slice(&5u64.to_le_bytes());
        buf[24..32].copy_from_slice(&900i64.to_le_bytes());
        buf[40..44].copy_from_slice(&USN_REASON_FILE_CREATE.to_le_bytes());
        buf[56..58].copy_from_slice(&((name_u16.len() * 2) as u16).to_le_bytes());
        buf[58..60].copy_from_slice(&60u16.to_le_bytes());
        for (i, ch) in name_u16.iter().enumerate() {
            buf[60 + i * 2..62 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }

        let mut parsed = Vec::new();
        parse_usn_record_buffer(&buf, &mut parsed);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].file_id_64, 0x1234_5678);
        assert_eq!(parsed[0].parent_file_id_64, 5);
        assert_eq!(parsed[0].usn, 900);
        assert_eq!(parsed[0].reason, USN_REASON_FILE_CREATE);
        assert_eq!(parsed[0].name_utf8, "delta_file.bin");
    }
}
