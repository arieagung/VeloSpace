//! Virtualized flat-tree projection (`VirtualTreeGrid`), node path/detail queries,
//! and $O(D)$ `node_mark_deleted` preserving the exact tree math invariant.

use core::sync::atomic::Ordering;
use std::collections::HashSet;

use crate::engine_dir::{DirScanReadView, DirScanTracker, EngineBContext};
use crate::ext_stats::ExtStatsManager;
use crate::{
    ChunkedNodeArena, NODE_FLAG_IS_EXCLUDED, NO_NODE, StringPool, VspError, VspSessionFile,
};

pub const SORT_COLUMN_ALLOCATED: u32 = 0;
pub const SORT_COLUMN_LOGICAL: u32 = 1;
pub const SORT_COLUMN_NAME: u32 = 2;
pub const SORT_COLUMN_FILES: u32 = 3;
pub const SORT_COLUMN_SUBFOLDERS: u32 = 4;
pub const SORT_COLUMN_MODIFIED: u32 = 5;

// Runtime UI-only row flags (injected into `UiRowData::flags`, never persisted in `FileNode::flags`).
pub const ROW_FLAG_SCAN_QUEUED: u32 = 1 << 9;
pub const ROW_FLAG_SCAN_RUNNING: u32 = 1 << 10;
pub const ROW_FLAG_SCAN_DONE: u32 = 1 << 11;

/// Row DTO produced by `FlatTreeProjection::fetch_viewport` and `node_get_details`
/// (1:1 match with C-ABI `VsUiRowDto`).
#[derive(Copy, Clone, Debug)]
pub struct UiRowData {
    pub node_idx: u32,
    pub depth: u16,
    pub is_expanded: bool,
    pub has_children: bool,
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

// SAFETY: `name_utf8_ptr` points into `VspSessionFile::string_pool` stationary 64 MB chunks.
unsafe impl Send for UiRowData {}
unsafe impl Sync for UiRowData {}

/// Sortable visible-row projection for `VirtualTreeGrid` (`O(VisibleRows)` rebuild on change,
/// `O(ViewportSize)` fetch).
pub struct FlatTreeProjection {
    root_idx: u32,
    expanded_nodes: HashSet<u32>,
    sort_column: u32,
    sort_descending: bool,
    visible_rows: Vec<(u32, u16)>,
    cached_generation: u64,
    dirty: bool,
}

impl FlatTreeProjection {
    /// Creates a new `FlatTreeProjection` with `root_idx` expanded by default and sorted by
    /// `AllocatedSize` descending.
    #[must_use]
    pub fn new(root_idx: u32) -> Self {
        let mut expanded_nodes = HashSet::new();
        if root_idx != NO_NODE {
            expanded_nodes.insert(root_idx);
        }
        Self {
            root_idx,
            expanded_nodes,
            sort_column: SORT_COLUMN_ALLOCATED,
            sort_descending: true,
            visible_rows: Vec::new(),
            cached_generation: 0,
            dirty: true,
        }
    }

    /// Marks the cached `visible_rows` stale so the next query rebuilds it.
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    #[must_use]
    pub fn is_expanded(&self, node_idx: u32) -> bool {
        self.expanded_nodes.contains(&node_idx)
    }

    #[must_use]
    pub fn sort_column(&self) -> u32 {
        self.sort_column
    }

    #[must_use]
    pub fn sort_descending(&self) -> bool {
        self.sort_descending
    }

    /// Sets the sort column and direction, rebuilds `visible_rows`, and returns the total
    /// visible row count.
    pub fn set_sort(
        &mut self,
        column: u32,
        descending: bool,
        vsp: &VspSessionFile,
        ui_generation: u64,
    ) -> u32 {
        if self.sort_column != column || self.sort_descending != descending {
            self.sort_column = column;
            self.sort_descending = descending;
            self.dirty = true;
        }
        self.ensure_fresh(vsp, ui_generation);
        self.visible_rows.len() as u32
    }

    /// Toggles expansion state of `node_idx`, rebuilds `visible_rows`, and returns the total
    /// visible row count.
    pub fn toggle_expand(
        &mut self,
        node_idx: u32,
        vsp: &VspSessionFile,
        ui_generation: u64,
    ) -> u32 {
        if node_idx != NO_NODE {
            if self.expanded_nodes.contains(&node_idx) {
                self.expanded_nodes.remove(&node_idx);
            } else {
                self.expanded_nodes.insert(node_idx);
            }
            self.dirty = true;
        }
        self.ensure_fresh(vsp, ui_generation);
        self.visible_rows.len() as u32
    }

    /// Expands all ancestors of `node_idx` up to `root_idx`, rebuilds `visible_rows`, and
    /// returns the total visible row count.
    pub fn expand_to_node(
        &mut self,
        node_idx: u32,
        vsp: &VspSessionFile,
        ui_generation: u64,
    ) -> u32 {
        if node_idx != NO_NODE {
            let arena = vsp.node_arena();
            let mut curr = arena.read_node(node_idx).map_or(NO_NODE, |n| n.parent_idx);
            let mut hops = 0usize;
            while curr != NO_NODE && hops < 4096 {
                self.expanded_nodes.insert(curr);
                if curr == self.root_idx {
                    break;
                }
                curr = arena.read_node(curr).map_or(NO_NODE, |n| n.parent_idx);
                hops += 1;
            }
            self.dirty = true;
        }
        self.ensure_fresh(vsp, ui_generation);
        self.visible_rows.len() as u32
    }

    /// Returns the flat row index of `node_idx` if currently visible, rebuilding if stale.
    pub fn flat_row_of(&mut self, node_idx: u32, vsp: &VspSessionFile, ui_generation: u64) -> Option<u32> {
        self.ensure_fresh(vsp, ui_generation);
        self.visible_rows
            .iter()
            .position(|&(idx, _)| idx == node_idx)
            .map(|pos| pos as u32)
    }

    /// Returns total number of currently visible rows, rebuilding if stale.
    pub fn visible_row_count(&mut self, vsp: &VspSessionFile, ui_generation: u64) -> u32 {
        self.ensure_fresh(vsp, ui_generation);
        self.visible_rows.len() as u32
    }

    /// Fetches up to `row_count` visible rows starting at `start_flat_row`.
    pub fn fetch_viewport(
        &mut self,
        start_flat_row: u32,
        row_count: u32,
        vsp: &VspSessionFile,
        ext_stats: &ExtStatsManager,
        dir_tracker: &DirScanTracker,
        session_state: u32,
        active_engine: u32,
        ui_generation: u64,
    ) -> Vec<UiRowData> {
        self.ensure_fresh(vsp, ui_generation);
        let start = start_flat_row as usize;
        if start >= self.visible_rows.len() || row_count == 0 {
            return Vec::new();
        }
        let end = start.saturating_add(row_count as usize).min(self.visible_rows.len());
        let arena = vsp.node_arena();
        let pool = vsp.string_pool();
        let scan_view = dir_tracker.read_view();
        let mut out = Vec::with_capacity(end - start);

        for &(node_idx, depth) in &self.visible_rows[start..end] {
            if let Some(row) = build_row_dto(
                node_idx,
                depth,
                self.root_idx,
                self.expanded_nodes.contains(&node_idx),
                arena,
                pool,
                ext_stats,
                &scan_view,
                session_state,
                active_engine,
            ) {
                out.push(row);
            }
        }
        out
    }

    fn ensure_fresh(&mut self, vsp: &VspSessionFile, ui_generation: u64) {
        if !self.dirty && self.cached_generation == ui_generation {
            return;
        }
        self.rebuild(vsp, ui_generation);
    }

    fn rebuild(&mut self, vsp: &VspSessionFile, ui_generation: u64) {
        self.visible_rows.clear();
        let _guard = vsp.tree_lock();
        let arena = vsp.node_arena();
        let pool = vsp.string_pool();

        if self.root_idx == NO_NODE || arena.get(self.root_idx).is_none() {
            self.cached_generation = ui_generation;
            self.dirty = false;
            return;
        }

        let mut stack: Vec<(u32, u16)> = Vec::with_capacity(256);
        let mut children_buf: Vec<u32> = Vec::with_capacity(128);
        let mut seen_guard: HashSet<u32> = HashSet::new();
        stack.push((self.root_idx, 0));

        while let Some((idx, depth)) = stack.pop() {
            if !seen_guard.insert(idx) {
                continue;
            }
            let Some(node) = arena.read_node(idx) else {
                continue;
            };
            if node.is_excluded() {
                continue;
            }
            self.visible_rows.push((idx, depth));

            if node.is_dir() && self.expanded_nodes.contains(&idx) && node.first_child_idx != NO_NODE
            {
                children_buf.clear();
                let mut child = node.first_child_idx;
                let mut child_hops = 0usize;
                while child != NO_NODE && child_hops < 2_000_000 {
                    if let Some(cn) = arena.get(child) {
                        if !cn.is_excluded() {
                            children_buf.push(child);
                        }
                        child = cn.next_sibling_idx;
                    } else {
                        break;
                    }
                    child_hops += 1;
                }

                let sort_col = self.sort_column;
                let sort_desc = self.sort_descending;
                children_buf.sort_by(|&a_idx, &b_idx| {
                    let ord = compare_nodes(a_idx, b_idx, sort_col, arena, pool);
                    if sort_desc { ord.reverse() } else { ord }
                });

                let next_depth = depth.saturating_add(1);
                for &c_idx in children_buf.iter().rev() {
                    stack.push((c_idx, next_depth));
                }
            }
        }

        self.cached_generation = ui_generation;
        self.dirty = false;
    }
}

fn compare_nodes(
    a_idx: u32,
    b_idx: u32,
    sort_column: u32,
    arena: &ChunkedNodeArena,
    pool: &StringPool,
) -> core::cmp::Ordering {
    let Some(a) = arena.get(a_idx) else {
        return core::cmp::Ordering::Equal;
    };
    let Some(b) = arena.get(b_idx) else {
        return core::cmp::Ordering::Equal;
    };

    let primary = match sort_column {
        SORT_COLUMN_ALLOCATED => a.allocated_size.cmp(&b.allocated_size),
        SORT_COLUMN_LOGICAL => a.logical_size.cmp(&b.logical_size),
        SORT_COLUMN_NAME => {
            let a_name = pool.get_str(a.name_offset, a.name_len).unwrap_or("");
            let b_name = pool.get_str(b.name_offset, b.name_len).unwrap_or("");
            cmp_ascii_ignore_case(a_name, b_name)
        }
        SORT_COLUMN_FILES => {
            let af = if a.is_dir() { a.descendant_files } else { 1 };
            let bf = if b.is_dir() { b.descendant_files } else { 1 };
            af.cmp(&bf)
        }
        SORT_COLUMN_SUBFOLDERS => a.descendant_dirs.cmp(&b.descendant_dirs),
        SORT_COLUMN_MODIFIED => a.mtime_unix_sec.cmp(&b.mtime_unix_sec),
        _ => a.allocated_size.cmp(&b.allocated_size),
    };

    primary.then_with(|| a_idx.cmp(&b_idx))
}

#[inline]
fn cmp_ascii_ignore_case(a: &str, b: &str) -> core::cmp::Ordering {
    for (&ba, &bb) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != core::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn has_active_children(node_first_child: u32, arena: &ChunkedNodeArena) -> bool {
    let mut child = node_first_child;
    let mut hops = 0usize;
    while child != NO_NODE && hops < 100_000 {
        let Some(cn) = arena.get(child) else {
            return false;
        };
        if !cn.is_excluded() {
            return true;
        }
        child = cn.next_sibling_idx;
        hops += 1;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn build_row_dto(
    node_idx: u32,
    depth: u16,
    root_idx: u32,
    is_expanded: bool,
    arena: &ChunkedNodeArena,
    pool: &StringPool,
    ext_stats: &ExtStatsManager,
    scan_view: &DirScanReadView<'_>,
    session_state: u32,
    active_engine: u32,
) -> Option<UiRowData> {
    let node = arena.read_node(node_idx)?;
    let has_children = node.is_dir() && has_active_children(node.first_child_idx, arena);

    let parent_share_permille = if node_idx == root_idx || node.parent_idx == NO_NODE {
        1000
    } else if let Some(parent) = arena.get(node.parent_idx) {
        if parent.allocated_size == 0 {
            0
        } else {
            ((u128::from(node.allocated_size) * 1000) / u128::from(parent.allocated_size))
                .min(1000) as u16
        }
    } else {
        0
    };

    let (name_utf8_ptr, name_utf8_len) = if node.name_len > 0 {
        if let Some(ptr) = pool.get_raw_ptr(node.name_offset, node.name_len) {
            (ptr, node.name_len)
        } else {
            (core::ptr::null(), 0)
        }
    } else {
        (core::ptr::null(), 0)
    };

    let ext_color_rgba = ext_stats.color_for_ext_id(node.ext_id);
    let scan_flag = scan_view.row_scan_flag(node_idx, node.flags, session_state, active_engine);

    Some(UiRowData {
        node_idx,
        depth,
        is_expanded,
        has_children,
        flags: node.flags | scan_flag,
        allocated_size: node.allocated_size,
        logical_size: node.logical_size,
        parent_share_permille,
        ext_color_rgba,
        descendant_files: node.descendant_files,
        descendant_dirs: node.descendant_dirs,
        mtime_unix_sec: node.mtime_unix_sec,
        name_utf8_ptr,
        name_utf8_len,
    })
}

/// Reconstructs the full UTF-8 path of `node_idx` from `root_node_idx` + `StringPool` segments.
#[must_use]
pub fn node_get_full_path(vsp: &VspSessionFile, node_idx: u32) -> Option<String> {
    let arena = vsp.node_arena();
    let pool = vsp.string_pool();
    let root_idx = vsp.header().root_node_idx;
    if node_idx == NO_NODE || arena.get(node_idx).is_none() {
        return None;
    }

    let root_path = vsp.full_root_path();
    if node_idx == root_idx {
        return Some(root_path);
    }

    let mut segments: Vec<u32> = Vec::with_capacity(32);
    let mut curr = node_idx;
    let mut hops = 0usize;
    while curr != NO_NODE && curr != root_idx && hops < 4096 {
        let node = arena.get(curr)?;
        segments.push(curr);
        curr = node.parent_idx;
        hops += 1;
    }

    let mut full = String::with_capacity(root_path.len() + segments.len() * 16);
    full.push_str(root_path.trim());
    for &seg_idx in segments.iter().rev() {
        let node = arena.get(seg_idx)?;
        let seg = pool.get_str(node.name_offset, node.name_len)?;
        if !full.ends_with('\\') {
            full.push('\\');
        }
        full.push_str(seg);
    }
    Some(full)
}

/// Returns details (`UiRowData`) for an arbitrary `node_idx`.
#[must_use]
pub fn node_get_details(
    vsp: &VspSessionFile,
    ext_stats: &ExtStatsManager,
    dir_tracker: &DirScanTracker,
    session_state: u32,
    active_engine: u32,
    is_expanded: bool,
    node_idx: u32,
) -> Option<UiRowData> {
    let arena = vsp.node_arena();
    let pool = vsp.string_pool();
    let root_idx = vsp.header().root_node_idx;
    if node_idx == NO_NODE || arena.get(node_idx).is_none() {
        return None;
    }

    let mut depth = 0u16;
    let mut curr = node_idx;
    let mut hops = 0usize;
    while curr != NO_NODE && curr != root_idx && hops < 4096 {
        let n = arena.get(curr)?;
        if n.parent_idx == NO_NODE {
            break;
        }
        depth = depth.saturating_add(1);
        curr = n.parent_idx;
        hops += 1;
    }

    let scan_view = dir_tracker.read_view();
    build_row_dto(
        node_idx,
        depth,
        root_idx,
        is_expanded,
        arena,
        pool,
        ext_stats,
        &scan_view,
        session_state,
        active_engine,
    )
}

/// Marks `node_idx` as deleted in-place under `tree_mutex`:
/// subtracts active sizes/counts up `parent_idx` to `root`, adjusts `excluded_total_bytes` if
/// excluded, unlinks `node_idx` from its parent's child list, and increments `ui_tree_generation`.
pub fn node_mark_deleted(
    vsp: &VspSessionFile,
    engine_ctx: &EngineBContext,
    ext_stats: &ExtStatsManager,
    node_idx: u32,
) -> Result<(), VspError> {
    let root_idx = vsp.header().root_node_idx;
    if node_idx == NO_NODE || node_idx == root_idx {
        return Err(VspError::InvalidArgument(
            "cannot mark root or invalid node deleted",
        ));
    }

    let guard = vsp.tree_lock();
    let Some(removed) =
        unlink_and_tombstone_node_locked(vsp, node_idx, Some(&engine_ctx.dir_scan_tracker), &guard)
    else {
        return Err(VspError::InvalidArgument("node_idx out of bounds"));
    };
    let _ = removed;

    ext_stats.mark_dirty();
    engine_ctx
        .ui_tree_generation
        .fetch_add(1, Ordering::Release);
    Ok(())
}

/// Unlinks `node_idx` from its parent, subtracts its active/excluded byte contribution from
/// ancestors and `header.excluded_total_bytes`, and tombstones the node + its subtree.
///
/// Returns `Some(unlinked_file_ids)` for all tombstoned nodes (root + descendants) so callers
/// such as `usn_sync` can evict them from `frn_to_node`.
pub(crate) fn unlink_and_tombstone_node_locked(
    vsp: &VspSessionFile,
    node_idx: u32,
    dir_tracker: Option<&DirScanTracker>,
    guard: &parking_lot::MutexGuard<'_, ()>,
) -> Option<Vec<u64>> {
    let arena = vsp.node_arena();
    let root_idx = vsp.header().root_node_idx;
    if node_idx == NO_NODE || node_idx == root_idx {
        return None;
    }
    let node = arena.read_node(node_idx)?;

    let delta_logical = node.logical_size;
    let delta_alloc = node.allocated_size;
    let delta_files = if node.is_dir() {
        node.descendant_files
    } else {
        1
    };
    let delta_dirs = if node.is_dir() {
        node.descendant_dirs.saturating_add(1)
    } else {
        0
    };

    if !node.is_excluded() {
        // Subtract active contribution up to root.
        let mut cursor = node.parent_idx;
        let mut hops = 0usize;
        while cursor != NO_NODE && hops < 4096 {
            let next = arena
                .with_node_mut(cursor, guard, |anc| {
                    anc.logical_size = anc.logical_size.saturating_sub(delta_logical);
                    anc.allocated_size = anc.allocated_size.saturating_sub(delta_alloc);
                    anc.descendant_files = anc.descendant_files.saturating_sub(delta_files);
                    anc.descendant_dirs = anc.descendant_dirs.saturating_sub(delta_dirs);
                    anc.parent_idx
                })
                .unwrap_or(NO_NODE);
            cursor = next;
            hops += 1;
        }
    } else if (node.flags & NODE_FLAG_IS_EXCLUDED) != 0 {
        // Directly excluded root: subtract its allocated bytes from `excluded_total_bytes`.
        vsp.update_header(|h| {
            h.excluded_total_bytes = h.excluded_total_bytes.saturating_sub(delta_alloc);
        });
    } else {
        // Descendant of an excluded ancestor: subtract up to the nearest `IS_EXCLUDED` node
        // and reduce `excluded_total_bytes` by `delta_alloc`.
        let mut cursor = node.parent_idx;
        let mut hops = 0usize;
        while cursor != NO_NODE && hops < 4096 {
            let (stop, next) = arena
                .with_node_mut(cursor, guard, |anc| {
                    anc.logical_size = anc.logical_size.saturating_sub(delta_logical);
                    anc.allocated_size = anc.allocated_size.saturating_sub(delta_alloc);
                    anc.descendant_files = anc.descendant_files.saturating_sub(delta_files);
                    anc.descendant_dirs = anc.descendant_dirs.saturating_sub(delta_dirs);
                    let is_excl_root = (anc.flags & NODE_FLAG_IS_EXCLUDED) != 0;
                    (is_excl_root, anc.parent_idx)
                })
                .unwrap_or((true, NO_NODE));
            if stop {
                break;
            }
            cursor = next;
            hops += 1;
        }
        vsp.update_header(|h| {
            h.excluded_total_bytes = h.excluded_total_bytes.saturating_sub(delta_alloc);
        });
    }

    // Unlink `node_idx` from `node.parent_idx`'s child list.
    if node.parent_idx != NO_NODE {
        let mut prev_sib = NO_NODE;
        let mut curr = arena
            .get(node.parent_idx)
            .map_or(NO_NODE, |p| p.first_child_idx);
        let mut hops = 0usize;
        while curr != NO_NODE && hops < 2_000_000 {
            if curr == node_idx {
                if prev_sib == NO_NODE {
                    arena.with_node_mut(node.parent_idx, guard, |p| {
                        p.first_child_idx = node.next_sibling_idx;
                    });
                } else {
                    arena.with_node_mut(prev_sib, guard, |prev| {
                        prev.next_sibling_idx = node.next_sibling_idx;
                    });
                }
                break;
            }
            prev_sib = curr;
            curr = arena.get(curr).map_or(NO_NODE, |n| n.next_sibling_idx);
            hops += 1;
        }
    }

    // Tombstone `node_idx` and all descendants, also deducting any nested `IS_EXCLUDED` subtrees
    // from `header.excluded_total_bytes`.
    let mut removed_file_ids = Vec::new();
    let mut tombstoned_dirs = Vec::new();
    let mut extra_excluded_bytes = 0u64;
    let mut stack = vec![node_idx];
    while let Some(u) = stack.pop() {
        let Some(un) = arena.read_node(u) else {
            continue;
        };
        if un.is_dir() {
            tombstoned_dirs.push(u);
        }
        if u != node_idx && (un.flags & NODE_FLAG_IS_EXCLUDED) != 0 {
            extra_excluded_bytes = extra_excluded_bytes.saturating_add(un.allocated_size);
        }
        if un.file_id_64 != 0 {
            removed_file_ids.push(un.file_id_64);
        }
        let mut c = un.first_child_idx;
        let mut hops = 0usize;
        while c != NO_NODE && hops < 2_000_000 {
            stack.push(c);
            c = arena.get(c).map_or(NO_NODE, |cn| cn.next_sibling_idx);
            hops += 1;
        }
        arena.with_node_mut(u, guard, |tn| {
            tn.logical_size = 0;
            tn.allocated_size = 0;
            tn.parent_idx = NO_NODE;
            tn.first_child_idx = NO_NODE;
            tn.next_sibling_idx = NO_NODE;
            tn.descendant_files = 0;
            tn.descendant_dirs = 0;
            tn.file_id_64 = 0;
            tn.flags = 0;
        });
    }

    if let Some(t) = dir_tracker
        && !tombstoned_dirs.is_empty()
    {
        t.cancel_subtree(node.parent_idx, &tombstoned_dirs, arena);
    }

    if extra_excluded_bytes > 0 {
        vsp.update_header(|h| {
            h.excluded_total_bytes = h.excluded_total_bytes.saturating_sub(extra_excluded_bytes);
        });
    }

    Some(removed_file_ids)
}
