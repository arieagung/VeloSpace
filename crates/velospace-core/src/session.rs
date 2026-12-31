//! `ScanSession` orchestrator: volume discovery, saved `.vsp` session discovery,
//! Engine B execution lifecycle (`start`, `pause`, `resume_in_memory`, `open_and_resume`,
//! `open_inspect`, `hibernate_and_close`, `stop`, `discard`), 5-second `EcoQoS` background
//! checkpointing, I/O priority switching, telemetry, and deterministic `tree_hash`.

use core::mem::size_of;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use windows::Win32::Storage::FileSystem::{
    FILE_ID_INFO, FileIdInfo, GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetDriveTypeW,
    GetFileInformationByHandleEx, GetFullPathNameW, GetLogicalDriveStringsW, GetVolumeInformationW,
};
use windows::core::PCWSTR;
use xxhash_rust::xxh3::xxh3_64;

use crate::arena::acl;
use crate::engine_dir::cloud_reparse::is_system_protected_path_or_attr;
use crate::engine_dir::nt_dir_query::{
    build_nt_path_utf16, file_id_128_to_u64, open_directory_nt,
};
use crate::engine_dir::{
    ENGINE_CTRL_PAUSE, ENGINE_CTRL_STOP, EngineBContext, EngineBRunOutcome, EngineBRunner,
    ExclusionFilter, ExtRecorder, prepare_resume_queue,
};
use crate::engine_mft::{
    EngineARunOutcome, EngineAVolumeProbe, RawVolumeOpener, Win32RawVolumeOpener,
    recompute_bottom_up_sums, run_engine_a_stream,
};
use crate::exclusion::{ExclusionManager, ExclusionRule};
use crate::ext_stats::{ExtStatEntry, ExtStatsManager};
use crate::flat_projection::{
    FlatTreeProjection, UiRowData, node_get_details as proj_node_details,
    node_get_full_path as proj_node_full_path, node_mark_deleted as proj_node_mark_deleted,
};
use crate::privileges::{
    PrivilegeStatus, enable_scan_privileges, is_elevated_with_backup_privilege, set_thread_eco_qos,
};
use crate::usn_sync::{
    UsnDeltaProvider, Win32UsnDeltaProvider, apply_usn_sync, apply_usn_sync_with_provider,
};
use crate::{
    ACTIVE_ENGINE_DIR_TRAVERSAL, ACTIVE_ENGINE_RAW_MFT, FileNode, NODE_FLAG_DIR_SCANNED,
    NODE_FLAG_IS_DIR, NODE_FLAG_IS_SYSTEM_PROTECTED, NO_NODE, SESSION_STATE_COMPLETED,
    SESSION_STATE_ERROR, SESSION_STATE_IDLE, SESSION_STATE_PAUSED_CLEAN, SESSION_STATE_SCANNING,
    VSP_FLAG_ADMIN_PRIVILEGES_USED, VSP_FLAG_NEEDS_PARENT_LINK_PASS,
    VSP_FLAG_QUEUE_REBUILD_FROM_ARENA, VspError, VspSessionFile, WarningCode,
};

const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(5);

/// Discovered local/network volume descriptor returned by `ScanSession::list_volumes`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub root_path: String,
    pub volume_label: String,
    pub filesystem_name: String,
    pub volume_serial_number: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub cluster_size_bytes: u32,
    pub drive_type: u32,
    pub is_ntfs: bool,
    pub is_os_volume: bool,
}

/// Persisted `.vsp` session summary returned by `ScanSession::list_saved_sessions`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedSessionInfo {
    pub vsp_path: String,
    pub root_path: String,
    pub volume_serial_number: u64,
    pub session_state: u32,
    pub active_engine: u32,
    pub scanned_files: u64,
    pub scanned_dirs: u64,
    pub total_allocated_bytes: u64,
    pub total_logical_bytes: u64,
    pub excluded_bytes: u64,
    pub last_saved_unix_ms: i64,
    pub progress_permille: u16,
}

/// Live scan telemetry matching `VsTelemetrySnapshot`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TelemetrySnapshot {
    pub session_state: u32,
    pub active_engine: u32,
    pub is_elevated_admin: bool,
    pub progress_permille: u16,
    pub scanned_files: u64,
    pub scanned_dirs: u64,
    pub total_allocated_bytes: u64,
    pub total_logical_bytes: u64,
    pub excluded_bytes: u64,
    pub throughput_files_per_sec: u32,
    pub ui_tree_generation: u64,
}

struct WorkerHandles {
    coordinator: Option<JoinHandle<()>>,
    checkpoint_stop: Arc<(Mutex<bool>, Condvar)>,
    checkpoint_thread: Option<JoinHandle<()>>,
}

impl WorkerHandles {
    fn empty() -> Self {
        Self {
            coordinator: None,
            checkpoint_stop: Arc::new((Mutex::new(false), Condvar::new())),
            checkpoint_thread: None,
        }
    }
}

struct ScanTiming {
    started_at: Option<Instant>,
    accumulated_secs: f64,
}

impl ScanTiming {
    fn new(started: bool) -> Self {
        Self {
            started_at: if started { Some(Instant::now()) } else { None },
            accumulated_secs: 0.0,
        }
    }

    fn start(&mut self) {
        self.started_at = Some(Instant::now());
    }

    fn stop_and_accumulate(&mut self) {
        if let Some(t) = self.started_at.take() {
            self.accumulated_secs += t.elapsed().as_secs_f64();
        }
    }

    fn elapsed_secs(&self, is_scanning: bool) -> f64 {
        let active = if is_scanning {
            self.started_at.map_or(0.0, |t| t.elapsed().as_secs_f64())
        } else {
            0.0
        };
        self.accumulated_secs + active
    }
}

/// Active VeloSpace scan / inspection session backed by a zero-copy `.vsp` `VspSessionFile`.
pub struct ScanSession {
    vsp: Arc<VspSessionFile>,
    engine_ctx: Arc<EngineBContext>,
    exclusions: Arc<ExclusionManager>,
    ext_stats: Arc<ExtStatsManager>,
    flat_projection: Mutex<FlatTreeProjection>,
    raw_opener: Arc<dyn RawVolumeOpener>,
    session_state: Arc<AtomicU32>,
    active_engine: Arc<AtomicU32>,
    pause_requested: Arc<AtomicBool>,
    last_warning: Arc<AtomicI32>,
    privilege_status: PrivilegeStatus,
    scan_timing: Arc<Mutex<ScanTiming>>,
    deferred_unexcluded_subdirs: Mutex<Vec<u32>>,
    workers: Mutex<WorkerHandles>,
}

impl Drop for ScanSession {
    fn drop(&mut self) {
        self.stop_background_threads(ENGINE_CTRL_STOP);
    }
}

impl ScanSession {
    /// Enumerates mounted Windows logical volumes (`C:\`, `D:\`, etc.).
    pub fn list_volumes() -> Result<Vec<VolumeInfo>, VspError> {
        // SAFETY: Querying required UTF-16 buffer length with `None`.
        let needed = unsafe { GetLogicalDriveStringsW(None) };
        if needed == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u16; needed as usize + 1];
        // SAFETY: `buf` has capacity `needed + 1` UTF-16 code units.
        let written = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) };
        if written == 0 {
            return Ok(Vec::new());
        }

        let os_drive_letter = detect_os_drive_letter();
        let mut out = Vec::new();
        let mut start = 0usize;
        let slice = &buf[..(written as usize).min(buf.len())];
        while start < slice.len() {
            let Some(rel_end) = slice[start..].iter().position(|&c| c == 0) else {
                break;
            };
            if rel_end == 0 {
                break;
            }
            let drive_u16 = &slice[start..start + rel_end];
            start += rel_end + 1;

            let drive_str = String::from_utf16_lossy(drive_u16);
            if let Some(info) = query_volume_info_for_root(&drive_str, os_drive_letter) {
                out.push(info);
            }
        }
        Ok(out)
    }

    /// Discovers saved `.vsp` sessions in `%LOCALAPPDATA%\VeloSpace\Sessions\`.
    pub fn list_saved_sessions() -> Result<Vec<SavedSessionInfo>, VspError> {
        let dir = acl::default_sessions_dir()?;
        Self::list_saved_sessions_in(&dir)
    }

    /// Discovers saved `.vsp` sessions in an explicit directory.
    pub fn list_saved_sessions_in(dir: &Path) -> Result<Vec<SavedSessionInfo>, VspError> {
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut sessions = Vec::new();
        let entries = std::fs::read_dir(dir)?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("vsp") {
                continue;
            }
            if let Ok(vsp) = VspSessionFile::open_existing(&path) {
                let hdr = vsp.header();
                let meta = vsp.directory_meta();
                let root_node = vsp.node_arena().read_node(hdr.root_node_idx);
                let (total_alloc, total_logical) =
                    root_node.map_or((0, 0), |n| (n.allocated_size, n.logical_size));
                let progress_permille = compute_progress_permille(
                    hdr.session_state,
                    hdr.volume_total_bytes,
                    hdr.volume_free_bytes,
                    total_alloc,
                );
                sessions.push(SavedSessionInfo {
                    vsp_path: path.to_string_lossy().into_owned(),
                    root_path: vsp.full_root_path(),
                    volume_serial_number: hdr.volume_serial_number,
                    session_state: hdr.session_state,
                    active_engine: hdr.active_engine,
                    scanned_files: meta.scanned_files,
                    scanned_dirs: meta.scanned_dirs,
                    total_allocated_bytes: total_alloc,
                    total_logical_bytes: total_logical,
                    excluded_bytes: hdr.excluded_total_bytes,
                    last_saved_unix_ms: hdr.last_saved_unix_ms,
                    progress_permille,
                });
            }
        }
        sessions.sort_by(|a, b| b.last_saved_unix_ms.cmp(&a.last_saved_unix_ms));
        Ok(sessions)
    }

    /// Starts a new scan of `root_path` persisting in `%LOCALAPPDATA%\VeloSpace\Sessions\`.
    pub fn start(root_path: impl AsRef<Path>, io_low_priority: bool) -> Result<Self, VspError> {
        Self::start_with_exclusions(root_path, io_low_priority, &[])
    }

    /// Starts a new scan of `root_path` with pre-scan exclusion rules `(rule_kind, pattern)`.
    pub fn start_with_exclusions(
        root_path: impl AsRef<Path>,
        io_low_priority: bool,
        pre_scan_rules: &[(u32, &str)],
    ) -> Result<Self, VspError> {
        let priv_status = enable_scan_privileges().unwrap_or_default();
        let normalized_root = normalize_scan_root(root_path.as_ref())?;
        let (vol_meta, root_file_id_64) = probe_target_volume_and_root(&normalized_root)?;

        let vsp = Arc::new(VspSessionFile::create_in_default_sessions_dir(
            &normalized_root,
            vol_meta.volume_serial_number,
        )?);
        Self::start_internal(
            vsp,
            normalized_root,
            vol_meta,
            root_file_id_64,
            io_low_priority,
            priv_status,
            Arc::new(Win32RawVolumeOpener),
            false,
            pre_scan_rules,
        )
    }

    /// Starts a new scan of `root_path` using an explicit `.vsp` file path.
    pub fn start_with_vsp_path(
        root_path: impl AsRef<Path>,
        vsp_path: impl AsRef<Path>,
        io_low_priority: bool,
    ) -> Result<Self, VspError> {
        Self::start_with_vsp_and_exclusions(root_path, vsp_path, io_low_priority, &[])
    }

    /// Starts a new scan of `root_path` using an explicit `.vsp` file path and pre-scan exclusion rules.
    pub fn start_with_vsp_and_exclusions(
        root_path: impl AsRef<Path>,
        vsp_path: impl AsRef<Path>,
        io_low_priority: bool,
        pre_scan_rules: &[(u32, &str)],
    ) -> Result<Self, VspError> {
        let priv_status = enable_scan_privileges().unwrap_or_default();
        let normalized_root = normalize_scan_root(root_path.as_ref())?;
        let (vol_meta, root_file_id_64) = probe_target_volume_and_root(&normalized_root)?;

        let vsp = Arc::new(VspSessionFile::create_new(
            vsp_path,
            &normalized_root,
            vol_meta.volume_serial_number,
        )?);
        Self::start_internal(
            vsp,
            normalized_root,
            vol_meta,
            root_file_id_64,
            io_low_priority,
            priv_status,
            Arc::new(Win32RawVolumeOpener),
            false,
            pre_scan_rules,
        )
    }

    /// Starts a new scan using an explicit `.vsp` file path and injected [`RawVolumeOpener`]
    /// (test/mock seam for deterministic `< 10 ms` Engine B fallback and synthetic Engine A runs).
    pub fn start_with_vsp_and_mft_opener(
        root_path: impl AsRef<Path>,
        vsp_path: impl AsRef<Path>,
        io_low_priority: bool,
        raw_opener: Arc<dyn RawVolumeOpener>,
        force_engine_a_probe: bool,
    ) -> Result<Self, VspError> {
        let priv_status = enable_scan_privileges().unwrap_or_default();
        let normalized_root = normalize_scan_root(root_path.as_ref())?;
        let (vol_meta, root_file_id_64) = probe_target_volume_and_root(&normalized_root)?;

        let vsp = Arc::new(VspSessionFile::create_new(
            vsp_path,
            &normalized_root,
            vol_meta.volume_serial_number,
        )?);
        Self::start_internal(
            vsp,
            normalized_root,
            vol_meta,
            root_file_id_64,
            io_low_priority,
            priv_status,
            raw_opener,
            force_engine_a_probe,
            &[],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_internal(
        vsp: Arc<VspSessionFile>,
        normalized_root: String,
        vol_meta: VolumeInfo,
        root_file_id_64: u64,
        io_low_priority: bool,
        priv_status: PrivilegeStatus,
        raw_opener: Arc<dyn RawVolumeOpener>,
        force_engine_a_probe: bool,
        pre_scan_rules: &[(u32, &str)],
    ) -> Result<Self, VspError> {
        let exclusions = Arc::new(ExclusionManager::new());
        for &(kind, pattern) in pre_scan_rules {
            exclusions.exclude_pattern_pre_scan(pattern, kind, Some(&vsp))?;
        }
        let ext_stats = Arc::new(ExtStatsManager::new());

        // Initialize Root FileNode (`idx = 0`).
        let root_name_offset = vsp.alloc_str(&normalized_root)?;
        let root_name_len = normalized_root.len().min(u16::MAX as usize) as u16;
        let mut root_node = FileNode::new_empty();
        root_node.parent_idx = NO_NODE;
        root_node.first_child_idx = NO_NODE;
        root_node.next_sibling_idx = NO_NODE;
        root_node.name_offset = root_name_offset;
        root_node.name_len = root_name_len;
        root_node.file_id_64 = root_file_id_64;
        root_node.flags = NODE_FLAG_IS_DIR;
        if is_system_protected_path_or_attr(
            normalized_root.as_bytes(),
            b"",
            0,
            vol_meta.is_os_volume,
        ) {
            root_node.flags |= NODE_FLAG_IS_SYSTEM_PROTECTED;
        }
        let root_idx = vsp.alloc_node(root_node)?;
        debug_assert_eq!(root_idx, 0);

        // Engine A activation gate: local NTFS drive root (`X:\`) or explicit test probe.
        let eligible_for_engine_a = force_engine_a_probe
            || (is_local_drive_root(&normalized_root, vol_meta.drive_type) && vol_meta.is_ntfs);

        let mut initial_warning = WarningCode::Ok;
        let mut engine_a_probe: Option<EngineAVolumeProbe> = None;

        if eligible_for_engine_a {
            match raw_opener.open_volume_for_mft(&normalized_root, io_low_priority) {
                Ok(probe) => {
                    engine_a_probe = Some(probe);
                }
                Err(_) => {
                    // Raw volume open blocked (e.g. non-admin or EDR): immediately fall back to Engine B (< 10 ms).
                    initial_warning = WarningCode::EngineAFallback;
                }
            }
        }

        let chosen_engine = if engine_a_probe.is_some() {
            ACTIVE_ENGINE_RAW_MFT
        } else {
            ACTIVE_ENGINE_DIR_TRAVERSAL
        };

        let (usn_journal_id, last_recorded_usn) = if let Some(ref p) = engine_a_probe {
            (p.usn_journal_id, p.last_recorded_usn)
        } else if vol_meta.is_ntfs {
            probe_usn_journal_optional(&normalized_root).unwrap_or((0, 0))
        } else {
            (0, 0)
        };

        vsp.update_header(|hdr| {
            hdr.session_state = SESSION_STATE_SCANNING;
            hdr.active_engine = chosen_engine;
            hdr.volume_serial_number = vol_meta.volume_serial_number;
            hdr.volume_total_bytes = vol_meta.total_bytes;
            hdr.volume_free_bytes = vol_meta.free_bytes;
            hdr.cluster_size_bytes = engine_a_probe
                .as_ref()
                .map_or(vol_meta.cluster_size_bytes, |p| p.cluster_size_bytes);
            hdr.mft_record_size_bytes = engine_a_probe
                .as_ref()
                .map_or(0, |p| p.mft_record_size_bytes);
            hdr.usn_journal_id = usn_journal_id;
            hdr.last_recorded_usn = last_recorded_usn;
            hdr.mft_resume_record_cursor = 0;
            hdr.root_node_idx = root_idx;
            if priv_status.is_elevated_with_backup() {
                hdr.flags |= VSP_FLAG_ADMIN_PRIVILEGES_USED;
            }
            if chosen_engine == ACTIVE_ENGINE_RAW_MFT {
                hdr.flags |= VSP_FLAG_NEEDS_PARENT_LINK_PASS;
            }
        });
        vsp.flush_and_commit()?;

        let excl_filter: Arc<dyn ExclusionFilter> = exclusions.clone();
        let ext_rec: Arc<dyn ExtRecorder> = ext_stats.clone();
        let engine_ctx = Arc::new(EngineBContext::new(
            Arc::clone(&vsp),
            normalized_root,
            vol_meta.volume_serial_number,
            vol_meta.is_os_volume,
            io_low_priority,
            excl_filter,
            ext_rec,
        ));
        if root_file_id_64 != 0 {
            let _ = engine_ctx
                .visited_dirs
                .try_visit(vol_meta.volume_serial_number, root_file_id_64);
        }

        let session = Self {
            vsp,
            engine_ctx,
            exclusions,
            ext_stats,
            flat_projection: Mutex::new(FlatTreeProjection::new(root_idx)),
            raw_opener,
            session_state: Arc::new(AtomicU32::new(SESSION_STATE_SCANNING)),
            active_engine: Arc::new(AtomicU32::new(chosen_engine)),
            pause_requested: Arc::new(AtomicBool::new(false)),
            last_warning: Arc::new(AtomicI32::new(initial_warning.as_i32())),
            privilege_status: priv_status,
            scan_timing: Arc::new(Mutex::new(ScanTiming::new(true))),
            deferred_unexcluded_subdirs: Mutex::new(Vec::new()),
            workers: Mutex::new(WorkerHandles::empty()),
        };

        if let Some(probe) = engine_a_probe {
            session.launch_engine_a_and_checkpoint(
                probe.source,
                probe.mft_record_size_bytes,
                0,
            );
        } else {
            session.launch_engine_b_and_checkpoint(vec![root_idx]);
        }
        Ok(session)
    }

    /// Reopens a `.vsp` session from disk and resumes scanning (`PausedClean` or dirty crash
    /// recovery from `Scanning`), reconstructing `frn_to_node` (Engine A) or `seen_file_ids` &
    /// `visited_dirs` (Engine B), restoring `ExclusionSnapshot`, and applying `$UsnJrnl` delta
    /// sync when `apply_usn_sync` is `true`.
    pub fn open_and_resume(vsp_path: impl AsRef<Path>, apply_usn_sync: bool) -> Result<Self, VspError> {
        Self::open_and_resume_with_mft_opener(
            vsp_path,
            apply_usn_sync,
            Arc::new(Win32RawVolumeOpener),
        )
    }

    /// Reopens a `.vsp` session from disk with an explicit [`RawVolumeOpener`] (used by tests to
    /// cold-resume Engine A sessions with synthetic MFT streams).
    pub fn open_and_resume_with_mft_opener(
        vsp_path: impl AsRef<Path>,
        apply_usn_sync: bool,
        raw_opener: Arc<dyn RawVolumeOpener>,
    ) -> Result<Self, VspError> {
        Self::open_and_resume_with_providers(vsp_path, apply_usn_sync, raw_opener, None)
    }

    /// Reopens a `.vsp` session from disk with explicit [`RawVolumeOpener`] and optional
    /// [`UsnDeltaProvider`] (test seam for deterministic USN delta reconciliation).
    pub fn open_and_resume_with_providers(
        vsp_path: impl AsRef<Path>,
        apply_usn: bool,
        raw_opener: Arc<dyn RawVolumeOpener>,
        usn_provider: Option<&dyn UsnDeltaProvider>,
    ) -> Result<Self, VspError> {
        let priv_status = enable_scan_privileges().unwrap_or_default();
        let vsp = Arc::new(VspSessionFile::open_existing(vsp_path)?);
        let hdr = vsp.header();
        let root_path = vsp.full_root_path();

        let exclusions = Arc::new(ExclusionManager::from_vsp(&vsp)?);
        let ext_stats = Arc::new(ExtStatsManager::new_dirty());

        // Verify target volume availability (`VS_WARN_VOLUME_OFFLINE` if missing).
        let os_drive = detect_os_drive_letter();
        let is_os_volume = is_path_on_os_volume(&root_path, os_drive);
        let mut warning = WarningCode::Ok;
        if let Ok((vol_info, _)) = probe_target_volume_and_root(&root_path) {
            if hdr.volume_serial_number != 0
                && vol_info.volume_serial_number != 0
                && vol_info.volume_serial_number != hdr.volume_serial_number
            {
                warning = WarningCode::VolumeOffline;
            }
        } else {
            warning = WarningCode::VolumeOffline;
        }

        let excl_filter: Arc<dyn ExclusionFilter> = exclusions.clone();
        let ext_rec: Arc<dyn ExtRecorder> = ext_stats.clone();
        let engine_ctx = Arc::new(EngineBContext::new(
            Arc::clone(&vsp),
            root_path.clone(),
            hdr.volume_serial_number,
            is_os_volume,
            false,
            excl_filter,
            ext_rec,
        ));

        if warning == WarningCode::VolumeOffline {
            return Ok(Self {
                vsp,
                engine_ctx,
                exclusions,
                ext_stats,
                flat_projection: Mutex::new(FlatTreeProjection::new(hdr.root_node_idx)),
                raw_opener,
                session_state: Arc::new(AtomicU32::new(SESSION_STATE_ERROR)),
                active_engine: Arc::new(AtomicU32::new(hdr.active_engine)),
                pause_requested: Arc::new(AtomicBool::new(false)),
                last_warning: Arc::new(AtomicI32::new(warning.as_i32())),
                privilege_status: priv_status,
                scan_timing: Arc::new(Mutex::new(ScanTiming::new(false))),
                deferred_unexcluded_subdirs: Mutex::new(Vec::new()),
                workers: Mutex::new(WorkerHandles::empty()),
            });
        }

        if apply_usn {
            let usn_warn = match usn_provider {
                Some(prov) => apply_usn_sync_with_provider(&vsp, &engine_ctx, &ext_stats, prov)?,
                None => apply_usn_sync(&vsp, &engine_ctx, &ext_stats)?,
            };
            if usn_warn != WarningCode::Ok {
                warning = usn_warn;
            }
        }

        if hdr.session_state == SESSION_STATE_COMPLETED {
            return Ok(Self {
                vsp,
                engine_ctx,
                exclusions,
                ext_stats,
                flat_projection: Mutex::new(FlatTreeProjection::new(hdr.root_node_idx)),
                raw_opener,
                session_state: Arc::new(AtomicU32::new(SESSION_STATE_COMPLETED)),
                active_engine: Arc::new(AtomicU32::new(hdr.active_engine)),
                pause_requested: Arc::new(AtomicBool::new(false)),
                last_warning: Arc::new(AtomicI32::new(warning.as_i32())),
                privilege_status: priv_status,
                scan_timing: Arc::new(Mutex::new(ScanTiming::new(false))),
                deferred_unexcluded_subdirs: Mutex::new(Vec::new()),
                workers: Mutex::new(WorkerHandles::empty()),
            });
        }

        // Engine A cold resume (`mft_resume_record_cursor` + `frn_to_node` reconstruction).
        if hdr.active_engine == ACTIVE_ENGINE_RAW_MFT {
            if let Ok(probe) = raw_opener.open_volume_for_mft(&root_path, false) {
                let record_size = if hdr.mft_record_size_bytes != 0 {
                    hdr.mft_record_size_bytes
                } else {
                    probe.mft_record_size_bytes
                };
                let resume_cursor = hdr.mft_resume_record_cursor;

                vsp.update_header(|h| {
                    h.session_state = SESSION_STATE_SCANNING;
                    h.active_engine = ACTIVE_ENGINE_RAW_MFT;
                });

                let session = Self {
                    vsp,
                    engine_ctx,
                    exclusions,
                    ext_stats,
                    flat_projection: Mutex::new(FlatTreeProjection::new(hdr.root_node_idx)),
                    raw_opener,
                    session_state: Arc::new(AtomicU32::new(SESSION_STATE_SCANNING)),
                    active_engine: Arc::new(AtomicU32::new(ACTIVE_ENGINE_RAW_MFT)),
                    pause_requested: Arc::new(AtomicBool::new(false)),
                    last_warning: Arc::new(AtomicI32::new(warning.as_i32())),
                    privilege_status: priv_status,
                    scan_timing: Arc::new(Mutex::new(ScanTiming::new(true))),
                    deferred_unexcluded_subdirs: Mutex::new(Vec::new()),
                    workers: Mutex::new(WorkerHandles::empty()),
                };
                session.launch_engine_a_and_checkpoint(probe.source, record_size, resume_cursor);
                return Ok(session);
            }
            // If raw volume open is now blocked on cold resume, fall back to Engine B cleanly.
            if warning == WarningCode::Ok {
                warning = WarningCode::EngineAFallback;
            }
        }

        let seed_dirs = prepare_resume_queue(&engine_ctx);

        let initial_state = if seed_dirs.is_empty() && hdr.session_state == SESSION_STATE_COMPLETED
        {
            SESSION_STATE_COMPLETED
        } else {
            SESSION_STATE_SCANNING
        };

        let session = Self {
            vsp,
            engine_ctx,
            exclusions,
            ext_stats,
            flat_projection: Mutex::new(FlatTreeProjection::new(hdr.root_node_idx)),
            raw_opener,
            session_state: Arc::new(AtomicU32::new(initial_state)),
            active_engine: Arc::new(AtomicU32::new(ACTIVE_ENGINE_DIR_TRAVERSAL)),
            pause_requested: Arc::new(AtomicBool::new(false)),
            last_warning: Arc::new(AtomicI32::new(warning.as_i32())),
            privilege_status: priv_status,
            scan_timing: Arc::new(Mutex::new(ScanTiming::new(
                initial_state == SESSION_STATE_SCANNING,
            ))),
            deferred_unexcluded_subdirs: Mutex::new(Vec::new()),
            workers: Mutex::new(WorkerHandles::empty()),
        };

        if initial_state == SESSION_STATE_SCANNING {
            session.vsp.update_header(|h| {
                h.session_state = SESSION_STATE_SCANNING;
                h.active_engine = ACTIVE_ENGINE_DIR_TRAVERSAL;
            });
            if seed_dirs.is_empty() {
                session.finish_completed_state();
            } else {
                session.launch_engine_b_and_checkpoint(seed_dirs);
            }
        }

        Ok(session)
    }

    /// Opens a `.vsp` session strictly in inspection mode without launching scanner workers.
    pub fn open_inspect(vsp_path: impl AsRef<Path>) -> Result<Self, VspError> {
        let priv_status = enable_scan_privileges().unwrap_or_default();
        let vsp = Arc::new(VspSessionFile::open_existing(vsp_path)?);
        let hdr = vsp.header();
        let root_path = vsp.full_root_path();
        let is_os_volume = is_path_on_os_volume(&root_path, detect_os_drive_letter());

        let exclusions = Arc::new(ExclusionManager::from_vsp(&vsp)?);
        let ext_stats = Arc::new(ExtStatsManager::new_dirty());

        // Ensure partial Engine A trees reflect accurate bottom-up sums on Inspect.
        if (hdr.flags & VSP_FLAG_NEEDS_PARENT_LINK_PASS) != 0 && hdr.root_node_idx != NO_NODE {
            recompute_bottom_up_sums(&vsp, false);
        }

        let excl_filter: Arc<dyn ExclusionFilter> = exclusions.clone();
        let ext_rec: Arc<dyn ExtRecorder> = ext_stats.clone();
        let engine_ctx = Arc::new(EngineBContext::new(
            Arc::clone(&vsp),
            root_path,
            hdr.volume_serial_number,
            is_os_volume,
            false,
            excl_filter,
            ext_rec,
        ));
        if hdr.session_state == SESSION_STATE_PAUSED_CLEAN
            && hdr.active_engine == ACTIVE_ENGINE_DIR_TRAVERSAL
        {
            engine_ctx
                .dir_scan_tracker
                .rebuild_from_arena(vsp.node_arena());
        }

        Ok(Self {
            vsp,
            engine_ctx,
            exclusions,
            ext_stats,
            flat_projection: Mutex::new(FlatTreeProjection::new(hdr.root_node_idx)),
            raw_opener: Arc::new(Win32RawVolumeOpener),
            session_state: Arc::new(AtomicU32::new(hdr.session_state)),
            active_engine: Arc::new(AtomicU32::new(hdr.active_engine)),
            pause_requested: Arc::new(AtomicBool::new(false)),
            last_warning: Arc::new(AtomicI32::new(WarningCode::Ok.as_i32())),
            privilege_status: priv_status,
            scan_timing: Arc::new(Mutex::new(ScanTiming::new(false))),
            deferred_unexcluded_subdirs: Mutex::new(Vec::new()),
            workers: Mutex::new(WorkerHandles::empty()),
        })
    }

    /// Non-blocking UI-thread pause (`< 1 ms`, SPEC §1.8): signals workers to pause at the next
    /// buffer boundary (`< 5 ms`) and lets the background coordinator thread drain the queue and
    /// commit `PausedClean`.
    pub fn pause(&self) -> Result<(), VspError> {
        if self.session_state.load(Ordering::Acquire) != SESSION_STATE_SCANNING {
            return Ok(());
        }
        self.record_elapsed_scan_time();
        self.pause_requested.store(true, Ordering::Release);
        self.engine_ctx.request_control(ENGINE_CTRL_PAUSE);
        Ok(())
    }

    /// Synchronous internal pause-and-commit helper for `hibernate_and_close` and
    /// `spawn_engine_b_subdirs`.
    fn pause_and_wait_for_commit(&self) -> Result<(), VspError> {
        self.record_elapsed_scan_time();
        self.pause_requested.store(true, Ordering::Release);
        self.stop_background_threads(ENGINE_CTRL_PAUSE);
        self.pause_requested.store(false, Ordering::Release);

        let files = self.engine_ctx.scanned_files.load(Ordering::Acquire);
        let dirs = self.engine_ctx.scanned_dirs.load(Ordering::Acquire);
        self.vsp.update_directory_meta(|m| {
            m.scanned_files = files;
            m.scanned_dirs = dirs;
        });

        let final_state = if self.session_state.load(Ordering::Acquire) == SESSION_STATE_COMPLETED {
            SESSION_STATE_COMPLETED
        } else {
            self.session_state
                .store(SESSION_STATE_PAUSED_CLEAN, Ordering::Release);
            self.vsp.commit_paused_clean()?;
            SESSION_STATE_PAUSED_CLEAN
        };

        if final_state == SESSION_STATE_COMPLETED {
            self.vsp.flush_and_commit_with(|h| {
                h.session_state = SESSION_STATE_COMPLETED;
            })?;
        }
        Ok(())
    }

    /// Resumes an in-memory paused session from its `PendingWorkQueue` / unscanned arena nodes
    /// (Engine B) or `mft_resume_record_cursor` (Engine A).
    pub fn resume_in_memory(&self) -> Result<(), VspError> {
        if self.pause_requested.load(Ordering::Acquire) {
            self.stop_background_threads(ENGINE_CTRL_PAUSE);
            self.pause_requested.store(false, Ordering::Release);
        }
        let current = self.session_state.load(Ordering::Acquire);
        if current == SESSION_STATE_SCANNING || current == SESSION_STATE_COMPLETED {
            return Ok(());
        }

        if self.active_engine.load(Ordering::Acquire) == ACTIVE_ENGINE_RAW_MFT {
            let hdr = self.vsp.header();
            let root_path = self.vsp.full_root_path();
            if let Ok(probe) = self.raw_opener.open_volume_for_mft(
                &root_path,
                self.engine_ctx.io_low_priority.load(Ordering::Acquire),
            ) {
                let rec_sz = if hdr.mft_record_size_bytes != 0 {
                    hdr.mft_record_size_bytes
                } else {
                    probe.mft_record_size_bytes
                };
                self.session_state
                    .store(SESSION_STATE_SCANNING, Ordering::Release);
                self.vsp.update_header(|h| {
                    h.session_state = SESSION_STATE_SCANNING;
                });
                self.scan_timing.lock().start();
                self.launch_engine_a_and_checkpoint(
                    probe.source,
                    rec_sz,
                    hdr.mft_resume_record_cursor,
                );
                return Ok(());
            }
            self.last_warning
                .store(WarningCode::EngineAFallback.as_i32(), Ordering::Release);
            self.active_engine
                .store(ACTIVE_ENGINE_DIR_TRAVERSAL, Ordering::Release);
        }

        let deferred = core::mem::take(&mut *self.deferred_unexcluded_subdirs.lock());
        let mut seed_dirs = prepare_resume_queue(&self.engine_ctx);
        if !deferred.is_empty() {
            seed_dirs.extend(deferred);
            seed_dirs = self.filter_unscanned_unique_subdirs(seed_dirs);
        }
        if seed_dirs.is_empty() {
            self.finish_completed_state();
            return Ok(());
        }

        self.session_state
            .store(SESSION_STATE_SCANNING, Ordering::Release);
        self.vsp.update_header(|h| {
            h.session_state = SESSION_STATE_SCANNING;
        });
        self.scan_timing.lock().start();
        self.launch_engine_b_and_checkpoint(seed_dirs);
        Ok(())
    }

    /// Cleanly pauses (if scanning), flushes double-buffered `.vsp` state (`PausedClean` or
    /// `Completed`), and closes the session.
    pub fn hibernate_and_close(self) -> Result<(), VspError> {
        let state = self.session_state.load(Ordering::Acquire);
        if state == SESSION_STATE_SCANNING || self.pause_requested.load(Ordering::Acquire) {
            self.pause_and_wait_for_commit()?;
        } else {
            self.stop_background_threads(ENGINE_CTRL_STOP);
            let files = self.engine_ctx.scanned_files.load(Ordering::Acquire);
            let dirs = self.engine_ctx.scanned_dirs.load(Ordering::Acquire);
            self.vsp.update_directory_meta(|m| {
                m.scanned_files = files;
                m.scanned_dirs = dirs;
            });
            self.vsp.flush_and_commit()?;
        }
        let deferred = core::mem::take(&mut *self.deferred_unexcluded_subdirs.lock());
        if !deferred.is_empty()
            && self.active_engine.load(Ordering::Acquire) == ACTIVE_ENGINE_DIR_TRAVERSAL
            && self.session_state.load(Ordering::Acquire) != SESSION_STATE_COMPLETED
        {
            let clean = self.filter_unscanned_unique_subdirs(deferred);
            if !clean.is_empty() {
                for idx in clean {
                    if self.vsp.pending_queue().push(idx).is_err() {
                        self.vsp.update_header(|h| {
                            h.flags |= VSP_FLAG_QUEUE_REBUILD_FROM_ARENA;
                        });
                        break;
                    }
                }
                if self.session_state.load(Ordering::Acquire) == SESSION_STATE_PAUSED_CLEAN {
                    self.vsp.commit_paused_clean()?;
                } else {
                    self.vsp.flush_and_commit()?;
                }
            }
        }
        drop(self);
        Ok(())
    }

    /// Stops active scanning and finalizes the current snapshot in memory + `.vsp`.
    pub fn stop(&self) -> Result<(), VspError> {
        self.record_elapsed_scan_time();
        self.pause_requested.store(false, Ordering::Release);
        self.stop_background_threads(ENGINE_CTRL_STOP);
        self.deferred_unexcluded_subdirs.lock().clear();
        self.engine_ctx.dir_scan_tracker.clear();
        let files = self.engine_ctx.scanned_files.load(Ordering::Acquire);
        let dirs = self.engine_ctx.scanned_dirs.load(Ordering::Acquire);
        self.vsp.update_directory_meta(|m| {
            m.scanned_files = files;
            m.scanned_dirs = dirs;
        });
        self.session_state
            .store(SESSION_STATE_IDLE, Ordering::Release);
        self.vsp.flush_and_commit_with(|h| {
            h.session_state = SESSION_STATE_IDLE;
        })?;
        self.engine_ctx
            .ui_tree_generation
            .fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Deletes a saved `.vsp` session file from disk.
    pub fn discard(vsp_path: impl AsRef<Path>) -> Result<(), VspError> {
        let path = vsp_path.as_ref();
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    /// Dynamically toggles `IoPriorityHintLow` vs `IoPriorityHintNormal` for subsequent handles.
    pub fn set_io_priority(&self, low: bool) -> Result<(), VspError> {
        self.engine_ctx
            .io_low_priority
            .store(low, Ordering::Release);
        Ok(())
    }

    /// Blocks until the active scan completes (or pauses/stops). Intended for tests & CLI.
    pub fn wait_until_finished(&self) {
        let coordinator = self.workers.lock().coordinator.take();
        if let Some(handle) = coordinator {
            let _ = handle.join();
        }
        self.stop_checkpoint_thread();
    }

    /// Returns a lock-free snapshot of live scan telemetry.
    #[must_use]
    pub fn telemetry(&self) -> TelemetrySnapshot {
        let state = self.session_state.load(Ordering::Acquire);
        let active_engine = self.active_engine.load(Ordering::Acquire);
        let hdr = self.vsp.header();
        let root_node = self.vsp.node_arena().read_node(hdr.root_node_idx);
        let (total_alloc, total_logical) =
            root_node.map_or((0, 0), |n| (n.allocated_size, n.logical_size));
        let scanned_files = self.engine_ctx.scanned_files.load(Ordering::Acquire);
        let scanned_dirs = self.engine_ctx.scanned_dirs.load(Ordering::Acquire);

        let elapsed = self
            .scan_timing
            .lock()
            .elapsed_secs(state == SESSION_STATE_SCANNING);
        let throughput = if elapsed > 0.0 && scanned_files > 0 {
            (scanned_files as f64 / elapsed.max(0.001)).min(u32::MAX as f64) as u32
        } else {
            0
        };

        TelemetrySnapshot {
            session_state: state,
            active_engine,
            is_elevated_admin: self.privilege_status.is_elevated_with_backup()
                || is_elevated_with_backup_privilege(),
            progress_permille: compute_progress_permille(
                state,
                hdr.volume_total_bytes,
                hdr.volume_free_bytes,
                total_alloc,
            ),
            scanned_files,
            scanned_dirs,
            total_allocated_bytes: total_alloc,
            total_logical_bytes: total_logical,
            excluded_bytes: hdr.excluded_total_bytes,
            throughput_files_per_sec: throughput,
            ui_tree_generation: self.engine_ctx.ui_tree_generation.load(Ordering::Acquire),
        }
    }

    /// Computes a deterministic structural + byte-total `XXH3-64` hash over the entire tree,
    /// independent of `NodeIndex` allocation order and sibling insertion order.
    #[must_use]
    pub fn tree_hash(&self) -> u64 {
        let _guard = self.vsp.tree_lock();
        let arena = self.vsp.node_arena();
        let pool = self.vsp.string_pool();
        let root_idx = self.vsp.header().root_node_idx;
        if root_idx == NO_NODE || arena.get(root_idx).is_none() {
            return 0;
        }
        hash_subtree_iterative(root_idx, arena, pool)
    }

    #[must_use]
    pub fn vsp(&self) -> &Arc<VspSessionFile> {
        &self.vsp
    }

    #[must_use]
    pub fn vsp_path(&self) -> &Path {
        self.vsp.path()
    }

    #[must_use]
    pub fn last_warning(&self) -> WarningCode {
        match self.last_warning.load(Ordering::Acquire) {
            1 => WarningCode::UsnWrapped,
            2 => WarningCode::EngineAFallback,
            3 => WarningCode::VolumeOffline,
            _ => WarningCode::Ok,
        }
    }

    #[must_use]
    pub fn engine_context(&self) -> &Arc<EngineBContext> {
        &self.engine_ctx
    }

    /// M4 hook interface: installs a lock-free RCU exclusion filter.
    pub fn set_exclusion_filter(&self, filter: Arc<dyn ExclusionFilter>) {
        self.engine_ctx.set_exclusion_filter(filter);
    }

    /// M4 hook interface: installs an extension stats interner/recorder.
    pub fn set_ext_recorder(&self, recorder: Arc<dyn ExtRecorder>) {
        self.engine_ctx.set_ext_recorder(recorder);
    }

    #[must_use]
    pub fn exclusions(&self) -> &Arc<ExclusionManager> {
        &self.exclusions
    }

    #[must_use]
    pub fn ext_stats(&self) -> &Arc<ExtStatsManager> {
        &self.ext_stats
    }

    /// Reconciles `$UsnJrnl` changes against the live NTFS volume for this session.
    pub fn refresh_delta(&self) -> Result<WarningCode, VspError> {
        let warn = apply_usn_sync(&self.vsp, &self.engine_ctx, &self.ext_stats)?;
        if warn != WarningCode::Ok {
            self.last_warning.store(warn.as_i32(), Ordering::Release);
        }
        Ok(warn)
    }

    /// Reconciles `$UsnJrnl` changes using an explicit [`UsnDeltaProvider`].
    pub fn refresh_delta_with_provider(
        &self,
        provider: &dyn UsnDeltaProvider,
    ) -> Result<WarningCode, VspError> {
        let warn =
            apply_usn_sync_with_provider(&self.vsp, &self.engine_ctx, &self.ext_stats, provider)?;
        if warn != WarningCode::Ok {
            self.last_warning.store(warn.as_i32(), Ordering::Release);
        }
        Ok(warn)
    }

    /// Live-excludes `node_idx` via lock-free RCU swap and $O(D)$ ancestor size subtraction.
    pub fn exclude_node_live(&self, node_idx: u32) -> Result<u32, VspError> {
        let rule_id = self.exclusions.exclude_node_live(
            &self.vsp,
            &self.engine_ctx,
            &self.ext_stats,
            node_idx,
        )?;
        self.flat_projection.lock().invalidate();
        Ok(rule_id)
    }

    /// Live-excludes all active subtrees matching `(pattern, rule_kind)` via lock-free RCU swap
    /// and $O(D)$ ancestor size subtraction.
    pub fn exclude_pattern_live(&self, pattern: &str, rule_kind: u32) -> Result<u32, VspError> {
        let rule_id = self.exclusions.exclude_pattern_live(
            &self.vsp,
            &self.engine_ctx,
            &self.ext_stats,
            pattern,
            rule_kind,
        )?;
        self.flat_projection.lock().invalidate();
        Ok(rule_id)
    }

    /// Un-excludes `rule_id`, restores active sizes up ancestors in $O(D)$ time, and schedules
    /// any unscanned active subdirectories into Engine B.
    pub fn unexclude_rule_live(&self, rule_id: u32) -> Result<(), VspError> {
        let subdirs = self.exclusions.unexclude_rule_live(
            &self.vsp,
            &self.engine_ctx,
            &self.ext_stats,
            rule_id,
        )?;
        self.flat_projection.lock().invalidate();
        if !subdirs.is_empty() {
            let current = self.session_state.load(Ordering::Acquire);
            let pause_pending = self.pause_requested.load(Ordering::Acquire);
            if pause_pending
                || current == SESSION_STATE_PAUSED_CLEAN
                || current == SESSION_STATE_IDLE
                || current == SESSION_STATE_ERROR
            {
                self.enqueue_deferred_subdirs(subdirs);
            } else {
                self.spawn_engine_b_subdirs(subdirs);
            }
        }
        Ok(())
    }

    /// Returns a snapshot of active exclusion rules.
    #[must_use]
    pub fn list_exclusions(&self) -> Vec<ExclusionRule> {
        self.exclusions.list_rules()
    }

    /// Returns active exclusion rules serialized as JSON (control-plane only).
    #[must_use]
    pub fn list_exclusions_json(&self) -> String {
        self.exclusions.list_exclusions_json()
    }

    /// Returns the top `max_count` extensions sorted by allocated bytes descending.
    #[must_use]
    pub fn get_extension_stats(&self, max_count: usize) -> Vec<ExtStatEntry> {
        self.ext_stats.get_top_stats(&self.vsp, max_count)
    }

    /// Returns up to `max_count` active files matching `ext_id` sorted by allocated size descending.
    #[must_use]
    pub fn query_files_by_ext(
        &self,
        ext_id: u16,
        max_count: usize,
    ) -> crate::ext_stats::ExtFilesResponse {
        self.ext_stats
            .query_files_by_ext(&self.vsp, ext_id, max_count)
    }

    /// Returns `query_files_by_ext` serialized as JSON (control-plane only).
    #[must_use]
    pub fn query_files_by_ext_json(&self, ext_id: u16, max_count: usize) -> String {
        let resp = self.query_files_by_ext(ext_id, max_count);
        serde_json::to_string(&resp)
            .unwrap_or_else(|_| r#"{"ext_id":0,"ext_name":"","total_count":0,"files":[]}"#.to_owned())
    }

    /// Returns the visible flat row index of `node_idx` in `FlatTreeProjection`, if visible.
    pub fn tree_get_flat_row(&self, node_idx: u32) -> Option<u32> {
        let ui_gen = self.engine_ctx.ui_tree_generation.load(Ordering::Acquire);
        self.flat_projection
            .lock()
            .flat_row_of(node_idx, &self.vsp, ui_gen)
    }

    /// Sets the `VirtualTreeGrid` sort column and direction, returning total visible flat rows.
    pub fn tree_set_sort(&self, column: u32, descending: bool) -> u32 {
        let ui_gen = self.engine_ctx.ui_tree_generation.load(Ordering::Acquire);
        self.flat_projection
            .lock()
            .set_sort(column, descending, &self.vsp, ui_gen)
    }

    /// Toggles expansion of `node_idx` in `FlatTreeProjection`, returning total visible flat rows.
    pub fn tree_toggle_expand(&self, node_idx: u32) -> u32 {
        let ui_gen = self.engine_ctx.ui_tree_generation.load(Ordering::Acquire);
        self.flat_projection
            .lock()
            .toggle_expand(node_idx, &self.vsp, ui_gen)
    }

    /// Expands all ancestors of `node_idx`, returning total visible flat rows.
    pub fn tree_expand_to_node(&self, node_idx: u32) -> u32 {
        let ui_gen = self.engine_ctx.ui_tree_generation.load(Ordering::Acquire);
        self.flat_projection
            .lock()
            .expand_to_node(node_idx, &self.vsp, ui_gen)
    }

    /// Returns total visible flat row count.
    pub fn tree_visible_row_count(&self) -> u32 {
        let ui_gen = self.engine_ctx.ui_tree_generation.load(Ordering::Acquire);
        self.flat_projection
            .lock()
            .visible_row_count(&self.vsp, ui_gen)
    }

    /// Fetches up to `row_count` visible flat rows starting at `start_flat_row`.
    pub fn tree_fetch_viewport(&self, start_flat_row: u32, row_count: u32) -> Vec<UiRowData> {
        let ui_gen = self.engine_ctx.ui_tree_generation.load(Ordering::Acquire);
        let state = self.session_state.load(Ordering::Acquire);
        let engine = self.active_engine.load(Ordering::Acquire);
        self.flat_projection.lock().fetch_viewport(
            start_flat_row,
            row_count,
            &self.vsp,
            &self.ext_stats,
            &self.engine_ctx.dir_scan_tracker,
            state,
            engine,
            ui_gen,
        )
    }

    /// Reconstructs the full UTF-8 path for `node_idx`.
    #[must_use]
    pub fn node_get_full_path(&self, node_idx: u32) -> Option<String> {
        proj_node_full_path(&self.vsp, node_idx)
    }

    /// Returns `UiRowData` details for `node_idx`.
    #[must_use]
    pub fn node_get_details(&self, node_idx: u32) -> Option<UiRowData> {
        let expanded = self.flat_projection.lock().is_expanded(node_idx);
        let state = self.session_state.load(Ordering::Acquire);
        let engine = self.active_engine.load(Ordering::Acquire);
        proj_node_details(
            &self.vsp,
            &self.ext_stats,
            &self.engine_ctx.dir_scan_tracker,
            state,
            engine,
            expanded,
            node_idx,
        )
    }

    /// Marks `node_idx` as deleted under `tree_mutex`, subtracting active sizes up ancestors in
    /// $O(D)$ time and unlinking it so the exact tree math invariant holds.
    pub fn node_mark_deleted(&self, node_idx: u32) -> Result<(), VspError> {
        proj_node_mark_deleted(&self.vsp, &self.engine_ctx, &self.ext_stats, node_idx)?;
        self.flat_projection.lock().invalidate();
        Ok(())
    }

    fn enqueue_deferred_subdirs(&self, subdirs: Vec<u32>) {
        let clean = self.filter_unscanned_unique_subdirs(subdirs);
        if clean.is_empty() {
            return;
        }
        let mut newly_added = Vec::new();
        {
            let mut deferred = self.deferred_unexcluded_subdirs.lock();
            let existing: HashSet<u32> = deferred.iter().copied().collect();
            for idx in clean {
                if !existing.contains(&idx) {
                    deferred.push(idx);
                    newly_added.push(idx);
                }
            }
        }
        if !newly_added.is_empty()
            && !self.pause_requested.load(Ordering::Acquire)
            && self.session_state.load(Ordering::Acquire) == SESSION_STATE_PAUSED_CLEAN
            && self.active_engine.load(Ordering::Acquire) == ACTIVE_ENGINE_DIR_TRAVERSAL
        {
            for idx in newly_added {
                if self.vsp.pending_queue().push(idx).is_err() {
                    self.vsp.update_header(|h| {
                        h.flags |= VSP_FLAG_QUEUE_REBUILD_FROM_ARENA;
                    });
                    break;
                }
            }
            let _ = self.vsp.commit_paused_clean();
        }
    }

    /// M4 hook interface: allows incremental Engine B completion of un-excluded subtrees.
    pub fn spawn_engine_b_subdirs(&self, subdirs: Vec<u32>) {
        if subdirs.is_empty() {
            return;
        }
        let current = self.session_state.load(Ordering::Acquire);
        let pause_pending = self.pause_requested.load(Ordering::Acquire);
        if pause_pending
            || current == SESSION_STATE_PAUSED_CLEAN
            || current == SESSION_STATE_IDLE
            || current == SESSION_STATE_ERROR
        {
            self.enqueue_deferred_subdirs(subdirs);
            return;
        }
        if current == SESSION_STATE_SCANNING || pause_pending {
            let _ = self.pause_and_wait_for_commit();
            let preserve_engine_a =
                self.active_engine.load(Ordering::Acquire) == ACTIVE_ENGINE_RAW_MFT;
            let mut existing = if preserve_engine_a {
                Vec::new()
            } else {
                prepare_resume_queue(&self.engine_ctx)
            };
            existing.extend(subdirs);
            let clean = self.filter_unscanned_unique_subdirs(existing);
            if clean.is_empty() {
                if !preserve_engine_a {
                    self.finish_completed_state();
                }
                return;
            }
            self.session_state
                .store(SESSION_STATE_SCANNING, Ordering::Release);
            if preserve_engine_a {
                self.vsp.update_header(|h| {
                    h.session_state = SESSION_STATE_SCANNING;
                });
            } else {
                self.active_engine
                    .store(ACTIVE_ENGINE_DIR_TRAVERSAL, Ordering::Release);
                self.vsp.update_header(|h| {
                    h.session_state = SESSION_STATE_SCANNING;
                    h.active_engine = ACTIVE_ENGINE_DIR_TRAVERSAL;
                });
            }
            self.scan_timing.lock().start();
            self.launch_engine_b_and_checkpoint_mode(clean, preserve_engine_a);
        } else {
            let clean = self.filter_unscanned_unique_subdirs(subdirs);
            if clean.is_empty() {
                return;
            }
            let preserve_engine_a = current != SESSION_STATE_COMPLETED
                && self.active_engine.load(Ordering::Acquire) == ACTIVE_ENGINE_RAW_MFT;
            self.engine_ctx.reconstruct_indices_from_arena();
            self.session_state
                .store(SESSION_STATE_SCANNING, Ordering::Release);
            if preserve_engine_a {
                // Keep `active_engine = ACTIVE_ENGINE_RAW_MFT` and `mft_resume_record_cursor` intact
                // so subsequent resume continues Engine A from its cursor.
                self.vsp.update_header(|h| {
                    h.session_state = SESSION_STATE_SCANNING;
                });
            } else {
                self.active_engine
                    .store(ACTIVE_ENGINE_DIR_TRAVERSAL, Ordering::Release);
                self.vsp.update_header(|h| {
                    h.session_state = SESSION_STATE_SCANNING;
                    h.active_engine = ACTIVE_ENGINE_DIR_TRAVERSAL;
                });
            }
            self.scan_timing.lock().start();
            self.launch_engine_b_and_checkpoint_mode(clean, preserve_engine_a);
        }
    }

    fn filter_unscanned_unique_subdirs(&self, subdirs: Vec<u32>) -> Vec<u32> {
        let arena = self.vsp.node_arena();
        let mut seen = HashSet::with_capacity(subdirs.len());
        let mut out = Vec::with_capacity(subdirs.len());
        for idx in subdirs {
            if !seen.insert(idx) {
                continue;
            }
            if let Some(node) = arena.read_node(idx)
                && (node.flags & NODE_FLAG_DIR_SCANNED) == 0
                && !node.is_excluded()
            {
                out.push(idx);
            }
        }
        out
    }

    fn launch_engine_a_and_checkpoint(
        &self,
        source: Box<dyn crate::engine_mft::MftChunkSource>,
        record_size: u32,
        resume_frn: u64,
    ) {
        self.stop_background_threads(ENGINE_CTRL_STOP);
        self.pause_requested.store(false, Ordering::Release);
        self.engine_ctx
            .request_control(crate::engine_dir::ENGINE_CTRL_RUN);

        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 16);

        let checkpoint_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let ckpt_stop_bg = Arc::clone(&checkpoint_stop);
        let ckpt_vsp = Arc::clone(&self.vsp);
        let ckpt_ctx = Arc::clone(&self.engine_ctx);
        let ckpt_state = Arc::clone(&self.session_state);

        let checkpoint_thread = std::thread::Builder::new()
            .name("velospace-ckpt-a".to_owned())
            .spawn(move || {
                let _ = set_thread_eco_qos(true);
                let (lock, cvar) = &*ckpt_stop_bg;
                let mut stopped = lock.lock();
                while !*stopped {
                    let _ = cvar.wait_for(&mut stopped, CHECKPOINT_INTERVAL);
                    if *stopped {
                        break;
                    }
                    if ckpt_state.load(Ordering::Acquire) == SESSION_STATE_SCANNING {
                        let files = ckpt_ctx.scanned_files.load(Ordering::Acquire);
                        let dirs = ckpt_ctx.scanned_dirs.load(Ordering::Acquire);
                        ckpt_vsp.update_directory_meta(|m| {
                            m.scanned_files = files;
                            m.scanned_dirs = dirs;
                        });
                        let _ = ckpt_vsp.flush_and_commit();
                    }
                }
            })
            .ok();

        let coord_vsp = Arc::clone(&self.vsp);
        let coord_ctx = Arc::clone(&self.engine_ctx);
        let coord_excl = Arc::clone(&self.exclusions);
        let coord_ext = Arc::clone(&self.ext_stats);
        let coord_state = Arc::clone(&self.session_state);
        let coord_pause_req = Arc::clone(&self.pause_requested);
        let coord_timing = Arc::clone(&self.scan_timing);
        let coord_ckpt_stop = Arc::clone(&checkpoint_stop);

        let coordinator = std::thread::Builder::new()
            .name("velospace-coord-a".to_owned())
            .spawn(move || {
                let run_result =
                    run_engine_a_stream(&coord_ctx, source, record_size, resume_frn, worker_count);
                coord_timing.lock().stop_and_accumulate();
                match run_result {
                    Ok(EngineARunOutcome::Completed) => {
                        coord_excl.reapply_rules_to_arena(&coord_vsp, &coord_ctx, &coord_ext);
                        let files = coord_ctx.scanned_files.load(Ordering::Acquire);
                        let dirs = coord_ctx.scanned_dirs.load(Ordering::Acquire);
                        coord_vsp.update_directory_meta(|m| {
                            m.scanned_files = files;
                            m.scanned_dirs = dirs;
                        });
                        coord_state.store(SESSION_STATE_COMPLETED, Ordering::Release);
                        let _ = coord_vsp.flush_and_commit_with(|h| {
                            h.session_state = SESSION_STATE_COMPLETED;
                        });
                        coord_ctx.ui_tree_generation.fetch_add(1, Ordering::Release);
                        coord_pause_req.store(false, Ordering::Release);
                        let (lock, cvar) = &*coord_ckpt_stop;
                        *lock.lock() = true;
                        cvar.notify_all();
                    }
                    Ok(EngineARunOutcome::Paused) => {
                        let files = coord_ctx.scanned_files.load(Ordering::Acquire);
                        let dirs = coord_ctx.scanned_dirs.load(Ordering::Acquire);
                        coord_vsp.update_directory_meta(|m| {
                            m.scanned_files = files;
                            m.scanned_dirs = dirs;
                        });
                        coord_state.store(SESSION_STATE_PAUSED_CLEAN, Ordering::Release);
                        let _ = coord_vsp.commit_paused_clean();
                        coord_ctx.ui_tree_generation.fetch_add(1, Ordering::Release);
                        coord_pause_req.store(false, Ordering::Release);
                        let (lock, cvar) = &*coord_ckpt_stop;
                        *lock.lock() = true;
                        cvar.notify_all();
                    }
                    Ok(EngineARunOutcome::Stopped) => {
                        coord_ctx.ui_tree_generation.fetch_add(1, Ordering::Release);
                        coord_pause_req.store(false, Ordering::Release);
                        let (lock, cvar) = &*coord_ckpt_stop;
                        *lock.lock() = true;
                        cvar.notify_all();
                    }
                    Err(_) => {
                        coord_state.store(SESSION_STATE_ERROR, Ordering::Release);
                        coord_ctx.ui_tree_generation.fetch_add(1, Ordering::Release);
                        coord_pause_req.store(false, Ordering::Release);
                        let (lock, cvar) = &*coord_ckpt_stop;
                        *lock.lock() = true;
                        cvar.notify_all();
                    }
                }
            })
            .ok();

        let mut w = self.workers.lock();
        w.coordinator = coordinator;
        w.checkpoint_stop = checkpoint_stop;
        w.checkpoint_thread = checkpoint_thread;
    }

    fn launch_engine_b_and_checkpoint(&self, seed_dirs: Vec<u32>) {
        self.launch_engine_b_and_checkpoint_mode(seed_dirs, false);
    }

    fn launch_engine_b_and_checkpoint_mode(&self, seed_dirs: Vec<u32>, preserve_engine_a: bool) {
        self.stop_background_threads(ENGINE_CTRL_STOP);
        self.pause_requested.store(false, Ordering::Release);

        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 16);

        let runner = EngineBRunner::spawn(Arc::clone(&self.engine_ctx), seed_dirs, worker_count);

        let checkpoint_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let ckpt_stop_bg = Arc::clone(&checkpoint_stop);
        let ckpt_vsp = Arc::clone(&self.vsp);
        let ckpt_ctx = Arc::clone(&self.engine_ctx);
        let ckpt_state = Arc::clone(&self.session_state);

        let checkpoint_thread = std::thread::Builder::new()
            .name("velospace-ckpt".to_owned())
            .spawn(move || {
                // Run background 5s checkpoint thread under EcoQoS (E-Cores).
                let _ = set_thread_eco_qos(true);
                let (lock, cvar) = &*ckpt_stop_bg;
                let mut stopped = lock.lock();
                while !*stopped {
                    let _ = cvar.wait_for(&mut stopped, CHECKPOINT_INTERVAL);
                    if *stopped {
                        break;
                    }
                    if ckpt_state.load(Ordering::Acquire) == SESSION_STATE_SCANNING {
                        let files = ckpt_ctx.scanned_files.load(Ordering::Acquire);
                        let dirs = ckpt_ctx.scanned_dirs.load(Ordering::Acquire);
                        ckpt_vsp.update_directory_meta(|m| {
                            m.scanned_files = files;
                            m.scanned_dirs = dirs;
                        });
                        let _ = ckpt_vsp.flush_and_commit();
                    }
                }
            })
            .ok();

        let coord_vsp = Arc::clone(&self.vsp);
        let coord_ctx = Arc::clone(&self.engine_ctx);
        let coord_state = Arc::clone(&self.session_state);
        let coord_pause_req = Arc::clone(&self.pause_requested);
        let coord_timing = Arc::clone(&self.scan_timing);
        let coord_ckpt_stop = Arc::clone(&checkpoint_stop);

        let coordinator = std::thread::Builder::new()
            .name("velospace-coord".to_owned())
            .spawn(move || {
                let run_result = runner.join();
                coord_timing.lock().stop_and_accumulate();
                match run_result {
                    Ok(EngineBRunOutcome::Completed) => {
                        let files = coord_ctx.scanned_files.load(Ordering::Acquire);
                        let dirs = coord_ctx.scanned_dirs.load(Ordering::Acquire);
                        coord_vsp.update_directory_meta(|m| {
                            m.scanned_files = files;
                            m.scanned_dirs = dirs;
                        });
                        if preserve_engine_a {
                            // Keep paused Engine A state & cursor intact after un-excluded subdir completion.
                            coord_state.store(SESSION_STATE_PAUSED_CLEAN, Ordering::Release);
                            let _ = coord_vsp.commit_paused_clean();
                        } else {
                            coord_ctx.dir_scan_tracker.clear();
                            coord_state.store(SESSION_STATE_COMPLETED, Ordering::Release);
                            let _ = coord_vsp.flush_and_commit_with(|h| {
                                h.session_state = SESSION_STATE_COMPLETED;
                            });
                        }
                    }
                    Ok(EngineBRunOutcome::Paused) => {
                        let files = coord_ctx.scanned_files.load(Ordering::Acquire);
                        let dirs = coord_ctx.scanned_dirs.load(Ordering::Acquire);
                        coord_vsp.update_directory_meta(|m| {
                            m.scanned_files = files;
                            m.scanned_dirs = dirs;
                        });
                        coord_state.store(SESSION_STATE_PAUSED_CLEAN, Ordering::Release);
                        let _ = coord_vsp.commit_paused_clean();
                    }
                    Ok(EngineBRunOutcome::Stopped) | Err(_) => {}
                }
                coord_ctx.ui_tree_generation.fetch_add(1, Ordering::Release);
                coord_pause_req.store(false, Ordering::Release);
                let (lock, cvar) = &*coord_ckpt_stop;
                *lock.lock() = true;
                cvar.notify_all();
            })
            .ok();

        let mut w = self.workers.lock();
        w.coordinator = coordinator;
        w.checkpoint_stop = checkpoint_stop;
        w.checkpoint_thread = checkpoint_thread;
    }

    fn finish_completed_state(&self) {
        self.record_elapsed_scan_time();
        self.engine_ctx.dir_scan_tracker.clear();
        self.session_state
            .store(SESSION_STATE_COMPLETED, Ordering::Release);
        let _ = self.vsp.flush_and_commit_with(|h| {
            h.session_state = SESSION_STATE_COMPLETED;
        });
        self.engine_ctx
            .ui_tree_generation
            .fetch_add(1, Ordering::Release);
    }

    fn record_elapsed_scan_time(&self) {
        self.scan_timing.lock().stop_and_accumulate();
    }

    fn stop_checkpoint_thread(&self) {
        let (stop_pair, ckpt_handle) = {
            let mut w = self.workers.lock();
            (Arc::clone(&w.checkpoint_stop), w.checkpoint_thread.take())
        };
        {
            let (lock, cvar) = &*stop_pair;
            *lock.lock() = true;
            cvar.notify_all();
        }
        if let Some(h) = ckpt_handle {
            let _ = h.join();
        }
    }

    fn stop_background_threads(&self, ctrl: u8) {
        self.engine_ctx.request_control(ctrl);
        let (coord_handle, stop_pair, ckpt_handle) = {
            let mut w = self.workers.lock();
            (
                w.coordinator.take(),
                Arc::clone(&w.checkpoint_stop),
                w.checkpoint_thread.take(),
            )
        };
        if let Some(h) = coord_handle {
            let _ = h.join();
        }
        {
            let (lock, cvar) = &*stop_pair;
            *lock.lock() = true;
            cvar.notify_all();
        }
        if let Some(h) = ckpt_handle {
            let _ = h.join();
        }
    }
}

fn compute_progress_permille(
    state: u32,
    volume_total: u64,
    volume_free: u64,
    total_allocated: u64,
) -> u16 {
    if state == SESSION_STATE_COMPLETED {
        return 1000;
    }
    let used = volume_total.saturating_sub(volume_free);
    if used == 0 {
        return 0;
    }
    let permille = ((u128::from(total_allocated) * 1000) / u128::from(used)).min(999);
    permille as u16
}

fn hash_subtree_iterative(
    root_idx: u32,
    arena: &crate::ChunkedNodeArena,
    pool: &crate::StringPool,
) -> u64 {
    enum Frame {
        Enter(u32),
        Exit(u32, usize),
    }

    let mut stack = vec![Frame::Enter(root_idx)];
    let mut hash_stack: Vec<(bool, Vec<u8>, u64)> = Vec::new();

    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Enter(idx) => {
                let Some(node) = arena.get(idx) else {
                    continue;
                };
                if node.is_dir() {
                    let base_len = hash_stack.len();
                    stack.push(Frame::Exit(idx, base_len));
                    let mut child = node.first_child_idx;
                    while child != NO_NODE {
                        stack.push(Frame::Enter(child));
                        child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
                    }
                } else {
                    let name = pool
                        .get_bytes(node.name_offset, node.name_len)
                        .unwrap_or(&[])
                        .to_vec();
                    let leaf_hash = hash_single_node(idx == root_idx, &name, node, &[]);
                    hash_stack.push((false, name, leaf_hash));
                }
            }
            Frame::Exit(idx, base_len) => {
                let Some(node) = arena.get(idx) else {
                    continue;
                };
                let mut children: Vec<(bool, Vec<u8>, u64)> = hash_stack.drain(base_len..).collect();
                children.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                let child_hashes: Vec<u64> = children.iter().map(|c| c.2).collect();
                let name = pool
                    .get_bytes(node.name_offset, node.name_len)
                    .unwrap_or(&[])
                    .to_vec();
                let dir_hash = hash_single_node(idx == root_idx, &name, node, &child_hashes);
                hash_stack.push((true, name, dir_hash));
            }
        }
    }

    hash_stack.pop().map_or(0, |v| v.2)
}

fn hash_single_node(is_root: bool, name: &[u8], node: &FileNode, child_hashes: &[u64]) -> u64 {
    let mut buf = Vec::with_capacity(64 + name.len() + child_hashes.len() * 8);
    if is_root {
        buf.extend_from_slice(b"__ROOT__");
    } else {
        buf.extend_from_slice(name);
    }
    buf.extend_from_slice(&node.logical_size.to_le_bytes());
    buf.extend_from_slice(&node.allocated_size.to_le_bytes());
    buf.extend_from_slice(&node.descendant_files.to_le_bytes());
    buf.extend_from_slice(&node.descendant_dirs.to_le_bytes());
    buf.extend_from_slice(&(node.flags & !crate::NODE_FLAG_PLACEHOLDER).to_le_bytes());
    for &ch in child_hashes {
        buf.extend_from_slice(&ch.to_le_bytes());
    }
    xxh3_64(&buf)
}

fn probe_usn_journal_optional(root_path: &str) -> Option<(u64, i64)> {
    let prov = Win32UsnDeltaProvider::open_for_root(root_path).ok()?;
    let state = prov.query_journal().ok()?;
    Some((state.journal_id, state.next_usn))
}

fn to_wide_null_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

fn normalize_scan_root(path: &Path) -> Result<String, VspError> {
    let raw = path.to_string_lossy();
    let wide = to_wide_null_str(&raw);
    // SAFETY: Querying required buffer length for `GetFullPathNameW`.
    let needed = unsafe { GetFullPathNameW(PCWSTR(wide.as_ptr()), None, None) };
    if needed == 0 {
        return Ok(raw.into_owned());
    }
    let mut out = vec![0u16; needed as usize + 1];
    // SAFETY: `out` has capacity `needed + 1`.
    let len = unsafe { GetFullPathNameW(PCWSTR(wide.as_ptr()), Some(&mut out), None) };
    if len == 0 {
        return Ok(raw.into_owned());
    }
    let mut s = String::from_utf16_lossy(&out[..len as usize]);
    // Strip trailing backslash for subdirectories (`C:\foo\` -> `C:\foo`), keeping drive root `C:\`.
    if s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    Ok(s)
}

fn detect_os_drive_letter() -> Option<u8> {
    std::env::var_os("SystemDrive").and_then(|val| {
        let s = val.to_string_lossy();
        s.as_bytes().first().map(u8::to_ascii_uppercase)
    })
}

fn is_path_on_os_volume(path: &str, os_drive: Option<u8>) -> bool {
    let Some(os_letter) = os_drive else {
        return false;
    };
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return bytes[0].to_ascii_uppercase() == os_letter;
    }
    if bytes.len() >= 6 && bytes.starts_with(br"\\?\") && bytes[5] == b':' {
        return bytes[4].to_ascii_uppercase() == os_letter;
    }
    false
}

fn is_local_drive_root(normalized_root: &str, drive_type: u32) -> bool {
    const DRIVE_REMOVABLE_TYPE: u32 = 2;
    const DRIVE_FIXED_TYPE: u32 = 3;
    if drive_type != DRIVE_FIXED_TYPE && drive_type != DRIVE_REMOVABLE_TYPE {
        return false;
    }
    let b = normalized_root.as_bytes();
    (b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\')
        || (b.len() == 7
            && b.starts_with(br"\\?\")
            && b[4].is_ascii_alphabetic()
            && b[5] == b':'
            && b[6] == b'\\')
}

fn volume_root_from_path(path: &str) -> Option<String> {
    let b = path.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        return Some(format!("{}:\\", b[0] as char));
    }
    if b.len() >= 6 && b.starts_with(br"\\?\") && b[5] == b':' {
        return Some(format!("{}:\\", b[4] as char));
    }
    None
}

fn query_volume_info_for_root(root_str: &str, os_drive_letter: Option<u8>) -> Option<VolumeInfo> {
    let wide_root = to_wide_null_str(root_str);
    // SAFETY: `wide_root` is NUL-terminated UTF-16.
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(wide_root.as_ptr())) };

    let mut label_buf = [0u16; 260];
    let mut fs_buf = [0u16; 64];
    let mut serial32 = 0u32;

    // SAFETY: All pointers and slice buffers are valid for `GetVolumeInformationW`.
    let vol_ok = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide_root.as_ptr()),
            Some(&mut label_buf),
            Some(&mut serial32),
            None,
            None,
            Some(&mut fs_buf),
        )
    };
    if vol_ok.is_err() {
        return None;
    }

    let label_len = label_buf.iter().position(|&c| c == 0).unwrap_or(0);
    let fs_len = fs_buf.iter().position(|&c| c == 0).unwrap_or(0);
    let volume_label = String::from_utf16_lossy(&label_buf[..label_len]);
    let filesystem_name = String::from_utf16_lossy(&fs_buf[..fs_len]);

    let mut total_bytes = 0u64;
    let mut free_bytes = 0u64;
    // SAFETY: Valid NUL-terminated root path and out-pointers.
    unsafe {
        let _ = GetDiskFreeSpaceExW(
            PCWSTR(wide_root.as_ptr()),
            None,
            Some(&mut total_bytes),
            Some(&mut free_bytes),
        );
    }

    let mut sectors_per_cluster = 0u32;
    let mut bytes_per_sector = 0u32;
    // SAFETY: Valid NUL-terminated root path and out-pointers.
    unsafe {
        let _ = GetDiskFreeSpaceW(
            PCWSTR(wide_root.as_ptr()),
            Some(&mut sectors_per_cluster),
            Some(&mut bytes_per_sector),
            None,
            None,
        );
    }
    let cluster_size_bytes = sectors_per_cluster
        .saturating_mul(bytes_per_sector)
        .max(4096);

    // Try querying full 64-bit VolumeSerialNumber via `FileIdInfo`.
    let mut serial64 = u64::from(serial32);
    let mut nt_buf = Vec::new();
    if build_nt_path_utf16(root_str, core::iter::empty::<&[u8]>(), &mut nt_buf).is_ok()
        && let Ok(h) = open_directory_nt(&mut nt_buf, false)
    {
        let mut id_info = FILE_ID_INFO::default();
        // SAFETY: `h.raw()` is an open directory handle and `id_info` matches `FileIdInfo`.
        let res = unsafe {
            GetFileInformationByHandleEx(
                h.raw(),
                FileIdInfo,
                (&raw mut id_info).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if res.is_ok() && id_info.VolumeSerialNumber != 0 {
            serial64 = id_info.VolumeSerialNumber;
        }
    }

    let is_ntfs = filesystem_name.eq_ignore_ascii_case("NTFS");
    let is_os_volume = is_path_on_os_volume(root_str, os_drive_letter);

    Some(VolumeInfo {
        root_path: root_str.to_owned(),
        volume_label,
        filesystem_name,
        volume_serial_number: serial64,
        total_bytes,
        free_bytes,
        cluster_size_bytes,
        drive_type,
        is_ntfs,
        is_os_volume,
    })
}

fn probe_target_volume_and_root(normalized_root: &str) -> Result<(VolumeInfo, u64), VspError> {
    let mut nt_buf = Vec::new();
    build_nt_path_utf16(normalized_root, core::iter::empty::<&[u8]>(), &mut nt_buf)?;
    let handle = open_directory_nt(&mut nt_buf, false).map_err(|status| VspError::Win32 {
        context: "NtOpenFile(scan root)",
        code: status.0 as u32,
    })?;

    let mut id_info = FILE_ID_INFO::default();
    // SAFETY: `handle.raw()` is a valid directory handle and `id_info` matches `FileIdInfo`.
    let id_ok = unsafe {
        GetFileInformationByHandleEx(
            handle.raw(),
            FileIdInfo,
            (&raw mut id_info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    drop(handle);

    let root_file_id_64 = if id_ok.is_ok() {
        file_id_128_to_u64(&id_info.FileId.Identifier)
    } else {
        0
    };

    let os_drive = detect_os_drive_letter();
    let mut vol_info = volume_root_from_path(normalized_root)
        .and_then(|vr| query_volume_info_for_root(&vr, os_drive))
        .unwrap_or(VolumeInfo {
            root_path: normalized_root.to_owned(),
            volume_label: String::new(),
            filesystem_name: String::new(),
            volume_serial_number: if id_ok.is_ok() {
                id_info.VolumeSerialNumber
            } else {
                0
            },
            total_bytes: 0,
            free_bytes: 0,
            cluster_size_bytes: 4096,
            drive_type: 0,
            is_ntfs: false,
            is_os_volume: is_path_on_os_volume(normalized_root, os_drive),
        });

    if id_ok.is_ok() && id_info.VolumeSerialNumber != 0 {
        vol_info.volume_serial_number = id_info.VolumeSerialNumber;
    }

    Ok((vol_info, root_file_id_64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_discovery_returns_at_least_one_volume() {
        let vols = ScanSession::list_volumes().expect("list_volumes should succeed");
        assert!(!vols.is_empty(), "expected at least one logical volume on Windows");
    }

    #[test]
    fn completed_scan_freezes_throughput_counter() {
        let base = std::env::temp_dir().join(format!(
            "velospace_throughput_freeze_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        for i in 0..20 {
            std::fs::write(base.join(format!("f_{i}.txt")), b"hello").unwrap();
        }
        let vsp_path = base.join("freeze.vsp");
        let session = ScanSession::start_with_vsp_path(&base, &vsp_path, false)
            .expect("start_with_vsp_path");
        session.wait_until_finished();

        let snap1 = session.telemetry();
        assert_eq!(snap1.session_state, SESSION_STATE_COMPLETED);
        assert!(snap1.throughput_files_per_sec > 0);

        std::thread::sleep(Duration::from_millis(80));
        let snap2 = session.telemetry();
        assert_eq!(
            snap1.throughput_files_per_sec, snap2.throughput_files_per_sec,
            "throughput must stay frozen after scan completion"
        );

        drop(session);
        let _ = std::fs::remove_dir_all(&base);
    }
}
