//! Milestone 5 Gate Verification Tests for `velospace-render-d2d`:
//! - Bruls-Huizing-van Wijk Squarified Treemap layout bounds & exclusion/zero-byte skipping
//! - Sub-threshold pixel pruning (`< 4.0 DIP^2`)
//! - `< 50 us` reverse-order hit-testing & zoom breadcrumb resolution
//! - Headless Direct2D 1.3 / DirectWrite cushion rendering (`< 2 ms` release frame time)

use core::sync::atomic::{AtomicU64, Ordering};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use velospace_core::engine_dir::ExtRecorder;
use velospace_core::ext_stats::ExtStatsManager;
use velospace_core::{
    FileNode, NODE_FLAG_ANCESTOR_EXCLUDED, NODE_FLAG_DIR_SCANNED, NODE_FLAG_IS_DIR,
    NODE_FLAG_IS_EXCLUDED, NO_NODE, VspSessionFile,
};
use velospace_render_d2d::{
    PRUNE_MIN_AREA_DIP2, TreemapLayout, TreemapRenderer, compute_squarified_treemap,
    get_zoom_breadcrumbs, hit_test_rects,
};

static NEXT_D2D_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempD2dDir {
    path: PathBuf,
}

impl TempD2dDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = NEXT_D2D_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("velospace_d2d_{prefix}_{pid}_{seq}_{nanos}"));
        std::fs::create_dir_all(&path).expect("create temp d2d dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempD2dDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn alloc_dir(vsp: &VspSessionFile, parent_idx: u32, name: &str, alloc_size: u64) -> u32 {
    let off = vsp.alloc_str(name).unwrap();
    let mut node = FileNode::new_empty();
    node.parent_idx = parent_idx;
    node.name_offset = off;
    node.name_len = name.len() as u16;
    node.allocated_size = alloc_size;
    node.logical_size = alloc_size;
    node.flags = NODE_FLAG_IS_DIR | NODE_FLAG_DIR_SCANNED;
    let idx = vsp.alloc_node(node).unwrap();
    if parent_idx != NO_NODE {
        let guard = vsp.tree_lock();
        let old_first = vsp
            .node_arena()
            .with_node_mut(parent_idx, &guard, |p| {
                let old = p.first_child_idx;
                p.first_child_idx = idx;
                p.descendant_dirs = p.descendant_dirs.saturating_add(1);
                old
            })
            .unwrap();
        vsp.node_arena().with_node_mut(idx, &guard, |n| {
            n.next_sibling_idx = old_first;
        });
    }
    idx
}

fn alloc_file(
    vsp: &VspSessionFile,
    ext_stats: &ExtStatsManager,
    parent_idx: u32,
    name: &str,
    alloc_size: u64,
    extra_flags: u32,
) -> u32 {
    let off = vsp.alloc_str(name).unwrap();
    let ext_id = ext_stats.intern_and_record(name.as_bytes(), alloc_size, alloc_size);
    let mut node = FileNode::new_empty();
    node.parent_idx = parent_idx;
    node.name_offset = off;
    node.name_len = name.len() as u16;
    node.ext_id = ext_id;
    node.allocated_size = alloc_size;
    node.logical_size = alloc_size;
    node.flags = extra_flags;
    let idx = vsp.alloc_node(node).unwrap();
    let guard = vsp.tree_lock();
    let old_first = vsp
        .node_arena()
        .with_node_mut(parent_idx, &guard, |p| {
            let old = p.first_child_idx;
            p.first_child_idx = idx;
            p.descendant_files = p.descendant_files.saturating_add(1);
            old
        })
        .unwrap();
    vsp.node_arena().with_node_mut(idx, &guard, |n| {
        n.next_sibling_idx = old_first;
    });
    idx
}

/// Builds a rich multi-level synthetic tree containing:
/// - Large directories and files (`100 MB` video, `40 MB` VHDX, `20 MB` ISO)
/// - `tiny_dir` (`100 KB` total across 500 x 200B files -> `< 4.0 DIP^2` in 800x600 viewport!)
/// - Excluded directory (`excluded_dir` with `NODE_FLAG_IS_EXCLUDED`) & zero-byte file (`empty.dat`)
fn build_synthetic_treemap_vsp(
    dir: &Path,
) -> (VspSessionFile, ExtStatsManager, u32, u32, u32, u32, u32) {
    let vsp_path = dir.join("treemap.vsp");
    let vsp = VspSessionFile::create_new(&vsp_path, r"C:\TreemapTest", 0x1111_2222).unwrap();
    let ext_stats = ExtStatsManager::new();

    const BIG_VID: u64 = 100 * 1024 * 1024;
    const VHDX_SZ: u64 = 40 * 1024 * 1024;
    const ISO_SZ: u64 = 20 * 1024 * 1024;
    const TINY_FILE_SZ: u64 = 200;
    const TINY_COUNT: usize = 500;
    const TINY_DIR_TOTAL: u64 = TINY_FILE_SZ * (TINY_COUNT as u64); // 100,000 B (< 0.06% of 160 MB -> < 300 DIP^2? Wait: 100KB / 160MB * 480000 = 300 -> make big = 20 GB so tiny_dir < 4 DIP^2!)

    // Scale big files so `tiny_dir` (100 KB) occupies < 4.0 DIP^2 inside 800x600 (480,000 DIP^2):
    // 100,000 / 20,000,000,000 * 480,000 = 2.4 DIP^2 < 4.0 DIP^2!
    let scale = 128u64;
    let total_active = (BIG_VID + VHDX_SZ + ISO_SZ) * scale + TINY_DIR_TOTAL;

    let root = alloc_dir(&vsp, NO_NODE, r"C:\TreemapTest", total_active);
    vsp.update_header(|h| {
        h.root_node_idx = root;
    });
    vsp.flush_and_commit().unwrap();

    let media_dir = alloc_dir(&vsp, root, "Media", (BIG_VID + ISO_SZ) * scale);
    let movie_idx = alloc_file(&vsp, &ext_stats, media_dir, "movie_4k.mkv", BIG_VID * scale, 0);
    let _iso_idx = alloc_file(&vsp, &ext_stats, media_dir, "win11.iso", ISO_SZ * scale, 0);
    let _empty_idx = alloc_file(&vsp, &ext_stats, media_dir, "zero_bytes.dat", 0, 0);

    let vm_dir = alloc_dir(&vsp, root, "VirtualMachines", VHDX_SZ * scale);
    let _vhdx_idx = alloc_file(&vsp, &ext_stats, vm_dir, "dev.vhdx", VHDX_SZ * scale, 0);

    let tiny_dir = alloc_dir(&vsp, root, "tiny_dir", TINY_DIR_TOTAL);
    let mut first_tiny_child = NO_NODE;
    for i in 0..TINY_COUNT {
        let idx = alloc_file(
            &vsp,
            &ext_stats,
            tiny_dir,
            &format!("t_{i:03}.log"),
            TINY_FILE_SZ,
            0,
        );
        if i == 0 {
            first_tiny_child = idx;
        }
    }

    // Excluded subtree & file MUST never be emitted in treemap rects.
    let excl_dir = alloc_dir(&vsp, root, "excluded_dir", 50 * 1024 * 1024);
    {
        let guard = vsp.tree_lock();
        vsp.node_arena().with_node_mut(excl_dir, &guard, |n| {
            n.flags |= NODE_FLAG_IS_EXCLUDED;
        });
    }
    let excl_child = alloc_file(
        &vsp,
        &ext_stats,
        excl_dir,
        "hidden.bin",
        50 * 1024 * 1024,
        NODE_FLAG_ANCESTOR_EXCLUDED,
    );

    assert_ne!(first_tiny_child, NO_NODE);
    (
        vsp,
        ext_stats,
        root,
        media_dir,
        movie_idx,
        tiny_dir,
        excl_child,
    )
}

#[test]
fn squarified_layout_bounds_pruning_breadcrumbs_and_hit_test() {
    let temp = TempD2dDir::new("layout");
    let (vsp, ext_stats, root, media_dir, movie_idx, tiny_dir, excl_child) =
        build_synthetic_treemap_vsp(temp.path());

    const W: f32 = 800.0;
    const H: f32 = 600.0;

    let rects = compute_squarified_treemap(&vsp, &ext_stats, root, W, H);
    assert!(!rects.is_empty());

    // 1. Bounds check & zero excluded/zero-byte node emission.
    let mut leaf_area_sum = 0.0f64;
    let mut saw_tiny_dir = false;
    let mut tiny_children_emitted = 0usize;

    for r in &rects {
        assert!(r.x >= -1e-3 && r.y >= -1e-3, "negative origin: {r:?}");
        assert!(r.w > 0.0 && r.h > 0.0, "non-positive size: {r:?}");
        assert!(r.x + r.w <= W + 1e-2, "exceeded viewport width: {r:?}");
        assert!(r.y + r.h <= H + 1e-2, "exceeded viewport height: {r:?}");
        assert!(r.allocated_size > 0, "zero-byte node emitted: {r:?}");
        assert_ne!(r.node_idx, excl_child, "excluded child emitted");

        let node = vsp.node_arena().read_node(r.node_idx).unwrap();
        assert!(!node.is_excluded(), "excluded node emitted: {r:?}");

        if r.node_idx == tiny_dir {
            saw_tiny_dir = true;
            assert!(
                r.is_leaf_or_pruned,
                "tiny_dir (< {PRUNE_MIN_AREA_DIP2} DIP^2) must be pruned into single leaf block"
            );
            assert!(r.w * r.h < PRUNE_MIN_AREA_DIP2);
        }
        if node.parent_idx == tiny_dir {
            tiny_children_emitted += 1;
        }
        if r.is_leaf_or_pruned {
            leaf_area_sum += f64::from(r.w) * f64::from(r.h);
        }
    }

    assert!(saw_tiny_dir, "tiny_dir should appear as pruned block");
    assert_eq!(
        tiny_children_emitted, 0,
        "sub-threshold tiny_dir children must NOT be emitted"
    );
    assert!(
        (leaf_area_sum - f64::from(W * H)).abs() < 2.0,
        "leaf area sum ({leaf_area_sum}) should cover viewport ({})",
        W * H
    );

    // 2. Hit-test accuracy & < 50 us average latency across 2,000 queries.
    let layout = TreemapLayout {
        rects: rects.clone(),
        zoom_root: root,
        width_dip: W,
        height_dip: H,
        generation: 1,
    };

    // Outside viewport returns None.
    assert_eq!(layout.hit_test(-1.0, 10.0), None);
    assert_eq!(layout.hit_test(W + 5.0, 10.0), None);

    // Sample inside the `movie_4k.mkv` rect (innermost leaf wins over `Media` container).
    let movie_rect = rects.iter().find(|r| r.node_idx == movie_idx).unwrap();
    let hit = layout.hit_test(
        movie_rect.x + movie_rect.w * 0.5,
        movie_rect.y + movie_rect.h * 0.5,
    );
    assert_eq!(hit, Some(movie_idx));

    const QUERIES: usize = 2_000;
    let t_ht = Instant::now();
    let mut hits = 0usize;
    for i in 0..QUERIES {
        let px = ((i * 73) % 799) as f32 + 0.5;
        let py = ((i * 137) % 599) as f32 + 0.5;
        if hit_test_rects(&rects, px, py).is_some() {
            hits += 1;
        }
    }
    let avg_us = t_ht.elapsed().as_secs_f64() * 1_000_000.0 / (QUERIES as f64);
    eprintln!("[M5 Gate] Hit-test average over {QUERIES} queries: {avg_us:.2} us (hits={hits})");
    assert!(avg_us < 50.0, "hit_test avg {avg_us:.2} us >= 50 us");

    // 3. Zoom breadcrumbs accuracy.
    let crumbs = get_zoom_breadcrumbs(&vsp, movie_idx);
    assert_eq!(crumbs, vec![root, media_dir, movie_idx]);
    assert_eq!(get_zoom_breadcrumbs(&vsp, root), vec![root]);
}

#[test]
fn headless_d2d_cushion_render_and_zoom_lifecycle() {
    let temp = TempD2dDir::new("headless_d2d");
    let (vsp, ext_stats, root, media_dir, movie_idx, _tiny_dir, _excl_child) =
        build_synthetic_treemap_vsp(temp.path());

    let renderer = TreemapRenderer::new(root);
    renderer
        .init_headless(1280.0, 720.0, 1.5)
        .expect("init_headless D2D1.3/WARP");

    // Warm up layout cache + D2D pipeline.
    renderer
        .render_frame(&vsp, &ext_stats, 1, movie_idx, media_dir)
        .expect("warmup render_frame");

    // Measure steady-state frame render time over 20 frames.
    const FRAMES: usize = 20;
    let t_render = Instant::now();
    for _ in 0..FRAMES {
        renderer
            .render_frame(&vsp, &ext_stats, 1, movie_idx, media_dir)
            .expect("steady-state render_frame");
    }
    let avg_frame_ms = t_render.elapsed().as_secs_f64() * 1000.0 / (FRAMES as f64);
    eprintln!("[M5 Gate] Headless D2D cushion render_frame avg (1280x720@1.5x): {avg_frame_ms:.3} ms");
    let max_frame_ms = if cfg!(debug_assertions) { 25.0 } else { 2.0 };
    assert!(
        avg_frame_ms < max_frame_ms,
        "avg D2D render_frame {avg_frame_ms:.3} ms exceeded {max_frame_ms:.1} ms"
    );

    // Resize, zoom into `media_dir`, verify breadcrumbs & hit-test, then reset zoom to root.
    renderer.resize(1024.0, 640.0, 1.0).expect("resize");
    renderer
        .set_zoom_root(&vsp, &ext_stats, 1, media_dir)
        .expect("zoom into media_dir");
    assert_eq!(renderer.zoom_root(), media_dir);
    assert_eq!(renderer.get_zoom_breadcrumbs(&vsp), vec![root, media_dir]);
    renderer
        .render_frame(&vsp, &ext_stats, 1, NO_NODE, NO_NODE)
        .expect("render zoomed frame");

    let hit = renderer.hit_test(100.0, 100.0);
    assert!(hit.is_some());

    // Zooming on a file node should resolve to its parent directory (`media_dir`).
    renderer
        .set_zoom_root(&vsp, &ext_stats, 1, movie_idx)
        .expect("zoom on file resolves to parent dir");
    assert_eq!(renderer.zoom_root(), media_dir);
    assert_eq!(renderer.get_zoom_breadcrumbs(&vsp), vec![root, media_dir]);

    renderer
        .set_zoom_root(&vsp, &ext_stats, 1, NO_NODE)
        .expect("reset zoom to root");
    assert_eq!(renderer.zoom_root(), root);
}
