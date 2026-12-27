//! Chrome DevTools Protocol 客户端线程。
//! 负责：枚举浏览器标签页（http://127.0.0.1:9222/json/list），
//! 通过 WebSocket 连接某个标签页并执行 JS 控制页面里的 <video>。
//! 结果通过 async_channel 发给 GPUI 主线程。

use std::net::TcpStream;
use std::thread;
use std::time::Duration;

use async_channel::{Receiver, Sender};

use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message, WebSocket};

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

const DEVTOOLS_PORT: u16 = 9222;

#[derive(Clone, Debug)]
pub struct TabInfo {
    pub id: String,
    pub title: String,
    pub url: String,
    pub ws: String,
}

pub enum Cmd {
    RefreshTabs,
    Select(String),
    Toggle,
    Seek(f64),
}

/// 插件通道返回的播放状态与进度（秒）
#[derive(Clone, Copy, Debug)]
pub struct PlayInfo {
    pub playing: Option<bool>,
    pub current: f64,
    pub duration: f64,
}

pub enum Event {
    Tabs(Vec<TabInfo>),
    PlayState(Option<bool>),
    Error(String),
    Hotkey(i32),
    MouseBtn(usize),
    OpenSettings,
    ToggleVisible,
    Quit,
    ClosePanel,
    /// 通用消息封装插件（ws://127.0.0.1:17890）相关事件
    BridgeConnected,
    BridgeDisconnected,
    BridgeTabs(Vec<TabInfo>),
    BridgePlayState(PlayInfo),
    BridgeError(String),
}

pub fn spawn(ev_tx: Sender<Event>) -> Sender<Cmd> {
    let (cmd_tx, cmd_rx) = async_channel::unbounded::<Cmd>();
    thread::spawn(move || run(cmd_rx, ev_tx));
    cmd_tx
}

fn notify(ev_tx: &Sender<Event>, ev: Event) {
    let _ = ev_tx.send_blocking(ev);
}

fn run(rx: Receiver<Cmd>, tx: Sender<Event>) {
    let mut ws: Option<Ws> = None;
    let mut current: Option<TabInfo> = None;
    let mut msg_id: u64 = 0;

    while let Ok(cmd) = rx.recv_blocking() {
        match cmd {
            Cmd::RefreshTabs => match fetch_tabs() {
                Ok(tabs) if !tabs.is_empty() => notify(&tx, Event::Tabs(tabs)),
                _ => notify(&tx, Event::Tabs(Vec::new())),
            },
            Cmd::Select(id) => {
                let tabs = fetch_tabs().unwrap_or_default();
                let Some(tab) = tabs.into_iter().find(|t| t.id == id) else {
                    notify(&tx, Event::Error("标签页已不存在".into()));
                    continue;
                };
                match connect_tab(&tab.ws) {
                    Ok(mut s) => {
                        let st = eval(&mut s, &mut msg_id, &state_js())
                            .ok()
                            .and_then(|r| parse_state(&r));
                        ws = Some(s);
                        current = Some(tab);
                        notify(&tx, Event::PlayState(st));
                    }
                    Err(e) => notify(&tx, Event::Error(e)),
                }
            }
            Cmd::Toggle => match ensure(&mut ws, &current) {
                Some(s) => match eval(s, &mut msg_id, &toggle_js()) {
                    Ok(r) => notify(&tx, Event::PlayState(parse_state(&r))),
                    Err(e) => notify(&tx, Event::Error(e)),
                },
                None => notify(&tx, Event::Error("未选择标签页".into())),
            },
            Cmd::Seek(d) => match ensure(&mut ws, &current) {
                Some(s) => {
                    let js = seek_js(d);
                    match eval(s, &mut msg_id, &js) {
                        Ok(r) => notify(&tx, Event::PlayState(parse_state(&r))),
                        Err(e) => notify(&tx, Event::Error(e)),
                    }
                }
                None => notify(&tx, Event::Error("未选择标签页".into())),
            },
        }
    }
}

/// 保证有一个可用的 WebSocket 连接；断开时尝试重连当前标签页。
fn ensure<'a>(ws: &'a mut Option<Ws>, current: &Option<TabInfo>) -> Option<&'a mut Ws> {
    if ws.is_none() {
        if let Some(t) = current {
            if let Ok(s) = connect_tab(&t.ws) {
                *ws = Some(s);
            }
        }
    }
    ws.as_mut()
}

pub fn connect_tab(url: &str) -> Result<Ws, String> {
    let (s, _resp) = connect(url).map_err(|e| format!("连接标签页失败: {e}"))?;
    Ok(s)
}

pub fn fetch_tabs() -> Result<Vec<TabInfo>, String> {
    let url = format!("http://127.0.0.1:{DEVTOOLS_PORT}/json/list");
    let resp = ureq::get(&url)
        .timeout(Duration::from_millis(800))
        .call()
        .map_err(|e| e.to_string())?;
    let body = resp.into_string().map_err(|e| e.to_string())?;
    let arr: Vec<Value> = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let mut tabs = Vec::new();
    for t in arr {
        if t.get("type").and_then(|x| x.as_str()) != Some("page") {
            continue;
        }
        let id = t.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let title = t
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or("(无标题)")
            .to_string();
        let url = t.get("url").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let ws = t
            .get("webSocketDebuggerUrl")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if !id.is_empty() && !ws.is_empty() {
            tabs.push(TabInfo { id, title, url, ws });
        }
    }
    Ok(tabs)
}

pub fn eval(ws: &mut Ws, id: &mut u64, expr: &str) -> Result<String, String> {
    *id += 1;
    let req = json!({
        "id": *id,
        "method": "Runtime.evaluate",
        "params": { "expression": expr, "returnByValue": true }
    });
    ws.send(Message::Text(req.to_string().into()))
        .map_err(|e| format!("发送失败: {e}"))?;
    loop {
        let m = ws.read().map_err(|e| format!("读取失败: {e}"))?;
        if let Message::Text(t) = m {
            let v: Value = match serde_json::from_str(t.as_str()) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("id").and_then(|x| x.as_u64()) != Some(*id) {
                continue; // 跳过事件/其他响应
            }
            if let Some(err) = v.get("error") {
                return Err(err.to_string());
            }
            if v.pointer("/result/exceptionDetails").is_some() {
                return Err("页面脚本异常".into());
            }
            return Ok(v
                .pointer("/result/result/value")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string());
        }
    }
}

pub fn parse_state(s: &str) -> Option<bool> {
    match s {
        "playing" => Some(true),
        "paused" => Some(false),
        _ => None,
    }
}

/// 查找真正承载播放的 video：画中画 > 全屏 > 可见面积最大 > 固有尺寸最大
const FIND_VIDEO_JS: &str = r#"
function coll(root,out){out=out||[];try{var f=root.querySelectorAll('video');for(var i=0;i<f.length;i++)out.push(f[i]);var e=root.querySelectorAll('*');for(var j=0;j<e.length;j++)if(e[j].shadowRoot)coll(e[j].shadowRoot,out);}catch(x){}return out;}
function findPip(root){try{var p=root.pictureInPictureElement||root.webkitPictureInPictureElement||root.mozPictureInPictureElement;if(p&&p.tagName&&p.tagName.toLowerCase()==='video')return p;var e=root.querySelectorAll('*');for(var i=0;i<e.length;i++)if(e[i].shadowRoot){var r=findPip(e[i].shadowRoot);if(r)return r;}}catch(x){}return null;}
var v=findPip(document);
if(!v){var fs=document.fullscreenElement||document.webkitFullscreenElement;if(fs&&fs.tagName&&fs.tagName.toLowerCase()==='video')v=fs;}
// Document Picture-in-Picture（B站等）：video 被移动到独立 Window
try{if(window.documentPictureInPicture&&window.documentPictureInPicture.window){var pw=window.documentPictureInPicture.window;var pv=findPip(pw.document);if(!pv){var pa=coll(pw.document);if(pa.length){pa.sort(function(x,y){if(x.paused!==y.paused)return x.paused?1:-1;return (y.clientWidth*y.clientHeight||y.videoWidth*y.videoHeight/1000)-(x.clientWidth*x.clientHeight||x.videoWidth*x.videoHeight/1000);});pv=pa[0];}}if(pv)v=pv;}}catch(e){}
if(!v){var a=coll(document);
a.sort(function(x,y){if(x.paused!==y.paused)return x.paused?1:-1;var ax=x.clientWidth*x.clientHeight||x.videoWidth*x.videoHeight/1000;var ay=y.clientWidth*y.clientHeight||y.videoWidth*y.videoHeight/1000;return ay-ax;});
v=a[0];}
if(!v)return 'NOVideo';
"#;

pub fn toggle_js() -> String {
    format!("(function(){{{js}if(v.paused){{v.play();return 'playing';}}v.pause();return 'paused';}})()", js = FIND_VIDEO_JS)
}

pub fn state_js() -> String {
    format!("(function(){{{js}return v.paused?'paused':'playing';}})()", js = FIND_VIDEO_JS)
}

pub fn seek_js(d: f64) -> String {
    format!(
        "(function(){{{js}var t=v.currentTime+({d});if(t<0)t=0;if(v.duration&&isFinite(v.duration)&&t>v.duration)t=v.duration;v.currentTime=t;return v.paused?'paused':'playing';}})()",
        js = FIND_VIDEO_JS,
        d = d
    )
}
