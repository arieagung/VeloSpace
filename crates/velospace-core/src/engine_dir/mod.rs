//! Engine B: `NtQueryDirectoryFileEx` + lock-free work-stealing directory traversal,
//! hardlink deduplication, cloud placeholder & reparse cycle breaking, and pause/resume.

pub mod cloud_reparse;
pub mod nt_dir_query;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;

use arc_swap::ArcSwap;
use crossbeam_deque::{Injector, Steal, Stealer, Worker};
use crossbeam_utils::Backoff;
use parking_lot::{Mutex, RwLock, RwLockReadGuard};

use crate::{
    ACTIVE_ENGINE_RAW_MFT, ChunkedNodeArena, FileNode, NODE_FLAG_ANCESTOR_EXCLUDED,
    NODE_FLAG_DIR_SCANNED, NODE_FLAG_IS_CLOUD_ONLINE, NODE_FLAG_IS_DIR, NODE_FLAG_IS_EXCLUDED,
    NODE_FLAG_IS_HARDLINK_EXTRA, NODE_FLAG_IS_REPARSE_POINT, NODE_FLAG_IS_SYSTEM_PROTECTED,
    NODE_FLAG_PLACEHOLDER, NO_NODE, ROW_FLAG_SCAN_DONE, ROW_FLAG_SCAN_QUEUED,
    ROW_FLAG_SCAN_RUNNING, SESSION_STATE_PAUSED_CLEAN, SESSION_STATE_SCANNING, StringPool,
    VSP_FLAG_QUEUE_REBUILD_FROM_ARENA, VspError, VspSessionFile,
};
use crate::privileges::set_thread_eco_qos;

use cloud_reparse::{
    VisitedDirSet, is_blocking_reparse_point, is_cloud_unhydrated, is_system_protected_path_or_attr,
};
use nt_dir_query::{
    AlignedDirBuf, DirEntryView, EnumDirStatus, build_nt_path_utf16, enumerate_directory,
    open_directory_nt,
};

/// Run-control signal checked by Engine B workers at every 64 KB buffer boundary.
pub const ENGINE_CTRL_RUN: u8 = 0;
pub const ENGINE_CTRL_PAUSE: u8 = 1;
pub const ENGINE_CTRL_STOP: u8 = 2;

/// Hook trait for RCU exclusion filtering (implemented by `exclusion.rs` in M4).
pub trait ExclusionFilter: Send + Sync {
    /// Returns `true` if a directory entry (`name_utf8` at `full_path_utf8`) is excluded.
    fn is_excluded_dir(&self, node_idx: u32, name_utf8: &str, full_path_utf8: &str) -> bool;
}

/// Default no-op exclusion filter used before M4 RCU exclusions are wired.
#[derive(Copy, Clone, Debug, Default)]
pub struct NoopExclusionFilter;

impl ExclusionFilter for NoopExclusionFilter {
    #[inline]
    fn is_excluded_dir(&self, _node_idx: u32, _name_utf8: &str, _full_path_utf8: &str) -> bool {
        false
    }
}

/// Hook trait for file extension interning and size breakdown (implemented by `ext_stats.rs` in M4).
pub trait ExtRecorder: Send + Sync {
    /// Returns an interned `ext_id` (`0` = none) and records file sizes.
    fn intern_and_record(&self, name_utf8: &[u8], allocated_size: u64, logical_size: u64) -> u16;
}

/// Default no-op extension recorder used before M4 extension stats are wired.
#[derive(Copy, Clone, Debug, Default)]
pub struct NoopExtRecorder;

impl ExtRecorder for NoopExtRecorder {
    #[inline]
    fn intern_and_record(&self, _name_utf8: &[u8], _allocated_size: u64, _logical_size: u64) -> u16 {
        0
    }
}

/// Sharded concurrent `HashSet<u64>` tracking seen non-directory File IDs for hardlink dedup.
pub struct SeenFileIds {
    shards: Vec<Mutex<HashSet<u64>>>,
}

impl Default for SeenFileIds {
    fn default() -> Self {
        Self::new()
    }
}

impl SeenFileIds {
    const SHARD_COUNT: usize = 64;

    #[must_use]
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(Self::SHARD_COUNT);
        for _ in 0..Self::SHARD_COUNT {
            shards.push(Mutex::new(HashSet::new()));
        }
        Self { shards }
    }

    #[inline]
    fn shard_idx(file_id_64: u64) -> usize {
        let mixed = file_id_64.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        ((mixed >> 32) as usize ^ (mixed as usize)) & (Self::SHARD_COUNT - 1)
    }

    /// Attempts to claim `file_id_64`. Returns `true` if newly claimed (or `0`), `false` if already
    /// seen (duplicate hardlink).
    #[must_use]
    pub fn try_claim(&self, file_id_64: u64) -> bool {
        if file_id_64 == 0 {
            return true;
        }
        self.shards[Self::shard_idx(file_id_64)]
            .lock()
            .insert(file_id_64)
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            shard.lock().clear();
        }
    }

    /// Reconstructs `seen_file_ids` from `NodeArena[0..node_count]` BEFORE resuming workers.
    pub fn reconstruct_from_arena(&self, arena: &ChunkedNodeArena) {
        let count = arena.node_count();
        for idx in 0..count {
            if let Some(node) = arena.get(idx)
                && (node.flags & (NODE_FLAG_IS_DIR | NODE_FLAG_IS_HARDLINK_EXTRA)) == 0
                && node.file_id_64 != 0
            {
                let _ = self.try_claim(node.file_id_64);
            }
        }
    }
}

/// Lock-free swappable wrapper around `Arc<dyn ExclusionFilter>`.
pub struct ExclusionFilterSlot(pub Arc<dyn ExclusionFilter>);

/// Lock-free swappable wrapper around `Arc<dyn ExtRecorder>`.
pub struct ExtRecorderSlot(pub Arc<dyn ExtRecorder>);

#[derive(Default)]
struct DirScanState {
    /// Exact set of unfinished directory `NodeIndex`es currently counted in `pending_subtree`.
    pending_dirs: HashSet<u32>,
    /// Number of unfinished directories in each directory's subtree (removed when `0`).
    pending_subtree: HashMap<u32, u32>,
    /// Number of worker threads currently scanning each directory or a descendant (removed when `0`).
    active_subtree: HashMap<u32, u32>,
}

/// Read guard over live directory scan state for UI viewport flag injection.
pub struct DirScanReadView<'a> {
    state: RwLockReadGuard<'a, DirScanState>,
}

impl DirScanReadView<'_> {
    /// Computes the runtime UI-only `ROW_FLAG_SCAN_*` bit for a row without mutating `FileNode`.
    #[must_use]
    pub fn row_scan_flag(
        &self,
        node_idx: u32,
        node_flags: u32,
        session_state: u32,
        active_engine: u32,
    ) -> u32 {
        let skip_mask =
            NODE_FLAG_IS_REPARSE_POINT | NODE_FLAG_IS_EXCLUDED | NODE_FLAG_ANCESTOR_EXCLUDED;
        if (node_flags & NODE_FLAG_IS_DIR) == 0
            || (node_flags & skip_mask) != 0
            || (session_state != SESSION_STATE_SCANNING
                && session_state != SESSION_STATE_PAUSED_CLEAN)
        {
            return 0;
        }

        if active_engine == ACTIVE_ENGINE_RAW_MFT {
            if session_state == SESSION_STATE_PAUSED_CLEAN
                || (node_flags & NODE_FLAG_PLACEHOLDER) != 0
            {
                return ROW_FLAG_SCAN_QUEUED;
            }
            return ROW_FLAG_SCAN_RUNNING;
        }

        let pending = self
            .state
            .pending_subtree
            .get(&node_idx)
            .copied()
            .unwrap_or(0);
        let active = self
            .state
            .active_subtree
            .get(&node_idx)
            .copied()
            .unwrap_or(0);
        let self_scanned = (node_flags & NODE_FLAG_DIR_SCANNED) != 0;

        if session_state == SESSION_STATE_SCANNING {
            if active > 0 {
                ROW_FLAG_SCAN_RUNNING
            } else if pending > 0 {
                if self_scanned {
                    ROW_FLAG_SCAN_RUNNING
                } else {
                    ROW_FLAG_SCAN_QUEUED
                }
            } else if self_scanned {
                ROW_FLAG_SCAN_DONE
            } else {
                ROW_FLAG_SCAN_QUEUED
            }
        } else if pending > 0 || !self_scanned {
            ROW_FLAG_SCAN_QUEUED
        } else {
            ROW_FLAG_SCAN_DONE
        }
    }
}

/// Tracks per-subtree queued and active directory scan counts during Engine B traversal.
#[derive(Default)]
pub struct DirScanTracker {
    state: RwLock<DirScanState>,
}

impl DirScanTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        let mut g = self.state.write();
        g.pending_dirs.clear();
        g.pending_subtree.clear();
        g.active_subtree.clear();
    }

    /// Resets tracker state from initial/resumed seed directories.
    pub fn reset_from_seeds(&self, arena: &ChunkedNodeArena, seed_dirs: &[u32]) {
        let mut g = self.state.write();
        g.pending_dirs.clear();
        g.pending_subtree.clear();
        g.active_subtree.clear();

        let skip_mask = NODE_FLAG_DIR_SCANNED
            | NODE_FLAG_IS_REPARSE_POINT
            | NODE_FLAG_IS_EXCLUDED
            | NODE_FLAG_ANCESTOR_EXCLUDED;

        for &dir_idx in seed_dirs {
            let Some(node) = arena.get(dir_idx) else {
                continue;
            };
            if !node.is_dir() || (node.flags & skip_mask) != 0 {
                continue;
            }
            if !g.pending_dirs.insert(dir_idx) {
                continue;
            }

            let mut cursor = dir_idx;
            let mut hops = 0usize;
            while cursor != NO_NODE && hops < 4096 {
                let Some(cn) = arena.get(cursor) else {
                    break;
                };
                if cn.is_excluded() && cursor != dir_idx {
                    break;
                }
                *g.pending_subtree.entry(cursor).or_insert(0) += 1;
                cursor = cn.parent_idx;
                hops += 1;
            }
        }
    }

    /// Reconstructs pending subtree counts from unscanned arena directories (used by `open_inspect`).
    pub fn rebuild_from_arena(&self, arena: &ChunkedNodeArena) {
        let count = arena.node_count();
        let skip_mask = NODE_FLAG_DIR_SCANNED
            | NODE_FLAG_IS_REPARSE_POINT
            | NODE_FLAG_IS_EXCLUDED
            | NODE_FLAG_ANCESTOR_EXCLUDED;
        let mut seeds = Vec::new();
        for idx in 0..count {
            if let Some(node) = arena.get(idx)
                && node.is_dir()
                && (node.flags & skip_mask) == 0
            {
                seeds.push(idx);
            }
        }
        self.reset_from_seeds(arena, &seeds);
    }

    /// Marks `dir_idx` and all its ancestors up to root as having an active worker, returning the chain.
    pub fn enter_dir(&self, dir_idx: u32, arena: &ChunkedNodeArena) -> Vec<u32> {
        let mut chain = Vec::with_capacity(16);
        let mut cursor = dir_idx;
        let mut hops = 0usize;
        while cursor != NO_NODE && hops < 4096 {
            let Some(cn) = arena.get(cursor) else {
                break;
            };
            chain.push(cursor);
            cursor = cn.parent_idx;
            hops += 1;
        }
        if !chain.is_empty() {
            let mut g = self.state.write();
            for &anc in &chain {
                *g.active_subtree.entry(anc).or_insert(0) += 1;
            }
        }
        chain
    }

    /// Decrements `active_subtree` along `chain` without altering `pending_dirs` (used on pause/unwind).
    pub fn exit_active_only(&self, chain: &[u32]) {
        if chain.is_empty() {
            return;
        }
        let mut g = self.state.write();
        Self::dec_active_chain(&mut g, chain);
    }

    /// Completes `dir_idx`, optionally releases `active_chain`, and registers `new_subdirs` atomically.
    pub fn finish_dir(
        &self,
        dir_idx: u32,
        new_subdirs: &[u32],
        arena: &ChunkedNodeArena,
        active_chain: Option<&[u32]>,
    ) {
        let mut g = self.state.write();
        if let Some(chain) = active_chain {
            Self::dec_active_chain(&mut g, chain);
        }

        let was_pending = i64::from(g.pending_dirs.remove(&dir_idx));
        let mut added = 0i64;
        for &sub in new_subdirs {
            if g.pending_dirs.insert(sub) {
                *g.pending_subtree.entry(sub).or_insert(0) += 1;
                added += 1;
            }
        }

        let net_delta = added - was_pending;
        if net_delta != 0 {
            let mut cursor = dir_idx;
            let mut hops = 0usize;
            while cursor != NO_NODE && hops < 4096 {
                Self::apply_pending_delta(&mut g.pending_subtree, cursor, net_delta);
                let Some(cn) = arena.get(cursor) else {
                    break;
                };
                if cn.is_excluded() && cursor != dir_idx {
                    break;
                }
                cursor = cn.parent_idx;
                hops += 1;
            }
        }
    }

    /// Cancels pending counts for a subtree that was excluded or deleted before completion.
    pub fn cancel_subtree(
        &self,
        root_parent_idx: u32,
        cancelled_nodes: &[u32],
        arena: &ChunkedNodeArena,
    ) {
        if cancelled_nodes.is_empty() {
            return;
        }
        let mut g = self.state.write();
        let mut removed_pending = 0i64;
        for &u in cancelled_nodes {
            if g.pending_dirs.remove(&u) {
                removed_pending += 1;
            }
            g.pending_subtree.remove(&u);
        }

        if removed_pending > 0 {
            let mut cursor = root_parent_idx;
            let mut hops = 0usize;
            while cursor != NO_NODE && hops < 4096 {
                Self::apply_pending_delta(&mut g.pending_subtree, cursor, -removed_pending);
                let Some(cn) = arena.get(cursor) else {
                    break;
                };
                if cn.is_excluded() {
                    break;
                }
                cursor = cn.parent_idx;
                hops += 1;
            }
        }
    }

    #[must_use]
    pub fn read_view(&self) -> DirScanReadView<'_> {
        DirScanReadView {
            state: self.state.read(),
        }
    }

    fn dec_active_chain(g: &mut DirScanState, chain: &[u32]) {
        for &anc in chain {
            if let Some(cnt) = g.active_subtree.get_mut(&anc) {
                if *cnt <= 1 {
                    g.active_subtree.remove(&anc);
                } else {
                    *cnt -= 1;
                }
            }
        }
    }

    fn apply_pending_delta(map: &mut HashMap<u32, u32>, node_idx: u32, delta: i64) {
        if delta > 0 {
            let add = u32::try_from(delta).unwrap_or(u32::MAX);
            let entry = map.entry(node_idx).or_insert(0);
            *entry = entry.saturating_add(add);
        } else if delta < 0 {
            let sub = u32::try_from(-delta).unwrap_or(u32::MAX);
            if let Some(entry) = map.get_mut(&node_idx) {
                if *entry <= sub {
                    map.remove(&node_idx);
                } else {
                    *entry -= sub;
                }
            }
        }
    }
}

struct ActiveDirGuard<'a> {
    tracker: &'a DirScanTracker,
    dir_idx: u32,
    chain: Vec<u32>,
    finished: bool,
}

impl<'a> ActiveDirGuard<'a> {
    fn enter(tracker: &'a DirScanTracker, dir_idx: u32, arena: &ChunkedNodeArena) -> Self {
        let chain = tracker.enter_dir(dir_idx, arena);
        Self {
            tracker,
            dir_idx,
            chain,
            finished: false,
        }
    }

    fn finish(mut self, new_subdirs: &[u32], arena: &ChunkedNodeArena) {
        self.tracker
            .finish_dir(self.dir_idx, new_subdirs, arena, Some(&self.chain));
        self.finished = true;
    }
}

impl Drop for ActiveDirGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.tracker.exit_active_only(&self.chain);
        }
    }
}

/// Shared scan hooks and counters for Engine B execution.
pub struct EngineBContext {
    pub vsp: Arc<VspSessionFile>,
    pub root_node_idx: u32,
    pub root_path_utf8: String,
    pub volume_serial: u64,
    pub is_os_volume: bool,
    pub seen_file_ids: SeenFileIds,
    pub visited_dirs: VisitedDirSet,
    pub dir_scan_tracker: DirScanTracker,
    pub control_signal: AtomicU8,
    pub pause_bool: AtomicBool,
    pub io_low_priority: AtomicBool,
    pub scanned_files: AtomicU64,
    pub scanned_dirs: AtomicU64,
    pub ui_tree_generation: AtomicU64,
    pub exclusion_filter: ArcSwap<ExclusionFilterSlot>,
    pub ext_recorder: ArcSwap<ExtRecorderSlot>,
}

impl EngineBContext {
    pub fn new(
        vsp: Arc<VspSessionFile>,
        root_path_utf8: String,
        volume_serial: u64,
        is_os_volume: bool,
        io_low_priority: bool,
        exclusion_filter: Arc<dyn ExclusionFilter>,
        ext_recorder: Arc<dyn ExtRecorder>,
    ) -> Self {
        let meta = vsp.directory_meta();
        let root_node_idx = vsp.header().root_node_idx;
        Self {
            vsp,
            root_node_idx,
            root_path_utf8,
            volume_serial,
            is_os_volume,
            seen_file_ids: SeenFileIds::new(),
            visited_dirs: VisitedDirSet::new(),
            dir_scan_tracker: DirScanTracker::new(),
            control_signal: AtomicU8::new(ENGINE_CTRL_RUN),
            pause_bool: AtomicBool::new(false),
            io_low_priority: AtomicBool::new(io_low_priority),
            scanned_files: AtomicU64::new(meta.scanned_files),
            scanned_dirs: AtomicU64::new(meta.scanned_dirs),
            ui_tree_generation: AtomicU64::new(1),
            exclusion_filter: ArcSwap::from_pointee(ExclusionFilterSlot(exclusion_filter)),
            ext_recorder: ArcSwap::from_pointee(ExtRecorderSlot(ext_recorder)),
        }
    }

    pub fn set_exclusion_filter(&self, filter: Arc<dyn ExclusionFilter>) {
        self.exclusion_filter
            .store(Arc::new(ExclusionFilterSlot(filter)));
    }

    pub fn set_ext_recorder(&self, recorder: Arc<dyn ExtRecorder>) {
        self.ext_recorder
            .store(Arc::new(ExtRecorderSlot(recorder)));
    }

    /// Reconstructs `seen_file_ids` and `visited_dirs` from `NodeArena[0..node_count]`.
    pub fn reconstruct_indices_from_arena(&self) {
        self.seen_file_ids.clear();
        self.visited_dirs.clear();
        let arena = self.vsp.node_arena();
        self.seen_file_ids.reconstruct_from_arena(arena);
        self.visited_dirs
            .reconstruct_from_arena(arena, self.volume_serial);
    }

    /// Signals workers to pause/stop at the next 64 KB buffer boundary.
    pub fn request_control(&self, ctrl: u8) {
        self.control_signal.store(ctrl, Ordering::Release);
        if ctrl != ENGINE_CTRL_RUN {
            self.pause_bool.store(true, Ordering::Release);
        } else {
            self.pause_bool.store(false, Ordering::Release);
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct PendingChild {
    logical_size: u64,
    allocated_size: u64,
    name_offset: u32,
    name_len: u16,
    ext_id: u16,
    mtime_unix_sec: i64,
    file_id_64: u64,
    flags: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EngineBRunOutcome {
    Completed,
    Paused,
    Stopped,
}

/// Active work-stealing Engine B worker pool.
pub struct EngineBRunner {
    ctx: Arc<EngineBContext>,
    injector: Arc<Injector<u32>>,
    outstanding_dirs: Arc<AtomicUsize>,
    handles: Vec<JoinHandle<()>>,
    /// Items returned by workers exiting on Pause/Stop.
    drained_local_items: Arc<Mutex<Vec<u32>>>,
    stealers: Vec<Stealer<u32>>,
}

impl EngineBRunner {
    /// Seeds initial directories from `seed_dirs` and spawns work-stealing worker threads.
    pub fn spawn(ctx: Arc<EngineBContext>, seed_dirs: Vec<u32>, worker_count: usize) -> Self {
        let worker_count = worker_count.clamp(1, 32);
        ctx.request_control(ENGINE_CTRL_RUN);
        ctx.dir_scan_tracker
            .reset_from_seeds(ctx.vsp.node_arena(), &seed_dirs);

        let injector = Arc::new(Injector::new());
        let outstanding_dirs = Arc::new(AtomicUsize::new(seed_dirs.len()));
        let drained_local_items = Arc::new(Mutex::new(Vec::new()));

        for dir_idx in seed_dirs {
            injector.push(dir_idx);
        }

        let mut workers = Vec::with_capacity(worker_count);
        let mut stealers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let w = Worker::new_fifo();
            stealers.push(w.stealer());
            workers.push(w);
        }

        let shared_stealers = Arc::new(stealers.clone());
        let mut handles = Vec::with_capacity(worker_count);

        for (worker_id, local_worker) in workers.into_iter().enumerate() {
            let ctx = Arc::clone(&ctx);
            let injector = Arc::clone(&injector);
            let stealers = Arc::clone(&shared_stealers);
            let outstanding_dirs = Arc::clone(&outstanding_dirs);
            let drained_local_items = Arc::clone(&drained_local_items);

            let handle = std::thread::Builder::new()
                .name(format!("velospace-engB-{worker_id}"))
                .spawn(move || {
                    // Schedule scanner workers on P-Cores (disable EcoQoS).
                    let _ = set_thread_eco_qos(false);
                    worker_loop(
                        worker_id,
                        local_worker,
                        ctx,
                        injector,
                        stealers,
                        outstanding_dirs,
                        drained_local_items,
                    );
                })
                .expect("failed to spawn Engine B worker thread");
            handles.push(handle);
        }

        Self {
            ctx,
            injector,
            outstanding_dirs,
            handles,
            drained_local_items,
            stealers,
        }
    }

    /// Waits for all Engine B worker threads to exit (either on completion or after `pause`/`stop`).
    ///
    /// On `Paused`, drains all remaining `NodeIndex` items from `Injector`, `Stealer`s, and worker
    /// drain buffers into `.vsp` `PendingWorkQueue` (setting `VSP_FLAG_QUEUE_REBUILD_FROM_ARENA` on
    /// overflow > `4,194,304`).
    pub fn join(mut self) -> Result<EngineBRunOutcome, VspError> {
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }

        let ctrl = self.ctx.control_signal.load(Ordering::Acquire);
        if self.outstanding_dirs.load(Ordering::Acquire) == 0 && ctrl != ENGINE_CTRL_STOP {
            self.ctx.vsp.pending_queue().reset();
            return Ok(EngineBRunOutcome::Completed);
        }

        if ctrl == ENGINE_CTRL_STOP {
            return Ok(EngineBRunOutcome::Stopped);
        }

        if ctrl == ENGINE_CTRL_PAUSE || self.outstanding_dirs.load(Ordering::Acquire) > 0 {
            let mut remaining = core::mem::take(&mut *self.drained_local_items.lock());
            loop {
                match self.injector.steal() {
                    Steal::Success(idx) => remaining.push(idx),
                    Steal::Retry => continue,
                    Steal::Empty => break,
                }
            }
            for stealer in &self.stealers {
                loop {
                    match stealer.steal() {
                        Steal::Success(idx) => remaining.push(idx),
                        Steal::Retry => continue,
                        Steal::Empty => break,
                    }
                }
            }

            let fits = self.ctx.vsp.pending_queue().drain_from_iter(remaining)?;
            if !fits {
                self.ctx.vsp.update_header(|hdr| {
                    hdr.flags |= VSP_FLAG_QUEUE_REBUILD_FROM_ARENA;
                });
            }
            return Ok(EngineBRunOutcome::Paused);
        }

        self.ctx.vsp.pending_queue().reset();
        Ok(EngineBRunOutcome::Completed)
    }
}

/// Prepares the initial directory worklist when opening an existing `.vsp` session for cold resume.
///
/// Reconstructs `seen_file_ids` and `visited_dirs` from `NodeArena[0..node_count]`.
/// If `session_state == Scanning` (dirty crash) or `VSP_FLAG_QUEUE_REBUILD_FROM_ARENA` is set,
/// discards the stale `PendingWorkQueue` and rebuilds the queue from all unscanned, non-reparse,
/// non-excluded directory nodes in `NodeArena` (resetting `first_child_idx = NO_NODE` so
/// re-enumeration is 100% idempotent).
pub fn prepare_resume_queue(ctx: &EngineBContext) -> Vec<u32> {
    ctx.reconstruct_indices_from_arena();

    let hdr = ctx.vsp.header();
    let needs_rebuild = hdr.session_state == SESSION_STATE_SCANNING
        || (hdr.flags & VSP_FLAG_QUEUE_REBUILD_FROM_ARENA) != 0;

    let mut seeds = if needs_rebuild {
        ctx.vsp.pending_queue().reset();
        rebuild_pending_dirs_from_arena(&ctx.vsp)
    } else {
        let mut drained = ctx.vsp.pending_queue().drain_to_vec();
        // Also ensure any un-scanned directory left in arena if queue was empty is recovered.
        if drained.is_empty() && hdr.session_state != crate::SESSION_STATE_COMPLETED {
            drained = rebuild_pending_dirs_from_arena(&ctx.vsp);
        }
        drained
    };

    if needs_rebuild {
        ctx.vsp.update_header(|h| {
            h.flags &= !VSP_FLAG_QUEUE_REBUILD_FROM_ARENA;
        });
    }

    // Deduplicate seed indices while preserving order.
    let mut seen_seeds = HashSet::with_capacity(seeds.len());
    seeds.retain(|idx| seen_seeds.insert(*idx));
    seeds
}

fn rebuild_pending_dirs_from_arena(vsp: &VspSessionFile) -> Vec<u32> {
    let arena = vsp.node_arena();
    let count = arena.node_count();
    let mut pending = Vec::new();
    let guard = vsp.tree_lock();
    for idx in 0..count {
        if let Some(node) = arena.get(idx) {
            let skip_mask = NODE_FLAG_DIR_SCANNED
                | NODE_FLAG_IS_REPARSE_POINT
                | NODE_FLAG_IS_EXCLUDED
                | NODE_FLAG_ANCESTOR_EXCLUDED;
            if (node.flags & NODE_FLAG_IS_DIR) != 0 && (node.flags & skip_mask) == 0 {
                // Reset `first_child_idx = NO_NODE` so re-enumeration is 100% idempotent.
                arena.with_node_mut(idx, &guard, |n| {
                    n.first_child_idx = NO_NODE;
                });
                pending.push(idx);
            }
        }
    }
    pending
}

fn worker_loop(
    worker_id: usize,
    local: Worker<u32>,
    ctx: Arc<EngineBContext>,
    injector: Arc<Injector<u32>>,
    stealers: Arc<Vec<Stealer<u32>>>,
    outstanding_dirs: Arc<AtomicUsize>,
    drained_local_items: Arc<Mutex<Vec<u32>>>,
) {
    // Reusable per-worker buffers (allocated ONCE per worker thread, never per file).
    let mut dir_buf = AlignedDirBuf::new_boxed();
    let mut utf8_scratch = [0u8; 1024];
    let mut ancestor_nodes: Vec<u32> = Vec::with_capacity(64);
    let mut full_path_utf8: Vec<u8> = Vec::with_capacity(1024);
    let mut nt_path_utf16: Vec<u16> = Vec::with_capacity(512);
    let mut pending_children: Vec<PendingChild> = Vec::with_capacity(256);
    let mut subdirs_to_push: Vec<u32> = Vec::with_capacity(64);

    let backoff = Backoff::new();

    loop {
        if ctx.control_signal.load(Ordering::Acquire) != ENGINE_CTRL_RUN {
            drain_local_worker(&local, &drained_local_items);
            return;
        }

        let Some(dir_idx) = pop_or_steal(worker_id, &local, &injector, &stealers) else {
            if outstanding_dirs.load(Ordering::Acquire) == 0 {
                return;
            }
            backoff.snooze();
            continue;
        };
        backoff.reset();

        let status = process_directory(
            dir_idx,
            &ctx,
            &local,
            &outstanding_dirs,
            &mut dir_buf,
            &mut utf8_scratch,
            &mut ancestor_nodes,
            &mut full_path_utf8,
            &mut nt_path_utf16,
            &mut pending_children,
            &mut subdirs_to_push,
        );

        match status {
            EnumDirStatus::Paused => {
                // Directory did not complete; re-queue `dir_idx` so it will be scanned on resume.
                drained_local_items.lock().push(dir_idx);
                drain_local_worker(&local, &drained_local_items);
                return;
            }
            EnumDirStatus::Completed => {
                // Decrement `outstanding_dirs` ONLY AFTER child subdirs have been pushed.
                outstanding_dirs.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

fn drain_local_worker(local: &Worker<u32>, sink: &Mutex<Vec<u32>>) {
    let mut guard = sink.lock();
    while let Some(item) = local.pop() {
        guard.push(item);
    }
}

fn pop_or_steal(
    worker_id: usize,
    local: &Worker<u32>,
    injector: &Injector<u32>,
    stealers: &[Stealer<u32>],
) -> Option<u32> {
    if let Some(task) = local.pop() {
        return Some(task);
    }

    loop {
        match injector.steal_batch_and_pop(local) {
            Steal::Success(task) => return Some(task),
            Steal::Empty => break,
            Steal::Retry => {}
        }
    }

    let len = stealers.len();
    for offset in 1..len {
        let victim = (worker_id + offset) % len;
        loop {
            match stealers[victim].steal_batch_and_pop(local) {
                Steal::Success(task) => return Some(task),
                Steal::Empty => break,
                Steal::Retry => {}
            }
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn process_directory(
    dir_idx: u32,
    ctx: &EngineBContext,
    local: &Worker<u32>,
    outstanding_dirs: &AtomicUsize,
    dir_buf: &mut AlignedDirBuf,
    utf8_scratch: &mut [u8; 1024],
    ancestor_nodes: &mut Vec<u32>,
    full_path_utf8: &mut Vec<u8>,
    nt_path_utf16: &mut Vec<u16>,
    pending_children: &mut Vec<PendingChild>,
    subdirs_to_push: &mut Vec<u32>,
) -> EnumDirStatus {
    let arena = ctx.vsp.node_arena();
    let pool = ctx.vsp.string_pool();

    let Some(dir_node) = arena.read_node(dir_idx) else {
        ctx.dir_scan_tracker.finish_dir(dir_idx, &[], arena, None);
        return EnumDirStatus::Completed;
    };

    if dir_node.is_excluded()
        || (dir_node.flags & (NODE_FLAG_DIR_SCANNED | NODE_FLAG_IS_REPARSE_POINT)) != 0
    {
        ctx.dir_scan_tracker.finish_dir(dir_idx, &[], arena, None);
        return EnumDirStatus::Completed;
    }

    // Reconstruct path from `dir_idx` up to `root_node_idx` into reusable worker-local buffers.
    if !build_dir_paths(
        dir_idx,
        &ctx.root_path_utf8,
        arena,
        pool,
        ancestor_nodes,
        full_path_utf8,
        nt_path_utf16,
    ) {
        ctx.dir_scan_tracker.finish_dir(dir_idx, &[], arena, None);
        return EnumDirStatus::Completed;
    }

    // Zero-syscall RCU exclusion check before opening handle.
    let dir_name = pool
        .get_str(dir_node.name_offset, dir_node.name_len)
        .unwrap_or("");
    let full_path_str = core::str::from_utf8(full_path_utf8).unwrap_or("");
    let excl_guard = ctx.exclusion_filter.load();
    if dir_idx != ctx.root_node_idx
        && excl_guard
            .0
            .is_excluded_dir(dir_idx, dir_name, full_path_str)
    {
        let guard = ctx.vsp.tree_lock();
        let newly_excluded = arena
            .with_node_mut(dir_idx, &guard, |n| {
                if n.is_excluded() {
                    false
                } else {
                    n.flags |= NODE_FLAG_IS_EXCLUDED;
                    true
                }
            })
            .unwrap_or(false);
        if newly_excluded && let Some(node) = arena.read_node(dir_idx) {
            let mut cursor = node.parent_idx;
            let mut hops = 0usize;
            while cursor != NO_NODE && hops < 4096 {
                let next = arena
                    .with_node_mut(cursor, &guard, |anc| {
                        anc.descendant_dirs = anc.descendant_dirs.saturating_sub(1);
                        if (anc.flags & NODE_FLAG_IS_EXCLUDED) != 0 {
                            NO_NODE
                        } else {
                            anc.parent_idx
                        }
                    })
                    .unwrap_or(NO_NODE);
                cursor = next;
                hops += 1;
            }
            ctx.ui_tree_generation.fetch_add(1, Ordering::Release);
        }
        ctx.dir_scan_tracker.finish_dir(dir_idx, &[], arena, None);
        return EnumDirStatus::Completed;
    }

    let active_guard = ActiveDirGuard::enter(&ctx.dir_scan_tracker, dir_idx, arena);
    ctx.ui_tree_generation.fetch_add(1, Ordering::Release);

    let io_low = ctx.io_low_priority.load(Ordering::Acquire);
    let handle = match open_directory_nt(nt_path_utf16, io_low) {
        Ok(h) => h,
        Err(_status) => {
            // Gracefully handle access-denied or vanished directories without aborting the scan.
            let guard = ctx.vsp.tree_lock();
            arena.with_node_mut(dir_idx, &guard, |n| {
                n.flags |= NODE_FLAG_DIR_SCANNED;
            });
            active_guard.finish(&[], arena);
            ctx.scanned_dirs.fetch_add(1, Ordering::Relaxed);
            ctx.ui_tree_generation.fetch_add(1, Ordering::Release);
            return EnumDirStatus::Completed;
        }
    };

    pending_children.clear();
    let vsp = &ctx.vsp;
    let is_os_volume = ctx.is_os_volume;
    let parent_path_bytes = full_path_utf8.as_slice();

    let enum_res = enumerate_directory(
        &handle,
        dir_buf,
        utf8_scratch,
        &ctx.pause_bool,
        |entry: DirEntryView<'_>| {
            if entry.name_utf8.is_empty() {
                return;
            }
            let name_offset = match vsp.alloc_bytes(entry.name_utf8) {
                Ok(off) => off,
                Err(_) => return,
            };
            let name_len = entry.name_utf8.len().min(u16::MAX as usize) as u16;

            let mut flags = 0u32;
            let mut allocated_size = entry.allocated_size;
            let logical_size = entry.logical_size;

            if entry.is_dir {
                flags |= NODE_FLAG_IS_DIR;
            }
            if is_cloud_unhydrated(entry.file_attributes, entry.reparse_tag) {
                flags |= NODE_FLAG_IS_CLOUD_ONLINE;
                allocated_size = 0;
            }
            if is_blocking_reparse_point(entry.file_attributes, entry.reparse_tag) {
                flags |= NODE_FLAG_IS_REPARSE_POINT;
            }
            if is_system_protected_path_or_attr(
                parent_path_bytes,
                entry.name_utf8,
                entry.file_attributes,
                is_os_volume,
            ) {
                flags |= NODE_FLAG_IS_SYSTEM_PROTECTED;
            }

            pending_children.push(PendingChild {
                logical_size,
                allocated_size,
                name_offset,
                name_len,
                ext_id: 0,
                mtime_unix_sec: entry.mtime_unix_sec,
                file_id_64: entry.file_id_64,
                flags,
            });
        },
    );

    drop(handle);

    match enum_res {
        Ok(EnumDirStatus::Paused) => {
            // Abort without committing partial children; directory stays clean (`!DIR_SCANNED`).
            return EnumDirStatus::Paused;
        }
        Ok(EnumDirStatus::Completed) => {}
        Err(_) => {
            // Partial/unreadable directory: commit nothing or mark scanned to prevent loop.
            let guard = ctx.vsp.tree_lock();
            arena.with_node_mut(dir_idx, &guard, |n| {
                n.flags |= NODE_FLAG_DIR_SCANNED;
            });
            active_guard.finish(&[], arena);
            ctx.scanned_dirs.fetch_add(1, Ordering::Relaxed);
            ctx.ui_tree_generation.fetch_add(1, Ordering::Release);
            return EnumDirStatus::Completed;
        }
    }

    // Acquire `tree_mutex` ONCE per completed directory BEFORE claiming `seen_file_ids`,
    // `visited_dirs`, or `ext_recorder` so duplicate/raced directories never corrupt hardlink dedup.
    subdirs_to_push.clear();
    let mut dir_logical_sum = 0u64;
    let mut dir_alloc_sum = 0u64;
    let mut dir_file_count = 0u32;
    let mut dir_subdir_count = 0u32;
    {
        let guard = ctx.vsp.tree_lock();
        let Some(curr_dir) = arena.read_node(dir_idx) else {
            active_guard.finish(&[], arena);
            return EnumDirStatus::Completed;
        };

        // Idempotency and live-exclusion race check under `tree_mutex`.
        if (curr_dir.flags & NODE_FLAG_DIR_SCANNED) != 0 || curr_dir.is_excluded() {
            active_guard.finish(&[], arena);
            return EnumDirStatus::Completed;
        }

        let ext_guard = ctx.ext_recorder.load();
        let mut head_child = NO_NODE;
        let mut tail_child = NO_NODE;

        for child in pending_children.iter_mut() {
            let is_dir = (child.flags & NODE_FLAG_IS_DIR) != 0;
            if is_dir {
                if (child.flags & NODE_FLAG_IS_REPARSE_POINT) == 0
                    && !ctx.visited_dirs.try_visit(ctx.volume_serial, child.file_id_64)
                {
                    child.flags |= NODE_FLAG_IS_REPARSE_POINT;
                }
                // Directory entries themselves carry 0 own file size until their subtree commits.
                child.logical_size = 0;
                child.allocated_size = 0;
                dir_subdir_count = dir_subdir_count.saturating_add(1);
            } else {
                if child.file_id_64 != 0 && !ctx.seen_file_ids.try_claim(child.file_id_64) {
                    child.flags |= NODE_FLAG_IS_HARDLINK_EXTRA;
                    child.allocated_size = 0;
                }
                let name_bytes = pool
                    .get_bytes(child.name_offset, child.name_len)
                    .unwrap_or(&[]);
                child.ext_id = ext_guard.0.intern_and_record(
                    name_bytes,
                    child.allocated_size,
                    child.logical_size,
                );
                dir_logical_sum = dir_logical_sum.saturating_add(child.logical_size);
                dir_alloc_sum = dir_alloc_sum.saturating_add(child.allocated_size);
                dir_file_count = dir_file_count.saturating_add(1);
            }

            let mut node = FileNode::new_empty();
            node.logical_size = child.logical_size;
            node.allocated_size = child.allocated_size;
            node.parent_idx = dir_idx;
            node.name_offset = child.name_offset;
            node.name_len = child.name_len;
            node.ext_id = child.ext_id;
            node.mtime_unix_sec = child.mtime_unix_sec;
            node.file_id_64 = child.file_id_64;
            node.flags = child.flags;

            let Ok(child_idx) = ctx.vsp.alloc_node(node) else {
                break;
            };

            if head_child == NO_NODE {
                head_child = child_idx;
            } else {
                arena.with_node_mut(tail_child, &guard, |prev| {
                    prev.next_sibling_idx = child_idx;
                });
            }
            tail_child = child_idx;

            let skip_traverse =
                (child.flags & (NODE_FLAG_IS_REPARSE_POINT | NODE_FLAG_IS_EXCLUDED | NODE_FLAG_ANCESTOR_EXCLUDED)) != 0;
            if is_dir && !skip_traverse {
                subdirs_to_push.push(child_idx);
            }
        }

        arena.with_node_mut(dir_idx, &guard, |d| {
            d.first_child_idx = head_child;
            d.flags |= NODE_FLAG_DIR_SCANNED;
        });

        // Propagate `logical_size`, `allocated_size`, `descendant_files`, `descendant_dirs` up to root.
        let mut cursor = dir_idx;
        while cursor != NO_NODE {
            let stop = arena
                .with_node_mut(cursor, &guard, |anc| {
                    if anc.is_excluded() && cursor != dir_idx {
                        return (true, NO_NODE);
                    }
                    anc.logical_size = anc.logical_size.saturating_add(dir_logical_sum);
                    anc.allocated_size = anc.allocated_size.saturating_add(dir_alloc_sum);
                    anc.descendant_files = anc.descendant_files.saturating_add(dir_file_count);
                    anc.descendant_dirs = anc.descendant_dirs.saturating_add(dir_subdir_count);
                    (false, anc.parent_idx)
                })
                .unwrap_or((true, NO_NODE));
            if stop.0 {
                break;
            }
            cursor = stop.1;
        }

        // Update tracker BEFORE pushing `subdirs_to_push` so workers cannot finish a child before it is registered.
        active_guard.finish(subdirs_to_push, arena);
    }

    // Push newly discovered subdirectories AFTER incrementing `outstanding_dirs`.
    if !subdirs_to_push.is_empty() {
        outstanding_dirs.fetch_add(subdirs_to_push.len(), Ordering::AcqRel);
        for &sub_idx in subdirs_to_push.iter() {
            local.push(sub_idx);
        }
    }

    ctx.scanned_files
        .fetch_add(u64::from(dir_file_count), Ordering::Relaxed);
    ctx.scanned_dirs.fetch_add(1, Ordering::Relaxed);
    ctx.ui_tree_generation.fetch_add(1, Ordering::Release);

    EnumDirStatus::Completed
}

fn build_dir_paths(
    dir_idx: u32,
    root_path_utf8: &str,
    arena: &ChunkedNodeArena,
    pool: &StringPool,
    ancestor_nodes: &mut Vec<u32>,
    full_path_utf8: &mut Vec<u8>,
    nt_path_utf16: &mut Vec<u16>,
) -> bool {
    ancestor_nodes.clear();
    full_path_utf8.clear();

    let mut curr = dir_idx;
    let mut hops = 0usize;
    while curr != NO_NODE {
        let Some(node) = arena.get(curr) else {
            return false;
        };
        if node.parent_idx == NO_NODE {
            // Reached root node; do not push root name as a relative segment.
            break;
        }
        ancestor_nodes.push(curr);
        curr = node.parent_idx;
        hops += 1;
        if hops > 4096 {
            return false;
        }
    }

    full_path_utf8.extend_from_slice(root_path_utf8.trim().as_bytes());
    for &anc_idx in ancestor_nodes.iter().rev() {
        let Some(node) = arena.get(anc_idx) else {
            return false;
        };
        let Some(seg) = pool.get_bytes(node.name_offset, node.name_len) else {
            return false;
        };
        if full_path_utf8.last().copied() != Some(b'\\') {
            full_path_utf8.push(b'\\');
        }
        full_path_utf8.extend_from_slice(seg);
    }

    let segments_iter = ancestor_nodes.iter().rev().filter_map(|&anc_idx| {
        let node = arena.get(anc_idx)?;
        pool.get_bytes(node.name_offset, node.name_len)
    });
    build_nt_path_utf16(root_path_utf8, segments_iter, nt_path_utf16).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ACTIVE_ENGINE_DIR_TRAVERSAL, SESSION_STATE_COMPLETED};

    fn make_temp_vsp(name: &str) -> (std::path::PathBuf, VspSessionFile) {
        let dir = std::env::temp_dir().join(format!(
            "velospace_dir_tracker_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test.vsp");
        let vsp = VspSessionFile::create_new(&path, r"C:\Test", 1).expect("create_new vsp");
        (dir, vsp)
    }

    fn alloc_dir(vsp: &VspSessionFile, parent_idx: u32, extra_flags: u32) -> u32 {
        let mut n = FileNode::new_empty();
        n.parent_idx = parent_idx;
        n.flags = NODE_FLAG_IS_DIR | extra_flags;
        vsp.alloc_node(n).expect("alloc_node dir")
    }

    fn alloc_file(vsp: &VspSessionFile, parent_idx: u32) -> u32 {
        let mut n = FileNode::new_empty();
        n.parent_idx = parent_idx;
        vsp.alloc_node(n).expect("alloc_node file")
    }

    #[test]
    fn dir_scan_tracker_progression_pause_and_completion() {
        let (tmp_dir, vsp) = make_temp_vsp("progression");
        let arena = vsp.node_arena();

        let root = alloc_dir(&vsp, NO_NODE, 0);
        let tracker = DirScanTracker::new();
        tracker.reset_from_seeds(arena, &[root]);

        // Initially root is Queued during Scanning.
        {
            let view = tracker.read_view();
            assert_eq!(
                view.row_scan_flag(
                    root,
                    arena.read_node(root).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_QUEUED
            );
        }

        // Enter root -> Running; finish root discovering sub_a, sub_b, junction, and a regular file.
        let guard_root = ActiveDirGuard::enter(&tracker, root, arena);
        {
            let view = tracker.read_view();
            assert_eq!(
                view.row_scan_flag(
                    root,
                    arena.read_node(root).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_RUNNING
            );
        }

        let sub_a = alloc_dir(&vsp, root, 0);
        let sub_b = alloc_dir(&vsp, root, 0);
        let junction = alloc_dir(&vsp, root, NODE_FLAG_IS_REPARSE_POINT);
        let file = alloc_file(&vsp, root);
        {
            let lock = vsp.tree_lock();
            arena.with_node_mut(root, &lock, |n| {
                n.flags |= NODE_FLAG_DIR_SCANNED;
            });
        }
        guard_root.finish(&[sub_a, sub_b], arena);

        // Root has self_scanned + pending children -> stays Running (monotonic); sub_a & sub_b are Queued;
        // junction & file always return 0.
        {
            let view = tracker.read_view();
            assert_eq!(
                view.row_scan_flag(
                    root,
                    arena.read_node(root).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_RUNNING
            );
            assert_eq!(
                view.row_scan_flag(
                    sub_a,
                    arena.read_node(sub_a).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_QUEUED
            );
            assert_eq!(
                view.row_scan_flag(
                    sub_b,
                    arena.read_node(sub_b).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_QUEUED
            );
            assert_eq!(
                view.row_scan_flag(
                    junction,
                    arena.read_node(junction).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                0
            );
            assert_eq!(
                view.row_scan_flag(
                    file,
                    arena.read_node(file).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                0
            );
        }

        // Scan sub_a with nested leaf_a -> sub_a & root Running; finish sub_a then finish leaf_a -> sub_a becomes Done while root stays Running for sub_b.
        let guard_a = ActiveDirGuard::enter(&tracker, sub_a, arena);
        let leaf_a = alloc_dir(&vsp, sub_a, 0);
        {
            let lock = vsp.tree_lock();
            arena.with_node_mut(sub_a, &lock, |n| {
                n.flags |= NODE_FLAG_DIR_SCANNED;
            });
        }
        guard_a.finish(&[leaf_a], arena);
        {
            let view = tracker.read_view();
            assert_eq!(
                view.row_scan_flag(
                    sub_a,
                    arena.read_node(sub_a).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_RUNNING
            );
            assert_eq!(
                view.row_scan_flag(
                    leaf_a,
                    arena.read_node(leaf_a).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_QUEUED
            );
        }

        let guard_leaf_a = ActiveDirGuard::enter(&tracker, leaf_a, arena);
        {
            let lock = vsp.tree_lock();
            arena.with_node_mut(leaf_a, &lock, |n| {
                n.flags |= NODE_FLAG_DIR_SCANNED;
            });
        }
        guard_leaf_a.finish(&[], arena);
        {
            let view = tracker.read_view();
            assert_eq!(
                view.row_scan_flag(
                    leaf_a,
                    arena.read_node(leaf_a).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_DONE
            );
            assert_eq!(
                view.row_scan_flag(
                    sub_a,
                    arena.read_node(sub_a).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_DONE
            );
            assert_eq!(
                view.row_scan_flag(
                    root,
                    arena.read_node(root).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_RUNNING
            );
            // In PausedClean, sub_a stays Done while root and sub_b show Queued.
            assert_eq!(
                view.row_scan_flag(
                    sub_a,
                    arena.read_node(sub_a).unwrap().flags,
                    SESSION_STATE_PAUSED_CLEAN,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_DONE
            );
            assert_eq!(
                view.row_scan_flag(
                    root,
                    arena.read_node(root).unwrap().flags,
                    SESSION_STATE_PAUSED_CLEAN,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_QUEUED
            );
            assert_eq!(
                view.row_scan_flag(
                    sub_b,
                    arena.read_node(sub_b).unwrap().flags,
                    SESSION_STATE_PAUSED_CLEAN,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_QUEUED
            );
        }

        // Finish sub_b -> root transitions to Done during Scanning, and Completed clears all scan flags.
        let guard_b = ActiveDirGuard::enter(&tracker, sub_b, arena);
        {
            let lock = vsp.tree_lock();
            arena.with_node_mut(sub_b, &lock, |n| {
                n.flags |= NODE_FLAG_DIR_SCANNED;
            });
        }
        guard_b.finish(&[], arena);
        {
            let view = tracker.read_view();
            assert_eq!(
                view.row_scan_flag(
                    root,
                    arena.read_node(root).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_DONE
            );
            assert_eq!(
                view.row_scan_flag(
                    root,
                    arena.read_node(root).unwrap().flags,
                    SESSION_STATE_COMPLETED,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                0
            );
        }

        drop(vsp);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn dir_scan_tracker_pause_drop_and_cancel_subtree() {
        let (tmp_dir, vsp) = make_temp_vsp("pause_cancel");
        let arena = vsp.node_arena();

        let root = alloc_dir(&vsp, NO_NODE, NODE_FLAG_DIR_SCANNED);
        let parent = alloc_dir(&vsp, root, NODE_FLAG_DIR_SCANNED);
        let child_pausing = alloc_dir(&vsp, parent, 0);
        let child_cancelled = alloc_dir(&vsp, parent, 0);

        let tracker = DirScanTracker::new();
        tracker.reset_from_seeds(arena, &[child_pausing, child_cancelled]);

        // Enter child_pausing, then drop guard without `.finish()` (simulating pause mid-enum).
        {
            let _guard = ActiveDirGuard::enter(&tracker, child_pausing, arena);
            let view = tracker.read_view();
            assert_eq!(
                view.row_scan_flag(
                    child_pausing,
                    arena.read_node(child_pausing).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_RUNNING
            );
        }
        {
            let view = tracker.read_view();
            assert_eq!(
                view.row_scan_flag(
                    child_pausing,
                    arena.read_node(child_pausing).unwrap().flags,
                    SESSION_STATE_SCANNING,
                    ACTIVE_ENGINE_DIR_TRAVERSAL
                ),
                ROW_FLAG_SCAN_QUEUED
            );
        }

        // Cancel child_cancelled (as on exclude/delete) and verify idempotent subsequent finish_dir.
        tracker.cancel_subtree(parent, &[child_cancelled], arena);
        tracker.finish_dir(child_cancelled, &[], arena, None);

        // Now finish child_pausing -> parent & root transition to Done.
        let g = ActiveDirGuard::enter(&tracker, child_pausing, arena);
        {
            let lock = vsp.tree_lock();
            arena.with_node_mut(child_pausing, &lock, |n| {
                n.flags |= NODE_FLAG_DIR_SCANNED;
            });
        }
        g.finish(&[], arena);

        let view = tracker.read_view();
        assert_eq!(
            view.row_scan_flag(
                parent,
                arena.read_node(parent).unwrap().flags,
                SESSION_STATE_SCANNING,
                ACTIVE_ENGINE_DIR_TRAVERSAL
            ),
            ROW_FLAG_SCAN_DONE
        );
        assert_eq!(
            view.row_scan_flag(
                root,
                arena.read_node(root).unwrap().flags,
                SESSION_STATE_SCANNING,
                ACTIVE_ENGINE_DIR_TRAVERSAL
            ),
            ROW_FLAG_SCAN_DONE
        );

        drop(vsp);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn dir_scan_tracker_raw_mft_flags() {
        let tracker = DirScanTracker::new();
        let view = tracker.read_view();

        assert_eq!(
            view.row_scan_flag(0, NODE_FLAG_IS_DIR, SESSION_STATE_SCANNING, ACTIVE_ENGINE_RAW_MFT),
            ROW_FLAG_SCAN_RUNNING
        );
        assert_eq!(
            view.row_scan_flag(
                1,
                NODE_FLAG_IS_DIR | NODE_FLAG_PLACEHOLDER,
                SESSION_STATE_SCANNING,
                ACTIVE_ENGINE_RAW_MFT
            ),
            ROW_FLAG_SCAN_QUEUED
        );
        assert_eq!(
            view.row_scan_flag(
                2,
                NODE_FLAG_IS_DIR,
                SESSION_STATE_PAUSED_CLEAN,
                ACTIVE_ENGINE_RAW_MFT
            ),
            ROW_FLAG_SCAN_QUEUED
        );
        assert_eq!(
            view.row_scan_flag(
                3,
                NODE_FLAG_IS_DIR,
                SESSION_STATE_COMPLETED,
                ACTIVE_ENGINE_RAW_MFT
            ),
            0
        );
    }
}
