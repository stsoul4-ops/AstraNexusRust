use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};

use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
};
use windows::core::{BOOL, Interface, factory};

use crate::{CaptureSourceInfo, CapturedVideoFrame};

/// Enumerates active Windows displays (`HMONITOR`) for full-monitor WGC screen sharing.
pub fn list_capturable_monitors() -> Vec<CaptureSourceInfo> {
    let mut results: Vec<CaptureSourceInfo> = Vec::new();
    let ptr = (&mut results as *mut Vec<CaptureSourceInfo>) as isize;
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_monitors_cb), LPARAM(ptr));
    }
    results
}

unsafe extern "system" fn enum_monitors_cb(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    unsafe {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let ok = GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut MONITORINFO).as_bool();
        let list = &mut *(lparam.0 as *mut Vec<CaptureSourceInfo>);
        let idx = list.len() + 1;
        let title = if ok {
            let rc = info.monitorInfo.rcMonitor;
            let w = (rc.right - rc.left).abs();
            let h = (rc.bottom - rc.top).abs();
            let is_primary = (info.monitorInfo.dwFlags & 1) != 0;
            if is_primary {
                format!("Экран {idx} (Основной, {w}×{h})")
            } else {
                format!("Экран {idx} ({w}×{h})")
            }
        } else {
            format!("Экран {idx}")
        };
        list.push(CaptureSourceInfo {
            id: format!("monitor:{}", hmonitor.0 as isize),
            title,
            is_monitor: true,
            process_id: 0,
            hwnd_raw: hmonitor.0 as isize,
        });
        BOOL(1)
    }
}

/// Enumerates visible top-level Windows application/game windows along with their `HWND` and `PID`
/// so the caller can pair Windows Graphics Capture with WASAPI Process Loopback for that exact game!
pub fn list_capturable_windows() -> Vec<CaptureSourceInfo> {
    let mut results: Vec<CaptureSourceInfo> = Vec::new();
    let ptr = (&mut results as *mut Vec<CaptureSourceInfo>) as isize;
    unsafe {
        let _ = EnumWindows(Some(enum_windows_cb), LPARAM(ptr));
    }
    results
}

/// Returns all capturable sources: monitors first, followed by visible top-level windows with PIDs.
pub fn list_all_capture_sources() -> Vec<CaptureSourceInfo> {
    let mut all = list_capturable_monitors();
    all.extend(list_capturable_windows());
    all
}

unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let written = GetWindowTextW(hwnd, &mut buf);
        if written <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..written as usize])
            .trim()
            .to_string();
        if title.is_empty() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return BOOL(1);
        }
        let list = &mut *(lparam.0 as *mut Vec<CaptureSourceInfo>);
        list.push(CaptureSourceInfo {
            id: format!("hwnd:{}", hwnd.0 as isize),
            title,
            is_monitor: false,
            process_id: pid,
            hwnd_raw: hwnd.0 as isize,
        });
        BOOL(1)
    }
}

type Win32ComGuard = crate::ComApartmentGuard<fn() -> u32, fn()>;

fn win32_current_thread_id() -> u32 {
    unsafe { GetCurrentThreadId() }
}

fn win32_co_uninitialize() {
    unsafe {
        CoUninitialize();
    }
}

fn init_wgc_com_mta() -> Result<Win32ComGuard, String> {
    crate::ComApartmentGuard::init_with(
        || unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).0 },
        win32_current_thread_id as fn() -> u32,
        win32_co_uninitialize as fn(),
    )
}

/// Hardware-accelerated Windows Graphics Capture (WGC) session streaming BGRA frames
/// directly from a target game or application window (`HWND`) into a bounded Rust channel.
pub struct WgcWindowCapture {
    item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_token: i64,
    closed_token: i64,
    running: Arc<AtomicBool>,
    stopped: AtomicBool,
    callback_gate: Arc<Mutex<()>>,
    staging_cache: Arc<Mutex<Option<CachedStagingTexture>>>,
    tx_slot: crate::FrameSenderSlot<CapturedVideoFrame>,
    // MUST remain the LAST field so Rust drops all WinRT/COM objects before `CoUninitialize()`.
    _com_guard: Win32ComGuard,
}

struct CachedStagingTexture {
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    texture: ID3D11Texture2D,
}

/// Wrapper marking the WinRT `IDirect3DDevice` (backed by a multithread-protected `ID3D11Device`
/// created via `CreateDirect3D11DeviceFromDXGIDevice`) as `Send + Sync` for `FrameArrived`.
struct SendDirect3DDevice(IDirect3DDevice);
unsafe impl Send for SendDirect3DDevice {}
unsafe impl Sync for SendDirect3DDevice {}

impl SendDirect3DDevice {
    fn as_device(&self) -> &IDirect3DDevice {
        &self.0
    }
}

impl WgcWindowCapture {
    pub fn start_for_window(
        hwnd_raw: isize,
    ) -> Result<(Self, Receiver<CapturedVideoFrame>), String> {
        Self::start_for_window_with_fps(hwnd_raw, 60)
    }

    pub fn start_for_window_with_fps(
        hwnd_raw: isize,
        target_fps: u32,
    ) -> Result<(Self, Receiver<CapturedVideoFrame>), String> {
        let com_guard = init_wgc_com_mta()?;
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForWindow(HWND(hwnd_raw as *mut _))
                .map_err(|e| format!("WGC CreateForWindow failed: {e}"))?
        };
        Self::start_for_item(com_guard, item, target_fps)
    }

    pub fn start_for_monitor(
        hmonitor_raw: isize,
    ) -> Result<(Self, Receiver<CapturedVideoFrame>), String> {
        Self::start_for_monitor_with_fps(hmonitor_raw, 60)
    }

    pub fn start_for_monitor_with_fps(
        hmonitor_raw: isize,
        target_fps: u32,
    ) -> Result<(Self, Receiver<CapturedVideoFrame>), String> {
        let com_guard = init_wgc_com_mta()?;
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForMonitor(HMONITOR(hmonitor_raw as *mut _))
                .map_err(|e| format!("WGC CreateForMonitor failed: {e}"))?
        };
        Self::start_for_item(com_guard, item, target_fps)
    }

    // `com_guard` is declared FIRST so on early `?` error it drops LAST (after `item` and locals).
    fn start_for_item(
        com_guard: Win32ComGuard,
        item: GraphicsCaptureItem,
        target_fps: u32,
    ) -> Result<(Self, Receiver<CapturedVideoFrame>), String> {
        let (d3d_device, d3d_ctx) = create_d3d11_device()?;
        let dxgi_device: IDXGIDevice = d3d_device
            .cast()
            .map_err(|e| format!("ID3D11Device -> IDXGIDevice cast failed: {e}"))?;
        let winrt_inspectable = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))?
        };
        let winrt_device: IDirect3DDevice = winrt_inspectable
            .cast()
            .map_err(|e| format!("IDirect3DDevice cast failed: {e}"))?;

        let raw_size = item
            .Size()
            .map_err(|e| format!("WGC item.Size failed: {e}"))?;
        let init_size = crate::clamp_wgc_pool_size(raw_size.Width, raw_size.Height);
        let pool_buffers: i32 = if target_fps >= 120 { 4 } else { 3 };
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            pool_buffers,
            SizeInt32 {
                Width: init_size.width,
                Height: init_size.height,
            },
        )
        .map_err(|e| format!("Direct3D11CaptureFramePool::CreateFreeThreaded failed: {e}"))?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;
        if target_fps > 60 {
            // Unlock high refresh rate capture (120-180 Hz) on Windows 11 24H2+ where WGC defaults to 60 Hz pacing.
            let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
        }

        // Bounded sync_channel prevents 1080p/4K BGRA frames from piling up under consumer backpressure.
        let (tx, rx) = mpsc::sync_channel(if target_fps >= 120 { 4 } else { 2 });
        let tx_slot = crate::new_frame_tx_slot(tx);
        let tx_slot_cb = tx_slot.clone();
        let running = Arc::new(AtomicBool::new(true));
        let running_cb = running.clone();
        let callback_gate = Arc::new(Mutex::new(()));
        let callback_gate_cb = callback_gate.clone();
        let staging_cache: Arc<Mutex<Option<CachedStagingTexture>>> = Arc::new(Mutex::new(None));
        let staging_cache_cb = staging_cache.clone();
        let last_size = Arc::new(Mutex::new(init_size));
        let winrt_device_cb = SendDirect3DDevice(winrt_device);

        let frame_token = frame_pool
            .FrameArrived(&TypedEventHandler::new(
                move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
                    if !running_cb.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    // Non-blocking try_lock prevents deadlocking with WinRT RemoveFrameArrived/Close
                    // while stop() waits for an already-executing callback to drain.
                    let Ok(_gate) = callback_gate_cb.try_lock() else {
                        return Ok(());
                    };
                    if !running_cb.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    let Some(pool) = pool.as_ref() else {
                        return Ok(());
                    };
                    if let Ok(frame) = pool.TryGetNextFrame() {
                        let content_raw = frame.ContentSize().unwrap_or(SizeInt32 {
                            Width: 0,
                            Height: 0,
                        });
                        let content_size = crate::WgcFrameSize {
                            width: content_raw.Width,
                            height: content_raw.Height,
                        };
                        let recreate_to = last_size
                            .lock()
                            .ok()
                            .and_then(|last| crate::wgc_recreate_size_needed(*last, content_size));
                        if let Ok(surface) = frame.Surface()
                            && let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>()
                            && let Ok(tex) = unsafe { access.GetInterface::<ID3D11Texture2D>() }
                            && let Ok(captured) = copy_texture_to_bgra(
                                &d3d_device,
                                &d3d_ctx,
                                &tex,
                                content_size,
                                &staging_cache_cb,
                            )
                            && !crate::try_send_frame_on_slot(&tx_slot_cb, captured)
                        {
                            running_cb.store(false, Ordering::SeqCst);
                            crate::close_frame_tx_slot(&tx_slot_cb);
                        }
                        // Release frame surface before recreating pool buffers at the new dimensions.
                        drop(frame);
                        if running_cb.load(Ordering::Acquire)
                            && let Some(new_size) = recreate_to
                            && pool
                                .Recreate(
                                    winrt_device_cb.as_device(),
                                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                    pool_buffers,
                                    SizeInt32 {
                                        Width: new_size.width,
                                        Height: new_size.height,
                                    },
                                )
                                .is_ok()
                            && let Ok(mut last) = last_size.lock()
                        {
                            *last = new_size;
                        }
                    }
                    Ok(())
                },
            ))
            .map_err(|e| format!("FrameArrived subscribe failed: {e}"))?;

        let running_closed = running.clone();
        let tx_slot_closed = tx_slot.clone();
        let closed_token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                running_closed.store(false, Ordering::SeqCst);
                crate::close_frame_tx_slot(&tx_slot_closed);
                Ok(())
            }))
            .map_err(|e| {
                crate::close_frame_tx_slot(&tx_slot);
                let _ = session.Close();
                let _ = frame_pool.RemoveFrameArrived(frame_token);
                let _ = frame_pool.Close();
                format!("item.Closed subscribe failed: {e}")
            })?;

        if let Err(e) = session.StartCapture() {
            running.store(false, Ordering::SeqCst);
            crate::close_frame_tx_slot(&tx_slot);
            let _ = session.Close();
            let _ = item.RemoveClosed(closed_token);
            let _ = frame_pool.RemoveFrameArrived(frame_token);
            let _ = frame_pool.Close();
            return Err(format!("WGC StartCapture failed: {e}"));
        }

        Ok((
            Self {
                item,
                frame_pool,
                session,
                frame_token,
                closed_token,
                running,
                stopped: AtomicBool::new(false),
                callback_gate,
                staging_cache,
                tx_slot,
                _com_guard: com_guard,
            },
            rx,
        ))
    }

    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.running.store(false, Ordering::SeqCst);
        crate::close_frame_tx_slot(&self.tx_slot);
        let _gate = self.callback_gate.lock();
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
        if let Ok(mut cache) = self.staging_cache.lock() {
            *cache = None;
        }
    }
}

impl Drop for WgcWindowCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let mut device = None;
    let mut ctx = None;
    let levels = [D3D_FEATURE_LEVEL_11_0];
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )
        .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
    }
    let dev = device.ok_or_else(|| "D3D11CreateDevice returned null device".to_string())?;
    let context = ctx.ok_or_else(|| "D3D11CreateDevice returned null context".to_string())?;
    let multithread: ID3D11Multithread = dev
        .cast()
        .or_else(|_| context.cast())
        .map_err(|e| format!("ID3D11Multithread query failed: {e}"))?;
    crate::enable_and_verify_d3d11_multithread(
        |enable| unsafe {
            let _ = multithread.SetMultithreadProtected(enable);
        },
        || unsafe { multithread.GetMultithreadProtected().as_bool() },
    )?;
    Ok((dev, context))
}

fn copy_texture_to_bgra(
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    content_size: crate::WgcFrameSize,
    staging_cache: &Mutex<Option<CachedStagingTexture>>,
) -> Result<CapturedVideoFrame, String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        src.GetDesc(&mut desc);
    }
    let Some((copy_w, copy_h)) =
        crate::compute_wgc_copy_region(desc.Width, desc.Height, content_size)
    else {
        return Err("empty WGC frame".into());
    };

    let mut cache_guard = staging_cache
        .lock()
        .map_err(|_| "staging texture lock poisoned".to_string())?;
    let reuse = cache_guard.as_ref().is_some_and(|c| {
        c.width == desc.Width && c.height == desc.Height && c.format == desc.Format
    });
    if !reuse {
        let mut staging_desc = desc;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.BindFlags = 0;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        staging_desc.MiscFlags = 0;

        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .map_err(|e| format!("CreateTexture2D staging failed: {e}"))?;
        }
        let texture = staging.ok_or_else(|| "null staging texture".to_string())?;
        *cache_guard = Some(CachedStagingTexture {
            width: desc.Width,
            height: desc.Height,
            format: desc.Format,
            texture,
        });
    }
    let Some(cached) = cache_guard.as_ref() else {
        return Err("missing staging texture".into());
    };
    let staging = &cached.texture;

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        ctx.CopyResource(staging, src);
        ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("D3D11 Map failed: {e}"))?;
    }

    let row_bytes = (copy_w as usize) * 4;
    let pitch = mapped.RowPitch as usize;
    if mapped.pData.is_null() || pitch < row_bytes {
        unsafe {
            ctx.Unmap(staging, 0);
        }
        return Err("invalid D3D11 mapped surface pitch".into());
    }
    let mut bgra = vec![0u8; row_bytes * (copy_h as usize)];
    unsafe {
        let src_ptr = mapped.pData as *const u8;
        for y in 0..(copy_h as usize) {
            let src_row = std::slice::from_raw_parts(src_ptr.add(y * pitch), row_bytes);
            bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
        }
        ctx.Unmap(staging, 0);
    }

    Ok(CapturedVideoFrame {
        width: copy_w,
        height: copy_h,
        bgra,
    })
}
