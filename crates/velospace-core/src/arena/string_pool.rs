//! 64 MB chunked UTF-8 `StringPool` with address-stable chunks and zero cross-chunk string splits.

use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

use parking_lot::Mutex;

use crate::{MAX_STRING_CHUNKS, STRING_CHUNK_BYTES, VspError};

const STRING_CHUNK_MASK: u64 = (STRING_CHUNK_BYTES as u64) - 1;

/// Address-stable, 64 MB-chunked UTF-8 string arena backed by `.vsp` `StringChunk` views.
///
/// Strings never span across chunk boundaries: when an allocation would cross a 64 MB
/// boundary, `alloc_bytes` pads `bytes_used` to the start of the next chunk under
/// `arena_grow_lock` so every `(name_offset, name_len)` slice is contiguous in memory.
pub struct StringPool {
    chunks: [AtomicPtr<u8>; MAX_STRING_CHUNKS],
    chunk_count: AtomicU32,
    bytes_used: AtomicU64,
}

// SAFETY: `StringPool` publishes mapped chunk pointers with `Release`/`Acquire` ordering and
// coordinates chunk extension via `arena_grow_lock`. Chunks are never moved or unmapped while
// `&StringPool` exists.
unsafe impl Send for StringPool {}
unsafe impl Sync for StringPool {}

impl Default for StringPool {
    fn default() -> Self {
        Self::new()
    }
}

impl StringPool {
    /// Creates an empty `StringPool` with all chunk pointers initialized to null.
    #[must_use]
    pub const fn new() -> Self {
        const NULL_PTR: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
        Self {
            chunks: [NULL_PTR; MAX_STRING_CHUNKS],
            chunk_count: AtomicU32::new(0),
            bytes_used: AtomicU64::new(0),
        }
    }

    /// Restores the `bytes_used` cursor when reopening an existing `.vsp` session.
    pub(crate) fn restore_bytes_used(&self, bytes_used: u64) {
        self.bytes_used.store(bytes_used, Ordering::Release);
    }

    /// Publishes a newly mapped `STRING_CHUNK_BYTES` base pointer for `chunk_idx`.
    ///
    /// Caller must hold `arena_grow_lock` and ensure `ptr` points to a mapped `64 MB` view.
    pub(crate) fn publish_chunk(&self, chunk_idx: usize, ptr: *mut u8) {
        debug_assert!(chunk_idx < MAX_STRING_CHUNKS);
        debug_assert!(!ptr.is_null());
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

    /// Returns the total byte cursor currently consumed in the pool (including alignment padding).
    #[must_use]
    pub fn bytes_used(&self) -> u64 {
        self.bytes_used.load(Ordering::Acquire)
    }

    /// Returns the number of mapped `64 MB` string chunks.
    #[must_use]
    pub fn chunk_count(&self) -> u32 {
        self.chunk_count.load(Ordering::Acquire)
    }

    /// Returns the stable base pointer for `chunk_idx`, or null if unmapped.
    #[must_use]
    pub fn chunk_base_ptr(&self, chunk_idx: usize) -> *const u8 {
        if chunk_idx >= MAX_STRING_CHUNKS {
            return core::ptr::null();
        }
        self.chunks[chunk_idx].load(Ordering::Acquire).cast_const()
    }

    /// Allocates space for `s` (`<= u16::MAX` bytes) and writes it into the pool.
    ///
    /// Returns the `u32` `name_offset` into `StringPool`.
    pub fn alloc_str<F>(
        &self,
        s: &str,
        arena_grow_lock: &Mutex<()>,
        ensure_chunk: F,
    ) -> Result<u32, VspError>
    where
        F: FnMut(usize) -> Result<*mut u8, VspError>,
    {
        self.alloc_bytes(s.as_bytes(), arena_grow_lock, ensure_chunk)
    }

    /// Allocates space for raw UTF-8 `bytes` (`<= u16::MAX` bytes) and writes them contiguously.
    pub fn alloc_bytes<F>(
        &self,
        bytes: &[u8],
        arena_grow_lock: &Mutex<()>,
        mut ensure_chunk: F,
    ) -> Result<u32, VspError>
    where
        F: FnMut(usize) -> Result<*mut u8, VspError>,
    {
        let len = bytes.len();
        if len == 0 {
            return Ok(0);
        }
        if len > u16::MAX as usize {
            return Err(VspError::InvalidArgument(
                "string length exceeds FileNode::name_len u16::MAX",
            ));
        }

        // Lock-free fast path within an already-mapped chunk.
        loop {
            let curr = self.bytes_used.load(Ordering::Acquire);
            let chunk_idx = (curr >> 26) as usize;
            let in_chunk = (curr & STRING_CHUNK_MASK) as usize;

            if chunk_idx >= MAX_STRING_CHUNKS {
                return Err(VspError::CapacityExceeded(
                    "StringPool exceeded 4 GB u32 addressable space",
                ));
            }
            if in_chunk + len > STRING_CHUNK_BYTES {
                // Crosses chunk boundary; pad to next chunk under `arena_grow_lock`.
                break;
            }
            let ptr = self.chunks[chunk_idx].load(Ordering::Acquire);
            if ptr.is_null() {
                // Target chunk is not yet mapped; map under `arena_grow_lock`.
                break;
            }
            let next = curr + len as u64;
            if next > (MAX_STRING_CHUNKS as u64) * (STRING_CHUNK_BYTES as u64) {
                return Err(VspError::CapacityExceeded(
                    "StringPool exceeded 4 GB u32 addressable space",
                ));
            }

            if self
                .bytes_used
                .compare_exchange_weak(curr, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // SAFETY: `ptr` is valid for `STRING_CHUNK_BYTES`, `in_chunk + len <= STRING_CHUNK_BYTES`,
                // and `[curr..next)` was uniquely claimed via CAS.
                unsafe {
                    core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.add(in_chunk), len);
                }
                return Ok(curr as u32);
            }
        }

        // Slow path: serialize chunk creation & cross-chunk padding under `arena_grow_lock`.
        let _grow_guard = arena_grow_lock.lock();
        loop {
            let curr = self.bytes_used.load(Ordering::Acquire);
            let chunk_idx = (curr >> 26) as usize;
            let in_chunk = (curr & STRING_CHUNK_MASK) as usize;

            if chunk_idx >= MAX_STRING_CHUNKS {
                return Err(VspError::CapacityExceeded(
                    "StringPool exceeded 4 GB u32 addressable space",
                ));
            }

            if in_chunk + len > STRING_CHUNK_BYTES {
                let target_chunk = chunk_idx + 1;
                if target_chunk >= MAX_STRING_CHUNKS {
                    return Err(VspError::CapacityExceeded(
                        "StringPool exceeded 4 GB u32 addressable space",
                    ));
                }
                let ptr = if self.chunks[target_chunk].load(Ordering::Acquire).is_null() {
                    let mapped = ensure_chunk(target_chunk)?;
                    self.publish_chunk(target_chunk, mapped);
                    mapped
                } else {
                    self.chunks[target_chunk].load(Ordering::Acquire)
                };

                let next_chunk_start = (target_chunk as u64) << 26;
                let next = next_chunk_start + len as u64;
                if self
                    .bytes_used
                    .compare_exchange(curr, next, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    // SAFETY: `ptr` is mapped for `STRING_CHUNK_BYTES`, `len <= u16::MAX < STRING_CHUNK_BYTES`,
                    // and `[next_chunk_start..next)` was uniquely claimed via CAS.
                    unsafe {
                        core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, len);
                    }
                    return Ok(next_chunk_start as u32);
                }
            } else {
                let ptr = if self.chunks[chunk_idx].load(Ordering::Acquire).is_null() {
                    let mapped = ensure_chunk(chunk_idx)?;
                    self.publish_chunk(chunk_idx, mapped);
                    mapped
                } else {
                    self.chunks[chunk_idx].load(Ordering::Acquire)
                };

                let next = curr + len as u64;
                if self
                    .bytes_used
                    .compare_exchange(curr, next, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    // SAFETY: `ptr` is mapped for `STRING_CHUNK_BYTES`, `in_chunk + len <= STRING_CHUNK_BYTES`,
                    // and `[curr..next)` was uniquely claimed via CAS.
                    unsafe {
                        core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.add(in_chunk), len);
                    }
                    return Ok(curr as u32);
                }
            }
        }
    }

    /// Reads a contiguous byte slice for `(offset, len)` from the mapped `StringPool`.
    #[must_use]
    pub fn get_bytes(&self, offset: u32, len: u16) -> Option<&[u8]> {
        if len == 0 {
            return Some(&[]);
        }
        let len_usize = len as usize;
        let end = (offset as u64).checked_add(len_usize as u64)?;
        if end > self.bytes_used.load(Ordering::Acquire) {
            return None;
        }
        let chunk_idx = (offset as usize) >> 26;
        let in_chunk = (offset as usize) & (STRING_CHUNK_BYTES - 1);
        if chunk_idx >= MAX_STRING_CHUNKS || in_chunk + len_usize > STRING_CHUNK_BYTES {
            return None;
        }
        let ptr = self.chunks[chunk_idx].load(Ordering::Acquire);
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is valid for `STRING_CHUNK_BYTES`, `in_chunk + len_usize <= STRING_CHUNK_BYTES`,
        // `end <= bytes_used` confirms the bytes were already written before `bytes_used` published,
        // and mapped chunks remain immutable in place for the lifetime of `&self`.
        Some(unsafe { core::slice::from_raw_parts(ptr.add(in_chunk), len_usize) })
    }

    /// Reads a UTF-8 `&str` for `(offset, len)` if valid UTF-8 and within bounds.
    #[must_use]
    pub fn get_str(&self, offset: u32, len: u16) -> Option<&str> {
        let bytes = self.get_bytes(offset, len)?;
        core::str::from_utf8(bytes).ok()
    }

    /// Returns a stable raw pointer to the first byte of `(offset, len)` for C-ABI DTOs.
    #[must_use]
    pub fn get_raw_ptr(&self, offset: u32, len: u16) -> Option<*const u8> {
        self.get_bytes(offset, len).map(<[u8]>::as_ptr)
    }
}
