use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, MSG, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
    WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::{GlobalHotkeyEvent, HotkeyBindings};

static PTT_VK: AtomicU32 = AtomicU32::new(0);
static MUTE_VK: AtomicU32 = AtomicU32::new(0);
static DEAFEN_VK: AtomicU32 = AtomicU32::new(0);
static PTT_DOWN: AtomicBool = AtomicBool::new(false);
static MUTE_DOWN: AtomicBool = AtomicBool::new(false);
static DEAFEN_DOWN: AtomicBool = AtomicBool::new(false);
static HOOK_EVENT_TX: OnceLock<std::sync::Mutex<Option<Sender<GlobalHotkeyEvent>>>> =
    OnceLock::new();

/// Low-level `WH_KEYBOARD_LL` global hotkey engine running on a dedicated Win32 message-pump thread.
/// Works reliably over fullscreen DirectX / Vulkan games for Push-to-Talk, Mute, and Deafen
/// without ever blocking the OS keyboard hook callback.
pub struct WindowsGlobalHotkeyHook {
    thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl WindowsGlobalHotkeyHook {
    pub fn start(bindings: HotkeyBindings) -> Result<(Self, Receiver<GlobalHotkeyEvent>), String> {
        update_bindings(bindings);

        let (ev_tx, ev_rx) = mpsc::channel();
        let tx_cell = HOOK_EVENT_TX.get_or_init(|| std::sync::Mutex::new(None));
        *tx_cell.lock().unwrap() = Some(ev_tx);

        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();

        let join_handle = std::thread::Builder::new()
            .name("astra-wh-keyboard-ll".into())
            .spawn(move || unsafe {
                let tid = GetCurrentThreadId();
                let hook: HHOOK = SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(low_level_keyboard_proc),
                    std::ptr::null_mut(),
                    0,
                );
                if hook.is_null() {
                    let _ = ready_tx.send(Err("SetWindowsHookExW(WH_KEYBOARD_LL) failed".into()));
                    return;
                }
                let _ = ready_tx.send(Ok(tid));

                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                UnhookWindowsHookEx(hook);
            })
            .map_err(|e| format!("failed to spawn WH_KEYBOARD_LL thread: {e}"))?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| "WH_KEYBOARD_LL thread exited before init".to_string())??;

        Ok((
            Self {
                thread_id,
                join_handle: Some(join_handle),
            },
            ev_rx,
        ))
    }

    pub fn update_bindings(&self, bindings: HotkeyBindings) {
        update_bindings(bindings);
    }

    pub fn stop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
            }
            self.thread_id = 0;
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
        if let Some(cell) = HOOK_EVENT_TX.get() {
            *cell.lock().unwrap() = None;
        }
    }
}

impl Drop for WindowsGlobalHotkeyHook {
    fn drop(&mut self) {
        self.stop();
    }
}

fn update_bindings(bindings: HotkeyBindings) {
    PTT_VK.store(bindings.ptt_vk.unwrap_or(0), Ordering::Relaxed);
    MUTE_VK.store(bindings.mute_vk.unwrap_or(0), Ordering::Relaxed);
    DEAFEN_VK.store(bindings.deafen_vk.unwrap_or(0), Ordering::Relaxed);
    PTT_DOWN.store(false, Ordering::Relaxed);
    MUTE_DOWN.store(false, Ordering::Relaxed);
    DEAFEN_DOWN.store(false, Ordering::Relaxed);
}

fn emit_hook_event(ev: GlobalHotkeyEvent) {
    if let Some(cell) = HOOK_EVENT_TX.get()
        && let Ok(guard) = cell.try_lock()
        && let Some(ref tx) = *guard
    {
        let _ = tx.send(ev);
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam != 0 {
        let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let vk = kb.vkCode;
        let msg = wparam as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

        let ptt = PTT_VK.load(Ordering::Relaxed);
        if ptt != 0 && vk == ptt {
            if is_down && !PTT_DOWN.swap(true, Ordering::SeqCst) {
                emit_hook_event(GlobalHotkeyEvent::PushToTalk(true));
            } else if is_up && PTT_DOWN.swap(false, Ordering::SeqCst) {
                emit_hook_event(GlobalHotkeyEvent::PushToTalk(false));
            }
        }

        let mute = MUTE_VK.load(Ordering::Relaxed);
        if mute != 0 && vk == mute {
            if is_down && !MUTE_DOWN.swap(true, Ordering::SeqCst) {
                emit_hook_event(GlobalHotkeyEvent::ToggleMute);
            } else if is_up {
                MUTE_DOWN.store(false, Ordering::SeqCst);
            }
        }

        let deafen = DEAFEN_VK.load(Ordering::Relaxed);
        if deafen != 0 && vk == deafen {
            if is_down && !DEAFEN_DOWN.swap(true, Ordering::SeqCst) {
                emit_hook_event(GlobalHotkeyEvent::ToggleDeafen);
            } else if is_up {
                DEAFEN_DOWN.store(false, Ordering::SeqCst);
            }
        }
    }

    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}
