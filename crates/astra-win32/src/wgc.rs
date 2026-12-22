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
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, COLORONCOLOR, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, HDC, HGDIOBJ, HMONITOR, MONITORINFO, MONITORINFOEXW, ReleaseDC, SRCCOPY,
    SelectObject, SetStretchBltMode, StretchBlt,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
#[cfg(target_pointer_width = "64")]
use windows::Win32::UI::WindowsAndMessaging::GetClassLongPtrW;
use windows::Win32::UI::WindowsAndMessaging::{
    DI_NORMAL, DrawIconEx, EnumWindows, GCLP_HICON, GCLP_HICONSM, GW_OWNER, GWL_EXSTYLE, GWL_STYLE,
    GetClassNameW, GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, HICON, ICON_BIG, ICON_SMALL, ICON_SMALL2,
    IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    WM_GETICON, WS_CHILD, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface, factory};

use crate::{
    CaptureSourceInfo, CapturedSourcePreviewBgra, CapturedVideoFrame, WindowFilterCandidate,
    clean_window_display_title, fit_aspect_rect, format_monitor_display_title,
    should_include_capturable_window,
};

pub const PICKER_THUMBNAIL_WIDTH: u32 = 320;
pub const PICKER_THUMBNAIL_HEIGHT: u32 = 180;
pub const PICKER_ICON_DIM: u32 = 32;
const PW_RENDER_FULL_CONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

/// Enumerates active Windows displays (`HMONITOR`) for full-monitor WGC screen sharing,
/// ordering the primary display first with clean titles (`"Экран 1 · Основной"`, `"Экран 2"`).
pub fn list_capturable_monitors() -> Vec<CaptureSourceInfo> {
    let mut results: Vec<CaptureSourceInfo> = Vec::new();
    let ptr = (&mut results as *mut Vec<CaptureSourceInfo>) as isize;
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_monitors_cb), LPARAM(ptr));
    }
    results.sort_by_key(|m| !m.is_primary);
    for (i, item) in results.iter_mut().enumerate() {
        item.title = format_monitor_display_title(i + 1, item.is_primary);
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
        let is_primary = ok && (info.monitorInfo.dwFlags & 1) != 0;
        list.push(CaptureSourceInfo {
            id: format!("monitor:{}", hmonitor.0 as isize),
            title: format_monitor_display_title(idx, is_primary),
            is_monitor: true,
            is_primary,
            is_minimized: false,
            process_id: 0,
            hwnd_raw: hmonitor.0 as isize,
        });
        BOOL(1)
    }
}

/// Enumerates visible top-level Windows application/game windows (filtering out overlays,
/// cloaked UWP shells, and toolwindows) with clean titles and `PID`s for WASAPI Process Loopback.
pub fn list_capturable_windows() -> Vec<CaptureSourceInfo> {
    let mut results: Vec<CaptureSourceInfo> = Vec::new();
    let ptr = (&mut results as *mut Vec<CaptureSourceInfo>) as isize;
    unsafe {
        let _ = EnumWindows(Some(enum_windows_cb), LPARAM(ptr));
    }
    let self_pid = crate::current_process_id();
    // Place external applications/games first, and Astra's own window neatly at the end.
    results.sort_by_key(|w| (w.process_id == self_pid, w.is_minimized));
    results
}

/// Returns all capturable sources: monitors first, followed by filtered top-level windows.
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

        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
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
        let raw_title = String::from_utf16_lossy(&buf[..written as usize]);

        let mut class_buf = [0u16; 256];
        let class_len = GetClassNameW(hwnd, &mut class_buf);
        let class_name = if class_len > 0 {
            String::from_utf16_lossy(&class_buf[..class_len as usize])
        } else {
            String::new()
        };

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return BOOL(1);
        }

        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let is_minimized = IsIconic(hwnd).as_bool();
        let has_owner = GetWindow(hwnd, GW_OWNER)
            .ok()
            .is_some_and(|owner| !owner.0.is_null());

        let mut rc = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rc);
        let width = (rc.right - rc.left).max(0);
        let height = (rc.bottom - rc.top).max(0);

        let candidate = WindowFilterCandidate {
            title: &raw_title,
            class_name: &class_name,
            is_visible: true,
            is_cloaked: false,
            is_minimized,
            is_child: (style & WS_CHILD.0) != 0,
            is_tool_window: (ex_style & WS_EX_TOOLWINDOW.0) != 0,
            is_app_window: (ex_style & WS_EX_APPWINDOW.0) != 0,
            is_no_activate: (ex_style & WS_EX_NOACTIVATE.0) != 0,
            has_owner,
            width,
            height,
            process_id: pid,
        };
        if !should_include_capturable_window(&candidate) {
            return BOOL(1);
        }

        let title = clean_window_display_title(&raw_title);
        if title.is_empty() {
            return BOOL(1);
        }

        let list = &mut *(lparam.0 as *mut Vec<CaptureSourceInfo>);
        list.push(CaptureSourceInfo {
            id: format!("hwnd:{}", hwnd.0 as isize),
            title,
            is_monitor: false,
            is_primary: false,
            is_minimized,
            process_id: pid,
            hwnd_raw: hwnd.0 as isize,
        });
        BOOL(1)
    }
}

/// Captures a single lightweight one-shot preview (16:9 thumbnail + small app icon for windows)
/// without spinning up any continuous WGC capture session or background polling loop.
pub fn capture_source_preview_bgra(
    is_monitor: bool,
    handle_raw: isize,
) -> CapturedSourcePreviewBgra {
    if handle_raw == 0 {
        return CapturedSourcePreviewBgra::default();
    }
    if is_monitor {
        CapturedSourcePreviewBgra {
            thumbnail: capture_monitor_thumbnail_bgra(
                handle_raw,
                PICKER_THUMBNAIL_WIDTH,
                PICKER_THUMBNAIL_HEIGHT,
            ),
            icon: None,
        }
    } else {
        CapturedSourcePreviewBgra {
            thumbnail: capture_window_thumbnail_bgra(
                handle_raw,
                PICKER_THUMBNAIL_WIDTH,
                PICKER_THUMBNAIL_HEIGHT,
            ),
            icon: capture_window_icon_bgra(handle_raw, PICKER_ICON_DIM),
        }
    }
}

pub fn capture_monitor_thumbnail_bgra(
    hmonitor_raw: isize,
    out_w: u32,
    out_h: u32,
) -> Option<CapturedVideoFrame> {
    if hmonitor_raw == 0 || out_w == 0 || out_h == 0 {
        return None;
    }
    unsafe {
        let hmon = HMONITOR(hmonitor_raw as *mut _);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut MONITORINFO).as_bool() {
            return None;
        }
        let rc = info.monitorInfo.rcMonitor;
        let src_w = (rc.right - rc.left).max(0) as u32;
        let src_h = (rc.bottom - rc.top).max(0) as u32;
        let (dst_x, dst_y, dst_w, dst_h) = fit_aspect_rect(src_w, src_h, out_w, out_h)?;

        let screen_dc = GetDC(None);
        if screen_dc.0.is_null() {
            return None;
        }
        let dst_dc = CreateCompatibleDC(Some(screen_dc));
        if dst_dc.0.is_null() {
            let _ = ReleaseDC(None, screen_dc);
            return None;
        }

        let Some((dib, bits_ptr, byte_len)) =
            create_top_down_dib(screen_dc, out_w, out_h, [0x16, 0x0b, 0x0d, 0xFF])
        else {
            let _ = DeleteDC(dst_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        };

        let old_obj = SelectObject(dst_dc, HGDIOBJ(dib.0));
        let _ = SetStretchBltMode(dst_dc, COLORONCOLOR);
        let blt_ok = StretchBlt(
            dst_dc,
            dst_x,
            dst_y,
            dst_w,
            dst_h,
            Some(screen_dc),
            rc.left,
            rc.top,
            src_w as i32,
            src_h as i32,
            SRCCOPY,
        )
        .as_bool();

        let out = if blt_ok {
            let mut bgra = std::slice::from_raw_parts(bits_ptr, byte_len).to_vec();
            for px in bgra.as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
            Some(CapturedVideoFrame {
                width: out_w,
                height: out_h,
                bgra,
            })
        } else {
            None
        };

        let _ = SelectObject(dst_dc, old_obj);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(dst_dc);
        let _ = ReleaseDC(None, screen_dc);
        out
    }
}

pub fn capture_window_thumbnail_bgra(
    hwnd_raw: isize,
    out_w: u32,
    out_h: u32,
) -> Option<CapturedVideoFrame> {
    if hwnd_raw == 0 || out_w == 0 || out_h == 0 {
        return None;
    }
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        if !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || IsHungAppWindow(hwnd).as_bool()
        {
            return None;
        }

        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() {
            return None;
        }
        let raw_w = (rc.right - rc.left).max(0) as u32;
        let raw_h = (rc.bottom - rc.top).max(0) as u32;
        if raw_w < 64 || raw_h < 48 {
            return None;
        }
        let src_w = raw_w.min(3840);
        let src_h = raw_h.min(2400);
        let (dst_x, dst_y, dst_w, dst_h) = fit_aspect_rect(src_w, src_h, out_w, out_h)?;

        let screen_dc = GetDC(None);
        if screen_dc.0.is_null() {
            return None;
        }
        let src_dc = CreateCompatibleDC(Some(screen_dc));
        let dst_dc = CreateCompatibleDC(Some(screen_dc));
        if src_dc.0.is_null() || dst_dc.0.is_null() {
            if !src_dc.0.is_null() {
                let _ = DeleteDC(src_dc);
            }
            if !dst_dc.0.is_null() {
                let _ = DeleteDC(dst_dc);
            }
            let _ = ReleaseDC(None, screen_dc);
            return None;
        }

        let src_bmp = CreateCompatibleBitmap(screen_dc, src_w as i32, src_h as i32);
        if src_bmp.0.is_null() {
            let _ = DeleteDC(src_dc);
            let _ = DeleteDC(dst_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        }

        let Some((dst_dib, bits_ptr, byte_len)) =
            create_top_down_dib(screen_dc, out_w, out_h, [0x16, 0x0b, 0x0d, 0xFF])
        else {
            let _ = DeleteObject(HGDIOBJ(src_bmp.0));
            let _ = DeleteDC(src_dc);
            let _ = DeleteDC(dst_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        };

        let old_src = SelectObject(src_dc, HGDIOBJ(src_bmp.0));
        let old_dst = SelectObject(dst_dc, HGDIOBJ(dst_dib.0));

        let printed = PrintWindow(hwnd, src_dc, PW_RENDER_FULL_CONTENT).as_bool()
            || PrintWindow(hwnd, src_dc, PRINT_WINDOW_FLAGS(0)).as_bool();

        let out = if printed {
            let _ = SetStretchBltMode(dst_dc, COLORONCOLOR);
            let blt_ok = StretchBlt(
                dst_dc,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                Some(src_dc),
                0,
                0,
                src_w as i32,
                src_h as i32,
                SRCCOPY,
            )
            .as_bool();

            if blt_ok {
                let mut bgra = std::slice::from_raw_parts(bits_ptr, byte_len).to_vec();
                let mut non_black_pixels = 0usize;
                for px in bgra.as_chunks_mut::<4>().0 {
                    // Count pixels inside the drawn image that aren't pure black/backdrop.
                    if (px[0] != 0 || px[1] != 0 || px[2] != 0) && px[0..3] != [0x16, 0x0b, 0x0d] {
                        non_black_pixels += 1;
                    }
                    px[3] = 0xFF;
                }
                if non_black_pixels >= 32 {
                    Some(CapturedVideoFrame {
                        width: out_w,
                        height: out_h,
                        bgra,
                    })
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let _ = SelectObject(dst_dc, old_dst);
        let _ = SelectObject(src_dc, old_src);
        let _ = DeleteObject(HGDIOBJ(dst_dib.0));
        let _ = DeleteObject(HGDIOBJ(src_bmp.0));
        let _ = DeleteDC(dst_dc);
        let _ = DeleteDC(src_dc);
        let _ = ReleaseDC(None, screen_dc);
        out
    }
}

pub fn capture_window_icon_bgra(hwnd_raw: isize, dim: u32) -> Option<CapturedVideoFrame> {
    if hwnd_raw == 0 || dim == 0 {
        return None;
    }
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        if !IsWindow(Some(hwnd)).as_bool() || IsHungAppWindow(hwnd).as_bool() {
            return None;
        }

        let mut hicon = HICON::default();
        for kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
            let mut res: usize = 0;
            if SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(kind as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                35,
                Some(&mut res),
            )
            .0 != 0
                && res != 0
            {
                hicon = HICON(res as *mut _);
                break;
            }
        }

        #[cfg(target_pointer_width = "64")]
        if hicon.0.is_null() {
            for idx in [GCLP_HICON, GCLP_HICONSM] {
                let ptr = GetClassLongPtrW(hwnd, idx);
                if ptr != 0 {
                    hicon = HICON(ptr as *mut _);
                    break;
                }
            }
        }

        if hicon.0.is_null() {
            return None;
        }

        let screen_dc = GetDC(None);
        if screen_dc.0.is_null() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.0.is_null() {
            let _ = ReleaseDC(None, screen_dc);
            return None;
        }

        // Pre-fill with dark Astra badge surface (`#171229`) so OS alpha-blending produces clean opaque edges.
        let bg_pixel = [0x29u8, 0x12, 0x17, 0xFF];
        let Some((dib, bits_ptr, byte_len)) = create_top_down_dib(screen_dc, dim, dim, bg_pixel)
        else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        };

        let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
        let drawn = DrawIconEx(
            mem_dc, 0, 0, hicon, dim as i32, dim as i32, 0, None, DI_NORMAL,
        )
        .is_ok();

        let out = if drawn {
            let mut bgra = std::slice::from_raw_parts(bits_ptr, byte_len).to_vec();
            for px in bgra.as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
            Some(CapturedVideoFrame {
                width: dim,
                height: dim,
                bgra,
            })
        } else {
            None
        };

        let _ = SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
        out
    }
}

unsafe fn create_top_down_dib(
    screen_dc: HDC,
    width: u32,
    height: u32,
    fill_bgra: [u8; 4],
) -> Option<(windows::Win32::Graphics::Gdi::HBITMAP, *mut u8, usize)> {
    unsafe {
        let byte_len = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: byte_len as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(
            Some(screen_dc),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            None,
            0,
        )
        .ok()?;
        if dib.0.is_null() || bits_ptr.is_null() {
            if !dib.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(dib.0));
            }
            return None;
        }
        let slice = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, byte_len);
        for px in slice.as_chunks_mut::<4>().0 {
            *px = fill_bgra;
        }
        Some((dib, bits_ptr as *mut u8, byte_len))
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
                    loop {
                        if !running_cb.load(Ordering::Acquire) {
                            break;
                        }
                        let mut latest = None;
                        while let Ok(next) = pool.TryGetNextFrame() {
                            latest = Some(next);
                        }
                        let Some(frame) = latest else {
                            break;
                        };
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
