//! Windows 11 `IoRing` registered-buffer asynchronous reader for NTFS `$MFT` physical extents,
//! plus `MftChunkSource` abstraction and `SyntheticMftSource` for non-elevated testing.

use core::ffi::c_void;
use core::mem::size_of;
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::VecDeque;

use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};
use windows::Win32::System::Threading::INFINITE;
use windows::core::HRESULT;

use crate::VspError;

/// Number of pre-registered 4 MB buffers in the `IoRing` buffer pool (`16 * 4 MB = 64 MB`).
pub const IORING_BUFFER_COUNT: usize = 16;
/// Size of each page-aligned `IoRing` buffer (`4 MB`).
pub const IORING_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Sentinel LCN value returned by `FSCTL_GET_RETRIEVAL_POINTERS` for sparse/unallocated clusters.
pub const SPARSE_LCN: u64 = u64::MAX;

// ---------------------------------------------------------------------------
// Windows 11 `ioringapi.h` / `ntioring_x.h` FFI Bindings
// ---------------------------------------------------------------------------

pub const IORING_VERSION_INVALID: i32 = 0;
pub const IORING_VERSION_1: i32 = 1;
pub const IORING_VERSION_2: i32 = 2;
pub const IORING_VERSION_3: i32 = 300;

pub const IORING_CREATE_REQUIRED_FLAGS_NONE: u32 = 0;
pub const IORING_CREATE_ADVISORY_FLAGS_NONE: u32 = 0;
pub const IORING_CREATE_SKIP_BUILDER_PARAM_CHECKS: u32 = 1;

pub const IOSQE_FLAGS_NONE: u32 = 0;
pub const IORING_SUBMIT_WAIT_ALL: u32 = u32::MAX;

pub const IORING_REF_RAW: i32 = 0;
pub const IORING_REF_REGISTERED: i32 = 1;

pub type HIORING = *mut c_void;

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct IORING_CREATE_FLAGS {
    pub required: u32,
    pub advisory: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct IORING_CAPABILITIES {
    pub max_version: i32,
    pub max_submission_queue_size: u32,
    pub max_completion_queue_size: u32,
    pub feature_flags: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct IORING_BUFFER_INFO {
    pub address: *mut c_void,
    pub length: u32,
}

impl Default for IORING_BUFFER_INFO {
    fn default() -> Self {
        Self {
            address: core::ptr::null_mut(),
            length: 0,
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone)]
pub union IORING_HANDLE_UNION {
    pub handle: HANDLE,
    pub index: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct IORING_HANDLE_REF {
    pub kind: i32,
    pub handle: IORING_HANDLE_UNION,
}

impl IORING_HANDLE_REF {
    #[inline]
    #[must_use]
    pub const fn from_handle(handle: HANDLE) -> Self {
        Self {
            kind: IORING_REF_RAW,
            handle: IORING_HANDLE_UNION { handle },
        }
    }

    #[inline]
    #[must_use]
    pub const fn from_index(index: u32) -> Self {
        Self {
            kind: IORING_REF_REGISTERED,
            handle: IORING_HANDLE_UNION { index },
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct IORING_REGISTERED_BUFFER {
    pub buffer_index: u32,
    pub offset: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub union IORING_BUFFER_UNION {
    pub address: *mut c_void,
    pub index_and_offset: IORING_REGISTERED_BUFFER,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct IORING_BUFFER_REF {
    pub kind: i32,
    pub buffer: IORING_BUFFER_UNION,
}

impl IORING_BUFFER_REF {
    #[inline]
    #[must_use]
    pub const fn from_index_and_offset(buffer_index: u32, offset: u32) -> Self {
        Self {
            kind: IORING_REF_REGISTERED,
            buffer: IORING_BUFFER_UNION {
                index_and_offset: IORING_REGISTERED_BUFFER {
                    buffer_index,
                    offset,
                },
            },
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct IORING_CQE {
    pub user_data: usize,
    pub result_code: HRESULT,
    pub information: usize,
}

const _: () = assert!(size_of::<IORING_BUFFER_INFO>() == 16);
const _: () = assert!(size_of::<IORING_HANDLE_REF>() == 16);
const _: () = assert!(size_of::<IORING_BUFFER_REF>() == 16);
const _: () = assert!(size_of::<IORING_CQE>() == 24);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryIoRingCapabilities(capabilities: *mut IORING_CAPABILITIES) -> HRESULT;
    fn CreateIoRing(
        ioring_version: i32,
        flags: IORING_CREATE_FLAGS,
        submission_queue_size: u32,
        completion_queue_size: u32,
        h: *mut HIORING,
    ) -> HRESULT;
    fn SubmitIoRing(
        io_ring: HIORING,
        wait_operations: u32,
        milliseconds: u32,
        submitted_entries: *mut u32,
    ) -> HRESULT;
    fn CloseIoRing(io_ring: HIORING) -> HRESULT;
    fn PopIoRingCompletion(io_ring: HIORING, cqe: *mut IORING_CQE) -> HRESULT;
    fn BuildIoRingReadFile(
        io_ring: HIORING,
        file_ref: IORING_HANDLE_REF,
        data_ref: IORING_BUFFER_REF,
        number_of_bytes_to_read: u32,
        file_offset: u64,
        user_data: usize,
        sqe_flags: u32,
    ) -> HRESULT;
    fn BuildIoRingRegisterFileHandles(
        io_ring: HIORING,
        count: u32,
        handles: *const HANDLE,
        user_data: usize,
    ) -> HRESULT;
    fn BuildIoRingRegisterBuffers(
        io_ring: HIORING,
        count: u32,
        buffers: *const IORING_BUFFER_INFO,
        user_data: usize,
    ) -> HRESULT;
}

fn hr_err(context: &'static str, hr: HRESULT) -> VspError {
    VspError::Win32 {
        context,
        code: hr.0 as u32,
    }
}

// ---------------------------------------------------------------------------
// 16 x 4 MB Page-Aligned `VirtualAlloc` Buffer Pool
// ---------------------------------------------------------------------------

/// Owns `16` page-aligned `4 MB` (`64 MB` total) buffers allocated via `VirtualAlloc` and
/// released via `VirtualFree` on `Drop`.
pub struct IoRingBufferPool {
    ptrs: [*mut u8; IORING_BUFFER_COUNT],
    buf_bytes: usize,
}

// SAFETY: `IoRingBufferPool` exclusively owns the `VirtualAlloc` regions and frees them once on Drop.
unsafe impl Send for IoRingBufferPool {}
unsafe impl Sync for IoRingBufferPool {}

impl IoRingBufferPool {
    /// Allocates `16` page-aligned `4 MB` buffers (`64 MB` total) via `VirtualAlloc`.
    pub fn new() -> Result<Self, VspError> {
        Self::with_buffer_size(IORING_BUFFER_BYTES)
    }

    fn with_buffer_size(buf_bytes: usize) -> Result<Self, VspError> {
        let mut ptrs = [core::ptr::null_mut::<u8>(); IORING_BUFFER_COUNT];
        for slot in &mut ptrs {
            // SAFETY: Requesting `buf_bytes` of committed read-write virtual memory.
            let addr = unsafe { VirtualAlloc(None, buf_bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
            if addr.is_null() {
                // Free any previously allocated slots before returning error.
                for prev in &mut ptrs {
                    if !prev.is_null() {
                        // SAFETY: `prev` was allocated by `VirtualAlloc` above.
                        unsafe {
                            let _ = VirtualFree((*prev).cast(), 0, MEM_RELEASE);
                        }
                        *prev = core::ptr::null_mut();
                    }
                }
                return Err(VspError::Win32 {
                    context: "VirtualAlloc(IoRingBufferPool)",
                    code: windows::Win32::Foundation::ERROR_NOT_ENOUGH_MEMORY.0,
                });
            }
            *slot = addr.cast::<u8>();
        }
        Ok(Self { ptrs, buf_bytes })
    }

    /// Returns the buffer size per slot in bytes (`4 MB` in production).
    #[must_use]
    pub const fn buffer_bytes(&self) -> usize {
        self.buf_bytes
    }

    /// Returns `[IORING_BUFFER_INFO; 16]` for `BuildIoRingRegisterBuffers`.
    #[must_use]
    pub fn as_buffer_infos(&self) -> [IORING_BUFFER_INFO; IORING_BUFFER_COUNT] {
        let mut out = [IORING_BUFFER_INFO::default(); IORING_BUFFER_COUNT];
        for (i, &ptr) in self.ptrs.iter().enumerate() {
            out[i] = IORING_BUFFER_INFO {
                address: ptr.cast(),
                length: self.buf_bytes as u32,
            };
        }
        out
    }

    /// Returns an immutable slice over the first `len` bytes of buffer `idx`.
    #[must_use]
    pub fn slice(&self, idx: usize, len: usize) -> &[u8] {
        let safe_len = len.min(self.buf_bytes);
        // SAFETY: `self.ptrs[idx]` owns `self.buf_bytes` committed bytes.
        unsafe { core::slice::from_raw_parts(self.ptrs[idx], safe_len) }
    }
}

impl Drop for IoRingBufferPool {
    fn drop(&mut self) {
        for ptr in &mut self.ptrs {
            if !ptr.is_null() {
                // SAFETY: `ptr` was allocated with `VirtualAlloc(..., MEM_COMMIT | MEM_RESERVE)`
                // and is released once on `Drop` with `dwSize = 0, MEM_RELEASE`.
                unsafe {
                    let _ = VirtualFree((*ptr).cast(), 0, MEM_RELEASE);
                }
                *ptr = core::ptr::null_mut();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// RAII `IoRing` Wrapper
// ---------------------------------------------------------------------------

/// Owned Windows 11 `HIORING` with registered `16 x 4 MB` buffers and registered file handle.
pub struct IoRingContext {
    ring: HIORING,
    version_used: i32,
    buffers: IoRingBufferPool,
}

// SAFETY: `IoRingContext` is driven sequentially from the MFT streamer thread and owns `HIORING`.
unsafe impl Send for IoRingContext {}

impl IoRingContext {
    /// Creates an `IoRing` (`IORING_VERSION_3`, falling back to `V2`/`V1` per
    /// `QueryIoRingCapabilities`), allocates `16 x 4 MB` buffers, registers them once with
    /// `BuildIoRingRegisterBuffers`, and registers `file_handle` once with
    /// `BuildIoRingRegisterFileHandles`.
    pub fn new(file_handle: HANDLE) -> Result<Self, VspError> {
        let buffers = IoRingBufferPool::new()?;
        let (ring, version_used) = create_best_ioring()?;
        let mut ctx = Self {
            ring,
            version_used,
            buffers,
        };
        ctx.register_buffers()?;
        ctx.register_file_handle(file_handle)?;
        Ok(ctx)
    }

    #[must_use]
    pub const fn version_used(&self) -> i32 {
        self.version_used
    }

    #[must_use]
    pub const fn buffer_pool(&self) -> &IoRingBufferPool {
        &self.buffers
    }

    fn register_buffers(&mut self) -> Result<(), VspError> {
        let infos = self.buffers.as_buffer_infos();
        // SAFETY: `self.ring` is valid, `infos` has `IORING_BUFFER_COUNT` entries whose
        // `VirtualAlloc` backing stays alive for the lifetime of `self`.
        let hr = unsafe {
            BuildIoRingRegisterBuffers(
                self.ring,
                infos.len() as u32,
                infos.as_ptr(),
                0xCAFE_0001,
            )
        };
        if hr.is_err() {
            return Err(hr_err("BuildIoRingRegisterBuffers", hr));
        }

        let mut submitted = 0u32;
        // SAFETY: `self.ring` has 1 queued registration SQE; wait for 1 completion synchronously.
        let hr = unsafe { SubmitIoRing(self.ring, 1, INFINITE, &mut submitted) };
        if hr.is_err() {
            return Err(hr_err("SubmitIoRing(RegisterBuffers)", hr));
        }

        let mut cqe = IORING_CQE::default();
        // SAFETY: Completion is guaranteed ready after `SubmitIoRing(..., wait_operations = 1)`.
        let hr = unsafe { PopIoRingCompletion(self.ring, &mut cqe) };
        if hr != S_OK {
            return Err(hr_err("PopIoRingCompletion(RegisterBuffers)", hr));
        }
        if cqe.result_code.is_err() {
            return Err(hr_err("IoRing(RegisterBuffers) CQE", cqe.result_code));
        }
        Ok(())
    }

    fn register_file_handle(&mut self, handle: HANDLE) -> Result<(), VspError> {
        let handles = [handle];
        // SAFETY: `self.ring` is valid and `handles` points to 1 valid `HANDLE`.
        let hr = unsafe {
            BuildIoRingRegisterFileHandles(self.ring, 1, handles.as_ptr(), 0xCAFE_0002)
        };
        if hr.is_err() {
            return Err(hr_err("BuildIoRingRegisterFileHandles", hr));
        }

        let mut submitted = 0u32;
        // SAFETY: Wait for the file-handle registration SQE to complete.
        let hr = unsafe { SubmitIoRing(self.ring, 1, INFINITE, &mut submitted) };
        if hr.is_err() {
            return Err(hr_err("SubmitIoRing(RegisterFileHandles)", hr));
        }

        let mut cqe = IORING_CQE::default();
        // SAFETY: Completion is ready after `SubmitIoRing(..., 1)`.
        let hr = unsafe { PopIoRingCompletion(self.ring, &mut cqe) };
        if hr != S_OK {
            return Err(hr_err("PopIoRingCompletion(RegisterFileHandles)", hr));
        }
        if cqe.result_code.is_err() {
            return Err(hr_err("IoRing(RegisterFileHandles) CQE", cqe.result_code));
        }
        Ok(())
    }

    /// Queues an async read into pre-registered buffer `buf_idx` at `file_offset` for `read_len` bytes.
    fn queue_read(
        &mut self,
        buf_idx: usize,
        read_len: u32,
        file_offset: u64,
        user_data: usize,
    ) -> Result<(), VspError> {
        debug_assert!(buf_idx < IORING_BUFFER_COUNT);
        debug_assert!(read_len as usize <= self.buffers.buffer_bytes());
        // SAFETY: `self.ring` is open, file index `0` and buffer index `buf_idx` are registered.
        let hr = unsafe {
            BuildIoRingReadFile(
                self.ring,
                IORING_HANDLE_REF::from_index(0),
                IORING_BUFFER_REF::from_index_and_offset(buf_idx as u32, 0),
                read_len,
                file_offset,
                user_data,
                IOSQE_FLAGS_NONE,
            )
        };
        if hr.is_err() {
            return Err(hr_err("BuildIoRingReadFile", hr));
        }
        Ok(())
    }

    fn submit_and_wait(&mut self, wait_ops: u32) -> Result<u32, VspError> {
        let mut submitted = 0u32;
        let timeout_ms = if wait_ops == 0 { 0 } else { INFINITE };
        // SAFETY: `self.ring` is valid; waits until at least `wait_ops` CQEs are ready.
        let hr = unsafe { SubmitIoRing(self.ring, wait_ops, timeout_ms, &mut submitted) };
        if hr.is_err() {
            return Err(hr_err("SubmitIoRing(ReadFile)", hr));
        }
        Ok(submitted)
    }

    fn try_pop_completion(&mut self) -> Result<Option<IORING_CQE>, VspError> {
        let mut cqe = IORING_CQE::default();
        // SAFETY: `self.ring` is valid and `cqe` is writable.
        let hr = unsafe { PopIoRingCompletion(self.ring, &mut cqe) };
        if hr == S_OK {
            Ok(Some(cqe))
        } else {
            // S_FALSE (1) means completion queue is currently empty.
            if hr.0 == 1 {
                Ok(None)
            } else {
                Err(hr_err("PopIoRingCompletion", hr))
            }
        }
    }
}

impl Drop for IoRingContext {
    fn drop(&mut self) {
        if !self.ring.is_null() {
            // SAFETY: `self.ring` was created by `CreateIoRing` and is closed once via `CloseIoRing`.
            unsafe {
                let _ = CloseIoRing(self.ring);
            }
            self.ring = core::ptr::null_mut();
        }
    }
}

fn create_best_ioring() -> Result<(HIORING, i32), VspError> {
    let mut caps = IORING_CAPABILITIES::default();
    // SAFETY: `caps` is a valid out-pointer for `QueryIoRingCapabilities`.
    let cap_hr = unsafe { QueryIoRingCapabilities(&mut caps) };

    let candidates: [i32; 3] = if cap_hr.is_ok() {
        if caps.max_version >= IORING_VERSION_3 {
            [IORING_VERSION_3, IORING_VERSION_2, IORING_VERSION_1]
        } else if caps.max_version >= IORING_VERSION_2 {
            [IORING_VERSION_2, IORING_VERSION_1, IORING_VERSION_INVALID]
        } else {
            [IORING_VERSION_1, IORING_VERSION_INVALID, IORING_VERSION_INVALID]
        }
    } else {
        [IORING_VERSION_3, IORING_VERSION_2, IORING_VERSION_1]
    };

    let flags = IORING_CREATE_FLAGS {
        required: IORING_CREATE_REQUIRED_FLAGS_NONE,
        advisory: IORING_CREATE_ADVISORY_FLAGS_NONE,
    };

    let mut last_hr = HRESULT(-1);
    for &ver in &candidates {
        if ver == IORING_VERSION_INVALID {
            continue;
        }
        let mut ring: HIORING = core::ptr::null_mut();
        // SAFETY: `CreateIoRing` initializes `ring` on success.
        let hr = unsafe { CreateIoRing(ver, flags, 64, 128, &mut ring) };
        if hr.is_ok() && !ring.is_null() {
            return Ok((ring, ver));
        }
        last_hr = hr;
    }

    Err(hr_err("CreateIoRing", last_hr))
}

// ---------------------------------------------------------------------------
// `$MFT` Extent & Chunk Source Abstractions
// ---------------------------------------------------------------------------

/// Physical disk extent of `$MFT` obtained via `FSCTL_GET_RETRIEVAL_POINTERS` or `$MFT` Record 0.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MftExtent {
    pub vcn: u64,
    /// Physical Logical Cluster Number (`SPARSE_LCN = u64::MAX` for unallocated/sparse gaps).
    pub lcn: u64,
    pub cluster_count: u64,
}

/// Outcome of streaming `$MFT` chunks.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MftStreamOutcome {
    pub stopped_early: bool,
    pub next_resume_frn: u64,
}

/// Abstraction over `$MFT` chunk streaming so production uses `IoRingRawVolumeSource` while
/// non-elevated tests can feed synthetic 4 MB MFT streams through the exact same parser.
pub trait MftChunkSource: Send {
    fn stream_chunks(
        &mut self,
        resume_frn: u64,
        record_size: u32,
        should_pause: &AtomicBool,
        on_chunk: &mut dyn FnMut(u64, &[u8]) -> Result<(), VspError>,
    ) -> Result<MftStreamOutcome, VspError>;
}

/// Owned raw volume Win32 `HANDLE` closed via `CloseHandle`.
pub struct OwnedVolumeHandle(HANDLE);

// SAFETY: Exclusively owns a Win32 file/volume `HANDLE` and closes it once on Drop.
unsafe impl Send for OwnedVolumeHandle {}
unsafe impl Sync for OwnedVolumeHandle {}

impl OwnedVolumeHandle {
    /// Wraps an already-opened Win32 `HANDLE`.
    ///
    /// # Safety
    /// `handle` must be an owned valid Win32 handle.
    #[must_use]
    pub const unsafe fn from_raw(handle: HANDLE) -> Self {
        Self(handle)
    }

    #[must_use]
    pub const fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedVolumeHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` is an owned Win32 handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct PlannedRead {
    seq: usize,
    buf_idx: usize,
    disk_offset: u64,
    read_len: u32,
    valid_offset_in_buf: usize,
    valid_len: usize,
    first_valid_mft: u64,
    start_frn: u64,
    end_frn: u64,
}

/// Production Windows 11 `IoRing` `$MFT` extent streamer over a raw volume handle (`\\.\X:`).
pub struct IoRingRawVolumeSource {
    volume_handle: OwnedVolumeHandle,
    ioring: IoRingContext,
    extents: Vec<MftExtent>,
    cluster_size: u32,
    bytes_per_sector: u32,
    mft_valid_data_length: u64,
}

impl IoRingRawVolumeSource {
    /// Creates an `IoRingRawVolumeSource`, initializing the `IoRing`, `16 x 4 MB` buffer pool,
    /// and registering both buffers and `volume_handle`.
    pub fn new(
        volume_handle: OwnedVolumeHandle,
        extents: Vec<MftExtent>,
        cluster_size: u32,
        bytes_per_sector: u32,
        mft_valid_data_length: u64,
    ) -> Result<Self, VspError> {
        let ioring = IoRingContext::new(volume_handle.raw())?;
        Ok(Self {
            volume_handle,
            ioring,
            extents,
            cluster_size: cluster_size.max(512),
            bytes_per_sector: bytes_per_sector.max(512),
            mft_valid_data_length,
        })
    }

    #[must_use]
    pub const fn volume_handle(&self) -> HANDLE {
        self.volume_handle.raw()
    }
}

impl MftChunkSource for IoRingRawVolumeSource {
    fn stream_chunks(
        &mut self,
        resume_frn: u64,
        record_size: u32,
        should_pause: &AtomicBool,
        on_chunk: &mut dyn FnMut(u64, &[u8]) -> Result<(), VspError>,
    ) -> Result<MftStreamOutcome, VspError> {
        let rec_sz = u64::from(record_size.max(512));
        let cluster_sz = u64::from(self.cluster_size.max(512));
        let sector_sz = u64::from(self.bytes_per_sector.max(512));
        let resume_byte = resume_frn.saturating_mul(rec_sz);

        if resume_byte >= self.mft_valid_data_length || self.extents.is_empty() {
            return Ok(MftStreamOutcome {
                stopped_early: false,
                next_resume_frn: resume_frn,
            });
        }

        // Build sector-aligned read chunks (<= 4 MB) across all physical extents >= `resume_byte`.
        // Note: `MftExtent` spans with `lcn == SPARSE_LCN` or VCN gaps are skipped cleanly.
        let mut plan: VecDeque<PlannedRead> = VecDeque::new();
        let mut carry_state = CarryBuffer::new(rec_sz as usize);
        let mut next_seq = 0usize;
        let max_buf = self.ioring.buffer_pool().buffer_bytes();
        let raw_max_payload = max_buf.saturating_sub(sector_sz as usize);
        let max_payload = ((raw_max_payload / (rec_sz as usize)).max(1)) * (rec_sz as usize);

        for ext in &self.extents {
            if ext.cluster_count == 0 || ext.lcn == SPARSE_LCN {
                continue;
            }
            let ext_mft_start = ext.vcn.saturating_mul(cluster_sz);
            if ext_mft_start >= self.mft_valid_data_length {
                break;
            }
            let ext_bytes = ext.cluster_count.saturating_mul(cluster_sz);
            let ext_mft_end = ext_mft_start
                .saturating_add(ext_bytes)
                .min(self.mft_valid_data_length);
            if ext_mft_end <= resume_byte {
                continue;
            }

            let want_start = ext_mft_start.max(resume_byte);
            // Align `want_start` down to a `sector_sz` boundary inside this extent.
            let rel_in_ext = want_start - ext_mft_start;
            let aligned_rel = (rel_in_ext / sector_sz) * sector_sz;
            let mut cursor_mft = ext_mft_start + aligned_rel;

            while cursor_mft < ext_mft_end {
                let remaining_valid = (ext_mft_end - cursor_mft) as usize;
                let chunk_valid = remaining_valid.min(max_payload);
                let aligned_read_len =
                    ((chunk_valid as u64 + sector_sz - 1) / sector_sz) * sector_sz;

                let rel_from_ext = cursor_mft - ext_mft_start;
                let disk_offset = ext
                    .lcn
                    .saturating_mul(cluster_sz)
                    .saturating_add(rel_from_ext);

                // Skip any records before `want_start` caused by sector align-down.
                let skip_prefix = (want_start.saturating_sub(cursor_mft)) as usize;
                let first_valid_mft = cursor_mft + skip_prefix as u64;
                let start_frn = first_valid_mft / rec_sz;
                let end_frn = (cursor_mft + chunk_valid as u64) / rec_sz;

                plan.push_back(PlannedRead {
                    seq: next_seq,
                    buf_idx: 0,
                    disk_offset,
                    read_len: aligned_read_len as u32,
                    valid_offset_in_buf: skip_prefix,
                    valid_len: chunk_valid.saturating_sub(skip_prefix),
                    first_valid_mft,
                    start_frn,
                    end_frn,
                });
                next_seq += 1;
                cursor_mft += chunk_valid as u64;
            }
        }

        if plan.is_empty() {
            return Ok(MftStreamOutcome {
                stopped_early: false,
                next_resume_frn: self.mft_valid_data_length / rec_sz,
            });
        }

        // Pipeline up to `IORING_BUFFER_COUNT` (16) async `IoRing` reads simultaneously, draining
        // completions in `seq` order so `next_resume_frn` advances monotonically.
        const PIPELINE_DEPTH: usize = IORING_BUFFER_COUNT;
        let mut free_bufs: Vec<usize> = (0..IORING_BUFFER_COUNT).rev().collect();
        let mut in_flight: [Option<PlannedRead>; IORING_BUFFER_COUNT] = [None; IORING_BUFFER_COUNT];
        let mut completed: [Option<PlannedRead>; IORING_BUFFER_COUNT] = [None; IORING_BUFFER_COUNT];
        let mut next_to_commit_seq = 0usize;
        let mut in_flight_count = 0usize;
        let mut last_committed_frn = resume_frn;
        let mut stopped_early = false;
        let mut first_err: Option<VspError> = None;

        loop {
            // 1. Submit as many reads as free buffers & pipeline allow (unless pausing/errored).
            if !should_pause.load(Ordering::Acquire) && first_err.is_none() {
                let mut queued_any = false;
                while in_flight_count < PIPELINE_DEPTH
                    && let (Some(buf_idx), Some(mut req)) = (free_bufs.pop(), plan.pop_front())
                {
                    req.buf_idx = buf_idx;
                    let slot = req.seq % IORING_BUFFER_COUNT;
                    if let Err(e) = self.ioring.queue_read(
                        buf_idx,
                        req.read_len,
                        req.disk_offset,
                        req.seq,
                    ) {
                        free_bufs.push(buf_idx);
                        first_err = Some(e);
                        break;
                    }
                    in_flight[slot] = Some(req);
                    in_flight_count += 1;
                    queued_any = true;
                }
                if queued_any {
                    self.ioring.submit_and_wait(0)?;
                }
            } else {
                stopped_early = should_pause.load(Ordering::Acquire);
            }

            if in_flight_count == 0 {
                break;
            }

            // 2. Wait for at least 1 completion if none popped yet.
            let mut got_cqe = false;
            loop {
                match self.ioring.try_pop_completion()? {
                    Some(cqe) => {
                        got_cqe = true;
                        let seq = cqe.user_data;
                        let slot = seq % IORING_BUFFER_COUNT;
                        if let Some(req) = in_flight[slot].take() {
                            in_flight_count -= 1;
                            if cqe.result_code.is_err() && first_err.is_none() {
                                first_err = Some(hr_err("IoRingReadFile CQE", cqe.result_code));
                            }
                            completed[slot] = Some(req);
                        }
                    }
                    None => {
                        if got_cqe {
                            break;
                        }
                        self.ioring.submit_and_wait(1)?;
                    }
                }
            }

            // 3. Deliver completed chunks in monotonic `seq` order.
            loop {
                let slot = next_to_commit_seq % IORING_BUFFER_COUNT;
                let Some(req) = completed[slot].take() else {
                    break;
                };
                if req.seq != next_to_commit_seq {
                    completed[slot] = Some(req);
                    break;
                }

                if first_err.is_none() && !should_pause.load(Ordering::Acquire) && req.valid_len > 0
                {
                    let raw = self
                        .ioring
                        .buffer_pool()
                        .slice(req.buf_idx, req.valid_offset_in_buf + req.valid_len);
                    let chunk = &raw[req.valid_offset_in_buf..];

                    if carry_state.is_empty()
                        && req.first_valid_mft.is_multiple_of(rec_sz)
                        && (chunk.len() as u64).is_multiple_of(rec_sz)
                    {
                        if let Err(e) = on_chunk(req.start_frn, chunk) {
                            first_err = Some(e);
                        } else {
                            last_committed_frn = req.end_frn;
                        }
                    } else if let Err(e) =
                        carry_state.emit_chunk(req.first_valid_mft, chunk, on_chunk)
                    {
                        first_err = Some(e);
                    } else {
                        last_committed_frn = req.end_frn;
                    }
                } else if should_pause.load(Ordering::Acquire) {
                    stopped_early = true;
                }

                free_bufs.push(req.buf_idx);
                next_to_commit_seq += 1;
            }

            if should_pause.load(Ordering::Acquire) {
                stopped_early = true;
                // Drain remaining in-flight operations cleanly before returning.
                while in_flight_count > 0 {
                    if let Some(cqe) = self.ioring.try_pop_completion()? {
                        let slot = cqe.user_data % IORING_BUFFER_COUNT;
                        if let Some(req) = in_flight[slot].take() {
                            in_flight_count -= 1;
                            free_bufs.push(req.buf_idx);
                        }
                    } else {
                        self.ioring.submit_and_wait(1)?;
                    }
                }
                break;
            }

            if first_err.is_some() || (plan.is_empty() && in_flight_count == 0) {
                break;
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }

        Ok(MftStreamOutcome {
            stopped_early,
            next_resume_frn: last_committed_frn,
        })
    }
}

struct CarryBuffer {
    buf: Vec<u8>,
    rec_sz: usize,
    carry_frn: Option<u64>,
    expected_next_mft_byte: Option<u64>,
}

impl CarryBuffer {
    fn new(rec_sz: usize) -> Self {
        Self {
            buf: Vec::with_capacity(rec_sz),
            rec_sz,
            carry_frn: None,
            expected_next_mft_byte: None,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    fn clear(&mut self) {
        self.buf.clear();
        self.carry_frn = None;
        self.expected_next_mft_byte = None;
    }

    fn emit_chunk(
        &mut self,
        first_valid_mft: u64,
        chunk: &[u8],
        on_chunk: &mut dyn FnMut(u64, &[u8]) -> Result<(), VspError>,
    ) -> Result<(), VspError> {
        let rec_sz_u64 = self.rec_sz as u64;
        let mut offset = 0usize;

        if !self.buf.is_empty() {
            if self.expected_next_mft_byte == Some(first_valid_mft)
                && let Some(c_frn) = self.carry_frn
            {
                let need = self.rec_sz.saturating_sub(self.buf.len());
                let take = need.min(chunk.len());
                self.buf.extend_from_slice(&chunk[..take]);
                offset = take;
                if self.buf.len() == self.rec_sz {
                    on_chunk(c_frn, self.buf.as_slice())?;
                    self.clear();
                } else {
                    self.expected_next_mft_byte = Some(first_valid_mft + take as u64);
                    return Ok(());
                }
            } else {
                // Sparse gap or discontinuity before completing partial record: discard stale tail.
                self.clear();
            }
        }

        let cur_mft = first_valid_mft + offset as u64;
        // Skip any leading sub-record fragment if an extent ever started mid-record.
        let misalign = (cur_mft % rec_sz_u64) as usize;
        if misalign != 0 {
            let skip = (self.rec_sz - misalign).min(chunk.len() - offset);
            offset += skip;
        }

        let aligned_mft = first_valid_mft + offset as u64;
        let cur_frn = aligned_mft / rec_sz_u64;
        let rem = chunk.len() - offset;
        let aligned_rem = (rem / self.rec_sz) * self.rec_sz;
        if aligned_rem > 0 {
            on_chunk(cur_frn, &chunk[offset..offset + aligned_rem])?;
        }

        let tail = rem - aligned_rem;
        if tail > 0 {
            let tail_frn = cur_frn + (aligned_rem / self.rec_sz) as u64;
            self.buf
                .extend_from_slice(&chunk[offset + aligned_rem..]);
            self.carry_frn = Some(tail_frn);
            self.expected_next_mft_byte = Some(first_valid_mft + chunk.len() as u64);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Synthetic In-Memory `MftChunkSource` (Non-Elevated Unit/Integration Tests)
// ---------------------------------------------------------------------------

/// Synthetic in-memory `$MFT` stream source feeding chunks (up to 4 MB) through the exact
/// same `MftChunkSource` interface used by `IoRingRawVolumeSource`.
pub struct SyntheticMftSource {
    extents: Vec<(u64, Vec<u8>)>, // (start_frn, raw_records_bytes)
    chunk_bytes: usize,
}

impl SyntheticMftSource {
    /// Creates a contiguous synthetic MFT stream starting at FRN `0`.
    #[must_use]
    pub fn new(mft_bytes: Vec<u8>) -> Self {
        Self {
            extents: vec![(0, mft_bytes)],
            chunk_bytes: IORING_BUFFER_BYTES,
        }
    }

    /// Creates a synthetic MFT stream with explicit chunk granularity (e.g. for testing pause
    /// between multi-batch chunks without allocating 64 MB).
    #[must_use]
    pub fn with_chunk_size(mft_bytes: Vec<u8>, chunk_bytes: usize) -> Self {
        Self {
            extents: vec![(0, mft_bytes)],
            chunk_bytes: chunk_bytes.max(1024),
        }
    }

    /// Creates a fragmented/sparse synthetic MFT stream with explicit `(start_frn, bytes)` extents.
    #[must_use]
    pub fn from_sparse_extents(extents: Vec<(u64, Vec<u8>)>, chunk_bytes: usize) -> Self {
        Self {
            extents,
            chunk_bytes: chunk_bytes.max(1024),
        }
    }
}

impl MftChunkSource for SyntheticMftSource {
    fn stream_chunks(
        &mut self,
        resume_frn: u64,
        record_size: u32,
        should_pause: &AtomicBool,
        on_chunk: &mut dyn FnMut(u64, &[u8]) -> Result<(), VspError>,
    ) -> Result<MftStreamOutcome, VspError> {
        let rec_sz = (record_size as usize).max(512);
        let step = ((self.chunk_bytes / rec_sz).max(1)) * rec_sz;
        let mut cursor_frn = resume_frn;

        for (ext_start_frn, data) in &self.extents {
            let ext_records = (data.len() / rec_sz) as u64;
            let ext_end_frn = ext_start_frn.saturating_add(ext_records);
            if ext_end_frn <= cursor_frn {
                continue;
            }
            let local_start_rec = cursor_frn.saturating_sub(*ext_start_frn) as usize;
            let mut byte_off = local_start_rec * rec_sz;
            let valid_len = (ext_records as usize) * rec_sz;

            while byte_off < valid_len {
                if should_pause.load(Ordering::Acquire) {
                    return Ok(MftStreamOutcome {
                        stopped_early: true,
                        next_resume_frn: cursor_frn,
                    });
                }
                let end = (byte_off + step).min(valid_len);
                let chunk_frn = *ext_start_frn + (byte_off / rec_sz) as u64;
                on_chunk(chunk_frn, &data[byte_off..end])?;
                let records_in_chunk = ((end - byte_off) / rec_sz) as u64;
                cursor_frn = chunk_frn + records_in_chunk;
                byte_off = end;
            }
        }

        Ok(MftStreamOutcome {
            stopped_early: false,
            next_resume_frn: cursor_frn,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, OPEN_EXISTING,
    };
    use windows::core::PCWSTR;

    #[test]
    fn ioring_pool_and_real_file_read_works_non_elevated() {
        // 1. Verify `IoRingBufferPool` allocates 16 x 4 MB page-aligned buffers cleanly.
        let pool = IoRingBufferPool::new().expect("VirtualAlloc 16 x 4 MB");
        let infos = pool.as_buffer_infos();
        assert_eq!(infos.len(), IORING_BUFFER_COUNT);
        for info in &infos {
            assert!(!info.address.is_null());
            assert_eq!(info.length as usize, IORING_BUFFER_BYTES);
            assert_eq!((info.address as usize) % 4096, 0);
        }
        drop(pool);

        // 2. Create a real temp file and read it back through Windows 11 `IoRingContext`!
        let temp_path = std::env::temp_dir().join(format!(
            "velospace_ioring_test_{}_{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut expected = vec![0u8; 8192];
        for (i, b) in expected.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        {
            let mut f = std::fs::File::create(&temp_path).unwrap();
            f.write_all(&expected).unwrap();
            f.sync_all().unwrap();
        }

        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = temp_path
            .as_os_str()
            .encode_wide()
            .chain(core::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated UTF-16 for an existing temp file.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                None,
            )
            .expect("open temp file for IoRing read")
        };
        let owned = OwnedVolumeHandle(handle);

        let mut ioring = IoRingContext::new(owned.raw()).expect("create IoRingContext");
        assert!(ioring.version_used() >= IORING_VERSION_1);
        ioring.queue_read(0, 8192, 0, 42).expect("queue_read");
        ioring.submit_and_wait(1).expect("submit_and_wait");
        let cqe = ioring
            .try_pop_completion()
            .expect("pop")
            .expect("CQE present");
        assert_eq!(cqe.user_data, 42);
        assert!(cqe.result_code.is_ok());
        assert_eq!(cqe.information, 8192);
        assert_eq!(ioring.buffer_pool().slice(0, 8192), expected.as_slice());

        drop(ioring);
        drop(owned);
        let _ = std::fs::remove_file(&temp_path);
    }

    #[test]
    fn carry_buffer_preserves_exact_frns_across_512b_split_boundaries() {
        // Simulate 4096 records of 1024 B split at `4095 * 1024 + 512 = 4_193_792` bytes.
        let rec_sz = 1024usize;
        let total_records = 4097usize;
        let split_byte = 4095 * rec_sz + 512;
        let mut full = vec![0u8; total_records * rec_sz];
        for frn in 0..total_records {
            let off = frn * rec_sz;
            full[off..off + 8].copy_from_slice(&(frn as u64).to_le_bytes());
        }

        let mut seen_frns = Vec::new();
        let mut carry = CarryBuffer::new(rec_sz);
        let mut collect = |start_frn: u64, bytes: &[u8]| -> Result<(), VspError> {
            assert_eq!(bytes.len() % rec_sz, 0);
            for (i, rec) in bytes.chunks_exact(rec_sz).enumerate() {
                let expected_frn = start_frn + i as u64;
                let tag = u64::from_le_bytes(rec[0..8].try_into().unwrap());
                assert_eq!(tag, expected_frn, "FRN mismatch at chunk start {start_frn}");
                seen_frns.push(expected_frn);
            }
            Ok(())
        };

        carry.emit_chunk(0, &full[..split_byte], &mut collect).unwrap();
        carry
            .emit_chunk(split_byte as u64, &full[split_byte..], &mut collect)
            .unwrap();

        let expected: Vec<u64> = (0..total_records as u64).collect();
        assert_eq!(seen_frns, expected);
    }
}
