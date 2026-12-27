#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bridge;
mod cdp;
mod config;
mod win;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_channel::Sender;
use gpui::prelude::*;
use gpui::{
    div, point, px, rgb, rgba, size, svg, App, Bounds, Context, Div, MouseButton, Pixels, Render,
    Stateful, WeakEntity, Window, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions,
};
use gpui_platform::application;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use bridge::Cmd as BridgeCmd;
use cdp::{Cmd, Event, TabInfo};
use config::Settings;

const WIN_W: f32 = 340.0;
const BAR_H: f32 = 38.0;
const PANEL_TOP: f32 = 38.0;
const PANEL_H: f32 = 246.0;
const FULL_H: f32 = PANEL_TOP + PANEL_H; // 284

static SETTINGS_OPEN: AtomicBool = AtomicBool::new(false);
/// 主控制栏窗口的 WindowId：只有它被关闭时才退出应用，设置弹窗关闭不影响主程序
static MAIN_WINDOW_ID: AtomicU64 = AtomicU64::new(0);
/// 「完成」触发重启时，新实例带此参数启动，先等待旧进程释放端口
const RESTART_ARG: &str = "--restarted";

// 图标：16x16，播放/暂停做了光学居中微调
const ICON_REWIND: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path d="M8.5 8 14 4.2v7.6L8.5 8Zm-6.5 0 5.5-3.8v7.6L2 8Z"/></svg>"#;
const ICON_PLAY: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path d="M5 3.5v9l8.5-4.5L5 3.5Z"/></svg>"#;
const ICON_PAUSE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path d="M4.5 3.5h3v9h-3v-9Zm4 0h3v9h-3v-9Z"/></svg>"#;
const ICON_FORWARD: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path d="M7.5 8 2 4.2v7.6L7.5 8Zm6.5 0-5.5-3.8v7.6L14 8Z"/></svg>"#;

// 浅色毛玻璃配色（窗口本身 Blurred，这里只叠一层淡色提高文字可读性）
const C_INK: u32 = 0x1E2028FF;
const C_INK_DIM: u32 = 0x3F424DFF;
const C_ACCENT: u32 = 0x1B4FBFFF;
const C_PROGRESS: u32 = 0x2E6BE6FF;
const C_HOVER: u32 = 0x00000014;
const C_ACTIVE_BG: u32 = 0x2E6BE633;
const C_SELECTED_BG: u32 = 0x2E6BE633;
const C_DIVIDER: u32 = 0x00000033;

fn bg_color() -> u32 {
    let a = (config::get().bg_opacity.clamp(0.0, 0.9) * 255.0).round() as u32;
    0xFFFFFF00 | a
}

struct VideoBar {
    hwnd: isize,
    scale: f32,
    panel_open: bool,
    panel_fg: isize,
    visible: bool,
    tabs: Vec<TabInfo>,
    selected_id: Option<String>,
    playing: Option<bool>,
    /// 底部进度条：上次同步时的播放比例（0..1）、总时长（秒）与同步时刻
    progress_base: f32,
    progress_duration: f64,
    progress_at: Option<Instant>,
    tx: Sender<Cmd>,
    bridge_tx: Sender<BridgeCmd>,
    bridge_connected: bool,
}

impl VideoBar {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hwnd = window_hwnd(window);
        let scale = window.scale_factor();
        win::make_overlay(hwnd);
        win::update_geometry(hwnd, scale);

        let (ev_tx, ev_rx) = async_channel::unbounded::<Event>();
        let cmd_tx = cdp::spawn(ev_tx.clone());
        let bridge_tx = bridge::spawn(ev_tx.clone());
        win::spawn_tray(ev_tx);

        // CDP / 热键 / 鼠标钩子 / 托盘事件循环
        cx.spawn(async move |this, cx| {
            while let Ok(ev) = ev_rx.recv().await {
                let alive = this
                    .update(cx, |this, cx| this.handle_event(ev, cx))
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();

        // 定期重新置顶，防止被后创建的置顶窗口压住；同时检测前台窗口变化（失焦）收起面板
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let alive = this
                .update(cx, |this, cx| {
                    win::reassert_topmost(this.hwnd);
                    if this.panel_open {
                        let fg = win::foreground_window();
                        if this.panel_fg != 0 && fg != this.panel_fg {
                            this.close_panel(cx);
                        }
                    }
                })
                .is_ok();
            if !alive {
                break;
            }
        })
        .detach();

        // 每秒同步一次已选标签的播放状态：页面内直接播放 / 暂停 / 自动切集 / 画中画切换时，
        // 控制栏图标也能跟随真实状态，而不是只在点击控制栏按钮后才更新
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(1000))
                .await;
            let alive = this
                .update(cx, |this, _cx| {
                    if let Some(id) = this.selected_bridge_tab() {
                        let _ = this.bridge_tx.send_blocking(BridgeCmd::State(id));
                    }
                })
                .is_ok();
            if !alive {
                break;
            }
        })
        .detach();

        // 播放中每 250ms 重绘一次，底部进度条按本地时钟平滑前进（实际进度仍由每秒轮询校准）
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let alive = this
                .update(cx, |this, cx| {
                    if this.playing == Some(true) && this.progress_at.is_some() {
                        cx.notify();
                    }
                })
                .is_ok();
            if !alive {
                break;
            }
        })
        .detach();

        Self {
            hwnd,
            scale,
            panel_open: false,
            panel_fg: 0,
            visible: true,
            tabs: Vec::new(),
            selected_id: None,
            playing: None,
            progress_base: 0.0,
            progress_duration: 0.0,
            progress_at: None,
            tx: cmd_tx,
            bridge_tx,
            bridge_connected: false,
        }
    }

    fn handle_event(&mut self, ev: Event, cx: &mut Context<Self>) {
        match ev {
            Event::Tabs(tabs) => {
                self.tabs = tabs;
                if let Some(id) = &self.selected_id {
                    if !self.tabs.iter().any(|t| &t.id == id) {
                        self.selected_id = None;
                        self.clear_playback();
                    }
                }
                cx.notify();
            }
            Event::PlayState(p) => {
                self.playing = p;
                self.clear_progress();
                cx.notify();
            }
            Event::Error(_) => {
                self.selected_id = None;
                self.clear_playback();
                cx.notify();
            }
            Event::Hotkey(id) => match id {
                1 => {
                    if let Some(id) = self.selected_bridge_tab() {
                        let _ = self.bridge_tx.send_blocking(BridgeCmd::Toggle(id));
                    } else {
                        let _ = self.tx.send_blocking(Cmd::Toggle);
                    }
                }
                2 => {
                    if let Some(id) = self.selected_bridge_tab() {
                        let _ = self.bridge_tx.send_blocking(BridgeCmd::Seek(id, -config::seek_step()));
                    } else {
                        let _ = self.tx.send_blocking(Cmd::Seek(-config::seek_step()));
                    }
                }
                3 => {
                    if let Some(id) = self.selected_bridge_tab() {
                        let _ = self.bridge_tx.send_blocking(BridgeCmd::Seek(id, config::seek_step()));
                    } else {
                        let _ = self.tx.send_blocking(Cmd::Seek(config::seek_step()));
                    }
                }
                _ => {}
            },
            Event::MouseBtn(idx) => self.click_btn(idx, cx),
            Event::OpenSettings => self.open_settings(cx),
            Event::ClosePanel => self.close_panel(cx),
            Event::ToggleVisible => {
                self.visible = !self.visible;
                win::set_visible(self.hwnd, self.visible);
            }
            Event::Quit => cx.quit(),
            Event::BridgeConnected => {
                self.bridge_connected = true;
                if self.panel_open {
                    let _ = self.bridge_tx.send_blocking(BridgeCmd::TabsList);
                }
            }
            Event::BridgeDisconnected => {
                self.bridge_connected = false;
                if self.tabs.iter().any(|t| t.ws == "bridge") {
                    self.tabs.clear();
                    self.selected_id = None;
                    self.clear_playback();
                }
                cx.notify();
            }
            Event::BridgeTabs(tabs) => {
                self.tabs = tabs;
                if let Some(id) = &self.selected_id {
                    if !self.tabs.iter().any(|t| &t.id == id) {
                        self.selected_id = None;
                        self.clear_playback();
                    }
                }
                cx.notify();
            }
            Event::BridgePlayState(info) => {
                self.playing = info.playing;
                if info.duration.is_finite()
                    && info.duration > 0.0
                    && info.current.is_finite()
                {
                    self.progress_base =
                        (info.current / info.duration).clamp(0.0, 1.0) as f32;
                    self.progress_duration = info.duration;
                    self.progress_at = Some(Instant::now());
                } else {
                    self.clear_progress();
                }
                cx.notify();
            }
            Event::BridgeError(_) => cx.notify(),
        }
    }

    /// 清空播放状态与进度（取消选中 / 标签消失 / 断开连接时）
    fn clear_playback(&mut self) {
        self.playing = None;
        self.clear_progress();
    }

    fn clear_progress(&mut self) {
        self.progress_base = 0.0;
        self.progress_duration = 0.0;
        self.progress_at = None;
    }

    /// 当前播放进度（0..1）：播放中按本地时钟在两次轮询之间插值
    fn current_progress(&self) -> Option<f32> {
        let at = self.progress_at?;
        let mut p = self.progress_base;
        if self.playing == Some(true) && self.progress_duration > 0.0 {
            p += (at.elapsed().as_secs_f64() / self.progress_duration) as f32;
        }
        Some(p.clamp(0.0, 1.0))
    }

    /// 当前选中的标签是否来自插件通道
    fn selected_bridge_tab(&self) -> Option<i64> {
        if !self.bridge_connected {
            return None;
        }
        self.selected_id
            .as_ref()
            .and_then(|id| self.tabs.iter().find(|t| &t.id == id))
            .and_then(|t| {
                if t.ws == "bridge" {
                    t.id.parse::<i64>().ok()
                } else {
                    None
                }
            })
    }

    fn click_btn(&mut self, idx: usize, cx: &mut Context<Self>) {
        // 面板展开时点击控制条上的其他按钮，先收起面板
        if idx != 3 && self.panel_open {
            self.close_panel(cx);
        }
        match idx {
            0 => {
                if let Some(id) = self.selected_bridge_tab() {
                    let _ = self.bridge_tx.send_blocking(BridgeCmd::Seek(id, -config::seek_step()));
                } else {
                    let _ = self.tx.send_blocking(Cmd::Seek(-config::seek_step()));
                }
            }
            1 => {
                if let Some(id) = self.selected_bridge_tab() {
                    let _ = self.bridge_tx.send_blocking(BridgeCmd::Toggle(id));
                } else {
                    let _ = self.tx.send_blocking(Cmd::Toggle);
                }
            }
            2 => {
                if let Some(id) = self.selected_bridge_tab() {
                    let _ = self.bridge_tx.send_blocking(BridgeCmd::Seek(id, config::seek_step()));
                } else {
                    let _ = self.tx.send_blocking(Cmd::Seek(config::seek_step()));
                }
            }
            3 => {
                self.panel_open = !self.panel_open;
                win::set_panel_open(self.panel_open);
                if self.panel_open {
                    self.panel_fg = win::foreground_window();
                    if self.bridge_connected {
                        let _ = self.bridge_tx.send_blocking(BridgeCmd::TabsList);
                    } else {
                        let _ = self.tx.send_blocking(Cmd::RefreshTabs);
                    }
                } else {
                    self.panel_fg = 0;
                }
                let want_h = if self.panel_open { FULL_H } else { BAR_H };
                self.resize_later(want_h, cx);
                cx.notify();
            }
            _ => {}
        }
    }

    fn select_tab(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some((id, ws)) = self.tabs.get(idx).map(|t| (t.id.clone(), t.ws.clone())) else {
            return;
        };
        self.selected_id = Some(id.clone());
        self.clear_playback();
        self.panel_open = false;
        self.panel_fg = 0;
        win::set_panel_open(false);
        if ws == "bridge" {
            if let Ok(num) = id.parse::<i64>() {
                let _ = self.bridge_tx.send_blocking(BridgeCmd::State(num));
            }
        } else {
            let _ = self.tx.send_blocking(Cmd::Select(id));
        }
        self.resize_later(BAR_H, cx);
        cx.notify();
    }

    /// 收起标签面板（点击面板外 / 前台窗口变化时调用）
    fn close_panel(&mut self, cx: &mut Context<Self>) {
        if !self.panel_open {
            return;
        }
        self.panel_open = false;
        self.panel_fg = 0;
        win::set_panel_open(false);
        self.resize_later(BAR_H, cx);
        cx.notify();
    }

    fn on_settings_changed(&mut self, cx: &mut Context<Self>) {
        let s = config::get();
        win::move_to(self.hwnd, self.scale, WIN_W, s.top_offset);
        cx.notify();
    }

    /// 异步调整窗口大小：避免在 gpui 事件处理中同步 SetWindowPos，
    /// 否则 WM_SIZE 回调里 gpui 无法借到 App，viewport_size 不会更新
    fn resize_later(&self, height: f32, cx: &mut Context<Self>) {
        let hwnd = self.hwnd;
        let scale = self.scale;
        cx.spawn(async move |_this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1))
                .await;
            win::set_size(hwnd, scale, WIN_W, height);
        })
        .detach();
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        if SETTINGS_OPEN.swap(true, Ordering::SeqCst) {
            return;
        }
        let bar = cx.entity().downgrade();
        let bounds = Bounds::centered(None, size(px(360.0), px(350.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            focus: true,
            show: true,
            kind: WindowKind::Normal,
            is_movable: true,
            is_resizable: false,
            window_background: WindowBackgroundAppearance::Opaque,
            ..Default::default()
        };
        cx.spawn(async move |_this, cx| {
            let res = cx
                .update(|cx| {
                    cx.open_window(options, move |window, cx| {
                        cx.new(|cx| SettingsView::new(bar, window, cx))
                    })
                })
                .await;
            if res.is_err() {
                SETTINGS_OPEN.store(false, Ordering::SeqCst);
            }
        })
        .detach();
    }

    fn label(&self) -> String {
        match &self.selected_id {
            Some(id) => self
                .tabs
                .iter()
                .find(|t| &t.id == id)
                .map(|t| t.title.clone())
                .unwrap_or_else(|| "选择标签".to_string()),
            None => "选择标签".to_string(),
        }
    }

    fn button(&self, idx: usize, width: f32, cx: &mut Context<Self>) -> Stateful<Div> {
        let active = idx == 3 && self.panel_open;
        div()
            .id(("btn", idx))
            .w(px(width))
            .h(px(30.0))
            .rounded(px(10.0))
            .when(active, |el| el.bg(rgba(C_ACTIVE_BG)))
            .hover(|s| s.bg(rgba(C_HOVER)))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _ev, _window, cx| this.click_btn(idx, cx)))
    }

    fn icon_btn(
        &self,
        idx: usize,
        width: f32,
        icon: &'static [u8],
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        self.button(idx, width, cx)
            .child(svg().size(px(16.0)).data(icon).text_color(rgba(C_INK)))
    }

    fn tab_item(&self, idx: usize, t: &TabInfo, cx: &mut Context<Self>) -> Stateful<Div> {
        let selected = self.selected_id.as_deref() == Some(t.id.as_str());
        div()
            .id(("tab", idx))
            .h(px(32.0))
            .mx(px(8.0))
            .px(px(12.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .cursor_pointer()
            .when(selected, |el| {
                el.bg(rgba(C_SELECTED_BG)).text_color(rgba(C_ACCENT))
            })
            .when(!selected, |el| el.text_color(rgba(C_INK)))
            .hover(|s| s.bg(rgba(C_HOVER)))
            .text_size(px(13.0))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .on_click(cx.listener(move |this, _ev, _window, cx| this.select_tab(idx, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .when(t.ws == "bridge", |el| {
                        el.child(
                            div()
                                .w(px(6.0))
                                .h(px(6.0))
                                .rounded_full()
                                .bg(rgba(C_ACCENT)),
                        )
                    })
                    .child(t.title.clone()),
            )
    }

    fn render_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = div()
            .px(px(16.0))
            .pt(px(12.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .text_size(px(12.0))
            .text_color(rgb(0x4A4D58))
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(rgb(0x1E2028))
                    .child("未检测到标签页"),
            )
            .child("推荐：安装「视频控制栏桥接」插件后自动列出标签")
            .child("或以 --remote-debugging-port=9222 启动浏览器后使用 CDP 通道");

        div()
            .absolute()
            .left(px(0.0))
            .top(px(PANEL_TOP))
            .w(px(WIN_W))
            .h(px(PANEL_H))
            .bg(rgba(bg_color()))
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(16.0))
                    .pt(px(12.0))
                    .pb(px(8.0))
                    .text_size(px(13.0))
                    .text_color(rgba(C_INK_DIM))
                    .child("选择要控制的标签页"),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .when(self.tabs.is_empty(), |el| el.child(hint))
                    .children(
                        self.tabs
                            .iter()
                            .take(6)
                            .enumerate()
                            .map(|(i, t)| self.tab_item(i, t, cx)),
                    ),
            )
    }
}

impl Render for VideoBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        win::update_geometry(self.hwnd, window.scale_factor());
        let want_h = if self.panel_open { FULL_H } else { BAR_H };

        let label = self.label();
        let play_icon = if self.playing == Some(true) {
            ICON_PAUSE
        } else {
            ICON_PLAY
        };
        let label_color = if self.panel_open {
            rgba(C_ACCENT)
        } else {
            rgba(C_INK)
        };
        let bg = rgba(bg_color());
        let progress = self.current_progress();
        // 连接状态点：绿色 = 插件已连接；灰色 = 未连接（回退 CDP / 无通道）
        let status_color = if self.bridge_connected {
            rgb(0x2EA043)
        } else {
            rgb(0x9AA0A6)
        };

        div()
            .relative()
            .w(px(WIN_W))
            .h(px(want_h))
            .font_family("Microsoft YaHei")
            .child(
                // 整条毛玻璃胶囊：按钮之间不画分割线，只在「标签」左侧放一条竖线
                div()
                    .absolute()
                    .left(px(0.0))
                    .top(px(0.0))
                    .w(px(WIN_W))
                    .h(px(BAR_H))
                    .bg(bg)
                    .pl(px(10.0))
                    .pr(px(8.0))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .w(px(8.0))
                            .h(px(8.0))
                            .mr(px(8.0))
                            .rounded_full()
                            .bg(status_color)
                            .when(self.bridge_connected, |el| {
                                el.shadow(vec![gpui::BoxShadow {
                                    color: rgba(0x2EA04355).into(),
                                    offset: point(px(0.0), px(0.0)),
                                    blur_radius: px(6.0),
                                    spread_radius: px(0.0),
                                    inset: false,
                                }])
                            }),
                    )
                    .child(self.icon_btn(0, 36.0, ICON_REWIND, cx))
                    .child(self.icon_btn(1, 36.0, play_icon, cx))
                    .child(self.icon_btn(2, 36.0, ICON_FORWARD, cx))
                    .child(
                        div()
                            .w(px(1.0))
                            .h(px(16.0))
                            .ml(px(4.0))
                            .mr(px(4.0))
                            .bg(rgba(C_DIVIDER)),
                    )
                    .child(
                        self.button(3, 189.0, cx).child(
                            div()
                                .w_full()
                                .px(px(12.0))
                                .text_size(px(13.0))
                                .text_color(label_color)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(label),
                        ),
                    )
                    // 底部播放进度条：细长圆角轨道 + 高亮主题色进度
                    .when(progress.is_some(), |el| {
                        let p = progress.unwrap_or(0.0);
                        el.child(
                            div()
                                .absolute()
                                .left(px(10.0))
                                .right(px(10.0))
                                .bottom(px(3.0))
                                .h(px(3.0))
                                .rounded_full()
                                .bg(rgba(0x00000026))
                                .child(
                                    div()
                                        .h_full()
                                        .w(px((WIN_W - 20.0) * p))
                                        .rounded_full()
                                        .bg(rgba(C_PROGRESS)),
                                ),
                        )
                    }),
            )
            .when(self.panel_open, |el| el.child(self.render_panel(cx)))
    }
}

// ---------------------------- 设置窗口 ----------------------------

struct SettingsView {
    bar: WeakEntity<VideoBar>,
}

impl SettingsView {
    fn new(bar: WeakEntity<VideoBar>, window: &mut Window, _cx: &mut Context<Self>) -> Self {
        let hwnd = window_hwnd(window);
        win::make_topmost(hwnd);
        win::set_window_icon(hwnd);
        Self { bar }
    }

    fn step_btn(
        &self,
        id: (&'static str, usize),
        text: String,
        width: f32,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Settings) + 'static,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .w(px(width))
            .h(px(28.0))
            .rounded(px(8.0))
            .bg(rgba(0x00000012))
            .hover(|s| s.bg(rgba(0x00000024)))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .text_size(px(14.0))
            .text_color(rgb(0x1E2028))
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                let mut s = config::get();
                action(&mut s);
                config::apply(s);
                let _ = this.bar.update(cx, |bar, cx| bar.on_settings_changed(cx));
                cx.notify();
            }))
            .child(text)
    }

    fn stepper_row(
        &self,
        cx: &mut Context<Self>,
        title: &'static str,
        value: String,
        id: (&'static str, usize),
        dec: impl Fn(&mut Settings) + 'static,
        inc: impl Fn(&mut Settings) + 'static,
    ) -> Div {
        div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(48.0))
            .px(px(18.0))
            .border_b_1()
            .border_color(rgba(0x00000012))
            .child(
                div()
                    .text_size(px(14.0))
                    .text_color(rgb(0x23252B))
                    .child(title),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(self.step_btn(id, "-".into(), 30.0, cx, dec))
                    .child(
                        div()
                            .w(px(72.0))
                            .text_center()
                            .text_size(px(14.0))
                            .text_color(rgb(0x1B4FBF))
                            .child(value),
                    )
                    .child(self.step_btn((id.0, id.1 + 100), "+".into(), 30.0, cx, inc)),
            )
    }

    fn toggle_row(
        &self,
        cx: &mut Context<Self>,
        title: &'static str,
        on: bool,
        id: (&'static str, usize),
        action: impl Fn(&mut Settings) + 'static,
    ) -> Div {
        div()
            .flex()
            .items_center()
            .justify_between()
            .h(px(48.0))
            .px(px(18.0))
            .border_b_1()
            .border_color(rgba(0x00000012))
            .child(
                div()
                    .text_size(px(14.0))
                    .text_color(rgb(0x23252B))
                    .child(title),
            )
            .child(self.step_btn(
                id,
                if on { "开" } else { "关" }.into(),
                52.0,
                cx,
                action,
            ))
    }

    /// 关闭设置弹窗：只移除当前窗口，不影响主控制栏
    fn close(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        SETTINGS_OPEN.store(false, Ordering::SeqCst);
        window.remove_window();
    }

    /// 「完成」：启动新实例并退出当前进程，让所有设置完整生效
    fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe).arg(RESTART_ARG).spawn();
        }
        SETTINGS_OPEN.store(false, Ordering::SeqCst);
        window.remove_window();
        cx.quit();
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = config::get();

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0xF6F7FA))
            .font_family("Microsoft YaHei")
            .child(
                div()
                    .id("settings-header")
                    .on_mouse_down(MouseButton::Left, |_ev, window, _cx| {
                        window.start_window_move()
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(52.0))
                    .px(px(18.0))
                    .border_b_1()
                    .border_color(rgba(0x00000012))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .text_color(rgb(0x1E2028))
                            .child("视频控制栏设置"),
                    )
                    .child(
                        div()
                            .id("settings-close")
                            .w(px(30.0))
                            .h(px(30.0))
                            .rounded(px(8.0))
                            .hover(|s| s.bg(rgba(0x00000018)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_size(px(18.0))
                            .text_color(rgb(0x4A4D58))
                            .on_click(cx.listener(|this, _ev, window, cx| this.close(window, cx)))
                            .child("×"),
                    ),
            )
            .child(self.stepper_row(
                cx,
                "快退 / 快进秒数",
                format!("{} 秒", s.seek_step),
                ("seek", 0),
                |s| s.seek_step = (s.seek_step - 1.0).max(1.0),
                |s| s.seek_step = (s.seek_step + 1.0).min(120.0),
            ))
            .child(self.toggle_row(
                cx,
                "全局热键（Alt+← / →，空格为 Ctrl+Alt+空格）",
                s.hotkeys_enabled,
                ("hk", 0),
                |s| s.hotkeys_enabled = !s.hotkeys_enabled,
            ))
            .child(self.toggle_row(
                cx,
                "游戏内鼠标点击控制栏按钮",
                s.click_hook_enabled,
                ("hook", 0),
                |s| s.click_hook_enabled = !s.click_hook_enabled,
            ))
            .child(self.stepper_row(
                cx,
                "毛玻璃浓度（模糊度）",
                format!("{}%", (s.bg_opacity * 100.0).round() as i32),
                ("bg", 0),
                |s| s.bg_opacity = (s.bg_opacity - 0.05).max(0.0),
                |s| s.bg_opacity = (s.bg_opacity + 0.05).min(0.9),
            ))
            .child(self.stepper_row(
                cx,
                "控制栏距屏幕顶部",
                format!("{} px", s.top_offset),
                ("top", 0),
                |s| s.top_offset = (s.top_offset - 4).max(0),
                |s| s.top_offset = (s.top_offset + 4).min(400),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(10.0))
                    .pt(px(18.0))
                    .child(self.step_btn(
                        ("reset", 0),
                        "恢复默认".into(),
                        96.0,
                        cx,
                        |s| *s = Settings::default(),
                    ))
                    .child(
                        div()
                            .id("settings-done")
                            .w(px(96.0))
                            .h(px(28.0))
                            .rounded(px(8.0))
                            .bg(rgba(0x00000012))
                            .hover(|s| s.bg(rgba(0x00000024)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_size(px(14.0))
                            .text_color(rgb(0x1E2028))
                            .on_click(cx.listener(|this, _ev, window, cx| this.restart(window, cx)))
                            .child("完成"),
                    ),
            )
    }
}

fn window_hwnd(window: &Window) -> isize {
    match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get() as isize,
        _ => 0,
    }
}

fn top_center_bounds(cx: &App, top_offset: i32) -> Bounds<Pixels> {
    let w = px(WIN_W);
    let h = px(BAR_H);
    if let Some(display) = cx.primary_display() {
        let vb = display.visible_bounds();
        let x = vb.origin.x + px((vb.size.width.as_f32() - WIN_W) / 2.0);
        let y = vb.origin.y + px(top_offset as f32);
        return Bounds {
            origin: point(x, y),
            size: size(w, h),
        };
    }
    Bounds {
        origin: point(px(0.0), px(top_offset as f32)),
        size: size(w, h),
    }
}

fn main() {
    // 由「完成」按钮重启时，新实例先等待旧进程退出并释放 17890 端口
    if std::env::args().any(|a| a == RESTART_ARG) {
        std::thread::sleep(Duration::from_millis(800));
    }
    let cfg = config::load();
    application().run(move |cx: &mut App| {
        let bounds = top_center_bounds(cx, cfg.top_offset);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            focus: false,
            show: true,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            window_background: WindowBackgroundAppearance::Blurred,
            ..Default::default()
        };
        cx.on_window_closed(|cx, window_id| {
            if window_id.as_u64() == MAIN_WINDOW_ID.load(Ordering::SeqCst) {
                cx.quit();
            } else {
                // 设置弹窗等辅助窗口关闭：仅重置打开标记，不退出应用
                SETTINGS_OPEN.store(false, Ordering::SeqCst);
            }
        })
        .detach();
        cx.open_window(options, |window, cx| {
            let any = gpui::Window::window_handle(window);
            MAIN_WINDOW_ID.store(any.window_id().as_u64(), Ordering::SeqCst);
            cx.new(|cx| VideoBar::new(window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(false);
    });
}
