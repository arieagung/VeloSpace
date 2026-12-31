//! VeloSpace Direct2D 1.3 + DXGI Squarified Cushion Treemap Renderer (`velospace-render-d2d`).

pub mod d2d_swapchain;
pub mod layout_squarified;

use core::ffi::c_void;
use std::sync::Arc;

use parking_lot::Mutex;
use velospace_core::ext_stats::ExtStatsManager;
use velospace_core::{NO_NODE, VspError, VspSessionFile};

pub use d2d_swapchain::D2dSwapchainRenderer;
pub use layout_squarified::{
    PRUNE_MIN_AREA_DIP2, TreemapLayout, TreemapRect, compute_squarified_treemap,
    get_zoom_breadcrumbs, hit_test_rects,
};

struct LayoutCache {
    rects: Arc<Vec<TreemapRect>>,
    zoom_root: u32,
    width_dip: f32,
    height_dip: f32,
    dpi_scale: f32,
    cached_generation: u64,
    dirty: bool,
}

/// High-level Direct2D Treemap renderer combining `TreemapLayout` caching with
/// `D2dSwapchainRenderer` (`SwapChainPanel` / headless offscreen D2D).
pub struct TreemapRenderer {
    d2d: D2dSwapchainRenderer,
    cache: Mutex<LayoutCache>,
}

impl TreemapRenderer {
    #[must_use]
    pub fn new(root_node_idx: u32) -> Self {
        Self {
            d2d: D2dSwapchainRenderer::new(),
            cache: Mutex::new(LayoutCache {
                rects: Arc::new(Vec::new()),
                zoom_root: root_node_idx,
                width_dip: 800.0,
                height_dip: 600.0,
                dpi_scale: 1.0,
                cached_generation: u64::MAX,
                dirty: true,
            }),
        }
    }

    /// Attaches this renderer to a WinUI 3 `SwapChainPanel` (`IUnknown*`).
    pub fn attach_panel(
        &self,
        swapchain_panel_unk: *mut c_void,
        width_dip: f32,
        height_dip: f32,
        dpi_scale: f32,
    ) -> Result<(), VspError> {
        self.d2d
            .attach_panel(swapchain_panel_unk, width_dip, height_dip, dpi_scale)?;
        let mut cache = self.cache.lock();
        cache.width_dip = width_dip.max(1.0);
        cache.height_dip = height_dip.max(1.0);
        cache.dpi_scale = dpi_scale.clamp(0.5, 8.0);
        cache.dirty = true;
        Ok(())
    }

    /// Initializes an offscreen Direct2D render target for headless testing/benchmarking.
    pub fn init_headless(
        &self,
        width_dip: f32,
        height_dip: f32,
        dpi_scale: f32,
    ) -> Result<(), VspError> {
        self.d2d.init_headless(width_dip, height_dip, dpi_scale)?;
        let mut cache = self.cache.lock();
        cache.width_dip = width_dip.max(1.0);
        cache.height_dip = height_dip.max(1.0);
        cache.dpi_scale = dpi_scale.clamp(0.5, 8.0);
        cache.dirty = true;
        Ok(())
    }

    /// Resizes the render target and invalidates the cached treemap layout.
    pub fn resize(
        &self,
        width_dip: f32,
        height_dip: f32,
        dpi_scale: f32,
    ) -> Result<(), VspError> {
        self.d2d.resize(width_dip, height_dip, dpi_scale)?;
        let mut cache = self.cache.lock();
        let w = if width_dip.is_finite() {
            width_dip.max(1.0)
        } else {
            cache.width_dip
        };
        let h = if height_dip.is_finite() {
            height_dip.max(1.0)
        } else {
            cache.height_dip
        };
        let s = if dpi_scale.is_finite() {
            dpi_scale.clamp(0.5, 8.0)
        } else {
            cache.dpi_scale
        };
        if (cache.width_dip - w).abs() > f32::EPSILON
            || (cache.height_dip - h).abs() > f32::EPSILON
            || (cache.dpi_scale - s).abs() > f32::EPSILON
        {
            cache.width_dip = w;
            cache.height_dip = h;
            cache.dpi_scale = s;
            cache.dirty = true;
        }
        Ok(())
    }

    /// Sets the treemap zoom root and immediately refreshes the cached layout if dimensions exist.
    pub fn set_zoom_root(
        &self,
        vsp: &VspSessionFile,
        ext_stats: &ExtStatsManager,
        ui_generation: u64,
        node_idx: u32,
    ) -> Result<(), VspError> {
        let target = if node_idx == NO_NODE {
            vsp.header().root_node_idx
        } else {
            let Some(node) = vsp.node_arena().read_node(node_idx) else {
                return Err(VspError::InvalidArgument("zoom root node_idx out of bounds"));
            };
            if node.is_dir() {
                node_idx
            } else if node.parent_idx != NO_NODE && vsp.node_arena().get(node.parent_idx).is_some()
            {
                node.parent_idx
            } else {
                vsp.header().root_node_idx
            }
        };

        let mut cache = self.cache.lock();
        if cache.zoom_root != target {
            cache.zoom_root = target;
            cache.dirty = true;
            self.d2d.invalidate_scene_cache();
        }
        if cache.dirty && cache.width_dip > 0.0 && cache.height_dip > 0.0 {
            cache.rects = Arc::new(compute_squarified_treemap(
                vsp,
                ext_stats,
                cache.zoom_root,
                cache.width_dip,
                cache.height_dip,
            ));
            cache.cached_generation = ui_generation;
            cache.dirty = false;
        }
        Ok(())
    }

    #[must_use]
    pub fn zoom_root(&self) -> u32 {
        self.cache.lock().zoom_root
    }

    /// Performs `< 50 us` hit-testing against the cached `Vec<TreemapRect>`.
    #[must_use]
    pub fn hit_test(&self, x_dip: f32, y_dip: f32) -> Option<u32> {
        let cache = self.cache.lock();
        hit_test_rects(&cache.rects, x_dip, y_dip)
    }

    /// Returns ancestor `NodeIndex` chain from root down to the current `zoom_root`.
    #[must_use]
    pub fn get_zoom_breadcrumbs(&self, vsp: &VspSessionFile) -> Vec<u32> {
        let zoom_root = self.cache.lock().zoom_root;
        get_zoom_breadcrumbs(vsp, zoom_root)
    }

    /// Ensures the cached layout is up-to-date for `ui_generation`.
    pub fn ensure_layout(
        &self,
        vsp: &VspSessionFile,
        ext_stats: &ExtStatsManager,
        ui_generation: u64,
    ) {
        let mut cache = self.cache.lock();
        if cache.dirty || cache.cached_generation != ui_generation {
            cache.rects = Arc::new(compute_squarified_treemap(
                vsp,
                ext_stats,
                cache.zoom_root,
                cache.width_dip,
                cache.height_dip,
            ));
            cache.cached_generation = ui_generation;
            cache.dirty = false;
        }
    }

    /// Returns a clone of the cached `TreemapRect` slice.
    #[must_use]
    pub fn cached_rects(&self) -> Vec<TreemapRect> {
        (*self.cache.lock().rects).clone()
    }

    /// Recomputes layout if stale and renders a Direct2D frame non-blockingly (`< 5 ms` UI thread).
    ///
    /// When a cached scene bitmap already exists and `ui_generation` changes, the UI thread
    /// immediately presents the cached bitmap + hover/selection borders in `< 0.2 ms` and
    /// schedules an asynchronous background scene rebuild on a secondary `ID2D1DeviceContext`.
    pub fn render_frame(
        &self,
        vsp: &VspSessionFile,
        ext_stats: &ExtStatsManager,
        ui_generation: u64,
        hovered_node_idx: u32,
        selected_node_idx: u32,
    ) -> Result<(), VspError> {
        if !self.d2d.has_cached_scene() {
            let (rects, zoom_root, w, h, dpi) = {
                let mut cache = self.cache.lock();
                if cache.dirty || cache.cached_generation != ui_generation {
                    cache.rects = Arc::new(compute_squarified_treemap(
                        vsp,
                        ext_stats,
                        cache.zoom_root,
                        cache.width_dip,
                        cache.height_dip,
                    ));
                    cache.cached_generation = ui_generation;
                    cache.dirty = false;
                }
                (
                    Arc::clone(&cache.rects),
                    cache.zoom_root,
                    cache.width_dip,
                    cache.height_dip,
                    cache.dpi_scale,
                )
            };

            return self.d2d.render_frame(
                &rects,
                zoom_root,
                ui_generation,
                vsp,
                hovered_node_idx,
                selected_node_idx,
                w,
                h,
                dpi,
            );
        }

        // Fast UI path: snapshot current cached rects & present immediately (< 0.2 ms).
        let (cur_rects, cur_zoom, cur_gen, w, h, dpi, needs_layout) = {
            let cache = self.cache.lock();
            (
                Arc::clone(&cache.rects),
                cache.zoom_root,
                cache.cached_generation,
                cache.width_dip,
                cache.height_dip,
                cache.dpi_scale,
                cache.dirty || cache.cached_generation != ui_generation,
            )
        };

        self.d2d.render_frame(
            &cur_rects,
            cur_zoom,
            cur_gen,
            vsp,
            hovered_node_idx,
            selected_node_idx,
            w,
            h,
            dpi,
        )?;

        // Schedule background scene rebuild after presenting so UI never stalls on D2D flush.
        if (needs_layout || self.d2d.scene_needs_update(cur_zoom, ui_generation, w, h, dpi))
            && self.d2d.is_bg_idle()
        {
            let next_rects = if needs_layout {
                let mut cache = self.cache.lock();
                if cache.dirty || cache.cached_generation != ui_generation {
                    cache.rects = Arc::new(compute_squarified_treemap(
                        vsp,
                        ext_stats,
                        cache.zoom_root,
                        cache.width_dip,
                        cache.height_dip,
                    ));
                    cache.cached_generation = ui_generation;
                    cache.dirty = false;
                }
                Arc::clone(&cache.rects)
            } else {
                cur_rects
            };
            self.d2d.schedule_bg_scene_rebuild(
                next_rects,
                cur_zoom,
                ui_generation,
                vsp,
                w,
                h,
                dpi,
            );
        }

        Ok(())
    }

    /// Stops any background scene rasterizer thread so held `Arc<VspSessionFile>` refs are dropped
    /// before closing/discarding the `.vsp` file.
    pub fn shutdown_bg(&self) {
        self.d2d.shutdown_bg();
    }

    /// Non-blocking `Arc`-backed variant of `render_frame` used by `velospace-ffi` so layout +
    /// Direct2D scene rasterization run off the UI thread whenever `ui_generation` advances.
    pub fn render_frame_async(
        &self,
        vsp: &Arc<VspSessionFile>,
        ext_stats: &Arc<ExtStatsManager>,
        ui_generation: u64,
        hovered_node_idx: u32,
        selected_node_idx: u32,
    ) -> Result<(), VspError> {
        if !self.d2d.has_cached_scene() {
            return self.render_frame(
                vsp,
                ext_stats,
                ui_generation,
                hovered_node_idx,
                selected_node_idx,
            );
        }

        let (cur_rects, cur_zoom, cur_gen, w, h, dpi, needs_layout) = {
            let cache = self.cache.lock();
            (
                Arc::clone(&cache.rects),
                cache.zoom_root,
                cache.cached_generation,
                cache.width_dip,
                cache.height_dip,
                cache.dpi_scale,
                cache.dirty || cache.cached_generation != ui_generation,
            )
        };

        if let Some((new_rects, new_gen)) = self.d2d.render_frame_and_take_rects(
            &cur_rects,
            cur_zoom,
            cur_gen,
            vsp,
            hovered_node_idx,
            selected_node_idx,
            w,
            h,
            dpi,
        )? {
            let mut cache = self.cache.lock();
            if cache.zoom_root == cur_zoom {
                cache.rects = new_rects;
                cache.cached_generation = new_gen;
                cache.dirty = false;
            }
        }

        if (needs_layout || self.d2d.scene_needs_update(cur_zoom, ui_generation, w, h, dpi))
            && self.d2d.is_bg_idle()
        {
            self.d2d.schedule_bg_layout_and_scene_rebuild(
                vsp,
                ext_stats,
                cur_zoom,
                ui_generation,
                w,
                h,
                dpi,
            );
        }

        Ok(())
    }
}
