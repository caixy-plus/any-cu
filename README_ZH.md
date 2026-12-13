# anyCu

[English](README.md) | [简体中文](README_ZH.md)

**anyCu** 是一个基于 **Rust + Tauri v2** 的跨平台（**macOS / Windows / Linux**）**零抢占 Computer Use 运行时**、**免扩展 Stealth CDP 浏览器驱动**、内嵌 **QuickJS 脚本内核** 与 **17 工具 MCP Server**。

Agent 可直接在后台完成 观测 → 锚定 → 执行 → 稳定就绪 全流程，**永不移动物理鼠标、永不抢夺窗口焦点、永不在桌面绘制假光标、空闲态严格 0 FPS**。

---

## 五条不可妥协的架构不变量

所有代码均受自动化不变量测试套件强制门禁（[invariants.rs](crates/anycu-core/tests/invariants.rs) 与 [stealth_cdp_invariants.rs](crates/anycu-browser/tests/stealth_cdp_invariants.rs)）：

1. **`NO_GLOBAL_HID_INJECTION`**：严禁调用全局物理鼠标/键盘或焦点劫持 API（`SendInput`、`SetCursorPos`、`SetForegroundWindow`、`kCGHIDEventTap`、`CGWarpMouseCursorPosition`、`CGDisplayMoveCursorToPoint`、宿主机 `xdotool`/`ydotool`）。
2. **`NO_VIRTUAL_CURSOR_OVERLAY`**：严禁在用户桌面绘制假光标或全屏遮罩，所有实时状态与预览严格限制在非激活态 Tauri v2 悬浮胶囊 HUD 与系统托盘内。
3. **`GROUNDED_ACTIONS_ONLY`**：每个动作必须引用新鲜的 `SnapshotId`、`ScreenshotId`（60s TTL）或 `Semantic` / `AnchorCache` 定位目标。
4. **`STEALTH_FIRST_NO_EXTENSION_DEFAULT`**：浏览器默认走免扩展 Stealth CDP（`chrome://inspect/#remote-debugging` 或 `--remote-debugging-pipe`），协议层硬屏蔽 `Runtime.enable`、`Console.enable`、`Page.bringToFront` 与 `Target.activateTarget`。
5. **`ZERO_IDLE_OVERHEAD`**：空闲或悬浮胶囊收起时 3 秒租约到期自动销毁热流，后台 **0 FPS、0 轮询线程**。

---

## 核心特性

### 四通道零抢占执行模型
1. **DOM (`dom`)**：免扩展 Stealth CDP，`Page.createIsolatedWorld` 隔离世界执行、ARIA 紧凑树与增量 diff、后台标签页管理。
2. **语义辅助功能 (`ax` / `uia` / `atspi`)**：
   - **macOS**：`AXUIElement` + `AXExtrasMenuBar` 菜单栏支持 + 稀疏子树自动融合本地 Apple Neural Engine `Vision.framework` OCR（`AXOcrText`）。
   - **Windows**：`IUIAutomationCacheRequest`（`TreeScope_Subtree` + `ElementFromHandleBuildCache` 单次跨进程 COM 建树）+ 坐标 HitTest `InvokePattern` + 离线 `Windows.Media.Ocr`（`OcrText`）+ UIPI `TokenIntegrityLevel`/`TokenUIAccess` 隔离预检。
   - **Linux**：基于 D-Bus 的 `AT-SPI2`。
3. **后台窗口消息 (`bg_msg`)**：macOS `CGEventPostToPid`、Windows `PostMessageW`、Linux X11 `XSendEvent`。
4. **隔离工作台 (`isolated`)**：锁屏可持续运行——Windows 双模工作台（官方 `Child Sessions` PiP 优先，未开启策略或家庭版自动回退 `CreateDesktopW` + `SetThreadDesktop` 专属无窗线程）、Linux `weston --backend=headless` / `Xvfb`、macOS 后台隔离会话路由。

### macOS 后台窗口模式
在菜单栏 anyCu → **后台窗口模式** 切换，选择会保留，画中画单独开关。

- **原位后台（默认）**：观察和操作都保留窗口位置。
- **智能收边**：只收起适合移动的后台普通窗口。微信、前台应用、弹窗和有浮层的窗口留在原位。
- **强制收边**：沿用原有收边和空闲恢复策略，全屏等不适合移动的窗口除外。

动作执行中切换模式时，菜单会提示等操作结束后重选。窗口恢复失败时，anyCu 会保留原位置。检查辅助功能权限后，重新选择当前模式即可重试。

### 动作验证与等待
- **macOS 输入**：`type_text` 和 `set_value` 仅在读回目标输入框的值后才标记 `verified:true`。后台按键和粘贴只确认投递；请重新观察输入框后再决定是否重试。系统安全输入持续开启时会返回 `secure_input_active`。
- **macOS 自动提交**：通过 AX 写入后，仅当目标输入框持有焦点才发送回车。失败回执中的 `data.delivered:true` 表示写入已获响应，`data.delivery_unknown:true` 表示未收到响应。若同时返回 `data.value_verified:true` 和 `data.submitted:false`，内容已读回，但未发送回车。可用 `observe_after:true` 重新观察，避免重复输入。
- **macOS**：`anycu.check({target, role:"checkbox", name, checked:true})` 会先读取状态，已开启就不再点击。MCP 使用 `click` 的 `checked` 参数。重试前查看 `verified` 和 `data.pending`。可加 `observe_after:true, settle:"stable", timeout_ms:1500` 等待界面稳定。
- **Windows**：打开菜单后重新观察主窗口。坐标点击、滚动和拖动会按该次截图记录的弹窗区域分发，本地隔离桌面同样适用。请使用图内坐标，避开弹窗透明边角；弹窗变化后需重新截图。
- **浏览器**：`browser_tab` 的 `open`、`attach` 直接返回 `target`。`goto`、`reload` 可传 `wait_for_settle:true` 等待网络和 DOM 稳定，查看 `data.settled` 和 `data.timed_out` 判断结果。需要特定元素时用 `wait_for`。

### 极速感知、五级定位漏斗与自愈剧本
- **3 秒滑动租约热流池**：macOS `SCStream`（`burst_stream.rs`）与 Windows `Windows.Graphics.Capture` D3D11（`wgc.rs`），支持 `fast_jpeg`（1280px JPEG Q80）及 `16×16` 亮度网格 `dirty_roi_norm` 脏区检测。
- **L0 布局锚点热缓存 (`AnchorCache`)**：256 项 LRU 缓存，命中后先做实时 `8×8` 局部纹理指纹校验，界面未位移即可跳过全树查询。
- **Set-of-Mark (`som: true`)**：纯 Rust 渲染 `[N]` 高对比编号框直映 `ref=eN`。
- **响应式稳定屏障与剧本 (`anycu-script`)**：内嵌 `rquickjs` 暴露 `anycu.waitSettled`、`anycu.batch`（自动 re-observe 重试 + 单步断路熔断）及参数化持久化 `anycu.savePlaybook` / `anycu.runPlaybook`。

---

## 工作区 Crate 结构

| Crate / App | 职责说明 |
|---|---|
| [`apps/anycu`](apps/anycu) | 统一命令行与 GUI 入口（`anycu`、`anycu mcp`、`anycu daemon`、`anycu doctor`、`anycu install-mcp`、`anycu lock-helper`） |
| [`crates/anycu-core`](crates/anycu-core) | 纯领域类型、紧凑 UI 树与增量 diff、快照校验、安全策略、`vision_hash`、`anchor_cache`、`som`、`playbook` |
| [`crates/anycu-browser`](crates/anycu-browser) | 免扩展 Stealth CDP 客户端（Pipe + WebSocket）、浏览器二进制探测、ARIA/DOM 建树 |
| [`crates/anycu-platform`](crates/anycu-platform) | `DesktopBackend` / `IsolatedWorkspaceProvider` 抽象及 macOS / Windows / Linux 原生实现 |
| [`crates/anycu-script`](crates/anycu-script) | Persistent / Cell `rquickjs` 脚本内核、`anycu` 异步 SDK 及 `_meta.receipts` 审计 |
| [`crates/anycu-daemon`](crates/anycu-daemon) | 4 通道 `ActionRouter`、目标级串行锁、按需 `PreviewHub`、本地 IPC 服务 |
| [`crates/anycu-mcp`](crates/anycu-mcp) | 官方 `rmcp` MCP Server（17 个工具：15 个原子工具 + `run_script`/`reset_script`）与自教导指令 |
| [`crates/anycu-ui`](crates/anycu-ui) | Tauri v2 + React 非激活态悬浮胶囊、控制面板、系统托盘与权限引导 |
| [`crates/anycu-macos-lock-helper`](crates/anycu-macos-lock-helper) | 可选 macOS L3 锁屏守护辅助 crate |

---

## 快速开始

### 环境依赖
- **Rust** `1.90.0+`
- **Node.js** `22+` 与 **pnpm** `10+`
- **Linux 额外系统库**：`libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libsoup-3.0-dev libx11-dev libxcb1-dev libssl-dev pkg-config`

### 编译与运行
```bash
# 1. 构建 Tauri 前端静态资源
pnpm --dir crates/anycu-ui/frontend install --frozen-lockfile
pnpm --dir crates/anycu-ui/frontend build

# 2. 编译 Release 二进制
cargo build --release -p anycu

# 3. 诊断系统权限、浏览器调试端口与运行环境
./target/release/anycu doctor

# 4. 启动托盘 + 悬浮胶囊 + 本地守护进程（--background 静默启动，不弹出主控制面板）
./target/release/anycu --background
```

### 生成 MCP 客户端配置
支持为 Claude Code、Cursor、Codex、Antigravity、OpenCode 一键输出配置：
```bash
./target/release/anycu install-mcp --client claude
./target/release/anycu install-mcp --client codex
./target/release/anycu install-mcp --client cursor
./target/release/anycu install-mcp --client antigravity
./target/release/anycu install-mcp --client opencode
```

---

## 全量校验命令

```bash
pnpm --dir crates/anycu-ui/frontend build
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

---

## 开源协议

基于 [Apache License, Version 2.0](LICENSE) 开源。
