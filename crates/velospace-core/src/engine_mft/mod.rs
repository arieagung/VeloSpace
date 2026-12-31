//! Engine A: Direct NTFS `$MFT` Streamer + Windows 11 `IoRing` registered-buffer async reads,
//! parallel MFT record parsing, incremental FRN tree linking, periodic partial aggregation,
//! cold-resume `frn_to_node` reconstruction, and `< 10 ms` fallback to Engine B.

pub mod ioring_reader;
pub mod record_parser;

use core::mem::size_of;
use core::sync::atomic::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_MORE_DATA, GENERIC_READ, GetLastError, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Ioctl::{
    FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_RETRIEVAL_POINTERS, FSCTL_QUERY_USN_JOURNAL,
    NTFS_VOLUME_DATA_BUFFER, RETRIEVAL_POINTERS_BUFFER, STARTING_VCN_INPUT_BUFFER,
    USN_JOURNAL_DATA_V0,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::PCWSTR;

use crate::engine_dir::{ENGINE_CTRL_STOP, EngineBContext};
use crate::privileges::{set_handle_io_priority, set_thread_eco_qos};
use crate::{
    ChunkedNodeArena, FileNode, NODE_FLAG_ANCESTOR_EXCLUDED, NODE_FLAG_DIR_SCANNED,
    NODE_FLAG_IS_CLOUD_ONLINE, NODE_FLAG_IS_DIR, NODE_FLAG_IS_EXCLUDED,
    NODE_FLAG_IS_HARDLINK_EXTRA, NODE_FLAG_IS_REPARSE_POINT, NODE_FLAG_IS_SYSTEM_PROTECTED,
    NODE_FLAG_PLACEHOLDER, NO_NODE, VSP_FLAG_NEEDS_PARENT_LINK_PASS, VspError, VspSessionFile,
};

pub use ioring_reader::{
    IORING_BUFFER_BYTES, IORING_BUFFER_COUNT, IoRingBufferPool, IoRingContext,
    IoRingRawVolumeSource, MftChunkSource, MftExtent, MftStreamOutcome, OwnedVolumeHandle,
    SPARSE_LCN, SyntheticMftSource,
};
pub use record_parser::{
    MftRecordScratch, ParsedFileNameLink, ParsedMftRecord, apply_usa_fixup,
    decode_ntfs_mapping_pairs, parse_mft_record, parse_mft_record_0_runlist,
    should_inherit_system_protected,
};

const PARTIAL_AGG_INTERVAL: Duration = Duration::from_millis(250);
const FRN_PAGE_SHIFT: usize = 16;
const FRN_PAGE_SIZE: usize = 1 << FRN_PAGE_SHIFT; // 65,536
const FRN_PAGE_MASK: u64 = (FRN_PAGE_SIZE as u64) - 1;
const FRN_DENSE_LIMIT: u64 = 16_777_216; // 16M FRNs in O(1) paged array; larger FRNs use overflow map

/// Probed NTFS volume parameters and initialized `$MFT` chunk stream.
pub struct EngineAVolumeProbe {
    pub source: Box<dyn MftChunkSource>,
    pub cluster_size_bytes: u32,
    pub mft_record_size_bytes: u32,
    pub mft_valid_data_length: u64,
    pub usn_journal_id: u64,
    pub last_recorded_usn: i64,
}

/// Strategy seam for opening a raw NTFS volume (`\\.\X:`) and probing `$MFT` extents.
///
/// Production uses [`Win32RawVolumeOpener`]; tests can inject [`FailingRawVolumeOpener`] or a
/// synthetic volume opener to verify `< 10 ms` Engine B fallback or synthetic Engine A runs.
pub trait RawVolumeOpener: Send + Sync {
    fn open_volume_for_mft(
        &self,
        root_path: &str,
        io_low_priority: bool,
    ) -> Result<EngineAVolumeProbe, VspError>;
}

/// Production raw NTFS volume opener (`\\.\X:` + `FSCTL_*` + `IoRingRawVolumeSource`).
#[derive(Copy, Clone, Debug, Default)]
pub struct Win32RawVolumeOpener;

impl RawVolumeOpener for Win32RawVolumeOpener {
    fn open_volume_for_mft(
        &self,
        root_path: &str,
        io_low_priority: bool,
    ) -> Result<EngineAVolumeProbe, VspError> {
        let drive_letter = extract_drive_letter(root_path).ok_or(VspError::InvalidArgument(
            "Engine A requires a local drive root (X:\\)",
        ))?;
        let volume_dev = format!(r"\\.\{drive_letter}:");
        let wide_vol = to_wide_null_str(&volume_dev);

        // SAFETY: `wide_vol` is NUL-terminated UTF-16 naming `\\.\X:`.
        let raw_handle = unsafe {
            CreateFileW(
                PCWSTR(wide_vol.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED,
                None,
            )
            .map_err(|e| VspError::Win32 {
                context: "CreateFileW(\\\\.\\X:)",
                code: e.code().0 as u32,
            })?
        };
        // SAFETY: `raw_handle` is a newly opened Win32 file handle owned exclusively here.
        let owned_vol = unsafe { OwnedVolumeHandle::from_raw(raw_handle) };

        if io_low_priority {
            let _ = set_handle_io_priority(owned_vol.raw(), true);
        }

        // 1. Query NTFS volume geometry (`BytesPerCluster`, `BytesPerFileRecordSegment`, `MftValidDataLength`, `MftStartLcn`).
        let ntfs_data = query_ntfs_volume_data(owned_vol.raw())?;
        let cluster_size = ntfs_data.BytesPerCluster.max(512);
        let bytes_per_sector = ntfs_data.BytesPerSector.max(512);
        let mft_record_size = ntfs_data.BytesPerFileRecordSegment.max(512);
        let mft_valid_data_length = u64::try_from(ntfs_data.MftValidDataLength).unwrap_or(0);
        let mft_start_lcn = u64::try_from(ntfs_data.MftStartLcn).unwrap_or(0);

        // 2. Query USN Journal BEFORE reading any MFT record.
        let (usn_journal_id, last_recorded_usn) =
            query_usn_journal_optional(owned_vol.raw()).unwrap_or((0, 0));

        // 3. Query `$MFT` retrieval pointers (`\\.\X:\$MFT`), falling back to MFT Record 0 runlist.
        let extents = match query_mft_retrieval_pointers(drive_letter) {
            Ok(ext) if !ext.is_empty() => ext,
            _ => read_and_parse_mft_record_0_extents(
                owned_vol.raw(),
                mft_start_lcn,
                cluster_size,
                bytes_per_sector,
                mft_record_size,
            )?,
        };

        let source = IoRingRawVolumeSource::new(
            owned_vol,
            extents,
            cluster_size,
            bytes_per_sector,
            mft_valid_data_length,
        )?;

        Ok(EngineAVolumeProbe {
            source: Box::new(source),
            cluster_size_bytes: cluster_size,
            mft_record_size_bytes: mft_record_size,
            mft_valid_data_length,
            usn_journal_id,
            last_recorded_usn,
        })
    }
}

/// Deterministic mock opener simulating raw volume open denial (`ERROR_ACCESS_DENIED`),
/// enabling non-elevated tests of Engine A -> Engine B `< 10 ms` fallback.
#[derive(Copy, Clone, Debug, Default)]
pub struct FailingRawVolumeOpener;

impl RawVolumeOpener for FailingRawVolumeOpener {
    fn open_volume_for_mft(
        &self,
        _root_path: &str,
        _io_low_priority: bool,
    ) -> Result<EngineAVolumeProbe, VspError> {
        Err(VspError::Win32 {
            context: "CreateFileW(\\\\.\\X:)",
            code: windows::Win32::Foundation::ERROR_ACCESS_DENIED.0,
        })
    }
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

fn device_io_control_overlapped(
    handle: HANDLE,
    ioctl_code: u32,
    in_buf: Option<&[u8]>,
    out_buf: &mut [u8],
    context: &'static str,
) -> Result<u32, VspError> {
    // SAFETY: Creating an unnamed auto-reset event for `OVERLAPPED` completion.
    let event = unsafe {
        CreateEventW(None, true, false, PCWSTR::null()).map_err(|e| VspError::Win32 {
            context: "CreateEventW(DeviceIoControl)",
            code: e.code().0 as u32,
        })?
    };
    // SAFETY: `event` is a valid newly created Win32 event handle owned exclusively by `_event_guard`.
    let _event_guard = unsafe { OwnedVolumeHandle::from_raw(event) };

    let mut ov = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut bytes_returned = 0u32;

    let in_ptr = in_buf.map(|b| b.as_ptr().cast());
    let in_len = in_buf.map_or(0, |b| b.len() as u32);

    // SAFETY: `handle`, `in_ptr`, `out_buf`, and `ov` are valid for the synchronous/overlapped call.
    let res = unsafe {
        DeviceIoControl(
            handle,
            ioctl_code,
            in_ptr,
            in_len,
            Some(out_buf.as_mut_ptr().cast()),
            out_buf.len() as u32,
            Some(&mut bytes_returned),
            Some(&mut ov),
        )
    };

    match res {
        Ok(()) => Ok(bytes_returned),
        Err(e) => {
            let code = e.code().0 as u32;
            // SAFETY: Called immediately after `DeviceIoControl` failed to read the Win32 error code.
            let win32_err = unsafe { GetLastError().0 };
            if win32_err == windows::Win32::Foundation::ERROR_IO_PENDING.0 {
                // SAFETY: Wait for the overlapped IOCTL to finish.
                unsafe {
                    GetOverlappedResult(handle, &ov, &mut bytes_returned, true).map_err(|ge| {
                        VspError::Win32 {
                            context,
                            code: ge.code().0 as u32,
                        }
                    })?;
                }
                Ok(bytes_returned)
            } else {
                Err(VspError::Win32 {
                    context,
                    code: if win32_err != 0 { win32_err } else { code },
                })
            }
        }
    }
}

fn query_ntfs_volume_data(vol_handle: HANDLE) -> Result<NTFS_VOLUME_DATA_BUFFER, VspError> {
    let mut buf = [0u8; size_of::<NTFS_VOLUME_DATA_BUFFER>()];
    device_io_control_overlapped(
        vol_handle,
        FSCTL_GET_NTFS_VOLUME_DATA,
        None,
        &mut buf,
        "FSCTL_GET_NTFS_VOLUME_DATA",
    )?;
    // SAFETY: `buf` has exact size of `NTFS_VOLUME_DATA_BUFFER` and all integer fields are valid.
    Ok(unsafe { core::ptr::read_unaligned(buf.as_ptr().cast::<NTFS_VOLUME_DATA_BUFFER>()) })
}

fn query_usn_journal_optional(vol_handle: HANDLE) -> Option<(u64, i64)> {
    let mut buf = [0u8; size_of::<USN_JOURNAL_DATA_V0>()];
    device_io_control_overlapped(
        vol_handle,
        FSCTL_QUERY_USN_JOURNAL,
        None,
        &mut buf,
        "FSCTL_QUERY_USN_JOURNAL",
    )
    .ok()?;
    // SAFETY: `buf` has exact size of `USN_JOURNAL_DATA_V0`.
    let usn = unsafe { core::ptr::read_unaligned(buf.as_ptr().cast::<USN_JOURNAL_DATA_V0>()) };
    Some((usn.UsnJournalID, usn.NextUsn))
}

fn query_mft_retrieval_pointers(drive_letter: char) -> Result<Vec<MftExtent>, VspError> {
    let mft_path = format!(r"\\.\{drive_letter}:\$MFT");
    let wide = to_wide_null_str(&mft_path);
    // SAFETY: `wide` is NUL-terminated UTF-16 for `\\.\X:\$MFT`.
    let mft_handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .map_err(|e| VspError::Win32 {
            context: "CreateFileW(\\\\.\\X:\\$MFT)",
            code: e.code().0 as u32,
        })?
    };
    // SAFETY: `mft_handle` is newly opened and owned here.
    let owned = unsafe { OwnedVolumeHandle::from_raw(mft_handle) };

    let mut extents = Vec::new();
    let mut starting_vcn: i64 = 0;
    let mut out_buf = vec![0u8; 64 * 1024];

    loop {
        let input = STARTING_VCN_INPUT_BUFFER {
            StartingVcn: starting_vcn,
        };
        // SAFETY: `input` is plain `i64` (`8` bytes).
        let in_bytes = unsafe {
            core::slice::from_raw_parts(
                (&raw const input).cast::<u8>(),
                size_of::<STARTING_VCN_INPUT_BUFFER>(),
            )
        };
        let mut bytes_returned = 0u32;
        // SAFETY: Synchronous `DeviceIoControl` on non-overlapped `$MFT` handle.
        let res = unsafe {
            DeviceIoControl(
                owned.raw(),
                FSCTL_GET_RETRIEVAL_POINTERS,
                Some(in_bytes.as_ptr().cast()),
                in_bytes.len() as u32,
                Some(out_buf.as_mut_ptr().cast()),
                out_buf.len() as u32,
                Some(&mut bytes_returned),
                None,
            )
        };

        let more_data = match res {
            Ok(()) => false,
            Err(e) => {
                // SAFETY: Check Win32 last error immediately after `DeviceIoControl`.
                let win32_err = unsafe { GetLastError().0 };
                if win32_err == ERROR_MORE_DATA.0 || e.code().0 as u32 == ERROR_MORE_DATA.0 {
                    true
                } else {
                    return Err(VspError::Win32 {
                        context: "FSCTL_GET_RETRIEVAL_POINTERS",
                        code: if win32_err != 0 {
                            win32_err
                        } else {
                            e.code().0 as u32
                        },
                    });
                }
            }
        };

        let header_size = size_of::<RETRIEVAL_POINTERS_BUFFER>() - 16; // ExtentCount (4) + pad (4) + StartingVcn (8) = 16
        if (bytes_returned as usize) < 16 {
            break;
        }
        let _ = header_size;
        // SAFETY: `out_buf` starts with `RETRIEVAL_POINTERS_BUFFER`.
        let extent_count = unsafe {
            core::ptr::read_unaligned(out_buf.as_ptr().cast::<u32>()) as usize
        };
        // SAFETY: `bytes_returned >= 16`, so `out_buf[8..16]` is in bounds for `StartingVcn`.
        let mut cur_vcn = unsafe {
            core::ptr::read_unaligned(out_buf.as_ptr().add(8).cast::<i64>())
        };
        let extents_base = 16usize;
        for i in 0..extent_count {
            let off = extents_base + i * 16;
            if off + 16 > bytes_returned as usize {
                break;
            }
            let next_vcn =
                i64::from_le_bytes(out_buf[off..off + 8].try_into().unwrap_or([0; 8]));
            let lcn_raw =
                i64::from_le_bytes(out_buf[off + 8..off + 16].try_into().unwrap_or([0; 8]));
            let cluster_count = u64::try_from(next_vcn.saturating_sub(cur_vcn)).unwrap_or(0);
            let lcn = if lcn_raw < 0 {
                SPARSE_LCN
            } else {
                lcn_raw as u64
            };
            extents.push(MftExtent {
                vcn: u64::try_from(cur_vcn).unwrap_or(0),
                lcn,
                cluster_count,
            });
            cur_vcn = next_vcn;
        }

        if !more_data || extent_count == 0 {
            break;
        }
        starting_vcn = cur_vcn;
    }

    Ok(extents)
}

fn read_and_parse_mft_record_0_extents(
    vol_handle: HANDLE,
    mft_start_lcn: u64,
    cluster_size: u32,
    bytes_per_sector: u32,
    mft_record_size: u32,
) -> Result<Vec<MftExtent>, VspError> {
    let rec_sz = mft_record_size.max(512) as usize;
    let sector_sz = bytes_per_sector.max(512) as usize;
    let read_len = rec_sz.div_ceil(sector_sz) * sector_sz;
    let disk_offset = mft_start_lcn.saturating_mul(u64::from(cluster_size));

    let mut aligned_buf = vec![0u8; read_len + sector_sz];
    let align_off = aligned_buf.as_ptr().align_offset(sector_sz);
    let slice = &mut aligned_buf[align_off..align_off + read_len];

    // SAFETY: `vol_handle` is opened with `FILE_FLAG_OVERLAPPED`; create event for `OVERLAPPED`.
    let event = unsafe {
        CreateEventW(None, true, false, PCWSTR::null()).map_err(|e| VspError::Win32 {
            context: "CreateEventW(MFT Record 0)",
            code: e.code().0 as u32,
        })?
    };
    // SAFETY: `event` is a valid newly created Win32 event handle owned exclusively by `_event_guard`.
    let _event_guard = unsafe { OwnedVolumeHandle::from_raw(event) };
    let mut ov = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    ov.Anonymous.Anonymous.Offset = disk_offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (disk_offset >> 32) as u32;

    let mut read_bytes = 0u32;
    // SAFETY: `slice` is sector-aligned and sized `read_len`.
    let res = unsafe {
        windows::Win32::Storage::FileSystem::ReadFile(
            vol_handle,
            Some(slice),
            Some(&mut read_bytes),
            Some(&mut ov),
        )
    };
    if let Err(e) = res {
        // SAFETY: Called immediately after `ReadFile` failed to read the Win32 error code.
        let win32_err = unsafe { GetLastError().0 };
        if win32_err == windows::Win32::Foundation::ERROR_IO_PENDING.0 {
            // SAFETY: Wait for the overlapped `ReadFile` on `vol_handle` into `slice` to complete.
            unsafe {
                GetOverlappedResult(vol_handle, &ov, &mut read_bytes, true).map_err(|ge| {
                    VspError::Win32 {
                        context: "GetOverlappedResult(MFT Record 0)",
                        code: ge.code().0 as u32,
                    }
                })?;
            }
        } else {
            return Err(VspError::Win32 {
                context: "ReadFile(MFT Record 0)",
                code: if win32_err != 0 {
                    win32_err
                } else {
                    e.code().0 as u32
                },
            });
        }
    }

    parse_mft_record_0_runlist(&slice[..rec_sz])
}

// ---------------------------------------------------------------------------
// O(1) Paged FRN -> `NodeIndex` Map (Cold-Resume Reconstructible)
// ---------------------------------------------------------------------------

/// Maps 48-bit NTFS MFT Record Numbers (`frn48`) to `NodeIndex` (`u32`) in $O(1)$ time.
pub struct FrnNodeMap {
    pages: Vec<Option<Box<[u32; FRN_PAGE_SIZE]>>>,
    overflow: HashMap<u64, u32>,
}

impl Default for FrnNodeMap {
    fn default() -> Self {
        Self::new()
    }
}

impl FrnNodeMap {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pages: Vec::new(),
            overflow: HashMap::new(),
        }
    }

    #[inline]
    #[must_use]
    pub fn get(&self, frn48: u64) -> u32 {
        let frn48 = frn48 & 0x0000_FFFF_FFFF_FFFF;
        if frn48 < FRN_DENSE_LIMIT {
            let page_idx = (frn48 >> FRN_PAGE_SHIFT) as usize;
            let slot = (frn48 & FRN_PAGE_MASK) as usize;
            self.pages
                .get(page_idx)
                .and_then(|p| p.as_ref())
                .map_or(NO_NODE, |page| page[slot])
        } else {
            self.overflow.get(&frn48).copied().unwrap_or(NO_NODE)
        }
    }

    #[inline]
    pub fn set(&mut self, frn48: u64, node_idx: u32) {
        let frn48 = frn48 & 0x0000_FFFF_FFFF_FFFF;
        if frn48 < FRN_DENSE_LIMIT {
            let page_idx = (frn48 >> FRN_PAGE_SHIFT) as usize;
            let slot = (frn48 & FRN_PAGE_MASK) as usize;
            if page_idx >= self.pages.len() {
                self.pages.resize_with(page_idx + 1, || None);
            }
            let page = self.pages[page_idx].get_or_insert_with(|| {
                // Allocate 256 KB page initialized to `NO_NODE` (`0xFFFF_FFFF`).
                vec![NO_NODE; FRN_PAGE_SIZE]
                    .into_boxed_slice()
                    .try_into()
                    .expect("exact FRN_PAGE_SIZE")
            });
            page[slot] = node_idx;
        } else {
            self.overflow.insert(frn48, node_idx);
        }
    }

    /// Reconstructs `frn_to_node` from `NodeArena[0..node_count]` on cold `.vsp` resume,
    /// ignoring `NODE_FLAG_IS_HARDLINK_EXTRA` for primary FRN ownership and always mapping FRN 5
    /// to `root_node_idx`.
    pub fn reconstruct_from_arena(&mut self, arena: &ChunkedNodeArena, root_node_idx: u32) {
        self.pages.clear();
        self.overflow.clear();
        if root_node_idx != NO_NODE {
            self.set(5, root_node_idx);
        }
        let count = arena.node_count();
        for idx in 0..count {
            if let Some(node) = arena.get(idx)
                && (node.flags & NODE_FLAG_IS_HARDLINK_EXTRA) == 0
            {
                let frn48 = node.file_id_64 & 0x0000_FFFF_FFFF_FFFF;
                if frn48 != 0 {
                    self.set(frn48, idx);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Engine A Runner (Parallel Parsing + Incremental Linking + Bottom-Up Pass)
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EngineARunOutcome {
    Completed,
    Paused,
    Stopped,
}

/// Runs Engine A `$MFT` streaming -> parallel record parsing -> incremental FRN linking ->
/// periodic partial aggregation -> final orphan attachment & bottom-up pass.
pub fn run_engine_a_stream(
    ctx: &Arc<EngineBContext>,
    mut source: Box<dyn MftChunkSource>,
    record_size: u32,
    resume_frn: u64,
    worker_count: usize,
) -> Result<EngineARunOutcome, VspError> {
    let rec_sz = (record_size as usize).clamp(512, 4096);
    let worker_count = worker_count.clamp(1, 16);

    let root_idx = ctx.vsp.header().root_node_idx;
    let mut frn_map = FrnNodeMap::new();
    frn_map.reconstruct_from_arena(ctx.vsp.node_arena(), root_idx);

    ctx.vsp.update_header(|h| {
        h.flags |= VSP_FLAG_NEEDS_PARENT_LINK_PASS;
    });

    // Per-worker reusable record batches (allocated once, `.clear()`ed between 4 MB chunks).
    let mut worker_batches: Vec<Vec<ParsedMftRecord>> =
        (0..worker_count).map(|_| Vec::with_capacity(512)).collect();
    let mut last_partial_agg = Instant::now();

    let stream_res = source.stream_chunks(resume_frn, rec_sz as u32, &ctx.pause_bool, &mut |chunk_start_frn, chunk_bytes| {
        let total_records = chunk_bytes.len() / rec_sz;
        if total_records == 0 {
            return Ok(());
        }

        // 1. Parse all MFT records in this 4 MB chunk in parallel across P-Core workers.
        let parse_err: parking_lot::Mutex<Option<VspError>> = parking_lot::Mutex::new(None);
        let records_per_worker = total_records.div_ceil(worker_count);

        std::thread::scope(|scope| {
            for (w_idx, batch) in worker_batches.iter_mut().enumerate() {
                let start_r = w_idx * records_per_worker;
                if start_r >= total_records {
                    batch.clear();
                    continue;
                }
                let end_r = ((w_idx + 1) * records_per_worker).min(total_records);
                let chunk_slice = &chunk_bytes[start_r * rec_sz..end_r * rec_sz];
                let w_start_frn = chunk_start_frn + start_r as u64;
                let vsp_ref = &ctx.vsp;
                let is_os_vol = ctx.is_os_volume;
                let err_ref = &parse_err;

                scope.spawn(move || {
                    let _ = set_thread_eco_qos(false);
                    batch.clear();
                    let mut scratch = MftRecordScratch::default();
                    let count = end_r - start_r;
                    for i in 0..count {
                        let frn = w_start_frn + i as u64;
                        if frn < resume_frn {
                            continue;
                        }
                        let raw = &chunk_slice[i * rec_sz..(i + 1) * rec_sz];
                        match parse_mft_record(raw, frn, is_os_vol, vsp_ref, &mut scratch) {
                            Ok(Some(parsed)) => batch.push(parsed),
                            Ok(None) => {}
                            Err(e) => {
                                *err_ref.lock() = Some(e);
                                return;
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = parse_err.into_inner() {
            return Err(err);
        }

        // 2. Acquire `tree_mutex` once for this 4 MB batch to link nodes & handle placeholders/extensions.
        {
            let guard = ctx.vsp.tree_lock();
            let ext_guard = ctx.ext_recorder.load();
            for batch in &worker_batches {
                for rec in batch {
                    apply_parsed_record_locked(
                        rec,
                        root_idx,
                        &mut frn_map,
                        ctx,
                        &*ext_guard.0,
                        &guard,
                    )?;
                }
            }
        }

        let next_cursor = chunk_start_frn + total_records as u64;
        ctx.vsp.update_header(|h| {
            h.mft_resume_record_cursor = next_cursor;
        });
        ctx.ui_tree_generation.fetch_add(1, Ordering::Release);

        // 3. Periodic (~250 ms) partial bottom-up aggregation while `NeedsParentLinkPass` is set.
        if last_partial_agg.elapsed() >= PARTIAL_AGG_INTERVAL {
            recompute_bottom_up_sums(&ctx.vsp, false);
            ctx.ui_tree_generation.fetch_add(1, Ordering::Release);
            last_partial_agg = Instant::now();
        }

        Ok(())
    })?;

    if stream_res.stopped_early {
        ctx.vsp.update_header(|h| {
            h.mft_resume_record_cursor = stream_res.next_resume_frn;
        });
        recompute_bottom_up_sums(&ctx.vsp, false);
        ctx.ui_tree_generation.fetch_add(1, Ordering::Release);

        let ctrl = ctx.control_signal.load(Ordering::Acquire);
        if ctrl == ENGINE_CTRL_STOP {
            return Ok(EngineARunOutcome::Stopped);
        }
        return Ok(EngineARunOutcome::Paused);
    }

    // Completion pass: attach any orphans, propagate inherited system flags, run final bottom-up pass,
    // and clear `VSP_FLAG_NEEDS_PARENT_LINK_PASS`.
    finalize_engine_a_tree(&ctx.vsp, root_idx);
    ctx.vsp.update_header(|h| {
        h.mft_resume_record_cursor = stream_res.next_resume_frn;
        h.flags &= !VSP_FLAG_NEEDS_PARENT_LINK_PASS;
    });
    ctx.ui_tree_generation.fetch_add(1, Ordering::Release);

    Ok(EngineARunOutcome::Completed)
}

fn ensure_parent_placeholder(
    parent_file_ref_64: u64,
    frn_map: &mut FrnNodeMap,
    vsp: &VspSessionFile,
) -> Result<u32, VspError> {
    let parent_frn48 = parent_file_ref_64 & 0x0000_FFFF_FFFF_FFFF;
    let existing = frn_map.get(parent_frn48);
    if existing != NO_NODE {
        return Ok(existing);
    }

    let mut placeholder = FileNode::new_empty();
    placeholder.flags = NODE_FLAG_IS_DIR | NODE_FLAG_PLACEHOLDER;
    placeholder.file_id_64 = parent_file_ref_64;
    placeholder.parent_idx = NO_NODE;
    let idx = vsp.alloc_node(placeholder)?;
    frn_map.set(parent_frn48, idx);
    Ok(idx)
}

fn link_child_to_parent(
    child_idx: u32,
    parent_idx: u32,
    arena: &ChunkedNodeArena,
    guard: &parking_lot::MutexGuard<'_, ()>,
) {
    if child_idx == NO_NODE || parent_idx == NO_NODE || child_idx == parent_idx {
        return;
    }
    let (old_first, parent_excluded) = arena
        .with_node_mut(parent_idx, guard, |p| {
            let old = p.first_child_idx;
            p.first_child_idx = child_idx;
            (old, p.is_excluded())
        })
        .unwrap_or((NO_NODE, false));

    arena.with_node_mut(child_idx, guard, |c| {
        c.parent_idx = parent_idx;
        c.next_sibling_idx = old_first;
        if parent_excluded && (c.flags & NODE_FLAG_IS_EXCLUDED) == 0 {
            c.flags |= NODE_FLAG_ANCESTOR_EXCLUDED;
        }
    });
}

fn apply_parsed_record_locked(
    rec: &ParsedMftRecord,
    root_idx: u32,
    frn_map: &mut FrnNodeMap,
    ctx: &EngineBContext,
    ext_recorder: &dyn crate::engine_dir::ExtRecorder,
    guard: &parking_lot::MutexGuard<'_, ()>,
) -> Result<(), VspError> {
    let arena = ctx.vsp.node_arena();
    let pool = ctx.vsp.string_pool();

    // 1. Extension Segment (`base_frn48 != 0`): merge `$DATA` / reparse / extra `$FILE_NAME` into base node.
    if rec.is_extension() {
        let base_idx = match frn_map.get(rec.base_frn48) {
            NO_NODE => {
                let mut placeholder = FileNode::new_empty();
                placeholder.file_id_64 = rec.base_file_ref_64;
                placeholder.flags = NODE_FLAG_PLACEHOLDER;
                let idx = ctx.vsp.alloc_node(placeholder)?;
                frn_map.set(rec.base_frn48, idx);
                idx
            }
            existing => existing,
        };

        let mut base_name_info = None;
        arena.with_node_mut(base_idx, guard, |base| {
            let old_alloc = base.allocated_size;
            base.logical_size = base.logical_size.saturating_add(rec.logical_size);
            if rec.is_cloud_unhydrated || (base.flags & NODE_FLAG_IS_CLOUD_ONLINE) != 0 {
                base.allocated_size = 0;
                base.flags |= NODE_FLAG_IS_CLOUD_ONLINE;
            } else {
                base.allocated_size = base.allocated_size.saturating_add(rec.allocated_size);
            }
            base.flags |= rec.node_flags & (NODE_FLAG_IS_REPARSE_POINT | NODE_FLAG_IS_CLOUD_ONLINE);
            if (base.flags & NODE_FLAG_PLACEHOLDER) == 0 && !base.is_dir() && base.name_len > 0 {
                let delta_alloc = base.allocated_size.saturating_sub(old_alloc);
                base_name_info = Some((base.name_offset, base.name_len, delta_alloc));
            }
        });
        if let Some((n_off, n_len, delta_alloc)) = base_name_info {
            let b_name = pool.get_bytes(n_off, n_len).unwrap_or(&[]);
            let _ = ext_recorder.intern_and_record(b_name, delta_alloc, rec.logical_size);
        }

        // Any non-DOS `$FILE_NAME` in an extension record is an extra hardlink (`allocated_size = 0`).
        for i in 0..(rec.link_count as usize) {
            let link = rec.links[i];
            let p_frn48 = link.parent_frn48();
            let parent_idx = if p_frn48 == rec.base_frn48 {
                root_idx
            } else {
                ensure_parent_placeholder(link.parent_file_ref_64, frn_map, &ctx.vsp)?
            };
            let name_bytes = pool.get_bytes(link.name_offset, link.name_len).unwrap_or(&[]);
            let ext_id = if rec.is_dir {
                0
            } else {
                ext_recorder.intern_and_record(name_bytes, 0, rec.logical_size)
            };
            let mut hl = FileNode::new_empty();
            hl.logical_size = rec.logical_size;
            hl.allocated_size = 0;
            hl.name_offset = link.name_offset;
            hl.name_len = link.name_len;
            hl.ext_id = ext_id;
            hl.mtime_unix_sec = rec.mtime_unix_sec;
            hl.file_id_64 = rec.base_file_ref_64;
            hl.flags = (rec.node_flags & !NODE_FLAG_IS_DIR) | NODE_FLAG_IS_HARDLINK_EXTRA;
            if link.is_system_name_hint {
                hl.flags |= NODE_FLAG_IS_SYSTEM_PROTECTED;
            }
            let hl_idx = ctx.vsp.alloc_node(hl)?;
            link_child_to_parent(hl_idx, parent_idx, arena, guard);
            ctx.scanned_files.fetch_add(1, Ordering::Relaxed);
        }

        return Ok(());
    }

    // 2. Root directory FRN `5` (`\`): maps to `root_node_idx = 0` (`parent_idx = NO_NODE`).
    if rec.frn48 == 5 {
        let was_scanned = arena
            .with_node_mut(root_idx, guard, |root| {
                let prev = (root.flags & NODE_FLAG_DIR_SCANNED) != 0;
                root.parent_idx = NO_NODE;
                root.mtime_unix_sec = rec.mtime_unix_sec;
                root.file_id_64 = rec.file_ref_64;
                root.flags = (root.flags & !NODE_FLAG_PLACEHOLDER)
                    | NODE_FLAG_IS_DIR
                    | NODE_FLAG_DIR_SCANNED
                    | (rec.node_flags & NODE_FLAG_IS_CLOUD_ONLINE);
                prev
            })
            .unwrap_or(true);
        if !was_scanned {
            ctx.scanned_dirs.fetch_add(1, Ordering::Relaxed);
        }
        return Ok(());
    }

    if rec.link_count == 0 {
        return Ok(());
    }

    // 3. Base record (`rec.frn48 != 5`) primary link (`links[0]`).
    let primary = rec.links[0];
    let primary_parent_frn48 = primary.parent_frn48();
    let parent_idx = if primary_parent_frn48 == rec.frn48 {
        NO_NODE
    } else {
        ensure_parent_placeholder(primary.parent_file_ref_64, frn_map, &ctx.vsp)?
    };

    let name_bytes = pool
        .get_bytes(primary.name_offset, primary.name_len)
        .unwrap_or(&[]);

    let existing_idx = frn_map.get(rec.frn48);
    if existing_idx != NO_NODE {
        // Populate existing placeholder (from a child's `parent_frn` or an earlier extension record) in-place.
        let mut needs_link = false;
        let mut newly_counted = false;
        let (prev_alloc, prev_logical) = arena
            .read_node(existing_idx)
            .map_or((0, 0), |n| (n.allocated_size, n.logical_size));
        let combined_alloc = if rec.is_cloud_unhydrated {
            0
        } else {
            prev_alloc.saturating_add(rec.allocated_size)
        };
        let combined_logical = prev_logical.saturating_add(rec.logical_size);
        let ext_id = if rec.is_dir {
            0
        } else {
            ext_recorder.intern_and_record(name_bytes, combined_alloc, combined_logical)
        };

        arena.with_node_mut(existing_idx, guard, |node| {
            let was_placeholder = (node.flags & NODE_FLAG_PLACEHOLDER) != 0;
            if was_placeholder {
                newly_counted = true;
            }
            if node.parent_idx == NO_NODE && parent_idx != NO_NODE && existing_idx != root_idx {
                needs_link = true;
            }

            if rec.is_dir {
                node.logical_size = 0;
                node.allocated_size = 0;
            } else {
                node.logical_size = node.logical_size.saturating_add(rec.logical_size);
                if rec.is_cloud_unhydrated || (node.flags & NODE_FLAG_IS_CLOUD_ONLINE) != 0 {
                    node.allocated_size = 0;
                    node.flags |= NODE_FLAG_IS_CLOUD_ONLINE;
                } else {
                    node.allocated_size = node.allocated_size.saturating_add(rec.allocated_size);
                }
            }

            node.name_offset = primary.name_offset;
            node.name_len = primary.name_len;
            node.ext_id = ext_id;
            node.mtime_unix_sec = rec.mtime_unix_sec;
            node.file_id_64 = rec.file_ref_64;
            node.flags = (node.flags & !NODE_FLAG_PLACEHOLDER) | rec.node_flags;
            if rec.is_dir {
                node.flags |= NODE_FLAG_IS_DIR | NODE_FLAG_DIR_SCANNED;
            }
        });

        if needs_link {
            link_child_to_parent(existing_idx, parent_idx, arena, guard);
        }
        if newly_counted {
            if rec.is_dir {
                ctx.scanned_dirs.fetch_add(1, Ordering::Relaxed);
            } else {
                ctx.scanned_files.fetch_add(1, Ordering::Relaxed);
            }
        }
    } else {
        let ext_id = if rec.is_dir {
            0
        } else {
            ext_recorder.intern_and_record(name_bytes, rec.allocated_size, rec.logical_size)
        };
        let mut node = FileNode::new_empty();
        if !rec.is_dir {
            node.logical_size = rec.logical_size;
            node.allocated_size = rec.allocated_size;
        }
        node.name_offset = primary.name_offset;
        node.name_len = primary.name_len;
        node.ext_id = ext_id;
        node.mtime_unix_sec = rec.mtime_unix_sec;
        node.file_id_64 = rec.file_ref_64;
        node.flags = rec.node_flags;
        if rec.is_dir {
            node.flags |= NODE_FLAG_IS_DIR | NODE_FLAG_DIR_SCANNED;
        }

        let new_idx = ctx.vsp.alloc_node(node)?;
        frn_map.set(rec.frn48, new_idx);
        if parent_idx != NO_NODE {
            link_child_to_parent(new_idx, parent_idx, arena, guard);
        }
        if rec.is_dir {
            ctx.scanned_dirs.fetch_add(1, Ordering::Relaxed);
        } else {
            ctx.scanned_files.fetch_add(1, Ordering::Relaxed);
        }
    }

    // 4. Extra non-DOS hardlinks (`k >= 1`) on this record: `NODE_FLAG_IS_HARDLINK_EXTRA`, `allocated_size = 0`.
    for i in 1..(rec.link_count as usize) {
        let extra = rec.links[i];
        let extra_parent_idx = if extra.parent_frn48() == rec.frn48 {
            NO_NODE
        } else {
            ensure_parent_placeholder(extra.parent_file_ref_64, frn_map, &ctx.vsp)?
        };
        let extra_name = pool
            .get_bytes(extra.name_offset, extra.name_len)
            .unwrap_or(&[]);
        let extra_ext_id = if rec.is_dir {
            0
        } else {
            ext_recorder.intern_and_record(extra_name, 0, rec.logical_size)
        };

        let mut hl = FileNode::new_empty();
        hl.logical_size = rec.logical_size;
        hl.allocated_size = 0;
        hl.name_offset = extra.name_offset;
        hl.name_len = extra.name_len;
        hl.ext_id = extra_ext_id;
        hl.mtime_unix_sec = rec.mtime_unix_sec;
        hl.file_id_64 = rec.file_ref_64;
        hl.flags = (rec.node_flags & !NODE_FLAG_IS_DIR) | NODE_FLAG_IS_HARDLINK_EXTRA;
        if extra.is_system_name_hint {
            hl.flags |= NODE_FLAG_IS_SYSTEM_PROTECTED;
        }

        let hl_idx = ctx.vsp.alloc_node(hl)?;
        if extra_parent_idx != NO_NODE {
            link_child_to_parent(hl_idx, extra_parent_idx, arena, guard);
        }
        ctx.scanned_files.fetch_add(1, Ordering::Relaxed);
    }

    Ok(())
}

/// Recomputes iterative bottom-up directory sums (`logical_size`, `allocated_size`,
/// `descendant_files`, `descendant_dirs`) from `root_node_idx` under `tree_mutex`, respecting
/// `NODE_FLAG_IS_EXCLUDED | NODE_FLAG_ANCESTOR_EXCLUDED`.
pub fn recompute_bottom_up_sums(vsp: &VspSessionFile, propagate_system_flags: bool) {
    let guard = vsp.tree_lock();
    recompute_bottom_up_sums_locked(vsp, propagate_system_flags, &guard);
}

fn recompute_bottom_up_sums_locked(
    vsp: &VspSessionFile,
    propagate_system_flags: bool,
    guard: &parking_lot::MutexGuard<'_, ()>,
) {
    let arena = vsp.node_arena();
    let pool = vsp.string_pool();
    let root_idx = vsp.header().root_node_idx;
    let node_count = arena.node_count() as usize;
    if root_idx == NO_NODE || node_count == 0 || arena.get(root_idx).is_none() {
        return;
    }

    // Build top-down BFS order from `root_idx` without recursion (immune to deep-tree stack overflow).
    let mut order: Vec<u32> = Vec::with_capacity(node_count.min(1_048_576));
    let mut visited = vec![false; node_count];
    order.push(root_idx);
    if (root_idx as usize) < visited.len() {
        visited[root_idx as usize] = true;
    }

    let mut head = 0usize;
    while head < order.len() {
        let u = order[head];
        head += 1;

        let Some(u_node) = arena.read_node(u) else {
            continue;
        };
        let u_name = pool.get_bytes(u_node.name_offset, u_node.name_len).unwrap_or(&[]);

        if u_node.is_dir() {
            arena.with_node_mut(u, guard, |n| {
                n.logical_size = 0;
                n.allocated_size = 0;
                n.descendant_files = 0;
                n.descendant_dirs = 0;
            });
        }

        let mut child = u_node.first_child_idx;
        while child != NO_NODE {
            let c_usize = child as usize;
            if c_usize >= node_count || visited[c_usize] {
                break;
            }
            visited[c_usize] = true;

            if propagate_system_flags
                && u != root_idx
                && let Some(c_node) = arena.get(child)
            {
                let c_name = pool.get_bytes(c_node.name_offset, c_node.name_len).unwrap_or(&[]);
                if should_inherit_system_protected(u_name, u_node.flags, c_name) {
                    arena.with_node_mut(child, guard, |cn| {
                        cn.flags |= NODE_FLAG_IS_SYSTEM_PROTECTED;
                    });
                }
            }

            order.push(child);
            child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
        }
    }

    // Bottom-up accumulation in reverse BFS order.
    let mut excluded_bytes_sum = 0u64;
    for &u in order.iter().skip(1).rev() {
        let Some(u_node) = arena.read_node(u) else {
            continue;
        };
        if (u_node.flags & NODE_FLAG_IS_EXCLUDED) != 0 {
            excluded_bytes_sum = excluded_bytes_sum.saturating_add(u_node.allocated_size);
            continue;
        }
        let p = u_node.parent_idx;
        if p == NO_NODE || p == u {
            continue;
        }

        arena.with_node_mut(p, guard, |parent| {
            parent.logical_size = parent.logical_size.saturating_add(u_node.logical_size);
            parent.allocated_size = parent.allocated_size.saturating_add(u_node.allocated_size);
            if u_node.is_dir() {
                parent.descendant_files =
                    parent.descendant_files.saturating_add(u_node.descendant_files);
                parent.descendant_dirs = parent
                    .descendant_dirs
                    .saturating_add(u_node.descendant_dirs.saturating_add(1));
            } else {
                parent.descendant_files = parent.descendant_files.saturating_add(1);
            }
        });
    }
    vsp.update_header(|h| {
        h.excluded_total_bytes = excluded_bytes_sum;
    });
}

/// Attaches any non-empty orphaned nodes (`parent_idx == NO_NODE` and `idx != root_idx`) to
/// `root_idx` before performing the final system-flag inheritance & bottom-up aggregation pass.
pub fn finalize_engine_a_tree(vsp: &VspSessionFile, root_idx: u32) {
    let guard = vsp.tree_lock();
    let arena = vsp.node_arena();
    let count = arena.node_count();

    if root_idx != NO_NODE && arena.get(root_idx).is_some() {
        let mut orphan_name_cache: Option<(u32, u16)> = None;
        for idx in 0..count {
            if idx == root_idx {
                continue;
            }
            let Some(node) = arena.read_node(idx) else {
                continue;
            };
            if node.parent_idx == NO_NODE
                && (node.first_child_idx != NO_NODE
                    || node.logical_size > 0
                    || node.allocated_size > 0)
            {
                if node.name_len == 0 {
                    let (off, len) = match orphan_name_cache {
                        Some(pair) => pair,
                        None => {
                            let off = vsp.alloc_str("$Orphan").unwrap_or(0);
                            let pair = (off, 7u16);
                            orphan_name_cache = Some(pair);
                            pair
                        }
                    };
                    arena.with_node_mut(idx, &guard, |n| {
                        n.name_offset = off;
                        n.name_len = len;
                    });
                }
                link_child_to_parent(idx, root_idx, arena, &guard);
            }
        }
    }

    recompute_bottom_up_sums_locked(vsp, true, &guard);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_dir::cloud_reparse::{
        IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_WOF,
    };
    use crate::session::ScanSession;
    use crate::{
        ACTIVE_ENGINE_DIR_TRAVERSAL, ACTIVE_ENGINE_RAW_MFT, SESSION_STATE_COMPLETED,
        SESSION_STATE_PAUSED_CLEAN, WarningCode,
    };
    use core::sync::atomic::AtomicBool;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
    };

    fn make_si_attr(file_attrs: u32) -> Vec<u8> {
        let mut si = vec![0u8; 72];
        si[0..4].copy_from_slice(&0x10u32.to_le_bytes());
        si[4..8].copy_from_slice(&72u32.to_le_bytes());
        si[16..20].copy_from_slice(&48u32.to_le_bytes());
        si[20..22].copy_from_slice(&24u16.to_le_bytes());
        si[24 + 0x20..24 + 0x24].copy_from_slice(&file_attrs.to_le_bytes());
        si
    }

    fn make_fn_attr(parent_ref: u64, namespace: u8, name: &str) -> Vec<u8> {
        let u16s: Vec<u16> = name.encode_utf16().collect();
        let val_len = 0x42 + u16s.len() * 2;
        let attr_len = (24 + val_len + 7) & !7;
        let mut attr = vec![0u8; attr_len];
        attr[0..4].copy_from_slice(&0x30u32.to_le_bytes());
        attr[4..8].copy_from_slice(&(attr_len as u32).to_le_bytes());
        attr[16..20].copy_from_slice(&(val_len as u32).to_le_bytes());
        attr[20..22].copy_from_slice(&24u16.to_le_bytes());
        attr[24..32].copy_from_slice(&parent_ref.to_le_bytes());
        attr[24 + 0x40] = u16s.len() as u8;
        attr[24 + 0x41] = namespace;
        for (i, ch) in u16s.iter().enumerate() {
            attr[24 + 0x42 + i * 2..24 + 0x44 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }
        attr
    }

    fn make_resident_data_attr(name: &str, data_len: u32) -> Vec<u8> {
        let u16s: Vec<u16> = name.encode_utf16().collect();
        let name_off = 24usize;
        let val_off = (name_off + u16s.len() * 2 + 7) & !7;
        let attr_len = (val_off + data_len as usize + 7) & !7;
        let mut attr = vec![0u8; attr_len];
        attr[0..4].copy_from_slice(&0x80u32.to_le_bytes());
        attr[4..8].copy_from_slice(&(attr_len as u32).to_le_bytes());
        attr[9] = u16s.len() as u8;
        attr[10..12].copy_from_slice(&(name_off as u16).to_le_bytes());
        attr[16..20].copy_from_slice(&data_len.to_le_bytes());
        attr[20..22].copy_from_slice(&(val_off as u16).to_le_bytes());
        for (i, ch) in u16s.iter().enumerate() {
            attr[name_off + i * 2..name_off + 2 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }
        attr
    }

    fn make_nonres_data_attr(
        name: &str,
        lowest_vcn: u64,
        data_size: u64,
        alloc_size: u64,
        compressed_size: Option<u64>,
    ) -> Vec<u8> {
        let u16s: Vec<u16> = name.encode_utf16().collect();
        let hdr_sz = if compressed_size.is_some() { 0x48usize } else { 0x40usize };
        let name_off = hdr_sz;
        let map_off = (name_off + u16s.len() * 2 + 7) & !7;
        let attr_len = (map_off + 8) & !7;
        let mut attr = vec![0u8; attr_len];
        attr[0..4].copy_from_slice(&0x80u32.to_le_bytes());
        attr[4..8].copy_from_slice(&(attr_len as u32).to_le_bytes());
        attr[8] = 1;
        attr[9] = u16s.len() as u8;
        attr[10..12].copy_from_slice(&(name_off as u16).to_le_bytes());
        attr[0x10..0x18].copy_from_slice(&lowest_vcn.to_le_bytes());
        attr[0x20..0x22].copy_from_slice(&(map_off as u16).to_le_bytes());
        attr[0x28..0x30].copy_from_slice(&alloc_size.to_le_bytes());
        attr[0x30..0x38].copy_from_slice(&data_size.to_le_bytes());
        if let Some(comp) = compressed_size {
            attr[0x22] = 4; // compression_unit
            attr[0x40..0x48].copy_from_slice(&comp.to_le_bytes());
        }
        for (i, ch) in u16s.iter().enumerate() {
            attr[name_off + i * 2..name_off + 2 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }
        attr
    }

    fn make_reparse_attr(tag: u32) -> Vec<u8> {
        let mut rp = vec![0u8; 32];
        rp[0..4].copy_from_slice(&0xC0u32.to_le_bytes());
        rp[4..8].copy_from_slice(&32u32.to_le_bytes());
        rp[16..20].copy_from_slice(&8u32.to_le_bytes());
        rp[20..22].copy_from_slice(&24u16.to_le_bytes());
        rp[24..28].copy_from_slice(&tag.to_le_bytes());
        rp
    }

    fn pack_mft_record(seq: u16, flags: u16, base_ref: u64, parts: &[Vec<u8>]) -> [u8; 1024] {
        let mut rec = [0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        rec[0x10..0x12].copy_from_slice(&seq.to_le_bytes());
        rec[0x14..0x16].copy_from_slice(&56u16.to_le_bytes());
        rec[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        let mut pos = 56usize;
        for p in parts {
            rec[pos..pos + p.len()].copy_from_slice(p);
            pos += p.len();
        }
        rec[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        pos += 4;
        rec[0x18..0x1C].copy_from_slice(&(pos as u32).to_le_bytes());
        rec[0x1C..0x20].copy_from_slice(&1024u32.to_le_bytes());
        rec[0x20..0x28].copy_from_slice(&base_ref.to_le_bytes());

        let usn: u16 = 0x5A5A;
        let t0 = [rec[510], rec[511]];
        let t1 = [rec[1022], rec[1023]];
        rec[48..50].copy_from_slice(&usn.to_le_bytes());
        rec[50..52].copy_from_slice(&t0);
        rec[52..54].copy_from_slice(&t1);
        rec[510..512].copy_from_slice(&usn.to_le_bytes());
        rec[1022..1024].copy_from_slice(&usn.to_le_bytes());
        rec
    }

    struct SyntheticOpener {
        mft_bytes: Vec<u8>,
        chunk_bytes: usize,
    }

    impl RawVolumeOpener for SyntheticOpener {
        fn open_volume_for_mft(
            &self,
            _root_path: &str,
            _io_low_priority: bool,
        ) -> Result<EngineAVolumeProbe, VspError> {
            Ok(EngineAVolumeProbe {
                source: Box::new(SyntheticMftSource::with_chunk_size(
                    self.mft_bytes.clone(),
                    self.chunk_bytes,
                )),
                cluster_size_bytes: 4096,
                mft_record_size_bytes: 1024,
                mft_valid_data_length: self.mft_bytes.len() as u64,
                usn_journal_id: 0xDEAD_BEEF,
                last_recorded_usn: 123_456,
            })
        }
    }

    #[test]
    fn engine_a_mock_fallback_completes_under_10ms() {
        // 1. Measure both mock opener and real Win32 `\\.\C:` probe fallback decision (< 10 ms).
        let t_mock = Instant::now();
        let mock_res = FailingRawVolumeOpener.open_volume_for_mft(r"C:\", false);
        let mock_elapsed = t_mock.elapsed();
        assert!(mock_res.is_err());
        assert!(
            mock_elapsed < Duration::from_millis(10),
            "mock raw volume probe fallback took {:?}",
            mock_elapsed
        );

        if !crate::privileges::is_elevated_with_backup_privilege() {
            let t_real = Instant::now();
            let real_res = Win32RawVolumeOpener.open_volume_for_mft(r"C:\", false);
            let real_elapsed = t_real.elapsed();
            assert!(real_res.is_err());
            assert!(
                real_elapsed < Duration::from_millis(10),
                "real non-elevated raw volume open fallback took {:?}",
                real_elapsed
            );
        }

        // 2. Verify end-to-end `ScanSession` transitions to Engine B with `WarningCode::EngineAFallback`.
        let base = std::env::temp_dir().join(format!("velospace_m3_fb_{}", std::process::id()));
        let tree = base.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("hello.txt"), b"hello world").unwrap();
        let vsp_path = base.join("fb.vsp");

        let session = ScanSession::start_with_vsp_and_mft_opener(
            &tree,
            &vsp_path,
            false,
            Arc::new(FailingRawVolumeOpener),
            true,
        )
        .expect("start with fallback");

        assert_eq!(session.last_warning(), WarningCode::EngineAFallback);
        session.wait_until_finished();
        let tel = session.telemetry();
        assert_eq!(tel.session_state, SESSION_STATE_COMPLETED);
        assert_eq!(tel.active_engine, ACTIVE_ENGINE_DIR_TRAVERSAL);
        assert_eq!(tel.scanned_files, 1);

        drop(session);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn engine_a_synthetic_stream_placeholders_extensions_and_cold_resume() {
        // Build 30 MFT records (0..30) testing:
        // - FRN 5: root
        // - FRN 10: extension arriving BEFORE base FRN 25 (adds +8192 alloc, +8192 logical)
        // - FRN 11: child of placeholder parent FRN 22 (arrives before FRN 22!)
        // - FRN 12: hardlinked file (DOS ignored, 2 Win32 links -> 1 primary + 1 extra with alloc=0)
        // - FRN 13: unhydrated cloud file (alloc = 0, NODE_FLAG_IS_CLOUD_ONLINE)
        // - FRN 14: junction dir (NODE_FLAG_IS_REPARSE_POINT, not WOF)
        // - FRN 15: resident file (logical = 64, alloc = 0)
        // - FRN 20: System Volume Information (NODE_FLAG_IS_SYSTEM_PROTECTED)
        // - FRN 21: Program Files -> FRN 22: WindowsApps (inherits NODE_FLAG_IS_SYSTEM_PROTECTED)
        // - FRN 25: base file for extension FRN 10 (adds +4096 alloc, +4096 logical -> total 12288)
        // - FRN 26: extension arriving AFTER base FRN 25 (adds +4096 alloc, +4096 logical -> total 16384)
        let mut records = vec![0u8; 30 * 1024];
        let mut put = |frn: usize, rec: [u8; 1024]| {
            records[frn * 1024..(frn + 1) * 1024].copy_from_slice(&rec);
        };

        put(5, pack_mft_record(5, 0x0003, 0, &[make_si_attr(0x10), make_fn_attr(5, 3, ".")]));
        // FRN 10: Extension before base FRN 25
        put(
            10,
            pack_mft_record(
                1,
                0x0001,
                (25u64) | (1u64 << 48),
                &[make_nonres_data_attr("", 0, 8192, 8192, None)],
            ),
        );
        // FRN 11: child of placeholder parent FRN 22 ("WindowsApps")
        put(
            11,
            pack_mft_record(
                1,
                0x0001,
                0,
                &[
                    make_si_attr(0),
                    make_fn_attr(22, 1, "appx.bin"),
                    make_nonres_data_attr("", 0, 4096, 4096, None),
                ],
            ),
        );
        // FRN 12: hardlinked + DOS short name ignored
        put(
            12,
            pack_mft_record(
                1,
                0x0001,
                0,
                &[
                    make_si_attr(0),
                    make_fn_attr(5, 2, "HL~1.BIN"),
                    make_fn_attr(5, 1, "hl_primary.bin"),
                    make_fn_attr(21, 1, "hl_extra.bin"),
                    make_nonres_data_attr("", 0, 10_000, 12_288, None),
                ],
            ),
        );
        // FRN 13: unhydrated cloud file
        put(
            13,
            pack_mft_record(
                1,
                0x0001,
                0,
                &[
                    make_si_attr(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0),
                    make_fn_attr(5, 1, "cloud.mkv"),
                    make_nonres_data_attr("", 0, 50_000, 65_536, None),
                ],
            ),
        );
        // FRN 14: directory junction
        put(
            14,
            pack_mft_record(
                1,
                0x0003,
                0,
                &[
                    make_si_attr(FILE_ATTRIBUTE_REPARSE_POINT.0),
                    make_fn_attr(5, 1, "junc_dir"),
                    make_reparse_attr(IO_REPARSE_TAG_MOUNT_POINT),
                ],
            ),
        );
        // FRN 15: resident file
        put(
            15,
            pack_mft_record(
                1,
                0x0001,
                0,
                &[
                    make_si_attr(0),
                    make_fn_attr(5, 1, "tiny.txt"),
                    make_resident_data_attr("", 64),
                ],
            ),
        );
        // FRN 20: System Volume Information + WOF file inside
        put(
            20,
            pack_mft_record(
                1,
                0x0003,
                0,
                &[
                    make_si_attr(FILE_ATTRIBUTE_SYSTEM.0),
                    make_fn_attr(5, 1, "System Volume Information"),
                ],
            ),
        );
        put(
            21,
            pack_mft_record(1, 0x0003, 0, &[make_si_attr(0), make_fn_attr(5, 1, "Program Files")]),
        );
        put(
            22,
            pack_mft_record(1, 0x0003, 0, &[make_si_attr(0), make_fn_attr(21, 1, "WindowsApps")]),
        );
        // FRN 25: Base file for extension FRN 10 & FRN 26
        put(
            25,
            pack_mft_record(
                1,
                0x0001,
                0,
                &[
                    make_si_attr(0),
                    make_fn_attr(5, 1, "split_big.dat"),
                    make_nonres_data_attr("", 0, 4096, 4096, None),
                ],
            ),
        );
        // FRN 26: Extension after base FRN 25
        put(
            26,
            pack_mft_record(
                1,
                0x0001,
                (25u64) | (1u64 << 48),
                &[make_nonres_data_attr("", 10, 9999, 9999, None), make_nonres_data_attr("ads", 0, 4096, 4096, None)],
            ),
        );
        // FRN 27: WOF file
        put(
            27,
            pack_mft_record(
                1,
                0x0001,
                0,
                &[
                    make_si_attr(FILE_ATTRIBUTE_REPARSE_POINT.0),
                    make_fn_attr(20, 1, "vss_wof.bin"),
                    make_nonres_data_attr("", 0, 80_000, 0, None),
                    make_nonres_data_attr("WofCompressedData", 0, 80_000, 65_536, Some(20_480)),
                    make_reparse_attr(IO_REPARSE_TAG_WOF),
                ],
            ),
        );

        let base = std::env::temp_dir().join(format!("velospace_m3_syn_{}", std::process::id()));
        let tree = base.join("root");
        std::fs::create_dir_all(&tree).unwrap();

        let opener = Arc::new(SyntheticOpener {
            mft_bytes: records,
            chunk_bytes: 16 * 1024, // 16 records in batch 1, 14 records in batch 2
        });

        // 1. Uninterrupted baseline run.
        let vsp_full = base.join("full.vsp");
        let s_full = ScanSession::start_with_vsp_and_mft_opener(
            &tree,
            &vsp_full,
            false,
            opener.clone(),
            true,
        )
        .expect("start synthetic Engine A");
        s_full.wait_until_finished();
        let full_tel = s_full.telemetry();
        let full_hash = s_full.tree_hash();

        assert_eq!(full_tel.session_state, SESSION_STATE_COMPLETED);
        assert_eq!(full_tel.active_engine, ACTIVE_ENGINE_RAW_MFT);
        // Expected allocated: FRN11(4096) + FRN12(12288) + FRN13(0) + FRN15(0) + FRN25+10+26(16384) + FRN27(20480) = 53248
        assert_eq!(full_tel.total_allocated_bytes, 53_248);
        // Expected logical: FRN11(4096) + FRN12_primary(10000) + FRN12_extra(10000) + FRN13(50000) + FRN15(64) + FRN25+10+26(16384) + FRN27(80000) = 170544
        assert_eq!(full_tel.total_logical_bytes, 170_544);
        assert_eq!(s_full.vsp().header().usn_journal_id, 0xDEAD_BEEF);
        assert_eq!(s_full.vsp().header().last_recorded_usn, 123_456);
        assert_eq!(
            s_full.vsp().header().flags & VSP_FLAG_NEEDS_PARENT_LINK_PASS,
            0
        );

        // Verify WindowsApps inherited NODE_FLAG_IS_SYSTEM_PROTECTED even though FRN 22 arrived after child FRN 11!
        let arena = s_full.vsp().node_arena();
        let pool = s_full.vsp().string_pool();
        let mut saw_windows_apps = false;
        let mut saw_wof = false;
        let mut saw_junction = false;
        for idx in 0..arena.node_count() {
            let n = arena.read_node(idx).unwrap();
            let name = pool.get_str(n.name_offset, n.name_len).unwrap_or("");
            assert_eq!(n.flags & NODE_FLAG_PLACEHOLDER, 0);
            if name == "WindowsApps" {
                saw_windows_apps = true;
                assert_ne!(n.flags & NODE_FLAG_IS_SYSTEM_PROTECTED, 0);
            }
            if name == "vss_wof.bin" {
                saw_wof = true;
                assert_eq!(n.flags & NODE_FLAG_IS_REPARSE_POINT, 0);
                assert_eq!(n.allocated_size, 20_480);
                assert_eq!(n.logical_size, 80_000);
            }
            if name == "junc_dir" {
                saw_junction = true;
                assert_ne!(n.flags & NODE_FLAG_IS_REPARSE_POINT, 0);
            }
        }
        assert!(saw_windows_apps && saw_wof && saw_junction);
        let full_serial = s_full.vsp().header().volume_serial_number;
        drop(s_full);

        // 2. Cold resume test: run batch 1 manually via `run_engine_a_stream` with pause after chunk 1,
        //    commit `PausedClean`, drop, then `open_and_resume_with_mft_opener` -> identical tree_hash!
        let vsp_resume = base.join("resume.vsp");
        {
            let vsp = Arc::new(
                VspSessionFile::create_new(&vsp_resume, &tree.to_string_lossy(), full_serial)
                    .unwrap(),
            );
            let mut root = FileNode::new_empty();
            root.name_offset = vsp.alloc_str(&tree.to_string_lossy()).unwrap();
            root.name_len = tree.to_string_lossy().len() as u16;
            root.flags = NODE_FLAG_IS_DIR;
            vsp.alloc_node(root).unwrap();
            vsp.update_header(|h| {
                h.root_node_idx = 0;
                h.active_engine = ACTIVE_ENGINE_RAW_MFT;
                h.mft_record_size_bytes = 1024;
                h.flags |= VSP_FLAG_NEEDS_PARENT_LINK_PASS;
            });
            vsp.flush_and_commit().unwrap();

            // Stream only first 16 records (FRN 0..16, leaving FRN 20..29 for after cold resume!).
            let ctx = Arc::new(EngineBContext::new(
                Arc::clone(&vsp),
                tree.to_string_lossy().into_owned(),
                1,
                true,
                false,
                Arc::new(crate::engine_dir::NoopExclusionFilter),
                Arc::new(crate::engine_dir::NoopExtRecorder),
            ));
            let first_half = opener
                .open_volume_for_mft("", false)
                .unwrap()
                .source;
            struct PauseAfterOneChunk {
                inner: Box<dyn MftChunkSource>,
                pause_flag: Arc<AtomicBool>,
            }
            impl MftChunkSource for PauseAfterOneChunk {
                fn stream_chunks(
                    &mut self,
                    resume_frn: u64,
                    record_size: u32,
                    _should_pause: &AtomicBool,
                    on_chunk: &mut dyn FnMut(u64, &[u8]) -> Result<(), VspError>,
                ) -> Result<MftStreamOutcome, VspError> {
                    let flag = &self.pause_flag;
                    self.inner.stream_chunks(resume_frn, record_size, flag, &mut |frn, bytes| {
                        on_chunk(frn, bytes)?;
                        flag.store(true, Ordering::Release);
                        Ok(())
                    })
                }
            }
            let pause_src = Box::new(PauseAfterOneChunk {
                inner: first_half,
                pause_flag: Arc::new(AtomicBool::new(false)),
            });
            let outcome = run_engine_a_stream(&ctx, pause_src, 1024, 0, 2).unwrap();
            assert_eq!(outcome, EngineARunOutcome::Paused);
            assert_eq!(vsp.header().mft_resume_record_cursor, 16);
            vsp.update_directory_meta(|m| {
                m.scanned_files = ctx.scanned_files.load(Ordering::Acquire);
                m.scanned_dirs = ctx.scanned_dirs.load(Ordering::Acquire);
            });
            vsp.commit_paused_clean().unwrap();
        }

        // Inspect partial paused state.
        {
            let inspect = ScanSession::open_inspect(&vsp_resume).unwrap();
            assert_eq!(inspect.telemetry().session_state, SESSION_STATE_PAUSED_CLEAN);
        }

        // Cold resume from `mft_resume_record_cursor = 16` + `frn_to_node` reconstruction!
        let resumed = ScanSession::open_and_resume_with_mft_opener(&vsp_resume, false, opener)
            .expect("cold resume Engine A");
        resumed.wait_until_finished();
        let res_tel = resumed.telemetry();
        let res_hash = resumed.tree_hash();
        assert_eq!(res_tel.session_state, SESSION_STATE_COMPLETED);
        assert_eq!(res_tel.total_allocated_bytes, full_tel.total_allocated_bytes);
        assert_eq!(res_tel.total_logical_bytes, full_tel.total_logical_bytes);
        assert_eq!(res_hash, full_hash);

        drop(resumed);
        let _ = std::fs::remove_dir_all(&base);
    }
}
