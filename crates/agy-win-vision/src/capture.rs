use crate::canvas::RawBitmap;
use crate::hooks::SafetyController;
use crate::ocr::{ensure_winrt_initialized, match_ocr_targets, recognize_bitmap, OcrScanResult};
use crate::types::{
    enumerate_displays, extended_frame_bounds, foreground_owns, hwnd_from_isize, hwnd_to_isize,
    is_valid_window, is_window_cleanly_visible_on_screen, is_window_minimized, is_window_visible,
    json_bool, json_i32, json_str, root_window_from_point, trim_ellipsis, virtual_screen_bounds,
    window_rect, PointI, RectI,
};
use agy_protocol::{annotate_png, AgyError, AgyResult, SomBounds, SomMark};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{BOOL, HANDLE, HWND, LPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ, HMONITOR, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::RoGetActivationFactory;
use windows::Win32::UI::WindowsAndMessaging::EnumWindows;
use windows_core::{Interface, HSTRING};

pub const MAX_CAPTURE_PIXELS: i64 = 16_000_000;
pub const CAPTURE_TTL: Duration = Duration::from_secs(10);
pub const MAX_STORED_CAPTURES: usize = 8;
const MAX_WARM_WGC_SLOTS: usize = 4;
const WARM_WGC_IDLE_TTL: Duration = Duration::from_secs(15);
const WGC_FRAME_POOL_BUFFERS: i32 = 2;

// --- Persistent D3D11 + Warm WinRT `Windows.Graphics.Capture` Engine ---

struct WarmWgcSlot {
    hwnd_raw: isize,
    size: SizeInt32,
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    arrived: Arc<(Mutex<bool>, Condvar)>,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    last_bitmap: RawBitmap,
    last_used: Instant,
}

impl Drop for WarmWgcSlot {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

struct SharedD3d11State {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    win_device: IDirect3DDevice,
    warm_slots: Vec<WarmWgcSlot>,
}

// SAFETY: `ID3D11Device` and `CreateDirect3D11DeviceFromDXGIDevice`'s `IDirect3DDevice` are agile/free-threaded,
// and `ID3D11DeviceContext` plus cached `WarmWgcSlot` pools/staging textures are strictly serialized behind
// `SHARED_D3D11`'s `Mutex` lock (`d3d11_gate`) so they are never accessed concurrently by more than one thread.
unsafe impl Send for SharedD3d11State {}

static SHARED_D3D11: OnceLock<Mutex<Option<SharedD3d11State>>> = OnceLock::new();

fn d3d11_gate() -> &'static Mutex<Option<SharedD3d11State>> {
    SHARED_D3D11.get_or_init(|| Mutex::new(None))
}

pub fn wgc_is_supported() -> bool {
    ensure_winrt_initialized();
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

pub fn dispose_shared_d3d11() {
    if let Ok(mut guard) = d3d11_gate().lock() {
        *guard = None;
    }
}

/// Returns the number of currently cached warm WGC window capture sessions.
pub fn warm_wgc_slot_count() -> usize {
    d3d11_gate()
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.warm_slots.len()))
        .unwrap_or(0)
}

fn ensure_shared_d3d11(
    slot: &mut Option<SharedD3d11State>,
) -> AgyResult<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice)> {
    if let Some(existing) = slot.as_ref() {
        // SAFETY: `GetDeviceRemovedReason` is a thread-safe COM status query on `ID3D11Device`.
        if unsafe { existing.device.GetDeviceRemovedReason() }.is_ok() {
            return Ok((
                existing.device.clone(),
                existing.context.clone(),
                existing.win_device.clone(),
            ));
        }
        *slot = None;
    }

    ensure_winrt_initialized();
    // SAFETY: Creates a D3D11 hardware (or WARP fallback) device with `BGRA_SUPPORT` and wraps its
    // `IDXGIDevice` into a WinRT `IDirect3DDevice`.
    unsafe {
        let feature_levels = [D3D_FEATURE_LEVEL_11_0];
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        let hw = D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device_opt),
            None,
            Some(&mut context_opt),
        );
        if hw.is_err() || device_opt.is_none() || context_opt.is_none() {
            device_opt = None;
            context_opt = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )
            .map_err(|e| {
                AgyError::new(
                    "CAPTURE_UNAVAILABLE",
                    format!("Could not initialize D3D11 capture device: {e}"),
                )
            })?;
        }

        let device = device_opt.ok_or_else(|| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "D3D11CreateDevice returned no device.",
            )
        })?;
        let context = context_opt.ok_or_else(|| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "D3D11CreateDevice returned no immediate context.",
            )
        })?;
        let dxgi: IDXGIDevice = device.cast().map_err(|e| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                format!("ID3D11Device->IDXGIDevice cast failed: {e}"),
            )
        })?;
        let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi).map_err(|e| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"),
            )
        })?;
        let win_device: IDirect3DDevice = inspectable.cast().map_err(|e| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                format!("IInspectable->IDirect3DDevice cast failed: {e}"),
            )
        })?;

        *slot = Some(SharedD3d11State {
            device: device.clone(),
            context: context.clone(),
            win_device: win_device.clone(),
            warm_slots: Vec::with_capacity(MAX_WARM_WGC_SLOTS),
        });
        Ok((device, context, win_device))
    }
}

fn create_wgc_item_for_window(hwnd: HWND) -> AgyResult<GraphicsCaptureItem> {
    ensure_winrt_initialized();
    // SAFETY: Activates `IGraphicsCaptureItemInterop` factory via WinRT `RoGetActivationFactory`
    // and requests a `GraphicsCaptureItem` for `hwnd`.
    unsafe {
        let interop: IGraphicsCaptureItemInterop = RoGetActivationFactory(&HSTRING::from(
            "Windows.Graphics.Capture.GraphicsCaptureItem",
        ))
        .map_err(|e| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                format!("GraphicsCaptureItem factory unavailable: {e}"),
            )
        })?;
        interop.CreateForWindow(hwnd).map_err(|e| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                format!("CreateForWindow failed for HWND: {e}"),
            )
        })
    }
}

fn create_wgc_item_for_monitor(hmonitor: HMONITOR) -> AgyResult<GraphicsCaptureItem> {
    ensure_winrt_initialized();
    // SAFETY: Activates `IGraphicsCaptureItemInterop` factory and creates a monitor capture item.
    unsafe {
        let interop: IGraphicsCaptureItemInterop = RoGetActivationFactory(&HSTRING::from(
            "Windows.Graphics.Capture.GraphicsCaptureItem",
        ))
        .map_err(|e| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                format!("GraphicsCaptureItem factory unavailable: {e}"),
            )
        })?;
        interop.CreateForMonitor(hmonitor).map_err(|e| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                format!("CreateForMonitor failed for HMONITOR: {e}"),
            )
        })
    }
}

fn read_wgc_frame_with_staging(
    frame: &Direct3D11CaptureFrame,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    staging_cache: &mut Option<(u32, u32, ID3D11Texture2D)>,
) -> AgyResult<RawBitmap> {
    let surface = frame.Surface().map_err(|e| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("Capture frame surface unavailable: {e}"),
        )
    })?;
    let content_size = frame.ContentSize().map_err(|e| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("Capture frame content size unavailable: {e}"),
        )
    })?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("IDirect3DDxgiInterfaceAccess cast failed: {e}"),
        )
    })?;

    // SAFETY: Extracts the underlying `ID3D11Texture2D`, copies it into a reusable CPU-readable
    // staging texture (reallocating only when dimensions change), maps row pitch safely into `Vec<u8>`,
    // and unmaps before returning.
    unsafe {
        let texture: ID3D11Texture2D = access.GetInterface().map_err(|e| {
            AgyError::new(
                "CAPTURE_UNAVAILABLE",
                format!("IDirect3DDxgiInterfaceAccess::GetInterface<ID3D11Texture2D> failed: {e}"),
            )
        })?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);

        let reuse = staging_cache
            .as_ref()
            .is_some_and(|(sw, sh, _)| *sw == desc.Width && *sh == desc.Height);
        if !reuse {
            let mut staging_desc = desc;
            staging_desc.Usage = D3D11_USAGE_STAGING;
            staging_desc.BindFlags = 0;
            staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            staging_desc.MiscFlags = 0;

            let mut staging_opt: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))
                .map_err(|e| {
                    AgyError::new(
                        "CAPTURE_UNAVAILABLE",
                        format!("CreateTexture2D staging failed: {e}"),
                    )
                })?;
            let created = staging_opt
                .ok_or_else(|| AgyError::new("CAPTURE_UNAVAILABLE", "Staging texture was null."))?;
            *staging_cache = Some((desc.Width, desc.Height, created));
        }
        let staging = staging_cache
            .as_ref()
            .map(|(_, _, t)| t)
            .ok_or_else(|| AgyError::new("CAPTURE_UNAVAILABLE", "Staging texture missing."))?;

        context.CopyResource(staging, &texture);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| {
                AgyError::new(
                    "CAPTURE_UNAVAILABLE",
                    format!("ID3D11DeviceContext::Map failed: {e}"),
                )
            })?;

        let copy_res = (|| -> AgyResult<RawBitmap> {
            let w = (content_size.Width.max(0) as u32).min(desc.Width);
            let h = (content_size.Height.max(0) as u32).min(desc.Height);
            if w == 0 || h == 0 || mapped.pData.is_null() {
                return Err(AgyError::new(
                    "CAPTURE_EMPTY",
                    "Window frame had empty dimensions.",
                ));
            }
            let row_bytes = (w as usize) * 4;
            let pitch = mapped.RowPitch as usize;
            if pitch < row_bytes {
                return Err(AgyError::new(
                    "CAPTURE_UNAVAILABLE",
                    "Mapped row pitch smaller than width.",
                ));
            }
            let mut bgra = vec![0u8; row_bytes * (h as usize)];
            let mut opaque = false;
            let base_ptr = mapped.pData as *const u8;
            for y in 0..(h as usize) {
                let src_row = std::slice::from_raw_parts(base_ptr.add(y * pitch), row_bytes);
                if !opaque {
                    for px in src_row.as_chunks::<4>().0 {
                        if px[3] != 0 {
                            opaque = true;
                            break;
                        }
                    }
                }
                let dst_start = y * row_bytes;
                bgra[dst_start..dst_start + row_bytes].copy_from_slice(src_row);
            }
            if !opaque {
                return Err(AgyError::new(
                    "CAPTURE_EMPTY",
                    "Window frame contains no visible pixels.",
                ));
            }
            Ok(RawBitmap {
                width: w,
                height: h,
                bgra,
            })
        })();

        context.Unmap(staging, 0);
        copy_res
    }
}

fn read_wgc_frame(
    frame: &Direct3D11CaptureFrame,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
) -> AgyResult<RawBitmap> {
    let mut staging = None;
    read_wgc_frame_with_staging(frame, device, context, &mut staging)
}

fn take_latest_wgc_frame(pool: &Direct3D11CaptureFramePool) -> Option<Direct3D11CaptureFrame> {
    let mut latest: Option<Direct3D11CaptureFrame> = None;
    while let Ok(frame) = pool.TryGetNextFrame() {
        if let Some(prev) = latest.replace(frame) {
            let _ = prev.Close();
        }
    }
    latest
}

fn wait_for_wgc_frame(
    pool: &Direct3D11CaptureFramePool,
    arrived: &Arc<(Mutex<bool>, Condvar)>,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    staging_cache: &mut Option<(u32, u32, ID3D11Texture2D)>,
    timeout_ms: u32,
) -> AgyResult<RawBitmap> {
    let started = Instant::now();
    let budget = Duration::from_millis(timeout_ms as u64);
    let mut saw_empty = false;
    let safety = SafetyController::global();

    loop {
        safety.check()?;
        if let Some(frame) = take_latest_wgc_frame(pool) {
            let read = read_wgc_frame_with_staging(&frame, device, context, staging_cache);
            let _ = frame.Close();
            match read {
                Ok(bmp) => return Ok(bmp),
                Err(err) if err.code == "CAPTURE_EMPTY" => {
                    saw_empty = true;
                }
                Err(err) => return Err(err),
            }
        }
        let elapsed = started.elapsed();
        if elapsed >= budget {
            return Err(AgyError::new(
                if saw_empty {
                    "CAPTURE_EMPTY"
                } else {
                    "CAPTURE_TIMEOUT"
                },
                if saw_empty {
                    "Windows returned only transparent window frames. No point-input token was created."
                } else {
                    "No capture frame arrived before timeout. No screen fallback was used."
                },
            ));
        }
        let wait_for = (budget - elapsed).min(Duration::from_millis(25));
        let (lock, cv) = &**arrived;
        if let Ok(mut ready) = lock.lock() {
            *ready = false;
            let _ = cv.wait_timeout(ready, wait_for);
        }
    }
}

fn prune_warm_wgc_slots(slots: &mut Vec<WarmWgcSlot>) {
    let now = Instant::now();
    slots.retain(|s| {
        now.duration_since(s.last_used) <= WARM_WGC_IDLE_TTL
            && is_valid_window(hwnd_from_isize(s.hwnd_raw))
    });
}

fn capture_window_with_warm_wgc(
    guard: &mut Option<SharedD3d11State>,
    hwnd: HWND,
    timeout_ms: u32,
) -> AgyResult<RawBitmap> {
    let (device, context, win_device) = ensure_shared_d3d11(guard)?;
    let hwnd_raw = hwnd_to_isize(hwnd);

    // 1. Try existing warm WGC slot (avoids 60-150ms CreateCaptureSession/StartCapture cold start).
    let warm_hit = if let Some(state) = guard.as_mut() {
        prune_warm_wgc_slots(&mut state.warm_slots);
        if let Some(pos) = state.warm_slots.iter().position(|s| s.hwnd_raw == hwnd_raw) {
            let mut slot = state.warm_slots.swap_remove(pos);
            let cur_size = slot.item.Size().ok();
            let valid_size = cur_size.filter(|sz| {
                sz.Width > 0
                    && sz.Height > 0
                    && (sz.Width as i64) * (sz.Height as i64) <= MAX_CAPTURE_PIXELS
            });
            let outcome = match valid_size {
                Some(sz) => {
                    let resized = sz.Width != slot.size.Width || sz.Height != slot.size.Height;
                    if !resized {
                        // Fast warm path for same-size window: take latest frame immediately if queued,
                        // wait up to 1 VSync (16ms), or reuse `last_bitmap` if DWM surface is unchanged.
                        let mut frame_opt = take_latest_wgc_frame(&slot.pool);
                        if frame_opt.is_none() {
                            let (lock, cv) = &*slot.arrived;
                            if let Ok(mut ready) = lock.lock() {
                                *ready = false;
                                let _ = cv.wait_timeout(ready, Duration::from_millis(16));
                            }
                            frame_opt = take_latest_wgc_frame(&slot.pool);
                        }
                        if let Some(frame) = frame_opt {
                            let read = read_wgc_frame_with_staging(
                                &frame,
                                &device,
                                &context,
                                &mut slot.staging,
                            );
                            let _ = frame.Close();
                            match read {
                                Ok(bmp) => {
                                    slot.last_bitmap = bmp.clone();
                                    Ok(bmp)
                                }
                                Err(err) if err.code == "CAPTURE_EMPTY" => {
                                    SafetyController::global().check().map(|()| slot.last_bitmap.clone())
                                }
                                Err(err) => Err(err),
                            }
                        } else {
                            SafetyController::global().check().map(|()| slot.last_bitmap.clone())
                        }
                    } else {
                        let recreated_ok = slot
                            .pool
                            .Recreate(
                                &win_device,
                                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                WGC_FRAME_POOL_BUFFERS,
                                sz,
                            )
                            .is_ok();
                        if recreated_ok {
                            slot.size = sz;
                            slot.staging = None;
                            wait_for_wgc_frame(
                                &slot.pool,
                                &slot.arrived,
                                &device,
                                &context,
                                &mut slot.staging,
                                timeout_ms.min(600),
                            )
                            .inspect(|bmp| {
                                slot.last_bitmap = bmp.clone();
                            })
                        } else {
                            Err(AgyError::new(
                                "CAPTURE_UNAVAILABLE",
                                "Warm WGC pool recreate failed.",
                            ))
                        }
                    }
                }
                None => Err(AgyError::new(
                    "CAPTURE_UNAVAILABLE",
                    "Warm WGC item size invalid.",
                )),
            };
            match outcome {
                Ok(bmp) => {
                    slot.last_used = Instant::now();
                    state.warm_slots.push(slot);
                    return Ok(bmp);
                }
                Err(err) if err.code == "USER_STOPPED" => return Err(err),
                Err(_) => {
                    // Drop dead/stale warm slot and fall through to clean cold session creation.
                    drop(slot);
                    Some(())
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    let _ = warm_hit;

    // 2. Cold path: create a 2-buffer free-threaded WGC session, capture first frame, and keep it warm.
    let item = create_wgc_item_for_window(hwnd)?;
    let size = item.Size().map_err(|e| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("GraphicsCaptureItem::Size failed: {e}"),
        )
    })?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            "Window capture reported empty dimensions.",
        ));
    }
    if (size.Width as i64) * (size.Height as i64) > MAX_CAPTURE_PIXELS {
        return Err(AgyError::new(
            "CAPTURE_TOO_LARGE",
            "Window exceeds the capture pixel budget.",
        ));
    }

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &win_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        WGC_FRAME_POOL_BUFFERS,
        size,
    )
    .map_err(|e| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("CreateFreeThreaded frame pool failed: {e}"),
        )
    })?;

    let arrived = Arc::new((Mutex::new(false), Condvar::new()));
    let arrived_clone = Arc::clone(&arrived);
    let _ = pool.FrameArrived(&TypedEventHandler::<
        Direct3D11CaptureFramePool,
        windows_core::IInspectable,
    >::new(move |_, _| {
        let (lock, cv) = &*arrived_clone;
        if let Ok(mut ready) = lock.lock() {
            *ready = true;
            cv.notify_all();
        }
        Ok(())
    }));

    let session = pool.CreateCaptureSession(&item).map_err(|e| {
        let _ = pool.Close();
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("CreateCaptureSession failed: {e}"),
        )
    })?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);

    if let Err(e) = session.StartCapture() {
        let _ = session.Close();
        let _ = pool.Close();
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("StartCapture failed: {e}"),
        ));
    }

    let mut staging = None;
    let res = wait_for_wgc_frame(&pool, &arrived, &device, &context, &mut staging, timeout_ms);
    match res {
        Ok(bmp) => {
            if let Some(state) = guard.as_mut() {
                prune_warm_wgc_slots(&mut state.warm_slots);
                while state.warm_slots.len() >= MAX_WARM_WGC_SLOTS {
                    if let Some((oldest_idx, _)) = state
                        .warm_slots
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, s)| s.last_used)
                    {
                        let _evicted = state.warm_slots.swap_remove(oldest_idx);
                    } else {
                        break;
                    }
                }
                state.warm_slots.push(WarmWgcSlot {
                    hwnd_raw,
                    size,
                    item,
                    pool,
                    session,
                    arrived,
                    staging,
                    last_bitmap: bmp.clone(),
                    last_used: Instant::now(),
                });
            } else {
                let _ = session.Close();
                let _ = pool.Close();
            }
            Ok(bmp)
        }
        Err(err) => {
            let _ = session.Close();
            let _ = pool.Close();
            Err(err)
        }
    }
}

fn capture_with_wgc_item(
    slot: &mut Option<SharedD3d11State>,
    item: &GraphicsCaptureItem,
    timeout_ms: u32,
) -> AgyResult<RawBitmap> {
    let (device, context, win_device) = ensure_shared_d3d11(slot)?;
    let size = item.Size().map_err(|e| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("GraphicsCaptureItem::Size failed: {e}"),
        )
    })?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            "Window capture reported empty dimensions.",
        ));
    }
    if (size.Width as i64) * (size.Height as i64) > MAX_CAPTURE_PIXELS {
        return Err(AgyError::new(
            "CAPTURE_TOO_LARGE",
            "Window exceeds the capture pixel budget.",
        ));
    }

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &win_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        size,
    )
    .map_err(|e| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("CreateFreeThreaded frame pool failed: {e}"),
        )
    })?;

    let arrived = Arc::new((Mutex::new(false), Condvar::new()));
    let arrived_clone = Arc::clone(&arrived);
    let _ = pool.FrameArrived(&TypedEventHandler::<
        Direct3D11CaptureFramePool,
        windows_core::IInspectable,
    >::new(move |_, _| {
        let (lock, cv) = &*arrived_clone;
        if let Ok(mut ready) = lock.lock() {
            *ready = true;
            cv.notify_all();
        }
        Ok(())
    }));

    let session = pool.CreateCaptureSession(item).map_err(|e| {
        let _ = pool.Close();
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("CreateCaptureSession failed: {e}"),
        )
    })?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    // Best-effort border suppression on Windows 11 21H2+
    let _ = session.SetIsBorderRequired(false);

    if let Err(e) = session.StartCapture() {
        let _ = session.Close();
        let _ = pool.Close();
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("StartCapture failed: {e}"),
        ));
    }

    let started = Instant::now();
    let budget = Duration::from_millis(timeout_ms as u64);
    let mut saw_empty = false;
    let safety = SafetyController::global();

    let result = loop {
        if let Err(stop_err) = safety.check() {
            break Err(stop_err);
        }
        if let Ok(frame) = pool.TryGetNextFrame() {
            let read = read_wgc_frame(&frame, &device, &context);
            let _ = frame.Close();
            match read {
                Ok(bmp) => break Ok(bmp),
                Err(err) if err.code == "CAPTURE_EMPTY" => {
                    saw_empty = true;
                }
                Err(err) => break Err(err),
            }
        }
        let elapsed = started.elapsed();
        if elapsed >= budget {
            break Err(AgyError::new(
                if saw_empty {
                    "CAPTURE_EMPTY"
                } else {
                    "CAPTURE_TIMEOUT"
                },
                if saw_empty {
                    "Windows returned only transparent window frames. No point-input token was created."
                } else {
                    "No capture frame arrived before timeout. No screen fallback was used."
                },
            ));
        }
        let wait_for = (budget - elapsed).min(Duration::from_millis(35));
        let (lock, cv) = &*arrived;
        if let Ok(mut ready) = lock.lock() {
            *ready = false;
            let _ = cv.wait_timeout(ready, wait_for);
        }
    };

    let _ = session.Close();
    let _ = pool.Close();
    result
}

/// Captures `hwnd` via Win32 `PrintWindow(PW_RENDERFULLCONTENT = 2)` fallback (`PrintWindow(0)` secondary).
pub fn capture_print_window(hwnd: HWND) -> AgyResult<RawBitmap> {
    let rect = extended_frame_bounds(hwnd)
        .ok_or_else(|| AgyError::new("CAPTURE_UNAVAILABLE", "Window has no capture area."))?;
    if rect.width() <= 0 || rect.height() <= 0 {
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            "Window has no capture area.",
        ));
    }
    if (rect.width() as i64) * (rect.height() as i64) > MAX_CAPTURE_PIXELS {
        return Err(AgyError::new(
            "CAPTURE_TOO_LARGE",
            "Window exceeds the capture pixel budget.",
        ));
    }

    let w = rect.width();
    let h = rect.height();
    // SAFETY: Allocates an offscreen memory DC + 32bpp DIBSection, invokes `PrintWindow` into it,
    // copies pixel bytes into `Vec<u8>`, and releases GDI handles before returning.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "Could not allocate PrintWindow memory DC.",
            ));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: (w * h * 4) as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let dib = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0)
            .map_err(|_| {
                let _ = DeleteDC(dc);
                AgyError::new("CAPTURE_UNAVAILABLE", "Could not allocate PrintWindow DIB.")
            })?;
        if dib.0.is_null() || bits.is_null() {
            if !dib.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            let _ = DeleteDC(dc);
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "PrintWindow DIB returned null buffer.",
            ));
        }
        let prev = SelectObject(dc, HGDIOBJ(dib.0));
        let ok = PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(2)).as_bool()
            || PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(0)).as_bool();
        if !ok {
            let _ = SelectObject(dc, prev);
            let _ = DeleteObject(HGDIOBJ(dib.0));
            let _ = DeleteDC(dc);
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "PrintWindow fallback failed.",
            ));
        }
        let len = (w as usize) * (h as usize) * 4;
        let bgra = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
        let _ = SelectObject(dc, prev);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(dc);

        let mut bmp = RawBitmap {
            width: w as u32,
            height: h as u32,
            bgra,
        };
        // GDI PrintWindow on classic Win32 windows often writes RGB with alpha=0; normalize alpha to 255.
        bmp.force_opaque_alpha();
        Ok(bmp)
    }
}

/// Captures visible screen pixels from `rect` via GDI `BitBlt(..., SRCCOPY)` (`CopyFromScreen` equivalent).
pub fn capture_screen_bitblt(rect: RectI) -> AgyResult<RawBitmap> {
    if rect.width() <= 0 || rect.height() <= 0 {
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            "Screen capture region is empty.",
        ));
    }
    if (rect.width() as i64) * (rect.height() as i64) > MAX_CAPTURE_PIXELS {
        return Err(AgyError::new(
            "CAPTURE_TOO_LARGE",
            "Choose a smaller capture region.",
        ));
    }
    let w = rect.width();
    let h = rect.height();
    // SAFETY: Acquires desktop screen DC via `GetDC(None)`, blits `rect` into an offscreen 32bpp DIBSection,
    // copies pixel bytes into `Vec<u8>`, and releases all GDI handles unconditionally.
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.0.is_null() {
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "Desktop screen DC is unavailable.",
            ));
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.0.is_null() {
            let _ = ReleaseDC(None, screen_dc);
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "Could not allocate screen memory DC.",
            ));
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: (w * h * 4) as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let dib = CreateDIBSection(
            mem_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            HANDLE::default(),
            0,
        );
        let Ok(dib) = dib else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "Could not allocate screen capture DIB.",
            ));
        };
        if dib.0.is_null() || bits.is_null() {
            if !dib.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "Screen capture DIB returned null buffer.",
            ));
        }
        let prev = SelectObject(mem_dc, HGDIOBJ(dib.0));
        let blt_res = BitBlt(mem_dc, 0, 0, w, h, screen_dc, rect.left, rect.top, SRCCOPY);
        let copy_res = if blt_res.is_ok() {
            let len = (w as usize) * (h as usize) * 4;
            let mut bmp = RawBitmap {
                width: w as u32,
                height: h as u32,
                bgra: std::slice::from_raw_parts(bits as *const u8, len).to_vec(),
            };
            bmp.force_opaque_alpha();
            Ok(bmp)
        } else {
            Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "Screen BitBlt capture failed.",
            ))
        };

        let _ = SelectObject(mem_dc, prev);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        copy_res
    }
}

/// Captures an occluded or foreground window in RAM using `Windows.Graphics.Capture` + D3D11 staging texture,
/// automatically retrying once on D3D11 device loss and falling back to `PrintWindow(PW_RENDERFULLCONTENT)`.
pub fn capture_window_wgc_or_printwindow(hwnd: HWND, timeout_ms: u32) -> AgyResult<RawBitmap> {
    if !wgc_is_supported() {
        return capture_print_window(hwnd);
    }
    let mut guard = d3d11_gate().lock().unwrap_or_else(|e| e.into_inner());
    let first_try = capture_window_with_warm_wgc(&mut guard, hwnd, timeout_ms);
    match first_try {
        Ok(bmp) => Ok(bmp),
        Err(err) if err.code == "USER_STOPPED" || err.code == "CAPTURE_TOO_LARGE" => Err(err),
        Err(_) => {
            // Reset shared D3D11 device + warm slots once and retry WGC, then fall back to PrintWindow.
            *guard = None;
            let retry = capture_window_with_warm_wgc(&mut guard, hwnd, timeout_ms);
            drop(guard);
            match retry {
                Ok(bmp) => Ok(bmp),
                Err(err) if err.code == "USER_STOPPED" || err.code == "CAPTURE_TOO_LARGE" => {
                    Err(err)
                }
                Err(_) => capture_print_window(hwnd),
            }
        }
    }
}

/// Captures a monitor via `BitBlt` (matching the strict protocol specification), with WGC `CreateForMonitor` fallback.
pub fn capture_monitor_bitblt_or_wgc(
    hmonitor_raw: isize,
    region: RectI,
    full_monitor: RectI,
) -> AgyResult<RawBitmap> {
    if let Ok(bmp) = capture_screen_bitblt(region) {
        return Ok(bmp);
    }
    if hmonitor_raw != 0 && wgc_is_supported() {
        let mut guard = d3d11_gate().lock().unwrap_or_else(|e| e.into_inner());
        let hmon = HMONITOR(hmonitor_raw as *mut c_void);
        if let Ok(item) = create_wgc_item_for_monitor(hmon) {
            if let Ok(full_bmp) = capture_with_wgc_item(&mut guard, &item, 2200) {
                let ox = (region.left - full_monitor.left).max(0) as u32;
                let oy = (region.top - full_monitor.top).max(0) as u32;
                let cw = (region.width() as u32).min(full_bmp.width.saturating_sub(ox));
                let ch = (region.height() as u32).min(full_bmp.height.saturating_sub(oy));
                return full_bmp.crop(ox, oy, cw, ch);
            }
        }
    }
    Err(AgyError::new(
        "CAPTURE_UNAVAILABLE",
        "Could not capture display pixels.",
    ))
}

// --- Hybrid UIA + OCR Set-of-Marks Fusion ---

#[derive(Debug, Clone)]
pub struct UiaMarkInput {
    pub reference: String,
    pub role: String,
    pub name: String,
    pub hint: Option<String>,
    pub screen_bounds: RectI,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkEntry {
    pub mark: u32,
    pub screen_x: i32,
    pub screen_y: i32,
    pub screen_bounds: RectI,
    pub reference: String,
    pub role: String,
    pub name: String,
}

pub fn parse_uia_controls_from_params(params: &Value, win_rect: RectI) -> Vec<UiaMarkInput> {
    let arr = params
        .get("uia_controls")
        .or_else(|| params.get("controls"))
        .and_then(Value::as_array);
    let Some(arr) = arr else {
        return Vec::new();
    };
    let window_relative = params
        .get("bounds_window_relative")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let reference = item
            .get("ref")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let role = item
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("control")
            .to_string();
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let hint = item
            .get("hint")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let b_val = item.get("screen_bounds").or_else(|| item.get("bounds"));
        let Some(b) = b_val else {
            continue;
        };
        let rect = if b.get("left").is_some() && b.get("right").is_some() {
            let l = b.get("left").and_then(Value::as_f64).unwrap_or(0.0).floor() as i32;
            let t = b.get("top").and_then(Value::as_f64).unwrap_or(0.0).floor() as i32;
            let r = b.get("right").and_then(Value::as_f64).unwrap_or(0.0).ceil() as i32;
            let bt = b
                .get("bottom")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .ceil() as i32;
            RectI::from_ltrb(l, t, r, bt)
        } else {
            let x = b.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let y = b.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            let w = b.get("width").and_then(Value::as_f64).unwrap_or(0.0);
            let h = b.get("height").and_then(Value::as_f64).unwrap_or(0.0);
            if w <= 0.0 || h <= 0.0 {
                continue;
            }
            let ox = if window_relative && item.get("screen_bounds").is_none() {
                win_rect.left
            } else {
                0
            };
            let oy = if window_relative && item.get("screen_bounds").is_none() {
                win_rect.top
            } else {
                0
            };
            RectI::from_ltrb(
                ox + x.floor() as i32,
                oy + y.floor() as i32,
                ox + (x + w).ceil() as i32,
                oy + (y + h).ceil() as i32,
            )
        };
        if rect.width() >= 6 && rect.height() >= 6 {
            out.push(UiaMarkInput {
                reference,
                role,
                name,
                hint,
                screen_bounds: rect,
            });
        }
    }
    out
}

/// Fuses UIA interactive controls + optional OCR phrases (deduplicating OCR phrases covered >=35% by UIA
/// or whose center falls inside a UIA box, plus `<=5px` center proximity deduplication) and draws
/// numbered Set-of-Marks badges onto `png_bytes` via `agy_protocol::annotate_png`.
pub fn fuse_and_annotate_som(
    png_bytes: &[u8],
    image_width: u32,
    image_height: u32,
    source_screen_rect: RectI,
    uia_controls: &[UiaMarkInput],
    hybrid_ocr: Option<&OcrScanResult>,
    max_marks: usize,
) -> AgyResult<(Vec<u8>, Vec<MarkEntry>, Vec<Value>)> {
    if source_screen_rect.is_empty() || image_width == 0 || image_height == 0 {
        return Ok((png_bytes.to_vec(), Vec::new(), Vec::new()));
    }

    let mut candidates: Vec<UiaMarkInput> = Vec::with_capacity(max_marks * 2);
    let mut uia_boxes: Vec<RectI> = Vec::with_capacity(uia_controls.len());

    for ctrl in uia_controls {
        if candidates.len() >= max_marks * 2 {
            break;
        }
        if ctrl.screen_bounds.width() < 6 || ctrl.screen_bounds.height() < 6 {
            continue;
        }
        if ctrl.screen_bounds.intersects(&source_screen_rect) {
            candidates.push(UiaMarkInput {
                reference: ctrl.reference.clone(),
                role: ctrl.role.clone(),
                name: trim_ellipsis(&ctrl.name, 120),
                hint: ctrl.hint.as_deref().map(|h| trim_ellipsis(h, 80)),
                screen_bounds: ctrl.screen_bounds,
            });
            uia_boxes.push(ctrl.screen_bounds);
        }
    }

    if let Some(scan) = hybrid_ocr {
        for phrase in &scan.phrases {
            if candidates.len() >= max_marks * 2 {
                break;
            }
            let pb = phrase.screen_bounds;
            if pb.width() < 6 || pb.height() < 6 {
                continue;
            }
            let area = (pb.width() as i64 * pb.height() as i64).max(1);
            let covered_by_uia = uia_boxes.iter().any(|ub| {
                if ub.contains_point(phrase.screen_x, phrase.screen_y) {
                    return true;
                }
                let inter = ub.intersect(&pb);
                !inter.is_empty()
                    && (inter.width() as i64 * inter.height() as i64) as f64 >= (area as f64) * 0.35
            });
            if !covered_by_uia {
                candidates.push(UiaMarkInput {
                    reference: String::new(),
                    role: "ocr_text".to_string(),
                    name: trim_ellipsis(&phrase.text, 120),
                    hint: None,
                    screen_bounds: pb,
                });
            }
        }
    }

    let scale_x = (image_width as f64) / (source_screen_rect.width() as f64);
    let scale_y = (image_height as f64) / (source_screen_rect.height() as f64);

    let mut entries: Vec<MarkEntry> = Vec::new();
    let mut public_marks: Vec<Value> = Vec::new();
    let mut som_marks: Vec<SomMark> = Vec::new();
    let mut used_centers: Vec<PointI> = Vec::new();

    for ctrl in candidates {
        if entries.len() >= max_marks {
            break;
        }
        let clipped = ctrl.screen_bounds.intersect(&source_screen_rect);
        if clipped.width() < 6 || clipped.height() < 6 {
            continue;
        }
        let cx = clipped.left + clipped.width() / 2;
        let cy = clipped.top + clipped.height() / 2;
        if used_centers
            .iter()
            .any(|pt| (pt.x - cx).abs() <= 5 && (pt.y - cy).abs() <= 5)
        {
            continue;
        }
        used_centers.push(PointI::new(cx, cy));

        let mark = (entries.len() + 1) as u32;
        entries.push(MarkEntry {
            mark,
            screen_x: cx,
            screen_y: cy,
            screen_bounds: clipped,
            reference: ctrl.reference.clone(),
            role: ctrl.role.clone(),
            name: ctrl.name.clone(),
        });

        let mut pub_obj = Map::new();
        pub_obj.insert("mark".to_string(), json!(mark));
        pub_obj.insert("role".to_string(), json!(ctrl.role));
        pub_obj.insert("name".to_string(), json!(ctrl.name));
        if ctrl.reference.is_empty() {
            pub_obj.insert("source".to_string(), json!("ocr"));
        } else {
            if ctrl.name.is_empty() {
                if let Some(hint) = ctrl.hint {
                    if !hint.is_empty() {
                        pub_obj.insert("hint".to_string(), json!(hint));
                    }
                }
            }
            pub_obj.insert("ref".to_string(), json!(ctrl.reference));
        }
        public_marks.push(Value::Object(pub_obj));

        let ix = ((clipped.left - source_screen_rect.left) as f64 * scale_x).round();
        let iy = ((clipped.top - source_screen_rect.top) as f64 * scale_y).round();
        let iw = ((clipped.width() as f64) * scale_x).round().max(4.0);
        let ih = ((clipped.height() as f64) * scale_y).round().max(4.0);
        som_marks.push(SomMark {
            mark,
            bounds: SomBounds {
                x: ix,
                y: iy,
                width: iw,
                height: ih,
            },
        });
    }

    let annotated = if som_marks.is_empty() {
        png_bytes.to_vec()
    } else {
        annotate_png(png_bytes, &som_marks)?
    };
    Ok((annotated, entries, public_marks))
}

// --- 10s Single-Use `CaptureStore` in RAM ---

#[derive(Debug, Clone)]
pub struct CaptureRecord {
    pub id: String,
    pub window_id: Option<String>,
    pub hwnd: Option<isize>,
    pub window_rect: Option<RectI>,
    pub source_rect: RectI,
    pub image_width: u32,
    pub image_height: u32,
    pub created_at: Instant,
    pub display_id: Option<String>,
    pub display_bounds: Option<RectI>,
    pub window_baselines: HashMap<String, RectI>,
    pub hwnd_baselines: HashMap<isize, RectI>,
    pub marks: Vec<MarkEntry>,
    pub ocr_scan: Option<OcrScanResult>,
}

pub struct CaptureStore {
    epoch: String,
    sequence: AtomicU64,
    records: Mutex<(VecDeque<String>, HashMap<String, CaptureRecord>)>,
}

impl Default for CaptureStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptureStore {
    pub fn new() -> Self {
        let simple = Uuid::new_v4().simple().to_string();
        Self {
            epoch: simple[..8].to_string(),
            sequence: AtomicU64::new(0),
            records: Mutex::new((VecDeque::new(), HashMap::new())),
        }
    }

    pub fn next_capture_id(&self) -> String {
        let seq = self.sequence.fetch_add(1, Ordering::AcqRel) + 1;
        format!("c-{}-{seq}", self.epoch)
    }

    pub fn prune(&self) {
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let (order, map) = &mut *guard;
        map.retain(|_, rec| rec.created_at.elapsed() <= CAPTURE_TTL);
        order.retain(|id| map.contains_key(id));
        while map.len() > MAX_STORED_CAPTURES {
            if let Some(oldest) = order.pop_front() {
                map.remove(&oldest);
            } else {
                break;
            }
        }
    }

    pub fn insert(&self, record: CaptureRecord) {
        self.prune();
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let id = record.id.clone();
        guard.0.retain(|x| x != &id);
        while guard.1.len() >= MAX_STORED_CAPTURES {
            if let Some(oldest) = guard.0.pop_front() {
                guard.1.remove(&oldest);
            } else {
                break;
            }
        }
        guard.0.push_back(id.clone());
        guard.1.insert(id, record);
    }

    pub fn get_fresh(&self, capture_id: &str) -> Option<CaptureRecord> {
        self.prune();
        let guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .1
            .get(capture_id)
            .filter(|rec| rec.created_at.elapsed() <= CAPTURE_TTL)
            .cloned()
    }

    pub fn consume(&self, capture_id: &str) -> Option<CaptureRecord> {
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        guard.0.retain(|x| x != capture_id);
        guard
            .1
            .remove(capture_id)
            .filter(|rec| rec.created_at.elapsed() <= CAPTURE_TTL)
    }

    /// Maps image `(x, y)` inside `capture_id` to verified screen coordinates for `window_id` / `hwnd`,
    /// validating 10s expiry, window ownership, unchanged window/display geometry, foreground ownership,
    /// and unobscured point hit-testing (`DesktopService.MapCapturePoint`).
    #[expect(
        clippy::too_many_arguments,
        reason = "Preserves explicit multi-parameter Win32 action signature"
    )]
    pub fn map_capture_point(
        &self,
        capture_id: &str,
        window_id: &str,
        hwnd_raw: isize,
        x: i32,
        y: i32,
        require_foreground: bool,
        consume_on_success: bool,
        is_owned_overlay: impl Fn(isize) -> bool,
    ) -> AgyResult<PointI> {
        let rec = self.get_fresh(capture_id).ok_or_else(|| {
            AgyError::new(
                "STALE_CAPTURE",
                "Capture is missing, expired, used, or belongs to another window. Capture again.",
            )
        })?;
        if let Some(rec_wid) = rec.window_id.as_deref() {
            if !window_id.is_empty() && rec_wid != window_id {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "Capture is missing, expired, used, or belongs to another window. Capture again.",
                ));
            }
        }

        let hwnd = hwnd_from_isize(hwnd_raw);
        if !hwnd.0.is_null() {
            if require_foreground && !foreground_owns(hwnd) {
                return Err(AgyError::new(
                    "WINDOW_NOT_FOREGROUND",
                    "Use focus_window explicitly before physical input or capture.",
                ));
            }
            let current = window_rect(hwnd).ok_or_else(|| {
                AgyError::new("WINDOW_CHANGED", "Window geometry is unavailable.")
            })?;

            if rec.window_id.is_some() {
                let original = rec.window_rect.ok_or_else(|| {
                    AgyError::new(
                        "WINDOW_CHANGED",
                        "Window moved or resized after capture. Capture again.",
                    )
                })?;
                if current != original {
                    return Err(AgyError::new(
                        "WINDOW_CHANGED",
                        "Window moved or resized after capture. Capture again.",
                    ));
                }
            } else {
                // Display capture verification
                let disp_id = rec.display_id.as_deref().unwrap_or("");
                let displays = enumerate_displays();
                let live_disp = displays.iter().find(|d| d.id == disp_id);
                if live_disp.map(|d| d.bounds) != rec.display_bounds {
                    return Err(AgyError::new(
                        "DISPLAY_CHANGED",
                        "Display geometry changed. Capture again.",
                    ));
                }
                let baseline = rec
                    .window_baselines
                    .get(window_id)
                    .copied()
                    .or_else(|| rec.hwnd_baselines.get(&hwnd_raw).copied());
                let Some(orig) = baseline else {
                    return Err(AgyError::new(
                        "WINDOW_CHANGED",
                        "Selected window was not in this display capture or its geometry changed. Capture again.",
                    ));
                };
                if current != orig {
                    return Err(AgyError::new(
                        "WINDOW_CHANGED",
                        "Selected window was not in this display capture or its geometry changed. Capture again.",
                    ));
                }
            }
        }

        if x < 0 || y < 0 || (x as u32) >= rec.image_width || (y as u32) >= rec.image_height {
            return Err(AgyError::invalid_argument(
                "Point must be inside the returned image.",
            ));
        }

        let screen_x = rec.source_rect.left
            + (((x as f64 + 0.5) * (rec.source_rect.width() as f64)) / (rec.image_width as f64))
                as i32;
        let screen_y = rec.source_rect.top
            + (((y as f64 + 0.5) * (rec.source_rect.height() as f64)) / (rec.image_height as f64))
                as i32;
        let pt = PointI::new(screen_x, screen_y);

        if !hwnd.0.is_null() {
            let hit = root_window_from_point(pt);
            if hit != hwnd && !is_owned_overlay(hwnd_to_isize(hit)) {
                return Err(AgyError::new(
                    "POINT_OBSCURED",
                    "The point is covered by another window. Capture the current UI again.",
                ));
            }
        }

        if consume_on_success {
            let _ = self.consume(capture_id);
        }
        Ok(pt)
    }

    pub fn resolve_mark(
        &self,
        capture_id: &str,
        window_id: &str,
        hwnd_raw: isize,
        mark_num: u32,
        consume_on_success: bool,
    ) -> AgyResult<(MarkEntry, RectI)> {
        let rec = self.get_fresh(capture_id).ok_or_else(|| {
            AgyError::new(
                "STALE_CAPTURE",
                "Capture is missing, expired, used, or belongs to another window. Capture again.",
            )
        })?;
        if let Some(rec_wid) = rec.window_id.as_deref() {
            if !window_id.is_empty() && rec_wid != window_id {
                return Err(AgyError::new(
                    "STALE_CAPTURE",
                    "Capture is missing, expired, used, or belongs to another window. Capture again.",
                ));
            }
        }
        if rec.marks.is_empty() {
            return Err(AgyError::invalid_argument(
                "Capture has no Set-of-Marks annotations. Call desktop_capture with annotate=true or desktop_read with operation=ocr.",
            ));
        }
        let hwnd = hwnd_from_isize(hwnd_raw);
        let baseline_rect = rec.window_rect.unwrap_or(rec.source_rect);
        if !hwnd.0.is_null() {
            let current = window_rect(hwnd).ok_or_else(|| {
                AgyError::new("WINDOW_CHANGED", "Window geometry is unavailable.")
            })?;
            if let Some(orig) = rec.window_rect {
                if current != orig {
                    return Err(AgyError::new(
                        "WINDOW_CHANGED",
                        "Window moved or resized after capture. Capture again.",
                    ));
                }
            }
        }
        let entry = rec
            .marks
            .iter()
            .find(|m| m.mark == mark_num)
            .cloned()
            .ok_or_else(|| {
                AgyError::invalid_argument(format!(
                    "Mark {mark_num} does not exist in this capture."
                ))
            })?;
        if consume_on_success {
            let _ = self.consume(capture_id);
        }
        Ok((entry, baseline_rect))
    }
}

// --- High-level Window & Display Capture Pipeline ---

unsafe extern "system" fn enum_baseline_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to stack-local `HashMap<isize, RectI>` during `EnumWindows`.
    let map = unsafe { &mut *(lparam.0 as *mut HashMap<isize, RectI>) };
    if is_valid_window(hwnd) && is_window_visible(hwnd) {
        if let Some(rc) = window_rect(hwnd) {
            if !rc.is_empty() {
                map.insert(hwnd_to_isize(hwnd), rc);
            }
        }
    }
    BOOL(1)
}

fn snapshot_all_window_rects() -> HashMap<isize, RectI> {
    let mut map = HashMap::new();
    // SAFETY: `map` lives on stack across synchronous `EnumWindows`.
    unsafe {
        let _ = EnumWindows(
            Some(enum_baseline_windows_proc),
            LPARAM(&mut map as *mut HashMap<isize, RectI> as isize),
        );
    }
    map
}

/// Captures a window or sub-region in RAM (`mode: "auto" | "window" | "screen"`) for `desktop_capture`,
/// `desktop_read { operation: "ocr" }`, `click_ocr`, or `ocr_wait`.
pub fn capture_window_region_in_ram(
    hwnd: HWND,
    mode: &str,
    params: &Value,
    require_foreground_for_screen: bool,
    is_owned_overlay: impl Fn(isize) -> bool,
) -> AgyResult<(RawBitmap, RectI, RectI, String)> {
    let resolved_mode = if mode == "auto" {
        if is_window_cleanly_visible_on_screen(hwnd, &is_owned_overlay) {
            "screen"
        } else {
            "window"
        }
    } else {
        mode
    };
    if resolved_mode != "window" && resolved_mode != "screen" {
        return Err(AgyError::invalid_argument(
            "Capture mode must be auto, window or screen.",
        ));
    }

    if resolved_mode == "screen"
        && require_foreground_for_screen
        && !json_bool(params, "skip_foreground_check", false)?
        && !foreground_owns(hwnd)
        && !is_window_cleanly_visible_on_screen(hwnd, &is_owned_overlay)
    {
        return Err(AgyError::new(
            "WINDOW_NOT_FOREGROUND",
            "Use focus_window explicitly before physical input or capture.",
        ));
    }

    if is_window_minimized(hwnd) {
        return Err(AgyError::new(
            if mode == "auto" {
                "WINDOW_MINIMIZED"
            } else {
                "CAPTURE_UNAVAILABLE"
            },
            "Window is minimized or has no capture area.",
        ));
    }
    let rect = window_rect(hwnd).ok_or_else(|| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            "Window is minimized or has no capture area.",
        )
    })?;
    if rect.is_empty() {
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            "Window is minimized or has no capture area.",
        ));
    }

    let frame_rect = if resolved_mode == "window" {
        extended_frame_bounds(hwnd).unwrap_or(rect)
    } else {
        rect
    };
    let mut visible = frame_rect;
    if resolved_mode == "screen" {
        visible = visible.intersect(&virtual_screen_bounds());
    }
    if visible.is_empty() {
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            "Window is outside the visible desktop.",
        ));
    }
    if (visible.width() as i64) * (visible.height() as i64) > MAX_CAPTURE_PIXELS {
        return Err(AgyError::new(
            "CAPTURE_TOO_LARGE",
            "Choose a smaller window or region.",
        ));
    }

    let raw = if resolved_mode == "window" {
        let bmp = capture_window_wgc_or_printwindow(hwnd, 2200)?;
        visible = RectI::from_xywh(
            visible.left,
            visible.top,
            bmp.width as i32,
            bmp.height as i32,
        );
        bmp
    } else {
        capture_screen_bitblt(visible)?
    };

    let full_source = visible;
    if let Some(rb) = params.get("root_bounds").filter(|v| v.is_object()) {
        let rx = json_i32(rb, "x", 0, -32768, 32768)?;
        let ry = json_i32(rb, "y", 0, -32768, 32768)?;
        let rw = json_i32(rb, "width", 0, 0, 16384)?;
        let rh = json_i32(rb, "height", 0, 0, 16384)?;
        if rw < 2 || rh < 2 {
            return Err(AgyError::new(
                "NOT_ACTIONABLE",
                "root_ref has no visible bounding rectangle.",
            ));
        }
        let r_crop = visible.intersect(&RectI::from_xywh(rx, ry, rw, rh));
        if r_crop.width() < 2 || r_crop.height() < 2 {
            return Err(AgyError::new(
                "CAPTURE_UNAVAILABLE",
                "root_ref is outside the captured window rectangle.",
            ));
        }
        visible = r_crop;
    } else if let Some(region) = params.get("region").filter(|v| v.is_object()) {
        let x = json_i32(region, "x", 0, 0, 32768)?;
        let y = json_i32(region, "y", 0, 0, 32768)?;
        let w = json_i32(region, "width", 0, 1, 8192)?;
        let h = json_i32(region, "height", 0, 1, 8192)?;
        let crop = RectI::from_xywh(rect.left + x, rect.top + y, w, h);
        if !visible.contains_rect(&crop) {
            return Err(AgyError::invalid_argument(
                "Capture region must be inside the visible window rectangle.",
            ));
        }
        visible = crop;
    }

    if (visible.width() as i64) * (visible.height() as i64) > MAX_CAPTURE_PIXELS {
        return Err(AgyError::new(
            "CAPTURE_TOO_LARGE",
            "Choose a smaller capture region.",
        ));
    }

    let ox = (visible.left - full_source.left) as u32;
    let oy = (visible.top - full_source.top) as u32;
    let cropped = raw.crop(ox, oy, visible.width() as u32, visible.height() as u32)?;
    Ok((cropped, visible, rect, resolved_mode.to_string()))
}

pub fn execute_capture_window(
    store: &CaptureStore,
    hwnd_raw: isize,
    window_id: &str,
    params: &Value,
    is_owned_overlay: impl Fn(isize) -> bool,
) -> AgyResult<Value> {
    let hwnd = hwnd_from_isize(hwnd_raw);
    if hwnd.0.is_null() || !is_valid_window(hwnd) {
        return Err(AgyError::new(
            "WINDOW_NOT_FOUND",
            "The window has closed. List windows again.",
        ));
    }
    let requested_mode = json_str(params, "mode", 32)?.unwrap_or("window");
    if requested_mode != "window" && requested_mode != "screen" && requested_mode != "auto" {
        return Err(AgyError::invalid_argument(
            "Capture mode must be window or screen.",
        ));
    }
    if requested_mode == "screen"
        && !json_bool(params, "skip_foreground_check", false)?
        && !foreground_owns(hwnd)
    {
        return Err(AgyError::new(
            "WINDOW_NOT_FOREGROUND",
            "Use focus_window explicitly before physical input or capture.",
        ));
    }

    let (bitmap, visible, rect, resolved_mode) =
        capture_window_region_in_ram(hwnd, requested_mode, params, true, is_owned_overlay)?;

    let max_dimension = json_i32(params, "max_dimension", 1000, 200, 1600)? as u32;
    let scale = ((max_dimension as f64) / (bitmap.width.max(bitmap.height) as f64)).min(1.0);
    let image_width = 1u32.max(((bitmap.width as f64) * scale).round() as u32);
    let image_height = 1u32.max(((bitmap.height as f64) * scale).round() as u32);

    let annotate = json_bool(params, "annotate", false)?;
    let include_ocr = annotate && json_bool(params, "include_ocr", false)?;
    let ocr_lang = json_str(params, "language", 40)?;
    let max_marks = json_i32(params, "max_marks", 40, 1, 60)? as usize;

    let pre_resized_ocr = if include_ocr {
        Some(recognize_bitmap(&bitmap, visible, ocr_lang, 4000)?)
    } else {
        None
    };

    let resized = if image_width == bitmap.width && image_height == bitmap.height {
        bitmap
    } else {
        bitmap.resize_bilinear(image_width, image_height)?
    };
    let raw_png = resized.to_png_bytes()?;

    let (final_png, marks_list, public_marks_opt) = if annotate {
        let uia_controls = parse_uia_controls_from_params(params, rect);
        let (annotated_png, entries, pub_marks) = fuse_and_annotate_som(
            &raw_png,
            image_width,
            image_height,
            visible,
            &uia_controls,
            pre_resized_ocr.as_ref(),
            max_marks,
        )?;
        (annotated_png, entries, Some(pub_marks))
    } else {
        (raw_png, Vec::new(), None)
    };

    let after = window_rect(hwnd).ok_or_else(|| {
        AgyError::new(
            "WINDOW_CHANGED",
            "Window geometry changed during capture. Capture again.",
        )
    })?;
    if after != rect {
        return Err(AgyError::new(
            "WINDOW_CHANGED",
            "Window geometry changed during capture. Capture again.",
        ));
    }

    let id = store.next_capture_id();

    store.insert(CaptureRecord {
        id: id.clone(),
        window_id: Some(window_id.to_string()),
        hwnd: Some(hwnd_raw),
        window_rect: Some(rect),
        source_rect: visible,
        image_width,
        image_height,
        created_at: Instant::now(),
        display_id: None,
        display_bounds: None,
        window_baselines: HashMap::new(),
        hwnd_baselines: HashMap::new(),
        marks: marks_list,
        ocr_scan: pre_resized_ocr,
    });

    let b64 = base64::engine::general_purpose::STANDARD.encode(&final_png);
    let note = if resolved_mode == "window" {
        "Window pixels from Windows.Graphics.Capture, including when occluded. Physical input still requires foreground and an unobscured point."
    } else {
        "Visible screen pixels; overlays can appear. Point clicks use image coordinates, require foreground, and consume this capture."
    };

    let mut out = Map::new();
    out.insert("capture_id".to_string(), json!(id));
    out.insert("window_id".to_string(), json!(window_id));
    out.insert("mode".to_string(), json!(resolved_mode));
    out.insert("width".to_string(), json!(image_width));
    out.insert("height".to_string(), json!(image_height));
    out.insert(
        "source_region".to_string(),
        json!({
            "x": visible.left - rect.left,
            "y": visible.top - rect.top,
            "width": visible.width(),
            "height": visible.height()
        }),
    );
    out.insert("expires_in_ms".to_string(), json!(10000));
    if let Some(marks) = public_marks_opt {
        out.insert("marks".to_string(), Value::Array(marks));
    }
    out.insert("image".to_string(), json!(b64));
    out.insert("note".to_string(), json!(note));
    Ok(Value::Object(out))
}

pub fn execute_capture_display(
    store: &CaptureStore,
    display_id: &str,
    params: &Value,
) -> AgyResult<Value> {
    let displays = enumerate_displays();
    let display = displays
        .iter()
        .find(|d| d.id == display_id)
        .cloned()
        .ok_or_else(|| {
            AgyError::new("DISPLAY_NOT_FOUND", "Choose display_id from list_displays.")
        })?;

    let full = display.bounds;
    let mut visible = full;
    if let Some(region) = params.get("region").filter(|v| v.is_object()) {
        let rx = json_i32(region, "x", 0, 0, 32768)?;
        let ry = json_i32(region, "y", 0, 0, 32768)?;
        let rw = json_i32(region, "width", 0, 1, 8192)?;
        let rh = json_i32(region, "height", 0, 1, 8192)?;
        visible = RectI::from_xywh(full.left + rx, full.top + ry, rw, rh);
        if !full.contains_rect(&visible) {
            return Err(AgyError::invalid_argument(
                "Display region must be inside the selected display.",
            ));
        }
    }
    if (visible.width() as i64) * (visible.height() as i64) > MAX_CAPTURE_PIXELS {
        return Err(AgyError::new(
            "CAPTURE_TOO_LARGE",
            "Choose a smaller display region.",
        ));
    }

    let hwnd_baselines = snapshot_all_window_rects();
    let mut window_baselines = HashMap::new();
    if let Some(wb_obj) = params.get("window_baselines").and_then(Value::as_object) {
        for (wid, b) in wb_obj {
            let x = b.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
            let y = b.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
            let w = b.get("width").and_then(Value::as_i64).unwrap_or(0) as i32;
            let h = b.get("height").and_then(Value::as_i64).unwrap_or(0) as i32;
            if w > 0 && h > 0 {
                window_baselines.insert(wid.clone(), RectI::from_xywh(x, y, w, h));
            }
        }
    }

    let raw = capture_monitor_bitblt_or_wgc(display.hmonitor, visible, full)?;
    let max_dim = json_i32(params, "max_dimension", 1000, 200, 1600)? as u32;
    let scale = ((max_dim as f64) / (visible.width().max(visible.height()) as f64)).min(1.0);
    let width = 1u32.max(((visible.width() as f64) * scale).round() as u32);
    let height = 1u32.max(((visible.height() as f64) * scale).round() as u32);
    let resized = raw.resize_bilinear(width, height)?;
    let png_bytes = resized.to_png_bytes()?;

    let after_disp = enumerate_displays()
        .into_iter()
        .find(|d| d.id == display_id);
    if after_disp.map(|d| d.bounds) != Some(full) {
        return Err(AgyError::new(
            "DISPLAY_CHANGED",
            "Display geometry changed during capture.",
        ));
    }

    let id = store.next_capture_id();

    store.insert(CaptureRecord {
        id: id.clone(),
        window_id: None,
        hwnd: None,
        window_rect: None,
        source_rect: visible,
        image_width: width,
        image_height: height,
        created_at: Instant::now(),
        display_id: Some(display_id.to_string()),
        display_bounds: Some(full),
        window_baselines,
        hwnd_baselines,
        marks: Vec::new(),
        ocr_scan: None,
    });

    let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    Ok(json!({
        "capture_id": id,
        "display_id": display_id,
        "mode": "display",
        "width": width,
        "height": height,
        "source_region": {
            "x": visible.left - full.left,
            "y": visible.top - full.top,
            "width": visible.width(),
            "height": visible.height()
        },
        "expires_in_ms": 10000,
        "image": b64,
        "note": "Visible display pixels, including overlays. Point input still requires an explicitly selected foreground window, unchanged geometry and an unobscured point. Capture is single-use."
    }))
}

pub fn execute_ocr_window(
    store: &CaptureStore,
    hwnd_raw: isize,
    window_id: &str,
    params: &Value,
    is_owned_overlay: impl Fn(isize) -> bool,
) -> AgyResult<Value> {
    let started = Instant::now();
    let hwnd = hwnd_from_isize(hwnd_raw);
    if hwnd.0.is_null() || !is_valid_window(hwnd) {
        return Err(AgyError::new(
            "WINDOW_NOT_FOUND",
            "The window has closed. List windows again.",
        ));
    }
    let requested_mode = json_str(params, "mode", 32)?.unwrap_or("auto");
    let granularity = json_str(params, "granularity", 32)?.unwrap_or("line");
    if granularity != "line" && granularity != "word" {
        return Err(AgyError::invalid_argument(
            "granularity must be line or word.",
        ));
    }
    let max_marks = json_i32(params, "max_marks", 120, 1, 200)? as usize;
    let max_chars = json_i32(params, "max_chars", 16000, 100, 50000)? as usize;
    let budget_ms = json_i32(
        params,
        "budget_ms",
        json_i32(params, "timeout_ms", 5000, 200, 8000)?,
        200,
        8000,
    )? as u32;
    let language = json_str(params, "language", 40)?;

    let (crop, visible, win_rect, resolved_mode) =
        capture_window_region_in_ram(hwnd, requested_mode, params, false, is_owned_overlay)?;
    let scan = recognize_bitmap(&crop, visible, language, budget_ms)?;

    let after_rect = window_rect(hwnd).ok_or_else(|| {
        AgyError::new(
            "WINDOW_CHANGED",
            "Window geometry changed during OCR read. Read again.",
        )
    })?;
    if after_rect != win_rect {
        return Err(AgyError::new(
            "WINDOW_CHANGED",
            "Window geometry changed during OCR read. Read again.",
        ));
    }

    let mut mark_entries = Vec::new();
    let mut public_marks = Vec::new();
    let mut truncated_marks = false;

    if granularity == "word" {
        for w in &scan.words {
            if mark_entries.len() >= max_marks {
                truncated_marks = true;
                break;
            }
            let m = (mark_entries.len() + 1) as u32;
            mark_entries.push(MarkEntry {
                mark: m,
                screen_x: w.screen_x,
                screen_y: w.screen_y,
                screen_bounds: w.screen_bounds,
                reference: String::new(),
                role: "ocr_word".to_string(),
                name: w.text.clone(),
            });
            public_marks.push(json!({
                "mark": m,
                "text": w.text,
                "bounds": {
                    "x": w.screen_bounds.left - win_rect.left,
                    "y": w.screen_bounds.top - win_rect.top,
                    "width": w.screen_bounds.width(),
                    "height": w.screen_bounds.height()
                }
            }));
        }
    } else {
        for p in &scan.phrases {
            if mark_entries.len() >= max_marks {
                truncated_marks = true;
                break;
            }
            let m = (mark_entries.len() + 1) as u32;
            mark_entries.push(MarkEntry {
                mark: m,
                screen_x: p.screen_x,
                screen_y: p.screen_y,
                screen_bounds: p.screen_bounds,
                reference: String::new(),
                role: "ocr_text".to_string(),
                name: p.text.clone(),
            });
            public_marks.push(json!({
                "mark": m,
                "text": p.text,
                "bounds": {
                    "x": p.screen_bounds.left - win_rect.left,
                    "y": p.screen_bounds.top - win_rect.top,
                    "width": p.screen_bounds.width(),
                    "height": p.screen_bounds.height()
                }
            }));
        }
    }

    let cap_scale = (1600.0 / (visible.width().max(visible.height()) as f64)).min(1.0);
    let cap_w = 1u32.max(((visible.width() as f64) * cap_scale).round() as u32);
    let cap_h = 1u32.max(((visible.height() as f64) * cap_scale).round() as u32);
    let cap_id = store.next_capture_id();

    let raw_text = scan.text.clone();
    let char_count = raw_text.chars().count();
    let truncated_text = char_count > max_chars;
    let bounded_text: String = if truncated_text {
        raw_text.chars().take(max_chars).collect()
    } else {
        raw_text
    };

    let lang_out = scan.language.clone();
    let avail_out = scan.available_languages.clone();
    let scale_out = (scan.scale * 100.0).round() / 100.0;
    let line_count = scan.row_count;
    let word_count = scan.words.len();
    let ocr_ms = scan.elapsed_ms;

    // Optional inline target matching when `query_text` is passed (for `click_ocr` / `ocr_wait` callers!)
    let inline_matches = if let Some(q) = json_str(params, "query_text", 10000)? {
        let exact = json_bool(params, "exact", true)?;
        let hits = match_ocr_targets(&scan, q, exact);
        Some(
            hits.into_iter()
                .map(|m| {
                    json!({
                        "index": m.index,
                        "text": m.text,
                        "screen_x": m.screen_x,
                        "screen_y": m.screen_y,
                        "screen_bounds": {
                            "left": m.screen_bounds.left,
                            "top": m.screen_bounds.top,
                            "right": m.screen_bounds.right,
                            "bottom": m.screen_bounds.bottom
                        },
                        "bounds": {
                            "x": m.screen_bounds.left - win_rect.left,
                            "y": m.screen_bounds.top - win_rect.top,
                            "width": m.screen_bounds.width(),
                            "height": m.screen_bounds.height()
                        }
                    })
                })
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };

    let inline_phrases = if json_bool(params, "include_phrases", false)? {
        Some(serde_json::to_value(&scan.phrases).unwrap_or(Value::Null))
    } else {
        None
    };

    store.insert(CaptureRecord {
        id: cap_id.clone(),
        window_id: Some(window_id.to_string()),
        hwnd: Some(hwnd_raw),
        window_rect: Some(win_rect),
        source_rect: visible,
        image_width: cap_w,
        image_height: cap_h,
        created_at: Instant::now(),
        display_id: None,
        display_bounds: None,
        window_baselines: HashMap::new(),
        hwnd_baselines: HashMap::new(),
        marks: mark_entries,
        ocr_scan: Some(scan),
    });

    let scope = if resolved_mode == "window" {
        "local Windows.Media.Ocr on RAM window capture (zero image tokens; pass capture_id to click_mark or click_ocr)"
    } else {
        "local Windows.Media.Ocr on visible screen pixels (zero image tokens; pass capture_id to click_mark or click_ocr)"
    };

    let mut out = Map::new();
    out.insert("text".to_string(), json!(bounded_text));
    out.insert(
        "complete".to_string(),
        json!(!truncated_text && !truncated_marks),
    );
    out.insert("source".to_string(), json!("windows_ocr"));
    out.insert("mode".to_string(), json!(resolved_mode));
    out.insert("window_id".to_string(), json!(window_id));
    out.insert("capture_id".to_string(), json!(cap_id));
    out.insert("expires_in_ms".to_string(), json!(10000));
    out.insert("language".to_string(), json!(lang_out));
    out.insert("available_languages".to_string(), json!(avail_out));
    out.insert("scale".to_string(), json!(scale_out));
    out.insert(
        "source_region".to_string(),
        json!({
            "x": visible.left - win_rect.left,
            "y": visible.top - win_rect.top,
            "width": visible.width(),
            "height": visible.height()
        }),
    );
    out.insert(
        "capture_size".to_string(),
        json!({ "width": cap_w, "height": cap_h }),
    );
    out.insert("line_count".to_string(), json!(line_count));
    out.insert("word_count".to_string(), json!(word_count));
    out.insert("marks".to_string(), Value::Array(public_marks));
    if let Some(matches_arr) = inline_matches {
        out.insert("matches".to_string(), Value::Array(matches_arr));
    }
    if let Some(phrases_val) = inline_phrases {
        out.insert("phrases".to_string(), phrases_val);
        out.insert(
            "window_bounds".to_string(),
            json!({
                "left": win_rect.left,
                "top": win_rect.top,
                "right": win_rect.right,
                "bottom": win_rect.bottom
            }),
        );
    }
    out.insert("image_count".to_string(), json!(0));
    out.insert("ocr_ms".to_string(), json!(ocr_ms));
    out.insert(
        "elapsed_ms".to_string(),
        json!(started.elapsed().as_millis() as u64),
    );
    out.insert("scope".to_string(), json!(scope));
    Ok(Value::Object(out))
}
