//! Interned file extension table, RGBA color palette, and thread-safe size/count breakdown.
//!
//! Zero heap allocations on the hot scan path for already-seen extensions.

use core::cmp::Reverse;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::{
    NODE_FLAG_IS_HARDLINK_EXTRA, NODE_FLAG_PLACEHOLDER, NO_NODE, VspSessionFile,
    engine_dir::ExtRecorder,
};

/// Neutral slate RGBA color for directories and extensionless files (`ext_id == 0`).
pub const DEFAULT_EXT_COLOR_RGBA: u32 = 0x7A84_90FF;

/// Curated 24-color Windows 11 Fluent Data Visualization palette (`0xRRGGBBAA`)
/// tuned for balanced luminance, 2D cushion shading, and crisp label contrast.
const EXT_PALETTE_RGBA: [u32; 24] = [
    0x2B7C_D3FF, // Fluent Ocean Blue
    0x1F9E_89FF, // Fluent Jade Teal
    0xD977_06FF, // Warm Amber
    0x6366_F1FF, // Soft Indigo
    0x0EA5_E9FF, // Sky Cerulean
    0x10B9_81FF, // Sage Emerald
    0xE06C_4DFF, // Terracotta Coral
    0x8B5C_F6FF, // Muted Amethyst
    0x3B82_F6FF, // Royal Azure
    0x14B8_A6FF, // Seafoam Teal
    0xF59E_0BFF, // Golden Ochre
    0xEC48_99FF, // Muted Rose
    0x6474_8BFF, // Cool Slate
    0x22C5_5EFF, // Fresh Meadow
    0x0284_C7FF, // Deep Pacific
    0xEA58_0CFF, // Burnt Tangerine
    0x7C3A_EDFF, // Deep Violet
    0x0D94_88FF, // Forest Cyan
    0xCA8A_04FF, // Bronze Gold
    0xDB27_77FF, // Berry Rose
    0x4F46_E5FF, // Cobalt Iris
    0x0596_69FF, // Pine Green
    0xDC26_26FF, // Carmine Red
    0x4755_69FF, // Graphite Slate
];

/// Extension summary entry matching `VsExtStatDto` fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtStatEntry {
    pub ext_id: u16,
    pub color_rgba: u32,
    pub total_allocated_bytes: u64,
    pub total_logical_bytes: u64,
    pub file_count: u64,
    pub ext_name: String,
}

/// Single file entry returned by `ExtStatsManager::query_files_by_ext`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtFileEntry {
    pub node_idx: u32,
    pub allocated_size: u64,
    pub logical_size: u64,
    pub mtime_unix_sec: i64,
    pub flags: u32,
    pub name: String,
    pub full_path: String,
}

/// Response payload returned by `ExtStatsManager::query_files_by_ext`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExtFilesResponse {
    pub ext_id: u16,
    pub ext_name: String,
    pub total_count: u64,
    pub files: Vec<ExtFileEntry>,
}

struct ExtSlot {
    ext_name: String,
    color_rgba: u32,
    allocated_bytes: AtomicU64,
    logical_bytes: AtomicU64,
    file_count: AtomicU64,
}

impl ExtSlot {
    fn new(ext_name: String, color_rgba: u32) -> Self {
        Self {
            ext_name,
            color_rgba,
            allocated_bytes: AtomicU64::new(0),
            logical_bytes: AtomicU64::new(0),
            file_count: AtomicU64::new(0),
        }
    }

    fn reset_counters(&self) {
        self.allocated_bytes.store(0, Ordering::Release);
        self.logical_bytes.store(0, Ordering::Release);
        self.file_count.store(0, Ordering::Release);
    }

    fn add(&self, allocated_size: u64, logical_size: u64) {
        self.allocated_bytes
            .fetch_add(allocated_size, Ordering::Relaxed);
        self.logical_bytes
            .fetch_add(logical_size, Ordering::Relaxed);
        self.file_count.fetch_add(1, Ordering::Relaxed);
    }
}

struct ExtTable {
    entries: Vec<Arc<ExtSlot>>,
    by_name: HashMap<Box<str>, u16>,
}

impl ExtTable {
    fn new() -> Self {
        let root_slot = Arc::new(ExtSlot::new(String::new(), DEFAULT_EXT_COLOR_RGBA));
        Self {
            entries: vec![root_slot],
            by_name: HashMap::new(),
        }
    }
}

/// Thread-safe interned extension statistics recorder & query manager.
pub struct ExtStatsManager {
    table: RwLock<ExtTable>,
    dirty: AtomicBool,
}

impl Default for ExtStatsManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtStatsManager {
    /// Creates a clean `ExtStatsManager` (`ext_id = 0` reserved for directories/no-extension).
    #[must_use]
    pub fn new() -> Self {
        Self {
            table: RwLock::new(ExtTable::new()),
            dirty: AtomicBool::new(false),
        }
    }

    /// Creates an `ExtStatsManager` marked dirty so the next query reconciles from `NodeArena`.
    #[must_use]
    pub fn new_dirty() -> Self {
        Self {
            table: RwLock::new(ExtTable::new()),
            dirty: AtomicBool::new(true),
        }
    }

    /// Marks the accumulated counters stale (e.g. after live exclusion, un-exclude, USN delta, or delete).
    #[inline]
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    /// Returns `true` if extension stats need recomputation from the active tree.
    #[inline]
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// Returns the RGBA color (`0xRRGGBBAA`) assigned to `ext_id` (or `DEFAULT_EXT_COLOR_RGBA` if unknown).
    #[must_use]
    pub fn color_for_ext_id(&self, ext_id: u16) -> u32 {
        let table = self.table.read();
        table
            .entries
            .get(ext_id as usize)
            .map_or(DEFAULT_EXT_COLOR_RGBA, |slot| slot.color_rgba)
    }

    /// Interns the extension of `name_utf8` without recording file counts/bytes.
    #[must_use]
    pub fn intern_only(&self, name_utf8: &[u8]) -> u16 {
        let mut stack_buf = [0u8; 64];
        let Some(ext_str) = extract_ext_lower_stack(name_utf8, &mut stack_buf) else {
            return 0;
        };
        {
            let table = self.table.read();
            if let Some(&id) = table.by_name.get(ext_str) {
                return id;
            }
        }
        let mut table = self.table.write();
        if let Some(&id) = table.by_name.get(ext_str) {
            return id;
        }
        if table.entries.len() >= u16::MAX as usize {
            return 0;
        }
        let new_id = table.entries.len() as u16;
        let color = palette_color_for_ext(new_id, ext_str);
        let owned: Box<str> = ext_str.into();
        table
            .entries
            .push(Arc::new(ExtSlot::new(ext_str.to_owned(), color)));
        table.by_name.insert(owned, new_id);
        new_id
    }

    /// Recomputes active extension statistics by traversing active (non-excluded) nodes in
    /// `vsp`'s `NodeArena` under `tree_mutex`, updating `FileNode::ext_id` if needed.
    pub fn recompute_from_arena(&self, vsp: &VspSessionFile) {
        let guard = vsp.tree_lock();
        let arena = vsp.node_arena();
        let pool = vsp.string_pool();
        let root_idx = vsp.header().root_node_idx;
        let node_count = arena.node_count();

        if root_idx == NO_NODE || node_count == 0 || arena.get(root_idx).is_none() {
            let table = self.table.read();
            for slot in &table.entries {
                slot.reset_counters();
            }
            self.dirty.store(false, Ordering::Release);
            return;
        }

        // Reset all existing slot counters first.
        {
            let table = self.table.read();
            for slot in &table.entries {
                slot.reset_counters();
            }
        }

        let mut visited = vec![false; node_count as usize];
        let mut stack = Vec::with_capacity(1024);
        stack.push(root_idx);
        if (root_idx as usize) < visited.len() {
            visited[root_idx as usize] = true;
        }

        while let Some(idx) = stack.pop() {
            let Some(node) = arena.read_node(idx) else {
                continue;
            };
            if node.is_excluded() {
                continue;
            }
            if node.is_dir() {
                let mut child = node.first_child_idx;
                while child != NO_NODE {
                    let c_usize = child as usize;
                    if c_usize >= visited.len() || visited[c_usize] {
                        break;
                    }
                    visited[c_usize] = true;
                    stack.push(child);
                    child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
                }
            } else if (node.flags & NODE_FLAG_PLACEHOLDER) == 0 {
                let name_bytes = pool
                    .get_bytes(node.name_offset, node.name_len)
                    .unwrap_or(&[]);
                let alloc = if (node.flags & NODE_FLAG_IS_HARDLINK_EXTRA) != 0 {
                    0
                } else {
                    node.allocated_size
                };
                let ext_id = self.intern_and_record(name_bytes, alloc, node.logical_size);
                if node.ext_id != ext_id {
                    arena.with_node_mut(idx, &guard, |n| {
                        n.ext_id = ext_id;
                    });
                }
            }
        }

        self.dirty.store(false, Ordering::Release);
    }

    /// Returns the top `max_count` extensions sorted by `total_allocated_bytes` descending,
    /// reconciling from `vsp` first if marked dirty.
    #[must_use]
    pub fn get_top_stats(&self, vsp: &VspSessionFile, max_count: usize) -> Vec<ExtStatEntry> {
        if self.is_dirty() {
            self.recompute_from_arena(vsp);
        }
        let table = self.table.read();
        let mut out: Vec<ExtStatEntry> = table
            .entries
            .iter()
            .enumerate()
            .skip(1) // Skip `ext_id == 0` (directories / no-extension)
            .filter_map(|(idx, slot)| {
                let count = slot.file_count.load(Ordering::Relaxed);
                if count == 0 {
                    return None;
                }
                Some(ExtStatEntry {
                    ext_id: idx as u16,
                    color_rgba: slot.color_rgba,
                    total_allocated_bytes: slot.allocated_bytes.load(Ordering::Relaxed),
                    total_logical_bytes: slot.logical_bytes.load(Ordering::Relaxed),
                    file_count: count,
                    ext_name: slot.ext_name.clone(),
                })
            })
            .collect();

        out.sort_by(|a, b| {
            b.total_allocated_bytes
                .cmp(&a.total_allocated_bytes)
                .then_with(|| b.total_logical_bytes.cmp(&a.total_logical_bytes))
                .then_with(|| b.file_count.cmp(&a.file_count))
                .then_with(|| a.ext_id.cmp(&b.ext_id))
        });

        if out.len() > max_count {
            out.truncate(max_count);
        }
        out
    }

    /// Returns up to `max_count` active files matching `ext_id` sorted by `allocated_size`
    /// descending, together with the total matching active file count.
    #[must_use]
    pub fn query_files_by_ext(
        &self,
        vsp: &VspSessionFile,
        ext_id: u16,
        max_count: usize,
    ) -> ExtFilesResponse {
        if ext_id == 0 || max_count == 0 {
            return ExtFilesResponse {
                ext_id,
                ext_name: String::new(),
                total_count: 0,
                files: Vec::new(),
            };
        }

        if self.is_dirty() {
            self.recompute_from_arena(vsp);
        }

        let ext_name = {
            let table = self.table.read();
            table
                .entries
                .get(ext_id as usize)
                .map(|slot| slot.ext_name.clone())
                .unwrap_or_default()
        };

        let _guard = vsp.tree_lock();
        let arena = vsp.node_arena();
        let pool = vsp.string_pool();
        let root_idx = vsp.header().root_node_idx;
        let node_count = arena.node_count();

        if root_idx == NO_NODE || node_count == 0 || arena.get(root_idx).is_none() {
            return ExtFilesResponse {
                ext_id,
                ext_name,
                total_count: 0,
                files: Vec::new(),
            };
        }

        let mut visited = vec![false; node_count as usize];
        let mut stack = Vec::with_capacity(1024);
        stack.push(root_idx);
        if (root_idx as usize) < visited.len() {
            visited[root_idx as usize] = true;
        }

        let mut total_count = 0u64;
        let mut heap: BinaryHeap<Reverse<(u64, u64, Reverse<u32>)>> =
            BinaryHeap::with_capacity(max_count.min(4096) + 1);

        while let Some(idx) = stack.pop() {
            let Some(node) = arena.read_node(idx) else {
                continue;
            };
            if node.is_excluded() {
                continue;
            }
            if node.is_dir() {
                let mut child = node.first_child_idx;
                while child != NO_NODE {
                    let c_usize = child as usize;
                    if c_usize >= visited.len() || visited[c_usize] {
                        break;
                    }
                    visited[c_usize] = true;
                    stack.push(child);
                    child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
                }
            } else if (node.flags & NODE_FLAG_PLACEHOLDER) == 0 && node.ext_id == ext_id {
                total_count = total_count.saturating_add(1);
                let alloc = if (node.flags & NODE_FLAG_IS_HARDLINK_EXTRA) != 0 {
                    0
                } else {
                    node.allocated_size
                };
                let candidate = Reverse((alloc, node.logical_size, Reverse(idx)));
                if heap.len() < max_count {
                    heap.push(candidate);
                } else if let Some(top) = heap.peek()
                    && candidate.0 > top.0
                {
                    heap.pop();
                    heap.push(candidate);
                }
            }
        }

        let mut top_items: Vec<(u64, u64, u32)> = heap
            .into_iter()
            .map(|Reverse((alloc, logical, Reverse(idx)))| (alloc, logical, idx))
            .collect();
        top_items.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        let mut files = Vec::with_capacity(top_items.len());
        for (alloc, _logical, idx) in top_items {
            let Some(node) = arena.read_node(idx) else {
                continue;
            };
            let name = pool
                .get_str(node.name_offset, node.name_len)
                .unwrap_or("")
                .to_owned();
            let full_path =
                crate::flat_projection::node_get_full_path(vsp, idx).unwrap_or_else(|| name.clone());
            files.push(ExtFileEntry {
                node_idx: idx,
                allocated_size: alloc,
                logical_size: node.logical_size,
                mtime_unix_sec: node.mtime_unix_sec,
                flags: node.flags,
                name,
                full_path,
            });
        }

        ExtFilesResponse {
            ext_id,
            ext_name,
            total_count,
            files,
        }
    }
}

impl ExtRecorder for ExtStatsManager {
    fn intern_and_record(&self, name_utf8: &[u8], allocated_size: u64, logical_size: u64) -> u16 {
        let mut stack_buf = [0u8; 64];
        let Some(ext_str) = extract_ext_lower_stack(name_utf8, &mut stack_buf) else {
            return 0;
        };

        // Fast read-lock lookup with zero heap allocations.
        {
            let table = self.table.read();
            if let Some(&id) = table.by_name.get(ext_str) {
                if let Some(slot) = table.entries.get(id as usize) {
                    slot.add(allocated_size, logical_size);
                }
                return id;
            }
        }

        // Slow path: register unseen extension.
        let mut table = self.table.write();
        if let Some(&id) = table.by_name.get(ext_str) {
            if let Some(slot) = table.entries.get(id as usize) {
                slot.add(allocated_size, logical_size);
            }
            return id;
        }

        if table.entries.len() >= u16::MAX as usize {
            return 0;
        }
        let new_id = table.entries.len() as u16;
        let color = palette_color_for_ext(new_id, ext_str);
        let slot = Arc::new(ExtSlot::new(ext_str.to_owned(), color));
        slot.add(allocated_size, logical_size);
        let owned: Box<str> = ext_str.into();
        table.entries.push(slot);
        table.by_name.insert(owned, new_id);
        new_id
    }
}

fn palette_color_for_ext(ext_id: u16, ext_lower: &str) -> u32 {
    if ext_id == 0 || ext_lower.is_empty() {
        return DEFAULT_EXT_COLOR_RGBA;
    }
    let idx = (ext_id as usize - 1) % EXT_PALETTE_RGBA.len();
    EXT_PALETTE_RGBA[idx]
}

/// Extracts a lowercase extension with leading dot (e.g. `".vhdx"`) into `buf` without heap
/// allocations. Returns `None` if there is no extension or it contains non-ASCII/oversize bytes.
fn extract_ext_lower_stack<'a>(name_utf8: &[u8], buf: &'a mut [u8; 64]) -> Option<&'a str> {
    let dot_pos = name_utf8.iter().rposition(|&b| b == b'.')?;
    if dot_pos == 0 || dot_pos + 1 >= name_utf8.len() {
        return None;
    }
    let ext_bytes = &name_utf8[dot_pos..];
    if ext_bytes.len() > buf.len() || ext_bytes.iter().any(|&b| !b.is_ascii()) {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(ext_bytes.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    core::str::from_utf8(&buf[..ext_bytes.len()]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_interning_and_palette_assignment() {
        let mgr = ExtStatsManager::new();
        let id1 = mgr.intern_and_record(b"Disk.VHDX", 4096, 1024);
        let id2 = mgr.intern_and_record(b"other.vhdx", 8192, 2048);
        let id3 = mgr.intern_and_record(b"README", 512, 512);
        let id4 = mgr.intern_and_record(b"kernel.dll", 16384, 16000);

        assert_ne!(id1, 0);
        assert_eq!(id1, id2);
        assert_eq!(id3, 0);
        assert_ne!(id4, 0);
        assert_ne!(id4, id1);
        assert_eq!(mgr.color_for_ext_id(0), DEFAULT_EXT_COLOR_RGBA);
        assert_ne!(mgr.color_for_ext_id(id1), DEFAULT_EXT_COLOR_RGBA);
    }
}
