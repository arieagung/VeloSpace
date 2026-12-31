//! VeloSpace Direct2D KPI #8 Benchmark (`cargo bench -p velospace-render-d2d --bench treemap_kpi_bench`)
//!
//! Measures PRD §9 KPI #8:
//! - Direct2D Squarified Cushion Treemap Frame Render (`< 2 ms`)
//! - Hit-test latency (`< 50 us`)

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use velospace_core::engine_dir::ExtRecorder;
use velospace_core::ext_stats::ExtStatsManager;
use velospace_core::{FileNode, NODE_FLAG_DIR_SCANNED, NODE_FLAG_IS_DIR, NO_NODE, VspSessionFile};
use velospace_render_d2d::TreemapRenderer;

fn main() {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp_dir = std::env::temp_dir().join(format!("velospace_d2d_bench_{pid}_{nanos}"));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let vsp_path = temp_dir.join("bench_treemap.vsp");

    let vsp = VspSessionFile::create_new(&vsp_path, r"C:\BenchD2d", 0xABCD).unwrap();
    let ext_stats = ExtStatsManager::new();

    const DIRS: usize = 20;
    const FILES_PER_DIR: usize = 50;
    let total_bytes = (DIRS * FILES_PER_DIR) as u64 * 65_536;

    let root_off = vsp.alloc_str(r"C:\BenchD2d").unwrap();
    let mut root_node = FileNode::new_empty();
    root_node.name_offset = root_off;
    root_node.name_len = r"C:\BenchD2d".len() as u16;
    root_node.allocated_size = total_bytes;
    root_node.logical_size = total_bytes;
    root_node.flags = NODE_FLAG_IS_DIR | NODE_FLAG_DIR_SCANNED;
    let root = vsp.alloc_node(root_node).unwrap();
    vsp.update_header(|h| {
        h.root_node_idx = root;
    });

    for d in 0..DIRS {
        let d_name = format!("folder_{d:02}");
        let d_off = vsp.alloc_str(&d_name).unwrap();
        let mut dn = FileNode::new_empty();
        dn.parent_idx = root;
        dn.name_offset = d_off;
        dn.name_len = d_name.len() as u16;
        dn.allocated_size = (FILES_PER_DIR as u64) * 65_536;
        dn.logical_size = dn.allocated_size;
        dn.flags = NODE_FLAG_IS_DIR | NODE_FLAG_DIR_SCANNED;
        let d_idx = vsp.alloc_node(dn).unwrap();

        let guard = vsp.tree_lock();
        let old = vsp
            .node_arena()
            .with_node_mut(root, &guard, |r| {
                let prev = r.first_child_idx;
                r.first_child_idx = d_idx;
                prev
            })
            .unwrap();
        vsp.node_arena().with_node_mut(d_idx, &guard, |n| {
            n.next_sibling_idx = old;
        });
        drop(guard);

        for f in 0..FILES_PER_DIR {
            let fname = format!("asset_{d:02}_{f:02}.bin");
            let foff = vsp.alloc_str(&fname).unwrap();
            let ext_id = ext_stats.intern_and_record(fname.as_bytes(), 65_536, 65_536);
            let mut fn_node = FileNode::new_empty();
            fn_node.parent_idx = d_idx;
            fn_node.name_offset = foff;
            fn_node.name_len = fname.len() as u16;
            fn_node.ext_id = ext_id;
            fn_node.allocated_size = 65_536;
            fn_node.logical_size = 65_536;
            let f_idx = vsp.alloc_node(fn_node).unwrap();

            let guard = vsp.tree_lock();
            let old_f = vsp
                .node_arena()
                .with_node_mut(d_idx, &guard, |p| {
                    let prev = p.first_child_idx;
                    p.first_child_idx = f_idx;
                    prev
                })
                .unwrap();
            vsp.node_arena().with_node_mut(f_idx, &guard, |n| {
                n.next_sibling_idx = old_f;
            });
        }
    }

    let renderer = TreemapRenderer::new(root);
    renderer.init_headless(1280.0, 720.0, 1.0).unwrap();
    renderer.render_frame(&vsp, &ext_stats, 1, NO_NODE, NO_NODE).unwrap();

    const FRAMES: usize = 60;
    let t_render = Instant::now();
    for _ in 0..FRAMES {
        renderer.render_frame(&vsp, &ext_stats, 1, NO_NODE, NO_NODE).unwrap();
    }
    let avg_frame_ms = t_render.elapsed().as_secs_f64() * 1000.0 / (FRAMES as f64);

    const HT_QUERIES: usize = 10_000;
    let t_ht = Instant::now();
    let mut hits = 0usize;
    for i in 0..HT_QUERIES {
        let x = ((i * 97) % 1279) as f32 + 0.5;
        let y = ((i * 193) % 719) as f32 + 0.5;
        if renderer.hit_test(x, y).is_some() {
            hits += 1;
        }
    }
    let avg_hit_us = t_ht.elapsed().as_secs_f64() * 1_000_000.0 / (HT_QUERIES as f64);

    println!("========================================================================");
    println!(" VeloSpace Direct2D Treemap KPI #8 Benchmark");
    println!("========================================================================");
    println!("8a. Direct2D Cushion Frame Render (1280x720, 1000 nodes): {avg_frame_ms:.3} ms (target < 2 ms)");
    println!("8b. Treemap Hit-Test ({HT_QUERIES} queries, hits={hits})      : {avg_hit_us:.2} us (target < 50 us)");
    println!("========================================================================");

    drop(renderer);
    drop(vsp);
    let _ = std::fs::remove_dir_all(&temp_dir);
}
