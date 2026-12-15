use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TrySendError};
use std::sync::{Arc, Mutex};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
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

/// Hardware-accelerated Windows Graphics Capture (WGC) session streaming BGRA frames
/// directly from a target game or application window (`HWND`) into a bounded Rust channel.
pub struct WgcWindowCapture {
    item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_token: i64,
    closed_token: i64,
    running: Arc<AtomicBool>,
}

struct CachedStagingTexture {
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    texture: ID3D11Texture2D,
}

impl WgcWindowCapture {
    pub fn start_for_window(
        hwnd_raw: isize,
    ) -> Result<(Self, Receiver<CapturedVideoFrame>), String> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForWindow(HWND(hwnd_raw as *mut _))
                .map_err(|e| format!("WGC CreateForWindow failed: {e}"))?
        };
        Self::start_for_item(item)
    }

    pub fn start_for_monitor(
        hmonitor_raw: isize,
    ) -> Result<(Self, Receiver<CapturedVideoFrame>), String> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForMonitor(HMONITOR(hmonitor_raw as *mut _))
                .map_err(|e| format!("WGC CreateForMonitor failed: {e}"))?
        };
        Self::start_for_item(item)
    }

    fn start_for_item(
        item: GraphicsCaptureItem,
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

        let size = item
            .Size()
            .map_err(|e| format!("WGC item.Size failed: {e}"))?;
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| format!("Direct3D11CaptureFramePool::CreateFreeThreaded failed: {e}"))?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;

        // Bounded sync_channel(2) prevents 1080p/4K BGRA frames from piling up under consumer backpressure!
        let (tx, rx) = mpsc::sync_channel(2);
        let running = Arc::new(AtomicBool::new(true));
        let running_cb = running.clone();
        let staging_cache: Arc<Mutex<Option<CachedStagingTexture>>> = Arc::new(Mutex::new(None));
        let session_for_cb = session.clone();

        let frame_token = frame_pool
            .FrameArrived(&TypedEventHandler::new(
                move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
                    if !running_cb.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let Some(pool) = pool.as_ref() else {
                        return Ok(());
                    };
                    if let Ok(frame) = pool.TryGetNextFrame()
                        && let Ok(surface) = frame.Surface()
                        && let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>()
                        && let Ok(tex) = unsafe { access.GetInterface::<ID3D11Texture2D>() }
                        && let Ok(captured) =
                            copy_texture_to_bgra(&d3d_device, &d3d_ctx, &tex, &staging_cache)
                    {
                        match tx.try_send(captured) {
                            Ok(()) | Err(TrySendError::Full(_)) => {}
                            Err(TrySendError::Disconnected(_)) => {
                                running_cb.store(false, Ordering::SeqCst);
                                let _ = session_for_cb.Close();
                                let _ = pool.Close();
                            }
                        }
                    }
                    Ok(())
                },
            ))
            .map_err(|e| format!("FrameArrived subscribe failed: {e}"))?;

        let running_closed = running.clone();
        let session_closed = session.clone();
        let pool_closed = frame_pool.clone();
        let closed_token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                running_closed.store(false, Ordering::SeqCst);
                let _ = session_closed.Close();
                let _ = pool_closed.Close();
                Ok(())
            }))
            .map_err(|e| {
                let _ = frame_pool.RemoveFrameArrived(frame_token);
                let _ = session.Close();
                let _ = frame_pool.Close();
                format!("item.Closed subscribe failed: {e}")
            })?;

        if let Err(e) = session.StartCapture() {
            running.store(false, Ordering::SeqCst);
            let _ = item.RemoveClosed(closed_token);
            let _ = frame_pool.RemoveFrameArrived(frame_token);
            let _ = session.Close();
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
            },
            rx,
        ))
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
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
    Ok((dev, context))
}

fn copy_texture_to_bgra(
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    staging_cache: &Mutex<Option<CachedStagingTexture>>,
) -> Result<CapturedVideoFrame, String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        src.GetDesc(&mut desc);
    }
    let width = desc.Width;
    let height = desc.Height;
    if width == 0 || height == 0 {
        return Err("empty WGC frame".into());
    }

    let mut cache_guard = staging_cache
        .lock()
        .map_err(|_| "staging texture lock poisoned".to_string())?;
    let reuse = cache_guard
        .as_ref()
        .is_some_and(|c| c.width == width && c.height == height && c.format == desc.Format);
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
            width,
            height,
            format: desc.Format,
            texture,
        });
    }
    let staging = &cache_guard.as_ref().unwrap().texture;

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        ctx.CopyResource(staging, src);
        ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("D3D11 Map failed: {e}"))?;
    }

    let row_bytes = (width as usize) * 4;
    let mut bgra = vec![0u8; row_bytes * (height as usize)];
    let pitch = mapped.RowPitch as usize;
    unsafe {
        let src_ptr = mapped.pData as *const u8;
        for y in 0..(height as usize) {
            let src_row = std::slice::from_raw_parts(src_ptr.add(y * pitch), row_bytes);
            bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
        }
        ctx.Unmap(staging, 0);
    }

    Ok(CapturedVideoFrame {
        width,
        height,
        bgra,
    })
}
