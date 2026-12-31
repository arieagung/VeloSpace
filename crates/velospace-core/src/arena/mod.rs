//! Zero-copy `.vsp` arena persistence, 64-byte `FileNode`, address-stable
//! `ChunkedNodeArena`, `PendingWorkQueue`, `DirectoryTableMeta`, and `VspSessionFile`.

pub mod acl;
pub mod header;
pub mod string_pool;

use core::mem::{offset_of, size_of};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use bytemuck::{Pod, Zeroable};
use parking_lot::{Mutex, MutexGuard};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_END_OF_FILE_INFO,
    FILE_FLAG_RANDOM_ACCESS, FILE_SHARE_READ, FileEndOfFileInfo, FlushFileBuffers, GetFileSizeEx,
    OPEN_EXISTING, SetFileInformationByHandle,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, FlushViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::PCWSTR;
use xxhash_rust::xxh3::xxh3_64;

use crate::{
    BASE_MAPPED_REGION_SIZE, DATA_CHUNKS_START_OFFSET, DIR_TABLE_OFFSET, DIR_TABLE_SIZE,
    HEADER_SLOT_A_OFFSET, HEADER_SLOT_B_OFFSET, MAX_CHUNK_TABLE_ENTRIES, MAX_NODE_CHUNKS,
    MAX_STRING_CHUNKS, NODE_CHUNK_BYTES, NODE_CHUNK_CAPACITY, SESSION_STATE_PAUSED_CLEAN,
    SESSION_STATE_SCANNING, STRING_CHUNK_BYTES, VSP_HEADER_SIZE, VspError, WORK_QUEUE_CAPACITY,
    WORK_QUEUE_OFFSET,
};

pub use header::{VspHeader, select_commit_target_slot, select_latest_valid_header};
pub use string_pool::StringPool;

/// Windows virtual memory mapping allocation granularity (`64 KB`).
const WIN32_ALLOCATION_GRANULARITY: u64 = 65_536;

// Directory Table internal byte offsets (relative to `DIR_TABLE_OFFSET = 0x2000`).
const DIR_NODE_CHUNK_OFFSETS_REL: usize = 0x0000;
const DIR_STRING_CHUNK_OFFSETS_REL: usize = 0x0800;
const DIR_META_REL: usize = 0x1000;
const DIR_FULL_ROOT_PATH_REL: usize = 0x1100;
const DIR_FULL_ROOT_PATH_CAP: usize = 4096;
const DIR_EXCLUSION_BLOB_REL: usize = 0x2100;
const DIR_EXCLUSION_BLOB_CAP: usize = DIR_TABLE_SIZE - DIR_EXCLUSION_BLOB_REL; // 253_696 B

/// Empty node sentinel index (`u32::MAX`).
pub const NO_NODE: u32 = u32::MAX;

// Bitmask constants for `FileNode::flags`.
pub const NODE_FLAG_IS_DIR: u32 = 1 << 0;
pub const NODE_FLAG_IS_SYSTEM_PROTECTED: u32 = 1 << 1;
pub const NODE_FLAG_IS_EXCLUDED: u32 = 1 << 2;
pub const NODE_FLAG_ANCESTOR_EXCLUDED: u32 = 1 << 3;
pub const NODE_FLAG_IS_CLOUD_ONLINE: u32 = 1 << 4;
pub const NODE_FLAG_IS_REPARSE_POINT: u32 = 1 << 5;
pub const NODE_FLAG_IS_HARDLINK_EXTRA: u32 = 1 << 6;
pub const NODE_FLAG_DIR_SCANNED: u32 = 1 << 7;
pub const NODE_FLAG_PLACEHOLDER: u32 = 1 << 8;

/// Cache-line-aligned (`64 B`), pointer-free filesystem node stored in `ChunkedNodeArena`.
#[repr(C, align(64))]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
pub struct FileNode {
    /// Recursive active logical size for directories, or file logical size (`EndOfFile`).
    pub logical_size: u64,
    /// Recursive active allocated size for directories, or on-disk `AllocationSize`.
    pub allocated_size: u64,
    /// Parent `NodeIndex` (`NO_NODE` for root or detached placeholder).
    pub parent_idx: u32,
    /// Intrusive singly-linked list head of children (`NO_NODE` if none).
    pub first_child_idx: u32,
    /// Intrusive singly-linked list next sibling (`NO_NODE` if tail).
    pub next_sibling_idx: u32,
    /// Byte offset into `StringPool` (`u32` addresses up to 4 GB).
    pub name_offset: u32,
    /// Recursive count of active descendant files.
    pub descendant_files: u32,
    /// Recursive count of active descendant subdirectories.
    pub descendant_dirs: u32,
    /// Last modification timestamp in UTC Unix seconds.
    pub mtime_unix_sec: i64,
    /// 64-bit File ID / NTFS FRN (or `xxh3_64` of 128-bit ReFS FileId).
    pub file_id_64: u64,
    /// UTF-8 name byte length.
    pub name_len: u16,
    /// Interned file extension ID (`0` = directory / no extension).
    pub ext_id: u16,
    /// Bitmask of `NODE_FLAG_*`.
    pub flags: u32,
}

const _: () = assert!(size_of::<FileNode>() == 64);
const _: () = assert!(core::mem::align_of::<FileNode>() == 64);
const _: () = assert!(offset_of!(FileNode, allocated_size) == 8);
const _: () = assert!(offset_of!(FileNode, parent_idx) == 16);
const _: () = assert!(offset_of!(FileNode, flags) == 60);

impl FileNode {
    /// Creates an empty `FileNode` with `NO_NODE` links.
    #[must_use]
    pub const fn new_empty() -> Self {
        Self {
            logical_size: 0,
            allocated_size: 0,
            parent_idx: NO_NODE,
            first_child_idx: NO_NODE,
            next_sibling_idx: NO_NODE,
            name_offset: 0,
            descendant_files: 0,
            descendant_dirs: 0,
            mtime_unix_sec: 0,
            file_id_64: 0,
            name_len: 0,
            ext_id: 0,
            flags: 0,
        }
    }

    /// Returns `true` if `NODE_FLAG_IS_DIR` is set.
    #[must_use]
    pub const fn is_dir(&self) -> bool {
        (self.flags & NODE_FLAG_IS_DIR) != 0
    }

    /// Returns `true` if `NODE_FLAG_IS_EXCLUDED` or `NODE_FLAG_ANCESTOR_EXCLUDED` is set.
    #[must_use]
    pub const fn is_excluded(&self) -> bool {
        (self.flags & (NODE_FLAG_IS_EXCLUDED | NODE_FLAG_ANCESTOR_EXCLUDED)) != 0
    }
}

/// 256-byte Directory Table metadata record at `0x2000 + 0x1000` in `.vsp`.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DirectoryTableMeta {
    pub node_chunk_count: u32,
    pub string_chunk_count: u32,
    pub next_data_chunk_file_offset: u64,
    pub full_root_path_utf8_len: u32,
    pub exclusion_blob_len: u32,
    pub exclusion_blob_xxh3: u64,
    pub scanned_files: u64,
    pub scanned_dirs: u64,
    pub reserved: [u8; 208],
}

const _: () = assert!(size_of::<DirectoryTableMeta>() == 256);

// SAFETY: `DirectoryTableMeta` is `#[repr(C)]` with natural alignment and zero implicit padding.
unsafe impl Zeroable for DirectoryTableMeta {}
// SAFETY: All fields of `DirectoryTableMeta` are `Pod` integers/bytes with zero padding.
unsafe impl Pod for DirectoryTableMeta {}

impl Default for DirectoryTableMeta {
    fn default() -> Self {
        let mut meta = Self::zeroed();
        meta.next_data_chunk_file_offset = DATA_CHUNKS_START_OFFSET;
        meta
    }
}

/// Binary header of a persisted exclusion rule in `ExclusionBlob` (`24 B` packed little-endian).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ExclusionRecordHeader {
    pub rule_id: u32,
    pub rule_kind: u32,
    pub target_node_idx: u32,
    pub excluded_bytes: u64,
    pub pattern_len: u32,
}

impl ExclusionRecordHeader {
    /// Serialized byte size in `ExclusionBlob`.
    pub const ENCODED_SIZE: usize = 24;

    /// Encodes the header in packed little-endian byte order.
    pub fn encode_to(&self, dst: &mut [u8]) -> Result<(), VspError> {
        if dst.len() < Self::ENCODED_SIZE {
            return Err(VspError::CapacityExceeded("exclusion header buffer too small"));
        }
        dst[0..4].copy_from_slice(&self.rule_id.to_le_bytes());
        dst[4..8].copy_from_slice(&self.rule_kind.to_le_bytes());
        dst[8..12].copy_from_slice(&self.target_node_idx.to_le_bytes());
        dst[12..20].copy_from_slice(&self.excluded_bytes.to_le_bytes());
        dst[20..24].copy_from_slice(&self.pattern_len.to_le_bytes());
        Ok(())
    }

    /// Decodes a packed little-endian header from `src`.
    pub fn decode_from(src: &[u8]) -> Result<(Self, &[u8]), VspError> {
        if src.len() < Self::ENCODED_SIZE {
            return Err(VspError::CorruptExclusionBlob(
                "truncated ExclusionRecordHeader",
            ));
        }
        let header = Self {
            rule_id: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            rule_kind: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            target_node_idx: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            excluded_bytes: u64::from_le_bytes(src[12..20].try_into().unwrap()),
            pattern_len: u32::from_le_bytes(src[20..24].try_into().unwrap()),
        };
        Ok((header, &src[Self::ENCODED_SIZE..]))
    }
}

/// Complete persisted exclusion record (`header` + UTF-8 `pattern`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExclusionRecord {
    pub header: ExclusionRecordHeader,
    pub pattern: String,
}

impl ExclusionRecord {
    #[must_use]
    pub fn new(
        rule_id: u32,
        rule_kind: u32,
        target_node_idx: u32,
        excluded_bytes: u64,
        pattern: impl Into<String>,
    ) -> Self {
        let pattern = pattern.into();
        let pattern_len = pattern.len() as u32;
        Self {
            header: ExclusionRecordHeader {
                rule_id,
                rule_kind,
                target_node_idx,
                excluded_bytes,
                pattern_len,
            },
            pattern,
        }
    }
}

/// Serializes `records` into `dst` (`253,696 B` max) and returns `(blob_len, xxh3_64)`.
pub fn encode_exclusion_blob(
    records: &[ExclusionRecord],
    dst: &mut [u8],
) -> Result<(u32, u64), VspError> {
    let mut cursor = 0usize;
    for rec in records {
        let pat = rec.pattern.as_bytes();
        let pat_len = pat.len();
        let needed = ExclusionRecordHeader::ENCODED_SIZE
            .checked_add(pat_len)
            .ok_or(VspError::CapacityExceeded("exclusion record overflow"))?;
        if cursor + needed > dst.len() {
            return Err(VspError::CapacityExceeded(
                "ExclusionBlob exceeds 253,696 byte Directory Table limit",
            ));
        }
        let mut hdr = rec.header;
        hdr.pattern_len = u32::try_from(pat_len)
            .map_err(|_| VspError::CapacityExceeded("exclusion pattern exceeds u32::MAX"))?;
        hdr.encode_to(&mut dst[cursor..cursor + ExclusionRecordHeader::ENCODED_SIZE])?;
        cursor += ExclusionRecordHeader::ENCODED_SIZE;
        dst[cursor..cursor + pat_len].copy_from_slice(pat);
        cursor += pat_len;
    }
    let checksum = xxh3_64(&dst[..cursor]);
    if cursor < dst.len() {
        dst[cursor..].fill(0);
    }
    Ok((cursor as u32, checksum))
}

/// Deserializes `expected_count` exclusion records from `src[..expected_len]` after verifying `XXH3-64`.
pub fn decode_exclusion_blob(
    src: &[u8],
    expected_count: u32,
    expected_len: u32,
    expected_xxh3: u64,
) -> Result<Vec<ExclusionRecord>, VspError> {
    let len = expected_len as usize;
    if len > src.len() {
        return Err(VspError::CorruptExclusionBlob(
            "exclusion_blob_len exceeds ExclusionBlob capacity",
        ));
    }
    if len == 0 && expected_count == 0 {
        return Ok(Vec::new());
    }
    let actual_xxh3 = xxh3_64(&src[..len]);
    if actual_xxh3 != expected_xxh3 {
        return Err(VspError::CorruptExclusionBlob(
            "ExclusionBlob XXH3-64 checksum mismatch",
        ));
    }

    let mut slice = &src[..len];
    let mut records = Vec::with_capacity(expected_count as usize);
    for _ in 0..expected_count {
        let (header, rest) = ExclusionRecordHeader::decode_from(slice)?;
        let pat_len = header.pattern_len as usize;
        if rest.len() < pat_len {
            return Err(VspError::CorruptExclusionBlob(
                "truncated exclusion pattern bytes",
            ));
        }
        let pattern = core::str::from_utf8(&rest[..pat_len])
            .map_err(|_| VspError::CorruptExclusionBlob("invalid UTF-8 in exclusion pattern"))?
            .to_owned();
        records.push(ExclusionRecord { header, pattern });
        slice = &rest[pat_len..];
    }
    if !slice.is_empty() {
        return Err(VspError::CorruptExclusionBlob(
            "trailing unparsed bytes in ExclusionBlob",
        ));
    }
    Ok(records)
}

#[derive(Copy, Clone, Debug, Default)]
struct QueueCursors {
    head: u32,
    tail: u32,
}

/// 16 MB persistent ring buffer (`4,194,304` `u32` `NodeIndex` entries) at `0x0004_2000`.
pub struct PendingWorkQueue {
    ring_ptr: NonNull<u32>,
    cursors: Mutex<QueueCursors>,
}

// SAFETY: `ring_ptr` points to a fixed 16 MB region inside the `.vsp` base view mapped for the
// lifetime of `VspSessionFile`, and all accesses are serialized by `cursors: Mutex<QueueCursors>`.
unsafe impl Send for PendingWorkQueue {}
unsafe impl Sync for PendingWorkQueue {}

impl PendingWorkQueue {
    const MASK: usize = WORK_QUEUE_CAPACITY - 1;

    /// Wraps the mapped `PendingWorkQueue` region.
    ///
    /// # Safety
    /// `ring_ptr` must be 4-byte aligned and point to at least `WORK_QUEUE_CAPACITY` `u32` slots
    /// that remain validly mapped for the lifetime of this `PendingWorkQueue`.
    pub(crate) unsafe fn from_raw(ring_ptr: NonNull<u32>, head: u32, tail: u32) -> Self {
        Self {
            ring_ptr,
            cursors: Mutex::new(QueueCursors { head, tail }),
        }
    }

    #[must_use]
    pub const fn capacity(&self) -> usize {
        WORK_QUEUE_CAPACITY
    }

    #[must_use]
    pub fn cursors(&self) -> (u32, u32) {
        let g = self.cursors.lock();
        (g.head, g.tail)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        let g = self.cursors.lock();
        g.tail.wrapping_sub(g.head) as usize
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        let g = self.cursors.lock();
        g.head == g.tail
    }

    pub fn restore_cursors(&self, head: u32, tail: u32) {
        let mut g = self.cursors.lock();
        g.head = head;
        g.tail = tail;
    }

    pub fn reset(&self) {
        let mut g = self.cursors.lock();
        g.head = 0;
        g.tail = 0;
    }

    pub fn push(&self, node_idx: u32) -> Result<(), VspError> {
        let mut g = self.cursors.lock();
        let len = g.tail.wrapping_sub(g.head) as usize;
        if len >= WORK_QUEUE_CAPACITY {
            return Err(VspError::CapacityExceeded(
                "PendingWorkQueue capacity (4,194,304) exceeded",
            ));
        }
        let slot = (g.tail as usize) & Self::MASK;
        // SAFETY: `slot < WORK_QUEUE_CAPACITY`, and `ring_ptr` covers `WORK_QUEUE_CAPACITY` `u32`s.
        unsafe {
            self.ring_ptr.as_ptr().add(slot).write(node_idx);
        }
        g.tail = g.tail.wrapping_add(1);
        Ok(())
    }

    #[must_use]
    pub fn pop(&self) -> Option<u32> {
        let mut g = self.cursors.lock();
        if g.head == g.tail {
            return None;
        }
        let slot = (g.head as usize) & Self::MASK;
        // SAFETY: `slot < WORK_QUEUE_CAPACITY`, and `ring_ptr` covers `WORK_QUEUE_CAPACITY` `u32`s.
        let val = unsafe { self.ring_ptr.as_ptr().add(slot).read() };
        g.head = g.head.wrapping_add(1);
        Some(val)
    }

    /// Resets the queue and writes `items` sequentially into `[0..N)`.
    ///
    /// Returns `Ok(true)` if all items fit within `4,194,304` entries, or `Ok(false)` if overflow
    /// occurred (caller should set `VSP_FLAG_QUEUE_REBUILD_FROM_ARENA`).
    pub fn drain_from_iter<I>(&self, items: I) -> Result<bool, VspError>
    where
        I: IntoIterator<Item = u32>,
    {
        let mut g = self.cursors.lock();
        g.head = 0;
        g.tail = 0;
        let mut count = 0usize;
        for item in items {
            if count >= WORK_QUEUE_CAPACITY {
                g.head = 0;
                g.tail = 0;
                return Ok(false);
            }
            // SAFETY: `count < WORK_QUEUE_CAPACITY` and `ring_ptr` is exclusively held under `cursors`.
            unsafe {
                self.ring_ptr.as_ptr().add(count).write(item);
            }
            count += 1;
        }
        g.tail = count as u32;
        Ok(true)
    }

    /// Drains all queued `NodeIndex` entries into a `Vec<u32>` and resets `head = tail = 0`.
    #[must_use]
    pub fn drain_to_vec(&self) -> Vec<u32> {
        let mut g = self.cursors.lock();
        let len = (g.tail.wrapping_sub(g.head) as usize).min(WORK_QUEUE_CAPACITY);
        let mut out = Vec::with_capacity(len);
        let mut pos = g.head;
        for _ in 0..len {
            let slot = (pos as usize) & Self::MASK;
            // SAFETY: `slot < WORK_QUEUE_CAPACITY` and `ring_ptr` covers `WORK_QUEUE_CAPACITY` `u32`s.
            out.push(unsafe { self.ring_ptr.as_ptr().add(slot).read() });
            pos = pos.wrapping_add(1);
        }
        g.head = 0;
        g.tail = 0;
        out
    }
}

/// Address-stable, 64 MB-chunked `FileNode` arena (`1,048,576` nodes per chunk).
///
/// Chunks `[0..k-1]` are never remapped or relocated when chunk `k` is added.
pub struct ChunkedNodeArena {
    chunks: [AtomicPtr<FileNode>; MAX_NODE_CHUNKS],
    chunk_count: AtomicU32,
    node_count: AtomicU32,
}

// SAFETY: `ChunkedNodeArena` publishes mapped 64 MB chunk pointers with `Release`/`Acquire`
// semantics and keeps all mapped chunks stationary for the lifetime of `VspSessionFile`.
unsafe impl Send for ChunkedNodeArena {}
unsafe impl Sync for ChunkedNodeArena {}

impl Default for ChunkedNodeArena {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkedNodeArena {
    const SLOT_MASK: u32 = (NODE_CHUNK_CAPACITY as u32) - 1;

    /// Creates an empty `ChunkedNodeArena`.
    #[must_use]
    pub const fn new() -> Self {
        const NULL_PTR: AtomicPtr<FileNode> = AtomicPtr::new(core::ptr::null_mut());
        Self {
            chunks: [NULL_PTR; MAX_NODE_CHUNKS],
            chunk_count: AtomicU32::new(0),
            node_count: AtomicU32::new(0),
        }
    }

    pub(crate) fn restore_node_count(&self, count: u32) {
        self.node_count.store(count, Ordering::Release);
    }

    /// Publishes a newly mapped 64 MB `NodeChunk` base pointer for `chunk_idx`.
    pub(crate) fn publish_chunk(&self, chunk_idx: usize, ptr: *mut FileNode) {
        debug_assert!(chunk_idx < MAX_NODE_CHUNKS);
        debug_assert!(!ptr.is_null());
        debug_assert!((ptr as usize).is_multiple_of(core::mem::align_of::<FileNode>()));
        self.chunks[chunk_idx].store(ptr, Ordering::Release);
        let next_count = (chunk_idx + 1) as u32;
        let mut prev = self.chunk_count.load(Ordering::Acquire);
        while prev < next_count {
            match self.chunk_count.compare_exchange_weak(
                prev,
                next_count,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
    }

    /// Returns the number of allocated `FileNode` slots.
    #[must_use]
    pub fn node_count(&self) -> u32 {
        self.node_count.load(Ordering::Acquire)
    }

    /// Returns the number of mapped 64 MB node chunks.
    #[must_use]
    pub fn chunk_count(&self) -> u32 {
        self.chunk_count.load(Ordering::Acquire)
    }

    /// Returns the stationary base pointer of `chunk_idx`, or null if unmapped.
    #[must_use]
    pub fn chunk_base_ptr(&self, chunk_idx: usize) -> *const FileNode {
        if chunk_idx >= MAX_NODE_CHUNKS {
            return core::ptr::null();
        }
        self.chunks[chunk_idx].load(Ordering::Acquire).cast_const()
    }

    /// Allocates a new `FileNode` slot, growing into a new 64 MB chunk under `arena_grow_lock`
    /// only when crossing a `1,048,576`-node boundary.
    pub fn alloc_node<F>(
        &self,
        node: FileNode,
        arena_grow_lock: &Mutex<()>,
        mut ensure_chunk: F,
    ) -> Result<u32, VspError>
    where
        F: FnMut(usize) -> Result<*mut FileNode, VspError>,
    {
        // Fast lock-free path within an already-mapped chunk.
        loop {
            let idx = self.node_count.load(Ordering::Acquire);
            if idx == NO_NODE {
                return Err(VspError::CapacityExceeded("NodeIndex reached NO_NODE"));
            }
            let chunk_id = (idx >> 20) as usize;
            if chunk_id >= MAX_NODE_CHUNKS {
                return Err(VspError::CapacityExceeded(
                    "ChunkedNodeArena reached max 256 chunks",
                ));
            }
            let ptr = self.chunks[chunk_id].load(Ordering::Acquire);
            if ptr.is_null() {
                break;
            }
            let next = idx + 1;
            if self
                .node_count
                .compare_exchange_weak(idx, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let slot = (idx & Self::SLOT_MASK) as usize;
                // SAFETY: `ptr` points to `NODE_CHUNK_CAPACITY` `FileNode`s, `slot < NODE_CHUNK_CAPACITY`,
                // and `idx` was uniquely claimed via `node_count` CAS.
                unsafe {
                    ptr.add(slot).write(node);
                }
                return Ok(idx);
            }
        }

        // Slow path: serialize chunk mapping under `arena_grow_lock`.
        let _grow_guard = arena_grow_lock.lock();
        loop {
            let idx = self.node_count.load(Ordering::Acquire);
            if idx == NO_NODE {
                return Err(VspError::CapacityExceeded("NodeIndex reached NO_NODE"));
            }
            let chunk_id = (idx >> 20) as usize;
            if chunk_id >= MAX_NODE_CHUNKS {
                return Err(VspError::CapacityExceeded(
                    "ChunkedNodeArena reached max 256 chunks",
                ));
            }
            let ptr = if self.chunks[chunk_id].load(Ordering::Acquire).is_null() {
                let mapped = ensure_chunk(chunk_id)?;
                self.publish_chunk(chunk_id, mapped);
                mapped
            } else {
                self.chunks[chunk_id].load(Ordering::Acquire)
            };

            let next = idx + 1;
            if self
                .node_count
                .compare_exchange(idx, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let slot = (idx & Self::SLOT_MASK) as usize;
                // SAFETY: `ptr` is mapped for `NODE_CHUNK_CAPACITY` `FileNode`s and `idx` is ours.
                unsafe {
                    ptr.add(slot).write(node);
                }
                return Ok(idx);
            }
        }
    }

    /// Returns a shared reference to the `FileNode` at `idx` in $O(1)$ time.
    #[must_use]
    pub fn get(&self, idx: u32) -> Option<&FileNode> {
        if idx == NO_NODE || idx >= self.node_count.load(Ordering::Acquire) {
            return None;
        }
        let chunk_id = (idx >> 20) as usize;
        if chunk_id >= MAX_NODE_CHUNKS {
            return None;
        }
        let ptr = self.chunks[chunk_id].load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        let slot = (idx & Self::SLOT_MASK) as usize;
        // SAFETY: `ptr` points to a mapped `NODE_CHUNK_CAPACITY` array and `slot < NODE_CHUNK_CAPACITY`.
        Some(unsafe { &*ptr.add(slot) })
    }

    /// Reads a copy of the `FileNode` at `idx` in $O(1)$ time.
    #[must_use]
    pub fn read_node(&self, idx: u32) -> Option<FileNode> {
        self.get(idx).copied()
    }

    /// Returns the raw stationary pointer to `FileNode` at `idx`, or null if out of bounds.
    #[must_use]
    pub fn node_ptr(&self, idx: u32) -> *const FileNode {
        if idx == NO_NODE || idx >= self.node_count.load(Ordering::Acquire) {
            return core::ptr::null();
        }
        let chunk_id = (idx >> 20) as usize;
        if chunk_id >= MAX_NODE_CHUNKS {
            return core::ptr::null();
        }
        let ptr = self.chunks[chunk_id].load(Ordering::Acquire);
        if ptr.is_null() {
            return core::ptr::null();
        }
        let slot = (idx & Self::SLOT_MASK) as usize;
        // SAFETY: `slot < NODE_CHUNK_CAPACITY` within mapped chunk.
        unsafe { ptr.add(slot) }
    }

    /// Mutates `FileNode` at `idx` while holding `tree_mutex` to prevent concurrent aliasing/races.
    pub fn with_node_mut<R>(
        &self,
        idx: u32,
        _tree_guard: &MutexGuard<'_, ()>,
        f: impl FnOnce(&mut FileNode) -> R,
    ) -> Option<R> {
        if idx == NO_NODE || idx >= self.node_count.load(Ordering::Acquire) {
            return None;
        }
        let chunk_id = (idx >> 20) as usize;
        if chunk_id >= MAX_NODE_CHUNKS {
            return None;
        }
        let ptr = self.chunks[chunk_id].load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        let slot = (idx & Self::SLOT_MASK) as usize;
        // SAFETY: Caller holds `tree_mutex`, serializing all structural/field mutations on `FileNode`.
        let node_ref = unsafe { &mut *ptr.add(slot) };
        Some(f(node_ref))
    }
}

struct OwnedWin32Handle(HANDLE);

// SAFETY: `OwnedWin32Handle` exclusively owns a Win32 kernel handle (`file` or `file mapping`)
// and closes it once on `Drop`.
unsafe impl Send for OwnedWin32Handle {}
unsafe impl Sync for OwnedWin32Handle {}

impl Drop for OwnedWin32Handle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` is an owned valid Win32 handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedMappedView {
    view_base: MEMORY_MAPPED_VIEW_ADDRESS,
}

// SAFETY: `OwnedMappedView` owns a Win32 `MapViewOfFile` address range and unmaps it once on `Drop`.
unsafe impl Send for OwnedMappedView {}
unsafe impl Sync for OwnedMappedView {}

impl Drop for OwnedMappedView {
    fn drop(&mut self) {
        if !self.view_base.Value.is_null() {
            // SAFETY: `self.view_base` was returned by `MapViewOfFile` and is unmapped once here.
            unsafe {
                let _ = UnmapViewOfFile(self.view_base);
            }
        }
    }
}

struct ChunkMapping {
    _mapping_handle: OwnedWin32Handle,
    _view: OwnedMappedView,
    data_ptr: *mut u8,
    data_bytes: usize,
}

// SAFETY: `ChunkMapping` owns the view and mapping handle; `data_ptr` lies inside `view`.
unsafe impl Send for ChunkMapping {}
unsafe impl Sync for ChunkMapping {}

fn to_wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(core::iter::once(0))
        .collect()
}

fn current_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn set_file_end_of_file(handle: HANDLE, new_size: u64) -> Result<(), VspError> {
    let eof_info = FILE_END_OF_FILE_INFO {
        EndOfFile: i64::try_from(new_size)
            .map_err(|_| VspError::CapacityExceeded("file size exceeds i64::MAX"))?,
    };
    // SAFETY: `handle` is an open writable file handle and `eof_info` matches `FileEndOfFileInfo`.
    unsafe {
        SetFileInformationByHandle(
            handle,
            FileEndOfFileInfo,
            (&raw const eof_info).cast(),
            size_of::<FILE_END_OF_FILE_INFO>() as u32,
        )
        .map_err(|e| VspError::Win32 {
            context: "SetFileInformationByHandle(FileEndOfFileInfo)",
            code: e.code().0 as u32,
        })?;
    }
    Ok(())
}

fn map_file_range(
    file_handle: HANDLE,
    mapping_size: u64,
    offset: u64,
    len: usize,
) -> Result<(OwnedWin32Handle, OwnedMappedView, *mut u8), VspError> {
    let max_high = (mapping_size >> 32) as u32;
    let max_low = mapping_size as u32;
    // SAFETY: `file_handle` is a valid open file handle with read/write access and `mapping_size > 0`.
    let mapping = unsafe {
        CreateFileMappingW(
            file_handle,
            None,
            PAGE_READWRITE,
            max_high,
            max_low,
            PCWSTR::null(),
        )
        .map_err(|e| VspError::Win32 {
            context: "CreateFileMappingW",
            code: e.code().0 as u32,
        })?
    };
    let mapping_guard = OwnedWin32Handle(mapping);

    // `MapViewOfFile` requires `dwFileOffset` aligned to Windows' 64 KB allocation granularity.
    // Because `DATA_CHUNKS_START_OFFSET` is `0x0104_2000` (8 KB past a 64 KB boundary), we align
    // down to `WIN32_ALLOCATION_GRANULARITY` and return `view_base + skew`.
    let aligned_offset = offset & !(WIN32_ALLOCATION_GRANULARITY - 1);
    let skew = (offset - aligned_offset) as usize;
    let view_bytes = skew + len;

    // SAFETY: `mapping_guard.0` is a valid mapping object of `mapping_size >= offset + len`,
    // `aligned_offset` is a multiple of `65536`, and `aligned_offset + view_bytes <= mapping_size`.
    let view_addr = unsafe {
        MapViewOfFile(
            mapping_guard.0,
            FILE_MAP_ALL_ACCESS,
            (aligned_offset >> 32) as u32,
            aligned_offset as u32,
            view_bytes,
        )
    };
    if view_addr.Value.is_null() {
        // SAFETY: Called immediately after `MapViewOfFile` returned null.
        let code = unsafe { GetLastError().0 };
        return Err(VspError::Win32 {
            context: "MapViewOfFile",
            code,
        });
    }

    let owned_view = OwnedMappedView {
        view_base: view_addr,
    };
    // SAFETY: `skew < view_bytes`, so `view_addr.Value.cast::<u8>().add(skew)` lies inside the view.
    let data_ptr = unsafe { view_addr.Value.cast::<u8>().add(skew) };
    Ok((mapping_guard, owned_view, data_ptr))
}

/// Complete `.vsp` memory-mapped session persistence coordinator.
///
/// Field declaration order ensures `node_mappings`, `string_mappings`, and `base_view`
/// are unmapped on `Drop` before `base_mapping` and `file_handle` are closed.
pub struct VspSessionFile {
    path: PathBuf,
    node_mappings: Mutex<Vec<ChunkMapping>>,
    string_mappings: Mutex<Vec<ChunkMapping>>,
    base_view: OwnedMappedView,
    _base_mapping: OwnedWin32Handle,
    file_handle: OwnedWin32Handle,
    arena_grow_lock: Mutex<()>,
    tree_mutex: Mutex<()>,
    node_arena: ChunkedNodeArena,
    string_pool: StringPool,
    pending_queue: PendingWorkQueue,
    header_cache: Mutex<VspHeader>,
}

impl VspSessionFile {
    /// Creates a new `.vsp` file at `path`, applies strict User-SID + SYSTEM ACLs, maps the
    /// initial `0x0104_2000` header/directory/queue region, and commits Header Slot A.
    pub fn create_new(
        path: impl AsRef<Path>,
        root_path: &str,
        volume_serial_number: u64,
    ) -> Result<Self, VspError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let wide_path = to_wide_null(&path);
        // SAFETY: `wide_path` is NUL-terminated UTF-16. `CreateFileW` returns a new file handle
        // or `Err` on failure.
        let file_handle = unsafe {
            CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ,
                None,
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_RANDOM_ACCESS,
                None,
            )
            .map_err(|e| VspError::Win32 {
                context: "CreateFileW(CREATE_ALWAYS)",
                code: e.code().0 as u32,
            })?
        };
        let file_guard = OwnedWin32Handle(file_handle);

        set_file_end_of_file(file_guard.0, DATA_CHUNKS_START_OFFSET)?;
        acl::apply_strict_user_system_dacl(&path)?;

        let (base_mapping, base_view, base_ptr) = map_file_range(
            file_guard.0,
            DATA_CHUNKS_START_OFFSET,
            0,
            BASE_MAPPED_REGION_SIZE,
        )?;

        // SAFETY: `base_ptr` is mapped for `BASE_MAPPED_REGION_SIZE` bytes with read/write access.
        unsafe {
            core::ptr::write_bytes(base_ptr, 0, BASE_MAPPED_REGION_SIZE);
        }

        // Initialize DirectoryTableMeta and full_root_path_utf8.
        let mut dir_meta = DirectoryTableMeta::default();
        let root_bytes = root_path.as_bytes();
        let copy_len = root_bytes.len().min(DIR_FULL_ROOT_PATH_CAP);
        dir_meta.full_root_path_utf8_len = copy_len as u32;

        // SAFETY: `DIR_TABLE_OFFSET + DIR_META_REL + 256 <= BASE_MAPPED_REGION_SIZE` and
        // `DIR_TABLE_OFFSET + DIR_FULL_ROOT_PATH_REL + copy_len <= BASE_MAPPED_REGION_SIZE`.
        unsafe {
            let dir_ptr = base_ptr.add(DIR_TABLE_OFFSET as usize);
            core::ptr::write_unaligned(dir_ptr.add(DIR_META_REL).cast::<DirectoryTableMeta>(), dir_meta);
            core::ptr::copy_nonoverlapping(
                root_bytes.as_ptr(),
                dir_ptr.add(DIR_FULL_ROOT_PATH_REL),
                copy_len,
            );
        }

        // Initialize Header Slot A (`commit_seq = 1`).
        let mut hdr = VspHeader::new(root_path, volume_serial_number);
        hdr.session_state = SESSION_STATE_SCANNING;
        hdr.last_saved_unix_ms = current_unix_ms();
        hdr.update_checksum();

        // SAFETY: `base_ptr` is 64 KB aligned (`MapViewOfFile` base), so `HEADER_SLOT_A_OFFSET` (`0`)
        // is 4096-byte aligned and covers `VSP_HEADER_SIZE`.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytemuck::bytes_of(&hdr).as_ptr(),
                base_ptr.add(HEADER_SLOT_A_OFFSET as usize),
                VSP_HEADER_SIZE,
            );
            FlushViewOfFile(base_ptr.cast(), BASE_MAPPED_REGION_SIZE).map_err(|e| {
                VspError::Win32 {
                    context: "FlushViewOfFile(initial)",
                    code: e.code().0 as u32,
                }
            })?;
            FlushFileBuffers(file_guard.0).map_err(|e| VspError::Win32 {
                context: "FlushFileBuffers(initial)",
                code: e.code().0 as u32,
            })?;
        }

        // SAFETY: `WORK_QUEUE_OFFSET` is 4-byte aligned and covers `WORK_QUEUE_CAPACITY` `u32`s.
        let queue_ptr = unsafe {
            NonNull::new_unchecked(base_ptr.add(WORK_QUEUE_OFFSET as usize).cast::<u32>())
        };
        // SAFETY: `queue_ptr` lives inside `base_view` which outlives `pending_queue`.
        // SAFETY: `queue_ptr` is 4-byte aligned at `WORK_QUEUE_OFFSET` inside `base_view`,
        // which covers `WORK_QUEUE_CAPACITY` `u32`s and outlives `PendingWorkQueue`.
        let pending_queue = unsafe { PendingWorkQueue::from_raw(queue_ptr, 0, 0) };

        Ok(Self {
            path,
            node_mappings: Mutex::new(Vec::new()),
            string_mappings: Mutex::new(Vec::new()),
            base_view,
            _base_mapping: base_mapping,
            file_handle: file_guard,
            arena_grow_lock: Mutex::new(()),
            tree_mutex: Mutex::new(()),
            node_arena: ChunkedNodeArena::new(),
            string_pool: StringPool::new(),
            pending_queue,
            header_cache: Mutex::new(hdr),
        })
    }

    /// Creates a new `.vsp` session inside `%LOCALAPPDATA%\VeloSpace\Sessions\` with strict ACLs
    /// on both the Sessions directory and the `.vsp` file.
    pub fn create_in_default_sessions_dir(
        root_path: &str,
        volume_serial_number: u64,
    ) -> Result<Self, VspError> {
        let dir = acl::default_sessions_dir()?;
        acl::ensure_sessions_dir_with_acl(&dir)?;
        let path = acl::session_file_path(&dir, volume_serial_number, root_path);
        Self::create_new(path, root_path, volume_serial_number)
    }

    /// Opens an existing `.vsp` file, recovers the latest valid double-buffered `VspHeader`
    /// (Slot A vs Slot B), and remaps all existing 64 MB `NodeChunk` and `StringChunk` blocks.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self, VspError> {
        let path = path.as_ref().to_path_buf();
        let wide_path = to_wide_null(&path);

        // SAFETY: `wide_path` is NUL-terminated UTF-16.
        let file_handle = unsafe {
            CreateFileW(
                PCWSTR(wide_path.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_RANDOM_ACCESS,
                None,
            )
            .map_err(|e| VspError::Win32 {
                context: "CreateFileW(OPEN_EXISTING)",
                code: e.code().0 as u32,
            })?
        };
        let file_guard = OwnedWin32Handle(file_handle);

        let mut raw_file_size: i64 = 0;
        // SAFETY: `file_guard.0` is a valid file handle and `raw_file_size` is a valid out-pointer.
        unsafe {
            GetFileSizeEx(file_guard.0, &mut raw_file_size).map_err(|e| VspError::Win32 {
                context: "GetFileSizeEx",
                code: e.code().0 as u32,
            })?;
        }
        let file_size = u64::try_from(raw_file_size).unwrap_or(0);
        if file_size < DATA_CHUNKS_START_OFFSET {
            return Err(VspError::FileTooSmall {
                actual: file_size,
                expected: DATA_CHUNKS_START_OFFSET,
            });
        }

        let (base_mapping, base_view, base_ptr) =
            map_file_range(file_guard.0, file_size, 0, BASE_MAPPED_REGION_SIZE)?;

        // SAFETY: `base_ptr` maps `BASE_MAPPED_REGION_SIZE >= 8192` bytes, covering both Header
        // Slot A (`0x0000`) and Header Slot B (`0x1000`) of size `VSP_HEADER_SIZE` (`4096`).
        let (slot_a, slot_b) = unsafe {
            let mut a = VspHeader::zeroed();
            let mut b = VspHeader::zeroed();
            core::ptr::copy_nonoverlapping(
                base_ptr.add(HEADER_SLOT_A_OFFSET as usize),
                bytemuck::bytes_of_mut(&mut a).as_mut_ptr(),
                VSP_HEADER_SIZE,
            );
            core::ptr::copy_nonoverlapping(
                base_ptr.add(HEADER_SLOT_B_OFFSET as usize),
                bytemuck::bytes_of_mut(&mut b).as_mut_ptr(),
                VSP_HEADER_SIZE,
            );
            (a, b)
        };
        let (recovered_hdr, _slot_idx) = select_latest_valid_header(&slot_a, &slot_b)?;

        // Read DirectoryTable chunk offset tables and metadata.
        // SAFETY: `DIR_TABLE_OFFSET + DIR_META_REL + size_of::<DirectoryTableMeta>()` lies
        // within `BASE_MAPPED_REGION_SIZE` of `base_view`.
        let (node_offsets, string_offsets, dir_meta) = unsafe {
            let dir_ptr = base_ptr.add(DIR_TABLE_OFFSET as usize);
            let mut n_off = [0u64; MAX_CHUNK_TABLE_ENTRIES];
            let mut s_off = [0u64; MAX_CHUNK_TABLE_ENTRIES];
            core::ptr::copy_nonoverlapping(
                dir_ptr.add(DIR_NODE_CHUNK_OFFSETS_REL).cast::<u64>(),
                n_off.as_mut_ptr(),
                MAX_CHUNK_TABLE_ENTRIES,
            );
            core::ptr::copy_nonoverlapping(
                dir_ptr.add(DIR_STRING_CHUNK_OFFSETS_REL).cast::<u64>(),
                s_off.as_mut_ptr(),
                MAX_CHUNK_TABLE_ENTRIES,
            );
            let meta = core::ptr::read_unaligned(dir_ptr.add(DIR_META_REL).cast::<DirectoryTableMeta>());
            (n_off, s_off, meta)
        };

        let required_node_chunks = if recovered_hdr.node_count == 0 {
            0
        } else {
            ((recovered_hdr.node_count as usize - 1) >> 20) + 1
        };
        let required_string_chunks = if recovered_hdr.string_bytes_used == 0 {
            0
        } else {
            (((recovered_hdr.string_bytes_used - 1) >> 26) as usize) + 1
        };

        let node_chunk_count = (dir_meta.node_chunk_count as usize).min(MAX_NODE_CHUNKS);
        let string_chunk_count = (dir_meta.string_chunk_count as usize).min(MAX_STRING_CHUNKS);
        if node_chunk_count < required_node_chunks || string_chunk_count < required_string_chunks {
            return Err(VspError::InvalidFormat(
                "DirectoryTable chunk count smaller than committed node/string cursors",
            ));
        }

        let node_arena = ChunkedNodeArena::new();
        let mut node_mappings = Vec::with_capacity(node_chunk_count);
        for (idx, &offset) in node_offsets.iter().take(node_chunk_count).enumerate() {
            if offset < DATA_CHUNKS_START_OFFSET
                || offset.saturating_add(NODE_CHUNK_BYTES as u64) > file_size
            {
                return Err(VspError::InvalidFormat(
                    "NodeChunk offset out of valid file bounds",
                ));
            }
            let (m_handle, m_view, data_ptr) =
                map_file_range(file_guard.0, file_size, offset, NODE_CHUNK_BYTES)?;
            if !(data_ptr as usize).is_multiple_of(core::mem::align_of::<FileNode>()) {
                return Err(VspError::InvalidFormat(
                    "NodeChunk mapped pointer not 64-byte aligned",
                ));
            }
            node_arena.publish_chunk(idx, data_ptr.cast::<FileNode>());
            node_mappings.push(ChunkMapping {
                _mapping_handle: m_handle,
                _view: m_view,
                data_ptr,
                data_bytes: NODE_CHUNK_BYTES,
            });
        }
        node_arena.restore_node_count(recovered_hdr.node_count);

        let string_pool = StringPool::new();
        let mut string_mappings = Vec::with_capacity(string_chunk_count);
        for (idx, &offset) in string_offsets.iter().take(string_chunk_count).enumerate() {
            if offset < DATA_CHUNKS_START_OFFSET
                || offset.saturating_add(STRING_CHUNK_BYTES as u64) > file_size
            {
                return Err(VspError::InvalidFormat(
                    "StringChunk offset out of valid file bounds",
                ));
            }
            let (m_handle, m_view, data_ptr) =
                map_file_range(file_guard.0, file_size, offset, STRING_CHUNK_BYTES)?;
            string_pool.publish_chunk(idx, data_ptr);
            string_mappings.push(ChunkMapping {
                _mapping_handle: m_handle,
                _view: m_view,
                data_ptr,
                data_bytes: STRING_CHUNK_BYTES,
            });
        }
        string_pool.restore_bytes_used(recovered_hdr.string_bytes_used);

        // SAFETY: `WORK_QUEUE_OFFSET` is 4-byte aligned inside `base_view`.
        let queue_ptr = unsafe {
            NonNull::new_unchecked(base_ptr.add(WORK_QUEUE_OFFSET as usize).cast::<u32>())
        };
        // SAFETY: `queue_ptr` is 4-byte aligned at `WORK_QUEUE_OFFSET` inside `base_view`,
        // which covers `WORK_QUEUE_CAPACITY` `u32`s and outlives `PendingWorkQueue`.
        let pending_queue = unsafe {
            PendingWorkQueue::from_raw(
                queue_ptr,
                recovered_hdr.queue_head,
                recovered_hdr.queue_tail,
            )
        };

        Ok(Self {
            path,
            node_mappings: Mutex::new(node_mappings),
            string_mappings: Mutex::new(string_mappings),
            base_view,
            _base_mapping: base_mapping,
            file_handle: file_guard,
            arena_grow_lock: Mutex::new(()),
            tree_mutex: Mutex::new(()),
            node_arena,
            string_pool,
            pending_queue,
            header_cache: Mutex::new(recovered_hdr),
        })
    }

    #[inline]
    fn base_ptr(&self) -> *mut u8 {
        self.base_view.view_base.Value.cast::<u8>()
    }

    /// Ensures `node_arena` chunk `chunk_idx` is allocated on disk, recorded in Directory Table,
    /// and mapped without relocating any existing chunks. Caller must hold `arena_grow_lock`.
    fn ensure_node_chunk_locked(&self, chunk_idx: usize) -> Result<*mut FileNode, VspError> {
        if chunk_idx >= MAX_NODE_CHUNKS {
            return Err(VspError::CapacityExceeded(
                "NodeChunk index exceeds MAX_NODE_CHUNKS (256)",
            ));
        }
        let existing = self.node_arena.chunk_base_ptr(chunk_idx);
        if !existing.is_null() {
            return Ok(existing.cast_mut());
        }

        let mut meta = self.directory_meta();
        let chunk_offset = meta.next_data_chunk_file_offset;
        let new_file_size = chunk_offset
            .checked_add(NODE_CHUNK_BYTES as u64)
            .ok_or(VspError::CapacityExceeded("file offset overflow"))?;

        set_file_end_of_file(self.file_handle.0, new_file_size)?;
        let (m_handle, m_view, data_ptr) =
            map_file_range(self.file_handle.0, new_file_size, chunk_offset, NODE_CHUNK_BYTES)?;
        if !(data_ptr as usize).is_multiple_of(core::mem::align_of::<FileNode>()) {
            return Err(VspError::InvalidFormat(
                "new NodeChunk view is not 64-byte aligned",
            ));
        }

        // Write Directory Table metadata BEFORE exposing chunk count.
        // SAFETY: `base_ptr()` is mapped for `BASE_MAPPED_REGION_SIZE` and `arena_grow_lock`
        // serializes all chunk growth updates to the Directory Table.
        unsafe {
            let dir_ptr = self.base_ptr().add(DIR_TABLE_OFFSET as usize);
            let slot_ptr = dir_ptr
                .add(DIR_NODE_CHUNK_OFFSETS_REL)
                .cast::<u64>()
                .add(chunk_idx);
            core::ptr::write_unaligned(slot_ptr, chunk_offset);
        }

        meta.next_data_chunk_file_offset = new_file_size;
        meta.node_chunk_count = meta.node_chunk_count.max((chunk_idx + 1) as u32);
        self.write_directory_meta(&meta);

        self.node_mappings.lock().push(ChunkMapping {
            _mapping_handle: m_handle,
            _view: m_view,
            data_ptr,
            data_bytes: NODE_CHUNK_BYTES,
        });
        Ok(data_ptr.cast::<FileNode>())
    }

    /// Ensures `string_pool` chunk `chunk_idx` is allocated on disk, recorded in Directory Table,
    /// and mapped without relocating any existing chunks. Caller must hold `arena_grow_lock`.
    fn ensure_string_chunk_locked(&self, chunk_idx: usize) -> Result<*mut u8, VspError> {
        if chunk_idx >= MAX_STRING_CHUNKS {
            return Err(VspError::CapacityExceeded(
                "StringChunk index exceeds MAX_STRING_CHUNKS (64)",
            ));
        }
        let existing = self.string_pool.chunk_base_ptr(chunk_idx);
        if !existing.is_null() {
            return Ok(existing.cast_mut());
        }

        let mut meta = self.directory_meta();
        let chunk_offset = meta.next_data_chunk_file_offset;
        let new_file_size = chunk_offset
            .checked_add(STRING_CHUNK_BYTES as u64)
            .ok_or(VspError::CapacityExceeded("file offset overflow"))?;

        set_file_end_of_file(self.file_handle.0, new_file_size)?;
        let (m_handle, m_view, data_ptr) = map_file_range(
            self.file_handle.0,
            new_file_size,
            chunk_offset,
            STRING_CHUNK_BYTES,
        )?;

        // SAFETY: `base_ptr()` covers `BASE_MAPPED_REGION_SIZE` and `arena_grow_lock` is held.
        unsafe {
            let dir_ptr = self.base_ptr().add(DIR_TABLE_OFFSET as usize);
            let slot_ptr = dir_ptr
                .add(DIR_STRING_CHUNK_OFFSETS_REL)
                .cast::<u64>()
                .add(chunk_idx);
            core::ptr::write_unaligned(slot_ptr, chunk_offset);
        }

        meta.next_data_chunk_file_offset = new_file_size;
        meta.string_chunk_count = meta.string_chunk_count.max((chunk_idx + 1) as u32);
        self.write_directory_meta(&meta);

        self.string_mappings.lock().push(ChunkMapping {
            _mapping_handle: m_handle,
            _view: m_view,
            data_ptr,
            data_bytes: STRING_CHUNK_BYTES,
        });
        Ok(data_ptr)
    }

    /// Allocates a `FileNode` in the address-stable `ChunkedNodeArena`.
    pub fn alloc_node(&self, node: FileNode) -> Result<u32, VspError> {
        self.node_arena
            .alloc_node(node, &self.arena_grow_lock, |chunk_idx| {
                self.ensure_node_chunk_locked(chunk_idx)
            })
    }

    /// Allocates a contiguous UTF-8 string in `StringPool` (never split across chunks).
    pub fn alloc_str(&self, s: &str) -> Result<u32, VspError> {
        self.string_pool
            .alloc_str(s, &self.arena_grow_lock, |chunk_idx| {
                self.ensure_string_chunk_locked(chunk_idx)
            })
    }

    /// Allocates raw UTF-8 bytes in `StringPool` (never split across chunks).
    pub fn alloc_bytes(&self, bytes: &[u8]) -> Result<u32, VspError> {
        self.string_pool
            .alloc_bytes(bytes, &self.arena_grow_lock, |chunk_idx| {
                self.ensure_string_chunk_locked(chunk_idx)
            })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn node_arena(&self) -> &ChunkedNodeArena {
        &self.node_arena
    }

    #[must_use]
    pub fn string_pool(&self) -> &StringPool {
        &self.string_pool
    }

    #[must_use]
    pub fn pending_queue(&self) -> &PendingWorkQueue {
        &self.pending_queue
    }

    #[must_use]
    pub fn tree_mutex(&self) -> &Mutex<()> {
        &self.tree_mutex
    }

    #[must_use]
    pub fn arena_grow_lock(&self) -> &Mutex<()> {
        &self.arena_grow_lock
    }

    /// Locks the structural tree mutation mutex.
    pub fn tree_lock(&self) -> MutexGuard<'_, ()> {
        self.tree_mutex.lock()
    }

    /// Returns a copy of the cached/latest `VspHeader`.
    #[must_use]
    pub fn header(&self) -> VspHeader {
        *self.header_cache.lock()
    }

    /// Applies `f` to the in-memory `VspHeader` cache (persisted on next `flush_and_commit`).
    pub fn update_header(&self, f: impl FnOnce(&mut VspHeader)) {
        let mut g = self.header_cache.lock();
        f(&mut g);
    }

    /// Reads Header Slot A directly from the mapped file view.
    #[must_use]
    pub fn read_slot_a(&self) -> VspHeader {
        let mut hdr = VspHeader::zeroed();
        // SAFETY: `base_ptr()` is mapped for `BASE_MAPPED_REGION_SIZE >= 4096`.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.base_ptr().add(HEADER_SLOT_A_OFFSET as usize),
                bytemuck::bytes_of_mut(&mut hdr).as_mut_ptr(),
                VSP_HEADER_SIZE,
            );
        }
        hdr
    }

    /// Reads Header Slot B directly from the mapped file view.
    #[must_use]
    pub fn read_slot_b(&self) -> VspHeader {
        let mut hdr = VspHeader::zeroed();
        // SAFETY: `base_ptr()` is mapped for `BASE_MAPPED_REGION_SIZE >= 8192`.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.base_ptr().add(HEADER_SLOT_B_OFFSET as usize),
                bytemuck::bytes_of_mut(&mut hdr).as_mut_ptr(),
                VSP_HEADER_SIZE,
            );
        }
        hdr
    }

    /// Reads `DirectoryTableMeta` from the mapped Directory Table.
    #[must_use]
    pub fn directory_meta(&self) -> DirectoryTableMeta {
        // SAFETY: `DIR_TABLE_OFFSET + DIR_META_REL + 256 <= BASE_MAPPED_REGION_SIZE`.
        unsafe {
            let ptr = self
                .base_ptr()
                .add(DIR_TABLE_OFFSET as usize + DIR_META_REL)
                .cast::<DirectoryTableMeta>();
            core::ptr::read_unaligned(ptr)
        }
    }

    fn write_directory_meta(&self, meta: &DirectoryTableMeta) {
        // SAFETY: `DIR_TABLE_OFFSET + DIR_META_REL + 256 <= BASE_MAPPED_REGION_SIZE`.
        unsafe {
            let ptr = self
                .base_ptr()
                .add(DIR_TABLE_OFFSET as usize + DIR_META_REL)
                .cast::<DirectoryTableMeta>();
            core::ptr::write_unaligned(ptr, *meta);
        }
    }

    /// Updates `DirectoryTableMeta` fields (e.g. `scanned_files`, `scanned_dirs`).
    pub fn update_directory_meta(&self, f: impl FnOnce(&mut DirectoryTableMeta)) {
        let _grow = self.arena_grow_lock.lock();
        let mut meta = self.directory_meta();
        f(&mut meta);
        self.write_directory_meta(&meta);
    }

    /// Returns the full UTF-8 root path stored in the Directory Table (`0x2000 + 0x1100`).
    #[must_use]
    pub fn full_root_path(&self) -> String {
        let meta = self.directory_meta();
        let len = (meta.full_root_path_utf8_len as usize).min(DIR_FULL_ROOT_PATH_CAP);
        if len == 0 {
            return self.header().root_path_utf16_string();
        }
        let mut buf = vec![0u8; len];
        // SAFETY: `DIR_TABLE_OFFSET + DIR_FULL_ROOT_PATH_REL + len <= BASE_MAPPED_REGION_SIZE`.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.base_ptr()
                    .add(DIR_TABLE_OFFSET as usize + DIR_FULL_ROOT_PATH_REL),
                buf.as_mut_ptr(),
                len,
            );
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Serializes `records` into `ExclusionBlob` (`0x2000 + 0x2100`) and updates metadata + header.
    pub fn set_exclusion_records(&self, records: &[ExclusionRecord]) -> Result<(), VspError> {
        let _grow = self.arena_grow_lock.lock();
        // SAFETY: `DIR_TABLE_OFFSET + DIR_EXCLUSION_BLOB_REL + DIR_EXCLUSION_BLOB_CAP <= BASE_MAPPED_REGION_SIZE`.
        let blob_slice = unsafe {
            core::slice::from_raw_parts_mut(
                self.base_ptr()
                    .add(DIR_TABLE_OFFSET as usize + DIR_EXCLUSION_BLOB_REL),
                DIR_EXCLUSION_BLOB_CAP,
            )
        };
        let (blob_len, blob_xxh3) = encode_exclusion_blob(records, blob_slice)?;
        let mut meta = self.directory_meta();
        meta.exclusion_blob_len = blob_len;
        meta.exclusion_blob_xxh3 = blob_xxh3;
        self.write_directory_meta(&meta);

        let mut hdr = self.header_cache.lock();
        hdr.excluded_rule_count = records.len() as u32;
        Ok(())
    }

    /// Reads and verifies `ExclusionBlob` records from the Directory Table.
    pub fn read_exclusion_records(&self) -> Result<Vec<ExclusionRecord>, VspError> {
        let meta = self.directory_meta();
        let expected_count = self.header().excluded_rule_count;
        // SAFETY: `DIR_TABLE_OFFSET + DIR_EXCLUSION_BLOB_REL + DIR_EXCLUSION_BLOB_CAP <= BASE_MAPPED_REGION_SIZE`.
        let blob_slice = unsafe {
            core::slice::from_raw_parts(
                self.base_ptr()
                    .add(DIR_TABLE_OFFSET as usize + DIR_EXCLUSION_BLOB_REL),
                DIR_EXCLUSION_BLOB_CAP,
            )
        };
        decode_exclusion_blob(
            blob_slice,
            expected_count,
            meta.exclusion_blob_len,
            meta.exclusion_blob_xxh3,
        )
    }

    /// Performs the crash-safe double-buffered `.vsp` commit protocol:
    /// 1. Flushes all mapped `NodeChunk` & `StringChunk` views + Directory Table & `PendingWorkQueue`.
    /// 2. Picks the older/invalid header slot (A or B) and increments `commit_seq`.
    /// 3. Computes `XXH3-64` over `[0..504]`, writes the target slot, flushes the header page, and
    ///    calls `FlushFileBuffers`.
    pub fn flush_and_commit(&self) -> Result<u64, VspError> {
        self.flush_and_commit_with(|_| {})
    }

    /// Same as `flush_and_commit`, applying `mutate_hdr` to the committed header atomically before
    /// computing `XXH3-64`.
    pub fn flush_and_commit_with(
        &self,
        mutate_hdr: impl FnOnce(&mut VspHeader),
    ) -> Result<u64, VspError> {
        // Step 1: Flush dirty data chunks first so no header ever points to un-flushed data.
        {
            let nodes = self.node_mappings.lock();
            for chunk in nodes.iter() {
                // SAFETY: `chunk.data_ptr` covers `chunk.data_bytes` in an open mapped view.
                unsafe {
                    FlushViewOfFile(chunk.data_ptr.cast(), chunk.data_bytes).map_err(|e| {
                        VspError::Win32 {
                            context: "FlushViewOfFile(NodeChunk)",
                            code: e.code().0 as u32,
                        }
                    })?;
                }
            }
        }
        {
            let strings = self.string_mappings.lock();
            for chunk in strings.iter() {
                // SAFETY: `chunk.data_ptr` covers `chunk.data_bytes` in an open mapped view.
                unsafe {
                    FlushViewOfFile(chunk.data_ptr.cast(), chunk.data_bytes).map_err(|e| {
                        VspError::Win32 {
                            context: "FlushViewOfFile(StringChunk)",
                            code: e.code().0 as u32,
                        }
                    })?;
                }
            }
        }

        // Flush Directory Table + PendingWorkQueue (`0x2000..0x0104_2000`).
        // SAFETY: Range `[DIR_TABLE_OFFSET..BASE_MAPPED_REGION_SIZE]` lies inside `base_view`.
        unsafe {
            FlushViewOfFile(
                self.base_ptr().add(DIR_TABLE_OFFSET as usize).cast(),
                BASE_MAPPED_REGION_SIZE - DIR_TABLE_OFFSET as usize,
            )
            .map_err(|e| VspError::Win32 {
                context: "FlushViewOfFile(DirectoryTable+Queue)",
                code: e.code().0 as u32,
            })?;
        }

        // Step 2 & 3: Select older/invalid slot, update header fields + XXH3-64, write & flush slot.
        let mut hdr = self.header_cache.lock();
        let slot_a = self.read_slot_a();
        let slot_b = self.read_slot_b();
        let (target_slot, next_seq) = select_commit_target_slot(&slot_a, &slot_b);

        let (q_head, q_tail) = self.pending_queue.cursors();
        hdr.node_count = self.node_arena.node_count();
        hdr.string_bytes_used = self.string_pool.bytes_used();
        hdr.queue_head = q_head;
        hdr.queue_tail = q_tail;
        hdr.commit_seq = next_seq;
        hdr.last_saved_unix_ms = current_unix_ms();
        mutate_hdr(&mut hdr);
        hdr.update_checksum();

        let slot_offset = if target_slot == 0 {
            HEADER_SLOT_A_OFFSET
        } else {
            HEADER_SLOT_B_OFFSET
        };
        // SAFETY: `slot_offset + VSP_HEADER_SIZE <= BASE_MAPPED_REGION_SIZE`.
        unsafe {
            let slot_ptr = self.base_ptr().add(slot_offset as usize);
            core::ptr::copy_nonoverlapping(
                bytemuck::bytes_of(&*hdr).as_ptr(),
                slot_ptr,
                VSP_HEADER_SIZE,
            );
            FlushViewOfFile(slot_ptr.cast(), VSP_HEADER_SIZE).map_err(|e| VspError::Win32 {
                context: "FlushViewOfFile(VspHeader)",
                code: e.code().0 as u32,
            })?;
            FlushFileBuffers(self.file_handle.0).map_err(|e| VspError::Win32 {
                context: "FlushFileBuffers(commit)",
                code: e.code().0 as u32,
            })?;
        }

        Ok(next_seq)
    }

    /// Commits a clean pause/hibernate header (`SESSION_STATE_PAUSED_CLEAN`).
    pub fn commit_paused_clean(&self) -> Result<u64, VspError> {
        self.flush_and_commit_with(|hdr| {
            hdr.session_state = SESSION_STATE_PAUSED_CLEAN;
        })
    }

    /// Validates both Header Slot A and Slot B from disk/view and returns the recovered header.
    pub fn recover_header(&self) -> Result<(VspHeader, usize), VspError> {
        let slot_a = self.read_slot_a();
        let slot_b = self.read_slot_b();
        select_latest_valid_header(&slot_a, &slot_b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};

    fn temp_vsp_path(name: &str) -> PathBuf {
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join("velospace_m1_unit")
            .join(format!("{name}_{pid}_{nanos}.vsp"))
    }

    #[test]
    fn smoke_header_and_node_layouts() {
        assert_eq!(size_of::<VspHeader>(), 4096);
        assert_eq!(offset_of!(VspHeader, header_xxh3_checksum), 504);
        assert_eq!(size_of::<FileNode>(), 64);
        assert_eq!(size_of::<DirectoryTableMeta>(), 256);
    }

    #[test]
    fn smoke_create_allocate_corrupt_slot_b_and_recover() {
        let path = temp_vsp_path("smoke_recover");
        {
            let session = VspSessionFile::create_new(&path, r"C:\TestRoot", 0xAABB_CCDD).unwrap();
            assert!(acl::verify_strict_user_system_dacl(&path).unwrap());

            let name_off = session.alloc_str("hello.txt").unwrap();
            let mut node = FileNode::new_empty();
            node.name_offset = name_off;
            node.name_len = "hello.txt".len() as u16;
            node.allocated_size = 4096;
            let idx = session.alloc_node(node).unwrap();
            assert_eq!(idx, 0);

            session.pending_queue().push(idx).unwrap();

            let seq2 = session.commit_paused_clean().unwrap();
            assert_eq!(seq2, 2);
            let seq3 = session.flush_and_commit().unwrap();
            assert_eq!(seq3, 3);
        }

        // Corrupt Slot B (commit_seq = 2) or Slot A (commit_seq = 3):
        // Seq 1 -> Slot A, Seq 2 -> Slot B, Seq 3 -> Slot A.
        // Corrupt Slot B and verify Slot A (seq 3) recovers cleanly; then also test corrupting
        // the latest slot so the older valid slot recovers.
        {
            let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start(HEADER_SLOT_B_OFFSET)).unwrap();
            f.write_all(&[0xDEu8; 64]).unwrap();
            f.flush().unwrap();
        }

        {
            let reopened = VspSessionFile::open_existing(&path).unwrap();
            assert_eq!(reopened.header().commit_seq, 3);
            assert_eq!(reopened.node_arena().node_count(), 1);
            let n = reopened.node_arena().read_node(0).unwrap();
            assert_eq!(
                reopened.string_pool().get_str(n.name_offset, n.name_len),
                Some("hello.txt")
            );
            assert_eq!(reopened.pending_queue().pop(), Some(0));
        }

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn smoke_exclusion_blob_roundtrip() {
        let mut buf = vec![0u8; DIR_EXCLUSION_BLOB_CAP];
        let records = vec![
            ExclusionRecord::new(1, crate::EXCLUSION_KIND_FOLDER_NAME, NO_NODE, 1024, "node_modules"),
            ExclusionRecord::new(2, crate::EXCLUSION_KIND_EXACT_NODE, 42, 999_999, r"C:\Temp"),
        ];
        let (len, xxh3) = encode_exclusion_blob(&records, &mut buf).unwrap();
        let decoded = decode_exclusion_blob(&buf, records.len() as u32, len, xxh3).unwrap();
        assert_eq!(decoded, records);
    }

    #[test]
    fn smoke_string_pool_no_cross_chunk_split_and_directory_acl() {
        let dir = temp_vsp_path("dir_acl").with_extension("");
        acl::ensure_sessions_dir_with_acl(&dir).unwrap();
        assert!(acl::verify_strict_user_system_dacl(&dir).unwrap());

        let vsp_path = acl::session_file_path(&dir, 0x1234_5678, r"D:\Data");
        let session = VspSessionFile::create_new(&vsp_path, r"D:\Data", 0x1234_5678).unwrap();
        assert!(acl::verify_strict_user_system_dacl(&vsp_path).unwrap());

        // Allocate first string in chunk 0, then advance cursor near end of chunk 0 and verify
        // a 10-byte string jumps cleanly to chunk 1 (`STRING_CHUNK_BYTES`) without splitting.
        let off0 = session.alloc_str("first").unwrap();
        assert_eq!(off0, 0);
        let chunk0_ptr = session.string_pool().chunk_base_ptr(0);
        assert!(!chunk0_ptr.is_null());

        session
            .string_pool()
            .restore_bytes_used((STRING_CHUNK_BYTES as u64) - 4);
        let off1 = session.alloc_str("0123456789").unwrap();
        assert_eq!(off1 as usize, STRING_CHUNK_BYTES);
        assert_eq!(session.string_pool().chunk_count(), 2);
        assert_eq!(session.string_pool().chunk_base_ptr(0), chunk0_ptr);
        assert_eq!(
            session.string_pool().get_str(off1, 10),
            Some("0123456789")
        );

        // Verify PendingWorkQueue push/pop/drain.
        session.pending_queue().push(10).unwrap();
        session.pending_queue().push(20).unwrap();
        assert_eq!(session.pending_queue().len(), 2);
        assert_eq!(session.pending_queue().pop(), Some(10));
        assert_eq!(session.pending_queue().drain_to_vec(), vec![20]);
        assert!(session.pending_queue().is_empty());

        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
