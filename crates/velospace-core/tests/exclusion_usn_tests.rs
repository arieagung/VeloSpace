//! Milestone 4 Black-Box Acceptance & Regression Tests for `velospace-core`:
//! - Lock-free RCU (`ArcSwap<ExclusionSnapshot>`) concurrent 3-branch live exclusion & un-exclude
//!   preserving the exact tree size & exclusion ledger invariant (`Node[Root].allocated_size +
//!   Header.excluded_total_bytes == sum(all scanned leaves)`).
//! - `$UsnJrnl` delta reconciliation (`+10 MB` / `-4 MB` = `+6 MB`), rename, data extend, and
//!   journal wrap detection (`WarningCode::UsnWrapped`).
//! - `FlatTreeProjection`, `ExtStatsManager`, and `node_mark_deleted` invariant.

use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use velospace_core::flat_projection::{
    SORT_COLUMN_ALLOCATED, SORT_COLUMN_FILES, SORT_COLUMN_LOGICAL, SORT_COLUMN_MODIFIED,
    SORT_COLUMN_NAME, SORT_COLUMN_SUBFOLDERS,
};
use velospace_core::session::ScanSession;
use velospace_core::usn_sync::{
    SyntheticUsnDeltaProvider, UsnChangeRecord, UsnFileStat, UsnJournalState,
};
use velospace_core::{
    EXCLUSION_KIND_FOLDER_NAME, EXCLUSION_KIND_GLOB, EXCLUSION_KIND_PATH_PREFIX, NO_NODE,
    NODE_FLAG_DIR_SCANNED, NODE_FLAG_IS_HARDLINK_EXTRA, SESSION_STATE_COMPLETED,
    SESSION_STATE_PAUSED_CLEAN, VspSessionFile, WarningCode,
};
use windows::Win32::System::Ioctl::{
    USN_REASON_DATA_EXTEND, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_RENAME_NEW_NAME,
};

static NEXT_M4_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempM4Dir {
    path: PathBuf,
}

impl TempM4Dir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = NEXT_M4_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("velospace_m4_{prefix}_{pid}_{seq}_{nanos}"));
        std::fs::create_dir_all(&path).expect("create temp M4 dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempM4Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Walks every node reachable from `root_node_idx` in `NodeArena` and returns:
/// `(sum_all_leaves_allocated_bytes, active_leaf_count, excluded_leaf_count)`.
fn sum_all_tree_leaves_alloc(vsp: &VspSessionFile) -> (u64, usize, usize) {
    let _guard = vsp.tree_lock();
    let arena = vsp.node_arena();
    let root_idx = vsp.header().root_node_idx;
    if root_idx == NO_NODE || arena.get(root_idx).is_none() {
        return (0, 0, 0);
    }

    let mut total_alloc = 0u64;
    let mut active_leaves = 0usize;
    let mut excluded_leaves = 0usize;
    let mut stack = vec![(root_idx, false)];

    while let Some((idx, anc_excl)) = stack.pop() {
        let Some(node) = arena.read_node(idx) else {
            continue;
        };
        let eff_excl = anc_excl || node.is_excluded();
        if node.is_dir() {
            let mut child = node.first_child_idx;
            while child != NO_NODE {
                stack.push((child, eff_excl));
                child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
            }
        } else {
            if (node.flags & NODE_FLAG_IS_HARDLINK_EXTRA) == 0 {
                total_alloc = total_alloc.saturating_add(node.allocated_size);
            }
            if eff_excl {
                excluded_leaves += 1;
            } else {
                active_leaves += 1;
            }
        }
    }

    (total_alloc, active_leaves, excluded_leaves)
}

fn assert_exact_tree_math_invariant(session: &ScanSession, context: &str) {
    let vsp = session.vsp();
    let hdr = vsp.header();
    let root = vsp
        .node_arena()
        .read_node(hdr.root_node_idx)
        .expect("root node must exist");
    let (leaf_sum, active_leaves, excluded_leaves) = sum_all_tree_leaves_alloc(vsp);

    assert_eq!(
        root.allocated_size + hdr.excluded_total_bytes,
        leaf_sum,
        "[{context}] Invariant violated: root.alloc ({}) + hdr.excluded ({}) != leaf_sum ({leaf_sum}) [active={active_leaves}, excluded={excluded_leaves}]",
        root.allocated_size,
        hdr.excluded_total_bytes
    );
}

fn find_first_node_named(vsp: &VspSessionFile, target: &str) -> Option<(u32, velospace_core::FileNode)> {
    let arena = vsp.node_arena();
    let pool = vsp.string_pool();
    let root_idx = vsp.header().root_node_idx;
    if root_idx == NO_NODE || arena.get(root_idx).is_none() {
        return None;
    }
    let mut stack = vec![root_idx];
    while let Some(idx) = stack.pop() {
        let Some(n) = arena.read_node(idx) else {
            continue;
        };
        if let Some(name) = pool.get_str(n.name_offset, n.name_len)
            && name == target
        {
            return Some((idx, n));
        }
        let mut child = n.first_child_idx;
        while child != NO_NODE {
            stack.push(child);
            child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Test 1: Concurrent 3-Branch On-the-Fly Exclude & Un-Exclude Exact Invariant
// ---------------------------------------------------------------------------

#[test]
fn concurrent_3_branch_live_exclude_and_unexclude_exact_byte_invariant() {
    let temp = TempM4Dir::new("excl_3branch");
    let tree = temp.path().join("tree");
    let vsp_dir = temp.path().join("vsp");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(&vsp_dir).unwrap();

    // Build 5 branches (~10,200 files total, deterministic 4096-byte files):
    // - `branch_alpha`: 10 subdirs * 250 `.bin` files = 2,500 files
    // - `branch_beta`:  10 subdirs * (`node_modules` * 250 `.js` + 20 `.ts`) = 2,700 files
    // - `branch_gamma`: 10 subdirs * 250 `.log` files = 2,500 files
    // - `branch_keep1`: 10 subdirs * 150 `.dat` files = 1,500 files
    // - `branch_keep2`: 10 subdirs * 100 `.txt` files = 1,000 files
    let payload_4k = vec![0x42u8; 4096];
    let branches = [
        ("branch_alpha", 10usize, 250usize, "bin", false),
        ("branch_beta", 10, 250, "js", true),
        ("branch_gamma", 10, 250, "log", false),
        ("branch_keep1", 10, 150, "dat", false),
        ("branch_keep2", 10, 100, "txt", false),
    ];

    let t_setup = Instant::now();
    std::thread::scope(|scope| {
        for &(b_name, sub_count, files_per_sub, ext, add_node_modules) in &branches {
            let b_dir = tree.join(b_name);
            let p_ref = &payload_4k;
            scope.spawn(move || {
                for s in 0..sub_count {
                    let sub = b_dir.join(format!("sub_{s:02}"));
                    if add_node_modules {
                        let nm = sub.join("node_modules");
                        std::fs::create_dir_all(&nm).unwrap();
                        for i in 0..files_per_sub {
                            let mut f = File::create(nm.join(format!("pkg_{i:03}.{ext}"))).unwrap();
                            f.write_all(p_ref).unwrap();
                        }
                        for i in 0..20 {
                            let mut f = File::create(sub.join(format!("src_{i:02}.ts"))).unwrap();
                            f.write_all(p_ref).unwrap();
                        }
                    } else {
                        std::fs::create_dir_all(&sub).unwrap();
                        for i in 0..files_per_sub {
                            let mut f = File::create(sub.join(format!("f_{i:03}.{ext}"))).unwrap();
                            f.write_all(p_ref).unwrap();
                        }
                    }
                }
            });
        }
    });
    eprintln!(
        "[M4 Gate] Built 10,200-file 5-branch fixture in {:.2}s",
        t_setup.elapsed().as_secs_f64()
    );

    // 1. Clean uninterrupted baseline scan.
    let vsp_base = vsp_dir.join("baseline.vsp");
    let baseline = ScanSession::start_with_vsp_path(&tree, &vsp_base, false)
        .expect("start baseline scan");
    baseline.wait_until_finished();
    let base_tel = baseline.telemetry();
    let base_hash = baseline.tree_hash();
    assert_eq!(base_tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(base_tel.scanned_files, 10_200);
    assert_eq!(base_tel.excluded_bytes, 0);
    assert_exact_tree_math_invariant(&baseline, "baseline");
    drop(baseline);

    // 2. Fresh scan: concurrently inject 3 live exclusion rules DURING active scanning!
    let vsp_live = vsp_dir.join("live_exclude.vsp");
    let session =
        ScanSession::start_with_vsp_path(&tree, &vsp_live, false).expect("start live scan");

    // Wait briefly until `branch_alpha` appears in NodeArena and has at least one committed
    // file (`allocated_size > 0`) so live exclusion exercises non-zero O(D) subtraction in both
    // debug and release builds while Engine B is still actively scanning.
    let alpha_idx = loop {
        if let Some((idx, node)) = find_first_node_named(session.vsp(), "branch_alpha")
            && node.allocated_size > 0
        {
            break idx;
        }
        if session.telemetry().session_state == SESSION_STATE_COMPLETED {
            break find_first_node_named(session.vsp(), "branch_alpha")
                .expect("branch_alpha present")
                .0;
        }
        std::thread::yield_now();
    };

    // Rule 1: `exclude_node_live` on `branch_alpha`
    let t1 = Instant::now();
    let rule1 = session
        .exclude_node_live(alpha_idx)
        .expect("exclude_node_live(branch_alpha)");
    let d1 = t1.elapsed();

    // Rule 2: `exclude_pattern_live` exact folder name `"node_modules"`
    let t2 = Instant::now();
    let rule2 = session
        .exclude_pattern_live("node_modules", EXCLUSION_KIND_FOLDER_NAME)
        .expect("exclude_pattern_live(node_modules)");
    let d2 = t2.elapsed();

    // Rule 3: `exclude_pattern_live` glob/path-prefix on `branch_gamma`
    let gamma_prefix = format!(r"{}\branch_gamma", session.vsp().full_root_path());
    let t3 = Instant::now();
    let rule3 = session
        .exclude_pattern_live(&gamma_prefix, EXCLUSION_KIND_PATH_PREFIX)
        .expect("exclude_pattern_live(branch_gamma)");
    let d3 = t3.elapsed();

    eprintln!(
        "[M4 Gate] Live exclude latencies: node={:.2}ms, folder_name={:.2}ms, path_prefix={:.2}ms",
        d1.as_secs_f64() * 1000.0,
        d2.as_secs_f64() * 1000.0,
        d3.as_secs_f64() * 1000.0
    );
    let max_live_excl = if cfg!(debug_assertions) {
        Duration::from_millis(250)
    } else {
        Duration::from_millis(50)
    };
    assert!(d1 < max_live_excl, "exclude_node_live took {d1:?}");
    assert!(d2 < max_live_excl, "exclude_pattern_live(folder) took {d2:?}");
    assert!(d3 < max_live_excl, "exclude_pattern_live(prefix) took {d3:?}");

    session.wait_until_finished();
    let excl_tel = session.telemetry();
    assert_eq!(excl_tel.session_state, SESSION_STATE_COMPLETED);
    assert!(excl_tel.excluded_bytes > 0);
    assert!(excl_tel.total_allocated_bytes < base_tel.total_allocated_bytes);
    assert_eq!(session.list_exclusions().len(), 3);
    assert_exact_tree_math_invariant(&session, "after concurrent 3-branch exclude");

    // 3. Persist via `hibernate_and_close`, reopen, and re-verify persisted ExclusionBlob & invariant.
    session
        .hibernate_and_close()
        .expect("hibernate after 3-branch exclude");

    let reopened =
        ScanSession::open_and_resume(&vsp_live, false).expect("reopen excluded session");
    reopened.wait_until_finished();
    assert_eq!(reopened.list_exclusions().len(), 3);
    assert_eq!(reopened.telemetry().excluded_bytes, excl_tel.excluded_bytes);
    assert_eq!(
        reopened.telemetry().total_allocated_bytes,
        excl_tel.total_allocated_bytes
    );
    assert_exact_tree_math_invariant(&reopened, "after hibernate + reopen");

    // 4. Un-exclude all 3 rules (`unexclude_rule_live`) -> incremental Engine B completion ->
    //    `excluded_total_bytes == 0` and 100% identical `total_allocated_bytes` & `tree_hash()`!
    reopened
        .unexclude_rule_live(rule1)
        .expect("unexclude rule1 (branch_alpha)");
    reopened.wait_until_finished();
    reopened
        .unexclude_rule_live(rule2)
        .expect("unexclude rule2 (node_modules)");
    reopened.wait_until_finished();
    reopened
        .unexclude_rule_live(rule3)
        .expect("unexclude rule3 (branch_gamma)");
    reopened.wait_until_finished();

    let restored_tel = reopened.telemetry();
    let restored_hash = reopened.tree_hash();
    eprintln!(
        "[M4 Gate] After un-exclude all 3 rules: alloc={} (base={}), excluded={}, hash={:#018x} (base={:#018x})",
        restored_tel.total_allocated_bytes,
        base_tel.total_allocated_bytes,
        restored_tel.excluded_bytes,
        restored_hash,
        base_hash
    );

    assert_eq!(restored_tel.session_state, SESSION_STATE_COMPLETED);
    assert!(reopened.list_exclusions().is_empty());
    assert_eq!(restored_tel.excluded_bytes, 0);
    assert_eq!(reopened.vsp().header().excluded_total_bytes, 0);
    assert_eq!(
        restored_tel.total_allocated_bytes,
        base_tel.total_allocated_bytes
    );
    assert_eq!(
        restored_tel.total_logical_bytes,
        base_tel.total_logical_bytes
    );
    assert_eq!(restored_hash, base_hash);
    assert_exact_tree_math_invariant(&reopened, "after un-exclude all 3 rules");
}

// ---------------------------------------------------------------------------
// Test 2: USN Delta Reconciliation (+10 MB / -4 MB = +6 MB) & Wrap Detection
// ---------------------------------------------------------------------------

#[test]
fn usn_delta_plus_10mb_minus_4mb_equals_plus_6mb_and_wrap_detection() {
    let temp = TempM4Dir::new("usn_delta");
    let tree = temp.path().join("tree");
    let vsp_dir = temp.path().join("vsp");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(&vsp_dir).unwrap();

    const FOUR_MB: usize = 4 * 1024 * 1024;
    const TEN_MB: usize = 10 * 1024 * 1024;

    // Early scanned directory (right under root) containing a 4 MB file + sibling file.
    let early_dir = tree.join("early_dir");
    std::fs::create_dir_all(&early_dir).unwrap();
    let four_mb_path = early_dir.join("old_4mb.bin");
    {
        let mut f = File::create(&four_mb_path).unwrap();
        f.write_all(&vec![0xAAu8; FOUR_MB]).unwrap();
    }
    let keep_path = early_dir.join("keep.dat");
    {
        let mut f = File::create(&keep_path).unwrap();
        f.write_all(&vec![0xBBu8; 4096]).unwrap();
    }

    // Populate 30 batch subdirs * 60 files (4096B) = 1,800 files so pause mid-scan is deterministic.
    let p4k = vec![0x11u8; 4096];
    for b in 0..30 {
        let sub = tree.join(format!("batch_{b:02}"));
        std::fs::create_dir_all(&sub).unwrap();
        for i in 0..60 {
            let mut f = File::create(sub.join(format!("item_{i:02}.dat"))).unwrap();
            f.write_all(&p4k).unwrap();
        }
    }

    // 1. Baseline uninterrupted scan to establish exact baseline byte totals.
    let vsp_base = vsp_dir.join("usn_base.vsp");
    let base_sess =
        ScanSession::start_with_vsp_path(&tree, &vsp_base, false).expect("start usn baseline");
    base_sess.wait_until_finished();
    let base_alloc = base_sess.telemetry().total_allocated_bytes;
    let base_logical = base_sess.telemetry().total_logical_bytes;
    drop(base_sess);

    // 2. Second scan paused mid-way AFTER `early_dir` has `NODE_FLAG_DIR_SCANNED`.
    let vsp_usn = vsp_dir.join("usn_resume.vsp");
    let sess = ScanSession::start_with_vsp_path(&tree, &vsp_usn, false).expect("start usn scan");
    loop {
        let tel = sess.telemetry();
        let early_scanned = find_first_node_named(sess.vsp(), "early_dir")
            .is_some_and(|(_, n)| (n.flags & NODE_FLAG_DIR_SCANNED) != 0);
        if (early_scanned && tel.scanned_files >= 500)
            || tel.session_state == SESSION_STATE_COMPLETED
        {
            break;
        }
        std::thread::yield_now();
    }
    sess.hibernate_and_close().expect("hibernate before USN delta");

    // Capture `early_dir` and `old_4mb.bin` `file_id_64`s and configure deterministic USN cursor.
    let (early_dir_id, four_mb_id, keep_id) = {
        let raw = VspSessionFile::open_existing(&vsp_usn).expect("open paused vsp");
        let (_, d_node) = find_first_node_named(&raw, "early_dir").expect("early_dir scanned");
        let (_, f_node) = find_first_node_named(&raw, "old_4mb.bin").expect("old_4mb.bin scanned");
        let (_, k_node) = find_first_node_named(&raw, "keep.dat").expect("keep.dat scanned");
        assert_ne!(d_node.flags & NODE_FLAG_DIR_SCANNED, 0);
        assert_ne!(d_node.file_id_64, 0);
        assert_ne!(f_node.file_id_64, 0);

        raw.flush_and_commit_with(|h| {
            h.usn_journal_id = 0xCAFE_BEEF_0001;
            h.last_recorded_usn = 1_000;
        })
        .expect("stamp synthetic USN journal cursor");
        (d_node.file_id_64, f_node.file_id_64, k_node.file_id_64)
    };

    // 3. Mutate disk inside already-scanned `early_dir`: delete 4 MB, create 10 MB!
    std::fs::remove_file(&four_mb_path).expect("delete 4MB file on disk");
    let ten_mb_path = early_dir.join("new_10mb.bin");
    {
        let mut f = File::create(&ten_mb_path).unwrap();
        f.write_all(&vec![0xCCu8; TEN_MB]).unwrap();
    }

    const TEN_MB_FILE_ID: u64 = 0x7777_0000_0000_1010;
    let mut provider = SyntheticUsnDeltaProvider::new(UsnJournalState {
        journal_id: 0xCAFE_BEEF_0001,
        first_usn: 500,
        next_usn: 2_000,
    });
    provider.records.push(UsnChangeRecord {
        usn: 1_100,
        file_id_64: four_mb_id,
        parent_file_id_64: early_dir_id,
        reason: USN_REASON_FILE_DELETE,
        file_attributes: 0,
        name_utf8: "old_4mb.bin".to_owned(),
    });
    provider.records.push(UsnChangeRecord {
        usn: 1_200,
        file_id_64: TEN_MB_FILE_ID,
        parent_file_id_64: early_dir_id,
        reason: USN_REASON_FILE_CREATE,
        file_attributes: 0,
        name_utf8: "new_10mb.bin".to_owned(),
    });
    provider.file_stats.insert(
        TEN_MB_FILE_ID,
        UsnFileStat {
            logical_size: TEN_MB as u64,
            allocated_size: TEN_MB as u64,
            mtime_unix_sec: 1_750_000_000,
            file_attributes: 0,
            is_dir: false,
        },
    );

    // 4. Cold resume with `apply_usn = true` and finish remaining subdirs.
    let resumed = ScanSession::open_and_resume_with_providers(
        &vsp_usn,
        true,
        Arc::new(velospace_core::engine_mft::Win32RawVolumeOpener),
        Some(&provider),
    )
    .expect("open_and_resume with synthetic USN");
    assert_eq!(resumed.last_warning(), WarningCode::Ok);
    resumed.wait_until_finished();

    let final_tel = resumed.telemetry();
    let expected_alloc = base_alloc + (TEN_MB as u64) - (FOUR_MB as u64);
    let expected_logical = base_logical + (TEN_MB as u64) - (FOUR_MB as u64);
    eprintln!(
        "[M4 Gate] USN +10MB/-4MB reconciliation: base_alloc={base_alloc}, final_alloc={}, expected_alloc={expected_alloc} (delta=+{} bytes)",
        final_tel.total_allocated_bytes,
        TEN_MB - FOUR_MB
    );
    assert_eq!(final_tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(final_tel.total_allocated_bytes, expected_alloc);
    assert_eq!(final_tel.total_logical_bytes, expected_logical);
    assert_eq!(resumed.vsp().header().last_recorded_usn, 2_000);
    assert!(find_first_node_named(resumed.vsp(), "new_10mb.bin").is_some());
    assert!(find_first_node_named(resumed.vsp(), "old_4mb.bin").is_none());

    // 5. Verify `refresh_delta_with_provider` handles `USN_REASON_RENAME_NEW_NAME` and `USN_REASON_DATA_EXTEND` (+4096 B).
    let mut delta_prov = SyntheticUsnDeltaProvider::new(UsnJournalState {
        journal_id: 0xCAFE_BEEF_0001,
        first_usn: 500,
        next_usn: 2_500,
    });
    delta_prov.records.push(UsnChangeRecord {
        usn: 2_100,
        file_id_64: keep_id,
        parent_file_id_64: early_dir_id,
        reason: USN_REASON_RENAME_NEW_NAME,
        file_attributes: 0,
        name_utf8: "keep_renamed.dat".to_owned(),
    });
    delta_prov.records.push(UsnChangeRecord {
        usn: 2_200,
        file_id_64: keep_id,
        parent_file_id_64: early_dir_id,
        reason: USN_REASON_DATA_EXTEND,
        file_attributes: 0,
        name_utf8: "keep_renamed.dat".to_owned(),
    });
    delta_prov.file_stats.insert(
        keep_id,
        UsnFileStat {
            logical_size: 8192,
            allocated_size: 8192,
            mtime_unix_sec: 1_750_000_100,
            file_attributes: 0,
            is_dir: false,
        },
    );
    assert_eq!(
        resumed.refresh_delta_with_provider(&delta_prov).unwrap(),
        WarningCode::Ok
    );
    assert_eq!(
        resumed.telemetry().total_allocated_bytes,
        expected_alloc + 4096
    );
    assert!(find_first_node_named(resumed.vsp(), "keep_renamed.dat").is_some());
    assert!(find_first_node_named(resumed.vsp(), "keep.dat").is_none());

    let pre_wrap_hash = resumed.tree_hash();
    let pre_wrap_alloc = resumed.telemetry().total_allocated_bytes;

    // 6. Test USN Journal Wrap Detection:
    //    (a) `FirstUsn > last_recorded_usn` -> `WarningCode::UsnWrapped`, tree untouched.
    let wrapped_cursor_prov = SyntheticUsnDeltaProvider::new(UsnJournalState {
        journal_id: 0xCAFE_BEEF_0001,
        first_usn: 3_000, // > last_recorded_usn (2_500)
        next_usn: 4_000,
    });
    assert_eq!(
        resumed
            .refresh_delta_with_provider(&wrapped_cursor_prov)
            .unwrap(),
        WarningCode::UsnWrapped
    );
    assert_eq!(resumed.last_warning(), WarningCode::UsnWrapped);
    assert_eq!(resumed.tree_hash(), pre_wrap_hash);
    assert_eq!(resumed.telemetry().total_allocated_bytes, pre_wrap_alloc);

    //    (b) `UsnJournalID` mismatch across cold reopen -> `WarningCode::UsnWrapped`, tree untouched.
    resumed.hibernate_and_close().expect("hibernate before journal id wrap");
    let mismatched_id_prov = SyntheticUsnDeltaProvider::new(UsnJournalState {
        journal_id: 0xDEAD_FFFF_9999, // != 0xCAFE_BEEF_0001
        first_usn: 0,
        next_usn: 5_000,
    });
    let reopened_wrap = ScanSession::open_and_resume_with_providers(
        &vsp_usn,
        true,
        Arc::new(velospace_core::engine_mft::Win32RawVolumeOpener),
        Some(&mismatched_id_prov),
    )
    .expect("open with mismatched UsnJournalID");
    assert_eq!(reopened_wrap.last_warning(), WarningCode::UsnWrapped);
    assert_eq!(reopened_wrap.tree_hash(), pre_wrap_hash);
    assert_eq!(
        reopened_wrap.telemetry().total_allocated_bytes,
        pre_wrap_alloc
    );
}

// ---------------------------------------------------------------------------
// Test 3: FlatTreeProjection, ExtStatsManager & node_mark_deleted Invariant
// ---------------------------------------------------------------------------

#[test]
fn flat_projection_ext_stats_and_node_mark_deleted_invariant() {
    let temp = TempM4Dir::new("proj_ext_del");
    let tree = temp.path().join("tree");
    let vsp_path = temp.path().join("proj.vsp");

    let dir_a = tree.join("alpha_dir");
    let dir_b = tree.join("zeta_dir");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();

    // alpha_dir: small.txt (4096 B)
    std::fs::write(dir_a.join("small.txt"), vec![1u8; 4096]).unwrap();
    // zeta_dir: big.vhdx (32768 B) + medium.vhdx (16384 B)
    std::fs::write(dir_b.join("big.vhdx"), vec![2u8; 32_768]).unwrap();
    std::fs::write(dir_b.join("medium.vhdx"), vec![3u8; 16_384]).unwrap();

    let session = ScanSession::start_with_vsp_path(&tree, &vsp_path, false).expect("start proj");
    session.wait_until_finished();
    assert_exact_tree_math_invariant(&session, "initial projection tree");

    // 1. Verify Extension Stats (`ExtStatsManager`): `.vhdx` (2 files, 49152 B) > `.txt` (1 file, 4096 B).
    let stats = session.get_extension_stats(10);
    assert_eq!(stats.len(), 2);
    assert_eq!(stats[0].ext_name, ".vhdx");
    assert_eq!(stats[0].file_count, 2);
    assert_eq!(stats[0].total_allocated_bytes, 49_152);
    assert_eq!(stats[1].ext_name, ".txt");
    assert_eq!(stats[1].file_count, 1);
    assert_eq!(stats[1].total_allocated_bytes, 4096);

    // 2. Verify `FlatTreeProjection`: sorting, toggling, `expand_to_node`, viewport, `node_get_full_path`.
    let rows_alloc_desc = session.tree_set_sort(SORT_COLUMN_ALLOCATED, true);
    assert_eq!(rows_alloc_desc, 3); // root + zeta_dir + alpha_dir
    let vp = session.tree_fetch_viewport(0, 10);
    assert_eq!(vp.len(), 3);
    assert_eq!(vp[0].depth, 0);
    let name1 = unsafe {
        core::str::from_utf8(core::slice::from_raw_parts(
            vp[1].name_utf8_ptr,
            vp[1].name_utf8_len as usize,
        ))
        .unwrap()
    };
    assert_eq!(name1, "zeta_dir");

    // Sort by Name ascending -> alpha_dir before zeta_dir.
    session.tree_set_sort(SORT_COLUMN_NAME, false);
    let vp_name = session.tree_fetch_viewport(0, 10);
    let first_child_name = unsafe {
        core::str::from_utf8(core::slice::from_raw_parts(
            vp_name[1].name_utf8_ptr,
            vp_name[1].name_utf8_len as usize,
        ))
        .unwrap()
    };
    assert_eq!(first_child_name, "alpha_dir");

    // Exercise remaining sort columns without panics.
    for col in [
        SORT_COLUMN_LOGICAL,
        SORT_COLUMN_FILES,
        SORT_COLUMN_SUBFOLDERS,
        SORT_COLUMN_MODIFIED,
    ] {
        assert_eq!(session.tree_set_sort(col, true), 3);
    }

    // `tree_expand_to_node` on `big.vhdx` expands `zeta_dir` and makes its 2 children visible (3 -> 5 rows).
    let (big_idx, _) = find_first_node_named(session.vsp(), "big.vhdx").unwrap();
    let (zeta_idx, _) = find_first_node_named(session.vsp(), "zeta_dir").unwrap();
    let rows_expanded = session.tree_expand_to_node(big_idx);
    assert_eq!(rows_expanded, 5);
    assert_eq!(session.tree_visible_row_count(), 5);
    let full_big_path = session.node_get_full_path(big_idx).unwrap();
    assert!(full_big_path.ends_with(r"zeta_dir\big.vhdx"));
    let big_details = session.node_get_details(big_idx).unwrap();
    assert_eq!(big_details.allocated_size, 32_768);
    assert_ne!(big_details.ext_color_rgba, 0);

    // Toggle collapse `zeta_dir` back to 3 rows, then re-expand.
    assert_eq!(session.tree_toggle_expand(zeta_idx), 3);
    assert_eq!(session.tree_toggle_expand(zeta_idx), 5);

    // 3. Exclude `zeta_dir` -> `ExtStatsManager` updates (`.vhdx` disappears), un-exclude -> restores!
    let r_zeta = session.exclude_node_live(zeta_idx).unwrap();
    let stats_excl = session.get_extension_stats(10);
    assert_eq!(stats_excl.len(), 1);
    assert_eq!(stats_excl[0].ext_name, ".txt");
    assert_exact_tree_math_invariant(&session, "after zeta_dir exclude");

    session.unexclude_rule_live(r_zeta).unwrap();
    session.wait_until_finished();
    let stats_restored = session.get_extension_stats(10);
    assert_eq!(stats_restored.len(), 2);
    assert_eq!(stats_restored[0].total_allocated_bytes, 49_152);
    assert_exact_tree_math_invariant(&session, "after zeta_dir un-exclude");

    // 4. Verify `node_mark_deleted` on `big.vhdx` preserves exact invariant & updates stats/projection.
    let gen_before = session.telemetry().ui_tree_generation;
    session.node_mark_deleted(big_idx).expect("node_mark_deleted");
    assert!(session.telemetry().ui_tree_generation > gen_before);
    assert_eq!(session.telemetry().total_allocated_bytes, 16_384 + 4096);
    assert_eq!(session.tree_visible_row_count(), 4);
    assert_exact_tree_math_invariant(&session, "after node_mark_deleted(big.vhdx)");

    let stats_after_del = session.get_extension_stats(10);
    assert_eq!(stats_after_del[0].ext_name, ".vhdx");
    assert_eq!(stats_after_del[0].file_count, 1);
    assert_eq!(stats_after_del[0].total_allocated_bytes, 16_384);

    // Also test `node_mark_deleted` on an excluded folder (`alpha_dir` excluded then deleted):
    // must subtract `excluded_total_bytes` back to 0 so invariant remains exact!
    let (alpha_idx, _) = find_first_node_named(session.vsp(), "alpha_dir").unwrap();
    let _ = session.exclude_node_live(alpha_idx).unwrap();
    assert_eq!(session.vsp().header().excluded_total_bytes, 4096);
    session.node_mark_deleted(alpha_idx).expect("delete excluded alpha_dir");
    assert_eq!(session.vsp().header().excluded_total_bytes, 0);
    assert_eq!(session.telemetry().total_allocated_bytes, 16_384);
    assert_exact_tree_math_invariant(&session, "after node_mark_deleted(excluded alpha_dir)");

    // Verify `EXCLUSION_KIND_GLOB` matches `*.vhdx` or `medium.vhdx` cleanly.
    let _ = session
        .exclude_pattern_live("*.vhdx", EXCLUSION_KIND_GLOB)
        .unwrap();
    assert_eq!(session.telemetry().total_allocated_bytes, 0);
    assert_eq!(session.vsp().header().excluded_total_bytes, 16_384);
    assert_exact_tree_math_invariant(&session, "after glob exclude");
}

#[test]
fn paused_exclusion_changes_do_not_auto_resume_scan() {
    let temp = TempM4Dir::new("paused_excl");
    let tree = temp.path().join("tree");
    let vsp_dir = temp.path().join("vsp");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(&vsp_dir).unwrap();

    let payload = vec![0x5Au8; 4096];
    let target_dir = tree.join("skip_me");
    std::fs::create_dir_all(&target_dir).unwrap();
    for i in 0..10 {
        std::fs::write(target_dir.join(format!("s_{i}.bin")), &payload).unwrap();
    }
    for b in 0..35 {
        let sub = tree.join(format!("batch_{b:02}"));
        std::fs::create_dir_all(&sub).unwrap();
        for i in 0..60 {
            std::fs::write(sub.join(format!("f_{i:02}.dat")), &payload).unwrap();
        }
    }

    let vsp_base = vsp_dir.join("base.vsp");
    let baseline = ScanSession::start_with_vsp_path(&tree, &vsp_base, false).expect("baseline");
    baseline.wait_until_finished();
    let base_alloc = baseline.telemetry().total_allocated_bytes;
    let base_hash = baseline.tree_hash();
    drop(baseline);

    let vsp_paused = vsp_dir.join("paused.vsp");
    let session =
        ScanSession::start_with_vsp_path(&tree, &vsp_paused, false).expect("paused scan");
    // Wait until at least `skip_me` or some files are discovered, then pause before completion.
    loop {
        let tel = session.telemetry();
        if tel.scanned_files >= 40 || tel.session_state == SESSION_STATE_COMPLETED {
            break;
        }
        std::thread::yield_now();
    }
    session.pause().expect("pause");
    session.wait_until_finished();

    if session.telemetry().session_state == SESSION_STATE_PAUSED_CLEAN {
        let rule_id = session
            .exclude_pattern_live("skip_me", EXCLUSION_KIND_FOLDER_NAME)
            .expect("exclude while paused");
        assert_eq!(
            session.telemetry().session_state,
            SESSION_STATE_PAUSED_CLEAN,
            "adding exclusion while paused must keep session paused"
        );

        session
            .unexclude_rule_live(rule_id)
            .expect("unexclude while paused");
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(
            session.telemetry().session_state,
            SESSION_STATE_PAUSED_CLEAN,
            "removing exclusion while paused must NOT auto-resume scan"
        );

        session
            .resume_in_memory()
            .expect("explicit resume_in_memory");
        session.wait_until_finished();
    }

    assert_eq!(session.telemetry().session_state, SESSION_STATE_COMPLETED);
    assert_eq!(session.telemetry().total_allocated_bytes, base_alloc);
    assert_eq!(session.tree_hash(), base_hash);
    assert_exact_tree_math_invariant(&session, "paused unexclude then explicit resume");
}

#[test]
fn query_files_by_ext_returns_sorted_paths_and_respects_exclusions_and_limit() {
    let temp = TempM4Dir::new("query_ext");
    let tree = temp.path().join("tree");
    let vsp_path = temp.path().join("query_ext.vsp");

    let dir_a = tree.join("folder_a");
    let dir_b = tree.join("folder_b");
    let dir_excl = tree.join("excluded_dir");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::create_dir_all(&dir_excl).unwrap();

    std::fs::write(dir_a.join("small.log"), vec![1u8; 4096]).unwrap();
    std::fs::write(dir_b.join("medium.log"), vec![2u8; 16_384]).unwrap();
    std::fs::write(dir_b.join("large.log"), vec![3u8; 32_768]).unwrap();
    std::fs::write(dir_excl.join("hidden.log"), vec![4u8; 65_536]).unwrap();
    std::fs::write(dir_a.join("other.txt"), vec![5u8; 8192]).unwrap();

    let session = ScanSession::start_with_vsp_path(&tree, &vsp_path, false).expect("start");
    session.wait_until_finished();

    let _excl_rule = session
        .exclude_pattern_live("excluded_dir", EXCLUSION_KIND_FOLDER_NAME)
        .expect("exclude excluded_dir");

    let stats = session.get_extension_stats(10);
    let log_stat = stats
        .iter()
        .find(|s| s.ext_name == ".log")
        .expect(".log stat must exist");

    // Request top 2 of 3 active `.log` files.
    let resp = session.query_files_by_ext(log_stat.ext_id, 2);
    assert_eq!(resp.ext_id, log_stat.ext_id);
    assert_eq!(resp.ext_name, ".log");
    assert_eq!(resp.total_count, 3);
    assert_eq!(resp.files.len(), 2);
    assert_eq!(resp.files[0].name, "large.log");
    assert_eq!(resp.files[0].allocated_size, 32_768);
    assert!(resp.files[0].full_path.ends_with(r"folder_b\large.log"));
    assert_eq!(resp.files[1].name, "medium.log");
    assert_eq!(resp.files[1].allocated_size, 16_384);
    assert!(resp.files[1].full_path.ends_with(r"folder_b\medium.log"));
}
