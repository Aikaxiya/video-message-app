# 视频控制（video-bar）

基于 **GPUI 0.3**（Zed 的 GPU 加速 UI 框架）的透明悬浮控制栏，用于在全屏游戏 / 软件之上控制浏览器里正在播放的视频：快退、播放/暂停、快进、查看进度。

控制栏是一条 Win11 圆角毛玻璃胶囊，平时只有控制条大小，点击右侧标签按钮才向下展开标签列表；不抢焦点、不遮挡操作。

当前主通道为 **本地 WebSocket（`ws://127.0.0.1:17890`）**，由配套 Chrome 扩展「视频控制栏桥接」提供标签枚举与视频控制，**不再需要以调试端口启动浏览器**。

## 关联项目

- 浏览器插件：[Aikaxiya/chrome-video-message-plugin](https://github.com/Aikaxiya/chrome-video-message-plugin)
- 例如本机联调目录：`D:\java\RustProject\谷歌消息插件`

两个项目通过统一的本地 JSON 协议通信，协议版本 `v: 1`。

## 使用方法

### 1. 安装浏览器插件（只需一次）

1. 克隆或下载插件仓库：<https://github.com/Aikaxiya/chrome-video-message-plugin>
   （本机已放在 `D:\java\RustProject\谷歌消息插件`）
2. 打开 `chrome://extensions/`，开启右上角「开发者模式」。
3. 点「加载已解压的扩展程序」，选择插件目录（包含 `manifest.json` 的那一层）。
4. 点浏览器工具栏里的「视频控制栏桥接」图标，添加允许控制的网站（例如 `bilibili.com`，子域名如 `www.`、`live.` 自动包含）；展开「方法」可单独禁用某个命令。

插件后台会先探测 `http://127.0.0.1:17890/health`，确认本地程序已启动后才建立 WebSocket 连接；本地程序未启动时探测失败是静默的，不会在扩展页产生报错。本地程序启动或重启后，插件会在约 1.5 秒内自动连接/重连。

### 2. 启动控制栏

```bat
cargo run --release
```

产物为 `target\release\视频控制.exe`（文件属性中已写入产品名「视频控制」与版本 0.2.0）。

屏幕顶部会出现毛玻璃控制条：状态圆点、`⏪  ⏯  ⏩  │  选择标签`。

- 状态圆点：**绿色** = 插件已通过 WebSocket 连接；**灰色** = 未连接。
- 系统托盘会出现蓝紫色播放图标，**右键**：设置… / 显示·隐藏控制栏 / 退出；**双击**：显示或隐藏控制栏。

### 3. 操作

- 点击 `选择标签`：面板列出插件上报的所有 HTTP(S) 标签页（最多显示前 6 个），带蓝点的表示标签页来自插件通道；点一个即绑定。
- 未启用插件域名的标签可以出现在列表里，但执行 `video.*` 命令时会被插件拒绝（`domain_disabled`）；被单独关闭的方法返回 `method_disabled`。
- 面板收起方式：再点一次标签按钮、点击面板外任意位置、点击控制条其他按钮、或切换到其他窗口（失焦）时自动收起。
- 点击 `⏪ / ⏯ / ⏩` 控制视频（±快退秒数、播放/暂停）。
- 控制栏底部细长条显示当前视频播放进度：绑定标签后显示，播放中平滑前进，暂停时停住；程序每秒向插件同步一次真实播放状态与进度。
- 全屏游戏里鼠标被锁住时使用全局热键（不依赖鼠标、不抢焦点）：
  - `Ctrl + Alt + Space` 播放/暂停
  - `Alt + ←` 快退
  - `Alt + →` 快进

> 可选回退通道：如果未安装插件，也可以用 `--remote-debugging-port=9222 --user-data-dir=...` 启动 Chrome/Edge，程序会回退到 CDP 通道（`/json/list` + WebSocket `Runtime.evaluate`）。这只是兼容旧用法的备用方式，正常使用请安装插件。

### 4. 设置（托盘右键 → 设置…）

配置保存在 `%APPDATA%\video-bar\config.json`，点击步进按钮即时生效：

| 设置项 | 说明 |
| --- | --- |
| 快退 / 快进秒数 | 按钮和热键每次跳转的秒数（1–120，默认 5） |
| 全局热键（Alt+← / →，Ctrl+Alt+空格） | 开关全局热键 |
| 游戏内鼠标点击控制栏按钮 | 开关低级鼠标钩子（吞掉按钮上的点击，游戏收不到） |
| 毛玻璃浓度（模糊度） | 毛玻璃上叠加的白色浓度 0–90%（默认 45%），越低越透 |
| 控制栏距屏幕顶部 | 控制栏纵向位置（逻辑像素） |
| 恢复默认 | 一键重置以上所有项 |
| 完成 | 保存并重启程序，使全部设置完整生效 |
| × | 只关闭设置弹窗，不影响正在运行的控制栏 |

## 技术架构

| 模块 | 职责 |
| --- | --- |
| `src/main.rs` | GPUI 视图：控制条、标签面板、设置窗口；定时轮询播放状态与进度；事件处理与状态 |
| `src/bridge.rs` | 插件通道（主通道）：监听 `127.0.0.1:17890`，普通 HTTP 探测返回 `200 ok`，WebSocket 升级请求握手；接收插件 `hello / tabs / result`，发送统一 JSON 命令 `cmd` |
| `src/cdp.rs` | CDP 兼容回退通道：`127.0.0.1:9222/json/list` 枚举标签，WebSocket 执行 `Runtime.evaluate` 控制 `<video>`；仅在插件未连接时使用 |
| `src/win.rs` | Win32 补丁层：窗口样式、圆角、置顶、托盘图标与菜单、全局热键、低级鼠标钩子 |
| `src/config.rs` | 设置持久化 + 钩子线程读取的原子变量 |

### 插件通道协议

本地程序作为 WebSocket 服务端监听 `ws://127.0.0.1:17890`，插件作为客户端连接。

应用 → 插件：

```json
{ "v": 1, "type": "cmd", "reqId": "1", "method": "video.toggle", "params": { "tabId": 123 } }
```

使用的方法：`ping`、`tabs.list`、`video.toggle`、`video.play`、`video.pause`、`video.seek`（`{tabId, delta}`）、`video.state`。

插件 → 应用：

- `hello`：`extensionId`、`version`、`protocol`、`methods`，连接建立后发送。
- `tabs`：`tabs: [{id, title, url, host, enabled, active}]`，连接建立、标签变化时推送。
- `result`：`reqId`、`ok`、`data` 或 `error`；`video.*` 成功时返回 `{state, currentTime, duration}`，`tabs.list` 返回 `{tabs: [...]}`。

### 关键点

- **透明与圆角毛玻璃**：`WindowBackgroundAppearance::Blurred`（DWM Acrylic）+ 去掉 GPUI 默认标题栏边框（窗口矩形 == 内容）+ `DWMWA_WINDOW_CORNER_PREFERENCE=ROUND`，内容与毛玻璃完全贴合，没有分裂边。
- **窗口只有控制条大小**：收起时 340×38，展开面板时用 `SetWindowPos` 向下扩展到 340×284；调整大小放在事件处理之后异步执行，避免 `WM_SIZE` 回调里 GPUI 拿不到 `App` 导致 `viewport_size` 不更新。
- **不抢焦点**：`WS_EX_NOACTIVATE` + 托盘窗口 `MA_NOACTIVATE`，点击只触发动作，前台游戏保持焦点。
- **游戏内点击按钮**：`WH_MOUSE_LL` 低级鼠标钩子判断点击是否落在按钮区域，命中则吞掉事件并通知 UI 执行动作——游戏收不到这次点击，按钮依然可用。控制栏隐藏时钩子自动失效。
- **始终置顶**：`WS_EX_TOPMOST` + 每 1.5 秒 `SetWindowPos(HWND_TOPMOST)`。
- **插件侧查找视频**：插件通过 `chrome.scripting.executeScript`（`allFrames: true`、`world: "MAIN"`）遍历所有 frame 与 Shadow DOM；优先控制画中画（PiP）中的 `video`、全屏元素、Document Picture-in-Picture（B 站画中画会把 `video` 搬进独立 Window），否则选择可见面积最大 / 正在播放的 `<video>`。
- **插件权限模型**：域名白名单 + 每域名方法开关，未启用域名拒绝 `video.*`，被禁用的方法单独拒绝；权限配置保存在扩展的 `chrome.storage.local`。
- **为什么用 WebSocket**：Chrome MV3 扩展没有 UDP socket API，HTTP 只能由插件轮询（Service Worker 30 秒空闲会被终止，轮询命令延迟不可接受）；单条本地 WebSocket 连接开销低、可即时双向通信。连接前先用 `fetch` 探测 `/health`，避免本地程序未启动时 `new WebSocket` 被拒在 `chrome://extensions` 留下运行时错误。

## 已知限制

- **独占全屏（Exclusive Fullscreen）游戏**：任何外部窗口都无法覆盖，请把游戏设为「无边框窗口 / 窗口化全屏」（原神默认即无边框全屏，可覆盖）。
- **锁定鼠标的游戏（如原神）**：游戏会捕获/隐藏光标，鼠标移不到顶部按钮，请用全局热键。
- **以管理员运行且使用 Raw Input 的游戏**：普通权限进程的低级鼠标钩子可能收不到其输入，热键仍可用；必要时以管理员身份运行本程序。
- 仅支持 Chromium 系浏览器（Chrome / Edge / Brave），不支持 Firefox。
- 标签列表只显示前 6 个。
- 毛玻璃依赖 Win11 的 DWM Acrylic；Win10 上会退化为普通半透明背景。
