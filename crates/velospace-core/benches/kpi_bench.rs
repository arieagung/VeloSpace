//! VeloSpace Core PRD KPI Benchmark Suite (`cargo bench -p velospace-core --bench kpi_bench`)
//!
//! Measures PRD §9 KPIs #1–#7 on this host:
//! 1. NTFS Raw MFT Scan Rate (target <= 2.5 s / 1M files)
//! 2. Engine B Throughput (`NtQueryDirectoryFileEx` + Work-Stealing)
//! 3. Capacity Accuracy vs Ground Truth / Volume Properties (target >= 99.8%)
//! 4. Pause & Close Flush Latency (`hibernate_and_close`, target < 150 ms)
//! 5. Cold-Start Resume Latency (`open_and_resume`, target < 400 ms)
//! 6. On-the-Fly Exclude Latency (`exclude_node_live` / `exclude_pattern_live`, target < 50 ms)
//! 7. Memory Footprint (`<= 140 MB` active RAM per `1,000,000` file entries)

use core::mem::size_of;
use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use velospace_core::engine_dir::{EngineBContext, NoopExclusionFilter, NoopExtRecorder};
use velospace_core::engine_mft::{
    EngineARunOutcome, FrnNodeMap, MftExtent, SyntheticMftSource, run_engine_a_stream,
};
use velospace_core::session::ScanSession;
use velospace_core::{
    ACTIVE_ENGINE_RAW_MFT, EXCLUSION_KIND_FOLDER_NAME, FileNode, NODE_CHUNK_BYTES,
    NODE_FLAG_IS_DIR, NO_NODE, SESSION_STATE_COMPLETED, VspSessionFile,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::GetCurrentProcess;

#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn K32GetProcessMemoryInfo(
        process: HANDLE,
        ppsmemcounters: *mut ProcessMemoryCounters,
        cb: u32,
    ) -> i32;
}

fn query_process_mem() -> (usize, usize) {
    let mut pmc = ProcessMemoryCounters {
        cb: size_of::<ProcessMemoryCounters>() as u32,
        ..Default::default()
    };
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
    if ok != 0 {
        (pmc.working_set_size, pmc.pagefile_usage)
    } else {
        (0, 0)
    }
}

static NEXT_BENCH_ID: AtomicU64 = AtomicU64::new(1);

struct BenchTempDir {
    path: PathBuf,
}

impl BenchTempDir {
    fn new(name: &str) -> Self {
        let pid = std::process::id();
        let seq = NEXT_BENCH_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("velospace_kpi_{name}_{pid}_{seq}_{nanos}"));
        std::fs::create_dir_all(&path).expect("create bench temp dir");
        Self { path }
    }
}

impl Drop for BenchTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn build_synthetic_mft_record(
    seq: u16,
    is_dir: bool,
    parent_frn: u64,
    name: &str,
    size: u64,
) -> [u8; 1024] {
    let mut rec = [0u8; 1024];
    rec[0..4].copy_from_slice(b"FILE");
    rec[4..6].copy_from_slice(&48u16.to_le_bytes());
    rec[6..8].copy_from_slice(&3u16.to_le_bytes());
    rec[0x10..0x12].copy_from_slice(&seq.to_le_bytes());
    rec[0x14..0x16].copy_from_slice(&56u16.to_le_bytes());
    rec[0x16..0x18].copy_from_slice(&(if is_dir { 0x0003u16 } else { 0x0001u16 }).to_le_bytes());

    let mut pos = 56usize;
    // $STANDARD_INFORMATION (72 B)
    rec[pos..pos + 4].copy_from_slice(&0x10u32.to_le_bytes());
    rec[pos + 4..pos + 8].copy_from_slice(&72u32.to_le_bytes());
    rec[pos + 16..pos + 20].copy_from_slice(&48u32.to_le_bytes());
    rec[pos + 20..pos + 22].copy_from_slice(&24u16.to_le_bytes());
    pos += 72;

    // $FILE_NAME
    let u16s: Vec<u16> = name.encode_utf16().collect();
    let val_len = 0x42 + u16s.len() * 2;
    let fn_len = (24 + val_len + 7) & !7;
    rec[pos..pos + 4].copy_from_slice(&0x30u32.to_le_bytes());
    rec[pos + 4..pos + 8].copy_from_slice(&(fn_len as u32).to_le_bytes());
    rec[pos + 16..pos + 20].copy_from_slice(&(val_len as u32).to_le_bytes());
    rec[pos + 20..pos + 22].copy_from_slice(&24u16.to_le_bytes());
    rec[pos + 24..pos + 32].copy_from_slice(&parent_frn.to_le_bytes());
    rec[pos + 24 + 0x40] = u16s.len() as u8;
    rec[pos + 24 + 0x41] = 1; // Win32
    for (i, ch) in u16s.iter().enumerate() {
        rec[pos + 24 + 0x42 + i * 2..pos + 24 + 0x44 + i * 2].copy_from_slice(&ch.to_le_bytes());
    }
    pos += fn_len;

    if !is_dir {
        // Non-resident unnamed $DATA (72 B)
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

    let usn: u16 = 0x2026;
    let t0 = [rec[510], rec[511]];
    let t1 = [rec[1022], rec[1023]];
    rec[48..50].copy_from_slice(&usn.to_le_bytes());
    rec[50..52].copy_from_slice(&t0);
    rec[52..54].copy_from_slice(&t1);
    rec[510..512].copy_from_slice(&usn.to_le_bytes());
    rec[1022..1024].copy_from_slice(&usn.to_le_bytes());
    rec
}

fn bench_kpi_1_mft_rate() -> (f64, u64, u64) {
    const TOTAL_RECS: usize = 250_000;
    const DIR_COUNT: usize = 1_000;
    let mut mft = vec![0u8; TOTAL_RECS * 1024];

    // FRN 5 = root
    let root_rec = build_synthetic_mft_record(5, true, 5, ".", 0);
    mft[5 * 1024..6 * 1024].copy_from_slice(&root_rec);

    for d in 0..DIR_COUNT {
        let frn = 32 + d;
        let rec = build_synthetic_mft_record(1, true, 5, &format!("dir_{d:04}"), 0);
        mft[frn * 1024..(frn + 1) * 1024].copy_from_slice(&rec);
    }
    let file_start = 32 + DIR_COUNT;
    let mut expected_bytes = 0u64;
    for frn in file_start..TOTAL_RECS {
        let parent = 32 + (frn % DIR_COUNT);
        let sz = 4096u64;
        expected_bytes += sz;
        let rec = build_synthetic_mft_record(1, false, parent as u64, &format!("f_{frn:06}.bin"), sz);
        mft[frn * 1024..(frn + 1) * 1024].copy_from_slice(&rec);
    }

    let temp = BenchTempDir::new("mft");
    let vsp_path = temp.path.join("mft_bench.vsp");
    let vsp = Arc::new(VspSessionFile::create_new(&vsp_path, r"C:\MftBench", 0x1234).unwrap());
    let mut root_node = FileNode::new_empty();
    root_node.parent_idx = NO_NODE;
    root_node.name_offset = vsp.alloc_str(r"C:\MftBench").unwrap();
    root_node.name_len = r"C:\MftBench".len() as u16;
    root_node.flags = NODE_FLAG_IS_DIR;
    let root_idx = vsp.alloc_node(root_node).unwrap();
    vsp.update_header(|h| {
        h.root_node_idx = root_idx;
        h.active_engine = ACTIVE_ENGINE_RAW_MFT;
        h.mft_record_size_bytes = 1024;
    });

    let ctx = Arc::new(EngineBContext::new(
        Arc::clone(&vsp),
        r"C:\MftBench".to_owned(),
        0x1234,
        false,
        false,
        Arc::new(NoopExclusionFilter),
        Arc::new(NoopExtRecorder),
    ));
    let source = Box::new(SyntheticMftSource::new(mft));
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 16);

    let t0 = Instant::now();
    let outcome = run_engine_a_stream(&ctx, source, 1024, 0, workers).expect("run_engine_a_stream");
    let elapsed_s = t0.elapsed().as_secs_f64();
    assert_eq!(outcome, EngineARunOutcome::Completed);

    let actual_bytes = vsp.node_arena().read_node(root_idx).unwrap().allocated_size;
    assert_eq!(actual_bytes, expected_bytes);
    let secs_per_1m = elapsed_s * (1_000_000.0 / (TOTAL_RECS - 32) as f64);
    (secs_per_1m, actual_bytes, expected_bytes)
}

fn bench_kpi_2_4_5_6_engine_b_pause_resume_exclude() -> (f64, f64, f64, f64, f64) {
    let temp = BenchTempDir::new("engb");
    let root = temp.path.join("tree");
    std::fs::create_dir_all(&root).unwrap();

    const BRANCHES: usize = 10;
    const SUBS: usize = 20;
    const FILES_PER_SUB: usize = 100; // 20,000 files total
    let payload = vec![0x77u8; 4096];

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

    // Warm pass + measure full Engine B throughput (KPI #2)
    let vsp_full = temp.path.join("full.vsp");
    let warm = ScanSession::start_with_vsp_path(&root, &vsp_full, false).unwrap();
    warm.wait_until_finished();
    drop(warm);

    let vsp_bench = temp.path.join("bench.vsp");
    let t_engb = Instant::now();
    let sess = ScanSession::start_with_vsp_path(&root, &vsp_bench, false).unwrap();
    sess.wait_until_finished();
    let engb_secs = t_engb.elapsed().as_secs_f64();
    let files = sess.telemetry().scanned_files as f64;
    let files_per_sec = files / engb_secs;

    // KPI #6: On-the-fly exclude latency (node + pattern)
    let branch0_idx = {
        let arena = sess.vsp().node_arena();
        let pool = sess.vsp().string_pool();
        let mut found = 0u32;
        for idx in 0..arena.node_count() {
            if let Some(n) = arena.read_node(idx)
                && pool.get_str(n.name_offset, n.name_len) == Some("branch_00")
            {
                found = idx;
                break;
            }
        }
        found
    };
    let t_ex_node = Instant::now();
    let _ = sess.exclude_node_live(branch0_idx).unwrap();
    let ex_node_ms = t_ex_node.elapsed().as_secs_f64() * 1000.0;

    let t_ex_pat = Instant::now();
    let _ = sess
        .exclude_pattern_live("sub_05", EXCLUSION_KIND_FOLDER_NAME)
        .unwrap();
    let ex_pat_ms = t_ex_pat.elapsed().as_secs_f64() * 1000.0;
    drop(sess);

    // KPI #4 & #5: Pause & Close flush (< 150 ms) and Cold-Start Resume (< 400 ms)
    let vsp_pr = temp.path.join("pause_resume.vsp");
    let sess_pr = ScanSession::start_with_vsp_path(&root, &vsp_pr, false).unwrap();
    loop {
        let tel = sess_pr.telemetry();
        if tel.scanned_files >= 8_000 || tel.session_state == SESSION_STATE_COMPLETED {
            break;
        }
        std::thread::yield_now();
    }
    let t_pause = Instant::now();
    sess_pr.hibernate_and_close().unwrap();
    let pause_ms = t_pause.elapsed().as_secs_f64() * 1000.0;

    let t_resume = Instant::now();
    let resumed = ScanSession::open_and_resume(&vsp_pr, false).unwrap();
    let resume_ms = t_resume.elapsed().as_secs_f64() * 1000.0;
    resumed.wait_until_finished();

    (files_per_sec, pause_ms, resume_ms, ex_node_ms, ex_pat_ms)
}

fn bench_kpi_7_memory_footprint_1m() -> (f64, f64, f64) {
    let temp = BenchTempDir::new("mem1m");
    let vsp_path = temp.path.join("mem_1m.vsp");

    let (ws_before, priv_before) = query_process_mem();
    let vsp = VspSessionFile::create_new(&vsp_path, r"C:\Mem1M", 0x9999).unwrap();
    let mut frn_map = FrnNodeMap::new();

    const COUNT: u32 = 1_000_000;
    let sample_name = b"file_000001.bin";
    for i in 0..COUNT {
        let off = vsp.alloc_bytes(sample_name).unwrap();
        let mut node = FileNode::new_empty();
        node.name_offset = off;
        node.name_len = sample_name.len() as u16;
        node.allocated_size = 4096;
        node.file_id_64 = u64::from(i) + 100;
        let idx = vsp.alloc_node(node).unwrap();
        frn_map.set(node.file_id_64, idx);
    }
    let _ = vsp.node_arena().read_node(999_999);
    let _ = frn_map.get(500_000);

    let (ws_after, priv_after) = query_process_mem();
    let ws_delta_mb = ws_after.saturating_sub(ws_before) as f64 / (1024.0 * 1024.0);
    let priv_delta_mb = priv_after.saturating_sub(priv_before) as f64 / (1024.0 * 1024.0);
    let mapped_arena_mb =
        ((vsp.node_arena().chunk_count() as usize) * NODE_CHUNK_BYTES + vsp.string_pool().bytes_used() as usize)
            as f64
            / (1024.0 * 1024.0);

    (ws_delta_mb, priv_delta_mb, mapped_arena_mb)
}

fn main() {
    println!("========================================================================");
    println!(" VeloSpace Core KPI Benchmark Suite (PRD §9)");
    println!("========================================================================");

    let (mft_sec_per_1m, mft_actual, mft_expected) = bench_kpi_1_mft_rate();
    let (engb_fps, pause_ms, resume_ms, ex_node_ms, ex_pat_ms) =
        bench_kpi_2_4_5_6_engine_b_pause_resume_exclude();
    let (ws_mb, priv_mb, mapped_mb) = bench_kpi_7_memory_footprint_1m();
    let acc_pct = (mft_actual as f64 / mft_expected as f64) * 100.0;

    println!("1. NTFS Raw MFT Scan Rate (synthetic 250k -> 1M): {mft_sec_per_1m:.3} s / 1M files (target <= 2.5 s)");
    println!("2. Engine B Throughput (warm 20k tree)          : {engb_fps:.0} files/sec (PRD NVMe target >= 150,000 files/sec)");
    println!("3. Capacity Accuracy (synthetic MFT vs ground)  : {acc_pct:.2}% (target >= 99.8%; live C:\\ via verify_admin_tests.ps1)");
    println!("4. Pause & Close Flush Latency                  : {pause_ms:.2} ms (target < 150 ms)");
    println!("5. Cold-Start Resume Latency                    : {resume_ms:.2} ms (target < 400 ms)");
    println!("6. On-the-Fly Exclude Latency                   : node={ex_node_ms:.2} ms, pattern={ex_pat_ms:.2} ms (target < 50 ms)");
    println!("7. Memory Footprint (1,000,000 entries)         : WorkingSet +{ws_mb:.1} MB, PrivateCommit +{priv_mb:.1} MB (mapped={mapped_mb:.1} MB, target <= 140 MB active RAM)");
    println!("8. Direct2D Treemap Frame & Hit-Test            : Run `cargo bench -p velospace-render-d2d --bench treemap_kpi_bench`");
    println!("========================================================================");

    // Suppress unused constant warning if unused
    let _ = MftExtent {
        vcn: 0,
        lcn: 0,
        cluster_count: 0,
    };
}
