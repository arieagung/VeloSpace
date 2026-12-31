//! Cloud Files placeholder hydration detection, reparse-point / junction cycle breaking,
//! and Windows system-protected path classification.

use std::collections::HashSet;

use parking_lot::Mutex;
use windows::Win32::Storage::CloudFilters::{
    CF_PLACEHOLDER_STATE_PARTIAL, CfGetPlaceholderStateFromAttributeTag,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
};

/// NTFS/ReFS mount point / directory junction reparse tag (`IO_REPARSE_TAG_MOUNT_POINT`).
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// Symbolic link reparse tag (`IO_REPARSE_TAG_SYMLINK`).
pub const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// Windows Overlay Filter (CompactOS) reparse tag (`IO_REPARSE_TAG_WOF`).
pub const IO_REPARSE_TAG_WOF: u32 = 0x8000_0017;

use crate::{ChunkedNodeArena, NODE_FLAG_IS_DIR};

/// Returns `true` if a file/directory entry is an unhydrated or partial Windows Cloud Files
/// placeholder (`CF_PLACEHOLDER_STATE_PARTIAL` or `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`).
///
/// When `true`, callers MUST set `NODE_FLAG_IS_CLOUD_ONLINE` and record `allocated_size = 0`
/// (or local hydrated allocation if `0`).
#[inline]
#[must_use]
pub fn is_cloud_unhydrated(file_attributes: u32, reparse_tag: u32) -> bool {
    if (file_attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0) != 0 {
        return true;
    }
    if (file_attributes & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
        return false;
    }
    // SAFETY: `CfGetPlaceholderStateFromAttributeTag` is a pure attribute/tag classifier in
    // `cldapi.dll` that takes two `u32` values without dereferencing pointers.
    let state = unsafe { CfGetPlaceholderStateFromAttributeTag(file_attributes, reparse_tag) };
    (state & CF_PLACEHOLDER_STATE_PARTIAL) == CF_PLACEHOLDER_STATE_PARTIAL
}

/// Returns `true` if the entry is a directory junction (`IO_REPARSE_TAG_MOUNT_POINT`) or
/// symbolic link (`IO_REPARSE_TAG_SYMLINK`) that MUST NOT be traversed.
///
/// `IO_REPARSE_TAG_WOF` (`0x80000017`, CompactOS compressed files) and non-link cloud
/// placeholders return `false`.
#[inline]
#[must_use]
pub const fn is_blocking_reparse_point(file_attributes: u32, reparse_tag: u32) -> bool {
    if (file_attributes & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
        return false;
    }
    if reparse_tag == IO_REPARSE_TAG_WOF {
        return false;
    }
    reparse_tag == IO_REPARSE_TAG_MOUNT_POINT || reparse_tag == IO_REPARSE_TAG_SYMLINK
}

/// Returns `true` if an entry with `name_utf8` under `parent_full_path_utf8` should be tagged
/// with `NODE_FLAG_IS_SYSTEM_PROTECTED` (zero heap allocations).
#[must_use]
pub fn is_system_protected_path_or_attr(
    parent_full_path_utf8: &[u8],
    name_utf8: &[u8],
    file_attributes: u32,
    is_os_volume: bool,
) -> bool {
    // Strip trailing backslashes on parent path for uniform matching.
    let mut parent = parent_full_path_utf8;
    while parent.last() == Some(&b'\\') {
        parent = &parent[..parent.len() - 1];
    }

    // Detect if `parent` is a drive root like `C:` or `\\?\C:` (length 2 ending in `:`, or `\\?\X:`).
    let parent_is_drive_root = (parent.len() == 2 && parent[1] == b':')
        || (parent.len() == 6 && parent.starts_with(br"\\?\") && parent[5] == b':');

    // Volume-root protected folders & page/hiber/swap files.
    if name_utf8.eq_ignore_ascii_case(b"System Volume Information")
        || name_utf8.eq_ignore_ascii_case(b"$Recycle.Bin")
        || name_utf8.eq_ignore_ascii_case(b"Config.Msi")
    {
        return true;
    }

    if parent_is_drive_root {
        if name_utf8.eq_ignore_ascii_case(b"Windows")
            || name_utf8.eq_ignore_ascii_case(b"pagefile.sys")
            || name_utf8.eq_ignore_ascii_case(b"hiberfil.sys")
            || name_utf8.eq_ignore_ascii_case(b"swapfile.sys")
        {
            return true;
        }
        if is_os_volume && (file_attributes & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
            return true;
        }
    }

    // `Program Files\WindowsApps` (or `...\Program Files\WindowsApps`).
    if name_utf8.eq_ignore_ascii_case(b"WindowsApps") && ends_with_path_segment_ignore_case(parent, b"Program Files") {
        return true;
    }

    // Any descendant inside `<drive>:\Windows`, `<drive>:\System Volume Information`, or
    // `<drive>:\Program Files\WindowsApps` also inherits system-protected classification when
    // scanning a subfolder directly.
    if path_starts_with_drive_subpath(parent, b"Windows")
        || path_starts_with_drive_subpath(parent, b"System Volume Information")
        || path_starts_with_drive_subpath(parent, br"Program Files\WindowsApps")
    {
        return true;
    }

    false
}

fn ends_with_path_segment_ignore_case(path: &[u8], segment: &[u8]) -> bool {
    if path.len() < segment.len() {
        return false;
    }
    let tail = &path[path.len() - segment.len()..];
    if !tail.eq_ignore_ascii_case(segment) {
        return false;
    }
    path.len() == segment.len() || path[path.len() - segment.len() - 1] == b'\\'
}

fn path_starts_with_drive_subpath(path: &[u8], subpath: &[u8]) -> bool {
    // Support both `C:\<subpath>...` and `\\?\C:\<subpath>...`.
    let after_drive = if path.len() >= 3 && path[1] == b':' && path[2] == b'\\' {
        &path[3..]
    } else if path.len() >= 7 && path.starts_with(br"\\?\") && path[5] == b':' && path[6] == b'\\' {
        &path[7..]
    } else {
        return false;
    };

    if after_drive.len() < subpath.len() {
        return false;
    }
    if !after_drive[..subpath.len()].eq_ignore_ascii_case(subpath) {
        return false;
    }
    after_drive.len() == subpath.len() || after_drive[subpath.len()] == b'\\'
}

/// Sharded concurrent visited-directory tracker `(volume_serial, file_id_64)` for deterministic
/// reparse/junction cycle breaking.
pub struct VisitedDirSet {
    shards: Vec<Mutex<HashSet<(u64, u64)>>>,
}

impl Default for VisitedDirSet {
    fn default() -> Self {
        Self::new()
    }
}

impl VisitedDirSet {
    const SHARD_COUNT: usize = 64;

    /// Creates a new 64-shard `VisitedDirSet`.
    #[must_use]
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(Self::SHARD_COUNT);
        for _ in 0..Self::SHARD_COUNT {
            shards.push(Mutex::new(HashSet::new()));
        }
        Self { shards }
    }

    #[inline]
    fn shard_idx(volume_serial: u64, file_id_64: u64) -> usize {
        let mixed = volume_serial
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(file_id_64.wrapping_mul(0xBF58_476D_1CE4_E5B9));
        ((mixed >> 32) as usize ^ (mixed as usize)) & (Self::SHARD_COUNT - 1)
    }

    /// Attempts to claim `(volume_serial, file_id_64)`.
    ///
    /// Returns `true` if newly visited (or if `file_id_64 == 0`, which indicates a filesystem
    /// without persistent File IDs), or `false` if this directory was already visited (cycle).
    #[must_use]
    pub fn try_visit(&self, volume_serial: u64, file_id_64: u64) -> bool {
        if file_id_64 == 0 {
            return true;
        }
        let shard = &self.shards[Self::shard_idx(volume_serial, file_id_64)];
        shard.lock().insert((volume_serial, file_id_64))
    }

    /// Returns `true` if `(volume_serial, file_id_64)` has already been recorded.
    #[must_use]
    pub fn contains(&self, volume_serial: u64, file_id_64: u64) -> bool {
        if file_id_64 == 0 {
            return false;
        }
        let shard = &self.shards[Self::shard_idx(volume_serial, file_id_64)];
        shard.lock().contains(&(volume_serial, file_id_64))
    }

    /// Clears all entries.
    pub fn clear(&self) {
        for shard in &self.shards {
            shard.lock().clear();
        }
    }

    /// Reconstructs visited directory IDs from `NodeArena[0..node_count]` during cold `.vsp` resume.
    pub fn reconstruct_from_arena(&self, arena: &ChunkedNodeArena, volume_serial: u64) {
        let count = arena.node_count();
        for idx in 0..count {
            if let Some(node) = arena.get(idx)
                && (node.flags & NODE_FLAG_IS_DIR) != 0
                && node.file_id_64 != 0
            {
                let _ = self.try_visit(volume_serial, node.file_id_64);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reparse_and_wof_classification() {
        let reparse_attr = FILE_ATTRIBUTE_REPARSE_POINT.0;
        assert!(is_blocking_reparse_point(reparse_attr, IO_REPARSE_TAG_MOUNT_POINT));
        assert!(is_blocking_reparse_point(reparse_attr, IO_REPARSE_TAG_SYMLINK));
        assert!(!is_blocking_reparse_point(reparse_attr, IO_REPARSE_TAG_WOF));
        assert!(!is_blocking_reparse_point(0, IO_REPARSE_TAG_MOUNT_POINT));
    }

    #[test]
    fn system_protected_detection() {
        assert!(is_system_protected_path_or_attr(
            br"C:\",
            b"System Volume Information",
            0,
            true
        ));
        assert!(is_system_protected_path_or_attr(
            br"C:\",
            b"Windows",
            0,
            true
        ));
        assert!(is_system_protected_path_or_attr(
            br"C:\Program Files",
            b"WindowsApps",
            0,
            true
        ));
        assert!(is_system_protected_path_or_attr(
            br"C:\",
            b"pagefile.sys",
            FILE_ATTRIBUTE_SYSTEM.0,
            true
        ));
        assert!(!is_system_protected_path_or_attr(
            br"D:\Projects",
            b"Windows",
            0,
            false
        ));
    }
}
