//! Windows.Graphics.Capture (`WGC`) + D3D11 3-second sliding-lease hot frame pool.
//! Eliminates black screens on Chrome / Electron / Qt / WeChat 4.x (`PrintWindow` fallback on
//! offscreen `CreateDesktopW` or legacy hosts) while honoring `ZERO_IDLE_OVERHEAD` (0 FPS & 0
//! streams after 3s inactivity).

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anycu_core::Rect;
use image::{
    ImageBuffer, ImageEncoder, Rgba,
    codecs::{
        jpeg::JpegEncoder,
        png::{CompressionType, FilterType, PngEncoder},
    },
    imageops,
};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};
use windows::core::Interface;

use crate::PlatformError;
use crate::windows::win32::hwnd_from_u64;

#[derive(Clone)]
struct D3dContext {
    device: ID3D11Device,
    immediate: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
}

// SAFETY: Access to `ID3D11DeviceContext` and WinRT `IDirect3DDevice` is serialized behind Mutexes
// inside `WgcBurstStreamPool`, and D3D11/WinRT objects are created under MTA (`RO_INIT_MULTITHREADED`).
unsafe impl Send for D3dContext {}
unsafe impl Sync for D3dContext {}

fn ensure_winrt_init() {
    // Best-effort: ignore RPC_E_CHANGED_MODE when the thread already initialized COM as STA.
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
}

fn create_d3d_context() -> Result<D3dContext, PlatformError> {
    ensure_winrt_init();
    let mut device: Option<ID3D11Device> = None;
    let mut immediate: Option<ID3D11DeviceContext> = None;

    let mut res = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut immediate),
        )
    };
    if res.is_err() {
        res = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut immediate),
            )
        };
    }
    res.map_err(|e| PlatformError::Internal(format!("D3D11CreateDevice failed: {e}")))?;

    let device = device.ok_or_else(|| PlatformError::Internal("missing ID3D11Device".into()))?;
    let immediate =
        immediate.ok_or_else(|| PlatformError::Internal("missing ID3D11DeviceContext".into()))?;
    let dxgi: IDXGIDevice = device
        .cast()
        .map_err(|e| PlatformError::Internal(format!("cast IDXGIDevice failed: {e}")))?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }.map_err(|e| {
        PlatformError::Internal(format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))
    })?;
    let winrt_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|e| PlatformError::Internal(format!("cast IDirect3DDevice failed: {e}")))?;

    Ok(D3dContext {
        device,
        immediate,
        winrt_device,
    })
}

#[derive(Debug, Clone)]
pub struct WgcFrame {
    pub rgba: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub captured_at: Instant,
}

struct ActiveWgcSlot {
    last_access: Instant,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    expected_size: (i32, i32),
    latest: Option<WgcFrame>,
}

// SAFETY: Owned by `WgcBurstStreamPool::slots: Mutex<...>` using free-threaded WinRT capture pool.
unsafe impl Send for ActiveWgcSlot {}
unsafe impl Sync for ActiveWgcSlot {}

impl Drop for ActiveWgcSlot {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl ActiveWgcSlot {
    fn close(self) {
        drop(self);
    }
}

pub struct WgcBurstStreamPool {
    lease_ttl: Duration,
    ctx: Mutex<Option<D3dContext>>,
    d3d_io_lock: Mutex<()>,
    slots: Mutex<HashMap<u64, ActiveWgcSlot>>,
    failed_cooldown: Mutex<HashMap<u64, Instant>>,
    reaper_running: Arc<AtomicBool>,
}

impl WgcBurstStreamPool {
    pub fn new(lease_ttl: Duration) -> Self {
        Self {
            lease_ttl,
            ctx: Mutex::new(None),
            d3d_io_lock: Mutex::new(()),
            slots: Mutex::new(HashMap::new()),
            failed_cooldown: Mutex::new(HashMap::new()),
            reaper_running: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn active_stream_count(&self) -> usize {
        self.slots.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn ensure_context(&self) -> Result<D3dContext, PlatformError> {
        let mut guard = self.ctx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref c) = *guard {
            return Ok(c.clone());
        }
        let fresh = create_d3d_context()?;
        *guard = Some(fresh.clone());
        Ok(fresh)
    }

    pub fn expire_stale_entries(&self) -> usize {
        let mut evicted = Vec::new();
        let remaining = {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let ttl = self.lease_ttl;
            let stale: Vec<u64> = guard
                .iter()
                .filter_map(|(&wid, slot)| {
                    if slot.last_access.elapsed() >= ttl {
                        Some(wid)
                    } else {
                        None
                    }
                })
                .collect();
            for wid in stale {
                if let Some(slot) = guard.remove(&wid) {
                    evicted.push(slot);
                }
            }
            guard.len()
        };
        for slot in evicted {
            slot.close();
        }
        remaining
    }

    fn spawn_reaper_if_needed(self: &Arc<Self>) {
        if self
            .reaper_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let pool = Arc::clone(self);
        let tick = (self.lease_ttl / 3).clamp(Duration::from_millis(50), Duration::from_secs(1));
        let _ = std::thread::Builder::new()
            .name("anycu-wgc-reaper".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(tick);
                    let remaining = pool.expire_stale_entries();
                    if remaining == 0 {
                        pool.reaper_running.store(false, Ordering::Release);
                        if pool.active_stream_count() == 0 {
                            break;
                        }
                        if pool
                            .reaper_running
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            });
    }

    pub fn capture_window_rgba(
        self: &Arc<Self>,
        hwnd_u64: u64,
        max_width: Option<u32>,
    ) -> Result<(Arc<Vec<u8>>, u32, u32), PlatformError> {
        {
            let mut cd = self.failed_cooldown.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&until) = cd.get(&hwnd_u64) {
                if Instant::now() < until {
                    return Err(PlatformError::Internal(
                        "WGC in cooldown; using PrintWindow".into(),
                    ));
                }
                cd.remove(&hwnd_u64);
            }
        }
        let hwnd = hwnd_from_u64(hwnd_u64)?;
        if unsafe { IsIconic(hwnd) }.as_bool() {
            return Err(PlatformError::WindowMinimized);
        }
        let d3d = self.ensure_context()?;
        let mut rc = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rc) }
            .map_err(|e| PlatformError::Internal(format!("GetWindowRect failed: {e}")))?;
        let win_w = (rc.right - rc.left).max(2);
        let win_h = (rc.bottom - rc.top).max(2);

        let need_start = {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = guard.get_mut(&hwnd_u64) {
                slot.last_access = Instant::now();
                if slot.expected_size != (win_w, win_h) {
                    let _ = slot.pool.Recreate(
                        &d3d.winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        1,
                        SizeInt32 {
                            Width: win_w,
                            Height: win_h,
                        },
                    );
                    slot.expected_size = (win_w, win_h);
                }
                false
            } else {
                true
            }
        };

        if need_start {
            let slot = create_wgc_slot(&d3d, hwnd, win_w, win_h)?;
            {
                let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                guard.insert(hwnd_u64, slot);
            }
            self.spawn_reaper_if_needed();
        }

        // Poll without holding `self.slots.lock()` across `sleep` so concurrent windows never stall.
        let mut polled_frame = None;
        let mut cached_latest = None;
        for attempt in 0..11 {
            let (polled, latest) = {
                let guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                let slot = guard
                    .get(&hwnd_u64)
                    .ok_or_else(|| PlatformError::NotFound("WGC slot closed".into()))?;
                (slot.pool.TryGetNextFrame().ok(), slot.latest.clone())
            };
            if polled.is_some() || latest.is_some() {
                polled_frame = polled;
                cached_latest = latest;
                break;
            }
            if attempt < 10 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let raw_frame = match (polled_frame, cached_latest) {
            (Some(winrt_frame), _) => {
                let surface = winrt_frame.Surface().map_err(|e| {
                    PlatformError::Internal(format!("WGC frame.Surface failed: {e}"))
                })?;
                let (rgba, w, h) = {
                    let _io_guard = self.d3d_io_lock.lock().unwrap_or_else(|e| e.into_inner());
                    readback_surface_rgba(&d3d, &surface)?
                };
                let cached = WgcFrame {
                    rgba: Arc::new(rgba),
                    width: w,
                    height: h,
                    captured_at: Instant::now(),
                };
                if let Some(slot) = self
                    .slots
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&hwnd_u64)
                {
                    slot.latest = Some(cached.clone());
                }
                cached
            }
            (None, Some(cached)) => cached,
            (None, None) => {
                if let Some(dead) = self
                    .slots
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&hwnd_u64)
                {
                    dead.close();
                }
                let mut cd = self.failed_cooldown.lock().unwrap_or_else(|e| e.into_inner());
                if cd.len() >= 128 {
                    cd.clear();
                }
                cd.insert(hwnd_u64, Instant::now() + Duration::from_secs(10));
                return Err(PlatformError::Internal(
                    "WGC frame not ready within 50ms".into(),
                ));
            }
        };

        if let Some(max_w) = max_width
            && raw_frame.width > max_w
        {
            let ratio = f64::from(max_w) / f64::from(raw_frame.width);
            let nw = max_w.max(2);
            let nh = ((f64::from(raw_frame.height) * ratio).round() as u32).max(2);
            if let Some(img) = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(
                raw_frame.width,
                raw_frame.height,
                (*raw_frame.rgba).clone(),
            ) {
                let scaled = imageops::resize(&img, nw, nh, imageops::FilterType::Triangle);
                return Ok((Arc::new(scaled.into_raw()), nw, nh));
            }
        }

        Ok((raw_frame.rgba, raw_frame.width, raw_frame.height))
    }
}

fn create_wgc_slot(
    d3d: &D3dContext,
    hwnd: HWND,
    width: i32,
    height: i32,
) -> Result<ActiveWgcSlot, PlatformError> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| {
            PlatformError::Internal(format!("IGraphicsCaptureItemInterop factory failed: {e}"))
        })?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow::<GraphicsCaptureItem>(hwnd) }
        .map_err(|e| PlatformError::Internal(format!("WGC CreateForWindow failed: {e}")))?;

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &d3d.winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        SizeInt32 {
            Width: width.max(2),
            Height: height.max(2),
        },
    )
    .map_err(|e| PlatformError::Internal(format!("WGC CreateFreeThreaded failed: {e}")))?;

    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|e| PlatformError::Internal(format!("WGC CreateCaptureSession failed: {e}")))?;

    // Best-effort zero-interference hints (Win10 2004 / Win11+): hide cursor and yellow capture border.
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);

    session
        .StartCapture()
        .map_err(|e| PlatformError::Internal(format!("WGC StartCapture failed: {e}")))?;

    Ok(ActiveWgcSlot {
        last_access: Instant::now(),
        pool,
        session,
        expected_size: (width, height),
        latest: None,
    })
}

fn readback_surface_rgba<P: Interface>(
    d3d: &D3dContext,
    surface: &P,
) -> Result<(Vec<u8>, u32, u32), PlatformError> {
    let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| {
        PlatformError::Internal(format!("IDirect3DDxgiInterfaceAccess cast failed: {e}"))
    })?;
    let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }
        .map_err(|e| PlatformError::Internal(format!("GetInterface<ID3D11Texture2D> failed: {e}")))?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut desc) };
    let w = desc.Width.max(1);
    let h = desc.Height.max(1);

    let mut staging_desc = desc;
    staging_desc.Usage = D3D11_USAGE_STAGING;
    staging_desc.BindFlags = 0;
    staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    staging_desc.MiscFlags = 0;
    staging_desc.SampleDesc.Count = 1;

    let mut staging_opt: Option<ID3D11Texture2D> = None;
    unsafe {
        d3d.device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))
    }
    .map_err(|e| PlatformError::Internal(format!("CreateTexture2D staging failed: {e}")))?;
    let staging = staging_opt
        .ok_or_else(|| PlatformError::Internal("CreateTexture2D returned None".into()))?;

    let dst_res: ID3D11Resource = staging
        .cast()
        .map_err(|e| PlatformError::Internal(e.to_string()))?;
    let src_res: ID3D11Resource = src_tex
        .cast()
        .map_err(|e| PlatformError::Internal(e.to_string()))?;
    unsafe { d3d.immediate.CopyResource(&dst_res, &src_res) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { d3d.immediate.Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|e| PlatformError::Internal(format!("D3D11 Map staging texture failed: {e}")))?;

    let row_bytes = (w as usize)
        .checked_mul(4)
        .ok_or_else(|| PlatformError::Internal("WGC row byte size overflow".into()))?;
    let total_bytes = row_bytes
        .checked_mul(h as usize)
        .ok_or_else(|| PlatformError::Internal("WGC frame byte size overflow".into()))?;
    let pitch = mapped.RowPitch as usize;
    let src_ptr = mapped.pData as *const u8;
    let span_ok = (h as usize)
        .checked_sub(1)
        .and_then(|last| last.checked_mul(pitch))
        .and_then(|off| off.checked_add(row_bytes))
        .is_some();
    if src_ptr.is_null() || pitch < row_bytes || !span_ok {
        unsafe { d3d.immediate.Unmap(&dst_res, 0) };
        return Err(PlatformError::Internal(format!(
            "invalid WGC mapped staging buffer (null={}, pitch={pitch}, row_bytes={row_bytes})",
            src_ptr.is_null()
        )));
    }
    let mut rgba = vec![0u8; total_bytes];
    for y in 0..(h as usize) {
        let row_src = unsafe { std::slice::from_raw_parts(src_ptr.add(y * pitch), row_bytes) };
        let row_dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
        crate::windows_logic::copy_bgra_as_rgba(row_src, row_dst, true);
    }
    unsafe { d3d.immediate.Unmap(&dst_res, 0) };

    Ok((rgba, w, h))
}

static GLOBAL_WGC_POOL: OnceLock<Arc<WgcBurstStreamPool>> = OnceLock::new();

pub fn global_wgc_pool() -> &'static Arc<WgcBurstStreamPool> {
    GLOBAL_WGC_POOL.get_or_init(|| Arc::new(WgcBurstStreamPool::new(Duration::from_secs(3))))
}

/// Captures a window via WGC 3s sliding burst pool when `allow_wgc` is true, falling back
/// transparently to `PrintWindow(PW_RENDERFULLCONTENT)` on offscreen `HDESK` or legacy environments.
pub fn capture_burst_or_fallback_rgba(
    hwnd_u64: u64,
    max_width: Option<u32>,
    allow_wgc: bool,
) -> Result<(Arc<Vec<u8>>, u32, u32), PlatformError> {
    if allow_wgc
        && let Ok(res) = global_wgc_pool().capture_window_rgba(hwnd_u64, max_width)
    {
        return Ok(res);
    }
    let (rgba, w, h) = crate::windows::win32::capture_window_print_window_rgba(hwnd_u64)?;
    if let Some(max_w) = max_width
        && w > max_w
    {
        let ratio = f64::from(max_w) / f64::from(w);
        let nw = max_w.max(2);
        let nh = ((f64::from(h) * ratio).round() as u32).max(2);
        if let Some(img) = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(w, h, rgba) {
            let scaled = imageops::resize(&img, nw, nh, imageops::FilterType::Triangle);
            return Ok((Arc::new(scaled.into_raw()), nw, nh));
        }
        return Err(PlatformError::Internal("invalid PrintWindow RGBA buffer".into()));
    }
    Ok((Arc::new(rgba), w, h))
}

/// Captures `hwnd_u64` like [`capture_burst_or_fallback_rgba`], then alpha-composites visible
/// same-process popups stacked above it (menus / dropdowns such as the WeChat 4.x `+` menu live in
/// separate untitled top-level windows that per-window capture would otherwise omit). The output
/// keeps the main window's pixel space, so screenshot coordinates and OCR mapping stay unchanged.
pub fn capture_with_popups_or_fallback_rgba(
    hwnd_u64: u64,
    max_width: Option<u32>,
    allow_wgc: bool,
) -> Result<WindowCapture, PlatformError> {
    let base = capture_burst_or_fallback_rgba(hwnd_u64, max_width, allow_wgc)?;
    let (main_bounds, overlays) = crate::windows::win32::same_app_popups_above(hwnd_u64)
        .or_else(|| crate::windows::win32::window_bounds_by_hwnd(hwnd_u64).map(|b| (b, Vec::new())))
        .ok_or_else(|| PlatformError::NotFound("capture window bounds unavailable".into()))?;
    if main_bounds.width <= 0.0 || main_bounds.height <= 0.0 || base.1 == 0 || base.2 == 0 {
        return Err(PlatformError::NotFound("empty capture window".into()));
    }
    if overlays.is_empty() || main_bounds.width <= 1.0 || main_bounds.height <= 1.0 {
        return Ok(WindowCapture {
            frame: base,
            window: main_bounds,
            regions: Vec::new(),
        });
    }
    let (arc, w, h) = base;
    // Never mutate a frame shared with the WGC hot pool cache.
    let mut buf = Arc::try_unwrap(arc).unwrap_or_else(|shared| (*shared).clone());
    let scale_x = f64::from(w) / main_bounds.width;
    let mut regions = Vec::new();
    for ov in overlays
        .iter()
        .take(crate::windows_logic::MAX_POPUP_OVERLAYS)
        .rev()
    {
        let target_w = ((ov.bounds.width * scale_x).round() as u32).clamp(2, 4096);
        match capture_burst_or_fallback_rgba(ov.hwnd, Some(target_w), allow_wgc) {
            Ok((ov_rgba, ov_w, ov_h)) => {
                crate::windows_logic::composite_overlay_rgba(
                    &mut buf,
                    w,
                    h,
                    main_bounds,
                    &ov_rgba,
                    ov_w,
                    ov_h,
                    ov.bounds,
                );
                let key = format!("{}{}", crate::windows_logic::POPUP_KEY_PREFIX, ov.hwnd);
                if let Some(region) =
                    anycu_core::CapturedRegion::from_rgba(ov.bounds, key, ov_w, ov_h, &ov_rgba)
                {
                    regions.push(region);
                }
            }
            Err(e) => tracing::debug!("popup overlay {} capture skipped: {e}", ov.hwnd),
        }
    }
    regions.reverse();
    Ok(WindowCapture {
        frame: (Arc::new(buf), w, h),
        window: main_bounds,
        regions,
    })
}

pub struct WindowCapture {
    pub frame: (Arc<Vec<u8>>, u32, u32),
    pub window: Rect,
    pub regions: Vec<anycu_core::CapturedRegion>,
}

impl WindowCapture {
    pub fn encode(
        self,
        crop: Option<Rect>,
        raw: bool,
        jpeg: bool,
    ) -> Result<(EncodedCapture, crate::CapturedFrame), PlatformError> {
        let (rgba, w, h) = self.frame;
        let encoded = encode_rgba_with_options(rgba, w, h, crop, raw, jpeg)?;
        let geometry = crate::CapturedFrame::from_pixels(
            self.window,
            (w, h),
            encoded.origin,
            (encoded.width, encoded.height),
            self.regions,
        );
        Ok((encoded, geometry))
    }
}

pub struct EncodedCapture {
    origin: (u32, u32),
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub raw_rgba: Option<Vec<u8>>,
    pub width: u32,
    pub height: u32,
}

pub fn encode_rgba_with_options(
    rgba_arc: Arc<Vec<u8>>,
    full_w: u32,
    full_h: u32,
    crop: Option<Rect>,
    include_raw_rgba: bool,
    fast_jpeg: bool,
) -> Result<EncodedCapture, PlatformError> {
    let (origin, final_w, final_h, cropped_opt) = if let Some(c) = crop {
        let sx = (c.x.round() as i64).clamp(0, full_w as i64) as u32;
        let sy = (c.y.round() as i64).clamp(0, full_h as i64) as u32;
        if sx >= full_w || sy >= full_h {
            return Err(PlatformError::NotFound(
                "crop outside captured window".into(),
            ));
        }
        let sw = (c.width.round() as u32).clamp(1, full_w.saturating_sub(sx).max(1));
        let sh = (c.height.round() as u32).clamp(1, full_h.saturating_sub(sy).max(1));
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_raw(full_w, full_h, (*rgba_arc).clone()).ok_or_else(|| {
                PlatformError::Internal("invalid RGBA frame dimensions".into())
            })?;
        let cropped = imageops::crop_imm(&img, sx, sy, sw, sh)
            .to_image()
            .into_raw();
        ((sx, sy), sw, sh, Some(cropped))
    } else {
        ((0, 0), full_w, full_h, None)
    };

    let rgba_slice: &[u8] = cropped_opt.as_deref().unwrap_or(rgba_arc.as_slice());

    let (bytes, mime) = if fast_jpeg {
        let mut rgb = Vec::with_capacity((final_w as usize) * (final_h as usize) * 3);
        for px in rgba_slice.as_chunks::<4>().0 {
            rgb.extend_from_slice(&px[..3]);
        }
        let mut jpeg_bytes = Vec::new();
        let encoder = JpegEncoder::new_with_quality(Cursor::new(&mut jpeg_bytes), 80);
        encoder
            .write_image(&rgb, final_w, final_h, image::ExtendedColorType::Rgb8)
            .map_err(|e| PlatformError::Internal(format!("JPEG encode failed: {e}")))?;
        (jpeg_bytes, "image/jpeg")
    } else {
        let mut png_bytes = Vec::new();
        let encoder = PngEncoder::new_with_quality(
            Cursor::new(&mut png_bytes),
            CompressionType::Fast,
            FilterType::Sub,
        );
        encoder
            .write_image(rgba_slice, final_w, final_h, image::ExtendedColorType::Rgba8)
            .map_err(|e| PlatformError::Internal(format!("PNG encode failed: {e}")))?;
        (png_bytes, "image/png")
    };

    let raw_out = if include_raw_rgba {
        Some(match cropped_opt {
            Some(buf) => buf,
            None => Arc::try_unwrap(rgba_arc).unwrap_or_else(|shared| (*shared).clone()),
        })
    } else {
        None
    };

    Ok(EncodedCapture {
        origin,
        bytes,
        mime,
        raw_rgba: raw_out,
        width: final_w,
        height: final_h,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_view_uses_clipped_pixels_and_capture_origin() {
        let capture = WindowCapture {
            frame: (Arc::new(vec![255; 8 * 6 * 4]), 8, 6),
            window: Rect {
                x: -100.,
                y: 30.,
                width: 16.,
                height: 12.,
            },
            regions: Vec::new(),
        };
        let crop = Rect {
            x: 2.7,
            y: 1.,
            width: 8.,
            height: 3.,
        };
        let (png, frame) = capture.encode(Some(crop), false, false).unwrap();
        let image = image::load_from_memory(&png.bytes).unwrap();
        assert_eq!((image.width(), image.height()), (5, 3));
        assert_eq!(
            frame.view,
            Rect {
                x: -94.,
                y: 32.,
                width: 10.,
                height: 6.,
            }
        );
    }
}
