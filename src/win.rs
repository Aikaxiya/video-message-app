//! Win32 补丁层：GPUI 负责渲染与交互，这里补齐悬浮控制栏需要的系统能力：
//! - WS_EX_NOACTIVATE：点击按钮不抢游戏焦点
//! - WS_EX_TOPMOST + 定期 SetWindowPos：始终置顶
//! - 去掉标题栏边框 + DWM 圆角：窗口矩形 == 内容，配合 Blurred 做圆角毛玻璃卡片
//! - 托盘图标 + 右键菜单（设置 / 显示隐藏 / 退出）
//! - 全局热键 + 低级鼠标钩子：游戏抢走鼠标时也能点按钮（钩子吞掉点击，不透传给游戏）

use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::cdp::Event;
use crate::config;

/// (x, y, w, h, 圆角半径) 逻辑像素，需与 main.rs 的 GPUI 布局保持一致
pub const BTN_RECTS: [(f32, f32, f32, f32, f32); 4] = [
    (26.0, 4.0, 36.0, 30.0, 10.0),
    (62.0, 4.0, 36.0, 30.0, 10.0),
    (98.0, 4.0, 36.0, 30.0, 10.0),
    (143.0, 4.0, 189.0, 30.0, 10.0),
];

const TRAY_MSG: u32 = 0x800A;
const CMD_SETTINGS: u32 = 1001;
const CMD_TOGGLE: u32 = 1002;
const CMD_QUIT: u32 = 1003;

// 供鼠标钩子线程读取的窗口几何信息
static ORIGIN_X: AtomicI32 = AtomicI32::new(0);
static ORIGIN_Y: AtomicI32 = AtomicI32::new(0);
static SCALE_BITS: AtomicU32 = AtomicU32::new(0x3F800000); // 1.0f32
static SWALLOW_UP: AtomicBool = AtomicBool::new(false);
static BAR_VISIBLE: AtomicBool = AtomicBool::new(true);
static PANEL_OPEN: AtomicBool = AtomicBool::new(false);

const WIN_W: f32 = 340.0;
const FULL_H: f32 = 284.0;
static APP_ICON: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
const ICON_BYTES: &[u8] = include_bytes!("../assets/icon.ico");
static EVENT_TX: OnceLock<async_channel::Sender<Event>> = OnceLock::new();

/// 从内嵌 ICO 创建 HICON（写到临时文件后用 LoadImageW 加载，支持多尺寸 PNG 图标）
pub fn load_app_icon() -> isize {
    let cached = APP_ICON.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    unsafe {
        let path = std::env::temp_dir().join("video-bar-icon.ico");
        if std::fs::write(&path, ICON_BYTES).is_err() {
            return 0;
        }
        let wpath = wide(&path.to_string_lossy());
        let h = LoadImageW(null_mut(), wpath.as_ptr(), IMAGE_ICON, 0, 0, LR_LOADFROMFILE);
        let v = h as isize;
        if v != 0 {
            APP_ICON.store(v, Ordering::Relaxed);
        }
        v
    }
}

/// 给设置窗口设置任务栏 / 标题栏图标
pub fn set_window_icon(hwnd: isize) {
    let icon = load_app_icon();
    if hwnd == 0 || icon == 0 {
        return;
    }
    unsafe {
        SendMessageW(hwnd as HWND, WM_SETICON, ICON_BIG as WPARAM, icon as LPARAM);
        SendMessageW(hwnd as HWND, WM_SETICON, ICON_SMALL as WPARAM, icon as LPARAM);
    }
}

/// 加 NOACTIVATE / TOOLWINDOW / TOPMOST 扩展样式，去掉标题栏边框，并让 Win11 给窗口加圆角
pub fn make_overlay(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let h = hwnd as HWND;
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let ex = (ex | WS_EX_NOACTIVATE as isize | WS_EX_TOPMOST as isize | WS_EX_TOOLWINDOW as isize)
            & !(WS_EX_APPWINDOW as isize);
        SetWindowLongPtrW(h, GWL_EXSTYLE, ex);

        // 去掉 GPUI 默认带的标题栏边框：让窗口矩形 == 客户区，
        // 毛玻璃 / DWM 圆角直接贴合内容，避免内容与毛玻璃边缘错位产生分裂感
        let mut origin = POINT { x: 0, y: 0 };
        ClientToScreen(h, &mut origin);
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(h, &mut rc);
        let style = GetWindowLongPtrW(h, GWL_STYLE);
        let style = style & !(WS_CAPTION as isize | WS_THICKFRAME as isize);
        SetWindowLongPtrW(h, GWL_STYLE, style);
        SetWindowPos(
            h,
            null_mut(),
            origin.x,
            origin.y,
            rc.right,
            rc.bottom,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );

        // Win11：DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND
        let pref: u32 = 2;
        let _ = DwmSetWindowAttribute(
            h,
            33,
            &pref as *const u32 as *const core::ffi::c_void,
            4,
        );
        reassert_topmost(hwnd);
    }
}

/// 让普通窗口（设置窗口）也置顶，避免被全屏游戏盖住
pub fn make_topmost(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd as HWND,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

pub fn reassert_topmost(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd as HWND,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW,
        );
    }
}

/// 改变窗口大小（左上角不动）。窗口已去掉标题栏边框，窗口矩形即客户区。
pub fn set_size(hwnd: isize, scale: f32, w: f32, h: f32) {
    if hwnd == 0 {
        return;
    }
    let wp = ((w * scale).round() as i32).max(1);
    let hp = ((h * scale).round() as i32).max(1);
    unsafe {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd as HWND, &mut rc);
        if rc.right != wp || rc.bottom != hp {
            SetWindowPos(
                hwnd as HWND,
                null_mut(),
                0,
                0,
                wp,
                hp,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

/// 把控制栏移动到屏幕顶部居中、距顶部 top_offset 的位置
pub fn move_to(hwnd: isize, scale: f32, win_w: f32, top_offset: i32) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let w = ((win_w * scale).round() as i32).max(1);
        let x = (screen_w - w) / 2;
        let y = ((top_offset as f32) * scale).round() as i32;
        SetWindowPos(
            hwnd as HWND,
            null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        update_geometry(hwnd, scale);
    }
}

pub fn set_visible(hwnd: isize, visible: bool) {
    if hwnd == 0 {
        return;
    }
    BAR_VISIBLE.store(visible, Ordering::Relaxed);
    unsafe {
        ShowWindow(
            hwnd as HWND,
            if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
        );
        if visible {
            reassert_topmost(hwnd);
        }
    }
}

/// 面板是否展开（供鼠标钩子判断“点击面板外收起”）
pub fn set_panel_open(open: bool) {
    PANEL_OPEN.store(open, Ordering::Relaxed);
}

pub fn foreground_window() -> isize {
    unsafe { GetForegroundWindow() as isize }
}

/// 记录客户区屏幕原点和缩放，供鼠标钩子把屏幕坐标换算成布局坐标
pub fn update_geometry(hwnd: isize, scale: f32) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let mut origin = POINT { x: 0, y: 0 };
        ClientToScreen(hwnd as HWND, &mut origin);
        ORIGIN_X.store(origin.x, Ordering::Relaxed);
        ORIGIN_Y.store(origin.y, Ordering::Relaxed);
        SCALE_BITS.store(scale.to_bits(), Ordering::Relaxed);
    }
}

fn hit_button(lx: f32, ly: f32) -> Option<usize> {
    for (i, (x, y, w, h, _)) in BTN_RECTS.iter().enumerate() {
        if lx >= *x && lx < x + w && ly >= *y && ly < y + h {
            return Some(i);
        }
    }
    None
}

/// 低级鼠标钩子：按钮上的点击直接吞掉（游戏收不到），并通知 UI 执行对应动作。
/// 这样即使前台游戏抢走了鼠标点击，按钮依然可用且不影响游戏。
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0
        && config::CLICK_HOOK_ON.load(Ordering::Relaxed)
        && BAR_VISIBLE.load(Ordering::Relaxed)
    {
        let msg = wparam as u32;
        if msg == WM_LBUTTONDOWN || msg == WM_LBUTTONUP {
            let info = &*(lparam as *const MSLLHOOKSTRUCT);
            let scale = f32::from_bits(SCALE_BITS.load(Ordering::Relaxed));
            if scale > 0.0 {
                let lx = (info.pt.x - ORIGIN_X.load(Ordering::Relaxed)) as f32 / scale;
                let ly = (info.pt.y - ORIGIN_Y.load(Ordering::Relaxed)) as f32 / scale;
                if msg == WM_LBUTTONDOWN {
                    if let Some(idx) = hit_button(lx, ly) {
                        SWALLOW_UP.store(true, Ordering::Relaxed);
                        send_event(Event::MouseBtn(idx));
                        return 1;
                    }
                    // 面板展开时点击窗口外（控制条 + 面板之外）：通知 UI 收起面板，点击照常透传给下层
                    if PANEL_OPEN.load(Ordering::Relaxed) {
                        let inside = lx >= 0.0 && lx < WIN_W && ly >= 0.0 && ly < FULL_H;
                        if !inside {
                            send_event(Event::ClosePanel);
                        }
                    }
                } else if SWALLOW_UP.swap(false, Ordering::Relaxed) {
                    return 1;
                }
            }
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

fn send_event(ev: Event) {
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.send_blocking(ev);
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let s1 = wide("设置...");
    let s2 = wide("显示 / 隐藏控制栏");
    let s3 = wide("退出");
    AppendMenuW(menu, MF_STRING, CMD_SETTINGS as usize, s1.as_ptr());
    AppendMenuW(menu, MF_STRING, CMD_TOGGLE as usize, s2.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, CMD_QUIT as usize, s3.as_ptr());

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    DestroyMenu(menu);
    PostMessageW(hwnd, WM_NULL, 0, 0);

    match cmd as u32 {
        CMD_SETTINGS => send_event(Event::OpenSettings),
        CMD_TOGGLE => send_event(Event::ToggleVisible),
        CMD_QUIT => send_event(Event::Quit),
        _ => {}
    }
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        TRAY_MSG => {
            match lp as u32 {
                WM_RBUTTONUP | WM_CONTEXTMENU => show_tray_menu(hwnd),
                WM_LBUTTONDBLCLK => send_event(Event::ToggleVisible),
                _ => {}
            }
            0
        }
        WM_HOTKEY => {
            if config::HOTKEYS_ON.load(Ordering::Relaxed) {
                send_event(Event::Hotkey(wp as i32));
            }
            0
        }
        WM_COMMAND => {
            match wp as u32 {
                CMD_SETTINGS => send_event(Event::OpenSettings),
                CMD_TOGGLE => send_event(Event::ToggleVisible),
                CMD_QUIT => send_event(Event::Quit),
                        _ => {}
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 独立线程：托盘图标 + 右键菜单 + 全局热键（1=播放/暂停，2=快退，3=快进）+ 低级鼠标钩子
pub fn spawn_tray(tx: async_channel::Sender<Event>) {
    let _ = EVENT_TX.set(tx.clone());
    std::thread::spawn(move || unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class_name = wide("VideoBarTray");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_proc),
            hInstance: hinst,
            lpszClassName: class_name.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        let title = wide("VideoBarTray");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinst,
            null_mut(),
        );
        if hwnd.is_null() {
            return;
        }

        // 方向键：Alt+← / Alt+→；播放暂停仍为 Ctrl+Alt+Space
        let mods_arrow = MOD_ALT | MOD_NOREPEAT;
        RegisterHotKey(hwnd, 2, mods_arrow, VK_LEFT as u32);
        RegisterHotKey(hwnd, 3, mods_arrow, VK_RIGHT as u32);
        let mods_toggle = MOD_CONTROL | MOD_ALT | MOD_NOREPEAT;
        RegisterHotKey(hwnd, 1, mods_toggle, VK_SPACE as u32);

        // 安装全局低级鼠标钩子（失败则退化为 GPUI 窗口自身接收点击）
        SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hinst, 0);

        // 托盘图标
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = TRAY_MSG;
        let icon = load_app_icon();
        nid.hIcon = if icon != 0 {
            icon as _
        } else {
            LoadIconW(null_mut(), IDI_APPLICATION)
        };
        let tip: Vec<u16> = "视频控制栏".encode_utf16().collect();
        for (i, c) in tip.iter().take(127).enumerate() {
            nid.szTip[i] = *c;
        }
        Shell_NotifyIconW(NIM_ADD, &nid);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
