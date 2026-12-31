//! Milestone 2 Black-Box Acceptance & Regression Tests for `velospace-core`:
//! Engine B (`NtQueryDirectoryFileEx` + work-stealing), `ScanSession`, `privileges`,
//! cyclic junction cycle breaking, hardlink deduplication, `< 150 ms` pause/hibernate,
//! cold-start resume, `open_inspect`, and dirty crash recovery (`SESSION_STATE_SCANNING`).

use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use velospace_core::privileges::{
    enable_scan_privileges, is_elevated_with_backup_privilege, set_thread_eco_qos,
    vs_security_enable_privileges,
};
use velospace_core::session::ScanSession;
use velospace_core::{
    ACTIVE_ENGINE_DIR_TRAVERSAL, NODE_FLAG_DIR_SCANNED, NODE_FLAG_IS_DIR,
    NODE_FLAG_IS_HARDLINK_EXTRA, NODE_FLAG_IS_REPARSE_POINT, NO_NODE, SESSION_STATE_COMPLETED,
    SESSION_STATE_PAUSED_CLEAN, SESSION_STATE_SCANNING, VspSessionFile, WarningCode,
};

static NEXT_FIXTURE_ID: AtomicU64 = AtomicU64::new(1);

struct TempTreeGuard {
    root: PathBuf,
    vsp_dir: PathBuf,
    junctions: Vec<PathBuf>,
}

impl TempTreeGuard {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("velospace_m2_{prefix}_{pid}_{seq}_{nanos}"));
        let root = base.join("tree");
        let vsp_dir = base.join("sessions");
        std::fs::create_dir_all(&root).expect("create fixture tree dir");
        std::fs::create_dir_all(&vsp_dir).expect("create fixture vsp dir");
        Self {
            root,
            vsp_dir,
            junctions: Vec::new(),
        }
    }

    fn add_junction(&mut self, link_path: PathBuf, target_path: &Path) {
        let output = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&link_path)
            .arg(target_path)
            .output()
            .expect("spawn cmd /C mklink /J");
        assert!(
            output.status.success(),
            "mklink /J failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        self.junctions.push(link_path);
    }
}

impl Drop for TempTreeGuard {
    fn drop(&mut self) {
        // Remove cyclic junctions explicitly via `remove_dir` BEFORE `remove_dir_all`.
        for j in &self.junctions {
            let _ = std::fs::remove_dir(j);
        }
        if let Some(parent) = self.root.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

/// Builds a deterministic directory tree with `top_dirs * subdirs_per_top * files_per_subdir`
/// 4096-byte files, plus hardlinks in `root` and subdirectories, and cyclic directory junctions.
fn populate_fixture_tree(
    guard: &mut TempTreeGuard,
    top_dirs: usize,
    subdirs_per_top: usize,
    files_per_subdir: usize,
) -> (usize, u64) {
    let payload_4k = vec![0x5Au8; 4096];
    let payload_8k = vec![0xA5u8; 8192];

    // Create root primary file for hardlink dedup (`8192` bytes).
    let hl_origin = guard.root.join("hl_root.bin");
    {
        let mut f = File::create(&hl_origin).expect("create hl_root.bin");
        f.write_all(&payload_8k).expect("write hl_root.bin");
    }

    // Create top-level dirs and populate leaf subdirs in parallel using scoped threads.
    let top_paths: Vec<PathBuf> = (0..top_dirs)
        .map(|t| {
            let p = guard.root.join(format!("top_{t:02}"));
            std::fs::create_dir_all(&p).expect("create top dir");
            p
        })
        .collect();

    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8);

    std::thread::scope(|scope| {
        for chunk in top_paths.chunks(top_dirs.div_ceil(worker_count)) {
            let payload_ref = &payload_4k;
            scope.spawn(move || {
                for top_dir in chunk {
                    for s in 0..subdirs_per_top {
                        let sub = top_dir.join(format!("sub_{s:02}"));
                        std::fs::create_dir_all(&sub).expect("create leaf subdir");
                        for f_idx in 0..files_per_subdir {
                            let file_path = sub.join(format!("f_{f_idx:03}.dat"));
                            let mut f = File::create(&file_path).expect("create data file");
                            f.write_all(payload_ref).expect("write 4096B file");
                        }
                    }
                }
            });
        }
    });

    // Place extra hardlinks across early, middle, and late top-level directories.
    let hl_targets = [
        guard.root.join("top_00").join("hl_early.bin"),
        guard.root.join(format!("top_{:02}", top_dirs / 2)).join("hl_mid.bin"),
        guard.root.join(format!("top_{:02}", top_dirs - 1)).join("hl_late.bin"),
    ];
    for link_path in &hl_targets {
        std::fs::hard_link(&hl_origin, link_path).expect("create hard_link");
    }

    // Create cyclic directory junctions pointing back to root and an ancestor folder.
    guard.add_junction(
        guard.root.join("top_01").join("cycle_to_root"),
        &guard.root.clone(),
    );
    if top_dirs > 3 {
        let target = guard.root.join("top_01");
        guard.add_junction(
            guard.root.join("top_03").join("cycle_to_top01"),
            &target,
        );
    }

    let regular_files = top_dirs * subdirs_per_top * files_per_subdir;
    let total_file_entries = regular_files + 1 + hl_targets.len();
    let expected_logical_bytes =
        (regular_files as u64) * 4096 + (1 + hl_targets.len() as u64) * 8192;
    (total_file_entries, expected_logical_bytes)
}

fn find_nodes_by_name(vsp: &VspSessionFile, target_name: &str) -> Vec<(u32, velospace_core::FileNode)> {
    let arena = vsp.node_arena();
    let pool = vsp.string_pool();
    let mut matches = Vec::new();
    for idx in 0..arena.node_count() {
        if let Some(node) = arena.read_node(idx)
            && let Some(name) = pool.get_str(node.name_offset, node.name_len)
            && name == target_name
        {
            matches.push((idx, node));
        }
    }
    matches
}

// ---------------------------------------------------------------------------
// Test 1: 50,000+ files + cyclic junction + hardlinks + 40% pause/resume
// ---------------------------------------------------------------------------

#[test]
fn fifty_thousand_files_junction_hardlinks_and_40pct_pause_resume() {
    let mut guard = TempTreeGuard::new("50k_resume");

    // 20 * 50 * 50 = 50,000 regular files + 1 primary hardlink + 3 extra hardlinks = 50,004 files.
    let setup_start = Instant::now();
    let (expected_files, expected_logical) = populate_fixture_tree(&mut guard, 20, 50, 50);
    assert!(expected_files >= 50_000);
    eprintln!(
        "[M2 Gate] Built {expected_files} file fixture (+2 cyclic junctions) in {:.2}s",
        setup_start.elapsed().as_secs_f64()
    );

    // 1. Uninterrupted baseline scan.
    let vsp_baseline = guard.vsp_dir.join("baseline.vsp");
    let baseline = ScanSession::start_with_vsp_path(&guard.root, &vsp_baseline, false)
        .expect("start baseline scan");
    baseline.wait_until_finished();

    let base_tel = baseline.telemetry();
    let base_hash = baseline.tree_hash();
    eprintln!(
        "[M2 Gate] Baseline scan: files={} dirs={} alloc={} logical={} hash={:#018x}",
        base_tel.scanned_files,
        base_tel.scanned_dirs,
        base_tel.total_allocated_bytes,
        base_tel.total_logical_bytes,
        base_hash
    );

    assert_eq!(base_tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(base_tel.active_engine, ACTIVE_ENGINE_DIR_TRAVERSAL);
    assert_eq!(base_tel.scanned_files, expected_files as u64);
    assert_eq!(base_tel.total_logical_bytes, expected_logical);
    assert!(base_tel.total_allocated_bytes >= (50_000 * 4096) + 8192);
    assert_ne!(base_hash, 0);

    // Verify cyclic junctions are flagged `NODE_FLAG_IS_REPARSE_POINT` and never traversed.
    for j_name in ["cycle_to_root", "cycle_to_top01"] {
        let found = find_nodes_by_name(baseline.vsp(), j_name);
        assert_eq!(found.len(), 1, "expected exactly 1 junction node for {j_name}");
        let (_, j_node) = found[0];
        assert_ne!(j_node.flags & NODE_FLAG_IS_DIR, 0);
        assert_ne!(j_node.flags & NODE_FLAG_IS_REPARSE_POINT, 0);
        assert_eq!(j_node.flags & NODE_FLAG_DIR_SCANNED, 0);
        assert_eq!(j_node.first_child_idx, NO_NODE);
    }

    // Verify hardlink deduplication: `hl_root.bin` counted once, extra links have `NODE_FLAG_IS_HARDLINK_EXTRA` & `allocated_size == 0`.
    let primary_hl = find_nodes_by_name(baseline.vsp(), "hl_root.bin");
    assert_eq!(primary_hl.len(), 1);
    assert_eq!(primary_hl[0].1.flags & NODE_FLAG_IS_HARDLINK_EXTRA, 0);
    assert!(primary_hl[0].1.allocated_size >= 8192);
    for extra_name in ["hl_early.bin", "hl_mid.bin", "hl_late.bin"] {
        let extra = find_nodes_by_name(baseline.vsp(), extra_name);
        assert_eq!(extra.len(), 1);
        assert_ne!(extra[0].1.flags & NODE_FLAG_IS_HARDLINK_EXTRA, 0);
        assert_eq!(extra[0].1.allocated_size, 0);
        assert_eq!(extra[0].1.logical_size, 8192);
    }

    drop(baseline);

    // 2. Second scan interrupted at ~40% (`15_000..=35_000` files), hibernated, dropped, inspected, then resumed.
    let vsp_resumed = guard.vsp_dir.join("pause_resume.vsp");
    let pause_trigger = (expected_files as u64) * 35 / 100; // ~17,500 files
    let session = ScanSession::start_with_vsp_path(&guard.root, &vsp_resumed, false)
        .expect("start resumable scan");

    let mut last_tel = session.telemetry();
    while last_tel.session_state != SESSION_STATE_COMPLETED {
        if last_tel.scanned_files >= pause_trigger {
            break;
        }
        std::thread::yield_now();
        last_tel = session.telemetry();
    }
    assert_ne!(
        last_tel.session_state, SESSION_STATE_COMPLETED,
        "scan completed before pause trigger ({} / {expected_files})",
        last_tel.scanned_files
    );

    let pause_start = Instant::now();
    session
        .hibernate_and_close()
        .expect("hibernate_and_close at ~40%");
    let pause_elapsed = pause_start.elapsed();
    eprintln!(
        "[M2 Gate] hibernate_and_close latency: {:.2} ms (paused at ~{} files)",
        pause_elapsed.as_secs_f64() * 1000.0,
        last_tel.scanned_files
    );
    assert!(
        pause_elapsed < Duration::from_millis(150),
        "hibernate_and_close took {:?}, expected < 150 ms",
        pause_elapsed
    );

    // Verify `open_inspect` loads hibernated `.vsp` without starting workers (`PausedClean`).
    {
        let inspect = ScanSession::open_inspect(&vsp_resumed).expect("open_inspect");
        let inspect_tel = inspect.telemetry();
        assert_eq!(inspect_tel.session_state, SESSION_STATE_PAUSED_CLEAN);
        assert!(
            inspect_tel.scanned_files >= 15_000 && inspect_tel.scanned_files < expected_files as u64,
            "expected paused scanned_files near ~40% (15k..<50k), got {}",
            inspect_tel.scanned_files
        );
        eprintln!(
            "[M2 Gate] Inspected paused .vsp: state=PausedClean scanned_files={}/{} ({:.1}%)",
            inspect_tel.scanned_files,
            expected_files,
            (inspect_tel.scanned_files as f64 / expected_files as f64) * 100.0
        );
    }

    // Verify `list_saved_sessions_in` discovers the hibernated `.vsp` once closed.
    {
        let saved =
            ScanSession::list_saved_sessions_in(&guard.vsp_dir).expect("list_saved_sessions_in");
        assert!(saved.iter().any(|s| {
            Path::new(&s.vsp_path) == vsp_resumed && s.session_state == SESSION_STATE_PAUSED_CLEAN
        }));
    }

    // Reopen from disk and resume to 100% completion.
    let resume_start = Instant::now();
    let resumed = ScanSession::open_and_resume(&vsp_resumed, false).expect("open_and_resume");
    let resume_open_elapsed = resume_start.elapsed();
    assert_eq!(resumed.last_warning(), WarningCode::Ok);
    resumed.wait_until_finished();

    let res_tel = resumed.telemetry();
    let res_hash = resumed.tree_hash();
    eprintln!(
        "[M2 Gate] Resumed scan: open_and_resume={:.2} ms, files={} dirs={} alloc={} logical={} hash={:#018x}",
        resume_open_elapsed.as_secs_f64() * 1000.0,
        res_tel.scanned_files,
        res_tel.scanned_dirs,
        res_tel.total_allocated_bytes,
        res_tel.total_logical_bytes,
        res_hash
    );

    assert_eq!(res_tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(res_tel.scanned_files, base_tel.scanned_files);
    assert_eq!(res_tel.scanned_dirs, base_tel.scanned_dirs);
    assert_eq!(res_tel.total_allocated_bytes, base_tel.total_allocated_bytes);
    assert_eq!(res_tel.total_logical_bytes, base_tel.total_logical_bytes);
    assert_eq!(res_hash, base_hash);

    // Confirm post-resume extra hardlink was still deduplicated.
    let late_hl = find_nodes_by_name(resumed.vsp(), "hl_late.bin");
    assert_eq!(late_hl.len(), 1);
    assert_ne!(late_hl[0].1.flags & NODE_FLAG_IS_HARDLINK_EXTRA, 0);
    assert_eq!(late_hl[0].1.allocated_size, 0);

    drop(resumed);

    // Verify `discard` removes `.vsp` cleanly.
    ScanSession::discard(&vsp_resumed).expect("discard resumed vsp");
    assert!(!vsp_resumed.exists());
}

// ---------------------------------------------------------------------------
// Test 2: Dirty Crash Recovery (SESSION_STATE_SCANNING) + Privileges / QoS / Volumes
// ---------------------------------------------------------------------------

#[test]
fn dirty_crash_recovery_from_scanning_state_and_privileges_qos_smoke() {
    // 1. Privileges, EcoQoS, and volume discovery smoke checks.
    let priv1 = enable_scan_privileges().expect("enable_scan_privileges");
    let priv2 = vs_security_enable_privileges().expect("vs_security_enable_privileges");
    assert_eq!(priv1, priv2);
    assert_eq!(
        priv1.is_elevated_with_backup(),
        is_elevated_with_backup_privilege()
    );

    set_thread_eco_qos(true).expect("enable thread EcoQoS");
    set_thread_eco_qos(false).expect("restore thread P-core QoS");

    let volumes = ScanSession::list_volumes().expect("list_volumes");
    assert!(!volumes.is_empty(), "expected at least one mounted volume");
    assert!(volumes.iter().all(|v| !v.root_path.is_empty() && v.cluster_size_bytes >= 4096));

    // 2. Build fixture tree (10 * 20 * 25 = 5,000 files + hardlinks + junction) and get baseline.
    let mut guard = TempTreeGuard::new("dirty_crash");
    let (expected_files, expected_logical) = populate_fixture_tree(&mut guard, 10, 20, 25);

    let vsp_baseline = guard.vsp_dir.join("crash_baseline.vsp");
    let baseline = ScanSession::start_with_vsp_path(&guard.root, &vsp_baseline, true)
        .expect("start baseline with io_low_priority");
    baseline.set_io_priority(false).expect("toggle io_low_priority");
    baseline.wait_until_finished();
    let base_tel = baseline.telemetry();
    let base_hash = baseline.tree_hash();
    assert_eq!(base_tel.scanned_files, expected_files as u64);
    assert_eq!(base_tel.total_logical_bytes, expected_logical);
    drop(baseline);

    // 3. Start second scan, pause around ~35%, then force `.vsp` header to `SESSION_STATE_SCANNING`
    //    with an empty `PendingWorkQueue` to simulate a mid-scan process crash.
    let vsp_crash = guard.vsp_dir.join("simulated_crash.vsp");
    let session = ScanSession::start_with_vsp_path(&guard.root, &vsp_crash, false)
        .expect("start crash-sim scan");
    let trigger = (expected_files as u64) * 35 / 100;
    loop {
        let tel = session.telemetry();
        if tel.session_state == SESSION_STATE_COMPLETED || tel.scanned_files >= trigger {
            break;
        }
        std::thread::yield_now();
    }
    session.hibernate_and_close().expect("hibernate before crash simulation");

    {
        let raw_vsp = VspSessionFile::open_existing(&vsp_crash).expect("open raw vsp");
        raw_vsp.pending_queue().reset();
        raw_vsp
            .flush_and_commit_with(|hdr| {
                hdr.session_state = SESSION_STATE_SCANNING;
            })
            .expect("commit simulated dirty Scanning header");
    }

    // 4. Reopen with `open_and_resume`: must rebuild work queue from `!DIR_SCANNED` nodes,
    //    reconstruct hardlink & visited-dir sets, and finish with identical hash & byte totals.
    let recovered =
        ScanSession::open_and_resume(&vsp_crash, false).expect("open_and_resume after crash");
    recovered.wait_until_finished();

    let rec_tel = recovered.telemetry();
    let rec_hash = recovered.tree_hash();
    eprintln!(
        "[M2 Gate] Dirty crash recovery: files={} dirs={} alloc={} logical={} hash={:#018x}",
        rec_tel.scanned_files,
        rec_tel.scanned_dirs,
        rec_tel.total_allocated_bytes,
        rec_tel.total_logical_bytes,
        rec_hash
    );

    assert_eq!(rec_tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(rec_tel.scanned_files, base_tel.scanned_files);
    assert_eq!(rec_tel.scanned_dirs, base_tel.scanned_dirs);
    assert_eq!(rec_tel.total_allocated_bytes, base_tel.total_allocated_bytes);
    assert_eq!(rec_tel.total_logical_bytes, base_tel.total_logical_bytes);
    assert_eq!(rec_hash, base_hash);
}
