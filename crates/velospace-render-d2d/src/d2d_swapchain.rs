//! Hardware-accelerated Direct3D 11 / DXGI / Direct2D 1.3 + DirectWrite renderer
//! with WinUI 3 `SwapChainPanel` (`ISwapChainPanelNative`) composition binding,
//! offscreen `ID2D1Bitmap1` scene caching, background scene rasterization for `< 5 ms`
//! non-blocking UI frames, 2D cushion gradient shading, and `DXGI_PRESENT_DO_NOT_WAIT`.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use parking_lot::{Condvar, Mutex};
use velospace_core::ext_stats::ExtStatsManager;
use velospace_core::{NO_NODE, VspError, VspSessionFile};
use windows::Win32::Foundation::FALSE;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_GRADIENT_STOP,
    D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_BUFFER_PRECISION_8BPC_UNORM,
    D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT, D2D1_COLOR_SPACE_SRGB,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_EXTEND_MODE_CLAMP,
    D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory,
    ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1Image,
    ID2D1LinearGradientBrush, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory,
    IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_WAS_STILL_DRAWING, DXGI_MATRIX_3X2_F, DXGI_PRESENT_DO_NOT_WAIT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGISurface, IDXGISwapChain, IDXGISwapChain1, IDXGISwapChain2,
};
use windows::core::{IUnknown, Interface, w};
use windows_numerics::Vector2;

use crate::layout_squarified::{TreemapRect, compute_squarified_treemap};

const MAX_DRAWN_LABELS: usize = 16;
const MAX_LABEL_CHARS: usize = 32;
const LABEL_MIN_WIDTH_DIP: f32 = 88.0;
const LABEL_MIN_HEIGHT_DIP: f32 = 28.0;
const CUSHION_BORDER_MIN_DIM_DIP: f32 = 24.0;

#[allow(non_snake_case)]
mod swapchain_native {
    use core::ffi::c_void;
    use windows::core::{HRESULT, IUnknown, IUnknown_Vtbl};

    /// WinUI 3 `Microsoft.UI.Xaml.Controls.SwapChainPanel` native COM interface (`ISwapChainPanelNative`).
    #[windows::core::interface("63AAD0B8-7C24-40FF-85A8-640D944CC325")]
    pub(super) unsafe trait ISwapChainPanelNativeWinUI3: IUnknown {
        pub(super) fn SetSwapChain(&self, swap_chain: *mut c_void) -> HRESULT;
    }

    /// UWP `Windows.UI.Xaml.Controls.SwapChainPanel` fallback native COM interface.
    #[windows::core::interface("F92F19D2-3ADE-45A6-A20C-F6F1EA90554B")]
    pub(super) unsafe trait ISwapChainPanelNativeUwp: IUnknown {
        pub(super) fn SetSwapChain(&self, swap_chain: *mut c_void) -> HRESULT;
    }
}

use swapchain_native::{ISwapChainPanelNativeUwp, ISwapChainPanelNativeWinUI3};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct SceneCacheKey {
    pub zoom_root: u32,
    pub ui_tree_generation: u64,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub dpi_scale_bits: u32,
    pub rect_count: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct LabelSpec {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub text: String,
}

struct D2dResources {
    _d3d_device: ID3D11Device,
    dxgi_device: IDXGIDevice,
    _d2d_factory: ID2D1Factory1,
    d2d_device: ID2D1Device,
    d2d_ctx: ID2D1DeviceContext,
    _dwrite_factory: IDWriteFactory,
    text_format: IDWriteTextFormat,
    solid_brush: ID2D1SolidColorBrush,
    cushion_brush: ID2D1LinearGradientBrush,
    swapchain: Option<IDXGISwapChain1>,
    target_bitmap: Option<ID2D1Bitmap1>,
    base_bitmap: Option<ID2D1Bitmap1>,
    pixel_buf: Vec<u32>,
    scene_cache_bitmap: Option<ID2D1Bitmap1>,
    scene_cache_key: Option<SceneCacheKey>,
    width_dip: f32,
    height_dip: f32,
    dpi_scale: f32,
    utf16_scratch: Vec<u16>,
}

// SAFETY: All Direct3D11/DXGI/Direct2D/DirectWrite objects inside `D2dResources` are created on
// thread-safe factories (`D2D1_FACTORY_TYPE_MULTI_THREADED`) and exclusively accessed while
// holding `D2dSwapchainRenderer::render_mutex`.
unsafe impl Send for D2dResources {}

pub(crate) struct PendingScene {
    pub bitmap: ID2D1Bitmap1,
    pub key: SceneCacheKey,
    pub epoch: u64,
    pub rects: Option<Arc<Vec<TreemapRect>>>,
}

// SAFETY: `ID2D1Bitmap1` is created on a `D2D1_FACTORY_TYPE_MULTI_THREADED` device and moved
// exclusively from the background scene thread to the UI render thread via `Mutex`.
unsafe impl Send for PendingScene {}

enum BgJobSource {
    Ready {
        rects: Arc<Vec<TreemapRect>>,
        labels: Vec<LabelSpec>,
    },
    Deferred {
        vsp: Arc<VspSessionFile>,
        ext_stats: Arc<ExtStatsManager>,
    },
}

struct BgJob {
    source: BgJobSource,
    key: SceneCacheKey,
    width_dip: f32,
    height_dip: f32,
    dpi_scale: f32,
    epoch: u64,
}

struct BgD2dContext {
    d2d_ctx: ID2D1DeviceContext,
    text_format: IDWriteTextFormat,
    solid_brush: ID2D1SolidColorBrush,
    cushion_brush: ID2D1LinearGradientBrush,
    base_bitmap: Option<ID2D1Bitmap1>,
    pixel_buf: Vec<u32>,
    utf16_scratch: Vec<u16>,
    last_dims: (u32, u32, u32),
}

// SAFETY: Created on the same `D2D1_FACTORY_TYPE_MULTI_THREADED` `ID2D1Device` and owned
// exclusively by the single background scene worker thread.
unsafe impl Send for BgD2dContext {}

struct BgWorkerShared {
    lock: Mutex<(Option<BgJob>, bool)>,
    cvar: Condvar,
    busy: AtomicBool,
    epoch: AtomicU64,
    pending_scene: Mutex<Option<PendingScene>>,
}

struct BgWorker {
    shared: Arc<BgWorkerShared>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for BgWorker {
    fn drop(&mut self) {
        {
            let mut g = self.shared.lock.lock();
            g.0 = None;
            g.1 = true;
            self.shared.cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Thread-safe Direct2D 1.3 + DXGI SwapChainPanel renderer for the VeloSpace Treemap.
pub struct D2dSwapchainRenderer {
    render_mutex: Mutex<()>,
    state: Mutex<Option<D2dResources>>,
    has_cached_scene: AtomicBool,
    cached_key: Mutex<Option<SceneCacheKey>>,
    bg_worker: Mutex<Option<BgWorker>>,
}

impl Default for D2dSwapchainRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for D2dSwapchainRenderer {
    fn drop(&mut self) {
        // Join background worker BEFORE dropping `D2dResources` (`ID2D1Device`).
        let _ = self.bg_worker.lock().take();
        let _ = self.state.lock().take();
    }
}

impl D2dSwapchainRenderer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            render_mutex: Mutex::new(()),
            state: Mutex::new(None),
            has_cached_scene: AtomicBool::new(false),
            cached_key: Mutex::new(None),
            bg_worker: Mutex::new(None),
        }
    }

    /// Returns `true` if a WinUI 3 `SwapChainPanel` composition swapchain is attached.
    #[must_use]
    pub fn has_swapchain(&self) -> bool {
        let _guard = self.render_mutex.lock();
        self.state
            .lock()
            .as_ref()
            .is_some_and(|s| s.swapchain.is_some())
    }

    /// Returns `true` if a valid cached scene bitmap already exists for non-blocking blitting.
    #[inline]
    #[must_use]
    pub fn has_cached_scene(&self) -> bool {
        self.has_cached_scene.load(Ordering::Acquire)
    }

    /// Returns `true` if the cached scene key does not match `(zoom_root, ui_tree_generation, pixel dims, dpi)`.
    #[inline]
    #[must_use]
    pub fn scene_needs_update(
        &self,
        zoom_root: u32,
        ui_tree_generation: u64,
        width_dip: f32,
        height_dip: f32,
        dpi_scale: f32,
    ) -> bool {
        let (w, h, scale) = sanitize_dimensions(width_dip, height_dip, dpi_scale);
        let (px_w, px_h) = pixel_dimensions(w, h, scale);
        let dpi_bits = scale.to_bits();
        let g = self.cached_key.lock();
        match *g {
            Some(k) => {
                k.zoom_root != zoom_root
                    || k.ui_tree_generation != ui_tree_generation
                    || k.pixel_width != px_w
                    || k.pixel_height != px_h
                    || k.dpi_scale_bits != dpi_bits
            }
            None => true,
        }
    }

    /// Returns `true` if the background scene rasterizer is idle and ready for a job.
    #[inline]
    #[must_use]
    pub fn is_bg_idle(&self) -> bool {
        let g = self.bg_worker.lock();
        g.as_ref()
            .is_some_and(|w| !w.shared.busy.load(Ordering::Acquire))
    }

    /// Shuts down the background scene worker thread and releases any held `VspSessionFile` refs.
    pub fn shutdown_bg(&self) {
        let _guard = self.render_mutex.lock();
        *self.bg_worker.lock() = None;
    }

    /// Invalidates the offscreen static scene bitmap cache so the next frame redraws the scene.
    pub fn invalidate_scene_cache(&self) {
        let _guard = self.render_mutex.lock();
        self.has_cached_scene.store(false, Ordering::Release);
        *self.cached_key.lock() = None;
        if let Some(res) = self.state.lock().as_mut() {
            res.scene_cache_key = None;
            res.scene_cache_bitmap = None;
        }
        if let Some(w) = self.bg_worker.lock().as_ref() {
            w.shared.epoch.fetch_add(1, Ordering::AcqRel);
            *w.shared.pending_scene.lock() = None;
        }
    }

    /// Attaches to a WinUI 3 `SwapChainPanel` (`IUnknown*`), creates the D3D11/D2D1.3/DirectWrite
    /// pipeline and `DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL` composition swapchain, and binds via
    /// `ISwapChainPanelNative::SetSwapChain`.
    pub fn attach_panel(
        &self,
        swapchain_panel_unk: *mut c_void,
        width_dip: f32,
        height_dip: f32,
        dpi_scale: f32,
    ) -> Result<(), VspError> {
        if swapchain_panel_unk.is_null() {
            return Err(VspError::InvalidArgument(
                "swapchain_panel_unk cannot be null",
            ));
        }
        let (w, h, scale) = sanitize_dimensions(width_dip, height_dip, dpi_scale);
        let _guard = self.render_mutex.lock();
        // Shut down any prior background worker before replacing `ID2D1Device`.
        *self.bg_worker.lock() = None;
        self.has_cached_scene.store(false, Ordering::Release);
        *self.cached_key.lock() = None;

        let mut res = create_base_resources(w, h, scale)?;
        let (pixel_w, pixel_h) = pixel_dimensions(w, h, scale);

        // SAFETY: `dxgi_device` is a valid `IDXGIDevice` from `D3D11CreateDevice`.
        let dxgi_adapter = unsafe {
            res.dxgi_device.GetAdapter().map_err(|e| VspError::Win32 {
                context: "IDXGIDevice::GetAdapter",
                code: e.code().0 as u32,
            })?
        };
        // SAFETY: `dxgi_adapter` parent is `IDXGIFactory2`.
        let dxgi_factory: IDXGIFactory2 = unsafe {
            dxgi_adapter.GetParent().map_err(|e| VspError::Win32 {
                context: "IDXGIAdapter::GetParent(IDXGIFactory2)",
                code: e.code().0 as u32,
            })?
        };

        let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: pixel_w,
            Height: pixel_h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: FALSE,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: 0,
        };

        // SAFETY: `dxgi_factory` and `res.dxgi_device` are valid COM interfaces and `sc_desc`
        // satisfies composition swapchain constraints (`FLIP_SEQUENTIAL`, `STRETCH`, `PREMULTIPLIED`).
        let swapchain = unsafe {
            dxgi_factory
                .CreateSwapChainForComposition(&res.dxgi_device, &sc_desc, None)
                .map_err(|e| VspError::Win32 {
                    context: "IDXGIFactory2::CreateSwapChainForComposition",
                    code: e.code().0 as u32,
                })?
        };

        bind_swapchain_to_panel(swapchain_panel_unk, &swapchain)?;
        apply_dpi_and_matrix(&res.d2d_ctx, &swapchain, scale)?;
        let target_bmp = create_swapchain_target_bitmap(&res.d2d_ctx, &swapchain, scale)?;
        let target_img: ID2D1Image = target_bmp.cast().map_err(|e| VspError::Win32 {
            context: "ID2D1Bitmap1::cast(ID2D1Image)",
            code: e.code().0 as u32,
        })?;
        // SAFETY: `res.d2d_ctx` is valid and `target_img` was created from this context.
        unsafe {
            res.d2d_ctx.SetTarget(&target_img);
        }

        res.swapchain = Some(swapchain);
        res.target_bitmap = Some(target_bmp);
        res.base_bitmap = None;
        res.scene_cache_bitmap = None;
        res.scene_cache_key = None;

        let worker = spawn_bg_worker(&res.d2d_device, &res.text_format)?;
        *self.bg_worker.lock() = Some(worker);
        *self.state.lock() = Some(res);
        Ok(())
    }

    /// Initializes an offscreen Direct2D 1.3 render target (for headless verification/benchmarks).
    pub fn init_headless(
        &self,
        width_dip: f32,
        height_dip: f32,
        dpi_scale: f32,
    ) -> Result<(), VspError> {
        let (w, h, scale) = sanitize_dimensions(width_dip, height_dip, dpi_scale);
        let _guard = self.render_mutex.lock();
        *self.bg_worker.lock() = None;
        self.has_cached_scene.store(false, Ordering::Release);
        *self.cached_key.lock() = None;

        let mut res = create_base_resources(w, h, scale)?;
        attach_offscreen_target(&mut res)?;
        let worker = spawn_bg_worker(&res.d2d_device, &res.text_format)?;
        *self.bg_worker.lock() = Some(worker);
        *self.state.lock() = Some(res);
        Ok(())
    }

    /// Resizes the swapchain or offscreen target, invalidates `scene_cache_bitmap`, and updates
    /// DPI & inverse transform matrix.
    pub fn resize(
        &self,
        width_dip: f32,
        height_dip: f32,
        dpi_scale: f32,
    ) -> Result<(), VspError> {
        let (w, h, scale) = sanitize_dimensions(width_dip, height_dip, dpi_scale);
        let _guard = self.render_mutex.lock();
        let mut state_guard = self.state.lock();
        let Some(res) = state_guard.as_mut() else {
            return Ok(());
        };

        res.width_dip = w;
        res.height_dip = h;
        res.dpi_scale = scale;
        res.scene_cache_key = None;
        res.scene_cache_bitmap = None;
        res.base_bitmap = None;
        self.has_cached_scene.store(false, Ordering::Release);
        *self.cached_key.lock() = None;

        if let Some(worker) = self.bg_worker.lock().as_ref() {
            worker.shared.epoch.fetch_add(1, Ordering::AcqRel);
            *worker.shared.pending_scene.lock() = None;
        }

        // Release old backbuffer bitmap target before `ResizeBuffers`.
        // SAFETY: `res.d2d_ctx` is valid; clearing target drops D2D's reference to the surface.
        unsafe {
            res.d2d_ctx.SetTarget(None);
        }
        res.target_bitmap = None;

        if let Some(ref swapchain) = res.swapchain {
            let (pixel_w, pixel_h) = pixel_dimensions(w, h, scale);
            // SAFETY: All outstanding D2D bitmap references to buffer 0 have been released above.
            unsafe {
                swapchain
                    .ResizeBuffers(
                        2,
                        pixel_w,
                        pixel_h,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )
                    .map_err(|e| VspError::Win32 {
                        context: "IDXGISwapChain::ResizeBuffers",
                        code: e.code().0 as u32,
                    })?;
            }
            apply_dpi_and_matrix(&res.d2d_ctx, swapchain, scale)?;
            let target_bmp = create_swapchain_target_bitmap(&res.d2d_ctx, swapchain, scale)?;
            let target_img: ID2D1Image = target_bmp.cast().map_err(|e| VspError::Win32 {
                context: "ID2D1Bitmap1::cast(ID2D1Image)",
                code: e.code().0 as u32,
            })?;
            // SAFETY: `target_img` belongs to `res.d2d_ctx`.
            unsafe {
                res.d2d_ctx.SetTarget(&target_img);
            }
            res.target_bitmap = Some(target_bmp);
        } else {
            attach_offscreen_target(res)?;
        }

        Ok(())
    }

    /// Presents the cached scene bitmap + hover/selection borders in `< 0.2 ms`, rebuilding
    /// synchronously only when no cached scene bitmap exists yet (e.g. initial frame or post-resize).
    #[allow(clippy::too_many_arguments)]
    pub fn render_frame(
        &self,
        rects: &[TreemapRect],
        zoom_root: u32,
        ui_tree_generation: u64,
        vsp: &VspSessionFile,
        hovered_node_idx: u32,
        selected_node_idx: u32,
        fallback_width_dip: f32,
        fallback_height_dip: f32,
        fallback_dpi_scale: f32,
    ) -> Result<(), VspError> {
        let _guard = self.render_mutex.lock();
        let mut state_guard = self.state.lock();

        if state_guard.is_none() {
            let (w, h, scale) = sanitize_dimensions(
                fallback_width_dip,
                fallback_height_dip,
                fallback_dpi_scale,
            );
            let mut res = create_base_resources(w, h, scale)?;
            attach_offscreen_target(&mut res)?;
            let worker = spawn_bg_worker(&res.d2d_device, &res.text_format)?;
            *self.bg_worker.lock() = Some(worker);
            *state_guard = Some(res);
        }

        let res = state_guard.as_mut().expect("initialized above");

        let (pixel_w, pixel_h) = pixel_dimensions(res.width_dip, res.height_dip, res.dpi_scale);
        let dpi_bits = res.dpi_scale.to_bits();

        // Absorb any completed background scene bitmap matching the current resize epoch and dims.
        let mut absorbed_rects: Option<(Arc<Vec<TreemapRect>>, u64)> = None;
        if let Some(worker) = self.bg_worker.lock().as_ref()
            && let Some(pending) = worker.shared.pending_scene.lock().take()
            && pending.epoch == worker.shared.epoch.load(Ordering::Acquire)
            && pending.key.pixel_width == pixel_w
            && pending.key.pixel_height == pixel_h
            && pending.key.dpi_scale_bits == dpi_bits
        {
            res.scene_cache_bitmap = Some(pending.bitmap);
            res.scene_cache_key = Some(pending.key);
            *self.cached_key.lock() = Some(pending.key);
            self.has_cached_scene.store(true, Ordering::Release);
            if let Some(r) = pending.rects {
                absorbed_rects = Some((r, pending.key.ui_tree_generation));
            }
        }
        let _ = absorbed_rects;

        let desired_key = SceneCacheKey {
            zoom_root,
            ui_tree_generation,
            pixel_width: pixel_w,
            pixel_height: pixel_h,
            dpi_scale_bits: dpi_bits,
            rect_count: rects.len(),
        };

        if res.scene_cache_bitmap.is_none() {
            rebuild_scene_cache_sync(res, rects, vsp, pixel_w, pixel_h, desired_key)?;
            *self.cached_key.lock() = Some(desired_key);
            self.has_cached_scene.store(true, Ordering::Release);
        }

        // Fast overlay pass: blit `scene_cache_bitmap` + crisp hover/selection borders.
        let mut hovered_rect: Option<D2D_RECT_F> = None;
        let mut selected_rect: Option<D2D_RECT_F> = None;
        if hovered_node_idx != NO_NODE || selected_node_idx != NO_NODE {
            for item in rects {
                if item.w <= 0.0 || item.h <= 0.0 {
                    continue;
                }
                if item.node_idx == hovered_node_idx && hovered_node_idx != NO_NODE {
                    hovered_rect = Some(D2D_RECT_F {
                        left: item.x,
                        top: item.y,
                        right: item.x + item.w,
                        bottom: item.y + item.h,
                    });
                }
                if item.node_idx == selected_node_idx && selected_node_idx != NO_NODE {
                    selected_rect = Some(D2D_RECT_F {
                        left: item.x,
                        top: item.y,
                        right: item.x + item.w,
                        bottom: item.y + item.h,
                    });
                }
            }
        }

        let ctx = &res.d2d_ctx;
        let dest_rect = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: res.width_dip,
            bottom: res.height_dip,
        };
        let scene_bmp = res
            .scene_cache_bitmap
            .as_ref()
            .expect("scene_cache_bitmap populated above");

        // SAFETY: `ctx` is targeted to `res.target_bitmap` (same device as `scene_bmp`), and
        // `dest_rect` matches the DIP dimensions of `scene_bmp`.
        unsafe {
            ctx.BeginDraw();
            ctx.DrawBitmap(
                scene_bmp,
                Some(&dest_rect),
                1.0,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
                None,
            );

            if let Some(sel) = selected_rect {
                let accent = rgba_to_d2d(0x4CC2_FFFF);
                res.solid_brush.SetColor(&accent);
                ctx.DrawRectangle(&sel, &res.solid_brush, 2.5, None);
            }
            if let Some(hov) = hovered_rect {
                let white = rgba_to_d2d(0xFFFF_FFFF);
                res.solid_brush.SetColor(&white);
                ctx.DrawRectangle(&hov, &res.solid_brush, 2.0, None);
            }

            ctx.EndDraw(None, None).map_err(|e| VspError::Win32 {
                context: "ID2D1DeviceContext::EndDraw(present)",
                code: e.code().0 as u32,
            })?;
        }

        if let Some(ref swapchain) = res.swapchain {
            // Non-blocking UI invariant: never stall on VSync.
            // SAFETY: `swapchain` is a valid composition swapchain bound to `SwapChainPanel`.
            let hr = unsafe { swapchain.Present(0, DXGI_PRESENT_DO_NOT_WAIT) };
            if hr.is_err() && hr != DXGI_ERROR_WAS_STILL_DRAWING {
                return Err(VspError::Win32 {
                    context: "IDXGISwapChain::Present(DXGI_PRESENT_DO_NOT_WAIT)",
                    code: hr.0 as u32,
                });
            }
        }

        Ok(())
    }

    /// Presents the cached scene bitmap + hover/selection borders in `< 0.2 ms`, returning any
    /// newly completed background `(rects, ui_tree_generation)` absorbed into the cache.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_frame_and_take_rects(
        &self,
        rects: &[TreemapRect],
        zoom_root: u32,
        ui_tree_generation: u64,
        vsp: &VspSessionFile,
        hovered_node_idx: u32,
        selected_node_idx: u32,
        fallback_width_dip: f32,
        fallback_height_dip: f32,
        fallback_dpi_scale: f32,
    ) -> Result<Option<(Arc<Vec<TreemapRect>>, u64)>, VspError> {
        let _guard = self.render_mutex.lock();
        let mut state_guard = self.state.lock();

        if state_guard.is_none() {
            let (w, h, scale) = sanitize_dimensions(
                fallback_width_dip,
                fallback_height_dip,
                fallback_dpi_scale,
            );
            let mut res = create_base_resources(w, h, scale)?;
            attach_offscreen_target(&mut res)?;
            let worker = spawn_bg_worker(&res.d2d_device, &res.text_format)?;
            *self.bg_worker.lock() = Some(worker);
            *state_guard = Some(res);
        }

        let res = state_guard.as_mut().expect("initialized above");

        let (pixel_w, pixel_h) = pixel_dimensions(res.width_dip, res.height_dip, res.dpi_scale);
        let dpi_bits = res.dpi_scale.to_bits();

        let mut absorbed_rects: Option<(Arc<Vec<TreemapRect>>, u64)> = None;
        if let Some(worker) = self.bg_worker.lock().as_ref()
            && let Some(pending) = worker.shared.pending_scene.lock().take()
            && pending.epoch == worker.shared.epoch.load(Ordering::Acquire)
            && pending.key.pixel_width == pixel_w
            && pending.key.pixel_height == pixel_h
            && pending.key.dpi_scale_bits == dpi_bits
        {
            res.scene_cache_bitmap = Some(pending.bitmap);
            res.scene_cache_key = Some(pending.key);
            *self.cached_key.lock() = Some(pending.key);
            self.has_cached_scene.store(true, Ordering::Release);
            if let Some(r) = pending.rects {
                absorbed_rects = Some((r, pending.key.ui_tree_generation));
            }
        }

        let desired_key = SceneCacheKey {
            zoom_root,
            ui_tree_generation,
            pixel_width: pixel_w,
            pixel_height: pixel_h,
            dpi_scale_bits: dpi_bits,
            rect_count: rects.len(),
        };

        if res.scene_cache_bitmap.is_none() {
            rebuild_scene_cache_sync(res, rects, vsp, pixel_w, pixel_h, desired_key)?;
            *self.cached_key.lock() = Some(desired_key);
            self.has_cached_scene.store(true, Ordering::Release);
        }

        let active_rects = absorbed_rects
            .as_ref()
            .map_or(rects, |(r, _)| r.as_slice());

        let mut hovered_rect: Option<D2D_RECT_F> = None;
        let mut selected_rect: Option<D2D_RECT_F> = None;
        if hovered_node_idx != NO_NODE || selected_node_idx != NO_NODE {
            for item in active_rects {
                if item.w <= 0.0 || item.h <= 0.0 {
                    continue;
                }
                if item.node_idx == hovered_node_idx && hovered_node_idx != NO_NODE {
                    hovered_rect = Some(D2D_RECT_F {
                        left: item.x,
                        top: item.y,
                        right: item.x + item.w,
                        bottom: item.y + item.h,
                    });
                }
                if item.node_idx == selected_node_idx && selected_node_idx != NO_NODE {
                    selected_rect = Some(D2D_RECT_F {
                        left: item.x,
                        top: item.y,
                        right: item.x + item.w,
                        bottom: item.y + item.h,
                    });
                }
            }
        }

        let ctx = &res.d2d_ctx;
        let dest_rect = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: res.width_dip,
            bottom: res.height_dip,
        };
        let scene_bmp = res
            .scene_cache_bitmap
            .as_ref()
            .expect("scene_cache_bitmap populated above");

        // SAFETY: `ctx` is targeted to `res.target_bitmap` (same device as `scene_bmp`), and
        // `dest_rect` matches the DIP dimensions of `scene_bmp`.
        unsafe {
            ctx.BeginDraw();
            ctx.DrawBitmap(
                scene_bmp,
                Some(&dest_rect),
                1.0,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
                None,
            );

            if let Some(sel) = selected_rect {
                let accent = rgba_to_d2d(0x4CC2_FFFF);
                res.solid_brush.SetColor(&accent);
                ctx.DrawRectangle(&sel, &res.solid_brush, 2.5, None);
            }
            if let Some(hov) = hovered_rect {
                let white = rgba_to_d2d(0xFFFF_FFFF);
                res.solid_brush.SetColor(&white);
                ctx.DrawRectangle(&hov, &res.solid_brush, 2.0, None);
            }

            ctx.EndDraw(None, None).map_err(|e| VspError::Win32 {
                context: "ID2D1DeviceContext::EndDraw(present)",
                code: e.code().0 as u32,
            })?;
        }

        if let Some(ref swapchain) = res.swapchain {
            // Non-blocking UI invariant: never stall on VSync.
            // SAFETY: `swapchain` is a valid composition swapchain bound to `SwapChainPanel`.
            let hr = unsafe { swapchain.Present(0, DXGI_PRESENT_DO_NOT_WAIT) };
            if hr.is_err() && hr != DXGI_ERROR_WAS_STILL_DRAWING {
                return Err(VspError::Win32 {
                    context: "IDXGISwapChain::Present(DXGI_PRESENT_DO_NOT_WAIT)",
                    code: hr.0 as u32,
                });
            }
        }

        Ok(absorbed_rects)
    }

    /// Submits an asynchronous background scene rebuild for `(rects, zoom_root, ui_tree_generation)`
    /// without blocking the calling UI thread.
    pub(crate) fn schedule_bg_scene_rebuild(
        &self,
        rects: Arc<Vec<TreemapRect>>,
        zoom_root: u32,
        ui_tree_generation: u64,
        vsp: &VspSessionFile,
        width_dip: f32,
        height_dip: f32,
        dpi_scale: f32,
    ) {
        let (w, h, scale) = sanitize_dimensions(width_dip, height_dip, dpi_scale);
        let (pixel_w, pixel_h) = pixel_dimensions(w, h, scale);
        let desired_key = SceneCacheKey {
            zoom_root,
            ui_tree_generation,
            pixel_width: pixel_w,
            pixel_height: pixel_h,
            dpi_scale_bits: scale.to_bits(),
            rect_count: rects.len(),
        };

        if *self.cached_key.lock() == Some(desired_key) {
            return;
        }

        let worker_guard = self.bg_worker.lock();
        let Some(worker) = worker_guard.as_ref() else {
            return;
        };
        if worker.shared.busy.load(Ordering::Acquire) {
            return;
        }

        let labels = extract_top_labels(&rects, vsp);
        let epoch = worker.shared.epoch.load(Ordering::Acquire);
        let job = BgJob {
            source: BgJobSource::Ready { rects, labels },
            key: desired_key,
            width_dip: w,
            height_dip: h,
            dpi_scale: scale,
            epoch,
        };
        let mut g = worker.shared.lock.lock();
        g.0 = Some(job);
        worker.shared.cvar.notify_one();
    }

    /// Submits an asynchronous background layout + scene rebuild (`compute_squarified_treemap` + D2D)
    /// without acquiring `tree_lock` or rasterizing on the calling UI thread.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn schedule_bg_layout_and_scene_rebuild(
        &self,
        vsp: &Arc<VspSessionFile>,
        ext_stats: &Arc<ExtStatsManager>,
        zoom_root: u32,
        ui_tree_generation: u64,
        width_dip: f32,
        height_dip: f32,
        dpi_scale: f32,
    ) {
        let (w, h, scale) = sanitize_dimensions(width_dip, height_dip, dpi_scale);
        let (pixel_w, pixel_h) = pixel_dimensions(w, h, scale);
        let desired_key = SceneCacheKey {
            zoom_root,
            ui_tree_generation,
            pixel_width: pixel_w,
            pixel_height: pixel_h,
            dpi_scale_bits: scale.to_bits(),
            rect_count: 0,
        };

        let worker_guard = self.bg_worker.lock();
        let Some(worker) = worker_guard.as_ref() else {
            return;
        };
        if worker.shared.busy.load(Ordering::Acquire) {
            return;
        }

        let epoch = worker.shared.epoch.load(Ordering::Acquire);
        let job = BgJob {
            source: BgJobSource::Deferred {
                vsp: Arc::clone(vsp),
                ext_stats: Arc::clone(ext_stats),
            },
            key: desired_key,
            width_dip: w,
            height_dip: h,
            dpi_scale: scale,
            epoch,
        };
        let mut g = worker.shared.lock.lock();
        g.0 = Some(job);
        worker.shared.cvar.notify_one();
    }
}

fn extract_top_labels(rects: &[TreemapRect], vsp: &VspSessionFile) -> Vec<LabelSpec> {
    let mut candidates: Vec<(usize, f32)> = Vec::with_capacity(64);
    for (idx, item) in rects.iter().enumerate() {
        if item.is_leaf_or_pruned
            && item.w >= LABEL_MIN_WIDTH_DIP
            && item.h >= LABEL_MIN_HEIGHT_DIP
        {
            candidates.push((idx, item.w * item.h));
        }
    }
    if candidates.len() > MAX_DRAWN_LABELS {
        candidates.select_nth_unstable_by(MAX_DRAWN_LABELS - 1, |a, b| b.1.total_cmp(&a.1));
        candidates.truncate(MAX_DRAWN_LABELS);
    }

    let pool = vsp.string_pool();
    let arena = vsp.node_arena();
    let mut labels = Vec::with_capacity(candidates.len());
    for (rect_idx, _) in candidates {
        let item = &rects[rect_idx];
        if let Some(node) = arena.get(item.node_idx)
            && let Some(name) = pool.get_str(node.name_offset, node.name_len)
            && !name.is_empty()
        {
            let truncated: String = name.chars().take(MAX_LABEL_CHARS).collect();
            labels.push(LabelSpec {
                x: item.x,
                y: item.y,
                w: item.w,
                h: item.h,
                text: truncated,
            });
        }
    }
    labels
}

fn spawn_bg_worker(
    d2d_device: &ID2D1Device,
    text_format: &IDWriteTextFormat,
) -> Result<BgWorker, VspError> {
    // SAFETY: Creating a secondary `ID2D1DeviceContext` on the same multi-threaded `ID2D1Device`.
    let bg_ctx = unsafe {
        d2d_device
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .map_err(|e| VspError::Win32 {
                context: "ID2D1Device::CreateDeviceContext(bg)",
                code: e.code().0 as u32,
            })?
    };
    // SAFETY: Setting grayscale text antialiasing on `bg_ctx`.
    unsafe {
        bg_ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    }
    let (bg_solid_brush, bg_cushion_brush) = create_brushes(&bg_ctx)?;

    let mut bg = BgD2dContext {
        d2d_ctx: bg_ctx,
        text_format: text_format.clone(),
        solid_brush: bg_solid_brush,
        cushion_brush: bg_cushion_brush,
        base_bitmap: None,
        pixel_buf: Vec::new(),
        utf16_scratch: Vec::with_capacity(64),
        last_dims: (0, 0, 0),
    };

    let shared = Arc::new(BgWorkerShared {
        lock: Mutex::new((None, false)),
        cvar: Condvar::new(),
        busy: AtomicBool::new(false),
        epoch: AtomicU64::new(0),
        pending_scene: Mutex::new(None),
    });
    let bg_shared = Arc::clone(&shared);

    let handle = std::thread::Builder::new()
        .name("velospace-d2d-bg".to_owned())
        .spawn(move || {
            loop {
                let job = {
                    let mut g = bg_shared.lock.lock();
                    while g.0.is_none() && !g.1 {
                        bg_shared.cvar.wait(&mut g);
                    }
                    if g.1 {
                        break;
                    }
                    g.0.take()
                };
                let Some(job) = job else {
                    continue;
                };
                let job_epoch = job.epoch;
                if job_epoch != bg_shared.epoch.load(Ordering::Acquire) {
                    continue;
                }
                bg_shared.busy.store(true, Ordering::Release);
                if let Ok((bmp, key, built_rects)) = rasterize_scene_on_bg(&mut bg, job)
                    && key.pixel_width > 0
                    && key.pixel_height > 0
                {
                    let mut pending_guard = bg_shared.pending_scene.lock();
                    // Only publish if resize/invalidation epoch did not advance during work.
                    if job_epoch == bg_shared.epoch.load(Ordering::Acquire) {
                        *pending_guard = Some(PendingScene {
                            bitmap: bmp,
                            key,
                            epoch: job_epoch,
                            rects: built_rects,
                        });
                    }
                }
                bg_shared.busy.store(false, Ordering::Release);
            }
        })
        .map_err(VspError::Io)?;

    Ok(BgWorker {
        shared,
        handle: Some(handle),
    })
}

fn rasterize_scene_on_bg(
    bg: &mut BgD2dContext,
    job: BgJob,
) -> Result<(ID2D1Bitmap1, SceneCacheKey, Option<Arc<Vec<TreemapRect>>>), VspError> {
    let pw = job.key.pixel_width;
    let ph = job.key.pixel_height;
    let dpi_bits = job.key.dpi_scale_bits;
    if bg.last_dims != (pw, ph, dpi_bits) || bg.base_bitmap.is_none() {
        bg.base_bitmap = Some(create_source_bitmap(&bg.d2d_ctx, pw, ph, job.dpi_scale)?);
        bg.last_dims = (pw, ph, dpi_bits);
    }

    let (rects, labels, built_rects) = match job.source {
        BgJobSource::Ready { rects, labels } => (rects, labels, None),
        BgJobSource::Deferred { vsp, ext_stats } => {
            let computed = Arc::new(compute_squarified_treemap(
                &vsp,
                &ext_stats,
                job.key.zoom_root,
                job.width_dip,
                job.height_dip,
            ));
            let lbls = extract_top_labels(&computed, &vsp);
            drop(vsp);
            drop(ext_stats);
            (Arc::clone(&computed), lbls, Some(computed))
        }
    };

    let mut final_key = job.key;
    final_key.rect_count = rects.len();

    let scene_bmp = create_offscreen_target_bitmap(&bg.d2d_ctx, pw, ph, job.dpi_scale)?;
    let scene_img: ID2D1Image = scene_bmp.cast().map_err(|e| VspError::Win32 {
        context: "ID2D1Bitmap1::cast(ID2D1Image, bg)",
        code: e.code().0 as u32,
    })?;
    let base_bmp = bg.base_bitmap.as_ref().expect("created above");

    rasterize_base_pixels(
        &rects,
        &mut bg.pixel_buf,
        pw,
        ph,
        job.dpi_scale,
        base_bmp,
    )?;

    let dpi = 96.0 * job.dpi_scale;
    // SAFETY: `bg.d2d_ctx` is owned exclusively by this background thread and uses `MULTI_THREADED` factory.
    unsafe {
        bg.d2d_ctx.SetDpi(dpi, dpi);
        bg.d2d_ctx.SetTarget(&scene_img);
        bg.d2d_ctx.BeginDraw();
        draw_scene_commands(
            &bg.d2d_ctx,
            base_bmp,
            &bg.solid_brush,
            &bg.cushion_brush,
            &bg.text_format,
            &rects,
            &labels,
            &mut bg.utf16_scratch,
            job.width_dip,
            job.height_dip,
        );
        let end_res = bg.d2d_ctx.EndDraw(None, None);
        bg.d2d_ctx.SetTarget(None);
        end_res.map_err(|e| VspError::Win32 {
            context: "ID2D1DeviceContext::EndDraw(bg_scene)",
            code: e.code().0 as u32,
        })?;
    }

    Ok((scene_bmp, final_key, built_rects))
}

fn rebuild_scene_cache_sync(
    res: &mut D2dResources,
    rects: &[TreemapRect],
    vsp: &VspSessionFile,
    pixel_w: u32,
    pixel_h: u32,
    key: SceneCacheKey,
) -> Result<(), VspError> {
    if res.scene_cache_bitmap.is_none() {
        let bmp = create_offscreen_target_bitmap(&res.d2d_ctx, pixel_w, pixel_h, res.dpi_scale)?;
        res.scene_cache_bitmap = Some(bmp);
    }
    if res.base_bitmap.is_none() {
        let base_bmp = create_source_bitmap(&res.d2d_ctx, pixel_w, pixel_h, res.dpi_scale)?;
        res.base_bitmap = Some(base_bmp);
    }

    let scene_bmp = res.scene_cache_bitmap.as_ref().expect("created above");
    let base_bmp = res.base_bitmap.as_ref().expect("created above");
    let scene_img: ID2D1Image = scene_bmp.cast().map_err(|e| VspError::Win32 {
        context: "ID2D1Bitmap1::cast(ID2D1Image, scene)",
        code: e.code().0 as u32,
    })?;
    let main_img: ID2D1Image = res
        .target_bitmap
        .as_ref()
        .ok_or(VspError::InvalidArgument("missing target_bitmap"))?
        .cast()
        .map_err(|e| VspError::Win32 {
            context: "ID2D1Bitmap1::cast(ID2D1Image, main)",
            code: e.code().0 as u32,
        })?;

    rasterize_base_pixels(
        rects,
        &mut res.pixel_buf,
        pixel_w,
        pixel_h,
        res.dpi_scale,
        base_bmp,
    )?;

    let labels = extract_top_labels(rects, vsp);
    let ctx = &res.d2d_ctx;

    // SAFETY: `scene_img` is a `D2D1_BITMAP_OPTIONS_TARGET` bitmap on `ctx`; we always restore
    // `main_img` as the target before returning.
    unsafe {
        ctx.SetTarget(&scene_img);
        ctx.BeginDraw();
        draw_scene_commands(
            ctx,
            base_bmp,
            &res.solid_brush,
            &res.cushion_brush,
            &res.text_format,
            rects,
            &labels,
            &mut res.utf16_scratch,
            res.width_dip,
            res.height_dip,
        );
        let end_res = ctx.EndDraw(None, None);
        ctx.SetTarget(&main_img);
        end_res.map_err(|e| VspError::Win32 {
            context: "ID2D1DeviceContext::EndDraw(scene_cache)",
            code: e.code().0 as u32,
        })?;
    }

    res.scene_cache_key = Some(key);
    Ok(())
}

fn rasterize_base_pixels(
    rects: &[TreemapRect],
    pixel_buf: &mut Vec<u32>,
    pixel_w: u32,
    pixel_h: u32,
    dpi_scale: f32,
    base_bmp: &ID2D1Bitmap1,
) -> Result<(), VspError> {
    let pw = pixel_w as usize;
    let ph = pixel_h as usize;
    let needed_pixels = pw.saturating_mul(ph);
    if pixel_buf.len() != needed_pixels {
        pixel_buf.resize(needed_pixels, 0);
    }
    let bg_bgra = rgba_to_premul_bgra_u32(0x181A_1FFF);
    pixel_buf.fill(bg_bgra);

    let pw_f = pixel_w as f32;
    let ph_f = pixel_h as f32;
    for item in rects {
        if !item.is_leaf_or_pruned || item.w <= 0.0 || item.h <= 0.0 {
            continue;
        }
        let x0 = (item.x * dpi_scale).round().clamp(0.0, pw_f) as usize;
        let x1 = ((item.x + item.w) * dpi_scale).round().clamp(0.0, pw_f) as usize;
        let y0 = (item.y * dpi_scale).round().clamp(0.0, ph_f) as usize;
        let y1 = ((item.y + item.h) * dpi_scale).round().clamp(0.0, ph_f) as usize;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let col = rgba_to_premul_bgra_u32(item.color_rgba);
        for row_idx in y0..y1 {
            let row_start = row_idx * pw;
            pixel_buf[row_start + x0..row_start + x1].fill(col);
        }
    }

    // SAFETY: `pixel_buf` holds `pw * ph` BGRA32 pixels matching `base_bmp` (`pixel_w x pixel_h`).
    unsafe {
        base_bmp
            .CopyFromMemory(None, pixel_buf.as_ptr().cast(), pixel_w * 4)
            .map_err(|e| VspError::Win32 {
                context: "ID2D1Bitmap1::CopyFromMemory",
                code: e.code().0 as u32,
            })
    }
}

/// # Safety
/// Caller must have an active `BeginDraw()` session on `ctx` with a valid target bitmap, and
/// all passed resources must belong to the same `ID2D1Device`.
#[allow(clippy::too_many_arguments)]
unsafe fn draw_scene_commands(
    ctx: &ID2D1DeviceContext,
    base_bmp: &ID2D1Bitmap1,
    solid_brush: &ID2D1SolidColorBrush,
    cushion_brush: &ID2D1LinearGradientBrush,
    text_format: &IDWriteTextFormat,
    rects: &[TreemapRect],
    labels: &[LabelSpec],
    utf16_scratch: &mut Vec<u16>,
    width_dip: f32,
    height_dip: f32,
) {
    let border_color = rgba_to_d2d(0x1012_16AA);
    let container_border = rgba_to_d2d(0xFFFF_FF24);
    let text_color = rgba_to_d2d(0xF6F8_FAFF);
    let full_dip_rect = D2D_RECT_F {
        left: 0.0,
        top: 0.0,
        right: width_dip,
        bottom: height_dip,
    };

    // SAFETY: Preconditions enforced by caller contract.
    unsafe {
        ctx.DrawBitmap(
            base_bmp,
            Some(&full_dip_rect),
            1.0,
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            None,
            None,
        );

        for item in rects {
            if item.w <= 0.0 || item.h <= 0.0 {
                continue;
            }
            if item.is_leaf_or_pruned {
                if item.w >= CUSHION_BORDER_MIN_DIM_DIP && item.h >= CUSHION_BORDER_MIN_DIM_DIP {
                    let d2d_rect = D2D_RECT_F {
                        left: item.x,
                        top: item.y,
                        right: item.x + item.w,
                        bottom: item.y + item.h,
                    };
                    cushion_brush.SetStartPoint(Vector2 {
                        X: item.x,
                        Y: item.y,
                    });
                    cushion_brush.SetEndPoint(Vector2 {
                        X: item.x + item.w,
                        Y: item.y + item.h,
                    });
                    ctx.FillRectangle(&d2d_rect, cushion_brush);

                    solid_brush.SetColor(&border_color);
                    ctx.DrawRectangle(&d2d_rect, solid_brush, 1.0, None);
                }
            } else if item.w >= 24.0 && item.h >= 24.0 {
                let d2d_rect = D2D_RECT_F {
                    left: item.x,
                    top: item.y,
                    right: item.x + item.w,
                    bottom: item.y + item.h,
                };
                solid_brush.SetColor(&container_border);
                ctx.DrawRectangle(&d2d_rect, solid_brush, 1.0, None);
            }
        }

        let label_pill_color = rgba_to_d2d(0x0B0F_1766);
        for lbl in labels {
            utf16_scratch.clear();
            utf16_scratch.extend(lbl.text.encode_utf16());
            if !utf16_scratch.is_empty() {
                let pill_bottom = (lbl.y + 20.0).min(lbl.y + lbl.h - 1.0);
                if pill_bottom > lbl.y + 2.0 && lbl.w > 8.0 {
                    let pill_rect = D2D_RECT_F {
                        left: lbl.x + 1.0,
                        top: lbl.y + 1.0,
                        right: lbl.x + lbl.w - 1.0,
                        bottom: pill_bottom,
                    };
                    solid_brush.SetColor(&label_pill_color);
                    ctx.FillRectangle(&pill_rect, solid_brush);
                }

                let text_rect = D2D_RECT_F {
                    left: lbl.x + 6.0,
                    top: lbl.y + 3.0,
                    right: lbl.x + lbl.w - 5.0,
                    bottom: (lbl.y + 20.0).min(lbl.y + lbl.h - 2.0),
                };
                solid_brush.SetColor(&text_color);
                ctx.DrawText(
                    utf16_scratch,
                    text_format,
                    &text_rect,
                    solid_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }
    }
}

fn sanitize_dimensions(width: f32, height: f32, dpi_scale: f32) -> (f32, f32, f32) {
    let w = if width.is_finite() {
        width.max(1.0)
    } else {
        1.0
    };
    let h = if height.is_finite() {
        height.max(1.0)
    } else {
        1.0
    };
    let s = if dpi_scale.is_finite() {
        dpi_scale.clamp(0.5, 8.0)
    } else {
        1.0
    };
    (w, h, s)
}

fn pixel_dimensions(width_dip: f32, height_dip: f32, dpi_scale: f32) -> (u32, u32) {
    let pw = (width_dip * dpi_scale).round().clamp(1.0, 16384.0) as u32;
    let ph = (height_dip * dpi_scale).round().clamp(1.0, 16384.0) as u32;
    (pw, ph)
}

fn create_brushes(
    d2d_ctx: &ID2D1DeviceContext,
) -> Result<(ID2D1SolidColorBrush, ID2D1LinearGradientBrush), VspError> {
    let init_color = rgba_to_d2d(0xFFFF_FFFF);
    // SAFETY: `d2d_ctx` is valid and `init_color` is valid.
    let solid_brush = unsafe {
        d2d_ctx
            .CreateSolidColorBrush(&init_color, None)
            .map_err(|e| VspError::Win32 {
                context: "ID2D1RenderTarget::CreateSolidColorBrush",
                code: e.code().0 as u32,
            })?
    };

    let stops = [
        D2D1_GRADIENT_STOP {
            position: 0.0,
            color: D2D1_COLOR_F {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.22,
            },
        },
        D2D1_GRADIENT_STOP {
            position: 0.45,
            color: D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            },
        },
        D2D1_GRADIENT_STOP {
            position: 1.0,
            color: D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.30,
            },
        },
    ];
    // SAFETY: `stops` is a valid stack slice and `d2d_ctx` is valid.
    let stop_collection = unsafe {
        d2d_ctx
            .CreateGradientStopCollection(
                &stops,
                D2D1_COLOR_SPACE_SRGB,
                D2D1_COLOR_SPACE_SRGB,
                D2D1_BUFFER_PRECISION_8BPC_UNORM,
                D2D1_EXTEND_MODE_CLAMP,
                D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
            )
            .map_err(|e| VspError::Win32 {
                context: "ID2D1DeviceContext::CreateGradientStopCollection",
                code: e.code().0 as u32,
            })?
    };
    let grad_props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
        startPoint: Vector2 { X: 0.0, Y: 0.0 },
        endPoint: Vector2 { X: 1.0, Y: 1.0 },
    };
    // SAFETY: `stop_collection` is valid and owned by the same `d2d_ctx`.
    let cushion_brush = unsafe {
        d2d_ctx
            .CreateLinearGradientBrush(&grad_props, None, &stop_collection)
            .map_err(|e| VspError::Win32 {
                context: "ID2D1RenderTarget::CreateLinearGradientBrush",
                code: e.code().0 as u32,
            })?
    };
    Ok((solid_brush, cushion_brush))
}

fn create_base_resources(
    width_dip: f32,
    height_dip: f32,
    dpi_scale: f32,
) -> Result<D2dResources, VspError> {
    let feature_levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];

    let mut d3d_device_opt: Option<ID3D11Device> = None;
    // SAFETY: Standard D3D11 hardware device creation with `BGRA_SUPPORT` for Direct2D interop.
    let hw_res = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut d3d_device_opt),
            None,
            None,
        )
    };
    if hw_res.is_err() || d3d_device_opt.is_none() {
        // Fallback to WARP software rasterizer for headless/VM environments without hardware GPU.
        // SAFETY: Standard D3D11 WARP device creation with `BGRA_SUPPORT`.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut d3d_device_opt),
                None,
                None,
            )
            .map_err(|e| VspError::Win32 {
                context: "D3D11CreateDevice(WARP)",
                code: e.code().0 as u32,
            })?;
        }
    }
    let d3d_device = d3d_device_opt.ok_or(VspError::Win32 {
        context: "D3D11CreateDevice(null device)",
        code: 0x8000_4005,
    })?;

    let dxgi_device: IDXGIDevice = d3d_device.cast().map_err(|e| VspError::Win32 {
        context: "ID3D11Device::cast(IDXGIDevice)",
        code: e.code().0 as u32,
    })?;

    // SAFETY: Creating a multi-threaded `ID2D1Factory1`.
    let d2d_factory: ID2D1Factory1 =
        unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None) }.map_err(|e| {
            VspError::Win32 {
                context: "D2D1CreateFactory",
                code: e.code().0 as u32,
            }
        })?;

    // SAFETY: `dxgi_device` is valid and matches `d2d_factory`.
    let d2d_device = unsafe {
        d2d_factory
            .CreateDevice(&dxgi_device)
            .map_err(|e| VspError::Win32 {
                context: "ID2D1Factory1::CreateDevice",
                code: e.code().0 as u32,
            })?
    };

    // SAFETY: Creating `ID2D1DeviceContext` from `d2d_device`.
    let d2d_ctx = unsafe {
        d2d_device
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .map_err(|e| VspError::Win32 {
                context: "ID2D1Device::CreateDeviceContext",
                code: e.code().0 as u32,
            })?
    };
    // SAFETY: Setting grayscale text antialiasing avoids ClearType subpixel passes on PREMULTIPLIED targets.
    unsafe {
        d2d_ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    }

    // SAFETY: Creating shared DirectWrite factory.
    let dwrite_factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
        .map_err(|e| VspError::Win32 {
            context: "DWriteCreateFactory",
            code: e.code().0 as u32,
        })?;

    // SAFETY: Creating `Segoe UI` 11 DIP single-line ellipsis-trimmed text format.
    let text_format = unsafe {
        dwrite_factory
            .CreateTextFormat(
                w!("Segoe UI"),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                11.0,
                w!("en-us"),
            )
            .or_else(|_| {
                dwrite_factory.CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    11.0,
                    w!(""),
                )
            })
            .map_err(|e| VspError::Win32 {
                context: "IDWriteFactory::CreateTextFormat",
                code: e.code().0 as u32,
            })?
    };
    // SAFETY: Configuring single-line no-wrap and character-granularity ellipsis trimming on `text_format`.
    unsafe {
        let _ = text_format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let trimming = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            delimiter: 0,
            delimiterCount: 0,
        };
        let sign = dwrite_factory.CreateEllipsisTrimmingSign(&text_format).ok();
        let _ = text_format.SetTrimming(&trimming, sign.as_ref());
    }

    let (solid_brush, cushion_brush) = create_brushes(&d2d_ctx)?;

    Ok(D2dResources {
        _d3d_device: d3d_device,
        dxgi_device,
        _d2d_factory: d2d_factory,
        d2d_device,
        d2d_ctx,
        _dwrite_factory: dwrite_factory,
        text_format,
        solid_brush,
        cushion_brush,
        swapchain: None,
        target_bitmap: None,
        base_bitmap: None,
        pixel_buf: Vec::new(),
        scene_cache_bitmap: None,
        scene_cache_key: None,
        width_dip,
        height_dip,
        dpi_scale,
        utf16_scratch: Vec::with_capacity(260),
    })
}

fn create_source_bitmap(
    d2d_ctx: &ID2D1DeviceContext,
    pixel_w: u32,
    pixel_h: u32,
    dpi_scale: f32,
) -> Result<ID2D1Bitmap1, VspError> {
    let dpi = 96.0 * dpi_scale;
    let bmp_props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: dpi,
        dpiY: dpi,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: core::mem::ManuallyDrop::new(None),
    };
    // SAFETY: `d2d_ctx` is valid and `pixel_w`/`pixel_h` are >= 1.
    unsafe {
        d2d_ctx
            .CreateBitmap(
                D2D_SIZE_U {
                    width: pixel_w,
                    height: pixel_h,
                },
                None,
                0,
                &bmp_props,
            )
            .map_err(|e| VspError::Win32 {
                context: "ID2D1DeviceContext::CreateBitmap(source)",
                code: e.code().0 as u32,
            })
    }
}

fn create_offscreen_target_bitmap(
    d2d_ctx: &ID2D1DeviceContext,
    pixel_w: u32,
    pixel_h: u32,
    dpi_scale: f32,
) -> Result<ID2D1Bitmap1, VspError> {
    let dpi = 96.0 * dpi_scale;
    let bmp_props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: dpi,
        dpiY: dpi,
        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
        colorContext: core::mem::ManuallyDrop::new(None),
    };
    // SAFETY: `d2d_ctx` is valid and `pixel_w`/`pixel_h` are >= 1.
    unsafe {
        d2d_ctx
            .CreateBitmap(
                D2D_SIZE_U {
                    width: pixel_w,
                    height: pixel_h,
                },
                None,
                0,
                &bmp_props,
            )
            .map_err(|e| VspError::Win32 {
                context: "ID2D1DeviceContext::CreateBitmap(offscreen)",
                code: e.code().0 as u32,
            })
    }
}

fn attach_offscreen_target(res: &mut D2dResources) -> Result<(), VspError> {
    let (pixel_w, pixel_h) = pixel_dimensions(res.width_dip, res.height_dip, res.dpi_scale);
    let dpi = 96.0 * res.dpi_scale;
    // SAFETY: `res.d2d_ctx` is valid.
    unsafe {
        res.d2d_ctx.SetDpi(dpi, dpi);
    }
    let bmp = create_offscreen_target_bitmap(&res.d2d_ctx, pixel_w, pixel_h, res.dpi_scale)?;
    let img: ID2D1Image = bmp.cast().map_err(|e| VspError::Win32 {
        context: "ID2D1Bitmap1::cast(ID2D1Image)",
        code: e.code().0 as u32,
    })?;
    // SAFETY: `img` was created on `res.d2d_ctx`.
    unsafe {
        res.d2d_ctx.SetTarget(&img);
    }
    res.target_bitmap = Some(bmp);
    Ok(())
}

fn bind_swapchain_to_panel(
    swapchain_panel_unk: *mut c_void,
    swapchain: &IDXGISwapChain1,
) -> Result<(), VspError> {
    // SAFETY: `swapchain_panel_unk` is a non-null `IUnknown*` whose lifetime is managed by the
    // WinUI 3 caller; `from_raw_borrowed` borrows it without releasing on drop.
    let unk = unsafe { IUnknown::from_raw_borrowed(&swapchain_panel_unk) }
        .ok_or(VspError::InvalidArgument("null swapchain_panel_unk"))?;

    let dxgi_sc: IDXGISwapChain = swapchain.cast().map_err(|e| VspError::Win32 {
        context: "IDXGISwapChain1::cast(IDXGISwapChain)",
        code: e.code().0 as u32,
    })?;

    if let Ok(winui3_native) = unk.cast::<ISwapChainPanelNativeWinUI3>() {
        // SAFETY: `winui3_native` is a valid `ISwapChainPanelNative` interface and `dxgi_sc` is valid.
        unsafe { winui3_native.SetSwapChain(dxgi_sc.as_raw()).ok() }.map_err(|e| {
            VspError::Win32 {
                context: "ISwapChainPanelNative(WinUI3)::SetSwapChain",
                code: e.code().0 as u32,
            }
        })?;
        return Ok(());
    }

    let uwp_native = unk
        .cast::<ISwapChainPanelNativeUwp>()
        .map_err(|e| VspError::Win32 {
            context: "QueryInterface(ISwapChainPanelNative)",
            code: e.code().0 as u32,
        })?;
    // SAFETY: `uwp_native` is a valid `ISwapChainPanelNative` interface and `dxgi_sc` is valid.
    unsafe { uwp_native.SetSwapChain(dxgi_sc.as_raw()).ok() }.map_err(|e| VspError::Win32 {
        context: "ISwapChainPanelNative(UWP)::SetSwapChain",
        code: e.code().0 as u32,
    })?;
    Ok(())
}

fn apply_dpi_and_matrix(
    d2d_ctx: &ID2D1DeviceContext,
    swapchain: &IDXGISwapChain1,
    dpi_scale: f32,
) -> Result<(), VspError> {
    let dpi = 96.0 * dpi_scale;
    // SAFETY: `d2d_ctx` is valid.
    unsafe {
        d2d_ctx.SetDpi(dpi, dpi);
    }
    if let Ok(sc2) = swapchain.cast::<IDXGISwapChain2>() {
        let inv = 1.0 / dpi_scale;
        let matrix = DXGI_MATRIX_3X2_F {
            _11: inv,
            _12: 0.0,
            _21: 0.0,
            _22: inv,
            _31: 0.0,
            _32: 0.0,
        };
        // SAFETY: `sc2` is a composition swapchain and `matrix` is finite scale-only.
        unsafe {
            sc2.SetMatrixTransform(&matrix).map_err(|e| VspError::Win32 {
                context: "IDXGISwapChain2::SetMatrixTransform",
                code: e.code().0 as u32,
            })?;
        }
    }
    Ok(())
}

fn create_swapchain_target_bitmap(
    d2d_ctx: &ID2D1DeviceContext,
    swapchain: &IDXGISwapChain1,
    dpi_scale: f32,
) -> Result<ID2D1Bitmap1, VspError> {
    // SAFETY: Buffer 0 exists on a 2-buffer swapchain.
    let surface: IDXGISurface = unsafe {
        swapchain.GetBuffer(0).map_err(|e| VspError::Win32 {
            context: "IDXGISwapChain1::GetBuffer(0)",
            code: e.code().0 as u32,
        })?
    };
    let dpi = 96.0 * dpi_scale;
    let bmp_props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: dpi,
        dpiY: dpi,
        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        colorContext: core::mem::ManuallyDrop::new(None),
    };
    // SAFETY: `surface` is a valid DXGI backbuffer surface and `bmp_props` matches `B8G8R8A8_UNORM`.
    unsafe {
        d2d_ctx
            .CreateBitmapFromDxgiSurface(&surface, Some(&bmp_props))
            .map_err(|e| VspError::Win32 {
                context: "ID2D1DeviceContext::CreateBitmapFromDxgiSurface",
                code: e.code().0 as u32,
            })
    }
}

#[inline]
fn rgba_to_premul_bgra_u32(rgba: u32) -> u32 {
    let a = rgba & 0xFF;
    let r = (rgba >> 24) & 0xFF;
    let g = (rgba >> 16) & 0xFF;
    let b = (rgba >> 8) & 0xFF;
    if a == 0xFF {
        (0xFF << 24) | (r << 16) | (g << 8) | b
    } else if a == 0 {
        0
    } else {
        let rp = (r * a + 127) / 255;
        let gp = (g * a + 127) / 255;
        let bp = (b * a + 127) / 255;
        (a << 24) | (rp << 16) | (gp << 8) | bp
    }
}

#[inline]
fn rgba_to_d2d(rgba: u32) -> D2D1_COLOR_F {
    let r = ((rgba >> 24) & 0xFF) as f32 / 255.0;
    let g = ((rgba >> 16) & 0xFF) as f32 / 255.0;
    let b = ((rgba >> 8) & 0xFF) as f32 / 255.0;
    let a = (rgba & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F { r, g, b, a }
}
