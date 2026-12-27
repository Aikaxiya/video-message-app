# video-bar

基于 **GPUI 0.3**（Zed 的 GPU 加速 UI 框架）的透明悬浮控制栏，用于在全屏游戏 / 软件之上控制浏览器里正在播放的视频：快退、播放/暂停、快进。

控制栏是一条 Win11 圆角毛玻璃胶囊，平时只有控制条大小，点击「选择标签」才向下展开标签列表；不抢焦点、不遮挡操作。

## 使用方法

### 1. 以调试端口启动浏览器（只需一次，之后用同一个 profile 即可）

Chrome：

```bat
"C:\Program Files\Google\Chrome\Application\chrome.exe" ^
  --remote-debugging-port=9222 ^
  --user-data-dir="%LOCALAPPDATA%\VideoBarProfile"
```

Edge 同理，把 exe 换成 `msedge.exe`。

> Chrome 136+ 要求 `--remote-debugging-port` 必须搭配非默认的 `--user-data-dir`，所以上面指定了独立目录。
> 已经开着的普通浏览器窗口无法被附加，必须用上面的命令启动。

### 2. 启动控制栏

```bat
cargo run --release
```

产物为 `target\release\视频控制.exe`（文件属性中已写入产品名「视频控制」与版本 0.2.0）。

屏幕顶部出现毛玻璃控制条：`⏪  ⏯  ⏩  │  选择标签`。
系统托盘会出现蓝紫色播放图标，**右键**：设置… / 显示·隐藏控制栏 / 退出；**双击**：显示或隐藏控制栏。

设置窗口（「视频控制栏设置」）拖动顶部标题区域即可移动位置。

### 3. 操作

- 点击 `选择标签` → 面板列出调试端口上所有标签页，点一个即绑定。
- 面板收起方式：再点一次「选择标签」、点击面板外任意位置、点击控制条其他按钮、或切换到其他窗口（失焦）时自动收起。
- 点击 `⏪ / ⏯ / ⏩` 控制视频（±快退秒数、播放/暂停）。
- 控制栏底部细长条显示当前视频播放进度（绑定标签后显示，播放中平滑前进，暂停时停住）。
- 全屏游戏里鼠标被锁住时用全局热键（不依赖鼠标、不抢焦点）：
  - `Ctrl + Alt + Space` 播放/暂停
  - `Alt + ←` 快退
  - `Alt + →` 快进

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
| `src/main.rs` | GPUI 视图：控制条、标签面板、设置窗口；事件处理与状态 |
| `src/bridge.rs` | 插件监听端：监听 `ws://127.0.0.1:17890`（普通 HTTP GET 返回 `200 ok` 供插件探测，WebSocket 升级请求正常握手），统一 JSON 协议，按域名/方法权限控制视频 |
| `src/cdp.rs` | CDP 兼容通道：`/json/list` 枚举标签，WebSocket 执行 `Runtime.evaluate` 控制 `<video>` |
| `src/win.rs` | Win32 补丁层：窗口样式、圆角、置顶、托盘图标与菜单、全局热键、低级鼠标钩子 |
| `src/config.rs` | 设置持久化 + 钩子线程读取的原子变量 |

关键点：

- **透明与圆角毛玻璃**：`WindowBackgroundAppearance::Blurred`（DWM Acrylic）+ 去掉 GPUI 默认标题栏边框（窗口矩形 == 内容）+ `DWMWA_WINDOW_CORNER_PREFERENCE=ROUND`，内容与毛玻璃完全贴合，没有分裂边。
- **窗口只有控制条大小**：收起时 340×38，展开面板时用 `SetWindowPos` 向下扩展到 340×284；调整大小放在事件处理之后异步执行，避免 `WM_SIZE` 回调里 GPUI 拿不到 `App` 导致 `viewport_size` 不更新。
- **不抢焦点**：`WS_EX_NOACTIVATE` + 托盘窗口 `MA_NOACTIVATE`，点击只触发动作，前台游戏保持焦点。
- **游戏内点击按钮**：`WH_MOUSE_LL` 低级鼠标钩子判断点击是否落在按钮区域，命中则吞掉事件并通知 UI 执行动作——游戏收不到这次点击，按钮依然可用。控制栏隐藏时钩子自动失效。
- **始终置顶**：`WS_EX_TOPMOST` + 每 1.5 秒 `SetWindowPos(HWND_TOPMOST)`。
- **标签控制**：
  - 插件通道：统一 JSON 协议 `{v:1,type:"cmd",reqId,method,params}`，方法 `video.toggle/play/pause/seek/state`；插件侧做域名白名单 + 方法级权限校验；画中画（PiP）/ 全屏时优先控制 `pictureInPictureElement` / `fullscreenElement`，并支持 Document Picture-in-Picture（`documentPictureInPicture.window`，B 站画中画就是用这个把 video 搬进独立小窗），遍历所有 frame 与 Shadow DOM 查找；
  - CDP 兼容通道：取页面中面积最大的 `<video>`，`play()/pause()`、`currentTime ± 秒数`，兼容 B 站 / YouTube 等常见播放器。
- **为什么用 WebSocket**：Chrome MV3 扩展没有 UDP socket API，HTTP 只能由插件轮询（service worker 30 秒空闲会被终止，命令延迟不可接受）；单条本地 WebSocket 连接开销远低于 HTTP 轮询。连接前先用 HTTP `GET /health` 探测，避免本地程序未启动时 `new WebSocket` 连接被拒被 Chrome 记为扩展运行时错误（在 `chrome://extensions` 卡片上显示「错误」按钮）。

## 已知限制

- **独占全屏（Exclusive Fullscreen）游戏**：任何外部窗口都无法覆盖，请把游戏设为「无边框窗口 / 窗口化全屏」（原神默认即无边框全屏，可覆盖）。
- **锁定鼠标的游戏（如原神）**：游戏会捕获/隐藏光标，鼠标移不到顶部按钮，请用全局热键。
- **以管理员运行且使用 Raw Input 的游戏**：普通权限进程的低级鼠标钩子可能收不到其输入，热键仍可用；必要时以管理员身份运行本程序。
- 仅支持 Chromium 系浏览器（Chrome / Edge / Brave），不支持 Firefox。
- 标签列表只显示前 6 个。
- 毛玻璃依赖 Win11 的 DWM Acrylic；Win10 上会退化为普通半透明背景。
