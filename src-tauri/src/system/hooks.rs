use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;
use std::thread;
use std::time::Instant;
use tauri::{AppHandle, Emitter};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, GetAsyncKeyState, GetKeyState, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_CAPITAL,
    VK_CONTROL, VK_LWIN, VK_MENU, VK_NUMLOCK, VK_RWIN, VK_SCROLL, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetModuleHandleW(lpModuleName: *const u16) -> HINSTANCE;
}

static WIN_KEY_LOCKED: AtomicBool = AtomicBool::new(false);
static WIN_PHYSICALLY_DOWN: AtomicBool = AtomicBool::new(false);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static HOOK_STATE_LOCK: Mutex<()> = Mutex::new(());
static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

// Tracked toggle states (Caps Lock, Num Lock, Scroll Lock)
static CAPS_STATE: AtomicBool = AtomicBool::new(false);
static NUM_STATE: AtomicBool = AtomicBool::new(false);
static SCROLL_STATE: AtomicBool = AtomicBool::new(false);

static CAPS_PHYSICALLY_DOWN: AtomicBool = AtomicBool::new(false);
static NUM_PHYSICALLY_DOWN: AtomicBool = AtomicBool::new(false);
static SCROLL_PHYSICALLY_DOWN: AtomicBool = AtomicBool::new(false);

static LAST_CAPS_PRESS: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_NUM_PRESS: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_SCROLL_PRESS: Mutex<Option<Instant>> = Mutex::new(None);

/// 通用快捷键总线的 keydown 边沿去重状态：(触发过的 VK, 触发时刻)。
///
/// 背景：按住任意键不放时 Windows 会以 ~30ms 间隔持续投递 WM_KEYDOWN（typematic 自动重复）。
/// 快捷键匹配挂在 keydown 上且没有独立去重，导致一次长按 `Ctrl+Shift+F` 能把强冷
/// 来回复位几十次（风扇转速剧烈抖动）。Caps/Num/Scroll 各自已有 *_PHYSICALLY_DOWN 去重，
/// 这里是通用总线漏掉的那一环。
///
/// 记录"上一次真正触发匹配的键"，在该键 keyup 之前不再重复触发；
/// 同时带 1200ms 超时兜底，防止 keyup 事件丢失（切窗口/锁屏）后该键被永久卡死。
static SHORTCUT_HELD: Mutex<Option<(u32, Instant)>> = Mutex::new(None);

/// 自动重复判定窗口：同一 VK 在此时间内连续 keydown 视为长按重复，不重复触发
const SHORTCUT_AUTO_REPEAT_WINDOW: std::time::Duration = std::time::Duration::from_millis(1200);

/// Query true live lock key toggle state safely without AttachThreadInput deadlocks
unsafe fn query_hardware_lock_state(vk: u16) -> bool {
    (GetKeyState(vk as i32) & 1) != 0
}

unsafe extern "system" fn low_level_keyboard_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if n_code >= 0 {
        let msg = w_param.0 as u32;
        let kbd_struct = *(l_param.0 as *const KBDLLHOOKSTRUCT);
        let vk = kbd_struct.vkCode as u16;

        // Bypass dummy mask key (0xE8) from interfering with interactive lighting or lock logic
        if vk == 0xE8 {
            return CallNextHookEx(None, n_code, w_param, l_param);
        }

        // 1. Win Key Lock Software Interception
        if WIN_KEY_LOCKED.load(Ordering::SeqCst) {
            if vk == VK_LWIN.0 || vk == VK_RWIN.0 {
                let is_injected = (kbd_struct.flags.0 & 0x10) != 0;
                if !is_injected {
                    // Industry-standard MenuMaskKey technique (AutoHotkey / PowerToys):
                    // When Windows detects a standalone Win key release without any intervening keys,
                    // the Windows Shell (explorer.exe) triggers the Start Menu from the kernel input path,
                    // completely bypassing normal window message queues even if WH_KEYBOARD_LL returns 1!
                    // Furthermore, once popped up, subsequent Win presses cannot dismiss it because the hook eats them.
                    // Emitting unassigned dummy virtual-key 0xE8 down+up breaks the standalone modifier sequence,
                    // guaranteeing 100% that the Start Menu will NEVER be invoked, while swallowing Win key completely.
                    if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                        if !WIN_PHYSICALLY_DOWN.swap(true, Ordering::SeqCst) {
                            keybd_event(0xE8, 0, KEYBD_EVENT_FLAGS(0), 0);
                            keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
                        }
                    } else if msg == WM_KEYUP || msg == WM_SYSKEYUP {
                        WIN_PHYSICALLY_DOWN.store(false, Ordering::SeqCst);
                        keybd_event(0xE8, 0, KEYBD_EVENT_FLAGS(0), 0);
                        keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
                    }
                }
                return LRESULT(1);
            }
        }

        // 0. Interactive lighting keystroke ingestion (0ms lock-free event push)
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            crate::driver::streamer::tracker::push_interactive_key_event(vk as i32);

            // 0.1 Universal Shortcut Bus (Route 2: Hardware & System Shortcut Dispatch)
            //      注意：这里只处理 keydown 首次按下，长按产生的 typematic 重复必须挡掉。
            if let Some(app) = APP_HANDLE.get() {
                let is_auto_repeat = {
                    let held = SHORTCUT_HELD.lock();
                    match *held {
                        Some((held_vk, at)) => {
                            held_vk == vk as u32 && at.elapsed() < SHORTCUT_AUTO_REPEAT_WINDOW
                        }
                        None => false,
                    }
                };

                if !is_auto_repeat {
                    let is_ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                    let is_alt = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
                    let is_shift = (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                    let is_win = (GetAsyncKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0
                        || (GetAsyncKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0;

                    if crate::system::shortcuts::check_match_and_trigger(app, vk, is_ctrl, is_alt, is_shift, is_win) {
                        // 只有真正命中快捷键才记录，避免普通按键污染去重状态
                        *SHORTCUT_HELD.lock() = Some((vk as u32, Instant::now()));
                        return LRESULT(1);
                    }
                } else {
                    crate::log_debug!("HOOKS", "Shortcut auto-repeat suppressed for VK 0x{:X}", vk);
                }
            }
        }

        // 2. Lock Keys Notification (Caps Lock, Num Lock, Scroll Lock)
        // Trigger on initial WM_KEYDOWN only; reject typematic auto-repeat while physically held
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            if let Some(app) = APP_HANDLE.get() {
                if vk == VK_CAPITAL.0 {
                    let was_down = CAPS_PHYSICALLY_DOWN.swap(true, Ordering::SeqCst);
                    if !was_down {
                        let mut last = LAST_CAPS_PRESS.lock();
                        let should_fire = match *last {
                            Some(t) => t.elapsed() >= std::time::Duration::from_millis(60),
                            None => true,
                        };
                        if should_fire {
                            *last = Some(Instant::now());
                            drop(last);

                            // Invert state immediately for 0ms visual feedback
                            let new_val = !CAPS_STATE.load(Ordering::Relaxed);
                            CAPS_STATE.store(new_val, Ordering::Relaxed);
                            crate::log_info!("HOOKS", "Caps Lock key-down: toggled to {}", new_val);
                            crate::system::osd_window::wake_osd_if_enabled(app);
                            let _ = app.emit("caps-lock-changed", new_val);
                            let _ = app.emit_to("main", "caps-lock-changed", new_val);
                            let _ = app.emit_to("osd", "caps-lock-changed", new_val);

                            // 35ms asynchronous hardware verification against foreground thread
                            let app_clone = app.clone();
                            thread::spawn(move || {
                                thread::sleep(std::time::Duration::from_millis(35));
                                let hw_val = unsafe { query_hardware_lock_state(VK_CAPITAL.0) };
                                if hw_val != CAPS_STATE.load(Ordering::Relaxed) {
                                    CAPS_STATE.store(hw_val, Ordering::Relaxed);
                                    crate::log_info!("HOOKS", "Caps Lock hardware sync corrected to: {}", hw_val);
                                    crate::system::osd_window::wake_osd_if_enabled(&app_clone);
                                    let _ = app_clone.emit("caps-lock-changed", hw_val);
                                    let _ = app_clone.emit_to("main", "caps-lock-changed", hw_val);
                                    let _ = app_clone.emit_to("osd", "caps-lock-changed", hw_val);
                                }
                            });
                        }
                    }
                } else if vk == VK_NUMLOCK.0 {
                    let was_down = NUM_PHYSICALLY_DOWN.swap(true, Ordering::SeqCst);
                    if !was_down {
                        let mut last = LAST_NUM_PRESS.lock();
                        let should_fire = match *last {
                            Some(t) => t.elapsed() >= std::time::Duration::from_millis(60),
                            None => true,
                        };
                        if should_fire {
                            *last = Some(Instant::now());
                            drop(last);

                            let new_val = !NUM_STATE.load(Ordering::Relaxed);
                            NUM_STATE.store(new_val, Ordering::Relaxed);
                            crate::log_info!("HOOKS", "Num Lock key-down: toggled to {}", new_val);
                            crate::system::osd_window::wake_osd_if_enabled(app);
                            let _ = app.emit("num-lock-changed", new_val);
                            let _ = app.emit_to("main", "num-lock-changed", new_val);
                            let _ = app.emit_to("osd", "num-lock-changed", new_val);

                            let app_clone = app.clone();
                            thread::spawn(move || {
                                thread::sleep(std::time::Duration::from_millis(35));
                                let hw_val = unsafe { query_hardware_lock_state(VK_NUMLOCK.0) };
                                if hw_val != NUM_STATE.load(Ordering::Relaxed) {
                                    NUM_STATE.store(hw_val, Ordering::Relaxed);
                                    crate::log_info!("HOOKS", "Num Lock hardware sync corrected to: {}", hw_val);
                                    crate::system::osd_window::wake_osd_if_enabled(&app_clone);
                                    let _ = app_clone.emit("num-lock-changed", hw_val);
                                    let _ = app_clone.emit_to("main", "num-lock-changed", hw_val);
                                    let _ = app_clone.emit_to("osd", "num-lock-changed", hw_val);
                                }
                            });
                        }
                    }
                } else if vk == VK_SCROLL.0 {
                    let was_down = SCROLL_PHYSICALLY_DOWN.swap(true, Ordering::SeqCst);
                    if !was_down {
                        let mut last = LAST_SCROLL_PRESS.lock();
                        let should_fire = match *last {
                            Some(t) => t.elapsed() >= std::time::Duration::from_millis(60),
                            None => true,
                        };
                        if should_fire {
                            *last = Some(Instant::now());
                            drop(last);

                            let new_val = !SCROLL_STATE.load(Ordering::Relaxed);
                            SCROLL_STATE.store(new_val, Ordering::Relaxed);
                            crate::log_info!("HOOKS", "Scroll Lock key-down: toggled to {}", new_val);
                            crate::system::osd_window::wake_osd_if_enabled(app);
                            let _ = app.emit("scroll-lock-changed", new_val);
                            let _ = app.emit_to("main", "scroll-lock-changed", new_val);
                            let _ = app.emit_to("osd", "scroll-lock-changed", new_val);

                            let app_clone = app.clone();
                            thread::spawn(move || {
                                thread::sleep(std::time::Duration::from_millis(35));
                                let hw_val = unsafe { query_hardware_lock_state(VK_SCROLL.0) };
                                if hw_val != SCROLL_STATE.load(Ordering::Relaxed) {
                                    SCROLL_STATE.store(hw_val, Ordering::Relaxed);
                                    crate::log_info!("HOOKS", "Scroll Lock hardware sync corrected to: {}", hw_val);
                                    crate::system::osd_window::wake_osd_if_enabled(&app_clone);
                                    let _ = app_clone.emit("scroll-lock-changed", hw_val);
                                    let _ = app_clone.emit_to("main", "scroll-lock-changed", hw_val);
                                    let _ = app_clone.emit_to("osd", "scroll-lock-changed", hw_val);
                                }
                            });
                        }
                    }
                }
            }
        } else if msg == WM_KEYUP || msg == WM_SYSKEYUP {
            // 快捷键去重状态复位：键已抬起，下一次按下应重新参与匹配
            {
                let mut held = SHORTCUT_HELD.lock();
                if matches!(*held, Some((held_vk, _)) if held_vk == vk as u32) {
                    *held = None;
                }
            }
            if vk == VK_CAPITAL.0 {
                CAPS_PHYSICALLY_DOWN.store(false, Ordering::SeqCst);
            } else if vk == VK_NUMLOCK.0 {
                NUM_PHYSICALLY_DOWN.store(false, Ordering::SeqCst);
            } else if vk == VK_SCROLL.0 {
                SCROLL_PHYSICALLY_DOWN.store(false, Ordering::SeqCst);
            }
        }
    }
    CallNextHookEx(None, n_code, w_param, l_param)
}

pub fn is_win_key_locked() -> bool {
    WIN_KEY_LOCKED.load(Ordering::SeqCst)
}

/// Initialize the permanent low-level keyboard hook with its dedicated message pump
pub fn init_hooks(app: &AppHandle) {
    let _ = APP_HANDLE.set(app.clone());

    // Query initial hardware toggle states
    unsafe {
        let init_caps = query_hardware_lock_state(VK_CAPITAL.0);
        let init_num = query_hardware_lock_state(VK_NUMLOCK.0);
        let init_scroll = query_hardware_lock_state(VK_SCROLL.0);

        CAPS_STATE.store(init_caps, Ordering::SeqCst);
        NUM_STATE.store(init_num, Ordering::SeqCst);
        SCROLL_STATE.store(init_scroll, Ordering::SeqCst);

        crate::log_info!(
            "HOOKS",
            "Keyboard lock states initialized: Caps={}, Num={}, Scroll={}",
            init_caps,
            init_num,
            init_scroll
        );
    }

    crate::system::shortcuts::init_shortcuts();

    ensure_hook_running();
}

fn ensure_hook_running() {
    let _guard = HOOK_STATE_LOCK.lock();
    let current_tid = HOOK_THREAD_ID.load(Ordering::SeqCst);
    if current_tid != 0 {
        return;
    }

    thread::spawn(|| {
        unsafe {
            let tid = GetCurrentThreadId();
            HOOK_THREAD_ID.store(tid, Ordering::SeqCst);

            let h_mod = GetModuleHandleW(std::ptr::null());
            let hook = match SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(low_level_keyboard_proc),
                h_mod,
                0,
            ) {
                Ok(h) => h,
                Err(e) => {
                    crate::log_error!("HOOKS", "Failed to install low-level keyboard hook: {:?}", e);
                    HOOK_THREAD_ID.store(0, Ordering::SeqCst);
                    return;
                }
            };

            crate::log_info!("HOOKS", "Low-level keyboard hook installed successfully (TID: {})", tid);

            // Win32 Message Pump for WH_KEYBOARD_LL
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0).as_bool() {
                if msg.message == WM_QUIT {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let _ = UnhookWindowsHookEx(hook);
            HOOK_THREAD_ID.store(0, Ordering::SeqCst);
            crate::log_info!("HOOKS", "Low-level keyboard hook unhooked");
        }
    });
}

pub fn set_win_key_locked(locked: bool) {
    WIN_KEY_LOCKED.store(locked, Ordering::SeqCst);
    if !locked {
        WIN_PHYSICALLY_DOWN.store(false, Ordering::SeqCst);
    }
    ensure_hook_running();
}

