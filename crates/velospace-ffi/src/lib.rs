//! C-ABI FFI surface (`velospace_ffi.dll`) exported to the WinUI 3 C# shell via `csbindgen`.

use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use parking_lot::RwLock;
use velospace_core::NO_NODE;
use velospace_core::ext_stats::ExtStatEntry;
use velospace_core::flat_projection::UiRowData;
use velospace_core::privileges::{
    is_elevated_with_backup_privilege, vs_security_enable_privileges,
};
use velospace_core::session::{ScanSession, TelemetrySnapshot};
use velospace_render_d2d::TreemapRenderer;

// ============================================================================
// C-ABI DTOs (#[repr(C)])
// ============================================================================

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VsTelemetrySnapshot {
    pub session_state: u32,
    pub active_engine: u32,
    pub is_elevated_admin: u8,
    pub progress_permille: u16,
    pub scanned_files: u64,
    pub scanned_dirs: u64,
    pub total_allocated_bytes: u64,
    pub total_logical_bytes: u64,
    pub excluded_bytes: u64,
    pub throughput_files_per_sec: u32,
    pub ui_tree_generation: u64,
}

impl From<TelemetrySnapshot> for VsTelemetrySnapshot {
    #[inline]
    fn from(t: TelemetrySnapshot) -> Self {
        Self {
            session_state: t.session_state,
            active_engine: t.active_engine,
            is_elevated_admin: u8::from(t.is_elevated_admin),
            progress_permille: t.progress_permille,
            scanned_files: t.scanned_files,
            scanned_dirs: t.scanned_dirs,
            total_allocated_bytes: t.total_allocated_bytes,
            total_logical_bytes: t.total_logical_bytes,
            excluded_bytes: t.excluded_bytes,
            throughput_files_per_sec: t.throughput_files_per_sec,
            ui_tree_generation: t.ui_tree_generation,
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct VsUiRowDto {
    pub node_idx: u32,
    pub depth: u16,
    pub is_expanded: u8,
    pub has_children: u8,
    pub flags: u32,
    pub allocated_size: u64,
    pub logical_size: u64,
    pub parent_share_permille: u16,
    pub ext_color_rgba: u32,
    pub descendant_files: u32,
    pub descendant_dirs: u32,
    pub mtime_unix_sec: i64,
    pub name_utf8_ptr: *const u8,
    pub name_utf8_len: u16,
}

impl From<UiRowData> for VsUiRowDto {
    #[inline]
    fn from(r: UiRowData) -> Self {
        Self {
            node_idx: r.node_idx,
            depth: r.depth,
            is_expanded: u8::from(r.is_expanded),
            has_children: u8::from(r.has_children),
            flags: r.flags,
            allocated_size: r.allocated_size,
            logical_size: r.logical_size,
            parent_share_permille: r.parent_share_permille,
            ext_color_rgba: r.ext_color_rgba,
            descendant_files: r.descendant_files,
            descendant_dirs: r.descendant_dirs,
            mtime_unix_sec: r.mtime_unix_sec,
            name_utf8_ptr: r.name_utf8_ptr,
            name_utf8_len: r.name_utf8_len,
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VsExtStatDto {
    pub ext_id: u16,
    pub color_rgba: u32,
    pub total_allocated_bytes: u64,
    pub total_logical_bytes: u64,
    pub file_count: u64,
    pub ext_name_utf8: [u8; 16],
    pub ext_name_len: u8,
}

impl From<&ExtStatEntry> for VsExtStatDto {
    fn from(e: &ExtStatEntry) -> Self {
        let mut buf = [0u8; 16];
        let bytes = e.ext_name.as_bytes();
        let len = bytes.len().min(buf.len());
        buf[..len].copy_from_slice(&bytes[..len]);
        Self {
            ext_id: e.ext_id,
            color_rgba: e.color_rgba,
            total_allocated_bytes: e.total_allocated_bytes,
            total_logical_bytes: e.total_logical_bytes,
            file_count: e.file_count,
            ext_name_utf8: buf,
            ext_name_len: len as u8,
        }
    }
}

// ============================================================================
// Safe Handle Registry
// ============================================================================

struct FfiSession {
    scan: RwLock<Option<ScanSession>>,
    treemap: TreemapRenderer,
}

static NEXT_SESSION_ID: AtomicUsize = AtomicUsize::new(1);
static SESSIONS: LazyLock<RwLock<HashMap<usize, Arc<FfiSession>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

fn register_session(scan: ScanSession) -> usize {
    let root_idx = scan.vsp().header().root_node_idx;
    let entry = Arc::new(FfiSession {
        scan: RwLock::new(Some(scan)),
        treemap: TreemapRenderer::new(root_idx),
    });
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    SESSIONS.write().insert(id, entry);
    id
}

#[inline]
fn lookup_session(handle: usize) -> Option<Arc<FfiSession>> {
    if handle == 0 {
        return None;
    }
    SESSIONS.read().get(&handle).cloned()
}

// ============================================================================
// Internal FFI Buffer & String Helpers
// ============================================================================

const MAX_WIDE_PATH_LEN: usize = 32_768;

/// # Safety
/// `ptr` must either be null or point to a valid NUL-terminated UTF-16 string within
/// `MAX_WIDE_PATH_LEN` code units.
unsafe fn read_wide_path(ptr: *const u16) -> Option<PathBuf> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < MAX_WIDE_PATH_LEN {
        // SAFETY: Caller guarantees `ptr` points to a readable NUL-terminated UTF-16 buffer.
        let ch = unsafe { *ptr.add(len) };
        if ch == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 || len >= MAX_WIDE_PATH_LEN {
        return None;
    }
    // SAFETY: `ptr` has `len` valid UTF-16 code units before the NUL terminator.
    let slice = unsafe { core::slice::from_raw_parts(ptr, len) };
    Some(PathBuf::from(OsString::from_wide(slice)))
}

/// # Safety
/// If `out_buf` is non-null and `cap >= bytes.len()`, `out_buf` must be writable for `cap` bytes.
unsafe fn write_utf8_buf(bytes: &[u8], out_buf: *mut u8, cap: u32) -> i32 {
    let Ok(required) = i32::try_from(bytes.len()) else {
        return -1;
    };
    if out_buf.is_null() || (cap as usize) < bytes.len() {
        return -required;
    }
    if !bytes.is_empty() {
        // SAFETY: `out_buf` is non-null and `cap >= bytes.len()`.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
        }
    }
    required
}

/// # Safety
/// If `out_utf16` is non-null and `cap >= units.len() + 1`, `out_utf16` must be writable for `cap` `u16`s.
unsafe fn write_utf16_nul_buf(units: &[u16], out_utf16: *mut u16, cap: u32) -> i32 {
    let required_with_nul = units.len().saturating_add(1);
    let Ok(required_i32) = i32::try_from(required_with_nul) else {
        return -1;
    };
    let Ok(written_i32) = i32::try_from(units.len()) else {
        return -1;
    };
    if out_utf16.is_null() || (cap as usize) < required_with_nul {
        return -required_i32;
    }
    if !units.is_empty() {
        // SAFETY: `out_utf16` is non-null and `cap >= units.len() + 1`.
        unsafe {
            core::ptr::copy_nonoverlapping(units.as_ptr(), out_utf16, units.len());
        }
    }
    // SAFETY: `units.len() < cap`, so the trailing NUL slot is in bounds.
    unsafe {
        *out_utf16.add(units.len()) = 0;
    }
    written_i32
}

// ============================================================================
// Lifecycle & Privileges
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn vs_init_runtime() -> i32 {
    match vs_security_enable_privileges() {
        Ok(_) => 0,
        Err(_) => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_is_admin_with_backup_priv() -> u8 {
    u8::from(is_elevated_with_backup_privilege())
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_list_saved_sessions(out_json_buf: *mut u8, cap: u32) -> i32 {
    let Ok(sessions) = ScanSession::list_saved_sessions() else {
        return -1;
    };
    let Ok(json) = serde_json::to_string(&sessions) else {
        return -1;
    };
    // SAFETY: `write_utf8_buf` validates `out_json_buf` and `cap` before writing.
    unsafe { write_utf8_buf(json.as_bytes(), out_json_buf, cap) }
}

// ============================================================================
// Scan & Session Control
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn vs_scan_start(
    root_utf16: *const u16,
    io_low_priority: u8,
    out_session: *mut usize,
) -> i32 {
    if out_session.is_null() {
        return -1;
    }
    // SAFETY: `read_wide_path` checks for null and reads until NUL within `MAX_WIDE_PATH_LEN`.
    let Some(root_path) = (unsafe { read_wide_path(root_utf16) }) else {
        return -1;
    };
    let Ok(session) = ScanSession::start(root_path, io_low_priority != 0) else {
        return -1;
    };
    let handle = register_session(session);
    // SAFETY: `out_session` was verified non-null above.
    unsafe {
        *out_session = handle;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_scan_pause(session: usize) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    if scan.pause().is_ok() { 0 } else { -1 }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_scan_resume_in_memory(session: usize) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    if scan.resume_in_memory().is_ok() {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_session_open_and_resume(
    vsp_path_utf16: *const u16,
    apply_usn_sync: u8,
    out_session: *mut usize,
) -> i32 {
    if out_session.is_null() {
        return -1;
    }
    // SAFETY: `read_wide_path` checks for null and bounds.
    let Some(vsp_path) = (unsafe { read_wide_path(vsp_path_utf16) }) else {
        return -1;
    };
    let Ok(session) = ScanSession::open_and_resume(vsp_path, apply_usn_sync != 0) else {
        return -1;
    };
    let handle = register_session(session);
    // SAFETY: `out_session` was verified non-null above.
    unsafe {
        *out_session = handle;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_session_open_inspect(
    vsp_path_utf16: *const u16,
    out_session: *mut usize,
) -> i32 {
    if out_session.is_null() {
        return -1;
    }
    // SAFETY: `read_wide_path` checks for null and bounds.
    let Some(vsp_path) = (unsafe { read_wide_path(vsp_path_utf16) }) else {
        return -1;
    };
    let Ok(session) = ScanSession::open_inspect(vsp_path) else {
        return -1;
    };
    let handle = register_session(session);
    // SAFETY: `out_session` was verified non-null above.
    unsafe {
        *out_session = handle;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_session_hibernate_and_close(session: usize) -> i32 {
    if session == 0 {
        return -1;
    }
    let Some(ffi) = SESSIONS.write().remove(&session) else {
        return -1;
    };
    ffi.treemap.shutdown_bg();
    let Some(scan) = ffi.scan.write().take() else {
        return -1;
    };
    if scan.hibernate_and_close().is_ok() {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_session_discard(vsp_path_utf16: *const u16) -> i32 {
    // SAFETY: `read_wide_path` checks for null and bounds.
    let Some(vsp_path) = (unsafe { read_wide_path(vsp_path_utf16) }) else {
        return -1;
    };
    if ScanSession::discard(vsp_path).is_ok() {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_scan_stop(session: usize) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    if scan.stop().is_ok() { 0 } else { -1 }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_scan_refresh_delta(session: usize) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    match scan.refresh_delta() {
        Ok(warn) => warn.as_i32(),
        Err(_) => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_set_io_priority(session: usize, io_low_priority: u8) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    if scan.set_io_priority(io_low_priority != 0).is_ok() {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_session_get_vsp_path(
    session: usize,
    out_utf16: *mut u16,
    cap: u32,
) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    let units: Vec<u16> = scan.vsp_path().as_os_str().encode_wide().collect();
    // SAFETY: `write_utf16_nul_buf` validates `out_utf16` and `cap` before writing.
    unsafe { write_utf16_nul_buf(&units, out_utf16, cap) }
}

// ============================================================================
// On-the-Fly Exclusions
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn vs_exclude_node_live(session: usize, node_idx: u32) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    match scan.exclude_node_live(node_idx) {
        Ok(rule_id) => rule_id as i32,
        Err(_) => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_exclude_pattern_live(
    session: usize,
    pattern_utf8: *const u8,
    len: u32,
    rule_kind: u32,
) -> i32 {
    if pattern_utf8.is_null() || len == 0 {
        return -1;
    }
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    // SAFETY: `pattern_utf8` is non-null and caller specifies `len` bytes.
    let bytes = unsafe { core::slice::from_raw_parts(pattern_utf8, len as usize) };
    let Ok(pattern) = core::str::from_utf8(bytes) else {
        return -1;
    };
    match scan.exclude_pattern_live(pattern, rule_kind) {
        Ok(rule_id) => rule_id as i32,
        Err(_) => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_unexclude_rule_live(session: usize, rule_id: u32) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    if scan.unexclude_rule_live(rule_id).is_ok() {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_list_exclusions(session: usize, out_json_buf: *mut u8, cap: u32) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    let json = scan.list_exclusions_json();
    // SAFETY: `write_utf8_buf` validates `out_json_buf` and `cap` before writing.
    unsafe { write_utf8_buf(json.as_bytes(), out_json_buf, cap) }
}

// ============================================================================
// Virtualized TreeGrid Projection & Node Queries
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn vs_tree_set_sort(session: usize, column: u32, descending: u8) -> u32 {
    let Some(ffi) = lookup_session(session) else {
        return 0;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return 0;
    };
    scan.tree_set_sort(column, descending != 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_tree_toggle_expand(session: usize, node_idx: u32) -> u32 {
    let Some(ffi) = lookup_session(session) else {
        return 0;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return 0;
    };
    scan.tree_toggle_expand(node_idx)
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_tree_expand_to_node(session: usize, node_idx: u32) -> u32 {
    let Some(ffi) = lookup_session(session) else {
        return 0;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return 0;
    };
    scan.tree_expand_to_node(node_idx)
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_tree_get_flat_row(session: usize, node_idx: u32) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    match scan.tree_get_flat_row(node_idx).and_then(|r| i32::try_from(r).ok()) {
        Some(row) => row,
        None => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_tree_fetch_viewport(
    session: usize,
    start_flat_row: u32,
    row_count: u32,
    out_rows: *mut VsUiRowDto,
) -> u32 {
    if out_rows.is_null() || row_count == 0 {
        return 0;
    }
    let Some(ffi) = lookup_session(session) else {
        return 0;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return 0;
    };
    let rows = scan.tree_fetch_viewport(start_flat_row, row_count);
    let count = rows.len().min(row_count as usize);
    for (i, row) in rows.into_iter().take(count).enumerate() {
        // SAFETY: `out_rows` is non-null and caller guarantees capacity >= `row_count`.
        unsafe {
            out_rows.add(i).write(VsUiRowDto::from(row));
        }
    }
    count as u32
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_node_get_full_path(
    session: usize,
    node_idx: u32,
    out_utf16: *mut u16,
    cap: u32,
) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    let Some(path) = scan.node_get_full_path(node_idx) else {
        return -1;
    };
    let units: Vec<u16> = path.encode_utf16().collect();
    // SAFETY: `write_utf16_nul_buf` validates `out_utf16` and `cap`.
    unsafe { write_utf16_nul_buf(&units, out_utf16, cap) }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_node_get_details(
    session: usize,
    node_idx: u32,
    out_row: *mut VsUiRowDto,
) -> i32 {
    if out_row.is_null() {
        return -1;
    }
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    let Some(row) = scan.node_get_details(node_idx) else {
        return -1;
    };
    // SAFETY: `out_row` was verified non-null above.
    unsafe {
        out_row.write(VsUiRowDto::from(row));
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_node_mark_deleted(session: usize, node_idx: u32) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    if scan.node_mark_deleted(node_idx).is_ok() {
        0
    } else {
        -1
    }
}

// ============================================================================
// Direct2D GPU Treemap Interop
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn vs_treemap_attach_panel(
    session: usize,
    swapchain_panel_unk: *mut c_void,
    width: f32,
    height: f32,
    dpi_scale: f32,
) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    if ffi
        .treemap
        .attach_panel(swapchain_panel_unk, width, height, dpi_scale)
        .is_ok()
    {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_treemap_resize(
    session: usize,
    width: f32,
    height: f32,
    dpi_scale: f32,
) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    if ffi.treemap.resize(width, height, dpi_scale).is_ok() {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_treemap_set_zoom_root(session: usize, node_idx: u32) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    let ui_gen = scan
        .engine_context()
        .ui_tree_generation
        .load(Ordering::Acquire);
    if ffi
        .treemap
        .set_zoom_root(scan.vsp(), scan.ext_stats(), ui_gen, node_idx)
        .is_ok()
    {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_treemap_hit_test(
    session: usize,
    x_dip: f32,
    y_dip: f32,
    out_node_idx: *mut u32,
) -> i32 {
    if out_node_idx.is_null() {
        return -1;
    }
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    match ffi.treemap.hit_test(x_dip, y_dip) {
        Some(idx) => {
            // SAFETY: `out_node_idx` was verified non-null above.
            unsafe {
                *out_node_idx = idx;
            }
            1
        }
        None => {
            // SAFETY: `out_node_idx` was verified non-null above.
            unsafe {
                *out_node_idx = NO_NODE;
            }
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_treemap_render_frame(
    session: usize,
    hovered_node_idx: u32,
    selected_node_idx: u32,
) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    let ui_gen = scan
        .engine_context()
        .ui_tree_generation
        .load(Ordering::Acquire);
    if ffi
        .treemap
        .render_frame_async(
            scan.vsp(),
            scan.ext_stats(),
            ui_gen,
            hovered_node_idx,
            selected_node_idx,
        )
        .is_ok()
    {
        0
    } else {
        -1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_treemap_get_zoom_breadcrumbs(
    session: usize,
    out_node_indices: *mut u32,
    cap: u32,
) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    let chain = ffi.treemap.get_zoom_breadcrumbs(scan.vsp());
    let Ok(required) = i32::try_from(chain.len()) else {
        return -1;
    };
    if out_node_indices.is_null() || (cap as usize) < chain.len() {
        return -required;
    }
    if !chain.is_empty() {
        // SAFETY: `out_node_indices` is non-null and `cap >= chain.len()`.
        unsafe {
            core::ptr::copy_nonoverlapping(chain.as_ptr(), out_node_indices, chain.len());
        }
    }
    required
}

// ============================================================================
// Telemetry, Volumes, Extensions & Warnings
// ============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn vs_get_telemetry(
    session: usize,
    out_telemetry: *mut VsTelemetrySnapshot,
) -> i32 {
    if out_telemetry.is_null() {
        return -1;
    }
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    let snap = VsTelemetrySnapshot::from(scan.telemetry());
    // SAFETY: `out_telemetry` was verified non-null above.
    unsafe {
        out_telemetry.write(snap);
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_list_volumes(out_json_buf: *mut u8, cap: u32) -> i32 {
    let Ok(vols) = ScanSession::list_volumes() else {
        return -1;
    };
    let Ok(json) = serde_json::to_string(&vols) else {
        return -1;
    };
    // SAFETY: `write_utf8_buf` validates `out_json_buf` and `cap`.
    unsafe { write_utf8_buf(json.as_bytes(), out_json_buf, cap) }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_get_extension_stats(
    session: usize,
    out_stats: *mut VsExtStatDto,
    max_count: u32,
) -> u32 {
    if out_stats.is_null() || max_count == 0 {
        return 0;
    }
    let Some(ffi) = lookup_session(session) else {
        return 0;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return 0;
    };
    let stats = scan.get_extension_stats(max_count as usize);
    let count = stats.len().min(max_count as usize);
    for (i, item) in stats.iter().take(count).enumerate() {
        // SAFETY: `out_stats` is non-null and caller guarantees capacity >= `max_count`.
        unsafe {
            out_stats.add(i).write(VsExtStatDto::from(item));
        }
    }
    count as u32
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_get_files_by_extension(
    session: usize,
    ext_id: u16,
    max_count: u32,
    out_json_buf: *mut u8,
    cap: u32,
) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    let json = scan.query_files_by_ext_json(ext_id, max_count as usize);
    // SAFETY: `write_utf8_buf` validates `out_json_buf` and `cap` before writing.
    unsafe { write_utf8_buf(json.as_bytes(), out_json_buf, cap) }
}

#[unsafe(no_mangle)]
pub extern "C" fn vs_get_last_warning_code(session: usize) -> i32 {
    let Some(ffi) = lookup_session(session) else {
        return -1;
    };
    let guard = ffi.scan.read();
    let Some(scan) = guard.as_ref() else {
        return -1;
    };
    scan.last_warning().as_i32()
}
