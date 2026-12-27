//! 通用消息封装插件的本地监听端。
//! 监听 ws://127.0.0.1:17890，接收插件的 hello / tabs / result，
//! 并以统一 JSON 协议 { v:1, type:"cmd", reqId, method, params } 向插件发送命令。

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use serde_json::{json, Value};
use tungstenite::{accept, Message, WebSocket};

use crate::cdp::{Event, PlayInfo, TabInfo};

const PORT: u16 = 17890;
const PROTOCOL_VERSION: u32 = 1;
static REQ_ID: AtomicU64 = AtomicU64::new(1);

/// 插件在建立 WebSocket 之前会先用 fetch 探测端口：
/// 普通 HTTP 请求返回 200，WebSocket 升级请求才进入握手。
/// 这样本地程序未启动时，插件侧只有静默的 fetch 失败，不会在
/// chrome://extensions 里产生「WebSocket 连接被拒」的运行时错误。
const HTTP_PROBE_RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
Content-Length: 2\r\n\
Access-Control-Allow-Origin: *\r\n\
Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n\
Access-Control-Allow-Headers: *\r\n\
Access-Control-Allow-Private-Network: true\r\n\
Connection: close\r\n\
\r\n\
ok";

enum RequestKind {
    Http,
    WebSocket,
    Unknown,
}

fn classify_request(bytes: &[u8]) -> RequestKind {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.contains("upgrade: websocket") || text.contains("upgrade:websocket") {
        return RequestKind::WebSocket;
    }
    if text.starts_with("get ") || text.starts_with("head ") || text.starts_with("options ") {
        return RequestKind::Http;
    }
    RequestKind::Unknown
}

/// 用 peek 读取（不消费）请求头，判断是普通 HTTP 探测还是 WebSocket 升级。
/// 不消费数据，才能把完整的请求头留给 tungstenite 完成握手。
fn peek_request_kind(stream: &TcpStream) -> RequestKind {
    let mut buf = [0u8; 2048];
    let mut filled = 0usize;
    let deadline = Instant::now() + Duration::from_millis(400);
    loop {
        match stream.peek(&mut buf[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return RequestKind::Unknown;
                }
                return classify_request(&buf[..filled]);
            }
            Ok(n) => {
                filled += n;
                if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") || filled >= buf.len() {
                    return classify_request(&buf[..filled]);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {}
            Err(_) => return RequestKind::Unknown,
        }
        if Instant::now() >= deadline {
            if filled == 0 {
                return RequestKind::Unknown;
            }
            return classify_request(&buf[..filled]);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub enum Cmd {
    Ping,
    TabsList,
    Toggle(i64),
    Play(i64),
    Pause(i64),
    Seek(i64, f64),
    State(i64),
}

pub fn spawn(ev_tx: Sender<Event>) -> Sender<Cmd> {
    let (cmd_tx, cmd_rx) = async_channel::unbounded::<Cmd>();
    thread::spawn(move || run(ev_tx, cmd_rx));
    cmd_tx
}

fn run(ev_tx: Sender<Event>, cmd_rx: Receiver<Cmd>) {
    // 重启场景下旧进程可能尚未释放端口：短暂重试绑定，避免新实例的桥接通道失效
    let listener = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match TcpListener::bind(("127.0.0.1", PORT)) {
                Ok(l) => break l,
                Err(e) if Instant::now() < deadline => {
                    eprintln!("[bridge] 端口 {PORT} 暂不可用（{e}），重试绑定");
                    thread::sleep(Duration::from_millis(120));
                }
                Err(e) => {
                    eprintln!("[bridge] 无法监听 {PORT}: {e}");
                    return;
                }
            }
        }
    };
    let _ = listener.set_nonblocking(true);
    eprintln!("[bridge] listening on ws://127.0.0.1:{PORT}");

    loop {
        match listener.accept() {
            Ok((mut stream, _addr)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));

                match peek_request_kind(&stream) {
                    RequestKind::Http => {
                        // 先读完请求头再回应，避免带未读数据关闭连接被系统重置（RST）
                        let mut tmp = [0u8; 2048];
                        let deadline = Instant::now() + Duration::from_millis(120);
                        while Instant::now() < deadline {
                            match stream.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(n) => {
                                    if tmp[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(e)
                                    if e.kind() == ErrorKind::WouldBlock
                                        || e.kind() == ErrorKind::TimedOut => {}
                                Err(_) => break,
                            }
                        }
                        let _ = stream.write_all(HTTP_PROBE_RESPONSE);
                        let _ = stream.flush();
                        let _ = stream.shutdown(Shutdown::Write);
                        continue;
                    }
                    RequestKind::WebSocket => {}
                    RequestKind::Unknown => continue,
                }

                let mut ws = match accept(stream) {
                    Ok(ws) => ws,
                    Err(e) => {
                        eprintln!("[bridge] 握手失败: {e}");
                        continue;
                    }
                };
                handle_client(&mut ws, &ev_tx, &cmd_rx);
                let _ = ev_tx.send_blocking(Event::BridgeDisconnected);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                eprintln!("[bridge] accept 失败: {e}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn handle_client(ws: &mut WebSocket<std::net::TcpStream>, ev_tx: &Sender<Event>, cmd_rx: &Receiver<Cmd>) {
    loop {
        // 先把待发送命令处理完
        while let Ok(cmd) = cmd_rx.try_recv() {
            let req_id = REQ_ID.fetch_add(1, Ordering::Relaxed);
            let (method, params) = match cmd {
                Cmd::Ping => ("ping".to_string(), json!({})),
                Cmd::TabsList => ("tabs.list".to_string(), json!({})),
                Cmd::Toggle(id) => ("video.toggle".to_string(), json!({ "tabId": id })),
                Cmd::Play(id) => ("video.play".to_string(), json!({ "tabId": id })),
                Cmd::Pause(id) => ("video.pause".to_string(), json!({ "tabId": id })),
                Cmd::Seek(id, delta) => (
                    "video.seek".to_string(),
                    json!({ "tabId": id, "delta": delta }),
                ),
                Cmd::State(id) => ("video.state".to_string(), json!({ "tabId": id })),
            };
            let msg = json!({
                "v": PROTOCOL_VERSION,
                "type": "cmd",
                "reqId": req_id.to_string(),
                "method": method,
                "params": params,
            });
            if ws.send(Message::Text(msg.to_string().into())).is_err() {
                return;
            }
        }

        match ws.read() {
            Ok(Message::Text(text)) => {
                let v: Value = match serde_json::from_str(text.as_str()) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                handle_message(&v, ev_tx);
            }
            Ok(Message::Ping(data)) => {
                let _ = ws.send(Message::Pong(data));
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref e))
                if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {}
            Err(tungstenite::Error::ConnectionClosed)
            | Err(tungstenite::Error::Protocol(_)) => return,
            Err(e) => {
                eprintln!("[bridge] read 错误: {e}");
                return;
            }
        }
    }
}

fn parse_tabs(value: Option<&Value>) -> Vec<TabInfo> {
    let mut tabs = Vec::new();
    if let Some(arr) = value.and_then(|v| v.as_array()) {
        for t in arr {
            let id = match t.get("id").and_then(|v| v.as_i64()) {
                Some(id) => id.to_string(),
                None => continue,
            };
            let title = t
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("(无标题)")
                .to_string();
            let url = t.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
            tabs.push(TabInfo {
                id,
                title,
                url,
                ws: "bridge".to_string(),
            });
        }
    }
    tabs
}

fn handle_message(msg: &Value, ev_tx: &Sender<Event>) {
    let typ = match msg.get("type").and_then(|v| v.as_str()) {
        Some(t) => t,
        None => return,
    };
    match typ {
        "hello" => {
            let _ = ev_tx.send_blocking(Event::BridgeConnected);
        }
        "tabs" => {
            let _ = ev_tx.send_blocking(Event::BridgeTabs(parse_tabs(msg.get("tabs"))));
        }
        "result" => {
            let ok = msg.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
            if ok {
                if let Some(data) = msg.get("data") {
                    // tabs.list 命令的响应：插件用 result{data:{tabs:[...]}} 回复
                    if let Some(tabs) = data.get("tabs") {
                        let _ = ev_tx.send_blocking(Event::BridgeTabs(parse_tabs(Some(tabs))));
                    }
                    // 诊断日志：画中画排查用，输出插件选中的 video 详情
                    if let Some(sel) = data.get("selected") {
                        eprintln!(
                            "[bridge] video selected: pip={} paused={} area={} vw={} vh={} count={}",
                            data.get("pip").and_then(|v| v.as_bool()).unwrap_or(false),
                            sel.get("paused").and_then(|v| v.as_bool()).unwrap_or(false),
                            sel.get("area").and_then(|v| v.as_u64()).unwrap_or(0),
                            sel.get("vw").and_then(|v| v.as_u64()).unwrap_or(0),
                            sel.get("vh").and_then(|v| v.as_u64()).unwrap_or(0),
                            sel.get("count").and_then(|v| v.as_u64()).unwrap_or(0),
                        );
                    }
                    if let Some(state) = data.get("state").and_then(|v| v.as_str()) {
                        let playing = match state {
                            "playing" => Some(true),
                            "paused" => Some(false),
                            _ => None,
                        };
                        let current = data
                            .get("currentTime")
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0);
                        let duration = data.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let _ = ev_tx.send_blocking(Event::BridgePlayState(PlayInfo {
                            playing,
                            current,
                            duration,
                        }));
                    }
                }
            } else if let Some(err) = msg.get("error").and_then(|v| v.as_str()) {
                let _ = ev_tx.send_blocking(Event::BridgeError(err.to_string()));
            }
        }
        _ => {}
    }
}
