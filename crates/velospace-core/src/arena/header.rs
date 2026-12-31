//! Double-buffered 4096-byte `.vsp` header with `XXH3-64` integrity verification.

use bytemuck::{Pod, Zeroable};
use xxhash_rust::xxh3::xxh3_64;

use crate::{
    ACTIVE_ENGINE_DIR_TRAVERSAL, SESSION_STATE_IDLE, VSP_FORMAT_VERSION, VSP_HEADER_SIZE,
    VSP_MAGIC, VspError, current_arch_tag,
};

/// Byte offset of `header_xxh3_checksum` within `VspHeader`.
pub const VSP_HEADER_CHECKSUM_OFFSET: usize = 504;

/// Crash-safe 4096-byte page-aligned `.vsp` header (Header Slot A at `0x0000`, Slot B at `0x1000`).
#[repr(C, align(4096))]
#[derive(Copy, Clone, Debug)]
pub struct VspHeader {
    /// Must equal `b"VELOSPC1"`.
    pub magic: [u8; 8],
    /// Must equal `1`.
    pub format_version: u32,
    /// `1 = x86_64`, `2 = aarch64`.
    pub arch_tag: u32,
    /// Monotonic commit counter (`1, 2, 3...`).
    pub commit_seq: u64,
    /// `1 = Scanning`, `2 = PausedClean`, `3 = Completed`.
    pub session_state: u32,
    /// `1 = EngineA_RawMft`, `2 = EngineB_DirTraversal`.
    pub active_engine: u32,
    /// Volume serial number from `GetVolumeInformationByHandleW`.
    pub volume_serial_number: u64,
    /// Total volume capacity in bytes.
    pub volume_total_bytes: u64,
    /// Free volume bytes at scan start.
    pub volume_free_bytes: u64,
    /// Cluster size in bytes (e.g. `4096`).
    pub cluster_size_bytes: u32,
    /// NTFS MFT record size in bytes (typically `1024`, or `0` for non-NTFS).
    pub mft_record_size_bytes: u32,
    /// `UsnJournalID` for resume delta validation.
    pub usn_journal_id: u64,
    /// USN cursor at checkpoint.
    pub last_recorded_usn: i64,
    /// Next uncommitted MFT FRN for Engine A.
    pub mft_resume_record_cursor: u64,
    /// Allocated `FileNode` count.
    pub node_count: u32,
    /// Root node index (`0`, sentinel `u32::MAX`).
    pub root_node_idx: u32,
    /// Read index into `PendingWorkQueue`.
    pub queue_head: u32,
    /// Write index into `PendingWorkQueue`.
    pub queue_tail: u32,
    /// Next byte cursor in `StringPool`.
    pub string_bytes_used: u64,
    /// Sum of allocated bytes excluded.
    pub excluded_total_bytes: u64,
    /// Active exclusion rules in `ExclusionBlob`.
    pub excluded_rule_count: u32,
    /// Bit 0: `AdminPrivilegesUsed`, Bit 1: `NeedsParentLinkPass`, Bit 2: `QueueRebuildFromArena`.
    pub flags: u32,
    /// UTC Unix epoch milliseconds.
    pub last_saved_unix_ms: i64,
    /// Null-terminated UTF-16 scan target (full UTF-8 path also stored in Directory Table).
    pub root_path_utf16: [u16; 182],
    /// Zeroed alignment padding `[500..504]`.
    pub reserved: [u8; 4],
    /// `xxhash_rust::xxh3::xxh3_64(&bytes[0..504])`.
    pub header_xxh3_checksum: u64,
    /// Zeroed page padding `[512..4096]`.
    pub page_padding: [u8; 3584],
}

const _: () = assert!(core::mem::size_of::<VspHeader>() == VSP_HEADER_SIZE);
const _: () = assert!(core::mem::align_of::<VspHeader>() == VSP_HEADER_SIZE);
const _: () = assert!(core::mem::offset_of!(VspHeader, root_path_utf16) == 136);
const _: () = assert!(core::mem::offset_of!(VspHeader, reserved) == 500);
const _: () = assert!(
    core::mem::offset_of!(VspHeader, header_xxh3_checksum) == VSP_HEADER_CHECKSUM_OFFSET
);
const _: () = assert!(core::mem::offset_of!(VspHeader, page_padding) == 512);

// SAFETY: `VspHeader` is `#[repr(C, align(4096))]` with every field strictly aligned and zero
// implicit padding bytes (verified by compile-time layout assertions above); all bit patterns
// are valid for its integer/byte-array fields.
unsafe impl Zeroable for VspHeader {}
// SAFETY: See `Zeroable` invariant above; `VspHeader` contains no pointers, references, or padding.
unsafe impl Pod for VspHeader {}

impl Default for VspHeader {
    fn default() -> Self {
        Self::new("", 0)
    }
}

impl VspHeader {
    /// Creates a baseline header initialized with magic, format version, current architecture tag,
    /// and the given scan target path and volume serial number.
    #[must_use]
    pub fn new(root_path: &str, volume_serial_number: u64) -> Self {
        let mut hdr = Self::zeroed();
        hdr.magic = VSP_MAGIC;
        hdr.format_version = VSP_FORMAT_VERSION;
        hdr.arch_tag = current_arch_tag();
        hdr.commit_seq = 1;
        hdr.session_state = SESSION_STATE_IDLE;
        hdr.active_engine = ACTIVE_ENGINE_DIR_TRAVERSAL;
        hdr.volume_serial_number = volume_serial_number;
        hdr.root_node_idx = u32::MAX;
        hdr.set_root_path_utf16(root_path);
        hdr.update_checksum();
        hdr
    }

    /// Encodes up to 181 UTF-16 code units of `path` into `root_path_utf16` with NUL termination.
    pub fn set_root_path_utf16(&mut self, path: &str) {
        self.root_path_utf16.fill(0);
        for (dst, unit) in self
            .root_path_utf16
            .iter_mut()
            .take(181)
            .zip(path.encode_utf16())
        {
            *dst = unit;
        }
    }

    /// Decodes the NUL-terminated UTF-16 prefix stored in `root_path_utf16`.
    #[must_use]
    pub fn root_path_utf16_string(&self) -> String {
        let len = self
            .root_path_utf16
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(self.root_path_utf16.len());
        String::from_utf16_lossy(&self.root_path_utf16[..len])
    }

    /// Computes `XXH3-64` over bytes `[0..504]` of this header.
    #[must_use]
    pub fn compute_checksum(&self) -> u64 {
        let bytes = bytemuck::bytes_of(self);
        xxh3_64(&bytes[..VSP_HEADER_CHECKSUM_OFFSET])
    }

    /// Updates `reserved`/`page_padding` invariants and recomputes `header_xxh3_checksum`.
    pub fn update_checksum(&mut self) {
        self.reserved = [0u8; 4];
        self.header_xxh3_checksum = self.compute_checksum();
    }

    /// Validates magic, format version, non-zero `commit_seq`, and `XXH3-64` checksum.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.magic == VSP_MAGIC
            && self.format_version == VSP_FORMAT_VERSION
            && self.commit_seq > 0
            && self.compute_checksum() == self.header_xxh3_checksum
    }
}

/// Validates Slot A and Slot B headers and selects the valid slot with the highest `commit_seq`.
///
/// Returns `(header, slot_index)` where `slot_index` is `0` for Slot A or `1` for Slot B.
pub fn select_latest_valid_header(
    slot_a: &VspHeader,
    slot_b: &VspHeader,
) -> Result<(VspHeader, usize), VspError> {
    match (slot_a.is_valid(), slot_b.is_valid()) {
        (true, true) => {
            if slot_a.commit_seq >= slot_b.commit_seq {
                Ok((*slot_a, 0))
            } else {
                Ok((*slot_b, 1))
            }
        }
        (true, false) => Ok((*slot_a, 0)),
        (false, true) => Ok((*slot_b, 1)),
        (false, false) => Err(VspError::CorruptHeader(
            "both Header Slot A and Header Slot B failed magic/version/XXH3-64 validation",
        )),
    }
}

/// Chooses the target slot (`0` = A, `1` = B) and `next_commit_seq` for the next double-buffered commit.
///
/// Always prefers overwriting an invalid slot first; if both are valid, overwrites the slot with
/// the smaller `commit_seq` and advances `commit_seq` to `latest_valid_commit_seq + 1`.
#[must_use]
pub fn select_commit_target_slot(slot_a: &VspHeader, slot_b: &VspHeader) -> (usize, u64) {
    match (slot_a.is_valid(), slot_b.is_valid()) {
        (true, true) => {
            if slot_a.commit_seq <= slot_b.commit_seq {
                (0, slot_b.commit_seq.saturating_add(1))
            } else {
                (1, slot_a.commit_seq.saturating_add(1))
            }
        }
        (false, true) => (0, slot_b.commit_seq.saturating_add(1)),
        (true, false) => (1, slot_a.commit_seq.saturating_add(1)),
        (false, false) => (0, 1),
    }
}
