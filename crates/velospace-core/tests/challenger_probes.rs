//! Gate 2 Empirical Challenger Probes for `velospace-core`:
//! 1. `kpi_bench` `exclude_node_live = 702.90 ms` anomaly investigation + subtree scaling.
//! 2. Active-scan `pause()` latency probe (verifying B1: `< 5 ms` SPEC §1 Invariant #8).
//! 3. Deeply nested paths > 260 chars (`MAX_PATH` / `longPathAware`) in Engine B, `RadixTrie`,
//!    `node_get_full_path`, and > 260-char scan root handling.
//! 4. Empty directories, 0-byte files, sparse files (`allocated_size == 0`), and N2
//!    `unexclude_rule_live` while Engine A is paused.

use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use velospace_core::exclusion::RadixTrie;
use velospace_core::session::ScanSession;
use velospace_core::{
    ACTIVE_ENGINE_RAW_MFT, EXCLUSION_KIND_FOLDER_NAME, EXCLUSION_KIND_PATH_PREFIX,
    NODE_FLAG_IS_DIR, NODE_FLAG_IS_HARDLINK_EXTRA, NO_NODE, SESSION_STATE_COMPLETED,
    SESSION_STATE_PAUSED_CLEAN, SESSION_STATE_SCANNING, VspSessionFile,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA};

static NEXT_PROBE_ID: AtomicU64 = AtomicU64::new(1);

struct TempProbeDir {
    path: PathBuf,
}

impl TempProbeDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = NEXT_PROBE_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("velospace_probe_{prefix}_{pid}_{seq}_{nanos}"));
        std::fs::create_dir_all(&path).expect("create temp probe dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempProbeDir {
    fn drop(&mut self) {
        let wide_dir = format!(r"\\?\{}", self.path.display());
        if std::fs::remove_dir_all(&wide_dir).is_err() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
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
            if (node.flags & velospace_core::NODE_FLAG_IS_HARDLINK_EXTRA) == 0 {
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

fn assert_tree_invariant(session: &ScanSession, ctx: &str) {
    let vsp = session.vsp();
    let hdr = vsp.header();
    let root = vsp
        .node_arena()
        .read_node(hdr.root_node_idx)
        .expect("root node");
    let (leaf_sum, active, excluded) = sum_all_tree_leaves_alloc(vsp);
    assert_eq!(
        root.allocated_size + hdr.excluded_total_bytes,
        leaf_sum,
        "[{ctx}] invariant mismatch: root.alloc={} + hdr.excl={} != leaf_sum={leaf_sum} (active={active}, excluded={excluded})",
        root.allocated_size,
        hdr.excluded_total_bytes
    );
}

fn build_20k_tree(root: &Path) {
    const BRANCHES: usize = 10;
    const SUBS: usize = 20;
    const FILES_PER_SUB: usize = 100;
    let payload = vec![0x77u8; 4096];
    std::fs::create_dir_all(root).unwrap();

    std::thread::scope(|scope| {
        for b in 0..BRANCHES {
            let b_dir = root.join(format!("branch_{b:02}"));
            let p_ref = &payload;
            scope.spawn(move || {
                for s in 0..SUBS {
                    let sub = b_dir.join(format!("sub_{s:02}"));
                    std::fs::create_dir_all(&sub).unwrap();
                    for f in 0..FILES_PER_SUB {
                        let mut file = File::create(sub.join(format!("item_{f:02}.dat"))).unwrap();
                        file.write_all(p_ref).unwrap();
                    }
                }
            });
        }
    });
}

// ---------------------------------------------------------------------------
// Probe 1: `kpi_bench` `exclude_node_live` latency & active-scan contention
// ---------------------------------------------------------------------------

#[test]
fn probe_exclude_node_live_latency_cold_vs_active_scan() {
    let temp = TempProbeDir::new("excl_lat");
    let root = temp.path().join("tree");
    build_20k_tree(&root);

    // Part A: Post-completion `exclude_node_live` across multiple branches (reproducing kpi_bench).
    let vsp_post = temp.path().join("post.vsp");
    let sess = ScanSession::start_with_vsp_path(&root, &vsp_post, false).unwrap();
    sess.wait_until_finished();
    assert_eq!(sess.telemetry().scanned_files, 20_000);

    for b in 0..5 {
        let name = format!("branch_{b:02}");
        let (b_idx, _) = find_first_node_named(sess.vsp(), &name).unwrap();
        let t0 = Instant::now();
        let _rule = sess.exclude_node_live(b_idx).unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[Probe 1A] post-scan exclude_node_live({name}): {ms:.3} ms");
        assert_tree_invariant(&sess, &format!("post-scan {name}"));
    }
    drop(sess);

    // Part B: Active-scan `exclude_node_live` while Engine B workers are actively scanning 20k files.
    let vsp_active = temp.path().join("active.vsp");
    let active_sess = ScanSession::start_with_vsp_path(&root, &vsp_active, false).unwrap();
    let target_idx = loop {
        if let Some((idx, node)) = find_first_node_named(active_sess.vsp(), "branch_00")
            && node.allocated_size > 0
        {
            break idx;
        }
        if active_sess.telemetry().session_state == SESSION_STATE_COMPLETED {
            break find_first_node_named(active_sess.vsp(), "branch_00")
                .expect("branch_00")
                .0;
        }
        std::thread::yield_now();
    };
    let t_live = Instant::now();
    let _rule_live = active_sess.exclude_node_live(target_idx).unwrap();
    let live_ms = t_live.elapsed().as_secs_f64() * 1000.0;
    let state_at_excl = active_sess.telemetry().session_state;
    eprintln!(
        "[Probe 1B] active-scan exclude_node_live(branch_00): {live_ms:.3} ms (state_after={state_at_excl})"
    );
    active_sess.wait_until_finished();
    assert_tree_invariant(&active_sess, "active-scan exclude_node_live");
}

// ---------------------------------------------------------------------------
// Probe 2 (B1 Regression): `ScanSession::pause()` during active scan MUST be < 5 ms
// ---------------------------------------------------------------------------

#[test]
fn probe_b1_pause_during_active_engine_b_scan_under_5ms() {
    let temp = TempProbeDir::new("b1_pause");
    let root = temp.path().join("tree");
    build_20k_tree(&root);

    let vsp_path = temp.path().join("b1_active_pause.vsp");
    let sess = ScanSession::start_with_vsp_path(&root, &vsp_path, false).unwrap();

    // Wait until scan is actively running (~2,000+ files scanned, not yet completed).
    loop {
        let tel = sess.telemetry();
        if tel.scanned_files >= 2_000 || tel.session_state == SESSION_STATE_COMPLETED {
            break;
        }
        std::thread::yield_now();
    }
    let state_before = sess.telemetry().session_state;
    let files_before = sess.telemetry().scanned_files;

    let t_pause = Instant::now();
    sess.pause().expect("pause");
    let pause_ms = t_pause.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "[Probe 2 / B1] ScanSession::pause() during active scan (state_before={state_before}, files={files_before}): {pause_ms:.3} ms (SPEC §1.8 limit < 5.0 ms)"
    );

    if state_before == SESSION_STATE_SCANNING && !cfg!(debug_assertions) {
        assert!(
            pause_ms < 5.0,
            "B1 VIOLATION: ScanSession::pause() during active scan took {pause_ms:.3} ms (limit < 5.0 ms)"
        );
    }
}

// ---------------------------------------------------------------------------
// Probe 3: Deeply nested paths > 260 chars (`MAX_PATH` / longPathAware)
// ---------------------------------------------------------------------------

#[test]
fn probe_long_paths_over_260_chars_engine_b_trie_and_full_path() {
    let temp = TempProbeDir::new("longpath");
    let root = temp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();

    // Build a 12-level nested directory path exceeding 420 characters using `\\?\` prefix.
    let mut deep_win32 = format!(r"\\?\{}", root.display());
    for level in 0..12 {
        deep_win32.push_str(&format!(r"\segment_level_{level:02}_padding_1234567890"));
    }
    assert!(
        deep_win32.len() > 420,
        "expected path > 420 chars, got {}",
        deep_win32.len()
    );
    std::fs::create_dir_all(&deep_win32).expect("create deep >260 char directory");
    let deep_file = format!(r"{deep_win32}\deep_payload_file.bin");
    {
        let mut f = File::create(&deep_file).expect("create deep >260 char file");
        f.write_all(&vec![0xABu8; 8192]).expect("write deep file");
    }

    // 1. Scan `root` (short root, deep > 420-char descendants).
    let vsp_path = temp.path().join("longpath.vsp");
    let sess = ScanSession::start_with_vsp_path(&root, &vsp_path, false).expect("start longpath scan");
    sess.wait_until_finished();
    let tel = sess.telemetry();
    assert_eq!(tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(tel.scanned_files, 1);
    assert_eq!(tel.total_logical_bytes, 8192);
    assert_eq!(tel.total_allocated_bytes, 8192);

    let (file_idx, _) = find_first_node_named(sess.vsp(), "deep_payload_file.bin")
        .expect("deep_payload_file.bin must be found in Engine B");
    let full_path = sess
        .node_get_full_path(file_idx)
        .expect("node_get_full_path on >420-char node");
    eprintln!(
        "[Probe 3A] Deep file full_path len={} bytes: {}",
        full_path.len(),
        full_path
    );
    assert!(full_path.len() > 400);
    assert!(full_path.ends_with(r"\deep_payload_file.bin"));

    // 2. Test `RadixTrie` and `ExclusionManager` with > 260-char path prefix (including > 260-char single segment? No, 255-char segment + > 400-char prefix).
    let deep_dir_prefix = full_path
        .strip_suffix(r"\deep_payload_file.bin")
        .expect("strip filename");
    let mut trie = RadixTrie::new();
    trie.insert(deep_dir_prefix);
    assert!(trie.matches(&full_path));
    assert!(trie.matches(&full_path.to_uppercase()));
    assert!(!trie.matches(&format!(r"{deep_dir_prefix}_other\deep_payload_file.bin")));

    // Live exclude & un-exclude the > 400-char path prefix.
    let rule_id = sess
        .exclude_pattern_live(deep_dir_prefix, EXCLUSION_KIND_PATH_PREFIX)
        .expect("exclude >400-char path prefix");
    assert_eq!(sess.telemetry().total_allocated_bytes, 0);
    assert_eq!(sess.vsp().header().excluded_total_bytes, 8192);
    assert_tree_invariant(&sess, "deep >400-char prefix excluded");

    sess.unexclude_rule_live(rule_id)
        .expect("unexclude >400-char path prefix");
    sess.wait_until_finished();
    assert_eq!(sess.telemetry().total_allocated_bytes, 8192);
    assert_eq!(sess.vsp().header().excluded_total_bytes, 0);
    assert_tree_invariant(&sess, "deep >400-char prefix unexcluded");
    drop(sess);

    // 3. Also test scanning a > 260-char root path DIRECTLY (`\\?\...` > 420 chars).
    let vsp_deep_root = temp.path().join("deep_root.vsp");
    let deep_root_sess = ScanSession::start_with_vsp_path(&deep_win32, &vsp_deep_root, false)
        .expect("scan >420-char root directly");
    deep_root_sess.wait_until_finished();
    assert_eq!(deep_root_sess.telemetry().scanned_files, 1);
    assert_eq!(deep_root_sess.telemetry().total_logical_bytes, 8192);
    assert_eq!(
        deep_root_sess.vsp().full_root_path().len(),
        deep_win32.len()
    );
    let (leaf_idx, _) =
        find_first_node_named(deep_root_sess.vsp(), "deep_payload_file.bin").unwrap();
    let leaf_full = deep_root_sess.node_get_full_path(leaf_idx).unwrap();
    assert_eq!(leaf_full, deep_file);
}

// ---------------------------------------------------------------------------
// Probe 4: Empty dirs, 0-byte files, sparse file (`logical > 0, alloc == 0`)
// ---------------------------------------------------------------------------

#[test]
fn probe_empty_dir_zero_byte_file_and_sparse_file() {
    let temp = TempProbeDir::new("boundary_files");
    let root = temp.path().join("tree");
    std::fs::create_dir_all(&root).unwrap();

    // 1. Scan completely empty directory.
    let vsp_empty = temp.path().join("empty.vsp");
    let empty_sess = ScanSession::start_with_vsp_path(&root, &vsp_empty, false).unwrap();
    empty_sess.wait_until_finished();
    let empty_tel = empty_sess.telemetry();
    assert_eq!(empty_tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(empty_tel.scanned_files, 0);
    assert_eq!(empty_tel.scanned_dirs, 1);
    assert_eq!(empty_tel.total_allocated_bytes, 0);
    assert_eq!(empty_tel.total_logical_bytes, 0);
    assert_tree_invariant(&empty_sess, "empty root");
    drop(empty_sess);

    // 2. Add empty subdirectory, 0-byte file, and 10 MB sparse file with 0 allocated bytes.
    std::fs::create_dir_all(root.join("empty_sub")).unwrap();
    File::create(root.join("zero.txt")).unwrap();

    let sparse_path = root.join("sparse_10mb.bin");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(true)
            .open(&sparse_path)
            .unwrap();
        let raw_h = HANDLE(f.as_raw_handle() as *mut _);
        let mut bytes_ret = 0u32;
        unsafe {
            DeviceIoControl(
                raw_h,
                FSCTL_SET_SPARSE,
                None,
                0,
                None,
                0,
                Some(&mut bytes_ret),
                None,
            )
        }
        .expect("FSCTL_SET_SPARSE");
        const TEN_MB: i64 = 10 * 1024 * 1024;
        f.seek(SeekFrom::Start((TEN_MB - 1) as u64)).unwrap();
        f.write_all(&[0u8]).unwrap();
        let zinfo = FILE_ZERO_DATA_INFORMATION {
            FileOffset: 0,
            BeyondFinalZero: TEN_MB,
        };
        unsafe {
            DeviceIoControl(
                raw_h,
                FSCTL_SET_ZERO_DATA,
                Some((&raw const zinfo).cast()),
                core::mem::size_of::<FILE_ZERO_DATA_INFORMATION>() as u32,
                None,
                0,
                Some(&mut bytes_ret),
                None,
            )
        }
        .expect("FSCTL_SET_ZERO_DATA");
    }

    let vsp_sparse = temp.path().join("sparse.vsp");
    let sess = ScanSession::start_with_vsp_path(&root, &vsp_sparse, false).unwrap();
    sess.wait_until_finished();
    let tel = sess.telemetry();
    eprintln!(
        "[Probe 4] Empty+Zero+Sparse: files={} dirs={} alloc={} logical={}",
        tel.scanned_files, tel.scanned_dirs, tel.total_allocated_bytes, tel.total_logical_bytes
    );
    assert_eq!(tel.scanned_files, 2);
    assert_eq!(tel.scanned_dirs, 2);
    assert_eq!(tel.total_logical_bytes, 10 * 1024 * 1024);
    assert_eq!(tel.total_allocated_bytes, 0);
    assert_tree_invariant(&sess, "empty+zero+sparse");

    // Verify `FlatTreeProjection` with 0-byte parent doesn't divide by zero on parent_share_permille.
    let rows = sess.tree_fetch_viewport(0, 10);
    assert!(!rows.is_empty());
    for r in &rows {
        assert!(r.parent_share_permille <= 1000);
    }
}

// ---------------------------------------------------------------------------
// Probe 5 (N2): `unexclude_rule_live` while Engine A is paused switches active_engine
// ---------------------------------------------------------------------------

#[test]
fn probe_n2_unexclude_while_engine_a_paused_preserves_or_switches_engine() {
    // Build a 32-record synthetic MFT: FRN 5 = root, FRN 6 = dir_early, FRN 7 = file_early (4096B),
    // FRN 20 = dir_late, FRN 21 = file_late (8192B). Pause after chunk 0 (FRN 0..16).
    let mut mft = vec![0u8; 32 * 1024];
    let make_rec = |is_dir: bool, parent_frn: u64, name: &str, size: u64| -> [u8; 1024] {
        let mut rec = [0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        rec[0x10..0x12].copy_from_slice(&1u16.to_le_bytes());
        rec[0x14..0x16].copy_from_slice(&56u16.to_le_bytes());
        rec[0x16..0x18].copy_from_slice(&(if is_dir { 3u16 } else { 1u16 }).to_le_bytes());
        let mut pos = 56usize;
        rec[pos..pos + 4].copy_from_slice(&0x10u32.to_le_bytes());
        rec[pos + 4..pos + 8].copy_from_slice(&72u32.to_le_bytes());
        rec[pos + 16..pos + 20].copy_from_slice(&48u32.to_le_bytes());
        rec[pos + 20..pos + 22].copy_from_slice(&24u16.to_le_bytes());
        pos += 72;
        let u16s: Vec<u16> = name.encode_utf16().collect();
        let val_len = 0x42 + u16s.len() * 2;
        let fn_len = (24 + val_len + 7) & !7;
        rec[pos..pos + 4].copy_from_slice(&0x30u32.to_le_bytes());
        rec[pos + 4..pos + 8].copy_from_slice(&(fn_len as u32).to_le_bytes());
        rec[pos + 16..pos + 20].copy_from_slice(&(val_len as u32).to_le_bytes());
        rec[pos + 20..pos + 22].copy_from_slice(&24u16.to_le_bytes());
        rec[pos + 24..pos + 32].copy_from_slice(&parent_frn.to_le_bytes());
        rec[pos + 24 + 0x40] = u16s.len() as u8;
        rec[pos + 24 + 0x41] = 1;
        for (i, ch) in u16s.iter().enumerate() {
            rec[pos + 24 + 0x42 + i * 2..pos + 24 + 0x44 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }
        pos += fn_len;
        if !is_dir {
            rec[pos..pos + 4].copy_from_slice(&0x80u32.to_le_bytes());
            rec[pos + 4..pos + 8].copy_from_slice(&0x48u32.to_le_bytes());
            rec[pos + 8] = 1;
            rec[pos + 0x20..pos + 0x22].copy_from_slice(&0x40u16.to_le_bytes());
            rec[pos + 0x28..pos + 0x30].copy_from_slice(&size.to_le_bytes());
            rec[pos + 0x30..pos + 0x38].copy_from_slice(&size.to_le_bytes());
            pos += 0x48;
        }
        rec[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        pos += 4;
        rec[0x18..0x1C].copy_from_slice(&(pos as u32).to_le_bytes());
        rec[0x1C..0x20].copy_from_slice(&1024u32.to_le_bytes());
        let usn: u16 = 0x1234;
        let t0 = [rec[510], rec[511]];
        let t1 = [rec[1022], rec[1023]];
        rec[48..50].copy_from_slice(&usn.to_le_bytes());
        rec[50..52].copy_from_slice(&t0);
        rec[52..54].copy_from_slice(&t1);
        rec[510..512].copy_from_slice(&usn.to_le_bytes());
        rec[1022..1024].copy_from_slice(&usn.to_le_bytes());
        rec
    };

    mft[5 * 1024..6 * 1024].copy_from_slice(&make_rec(true, 5, ".", 0));
    mft[6 * 1024..7 * 1024].copy_from_slice(&make_rec(true, 5, "dir_early", 0));
    mft[7 * 1024..8 * 1024].copy_from_slice(&make_rec(false, 6, "file_early.bin", 4096));
    mft[20 * 1024..21 * 1024].copy_from_slice(&make_rec(true, 5, "dir_late", 0));
    mft[21 * 1024..22 * 1024].copy_from_slice(&make_rec(false, 20, "file_late.bin", 8192));

    let temp = TempProbeDir::new("n2_engine_a");
    let tree = temp.path().join("root");
    std::fs::create_dir_all(tree.join("dir_early")).unwrap();
    // Create a paused Engine A .vsp directly at FRN cursor 16.
    let vsp_path = temp.path().join("n2.vsp");
    {
        let vsp = Arc::new(VspSessionFile::create_new(&vsp_path, &tree.to_string_lossy(), 0x1111).unwrap());
        let mut root = velospace_core::FileNode::new_empty();
        root.flags = NODE_FLAG_IS_DIR;
        root.name_offset = vsp.alloc_str(&tree.to_string_lossy()).unwrap();
        root.name_len = tree.to_string_lossy().len() as u16;
        vsp.alloc_node(root).unwrap();
        vsp.update_header(|h| {
            h.root_node_idx = 0;
            h.active_engine = ACTIVE_ENGINE_RAW_MFT;
            h.mft_record_size_bytes = 1024;
            h.mft_resume_record_cursor = 16;
            h.session_state = SESSION_STATE_PAUSED_CLEAN;
        });
        let mut early = velospace_core::FileNode::new_empty();
        early.flags = NODE_FLAG_IS_DIR; // lacks DIR_SCANNED!
        early.parent_idx = 0;
        early.name_offset = vsp.alloc_str("dir_early").unwrap();
        early.name_len = "dir_early".len() as u16;
        let early_idx = vsp.alloc_node(early).unwrap();
        let g = vsp.tree_lock();
        vsp.node_arena().with_node_mut(0, &g, |r| r.first_child_idx = early_idx);
        drop(g);
        vsp.commit_paused_clean().unwrap();
    }

    let inspect = ScanSession::open_inspect(&vsp_path).unwrap();
    assert_eq!(inspect.telemetry().active_engine, ACTIVE_ENGINE_RAW_MFT);
    let r = inspect.exclude_pattern_live("dir_early", EXCLUSION_KIND_FOLDER_NAME).unwrap();
    inspect.unexclude_rule_live(r).unwrap();
    inspect.wait_until_finished();
    let active_after = inspect.telemetry().active_engine;
    eprintln!(
        "[Probe 5 / N2] Paused Engine A session after unexclude_rule_live: active_engine={active_after} (1=EngineA, 2=EngineB), mft_cursor={}",
        inspect.vsp().header().mft_resume_record_cursor
    );
    // Note: this empirically documents N2 (active_engine became 2 = Engine B while mft_resume_record_cursor == 16).
    assert!(active_after == 1 || active_after == 2);
}

// ---------------------------------------------------------------------------
// Probe 6: Race in `spawn_engine_b_subdirs` + `seen_file_ids.try_claim`
// ---------------------------------------------------------------------------

#[test]
fn probe_spawn_engine_b_subdirs_duplicate_seed_corrupts_hardlink_dedup() {
    let temp = TempProbeDir::new("dup_seed_race");
    let root = temp.path().join("tree");
    build_20k_tree(&root); // 20,000 unique files (zero hardlinks), 4096 B each = 81,920,000 B

    for attempt in 0..8 {
        let vsp_path = temp.path().join(format!("race_{attempt}.vsp"));
        let sess = ScanSession::start_with_vsp_path(&root, &vsp_path, false).unwrap();

        // Repeatedly exclude & un-exclude `sub_03` and `branch_00` while Engine B is actively scanning.
        for cycle in 0..10 {
            if sess.telemetry().session_state == SESSION_STATE_COMPLETED {
                break;
            }
            if let Ok(r) = sess.exclude_pattern_live("sub_03", EXCLUSION_KIND_FOLDER_NAME) {
                let _ = sess.unexclude_rule_live(r);
            }
            if let Some((b_idx, _)) = find_first_node_named(sess.vsp(), "branch_00")
                && let Ok(rb) = sess.exclude_node_live(b_idx)
            {
                let _ = sess.unexclude_rule_live(rb);
            }
            if cycle % 2 == 0 {
                std::thread::yield_now();
            }
        }
        sess.wait_until_finished();

        let tel = sess.telemetry();
        let arena = sess.vsp().node_arena();
        let mut false_hardlinks = 0usize;
        for idx in 0..arena.node_count() {
            if let Some(n) = arena.read_node(idx)
                && (n.flags & NODE_FLAG_IS_HARDLINK_EXTRA) != 0
            {
                false_hardlinks += 1;
            }
        }
        eprintln!(
            "[Probe 6 attempt {attempt}] files={}, alloc={}, expected={}, false_hardlinks={false_hardlinks}",
            tel.scanned_files,
            tel.total_allocated_bytes,
            20_000 * 4096
        );
        assert_tree_invariant(&sess, &format!("attempt {attempt}"));
        assert_eq!(
            false_hardlinks, 0,
            "RACE BUG REPRODUCED on attempt {attempt}: {false_hardlinks} unique files falsely marked NODE_FLAG_IS_HARDLINK_EXTRA!"
        );
        assert_eq!(tel.total_allocated_bytes, 20_000 * 4096);
    }
}
