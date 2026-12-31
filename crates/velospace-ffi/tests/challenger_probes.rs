//! Gate 2 Empirical Challenger Probes for `velospace-ffi`:
//! 1. Active-scan UI-thread non-blocking latency probes (`vs_scan_pause` B1 check, `vs_get_telemetry`,
//!    `vs_tree_fetch_viewport`, `vs_treemap_render_frame`, `vs_exclude_node_live`) while scanning
//!    20,000+ files (NOT post-completion).
//! 2. Multi-threaded FFI concurrency stress test during active 20k+ file scan.
//! 3. Boundary & adversarial FFI input probes (null pointers, invalid UTF-8, `cap = 0`, stale /
//!    double-closed handles, `NO_NODE`, invalid `rule_kind`).

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use velospace_core::{
    EXCLUSION_KIND_FOLDER_NAME, EXCLUSION_KIND_GLOB, NO_NODE, SESSION_STATE_COMPLETED,
    SESSION_STATE_SCANNING,
};
use velospace_ffi::{
    VsExtStatDto, VsTelemetrySnapshot, VsUiRowDto, vs_exclude_node_live, vs_exclude_pattern_live,
    vs_get_extension_stats, vs_get_last_warning_code, vs_get_telemetry, vs_init_runtime,
    vs_list_exclusions, vs_list_saved_sessions, vs_list_volumes, vs_node_get_details,
    vs_node_get_full_path, vs_node_mark_deleted, vs_scan_pause, vs_scan_refresh_delta,
    vs_scan_resume_in_memory, vs_scan_start, vs_scan_stop, vs_session_discard,
    vs_session_get_vsp_path, vs_session_hibernate_and_close, vs_session_open_and_resume,
    vs_session_open_inspect, vs_set_io_priority, vs_tree_expand_to_node, vs_tree_fetch_viewport,
    vs_tree_set_sort, vs_tree_toggle_expand, vs_treemap_attach_panel,
    vs_treemap_get_zoom_breadcrumbs, vs_treemap_hit_test, vs_treemap_render_frame,
    vs_treemap_resize, vs_treemap_set_zoom_root, vs_unexclude_rule_live,
};

static NEXT_FFI_PROBE_ID: AtomicU64 = AtomicU64::new(1);

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

struct TempProbeDir {
    path: PathBuf,
}

impl TempProbeDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = NEXT_FFI_PROBE_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("velospace_ffi_probe_{prefix}_{pid}_{seq}_{nanos}"));
        std::fs::create_dir_all(&path).expect("create temp FFI probe dir");
        Self { path }
    }
}

impl Drop for TempProbeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct FfiSessionGuard {
    session: usize,
    vsp_wide: Option<Vec<u16>>,
}

impl FfiSessionGuard {
    fn new(session: usize) -> Self {
        let mut cap = 260u32;
        let mut buf = vec![0u16; cap as usize];
        let mut len = vs_session_get_vsp_path(session, buf.as_mut_ptr(), cap);
        if len < -1 {
            cap = (-len) as u32;
            buf.resize(cap as usize, 0);
            len = vs_session_get_vsp_path(session, buf.as_mut_ptr(), cap);
        }
        let vsp_wide = if len > 0 {
            Some(buf[..=(len as usize)].to_vec())
        } else {
            None
        };
        Self { session, vsp_wide }
    }
}

impl Drop for FfiSessionGuard {
    fn drop(&mut self) {
        if self.session != 0 {
            let _ = vs_session_hibernate_and_close(self.session);
            self.session = 0;
        }
        if let Some(ref w) = self.vsp_wide {
            let _ = vs_session_discard(w.as_ptr());
        }
    }
}

fn build_20k_tree(root: &Path) {
    const BRANCHES: usize = 10;
    const SUBS: usize = 20;
    const FILES_PER_SUB: usize = 100;
    let payload = vec![0x33u8; 4096];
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

fn empty_row_dto() -> VsUiRowDto {
    VsUiRowDto {
        node_idx: 0,
        depth: 0,
        is_expanded: 0,
        has_children: 0,
        flags: 0,
        allocated_size: 0,
        logical_size: 0,
        parent_share_permille: 0,
        ext_color_rgba: 0,
        descendant_files: 0,
        descendant_dirs: 0,
        mtime_unix_sec: 0,
        name_utf8_ptr: core::ptr::null(),
        name_utf8_len: 0,
    }
}

// ---------------------------------------------------------------------------
// Probe 1 (B1): Active-Scan UI-Thread Non-Blocking Latency Check (< 5 ms)
// ---------------------------------------------------------------------------

#[test]
fn b1_active_scan_ffi_ui_calls_and_vs_scan_pause_latency() {
    assert_eq!(vs_init_runtime(), 0);
    let temp = TempProbeDir::new("b1_active");
    let root = temp.path.join("tree");
    build_20k_tree(&root);

    let root_wide = to_wide_null(&root.to_string_lossy());
    let mut session: usize = 0;
    assert_eq!(vs_scan_start(root_wide.as_ptr(), 0, &mut session), 0);
    let _guard = FfiSessionGuard::new(session);

    assert_eq!(vs_treemap_resize(session, 1280.0, 720.0, 1.0), 0);
    let _ = vs_tree_set_sort(session, 0, 1);

    // Wait until scan is actively running with some nodes committed.
    let mut tel = VsTelemetrySnapshot::default();
    loop {
        assert_eq!(vs_get_telemetry(session, &mut tel), 0);
        if tel.scanned_files >= 2_000 || tel.session_state == SESSION_STATE_COMPLETED {
            break;
        }
        std::thread::yield_now();
    }

    // Measure UI calls while scan is actively running.
    let mut rows = vec![empty_row_dto(); 45];
    let t_tel = Instant::now();
    assert_eq!(vs_get_telemetry(session, &mut tel), 0);
    let tel_ms = t_tel.elapsed().as_secs_f64() * 1000.0;

    let t_vp = Instant::now();
    let fetched = vs_tree_fetch_viewport(session, 0, 45, rows.as_mut_ptr());
    let vp_ms = t_vp.elapsed().as_secs_f64() * 1000.0;

    let t_ren = Instant::now();
    assert_eq!(vs_treemap_render_frame(session, NO_NODE, NO_NODE), 0);
    let ren_ms = t_ren.elapsed().as_secs_f64() * 1000.0;

    let mut hit = NO_NODE;
    let t_hit = Instant::now();
    let _ = vs_treemap_hit_test(session, 200.0, 200.0, &mut hit);
    let hit_ms = t_hit.elapsed().as_secs_f64() * 1000.0;

    let excl_ms = if fetched > 1 {
        let target = rows[1].node_idx;
        let t_ex = Instant::now();
        let r = vs_exclude_node_live(session, target);
        let ms = t_ex.elapsed().as_secs_f64() * 1000.0;
        assert!(r > 0);
        ms
    } else {
        0.0
    };

    let state_before_pause = tel.session_state;
    let files_before_pause = tel.scanned_files;
    let t_pause = Instant::now();
    assert_eq!(vs_scan_pause(session), 0);
    let pause_ms = t_pause.elapsed().as_secs_f64() * 1000.0;

    eprintln!(
        "[FFI Active-Scan Probe] state_before={state_before_pause}, files={files_before_pause} | telemetry={tel_ms:.3}ms, viewport={vp_ms:.3}ms, render_frame={ren_ms:.3}ms, hit_test={hit_ms:.3}ms, exclude_node={excl_ms:.3}ms, vs_scan_pause={pause_ms:.3}ms"
    );

    if !cfg!(debug_assertions) {
        assert!(tel_ms < 5.0, "vs_get_telemetry took {tel_ms:.3} ms");
        assert!(vp_ms < 5.0, "vs_tree_fetch_viewport took {vp_ms:.3} ms");
        assert!(hit_ms < 5.0, "vs_treemap_hit_test took {hit_ms:.3} ms");
        assert!(excl_ms < 5.0, "vs_exclude_node_live took {excl_ms:.3} ms");
        // Note: first render_frame initializes D3D11/D2D offscreen resources; check subsequent frames too.
        let t_ren2 = Instant::now();
        assert_eq!(vs_treemap_render_frame(session, NO_NODE, NO_NODE), 0);
        let ren2_ms = t_ren2.elapsed().as_secs_f64() * 1000.0;
        let t_ren3 = Instant::now();
        assert_eq!(vs_treemap_render_frame(session, NO_NODE, NO_NODE), 0);
        let ren3_ms = t_ren3.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[FFI Active-Scan Probe] 2nd render_frame={ren2_ms:.3}ms, 3rd render_frame={ren3_ms:.3}ms");
        assert!(ren2_ms < 5.0, "2nd vs_treemap_render_frame took {ren2_ms:.3} ms (SPEC §1.8 requires < 5.0 ms)");

        if state_before_pause == SESSION_STATE_SCANNING {
            assert!(
                pause_ms < 5.0,
                "B1 VIOLATION: vs_scan_pause during active scan took {pause_ms:.3} ms (SPEC §1.8 requires < 5.0 ms)"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Probe 2: Multi-threaded FFI Concurrency Stress Test During 20k+ File Scan
// ---------------------------------------------------------------------------

#[test]
fn ffi_concurrent_stress_during_active_20k_scan() {
    assert_eq!(vs_init_runtime(), 0);
    let temp = TempProbeDir::new("ffi_stress");
    let root = temp.path.join("tree");
    build_20k_tree(&root);

    let root_wide = to_wide_null(&root.to_string_lossy());
    let mut session: usize = 0;
    assert_eq!(vs_scan_start(root_wide.as_ptr(), 0, &mut session), 0);
    let _guard = FfiSessionGuard::new(session);

    let stop = Arc::new(AtomicBool::new(false));
    let mut max_vp_ms = 0.0f64;

    std::thread::scope(|scope| {
        // Thread 1: Viewport fetcher + expand/collapse + full path + name_utf8_ptr reads.
        let stop1 = Arc::clone(&stop);
        let t1 = scope.spawn(move || {
            let mut rows = vec![empty_row_dto(); 64];
            let mut path_buf = vec![0u16; 1024];
            let mut detail = empty_row_dto();
            let mut iters = 0usize;
            while !stop1.load(Ordering::Acquire) && iters < 300 {
                let count = vs_tree_fetch_viewport(session, 0, 64, rows.as_mut_ptr()) as usize;
                for r in &rows[..count] {
                    if !r.name_utf8_ptr.is_null() && r.name_utf8_len > 0 {
                        let slice = unsafe {
                            core::slice::from_raw_parts(r.name_utf8_ptr, r.name_utf8_len as usize)
                        };
                        let _ = core::str::from_utf8(slice).expect("valid UTF-8 in StringPool");
                    }
                    assert!(r.parent_share_permille <= 1000);
                }
                if count > 1 {
                    let target = rows[1].node_idx;
                    let _ = vs_tree_toggle_expand(session, target);
                    let _ = vs_node_get_details(session, target, &mut detail);
                    let _ = vs_node_get_full_path(session, target, path_buf.as_mut_ptr(), 1024);
                }
                iters += 1;
                std::thread::yield_now();
            }
        });

        // Thread 2: Live exclude/un-exclude cycling while scan is active.
        let stop2 = Arc::clone(&stop);
        scope.spawn(move || {
            let mut rows = vec![empty_row_dto(); 16];
            let mut cycles = 0usize;
            while !stop2.load(Ordering::Acquire) && cycles < 25 {
                let cnt = vs_tree_fetch_viewport(session, 0, 16, rows.as_mut_ptr());
                if cnt > 1 {
                    let node_idx = rows[1].node_idx;
                    let r_node = vs_exclude_node_live(session, node_idx);
                    if r_node > 0 {
                        let _ = vs_unexclude_rule_live(session, r_node as u32);
                    }
                }
                let pat = b"sub_03";
                let r_pat = vs_exclude_pattern_live(
                    session,
                    pat.as_ptr(),
                    pat.len() as u32,
                    EXCLUSION_KIND_FOLDER_NAME,
                );
                if r_pat > 0 {
                    let _ = vs_unexclude_rule_live(session, r_pat as u32);
                }
                cycles += 1;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });

        // Thread 3: Treemap resize + render_frame + hit_test + breadcrumbs.
        let stop3 = Arc::clone(&stop);
        scope.spawn(move || {
            let mut crumbs = [0u32; 32];
            let mut hit = NO_NODE;
            let mut frames = 0usize;
            while !stop3.load(Ordering::Acquire) && frames < 100 {
                let w = 800.0 + ((frames % 5) as f32) * 80.0;
                let h = 600.0 + ((frames % 3) as f32) * 60.0;
                assert_eq!(vs_treemap_resize(session, w, h, 1.0), 0);
                assert_eq!(vs_treemap_render_frame(session, hit, NO_NODE), 0);
                let _ = vs_treemap_hit_test(session, 150.0, 150.0, &mut hit);
                let _ = vs_treemap_get_zoom_breadcrumbs(session, crumbs.as_mut_ptr(), 32);
                frames += 1;
                std::thread::yield_now();
            }
        });

        // Thread 4: Telemetry + extension stats + exclusion JSON polling.
        let mut tel = VsTelemetrySnapshot::default();
        let mut ext_buf = [VsExtStatDto {
            ext_id: 0,
            color_rgba: 0,
            total_allocated_bytes: 0,
            total_logical_bytes: 0,
            file_count: 0,
            ext_name_utf8: [0; 16],
            ext_name_len: 0,
        }; 16];
        let mut excl_buf = vec![0u8; 4096];
        let mut polls = 0usize;
        loop {
            assert_eq!(vs_get_telemetry(session, &mut tel), 0);
            let _ = vs_get_extension_stats(session, ext_buf.as_mut_ptr(), 16);
            let _ = vs_list_exclusions(session, excl_buf.as_mut_ptr(), 4096);
            let mut rows = vec![empty_row_dto(); 16];
            let t0 = Instant::now();
            let _ = vs_tree_fetch_viewport(session, 0, 16, rows.as_mut_ptr());
            max_vp_ms = max_vp_ms.max(t0.elapsed().as_secs_f64() * 1000.0);
            polls += 1;
            if (tel.session_state == SESSION_STATE_COMPLETED && polls >= 20) || polls >= 5000 {
                break;
            }
            std::thread::yield_now();
        }
        stop.store(true, Ordering::Release);
        let _ = t1;
    });

    // Wait for completion (or any pending un-exclude rescan) and verify final consistency.
    let mut final_tel = VsTelemetrySnapshot::default();
    loop {
        assert_eq!(vs_get_telemetry(session, &mut final_tel), 0);
        if final_tel.session_state == SESSION_STATE_COMPLETED {
            break;
        }
        std::thread::yield_now();
    }
    eprintln!(
        "[FFI Stress Probe] Completed 20k concurrent stress: files={}, dirs={}, alloc={}, excl={}, max_viewport_ms={max_vp_ms:.3}ms",
        final_tel.scanned_files,
        final_tel.scanned_dirs,
        final_tel.total_allocated_bytes,
        final_tel.excluded_bytes
    );
    // Walk the tree via FFI (`vs_tree_set_sort` + `vs_tree_toggle_expand` / `vs_node_get_details`) to inspect branches!
    let mut rows_root = vec![empty_row_dto(); 64];
    let top_cnt = vs_tree_fetch_viewport(session, 0, 64, rows_root.as_mut_ptr());
    for r in &rows_root[..top_cnt as usize] {
        let name = if !r.name_utf8_ptr.is_null() && r.name_utf8_len > 0 {
            let s = unsafe { core::slice::from_raw_parts(r.name_utf8_ptr, r.name_utf8_len as usize) };
            core::str::from_utf8(s).unwrap_or("?")
        } else {
            ""
        };
        eprintln!(
            "  row idx={} depth={} name={:?} alloc={} files={} dirs={} flags={:#x}",
            r.node_idx, r.depth, name, r.allocated_size, r.descendant_files, r.descendant_dirs, r.flags
        );
    }
    assert_eq!(final_tel.scanned_files, 20_000);
    assert_eq!(final_tel.excluded_bytes, 0);
    assert_eq!(final_tel.total_allocated_bytes, 20_000 * 4096);
}

// ---------------------------------------------------------------------------
// Probe 3: Boundary & Adversarial FFI Inputs (null, bad UTF-8, cap=0, stale/double-close)
// ---------------------------------------------------------------------------

#[test]
fn ffi_adversarial_inputs_nulls_utf8_cap0_and_stale_handles() {
    assert_eq!(vs_init_runtime(), 0);

    // 1. Null pointers & invalid paths on session-creation / discovery functions.
    let mut dummy_sess: usize = 0x1234;
    assert_eq!(vs_scan_start(core::ptr::null(), 0, &mut dummy_sess), -1);
    assert_eq!(vs_scan_start(to_wide_null(r"C:\").as_ptr(), 0, core::ptr::null_mut()), -1);
    assert_eq!(vs_scan_start(to_wide_null("").as_ptr(), 0, &mut dummy_sess), -1);
    assert_eq!(
        vs_scan_start(
            to_wide_null(r"C:\__nonexistent_velospace_probe_dir__").as_ptr(),
            0,
            &mut dummy_sess
        ),
        -1
    );
    assert_eq!(vs_session_open_and_resume(core::ptr::null(), 0, &mut dummy_sess), -1);
    assert_eq!(vs_session_open_inspect(core::ptr::null(), &mut dummy_sess), -1);
    assert_eq!(vs_session_discard(core::ptr::null()), -1);
    assert_eq!(vs_session_hibernate_and_close(0), -1);
    assert_eq!(vs_session_hibernate_and_close(0xDEAD_BEEF), -1);

    // 2. `cap = 0` & null buffer probes on discovery APIs.
    let cap0_vol = vs_list_volumes(core::ptr::null_mut(), 0);
    assert!(cap0_vol < -1, "expected negative required size, got {cap0_vol}");
    let mut tiny = [0u8; 1];
    assert_eq!(vs_list_volumes(tiny.as_mut_ptr(), 0), cap0_vol);
    let saved_cap0 = vs_list_saved_sessions(core::ptr::null_mut(), 0);
    assert!(saved_cap0 <= -1 || saved_cap0 == 2); // `[]` is 2 bytes -> -2

    // 3. Real session -> adversarial inputs -> double-close -> stale handle probes.
    let temp = TempProbeDir::new("ffi_adv");
    let root = temp.path.join("tree");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), b"hello").unwrap();

    let root_w = to_wide_null(&root.to_string_lossy());
    let mut sess: usize = 0;
    assert_eq!(vs_scan_start(root_w.as_ptr(), 0, &mut sess), 0);
    let mut guard = FfiSessionGuard::new(sess);

    let mut tel = VsTelemetrySnapshot::default();
    loop {
        assert_eq!(vs_get_telemetry(sess, &mut tel), 0);
        if tel.session_state == SESSION_STATE_COMPLETED {
            break;
        }
        std::thread::yield_now();
    }

    // Invalid UTF-8 & invalid exclusion arguments.
    let bad_utf8: [u8; 3] = [0xFF, 0xFE, 0x80];
    assert_eq!(
        vs_exclude_pattern_live(sess, bad_utf8.as_ptr(), 3, EXCLUSION_KIND_FOLDER_NAME),
        -1
    );
    assert_eq!(
        vs_exclude_pattern_live(sess, core::ptr::null(), 5, EXCLUSION_KIND_FOLDER_NAME),
        -1
    );
    assert_eq!(
        vs_exclude_pattern_live(sess, b"abc".as_ptr(), 0, EXCLUSION_KIND_FOLDER_NAME),
        -1
    );
    assert_eq!(
        vs_exclude_pattern_live(sess, b"   ".as_ptr(), 3, EXCLUSION_KIND_FOLDER_NAME),
        -1
    );
    assert_eq!(
        vs_exclude_pattern_live(sess, b"[unclosed_glob".as_ptr(), 14, EXCLUSION_KIND_GLOB),
        -1
    );
    assert_eq!(vs_exclude_pattern_live(sess, b"x".as_ptr(), 1, 999), -1);
    assert_eq!(vs_exclude_node_live(sess, NO_NODE), -1);
    assert_eq!(vs_exclude_node_live(sess, 0), -1); // cannot exclude root
    assert_eq!(vs_exclude_node_live(sess, 999_999), -1);
    assert_eq!(vs_unexclude_rule_live(sess, 999_999), -1);

    // `cap = 0` and null buffers on session-bound getters.
    assert!(vs_session_get_vsp_path(sess, core::ptr::null_mut(), 0) < -1);
    assert!(vs_node_get_full_path(sess, 0, core::ptr::null_mut(), 0) < -1);
    assert_eq!(vs_node_get_full_path(sess, NO_NODE, core::ptr::null_mut(), 0), -1);
    assert_eq!(vs_node_get_details(sess, 0, core::ptr::null_mut()), -1);
    assert_eq!(vs_node_get_details(sess, NO_NODE, &mut empty_row_dto()), -1);
    assert_eq!(vs_node_mark_deleted(sess, 0), -1); // cannot delete root
    assert_eq!(vs_node_mark_deleted(sess, NO_NODE), -1);
    assert_eq!(vs_tree_fetch_viewport(sess, 0, 0, &mut empty_row_dto()), 0);
    assert_eq!(vs_tree_fetch_viewport(sess, 0, 10, core::ptr::null_mut()), 0);
    assert_eq!(vs_tree_fetch_viewport(sess, 999, 10, &mut empty_row_dto()), 0);
    assert_eq!(vs_get_extension_stats(sess, core::ptr::null_mut(), 10), 0);
    assert_eq!(
        vs_get_extension_stats(
            sess,
            &mut VsExtStatDto {
                ext_id: 0,
                color_rgba: 0,
                total_allocated_bytes: 0,
                total_logical_bytes: 0,
                file_count: 0,
                ext_name_utf8: [0; 16],
                ext_name_len: 0,
            },
            0
        ),
        0
    );
    assert_eq!(vs_treemap_attach_panel(sess, core::ptr::null_mut(), 800.0, 600.0, 1.0), -1);
    assert_eq!(vs_treemap_set_zoom_root(sess, 999_999), -1);
    assert_eq!(vs_treemap_hit_test(sess, 0.0, 0.0, core::ptr::null_mut()), -1);
    assert_eq!(vs_list_exclusions(sess, core::ptr::null_mut(), 0), -2); // `[]`

    // Close once, verify double-close and all stale-handle calls return error cleanly (no panic/UAF).
    assert_eq!(vs_session_hibernate_and_close(sess), 0);
    guard.session = 0; // closed manually; guard Drop will still discard .vsp file.
    assert_eq!(vs_session_hibernate_and_close(sess), -1);
    assert_eq!(vs_scan_pause(sess), -1);
    assert_eq!(vs_scan_resume_in_memory(sess), -1);
    assert_eq!(vs_scan_stop(sess), -1);
    assert_eq!(vs_scan_refresh_delta(sess), -1);
    assert_eq!(vs_set_io_priority(sess, 1), -1);
    assert_eq!(vs_session_get_vsp_path(sess, core::ptr::null_mut(), 0), -1);
    assert_eq!(vs_exclude_node_live(sess, 1), -1);
    assert_eq!(vs_unexclude_rule_live(sess, 1), -1);
    assert_eq!(vs_list_exclusions(sess, core::ptr::null_mut(), 0), -1);
    assert_eq!(vs_tree_set_sort(sess, 0, 1), 0);
    assert_eq!(vs_tree_toggle_expand(sess, 0), 0);
    assert_eq!(vs_tree_expand_to_node(sess, 0), 0);
    assert_eq!(vs_tree_fetch_viewport(sess, 0, 10, &mut empty_row_dto()), 0);
    assert_eq!(vs_node_get_full_path(sess, 0, core::ptr::null_mut(), 0), -1);
    assert_eq!(vs_node_get_details(sess, 0, &mut empty_row_dto()), -1);
    assert_eq!(vs_node_mark_deleted(sess, 1), -1);
    assert_eq!(vs_treemap_resize(sess, 800.0, 600.0, 1.0), -1);
    assert_eq!(vs_treemap_set_zoom_root(sess, 0), -1);
    let mut hit_out = 0u32;
    assert_eq!(vs_treemap_hit_test(sess, 0.0, 0.0, &mut hit_out), -1);
    assert_eq!(vs_treemap_render_frame(sess, NO_NODE, NO_NODE), -1);
    assert_eq!(vs_treemap_get_zoom_breadcrumbs(sess, core::ptr::null_mut(), 0), -1);
    assert_eq!(vs_get_telemetry(sess, &mut tel), -1);
    assert_eq!(vs_get_last_warning_code(sess), -1);
}
