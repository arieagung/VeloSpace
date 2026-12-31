//! Bruls-Huizing-van Wijk Squarified Treemap layout with sub-threshold pixel pruning
//! (`< 4.0 DIP^2`), `< 50 us` reverse-order hit-testing, and zoom breadcrumb resolution.

use velospace_core::ext_stats::{DEFAULT_EXT_COLOR_RGBA, ExtStatsManager};
use velospace_core::{ChunkedNodeArena, NO_NODE, VspSessionFile};

/// Minimum rectangle area (`DIP^2`) required for recursive subdivision.
/// Subtrees smaller than this threshold are emitted as a single aggregated block.
pub const PRUNE_MIN_AREA_DIP2: f32 = 4.0;

/// Maximum recursion/tree depth guard to prevent runaway traversal on corrupt graphs.
const MAX_LAYOUT_DEPTH: u16 = 256;

/// Single treemap rectangle emitted by `compute_squarified_treemap`.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct TreemapRect {
    pub node_idx: u32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub color_rgba: u32,
    pub depth: u16,
    pub is_leaf_or_pruned: bool,
    pub allocated_size: u64,
}

impl TreemapRect {
    #[inline]
    #[must_use]
    pub fn contains(&self, x_dip: f32, y_dip: f32) -> bool {
        x_dip >= self.x && x_dip < self.x + self.w && y_dip >= self.y && y_dip < self.y + self.h
    }
}

/// Cached Squarified Treemap layout state.
#[derive(Clone, Debug, Default)]
pub struct TreemapLayout {
    pub rects: Vec<TreemapRect>,
    pub zoom_root: u32,
    pub width_dip: f32,
    pub height_dip: f32,
    pub generation: u64,
}

impl TreemapLayout {
    #[must_use]
    pub fn new(zoom_root: u32) -> Self {
        Self {
            rects: Vec::new(),
            zoom_root,
            width_dip: 0.0,
            height_dip: 0.0,
            generation: 0,
        }
    }

    /// Scans cached rectangles in reverse paint order (`< 50 us`) and returns the innermost
    /// `node_idx` containing `(x_dip, y_dip)`.
    #[inline]
    #[must_use]
    pub fn hit_test(&self, x_dip: f32, y_dip: f32) -> Option<u32> {
        hit_test_rects(&self.rects, x_dip, y_dip)
    }
}

/// Scans `rects` in reverse paint order returning the innermost `node_idx` containing `(x_dip, y_dip)`.
#[inline]
#[must_use]
pub fn hit_test_rects(rects: &[TreemapRect], x_dip: f32, y_dip: f32) -> Option<u32> {
    if x_dip < 0.0 || y_dip < 0.0 || !x_dip.is_finite() || !y_dip.is_finite() {
        return None;
    }
    for rect in rects.iter().rev() {
        if rect.contains(x_dip, y_dip) {
            return Some(rect.node_idx);
        }
    }
    None
}

/// Returns the ancestor `NodeIndex` chain from `root_node_idx` down to `zoom_root` (inclusive).
#[must_use]
pub fn get_zoom_breadcrumbs(vsp: &VspSessionFile, zoom_root: u32) -> Vec<u32> {
    let _guard = vsp.tree_lock();
    let arena = vsp.node_arena();
    let root_idx = vsp.header().root_node_idx;
    if root_idx == NO_NODE || arena.get(root_idx).is_none() {
        return Vec::new();
    }
    let target = if zoom_root != NO_NODE && arena.get(zoom_root).is_some() {
        zoom_root
    } else {
        root_idx
    };

    let mut chain = Vec::with_capacity(16);
    let mut curr = target;
    let mut hops = 0usize;
    while curr != NO_NODE && hops < 4096 {
        chain.push(curr);
        if curr == root_idx {
            break;
        }
        let Some(node) = arena.get(curr) else {
            break;
        };
        curr = node.parent_idx;
        hops += 1;
    }
    chain.reverse();
    chain
}

#[derive(Copy, Clone)]
struct PendingNode {
    node_idx: u32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    depth: u16,
}

/// Computes a Bruls-Huizing-van Wijk Squarified Treemap directly from `vsp`'s `ChunkedNodeArena`
/// starting at `zoom_root` inside viewport `(width_dip, height_dip)`.
///
/// Skips excluded (`NODE_FLAG_IS_EXCLUDED | NODE_FLAG_ANCESTOR_EXCLUDED`) and zero-byte items,
/// and prunes recursive subdivision whenever a rectangle's area is `< 4.0 DIP^2`.
#[must_use]
pub fn compute_squarified_treemap(
    vsp: &VspSessionFile,
    ext_stats: &ExtStatsManager,
    zoom_root: u32,
    width_dip: f32,
    height_dip: f32,
) -> Vec<TreemapRect> {
    if !width_dip.is_finite()
        || !height_dip.is_finite()
        || width_dip <= 0.0
        || height_dip <= 0.0
    {
        return Vec::new();
    }

    let _guard = vsp.tree_lock();
    let arena = vsp.node_arena();
    let root_idx = vsp.header().root_node_idx;
    let start_idx = if zoom_root != NO_NODE && arena.get(zoom_root).is_some() {
        zoom_root
    } else {
        root_idx
    };

    if start_idx == NO_NODE {
        return Vec::new();
    }
    let Some(start_node) = arena.get(start_idx) else {
        return Vec::new();
    };
    if start_node.is_excluded() || start_node.allocated_size == 0 {
        return Vec::new();
    }

    let mut rects = Vec::with_capacity(1024);
    let mut stack = Vec::with_capacity(256);
    let mut children_buf: Vec<(u32, u64)> = Vec::with_capacity(128);
    let mut row_buf: Vec<(u32, u64, f64)> = Vec::with_capacity(32);

    stack.push(PendingNode {
        node_idx: start_idx,
        x: 0.0,
        y: 0.0,
        w: width_dip,
        h: height_dip,
        depth: 0,
    });

    while let Some(item) = stack.pop() {
        if item.w <= 0.0 || item.h <= 0.0 {
            continue;
        }
        let Some(node) = arena.get(item.node_idx) else {
            continue;
        };
        if node.is_excluded() || node.allocated_size == 0 {
            continue;
        }

        let area = item.w * item.h;
        let is_pruned_or_leaf = !node.is_dir()
            || node.first_child_idx == NO_NODE
            || area < PRUNE_MIN_AREA_DIP2
            || item.depth >= MAX_LAYOUT_DEPTH;

        if is_pruned_or_leaf {
            let color = representative_color(item.node_idx, arena, ext_stats);
            rects.push(TreemapRect {
                node_idx: item.node_idx,
                x: item.x,
                y: item.y,
                w: item.w,
                h: item.h,
                color_rgba: color,
                depth: item.depth,
                is_leaf_or_pruned: true,
                allocated_size: node.allocated_size,
            });
            continue;
        }

        // Collect active non-zero children.
        children_buf.clear();
        let mut total_child_bytes: u64 = 0;
        let mut child = node.first_child_idx;
        let mut hops = 0usize;
        while child != NO_NODE && hops < 2_000_000 {
            if let Some(cn) = arena.get(child) {
                if !cn.is_excluded() && cn.allocated_size > 0 {
                    children_buf.push((child, cn.allocated_size));
                    total_child_bytes = total_child_bytes.saturating_add(cn.allocated_size);
                }
                child = cn.next_sibling_idx;
            } else {
                break;
            }
            hops += 1;
        }

        if children_buf.is_empty() || total_child_bytes == 0 {
            let color = representative_color(item.node_idx, arena, ext_stats);
            rects.push(TreemapRect {
                node_idx: item.node_idx,
                x: item.x,
                y: item.y,
                w: item.w,
                h: item.h,
                color_rgba: color,
                depth: item.depth,
                is_leaf_or_pruned: true,
                allocated_size: node.allocated_size,
            });
            continue;
        }

        // Emit directory container rect (painted before its children).
        if item.depth > 0 {
            rects.push(TreemapRect {
                node_idx: item.node_idx,
                x: item.x,
                y: item.y,
                w: item.w,
                h: item.h,
                color_rgba: DEFAULT_EXT_COLOR_RGBA,
                depth: item.depth,
                is_leaf_or_pruned: false,
                allocated_size: node.allocated_size,
            });
        }

        // Sort descending by allocated_size (tie-break by node_idx for determinism).
        children_buf.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let stack_base = stack.len();
        squarify_children(
            &children_buf,
            total_child_bytes,
            item.x as f64,
            item.y as f64,
            item.w as f64,
            item.h as f64,
            item.depth.saturating_add(1),
            &mut row_buf,
            &mut stack,
        );
        // Reverse newly pushed children so the largest child is popped and painted in order.
        stack[stack_base..].reverse();
    }

    rects
}

#[allow(clippy::too_many_arguments)]
fn squarify_children(
    children: &[(u32, u64)],
    total_bytes: u64,
    mut rx: f64,
    mut ry: f64,
    mut rw: f64,
    mut rh: f64,
    child_depth: u16,
    row: &mut Vec<(u32, u64, f64)>,
    out_stack: &mut Vec<PendingNode>,
) {
    row.clear();
    let total_area = rw * rh;
    let total_bytes_f = total_bytes as f64;
    if total_area <= 0.0 || total_bytes_f <= 0.0 {
        return;
    }

    let area_scale = total_area / total_bytes_f;

    for &(c_idx, c_bytes) in children {
        let c_area = (c_bytes as f64) * area_scale;
        if c_area <= 0.0 {
            continue;
        }
        let side = rw.min(rh);
        if side <= 0.0 {
            break;
        }

        if row.is_empty() {
            row.push((c_idx, c_bytes, c_area));
            continue;
        }

        let cur_worst = worst_aspect_ratio(row, None, side);
        let new_worst = worst_aspect_ratio(row, Some(c_area), side);
        if new_worst <= cur_worst {
            row.push((c_idx, c_bytes, c_area));
        } else {
            layout_row(
                row,
                &mut rx,
                &mut ry,
                &mut rw,
                &mut rh,
                child_depth,
                out_stack,
            );
            row.clear();
            row.push((c_idx, c_bytes, c_area));
        }
    }

    if !row.is_empty() {
        layout_row(
            row,
            &mut rx,
            &mut ry,
            &mut rw,
            &mut rh,
            child_depth,
            out_stack,
        );
        row.clear();
    }
}

#[inline]
fn worst_aspect_ratio(row: &[(u32, u64, f64)], candidate_area: Option<f64>, side: f64) -> f64 {
    if side <= 0.0 || row.is_empty() {
        return f64::INFINITY;
    }
    let mut sum = 0.0f64;
    let mut r_max = 0.0f64;
    let mut r_min = f64::INFINITY;
    for &(_, _, area) in row {
        sum += area;
        if area > r_max {
            r_max = area;
        }
        if area < r_min {
            r_min = area;
        }
    }
    if let Some(cand) = candidate_area {
        sum += cand;
        if cand > r_max {
            r_max = cand;
        }
        if cand < r_min {
            r_min = cand;
        }
    }
    if sum <= 0.0 || r_min <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = sum * sum;
    let w2 = side * side;
    (w2 * r_max / s2).max(s2 / (w2 * r_min))
}

fn layout_row(
    row: &[(u32, u64, f64)],
    rx: &mut f64,
    ry: &mut f64,
    rw: &mut f64,
    rh: &mut f64,
    depth: u16,
    out_stack: &mut Vec<PendingNode>,
) {
    let sum_area: f64 = row.iter().map(|&(_, _, a)| a).sum();
    if sum_area <= 0.0 || *rw <= 0.0 || *rh <= 0.0 {
        return;
    }

    if *rw >= *rh {
        // Shorter side is `rh`: lay out a vertical column of width `col_w` along the left edge.
        let col_w = (sum_area / *rh).min(*rw);
        let mut cur_y = *ry;
        let end_y = *ry + *rh;
        for (i, &(node_idx, _, area)) in row.iter().enumerate() {
            let item_h = if i + 1 == row.len() {
                (end_y - cur_y).max(0.0)
            } else {
                (area / col_w).min((end_y - cur_y).max(0.0))
            };
            if col_w > 0.0 && item_h > 0.0 {
                out_stack.push(PendingNode {
                    node_idx,
                    x: *rx as f32,
                    y: cur_y as f32,
                    w: col_w as f32,
                    h: item_h as f32,
                    depth,
                });
            }
            cur_y += item_h;
        }
        *rx += col_w;
        *rw = (*rw - col_w).max(0.0);
    } else {
        // Shorter side is `rw`: lay out a horizontal strip of height `row_h` along the top edge.
        let row_h = (sum_area / *rw).min(*rh);
        let mut cur_x = *rx;
        let end_x = *rx + *rw;
        for (i, &(node_idx, _, area)) in row.iter().enumerate() {
            let item_w = if i + 1 == row.len() {
                (end_x - cur_x).max(0.0)
            } else {
                (area / row_h).min((end_x - cur_x).max(0.0))
            };
            if item_w > 0.0 && row_h > 0.0 {
                out_stack.push(PendingNode {
                    node_idx,
                    x: cur_x as f32,
                    y: *ry as f32,
                    w: item_w as f32,
                    h: row_h as f32,
                    depth,
                });
            }
            cur_x += item_w;
        }
        *ry += row_h;
        *rh = (*rh - row_h).max(0.0);
    }
}

/// Resolves a representative RGBA color for `node_idx` (for files: extension color; for pruned
/// directories: the dominant/largest descendant's extension color, falling back to slate).
fn representative_color(
    node_idx: u32,
    arena: &ChunkedNodeArena,
    ext_stats: &ExtStatsManager,
) -> u32 {
    let mut curr = node_idx;
    for _ in 0..6 {
        let Some(n) = arena.get(curr) else {
            break;
        };
        if !n.is_dir() {
            return ext_stats.color_for_ext_id(n.ext_id);
        }
        let mut best_child = NO_NODE;
        let mut best_size = 0u64;
        let mut c = n.first_child_idx;
        let mut hops = 0usize;
        while c != NO_NODE && hops < 512 {
            let Some(cn) = arena.get(c) else {
                break;
            };
            if !cn.is_excluded() && cn.allocated_size > best_size {
                best_size = cn.allocated_size;
                best_child = c;
            }
            c = cn.next_sibling_idx;
            hops += 1;
        }
        if best_child == NO_NODE {
            break;
        }
        curr = best_child;
    }
    DEFAULT_EXT_COLOR_RGBA
}
