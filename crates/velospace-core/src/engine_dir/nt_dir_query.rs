//! Native NT directory enumeration via `NtOpenFile` (`FILE_OPEN_FOR_BACKUP_INTENT |
//! FILE_OPEN_REPARSE_POINT`) and `NtQueryDirectoryFileEx` (`FileIdExtdDirectoryInformation`,
//! falling back to `FileFullDirectoryInformation`).
//!
//! Zero per-file heap allocations occur inside the directory entry loop.

use core::mem::size_of;
use core::sync::atomic::{AtomicBool, Ordering};

use windows::Wdk::Foundation::{NtClose, OBJECT_ATTRIBUTES};
use windows::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_FILE, FILE_FULL_DIR_INFORMATION, FILE_ID_EXTD_DIR_INFORMATION,
    FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    FileFullDirectoryInformation, FileIdExtdDirectoryInformation, NtOpenFile,
    NtQueryDirectoryFileEx,
};
use core::mem::offset_of;
use windows::Win32::Foundation::{
    HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, STATUS_INVALID_INFO_CLASS, STATUS_INVALID_PARAMETER,
    STATUS_NO_MORE_FILES, STATUS_NO_SUCH_FILE, STATUS_NOT_SUPPORTED, STATUS_SUCCESS,
    UNICODE_STRING,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_LIST_DIRECTORY,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;
use windows::core::PWSTR;
use xxhash_rust::xxh3::xxh3_64;

use crate::VspError;
use crate::privileges::set_handle_io_priority;

/// `64 KB` 64-byte-aligned directory enumeration buffer (allocated once per worker thread).
#[repr(C, align(64))]
pub struct AlignedDirBuf(pub [u8; 65_536]);

impl AlignedDirBuf {
    /// Allocates a zeroed 64 KB buffer on the heap (once per worker thread).
    #[must_use]
    pub fn new_boxed() -> Box<Self> {
        // SAFETY: `AlignedDirBuf` is a plain `[u8; 65536]` byte array where zero is valid.
        let layout = core::alloc::Layout::new::<Self>();
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<Self>();
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        // SAFETY: `ptr` was allocated with `Layout::new::<Self>()` and is non-null.
        unsafe { Box::from_raw(ptr) }
    }
}

/// Owned NT directory handle closed automatically with `NtClose`.
pub struct OwnedNtDirHandle(HANDLE);

// SAFETY: `OwnedNtDirHandle` owns a kernel file handle and closes it once on drop.
unsafe impl Send for OwnedNtDirHandle {}
unsafe impl Sync for OwnedNtDirHandle {}

impl Drop for OwnedNtDirHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` is an owned NT handle opened via `NtOpenFile`.
            unsafe {
                let _ = NtClose(self.0);
            }
        }
    }
}

impl OwnedNtDirHandle {
    /// Returns the raw `HANDLE`.
    #[must_use]
    pub const fn raw(&self) -> HANDLE {
        self.0
    }

    /// Switches handle I/O priority (`IoPriorityHintLow` vs `IoPriorityHintNormal`).
    pub fn set_io_priority(&self, low_priority: bool) -> Result<(), VspError> {
        set_handle_io_priority(self.0, low_priority)
    }
}

/// Stack-allocated/zero-alloc view of one enumerated directory entry passed to the worker callback.
#[derive(Copy, Clone, Debug)]
pub struct DirEntryView<'a> {
    pub name_utf8: &'a [u8],
    pub logical_size: u64,
    pub allocated_size: u64,
    pub file_attributes: u32,
    pub reparse_tag: u32,
    pub file_id_64: u64,
    pub mtime_unix_sec: i64,
    pub is_dir: bool,
}

/// Result of enumerating one directory via `enumerate_directory`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EnumDirStatus {
    Completed,
    Paused,
}

/// Windows FILETIME (`100 ns` ticks since `1601-01-01`) to UTC Unix seconds (`1970-01-01`).
#[inline]
#[must_use]
pub const fn filetime_to_unix_sec(filetime_100ns: i64) -> i64 {
    const WINDOWS_TO_UNIX_EPOCH_SECS: i64 = 11_644_473_600;
    if filetime_100ns <= 0 {
        return 0;
    }
    let secs = filetime_100ns / 10_000_000;
    let unix = secs - WINDOWS_TO_UNIX_EPOCH_SECS;
    if unix < 0 { 0 } else { unix }
}

/// Converts a 128-bit `FILE_ID_128` into a 64-bit File ID.
///
/// On NTFS (`high_64 == 0`), uses the low 64-bit FRN directly. On ReFS (`high_64 != 0`),
/// hashes all 16 bytes with `xxh3_64`, setting bit 63 if the hash is 0 so valid IDs are
/// never confused with the `0` sentinel.
#[inline]
#[must_use]
pub fn file_id_128_to_u64(id128: &[u8; 16]) -> u64 {
    let low = u64::from_le_bytes([
        id128[0], id128[1], id128[2], id128[3], id128[4], id128[5], id128[6], id128[7],
    ]);
    let high = u64::from_le_bytes([
        id128[8], id128[9], id128[10], id128[11], id128[12], id128[13], id128[14], id128[15],
    ]);
    if high == 0 {
        low
    } else {
        let mut h = xxh3_64(id128);
        if h == 0 {
            h = 1u64 << 63;
        }
        h
    }
}

/// Converts UTF-16 code units directly into a stack UTF-8 buffer `[u8; 1024]` with zero heap
/// allocations.
#[inline]
pub fn utf16_to_utf8_stack(src: &[u16], dst: &mut [u8; 1024]) -> usize {
    let mut out_len = 0usize;
    // Fast ASCII loop for common filenames.
    let mut i = 0usize;
    while i < src.len() {
        let unit = src[i];
        if unit < 0x80 && out_len < dst.len() {
            dst[out_len] = unit as u8;
            out_len += 1;
            i += 1;
        } else {
            break;
        }
    }
    if i == src.len() {
        return out_len;
    }

    for decoded in char::decode_utf16(src[i..].iter().copied()) {
        let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
        let mut tmp = [0u8; 4];
        let encoded = ch.encode_utf8(&mut tmp).as_bytes();
        if out_len + encoded.len() > dst.len() {
            break;
        }
        dst[out_len..out_len + encoded.len()].copy_from_slice(encoded);
        out_len += encoded.len();
    }
    out_len
}

/// Formats an NT object path (`\??\...` or `\??\UNC\...`) from a Win32 root path and relative
/// UTF-8 path segments into a reusable `Vec<u16>` buffer (zero allocations after warm-up).
pub fn build_nt_path_utf16<'a, I>(
    root_utf8: &str,
    rel_segments_utf8: I,
    out_utf16: &mut Vec<u16>,
) -> Result<(), VspError>
where
    I: IntoIterator<Item = &'a [u8]>,
{
    out_utf16.clear();

    let trimmed = root_utf8.trim();
    if let Some(rest) = trimmed
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| trimmed.strip_prefix(r"\\?\unc\"))
    {
        out_utf16.extend(r"\??\UNC\".encode_utf16());
        out_utf16.extend(rest.encode_utf16());
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        out_utf16.extend(r"\??\".encode_utf16());
        out_utf16.extend(rest.encode_utf16());
    } else if let Some(rest) = trimmed.strip_prefix(r"\\") {
        out_utf16.extend(r"\??\UNC\".encode_utf16());
        out_utf16.extend(rest.encode_utf16());
    } else {
        out_utf16.extend(r"\??\".encode_utf16());
        out_utf16.extend(trimmed.encode_utf16());
    }

    let mut has_extra_segments = false;
    for seg_bytes in rel_segments_utf8 {
        if seg_bytes.is_empty() {
            continue;
        }
        has_extra_segments = true;
        if out_utf16.last().copied() != Some(b'\\' as u16) {
            out_utf16.push(b'\\' as u16);
        }
        let seg_str = core::str::from_utf8(seg_bytes)
            .map_err(|_| VspError::InvalidFormat("non-UTF8 path segment in StringPool"))?;
        out_utf16.extend(seg_str.encode_utf16());
    }

    // Drive roots like `\??\C:\` MUST keep a trailing backslash, while non-root subdirectories
    // strip any trailing backslash.
    let is_drive_root_without_slash =
        out_utf16.len() == 6 && out_utf16[5] == b':' as u16 && !has_extra_segments;
    if is_drive_root_without_slash {
        out_utf16.push(b'\\' as u16);
    } else {
        let is_drive_root_with_slash =
            out_utf16.len() == 7 && out_utf16[5] == b':' as u16 && out_utf16[6] == b'\\' as u16;
        if !is_drive_root_with_slash && out_utf16.last().copied() == Some(b'\\' as u16) {
            out_utf16.pop();
        }
    }

    if out_utf16.len() * 2 > u16::MAX as usize {
        return Err(VspError::CapacityExceeded(
            "NT directory path exceeds UNICODE_STRING u16::MAX byte limit",
        ));
    }

    Ok(())
}

/// Opens a directory handle via `NtOpenFile` with backup intent and reparse-point safety.
pub fn open_directory_nt(
    nt_path_utf16: &mut [u16],
    io_low_priority: bool,
) -> Result<OwnedNtDirHandle, NTSTATUS> {
    let byte_len = (nt_path_utf16.len() * 2) as u16;
    let unicode_name = UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: PWSTR(nt_path_utf16.as_mut_ptr()),
    };

    let obj_attr = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: HANDLE::default(),
        ObjectName: &raw const unicode_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: core::ptr::null(),
        SecurityQualityOfService: core::ptr::null(),
    };

    let mut handle = HANDLE::default();
    let mut io_status = IO_STATUS_BLOCK::default();
    let desired_access = FILE_LIST_DIRECTORY.0 | SYNCHRONIZE.0;
    let share_access = (FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0;
    let open_options = (FILE_DIRECTORY_FILE
        | FILE_SYNCHRONOUS_IO_NONALERT
        | FILE_OPEN_FOR_BACKUP_INTENT
        | FILE_OPEN_REPARSE_POINT)
        .0;

    // SAFETY: `obj_attr` points to `unicode_name` whose buffer `nt_path_utf16` stays alive across
    // the synchronous `NtOpenFile` call; `handle` and `io_status` are valid out-pointers.
    let status = unsafe {
        NtOpenFile(
            &mut handle,
            desired_access,
            &raw const obj_attr,
            &mut io_status,
            share_access,
            open_options,
        )
    };

    if status.is_err() {
        return Err(status);
    }

    let owned = OwnedNtDirHandle(handle);
    if io_low_priority {
        let _ = owned.set_io_priority(true);
    }
    Ok(owned)
}

#[inline]
fn is_dot_or_dotdot(name_utf16: &[u16]) -> bool {
    name_utf16 == [b'.' as u16] || name_utf16 == [b'.' as u16, b'.' as u16]
}

const SL_RESTART_SCAN: u32 = 0x0000_0001;

/// Enumerates all direct children of `dir_handle` using `NtQueryDirectoryFileEx`
/// (`FileIdExtdDirectoryInformation`, with fallback to `FileFullDirectoryInformation`).
///
/// Checks `should_pause` before each 64 KB buffer syscall (`< 5 ms` pause latency).
pub fn enumerate_directory<F>(
    dir_handle: &OwnedNtDirHandle,
    buf: &mut AlignedDirBuf,
    utf8_scratch: &mut [u8; 1024],
    should_pause: &AtomicBool,
    mut on_entry: F,
) -> Result<EnumDirStatus, NTSTATUS>
where
    F: FnMut(DirEntryView<'_>),
{
    let mut use_full_fallback = false;
    let mut restart_scan = false;

    loop {
        if should_pause.load(Ordering::Acquire) {
            return Ok(EnumDirStatus::Paused);
        }

        let mut io_status = IO_STATUS_BLOCK::default();
        let info_class = if use_full_fallback {
            FileFullDirectoryInformation
        } else {
            FileIdExtdDirectoryInformation
        };
        let query_flags = if restart_scan { SL_RESTART_SCAN } else { 0 };
        restart_scan = false;

        // SAFETY: `dir_handle.raw()` is a valid directory handle, `buf.0` is a 64-byte-aligned
        // 65,536-byte writable buffer, and `io_status` is a valid out-pointer.
        let status = unsafe {
            NtQueryDirectoryFileEx(
                dir_handle.raw(),
                None,
                None,
                None,
                &mut io_status,
                buf.0.as_mut_ptr().cast(),
                buf.0.len() as u32,
                info_class,
                query_flags,
                None,
            )
        };

        if status == STATUS_NO_MORE_FILES || status == STATUS_NO_SUCH_FILE {
            return Ok(EnumDirStatus::Completed);
        }

        if !use_full_fallback
            && (status == STATUS_INVALID_INFO_CLASS
                || status == STATUS_NOT_SUPPORTED
                || status == STATUS_INVALID_PARAMETER)
        {
            use_full_fallback = true;
            restart_scan = true;
            continue;
        }

        if status != STATUS_SUCCESS && status.is_err() {
            return Err(status);
        }

        let valid_bytes = io_status.Information.min(buf.0.len());
        if valid_bytes == 0 {
            return Ok(EnumDirStatus::Completed);
        }

        if use_full_fallback {
            parse_full_dir_buffer(&buf.0[..valid_bytes], utf8_scratch, &mut on_entry);
        } else {
            parse_id_extd_dir_buffer(&buf.0[..valid_bytes], utf8_scratch, &mut on_entry);
        }
    }
}

fn parse_id_extd_dir_buffer<F>(
    bytes: &[u8],
    utf8_scratch: &mut [u8; 1024],
    on_entry: &mut F,
) where
    F: FnMut(DirEntryView<'_>),
{
    let name_rel_offset = offset_of!(FILE_ID_EXTD_DIR_INFORMATION, FileName);
    let mut offset = 0usize;

    loop {
        if offset + name_rel_offset > bytes.len() {
            break;
        }
        // SAFETY: `offset + name_rel_offset <= bytes.len()` and `bytes.as_ptr().add(offset)`
        // lies inside the buffer; `read_unaligned` avoids alignment UB on variable `NextEntryOffset`.
        let info = unsafe {
            core::ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<FILE_ID_EXTD_DIR_INFORMATION>())
        };

        let name_bytes = info.FileNameLength as usize;
        let name_start = offset + name_rel_offset;
        if name_bytes >= 2 && name_start + name_bytes <= bytes.len() {
            let u16_len = name_bytes / 2;
            // Construct unaligned UTF-16 slice safely without UB.
            let mut stack_u16 = [0u16; 512];
            let clamped_u16_len = u16_len.min(stack_u16.len());
            for (idx, dst) in stack_u16.iter_mut().take(clamped_u16_len).enumerate() {
                let b_idx = name_start + idx * 2;
                *dst = u16::from_le_bytes([bytes[b_idx], bytes[b_idx + 1]]);
            }
            let name_u16 = &stack_u16[..clamped_u16_len];

            if !is_dot_or_dotdot(name_u16) {
                let utf8_len = utf16_to_utf8_stack(name_u16, utf8_scratch);
                let is_dir = (info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                let logical_size = u64::try_from(info.EndOfFile).unwrap_or(0);
                let allocated_size = u64::try_from(info.AllocationSize).unwrap_or(0);
                let file_id_64 = file_id_128_to_u64(&info.FileId.Identifier);
                let mtime_unix_sec = filetime_to_unix_sec(info.LastWriteTime);

                on_entry(DirEntryView {
                    name_utf8: &utf8_scratch[..utf8_len],
                    logical_size,
                    allocated_size,
                    file_attributes: info.FileAttributes,
                    reparse_tag: info.ReparsePointTag,
                    file_id_64,
                    mtime_unix_sec,
                    is_dir,
                });
            }
        }

        if info.NextEntryOffset == 0 {
            break;
        }
        let next = offset.saturating_add(info.NextEntryOffset as usize);
        if next <= offset || next >= bytes.len() {
            break;
        }
        offset = next;
    }
}

fn parse_full_dir_buffer<F>(bytes: &[u8], utf8_scratch: &mut [u8; 1024], on_entry: &mut F)
where
    F: FnMut(DirEntryView<'_>),
{
    let name_rel_offset = offset_of!(FILE_FULL_DIR_INFORMATION, FileName);
    let mut offset = 0usize;

    loop {
        if offset + name_rel_offset > bytes.len() {
            break;
        }
        // SAFETY: `offset + name_rel_offset <= bytes.len()`.
        let info = unsafe {
            core::ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<FILE_FULL_DIR_INFORMATION>())
        };

        let name_bytes = info.FileNameLength as usize;
        let name_start = offset + name_rel_offset;
        if name_bytes >= 2 && name_start + name_bytes <= bytes.len() {
            let u16_len = name_bytes / 2;
            let mut stack_u16 = [0u16; 512];
            let clamped_u16_len = u16_len.min(stack_u16.len());
            for (idx, dst) in stack_u16.iter_mut().take(clamped_u16_len).enumerate() {
                let b_idx = name_start + idx * 2;
                *dst = u16::from_le_bytes([bytes[b_idx], bytes[b_idx + 1]]);
            }
            let name_u16 = &stack_u16[..clamped_u16_len];

            if !is_dot_or_dotdot(name_u16) {
                let utf8_len = utf16_to_utf8_stack(name_u16, utf8_scratch);
                let is_dir = (info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                let logical_size = u64::try_from(info.EndOfFile).unwrap_or(0);
                let allocated_size = u64::try_from(info.AllocationSize).unwrap_or(0);
                // In `FILE_FULL_DIR_INFORMATION`, `EaSize` contains the reparse tag when
                // `FILE_ATTRIBUTE_REPARSE_POINT` is set.
                let reparse_tag = if (info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                    info.EaSize
                } else {
                    0
                };
                let mtime_unix_sec = filetime_to_unix_sec(info.LastWriteTime);

                on_entry(DirEntryView {
                    name_utf8: &utf8_scratch[..utf8_len],
                    logical_size,
                    allocated_size,
                    file_attributes: info.FileAttributes,
                    reparse_tag,
                    file_id_64: 0,
                    mtime_unix_sec,
                    is_dir,
                });
            }
        }

        if info.NextEntryOffset == 0 {
            break;
        }
        let next = offset.saturating_add(info.NextEntryOffset as usize);
        if next <= offset || next >= bytes.len() {
            break;
        }
        offset = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nt_path_formatting() {
        let mut buf = Vec::new();
        build_nt_path_utf16(r"C:\", [b"Users".as_slice(), b"Test".as_slice()], &mut buf).unwrap();
        assert_eq!(String::from_utf16_lossy(&buf), r"\??\C:\Users\Test");

        build_nt_path_utf16(r"C:\", core::iter::empty::<&[u8]>(), &mut buf).unwrap();
        assert_eq!(String::from_utf16_lossy(&buf), r"\??\C:\");

        build_nt_path_utf16(r"\\?\D:\Data", [b"sub".as_slice()], &mut buf).unwrap();
        assert_eq!(String::from_utf16_lossy(&buf), r"\??\D:\Data\sub");

        build_nt_path_utf16(r"\\server\share", [b"folder".as_slice()], &mut buf).unwrap();
        assert_eq!(String::from_utf16_lossy(&buf), r"\??\UNC\server\share\folder");
    }

    #[test]
    fn utf16_stack_conversion() {
        let mut dst = [0u8; 1024];
        let src: Vec<u16> = "hello_世界.txt".encode_utf16().collect();
        let len = utf16_to_utf8_stack(&src, &mut dst);
        assert_eq!(core::str::from_utf8(&dst[..len]).unwrap(), "hello_世界.txt");
    }
}
