//! 设置：持久化到 %APPDATA%\video-bar\config.json，并同步给钩子线程用的原子变量。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

fn d_seek() -> f64 {
    5.0
}
fn d_bg() -> f32 {
    0.45
}
fn d_true() -> bool {
    true
}
fn d_top() -> i32 {
    8
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    /// 快退 / 快进秒数
    #[serde(default = "d_seek")]
    pub seek_step: f64,
    /// 毛玻璃背景浓度（0.0 - 0.9）
    #[serde(default = "d_bg")]
    pub bg_opacity: f32,
    /// 全局热键（Ctrl+Alt+Space / ← / →）
    #[serde(default = "d_true")]
    pub hotkeys_enabled: bool,
    /// 游戏内鼠标点击控制栏按钮（低级鼠标钩子）
    #[serde(default = "d_true")]
    pub click_hook_enabled: bool,
    /// 控制栏距屏幕顶部距离（逻辑像素）
    #[serde(default = "d_top")]
    pub top_offset: i32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            seek_step: 5.0,
            bg_opacity: 0.45,
            hotkeys_enabled: true,
            click_hook_enabled: true,
            top_offset: 8,
        }
    }
}

pub static HOTKEYS_ON: AtomicBool = AtomicBool::new(true);
pub static CLICK_HOOK_ON: AtomicBool = AtomicBool::new(true);
/// f64 bits
pub static SEEK_STEP: AtomicU64 = AtomicU64::new(0x4014000000000000); // 5.0

static SETTINGS: OnceLock<Mutex<Settings>> = OnceLock::new();

fn path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        PathBuf::from(appdata).join("video-bar").join("config.json")
    } else {
        PathBuf::from("video-bar-config.json")
    }
}

fn apply_atomics(s: &Settings) {
    HOTKEYS_ON.store(s.hotkeys_enabled, Ordering::Relaxed);
    CLICK_HOOK_ON.store(s.click_hook_enabled, Ordering::Relaxed);
    SEEK_STEP.store(
        s.seek_step.clamp(1.0, 120.0).to_bits(),
        Ordering::Relaxed,
    );
}

fn normalize(mut s: Settings) -> Settings {
    s.seek_step = s.seek_step.clamp(1.0, 120.0);
    s.bg_opacity = s.bg_opacity.clamp(0.0, 0.9);
    s.top_offset = s.top_offset.clamp(0, 400);
    s
}

pub fn load() -> Settings {
    let s = std::fs::read_to_string(path())
        .ok()
        .and_then(|t| serde_json::from_str::<Settings>(&t).ok())
        .map(normalize)
        .unwrap_or_default();
    apply_atomics(&s);
    let _ = SETTINGS.set(Mutex::new(s.clone()));
    s
}

pub fn get() -> Settings {
    SETTINGS
        .get()
        .map(|m| m.lock().unwrap().clone())
        .unwrap_or_default()
}

pub fn apply(s: Settings) {
    let s = normalize(s);
    apply_atomics(&s);
    if let Some(m) = SETTINGS.get() {
        *m.lock().unwrap() = s.clone();
    }
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(t) = serde_json::to_string_pretty(&s) {
        let _ = std::fs::write(&p, t);
    }
}

pub fn seek_step() -> f64 {
    f64::from_bits(SEEK_STEP.load(Ordering::Relaxed))
}
