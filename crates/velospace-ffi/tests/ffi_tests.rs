//! Milestone 5 Gate Verification Tests for `velospace-ffi` (C-ABI & `csbindgen` contract):
//! - `#[repr(C)]` DTO layout checks & `NativeMethods.g.cs` generated declaration verification
//! - Full C-ABI session lifecycle (`vs_init_runtime` .. `vs_session_discard`)
//! - Buffer-truncation negative-length retry convention & invalid-handle safety
//! - Non-blocking UI thread call latency checks (`< 5 ms` in release)

use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::{AtomicU64, Ordering};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use velospace_core::{
    EXCLUSION_KIND_FOLDER_NAME, NO_NODE, SESSION_STATE_COMPLETED, SESSION_STATE_PAUSED_CLEAN,
};
use velospace_ffi::{
    VsExtStatDto, VsTelemetrySnapshot, VsUiRowDto, vs_exclude_node_live, vs_exclude_pattern_live,
    vs_get_extension_stats, vs_get_files_by_extension, vs_get_last_warning_code, vs_get_telemetry,
    vs_init_runtime, vs_is_admin_with_backup_priv, vs_list_exclusions, vs_list_saved_sessions,
    vs_list_volumes, vs_node_get_details, vs_node_get_full_path, vs_node_mark_deleted,
    vs_scan_pause, vs_scan_refresh_delta, vs_scan_resume_in_memory, vs_scan_start, vs_scan_stop,
    vs_session_discard, vs_session_get_vsp_path, vs_session_hibernate_and_close,
    vs_session_open_and_resume, vs_session_open_inspect, vs_set_io_priority,
    vs_treemap_get_zoom_breadcrumbs, vs_treemap_hit_test, vs_treemap_render_frame,
    vs_treemap_resize, vs_treemap_set_zoom_root, vs_tree_expand_to_node, vs_tree_fetch_viewport,
    vs_tree_get_flat_row, vs_tree_set_sort, vs_tree_toggle_expand, vs_unexclude_rule_live,
};

static NEXT_FFI_ID: AtomicU64 = AtomicU64::new(1);

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

struct TempFfiDir {
    path: PathBuf,
}

impl TempFfiDir {
    fn new() -> Self {
        let pid = std::process::id();
        let seq = NEXT_FFI_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("velospace_ffi_test_{pid}_{seq}_{nanos}"));
        std::fs::create_dir_all(&path).expect("create temp FFI dir");
        Self { path }
    }
}

impl Drop for TempFfiDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct VspDiscardGuard {
    vsp_wide: Option<Vec<u16>>,
    session_to_close: usize,
}

impl Drop for VspDiscardGuard {
    fn drop(&mut self) {
        if self.session_to_close != 0 {
            let _ = vs_session_hibernate_and_close(self.session_to_close);
        }
        if let Some(ref w) = self.vsp_wide {
            let _ = vs_session_discard(w.as_ptr());
        }
    }
}

#[test]
fn c_abi_dto_layouts_and_csbindgen_bindings_match() {
    assert_eq!(align_of::<VsTelemetrySnapshot>(), 8);
    assert_eq!(size_of::<VsTelemetrySnapshot>(), 72);
    assert_eq!(offset_of!(VsTelemetrySnapshot, ui_tree_generation), 64);

    assert_eq!(align_of::<VsUiRowDto>(), 8);
    assert_eq!(size_of::<VsUiRowDto>(), 72);
    assert_eq!(offset_of!(VsUiRowDto, name_utf8_len), 64);

    assert_eq!(align_of::<VsExtStatDto>(), 8);
    assert_eq!(size_of::<VsExtStatDto>(), 56);
    assert_eq!(offset_of!(VsExtStatDto, ext_name_utf8), 32);
    assert_eq!(offset_of!(VsExtStatDto, ext_name_len), 48);

    // Verify csbindgen generated `gui/VeloSpace.App/Interop/NativeMethods.g.cs` with all exports.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cs_path = manifest_dir
        .join("..")
        .join("..")
        .join("gui")
        .join("VeloSpace.App")
        .join("Interop")
        .join("NativeMethods.g.cs");
    assert!(cs_path.exists(), "missing generated C# interop file at {cs_path:?}");
    let cs = std::fs::read_to_string(&cs_path).expect("read NativeMethods.g.cs");

    for symbol in [
        "vs_init_runtime",
        "vs_is_admin_with_backup_priv",
        "vs_list_saved_sessions",
        "vs_scan_start",
        "vs_scan_pause",
        "vs_scan_resume_in_memory",
        "vs_session_open_and_resume",
        "vs_session_open_inspect",
        "vs_session_hibernate_and_close",
        "vs_session_discard",
        "vs_scan_stop",
        "vs_scan_refresh_delta",
        "vs_set_io_priority",
        "vs_session_get_vsp_path",
        "vs_exclude_node_live",
        "vs_exclude_pattern_live",
        "vs_unexclude_rule_live",
        "vs_list_exclusions",
        "vs_tree_set_sort",
        "vs_tree_toggle_expand",
        "vs_tree_expand_to_node",
        "vs_tree_get_flat_row",
        "vs_tree_fetch_viewport",
        "vs_node_get_full_path",
        "vs_node_get_details",
        "vs_node_mark_deleted",
        "vs_treemap_attach_panel",
        "vs_treemap_resize",
        "vs_treemap_set_zoom_root",
        "vs_treemap_hit_test",
        "vs_treemap_render_frame",
        "vs_treemap_get_zoom_breadcrumbs",
        "vs_get_telemetry",
        "vs_list_volumes",
        "vs_get_extension_stats",
        "vs_get_files_by_extension",
        "vs_get_last_warning_code",
    ] {
        assert!(
            cs.contains(&format!(r#"EntryPoint = "{symbol}""#)),
            "NativeMethods.g.cs missing EntryPoint for {symbol}"
        );
    }
}

#[test]
fn ffi_full_c_abi_roundtrip_truncation_and_non_blocking_smoke() {
    let temp = TempFfiDir::new();
    let dir_a = temp.path.join("src");
    let dir_nm = temp.path.join("node_modules");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_nm).unwrap();
    std::fs::write(dir_a.join("main.rs"), vec![0x61u8; 8192]).unwrap();
    std::fs::write(dir_a.join("lib.rs"), vec![0x62u8; 4096]).unwrap();
    std::fs::write(dir_nm.join("bundle.js"), vec![0x63u8; 16_384]).unwrap();

    // 1. Runtime & invalid-handle safety checks.
    assert_eq!(vs_init_runtime(), 0);
    let admin = vs_is_admin_with_backup_priv();
    assert!(admin == 0 || admin == 1);

    let mut tel = VsTelemetrySnapshot::default();
    assert_eq!(vs_get_telemetry(0, &mut tel), -1);
    assert_eq!(vs_get_telemetry(0xDEAD_BEEF, &mut tel), -1);
    assert_eq!(vs_get_telemetry(1, core::ptr::null_mut()), -1);
    assert_eq!(vs_get_last_warning_code(0), -1);

    // 2. Buffer truncation convention on `vs_list_volumes` (`cap = 1` -> `-(required)`).
    let mut one_byte = [0u8; 1];
    let req_neg = vs_list_volumes(one_byte.as_mut_ptr(), 1);
    assert!(req_neg < -1, "expected negative required size, got {req_neg}");
    let req_len = (-req_neg) as usize;
    let mut vol_buf = vec![0u8; req_len];
    let written = vs_list_volumes(vol_buf.as_mut_ptr(), req_len as u32);
    assert_eq!(written, req_len as i32);
    let vol_json = std::str::from_utf8(&vol_buf).expect("valid UTF-8 volume JSON");
    assert!(vol_json.starts_with('[') && vol_json.ends_with(']'));

    // 3. Start scan via C-ABI and wait for completion.
    let mut guard = VspDiscardGuard {
        vsp_wide: None,
        session_to_close: 0,
    };
    let root_wide = to_wide_null(&temp.path.to_string_lossy());
    let mut session: usize = 0;
    assert_eq!(vs_scan_start(root_wide.as_ptr(), 0, &mut session), 0);
    assert_ne!(session, 0);
    guard.session_to_close = session;

    // Fetch VSP path with truncation retry (`cap = 1`).
    let mut one_u16 = [0u16; 1];
    let vsp_neg = vs_session_get_vsp_path(session, one_u16.as_mut_ptr(), 1);
    assert!(vsp_neg < -1);
    let vsp_cap = (-vsp_neg) as usize;
    let mut vsp_wide = vec![0u16; vsp_cap];
    let vsp_written = vs_session_get_vsp_path(session, vsp_wide.as_mut_ptr(), vsp_cap as u32);
    assert!(vsp_written > 0 && (vsp_written as usize) + 1 == vsp_cap);
    guard.vsp_wide = Some(vsp_wide.clone());

    loop {
        assert_eq!(vs_get_telemetry(session, &mut tel), 0);
        if tel.session_state == SESSION_STATE_COMPLETED {
            break;
        }
        std::thread::yield_now();
    }
    assert_eq!(tel.scanned_files, 3);
    assert_eq!(tel.total_allocated_bytes, 8192 + 4096 + 16_384);
    assert!(vs_get_last_warning_code(session) >= 0);

    // 4. TreeGrid projection, details, full path, extension stats, and exclusions.
    let row_count = vs_tree_set_sort(session, 0, 1);
    assert_eq!(row_count, 3); // root + node_modules + src
    let mut rows = vec![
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
        };
        16
    ];
    let fetched = vs_tree_fetch_viewport(session, 0, 16, rows.as_mut_ptr());
    assert_eq!(fetched, 3);
    let nm_idx = rows[1].node_idx;
    let src_idx = rows[2].node_idx;
    let nm_name = unsafe {
        core::str::from_utf8(core::slice::from_raw_parts(
            rows[1].name_utf8_ptr,
            rows[1].name_utf8_len as usize,
        ))
        .unwrap()
    };
    assert_eq!(nm_name, "node_modules");

    // Full path truncation & read.
    let path_neg = vs_node_get_full_path(session, nm_idx, one_u16.as_mut_ptr(), 1);
    assert!(path_neg < -1);
    let mut path_buf = vec![0u16; (-path_neg) as usize];
    let path_len =
        vs_node_get_full_path(session, nm_idx, path_buf.as_mut_ptr(), path_buf.len() as u32);
    assert!(path_len > 0);
    let full_nm_path = String::from_utf16_lossy(&path_buf[..path_len as usize]);
    assert!(full_nm_path.ends_with("node_modules"));

    let mut details = rows[0];
    assert_eq!(vs_node_get_details(session, src_idx, &mut details), 0);
    assert_eq!(details.allocated_size, 8192 + 4096);

    assert_eq!(vs_tree_toggle_expand(session, src_idx), 5);
    let fetched_expanded = vs_tree_fetch_viewport(session, 0, 16, rows.as_mut_ptr());
    assert_eq!(fetched_expanded, 5);
    let main_rs_idx = rows[3].node_idx;
    assert_eq!(vs_tree_toggle_expand(session, src_idx), 3);
    assert_eq!(vs_tree_expand_to_node(session, main_rs_idx), 5);
    assert!(vs_tree_get_flat_row(session, main_rs_idx) >= 0);

    let mut ext_buf = [VsExtStatDto {
        ext_id: 0,
        color_rgba: 0,
        total_allocated_bytes: 0,
        total_logical_bytes: 0,
        file_count: 0,
        ext_name_utf8: [0; 16],
        ext_name_len: 0,
    }; 8];
    let ext_count = vs_get_extension_stats(session, ext_buf.as_mut_ptr(), 8);
    assert_eq!(ext_count, 2);

    let first_ext_id = ext_buf[0].ext_id;
    let ext_files_neg = vs_get_files_by_extension(session, first_ext_id, 50, one_byte.as_mut_ptr(), 1);
    assert!(ext_files_neg < -1);
    let mut ext_files_buf = vec![0u8; (-ext_files_neg) as usize];
    let ext_files_written = vs_get_files_by_extension(
        session,
        first_ext_id,
        50,
        ext_files_buf.as_mut_ptr(),
        ext_files_buf.len() as u32,
    );
    assert_eq!(ext_files_written, ext_files_buf.len() as i32);
    let ext_files_json = std::str::from_utf8(&ext_files_buf).unwrap();
    assert!(ext_files_json.contains("bundle.js"));

    // Exclude `node_modules` by pattern + `src` by node, verify JSON truncation, then un-exclude.
    let pat = b"node_modules";
    let r1 =
        vs_exclude_pattern_live(session, pat.as_ptr(), pat.len() as u32, EXCLUSION_KIND_FOLDER_NAME);
    assert!(r1 > 0);
    let r2 = vs_exclude_node_live(session, src_idx);
    assert!(r2 > 0);

    let excl_neg = vs_list_exclusions(session, one_byte.as_mut_ptr(), 1);
    assert!(excl_neg < -1);
    let mut excl_buf = vec![0u8; (-excl_neg) as usize];
    let excl_written =
        vs_list_exclusions(session, excl_buf.as_mut_ptr(), excl_buf.len() as u32);
    assert_eq!(excl_written, excl_buf.len() as i32);
    let excl_json = std::str::from_utf8(&excl_buf).unwrap();
    assert!(excl_json.contains("node_modules"));

    assert_eq!(vs_unexclude_rule_live(session, r1 as u32), 0);
    assert_eq!(vs_unexclude_rule_live(session, r2 as u32), 0);
    assert_eq!(vs_set_io_priority(session, 1), 0);
    assert_eq!(vs_scan_pause(session), 0);
    assert_eq!(vs_scan_resume_in_memory(session), 0);

    // 5. Headless Direct2D Treemap C-ABI calls + non-blocking < 5 ms latency checks.
    assert_eq!(vs_treemap_resize(session, 1024.0, 640.0, 1.0), 0);
    assert_eq!(vs_treemap_render_frame(session, NO_NODE, NO_NODE), 0);

    let t_ui = Instant::now();
    assert_eq!(vs_get_telemetry(session, &mut tel), 0);
    let _ = vs_tree_fetch_viewport(session, 0, 16, rows.as_mut_ptr());
    let mut hit_idx = NO_NODE;
    let hit_res = vs_treemap_hit_test(session, 200.0, 200.0, &mut hit_idx);
    assert!(hit_res == 0 || hit_res == 1);
    assert_eq!(vs_treemap_render_frame(session, hit_idx, NO_NODE), 0);
    let ui_elapsed = t_ui.elapsed();
    eprintln!(
        "[M5 Gate] Combined C-ABI UI-thread batch (telemetry + viewport + hit_test + render_frame): {:.3} ms",
        ui_elapsed.as_secs_f64() * 1000.0
    );
    if !cfg!(debug_assertions) {
        assert!(ui_elapsed.as_secs_f64() * 1000.0 < 5.0);
    }

    assert_eq!(vs_treemap_set_zoom_root(session, src_idx), 0);
    let mut one_crumb = [0u32; 0];
    let crumb_neg = vs_treemap_get_zoom_breadcrumbs(session, one_crumb.as_mut_ptr(), 0);
    assert_eq!(crumb_neg, -2);
    let mut crumbs = [0u32; 4];
    let crumb_len = vs_treemap_get_zoom_breadcrumbs(session, crumbs.as_mut_ptr(), 4);
    assert_eq!(crumb_len, 2);
    assert_eq!(crumbs[1], src_idx);

    assert_eq!(vs_node_mark_deleted(session, main_rs_idx), 0);

    // 6. Hibernate, list saved sessions, inspect, reopen & resume, stop, and discard.
    guard.session_to_close = 0;
    assert_eq!(vs_session_hibernate_and_close(session), 0);
    assert_eq!(vs_get_telemetry(session, &mut tel), -1);

    let saved_neg = vs_list_saved_sessions(one_byte.as_mut_ptr(), 1);
    assert!(saved_neg < -1);
    let mut saved_buf = vec![0u8; (-saved_neg) as usize];
    assert_eq!(
        vs_list_saved_sessions(saved_buf.as_mut_ptr(), saved_buf.len() as u32),
        saved_buf.len() as i32
    );

    let mut inspect_sess: usize = 0;
    assert_eq!(vs_session_open_inspect(vsp_wide.as_ptr(), &mut inspect_sess), 0);
    assert_ne!(inspect_sess, 0);
    assert_eq!(vs_session_hibernate_and_close(inspect_sess), 0);

    let mut resume_sess: usize = 0;
    assert_eq!(
        vs_session_open_and_resume(vsp_wide.as_ptr(), 0, &mut resume_sess),
        0
    );
    guard.session_to_close = resume_sess;
    assert!(vs_scan_refresh_delta(resume_sess) >= 0);
    assert_eq!(vs_scan_stop(resume_sess), 0);
    assert_eq!(vs_get_telemetry(resume_sess, &mut tel), 0);
    assert_ne!(tel.session_state, SESSION_STATE_PAUSED_CLEAN);

    guard.session_to_close = 0;
    assert_eq!(vs_session_hibernate_and_close(resume_sess), 0);

    guard.vsp_wide = None;
    assert_eq!(vs_session_discard(vsp_wide.as_ptr()), 0);
}
