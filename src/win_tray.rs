use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Debug, Clone, Copy)]
pub enum TrayCmd {
    TogglePlayPause,
    NextTrack,
    PrevTrack,
    StopAudio,
    ToggleMiniPlayer,
    ShowMainWindow,
    ToggleMainWindow,
    Quit,
}

const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_TIMER: u32 = 0x0113;
const WM_HOTKEY: u32 = 0x0312;
const WM_APP: u32 = 0x8000;
const WM_TRAYICON: u32 = WM_APP + 1;
const WM_UPDATE_TIP: u32 = WM_APP + 2;
const WM_NULL: u32 = 0x0000;

const WM_LBUTTONUP: usize = 0x0202;
const WM_LBUTTONDBLCLK: usize = 0x0203;
const WM_RBUTTONUP: usize = 0x0205;

const NIM_ADD: u32 = 0x00000000;
const NIM_MODIFY: u32 = 0x00000001;
const NIM_DELETE: u32 = 0x00000002;
const NIF_MESSAGE: u32 = 0x00000001;
const NIF_ICON: u32 = 0x00000002;
const NIF_TIP: u32 = 0x00000004;

const IMAGE_ICON: u32 = 1;
const LR_LOADFROMFILE: u32 = 0x0010;
const LR_DEFAULTSIZE: u32 = 0x0040;

const MF_STRING: u32 = 0x0000;
const MF_CHECKED: u32 = 0x0008;
const MF_SEPARATOR: u32 = 0x0800;

const TPM_RIGHTBUTTON: u32 = 0x0002;
const TPM_NONOTIFY: u32 = 0x0080;
const TPM_RETURNCMD: u32 = 0x0100;

const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_NOREPEAT: u32 = 0x4000;

const VK_SPACE: u32 = 0x20;
const VK_LEFT: u32 = 0x25;
const VK_RIGHT: u32 = 0x27;
const VK_M: u32 = 0x4D;
const VK_MEDIA_NEXT_TRACK: u32 = 0xB0;
const VK_MEDIA_PREV_TRACK: u32 = 0xB1;
const VK_MEDIA_STOP: u32 = 0xB2;
const VK_MEDIA_PLAY_PAUSE: u32 = 0xB3;

const HK_MEDIA_PP: i32 = 1;
const HK_MEDIA_NEXT: i32 = 2;
const HK_MEDIA_PREV: i32 = 3;
const HK_MEDIA_STOP: i32 = 4;
const HK_CTRL_ALT_SPACE: i32 = 5;
const HK_CTRL_ALT_RIGHT: i32 = 6;
const HK_CTRL_ALT_LEFT: i32 = 7;
const HK_CTRL_ALT_M: i32 = 8;

const CMD_PLAY_PAUSE: usize = 1001;
const CMD_PREV: usize = 1002;
const CMD_NEXT: usize = 1003;
const CMD_MINI: usize = 1004;
const CMD_TOGGLE_WIN: usize = 1005;
const CMD_QUIT: usize = 1006;

const GWL_EXSTYLE: i32 = -20;
const WS_EX_TOPMOST: isize = 0x00000008;
const WS_EX_TOOLWINDOW: isize = 0x00000080;
const WS_EX_NOACTIVATE: isize = 0x08000000;

const HWND_TOPMOST: *mut c_void = (-1isize) as *mut c_void;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_FRAMECHANGED: u32 = 0x0020;

const SW_HIDE: i32 = 0;
const SW_SHOW: i32 = 5;
const SW_RESTORE: i32 = 9;

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: *mut c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: Point,
    lprivate: u32,
}

type WndProc = unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize;

#[repr(C)]
struct WndClassExW {
    cb_size: u32,
    style: u32,
    lpfn_wnd_proc: WndProc,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: *mut c_void,
    h_icon: *mut c_void,
    h_cursor: *mut c_void,
    hbr_background: *mut c_void,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: *mut c_void,
}

#[repr(C)]
struct NotifyIconDataW {
    cb_size: u32,
    hwnd: *mut c_void,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: *mut c_void,
    sz_tip: [u16; 128],
    dw_state: u32,
    dw_state_mask: u32,
    sz_info: [u16; 256],
    u_version: u32,
    sz_info_title: [u16; 64],
    dw_info_flags: u32,
    guid_item: [u8; 16],
    h_balloon_icon: *mut c_void,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        n_width: i32,
        n_height: i32,
        h_wnd_parent: *mut c_void,
        h_menu: *mut c_void,
        h_instance: *mut c_void,
        lp_param: *mut c_void,
    ) -> *mut c_void;
    fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(lp_msg: *mut Msg, hwnd: *mut c_void, w_msg_filter_min: u32, w_msg_filter_max: u32) -> i32;
    fn TranslateMessage(lp_msg: *const Msg) -> i32;
    fn DispatchMessageW(lp_msg: *const Msg) -> isize;
    fn PostQuitMessage(n_exit_code: i32);
    fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn DestroyWindow(hwnd: *mut c_void) -> i32;
    fn LoadImageW(
        hinst: *mut c_void,
        name: *const u16,
        img_type: u32,
        cx: i32,
        cy: i32,
        fu_load: u32,
    ) -> *mut c_void;
    fn LoadIconW(hinst: *mut c_void, name: *const u16) -> *mut c_void;
    fn DestroyIcon(hicon: *mut c_void) -> i32;
    fn RegisterHotKey(hwnd: *mut c_void, id: i32, fs_modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hwnd: *mut c_void, id: i32) -> i32;
    fn SetTimer(hwnd: *mut c_void, n_id_event: usize, u_elapse: u32, lp_timer_func: *mut c_void) -> usize;
    fn KillTimer(hwnd: *mut c_void, u_id_event: usize) -> i32;
    fn CreatePopupMenu() -> *mut c_void;
    fn AppendMenuW(hmenu: *mut c_void, u_flags: u32, u_id_new_item: usize, lp_new_item: *const u16) -> i32;
    fn TrackPopupMenu(
        hmenu: *mut c_void,
        u_flags: u32,
        x: i32,
        y: i32,
        n_reserved: i32,
        hwnd: *mut c_void,
        prc_rect: *const c_void,
    ) -> i32;
    fn DestroyMenu(hmenu: *mut c_void) -> i32;
    fn GetCursorPos(lp_point: *mut Point) -> i32;
    fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> *mut c_void;
    fn ShowWindow(hwnd: *mut c_void, n_cmd_show: i32) -> i32;
    fn IsIconic(hwnd: *mut c_void) -> i32;
    fn GetWindowLongPtrW(hwnd: *mut c_void, n_index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: *mut c_void, n_index: i32, dw_new_long: isize) -> isize;
    fn SetWindowPos(
        hwnd: *mut c_void,
        hwnd_insert_after: *mut c_void,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        u_flags: u32,
    ) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(dw_message: u32, lp_data: *mut NotifyIconDataW) -> i32;
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Mutexes here only guard simple UI state (strings, HWND, icon handle), so a
/// poisoned lock can be recovered instead of silently disabling the tray.
fn lock_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn fill_tip(buf: &mut [u16; 128], text: &str) {
    buf.fill(0);
    for (i, u) in text.encode_utf16().take(127).enumerate() {
        buf[i] = u;
    }
}

struct TrayShared {
    tx: Sender<TrayCmd>,
    ctx: egui::Context,
    tooltip: Mutex<String>,
    audio_playing: Arc<AtomicBool>,
    mini_open: Arc<AtomicBool>,
    icon_handle: Mutex<usize>,
}

static TRAY_GLOBAL: Mutex<Option<Arc<TrayShared>>> = Mutex::new(None);

unsafe extern "system" fn tray_wnd_proc(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize {
    let shared = lock_recover(&TRAY_GLOBAL).clone();
    match msg {
        WM_TIMER => {
            if let Some(st) = shared {
                if st.audio_playing.load(Ordering::Relaxed) {
                    st.ctx.request_repaint();
                }
            }
            0
        }
        WM_HOTKEY => {
            if let Some(st) = shared {
                let cmd = match wparam as i32 {
                    HK_MEDIA_PP | HK_CTRL_ALT_SPACE => Some(TrayCmd::TogglePlayPause),
                    HK_MEDIA_NEXT | HK_CTRL_ALT_RIGHT => Some(TrayCmd::NextTrack),
                    HK_MEDIA_PREV | HK_CTRL_ALT_LEFT => Some(TrayCmd::PrevTrack),
                    HK_MEDIA_STOP => Some(TrayCmd::StopAudio),
                    HK_CTRL_ALT_M => Some(TrayCmd::ToggleMiniPlayer),
                    _ => None,
                };
                if let Some(c) = cmd {
                    let _ = st.tx.send(c);
                    st.ctx.request_repaint();
                }
            }
            0
        }
        WM_TRAYICON => {
            let ev = (lparam as usize) & 0xFFFF;
            if let Some(st) = shared {
                if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                    let _ = st.tx.send(TrayCmd::ShowMainWindow);
                    st.ctx.request_repaint();
                } else if ev == WM_RBUTTONUP {
                    let hmenu = CreatePopupMenu();
                    if !hmenu.is_null() {
                        let playing = st.audio_playing.load(Ordering::Relaxed);
                        let mini = st.mini_open.load(Ordering::Relaxed);
                        let lbl_pp = to_wide(if playing { "⏸ Пауза" } else { "▶ Играть / Пауза" });
                        let lbl_prev = to_wide("⏮ Предыдущий трек");
                        let lbl_next = to_wide("⏭ Следующий трек");
                        let lbl_mini = to_wide(if mini {
                            "⤢ Развернуть из мини-плеера"
                        } else {
                            "🎵 Свернуть в мини-плеер"
                        });
                        let lbl_win = to_wide("🪟 Показать / Скрыть LocalBooru");
                        let lbl_quit = to_wide("🚪 Выход");

                        AppendMenuW(hmenu, MF_STRING, CMD_PLAY_PAUSE, lbl_pp.as_ptr());
                        AppendMenuW(hmenu, MF_STRING, CMD_PREV, lbl_prev.as_ptr());
                        AppendMenuW(hmenu, MF_STRING, CMD_NEXT, lbl_next.as_ptr());
                        AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
                        AppendMenuW(
                            hmenu,
                            MF_STRING | if mini { MF_CHECKED } else { 0 },
                            CMD_MINI,
                            lbl_mini.as_ptr(),
                        );
                        AppendMenuW(hmenu, MF_STRING, CMD_TOGGLE_WIN, lbl_win.as_ptr());
                        AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
                        AppendMenuW(hmenu, MF_STRING, CMD_QUIT, lbl_quit.as_ptr());

                        let mut pt = Point { x: 0, y: 0 };
                        GetCursorPos(&mut pt);
                        SetForegroundWindow(hwnd);
                        let sel = TrackPopupMenu(
                            hmenu,
                            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                            pt.x,
                            pt.y,
                            0,
                            hwnd,
                            std::ptr::null(),
                        ) as usize;
                        PostMessageW(hwnd, WM_NULL, 0, 0);
                        DestroyMenu(hmenu);

                        let cmd = match sel {
                            CMD_PLAY_PAUSE => Some(TrayCmd::TogglePlayPause),
                            CMD_PREV => Some(TrayCmd::PrevTrack),
                            CMD_NEXT => Some(TrayCmd::NextTrack),
                            CMD_MINI => Some(TrayCmd::ToggleMiniPlayer),
                            CMD_TOGGLE_WIN => Some(TrayCmd::ToggleMainWindow),
                            CMD_QUIT => Some(TrayCmd::Quit),
                            _ => None,
                        };
                        if let Some(c) = cmd {
                            let _ = st.tx.send(c);
                            st.ctx.request_repaint();
                        }
                    }
                }
            }
            0
        }
        WM_UPDATE_TIP => {
            if let Some(st) = shared {
                let tip = lock_recover(&st.tooltip).clone();
                let icon_ptr = *lock_recover(&st.icon_handle) as *mut c_void;
                let mut nid: NotifyIconDataW = std::mem::zeroed();
                nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
                nid.hwnd = hwnd;
                nid.u_id = 1;
                nid.u_flags = NIF_TIP | if !icon_ptr.is_null() { NIF_ICON } else { 0 };
                nid.h_icon = icon_ptr;
                fill_tip(&mut nid.sz_tip, &tip);
                Shell_NotifyIconW(NIM_MODIFY, &mut nid);
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, 1);
            for id in [
                HK_MEDIA_PP,
                HK_MEDIA_NEXT,
                HK_MEDIA_PREV,
                HK_MEDIA_STOP,
                HK_CTRL_ALT_SPACE,
                HK_CTRL_ALT_RIGHT,
                HK_CTRL_ALT_LEFT,
                HK_CTRL_ALT_M,
            ] {
                UnregisterHotKey(hwnd, id);
            }
            let mut nid: NotifyIconDataW = std::mem::zeroed();
            nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
            nid.hwnd = hwnd;
            nid.u_id = 1;
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            if let Some(st) = shared {
                let mut h = lock_recover(&st.icon_handle);
                if *h != 0 {
                    DestroyIcon(*h as *mut c_void);
                    *h = 0;
                }
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub struct WinTrayHandle {
    pub rx: Receiver<TrayCmd>,
    hwnd: Arc<Mutex<usize>>,
    shared: Arc<TrayShared>,
    last_tip: String,
}

impl WinTrayHandle {
    pub fn start(ctx: egui::Context) -> Self {
        let (tx, rx) = unbounded();
        let shared = Arc::new(TrayShared {
            tx,
            ctx,
            tooltip: Mutex::new("LocalBooru".to_string()),
            audio_playing: Arc::new(AtomicBool::new(false)),
            mini_open: Arc::new(AtomicBool::new(false)),
            icon_handle: Mutex::new(0),
        });
        *lock_recover(&TRAY_GLOBAL) = Some(shared.clone());
        let hwnd_slot = Arc::new(Mutex::new(0usize));
        let hwnd_bg = hwnd_slot.clone();
        let shared_bg = shared.clone();

        thread::spawn(move || unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let cls = to_wide("LocalBooruTrayHostClass");
            let wc = WndClassExW {
                cb_size: std::mem::size_of::<WndClassExW>() as u32,
                style: 0,
                lpfn_wnd_proc: tray_wnd_proc,
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinst,
                h_icon: std::ptr::null_mut(),
                h_cursor: std::ptr::null_mut(),
                hbr_background: std::ptr::null_mut(),
                lpsz_menu_name: std::ptr::null(),
                lpsz_class_name: cls.as_ptr(),
                h_icon_sm: std::ptr::null_mut(),
            };
            RegisterClassExW(&wc);

            let title = to_wide("LocalBooruTrayHost");
            let hwnd = CreateWindowExW(
                0,
                cls.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinst,
                std::ptr::null_mut(),
            );
            if hwnd.is_null() {
                return;
            }
            *lock_recover(&hwnd_bg) = hwnd as usize;

            // Load tray icon from exe directory
            let ico_path = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("icon.ico")))
                .filter(|p| p.exists())
                .unwrap_or_else(|| std::path::PathBuf::from("icon.ico"));
            let ico_w = to_wide(&ico_path.to_string_lossy());
            let mut hicon = LoadImageW(
                std::ptr::null_mut(),
                ico_w.as_ptr(),
                IMAGE_ICON,
                16,
                16,
                LR_LOADFROMFILE | LR_DEFAULTSIZE,
            );
            if hicon.is_null() {
                hicon = LoadIconW(std::ptr::null_mut(), 32512usize as *const u16); // IDI_APPLICATION
            } else {
                *lock_recover(&shared_bg.icon_handle) = hicon as usize;
            }

            let mut nid: NotifyIconDataW = std::mem::zeroed();
            nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
            nid.hwnd = hwnd;
            nid.u_id = 1;
            nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.u_callback_message = WM_TRAYICON;
            nid.h_icon = hicon;
            fill_tip(&mut nid.sz_tip, "LocalBooru");
            Shell_NotifyIconW(NIM_ADD, &mut nid);

            // Global media keys & Ctrl+Alt fallbacks (never steal focus!)
            RegisterHotKey(hwnd, HK_MEDIA_PP, MOD_NOREPEAT, VK_MEDIA_PLAY_PAUSE);
            RegisterHotKey(hwnd, HK_MEDIA_NEXT, MOD_NOREPEAT, VK_MEDIA_NEXT_TRACK);
            RegisterHotKey(hwnd, HK_MEDIA_PREV, MOD_NOREPEAT, VK_MEDIA_PREV_TRACK);
            RegisterHotKey(hwnd, HK_MEDIA_STOP, MOD_NOREPEAT, VK_MEDIA_STOP);
            RegisterHotKey(hwnd, HK_CTRL_ALT_SPACE, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_SPACE);
            RegisterHotKey(hwnd, HK_CTRL_ALT_RIGHT, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_RIGHT);
            RegisterHotKey(hwnd, HK_CTRL_ALT_LEFT, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_LEFT);
            RegisterHotKey(hwnd, HK_CTRL_ALT_M, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_M);

            // 500ms wakeup timer when audio is playing so auto-advance works even when hidden in tray!
            SetTimer(hwnd, 1, 500, std::ptr::null_mut());

            let mut msg: Msg = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });

        Self {
            rx,
            hwnd: hwnd_slot,
            shared,
            last_tip: "LocalBooru".to_string(),
        }
    }

    pub fn sync_state(&mut self, playing: bool, mini_open: bool, tooltip: &str) {
        self.shared.audio_playing.store(playing, Ordering::Relaxed);
        self.shared.mini_open.store(mini_open, Ordering::Relaxed);
        if self.last_tip != tooltip {
            self.last_tip = tooltip.to_string();
            *lock_recover(&self.shared.tooltip) = self.last_tip.clone();
            let hwnd = *lock_recover(&self.hwnd);
            if hwnd != 0 {
                unsafe { PostMessageW(hwnd as *mut c_void, WM_UPDATE_TIP, 0, 0) };
            }
        }
    }

    pub fn shutdown(&mut self) {
        let hwnd = *lock_recover(&self.hwnd);
        if hwnd != 0 {
            unsafe { PostMessageW(hwnd as *mut c_void, WM_CLOSE, 0, 0) };
        }
    }
}

impl Drop for WinTrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Apply WS_EX_NOACTIVATE + WS_EX_TOOLWINDOW + HWND_TOPMOST to the Mini-Player viewport
/// so clicking play/next/seek NEVER steals focus from games, browsers, or editors!
pub fn apply_noactivate_topmost(window_title: &str) -> bool {
    let w = to_wide(window_title);
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), w.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let target = ex | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        if target != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, target);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        true
    }
}

pub fn hide_window_by_title(window_title: &str) {
    let w = to_wide(window_title);
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), w.as_ptr());
        if !hwnd.is_null() {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[repr(C)]
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

const SPI_GETWORKAREA: u32 = 0x0030;

#[link(name = "user32")]
extern "system" {
    fn SystemParametersInfoW(ui_action: u32, ui_param: u32, pv_param: *mut c_void, f_win_ini: u32) -> i32;
}

pub fn primary_work_area_px() -> (i32, i32, i32, i32) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rc as *mut RECT).cast(), 0);
    }
    (rc.left, rc.top, rc.right, rc.bottom)
}

pub fn move_resize_topmost_px(window_title: &str, x: i32, y: i32, w: i32, h: i32) -> bool {
    let wt = to_wide(window_title);
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), wt.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
        true
    }
}

pub fn restore_window_by_title(window_title: &str) {
    let w = to_wide(window_title);
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), w.as_ptr());
        if !hwnd.is_null() {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }
            SetForegroundWindow(hwnd);
        }
    }
}
