//! VeloSpace Core Engine (`velospace-core`)
//!
//! Milestone 1 provides the zero-copy `.vsp` memory-mapped session persistence
//! layer: double-buffered 4 KB `VspHeader` with `XXH3-64` integrity verification,
//! 64-byte cache-aligned `FileNode` in an address-stable `ChunkedNodeArena`,
//! 64 MB chunked `StringPool` with zero cross-chunk splits, `PendingWorkQueue`,
//! and strict User-SID + `NT AUTHORITY\SYSTEM` DACL enforcement.

pub mod arena;
pub mod engine_dir;
pub mod engine_mft;
pub mod exclusion;
pub mod ext_stats;
pub mod flat_projection;
pub mod privileges;
pub mod session;
pub mod usn_sync;

use core::fmt;

/// Magic bytes identifying a valid VeloSpace `.vsp` session file.
pub const VSP_MAGIC: [u8; 8] = *b"VELOSPC1";

/// Current binary format version for `.vsp` files.
pub const VSP_FORMAT_VERSION: u32 = 1;

/// Architecture tag for `x86_64`.
pub const VSP_ARCH_X64: u32 = 1;
/// Architecture tag for `aarch64`.
pub const VSP_ARCH_ARM64: u32 = 2;

/// Returns the architecture tag for the current compilation target.
#[must_use]
pub const fn current_arch_tag() -> u32 {
    #[cfg(target_arch = "aarch64")]
    {
        VSP_ARCH_ARM64
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        VSP_ARCH_X64
    }
}

// Session states stored in `VspHeader::session_state`.
pub const SESSION_STATE_IDLE: u32 = 0;
pub const SESSION_STATE_SCANNING: u32 = 1;
pub const SESSION_STATE_PAUSED_CLEAN: u32 = 2;
pub const SESSION_STATE_COMPLETED: u32 = 3;
pub const SESSION_STATE_ERROR: u32 = 4;

// Active engine identifiers stored in `VspHeader::active_engine`.
pub const ACTIVE_ENGINE_RAW_MFT: u32 = 1;
pub const ACTIVE_ENGINE_DIR_TRAVERSAL: u32 = 2;

// Header flags stored in `VspHeader::flags`.
pub const VSP_FLAG_ADMIN_PRIVILEGES_USED: u32 = 1 << 0;
pub const VSP_FLAG_NEEDS_PARENT_LINK_PASS: u32 = 1 << 1;
pub const VSP_FLAG_QUEUE_REBUILD_FROM_ARENA: u32 = 1 << 2;

// Exact `.vsp` file segment offsets and sizes.
pub const VSP_HEADER_SIZE: usize = 4096;
pub const HEADER_SLOT_A_OFFSET: u64 = 0x0000_0000;
pub const HEADER_SLOT_B_OFFSET: u64 = 0x0000_1000;
pub const DIR_TABLE_OFFSET: u64 = 0x0000_2000;
pub const DIR_TABLE_SIZE: usize = 256 * 1024; // 0x0004_0000
pub const WORK_QUEUE_OFFSET: u64 = 0x0004_2000;
pub const WORK_QUEUE_SIZE: usize = 16 * 1024 * 1024; // 0x0100_0000
pub const WORK_QUEUE_CAPACITY: usize = WORK_QUEUE_SIZE / core::mem::size_of::<u32>(); // 4_194_304
pub const DATA_CHUNKS_START_OFFSET: u64 = 0x0104_2000;
pub const BASE_MAPPED_REGION_SIZE: usize = DATA_CHUNKS_START_OFFSET as usize;

// Chunk sizing & addressing constants.
pub const NODE_CHUNK_CAPACITY: usize = 1_048_576; // 2^20 nodes per 64 MB chunk
pub const NODE_CHUNK_BYTES: usize = 64 * 1024 * 1024; // 67_108_864
pub const STRING_CHUNK_BYTES: usize = 64 * 1024 * 1024; // 67_108_864
pub const MAX_CHUNK_TABLE_ENTRIES: usize = 256;
pub const MAX_NODE_CHUNKS: usize = 256;
pub const MAX_STRING_CHUNKS: usize = 64; // 64 * 64 MB = 4 GB addressable by u32 `name_offset`

// Exclusion rule kinds persisted in `ExclusionBlob`.
pub const EXCLUSION_KIND_EXACT_NODE: u32 = 1;
pub const EXCLUSION_KIND_FOLDER_NAME: u32 = 2;
pub const EXCLUSION_KIND_PATH_PREFIX: u32 = 3;
pub const EXCLUSION_KIND_GLOB: u32 = 4;

// Warning codes surfaced via FFI (`vs_get_last_warning_code`).
pub const VS_WARN_OK: i32 = 0;
pub const VS_WARN_USN_WRAPPED: i32 = 1;
pub const VS_WARN_ENGINE_A_FALLBACK: i32 = 2;
pub const VS_WARN_VOLUME_OFFLINE: i32 = 3;

/// Non-fatal informational or recovery warning codes surfaced to the UI.
#[repr(i32)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WarningCode {
    Ok = VS_WARN_OK,
    UsnWrapped = VS_WARN_USN_WRAPPED,
    EngineAFallback = VS_WARN_ENGINE_A_FALLBACK,
    VolumeOffline = VS_WARN_VOLUME_OFFLINE,
}

impl WarningCode {
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Unified error type for `velospace-core`.
#[derive(Debug)]
pub enum VspError {
    Io(std::io::Error),
    Win32 { context: &'static str, code: u32 },
    Security { context: &'static str, code: u32 },
    CorruptHeader(&'static str),
    CorruptExclusionBlob(&'static str),
    InvalidFormat(&'static str),
    InvalidArgument(&'static str),
    CapacityExceeded(&'static str),
    FileTooSmall { actual: u64, expected: u64 },
}

impl fmt::Display for VspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Win32 { context, code } => {
                write!(f, "Win32 error in {context}: error code {code} (0x{code:08X})")
            }
            Self::Security { context, code } => {
                write!(f, "Security/ACL error in {context}: error code {code} (0x{code:08X})")
            }
            Self::CorruptHeader(msg) => write!(f, "Corrupt .vsp header: {msg}"),
            Self::CorruptExclusionBlob(msg) => write!(f, "Corrupt exclusion blob: {msg}"),
            Self::InvalidFormat(msg) => write!(f, "Invalid .vsp format: {msg}"),
            Self::InvalidArgument(msg) => write!(f, "Invalid argument: {msg}"),
            Self::CapacityExceeded(msg) => write!(f, "Capacity exceeded: {msg}"),
            Self::FileTooSmall { actual, expected } => {
                write!(f, ".vsp file too small: actual {actual} bytes, expected >= {expected}")
            }
        }
    }
}

impl std::error::Error for VspError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for VspError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

pub use arena::{
    ChunkedNodeArena, DirectoryTableMeta, ExclusionRecord, ExclusionRecordHeader, FileNode,
    NODE_FLAG_ANCESTOR_EXCLUDED, NODE_FLAG_DIR_SCANNED, NODE_FLAG_IS_CLOUD_ONLINE,
    NODE_FLAG_IS_DIR, NODE_FLAG_IS_EXCLUDED, NODE_FLAG_IS_HARDLINK_EXTRA,
    NODE_FLAG_IS_REPARSE_POINT, NODE_FLAG_IS_SYSTEM_PROTECTED, NODE_FLAG_PLACEHOLDER, NO_NODE,
    PendingWorkQueue, StringPool, VspHeader, VspSessionFile,
};
pub use flat_projection::{ROW_FLAG_SCAN_DONE, ROW_FLAG_SCAN_QUEUED, ROW_FLAG_SCAN_RUNNING};
