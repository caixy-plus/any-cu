<div align="center">

<img src="crates/anycu-ui/frontend/public/app-icon.png" width="110" alt="anyCu" />

<h1>anyCu</h1>

<p><strong>跨平台零抢占 Computer Use 运行时与免扩展 Stealth CDP 浏览器驱动</strong></p>

<p>让 AI Agent 直接在后台完成观测、锚定与执行全流程，永不移动物理鼠标、永不抢夺窗口焦点，空闲态严格 0 FPS。</p>

<p>
  <a href="https://github.com/caixy-plus/any-cu/releases/latest"><img src="https://img.shields.io/github/v/release/caixy-plus/any-cu?style=flat-square&label=Release&color=blue" alt="Latest Release" /></a>
  <img src="https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux-555555?style=flat-square" alt="Platforms" />
  <img src="https://img.shields.io/badge/Core-Rust_%2B_Tauri_v2_%2B_17--Tool_MCP-7c3aed?style=flat-square" alt="Rust + Tauri v2 + 17-Tool MCP" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue?style=flat-square" alt="Apache 2.0 License" /></a>
</p>

<p>
  <a href="README.md">English</a> ·
  <strong>简体中文</strong>
</p>

<p>
  <a href="#核心亮点">核心亮点</a> ·
  <a href="#界面预览">界面预览</a> ·
  <a href="#架构不变量">架构不变量</a> ·
  <a href="#下载与安装">下载与安装</a> ·
  <a href="#快速上手">快速上手</a> ·
  <a href="#开发者参考">开发者参考</a>
</p>

<br />

<img src="docs/design/anycu-02-overview-targets.png" width="880" alt="anyCu 主控面板概览" />

</div>

---

## 核心亮点

- **四通道零抢占执行模型** — 涵盖免扩展 **Stealth CDP 浏览器驱动（`dom`）**、原生语义辅助功能树（**macOS AX / Windows UIA / Linux AT-SPI2**）、光标安全 **后台窗口消息（`bg_msg`）**，以及锁屏可持续运行的 **隔离工作台（`isolated`）**。
- **低延迟感知与五级定位漏斗** — 结合 3 秒滑动租约热流池（macOS `SCStream` / Windows `WGC` D3D11 + `fast_jpeg` + `16×16` 脏区检测）、256 项 LRU 布局锚点热缓存（`AnchorCache`）以及纯 Rust Set-of-Mark（`som: true`）编号标注直映 `ref=eN`。
- **动作回读校验与防误触** — macOS `type_text` / `set_value` 读回字段后才报告 `verified:true`，支持焦点感知回车提交与 `check` 状态防双击；Windows 支持菜单弹窗区域重观察定位。
- **内嵌 QuickJS 脚本内核与自愈剧本** — 通过 `rquickjs`（`anycu-script`）暴露 `anycu.waitSettled`、自动重观察与熔断的 `anycu.batch`、`_meta.receipts` 审计回执及参数化 `savePlaybook` / `runPlaybook`。
- **17 工具 MCP Server 与一键接入** — 内置官方 `rmcp` MCP Server（15 个原子工具 + `run_script` / `reset_script`），支持 `anycu install-mcp --client` 一键为 Antigravity、Claude Code、Cursor、Codex 与 OpenCode 生成配置。
- **轻量伴随悬浮胶囊与权限实测** — 非激活态 Tauri v2 悬浮胶囊 HUD（收起后严格 0 FPS）、精简系统托盘菜单、TCC/UIPI 权限归属实测，以及 macOS 后台窗口模式切换（**原位后台 / 智能收边 / 强制收边**）。

---

## 界面预览

### 权限归属与真实能力实测
自动区分独立授权与宿主继承权限，并实时验证辅助功能、录屏和 Stealth CDP 端口连通性。

<p align="center">
  <img src="docs/design/anycu-01-permissions.png" width="820" alt="anyCu 权限归属与实测" />
</p>

### MCP 智能体一键接入中心
内置主流编程智能体客户端配置生成器，配合 `--background` 自动拉起后台守护进程。

<p align="center">
  <img src="docs/design/anycu-03-mcp-hub.png" width="820" alt="anyCu MCP 接入中心" />
</p>

### 悬浮胶囊、托盘菜单与拖拽授权引导
非激活态悬浮胶囊仅在工作时自动浮现、空闲自动隐去，搭配简洁托盘菜单与拖拽授权引导浮窗。

<p align="center">
  <img src="docs/design/anycu-04-companions.png" width="820" alt="anyCu 悬浮胶囊与托盘交互" />
</p>

---

## 架构不变量

所有代码变更均受自动化不变量测试套件强制门禁（[invariants.rs](crates/anycu-core/tests/invariants.rs) 与 [stealth_cdp_invariants.rs](crates/anycu-browser/tests/stealth_cdp_invariants.rs)）：

1. **`NO_GLOBAL_HID_INJECTION`**：严禁调用全局物理鼠标/键盘或焦点劫持 API（`SendInput`、`SetCursorPos`、`SetForegroundWindow`、`kCGHIDEventTap`、`CGWarpMouseCursorPosition`、`CGDisplayMoveCursorToPoint`、宿主机 `xdotool`/`ydotool`）。
2. **`NO_VIRTUAL_CURSOR_OVERLAY`**：严禁在用户桌面绘制假光标或全屏遮罩，所有实时状态与预览严格限制在非激活态 Tauri v2 悬浮胶囊 HUD 与系统托盘内。
3. **`GROUNDED_ACTIONS_ONLY`**：每个动作必须引用新鲜的 `SnapshotId`、`ScreenshotId`（60s TTL）或 `Semantic` / `AnchorCache` 定位目标，并返回结构化错误码。
4. **`STEALTH_FIRST_NO_EXTENSION_DEFAULT`**：浏览器默认走免扩展 Stealth CDP（`chrome://inspect/#remote-debugging` 或 `--remote-debugging-pipe`），协议层硬屏蔽 `Runtime.enable`、`Console.enable`、`Page.bringToFront` 与 `Target.activateTarget`。
5. **`ZERO_IDLE_OVERHEAD`**：空闲或悬浮胶囊收起时 3 秒租约到期自动销毁热流，后台 **0 FPS、0 轮询线程**。

---

## 下载与安装

预编译二进制包与安装包均发布在 [GitHub Releases](https://github.com/caixy-plus/any-cu/releases)：

| 平台 | 安装包格式 | 下载入口 |
| :--- | :--- | :--- |
| **macOS**（Apple Silicon） | `.dmg` / `.tar.gz` | [Latest Release](https://github.com/caixy-plus/any-cu/releases/latest) |
| **Windows**（x64） | `.zip` | [Latest Release](https://github.com/caixy-plus/any-cu/releases/latest) |
| **Linux**（x64） | `.tar.gz` | [Latest Release](https://github.com/caixy-plus/any-cu/releases/latest) |
| **校验文件** | `SHA256SUMS.txt` | [Latest Release](https://github.com/caixy-plus/any-cu/releases/latest) |

---

## 快速上手

### 直接使用预编译版本（推荐）

```bash
# 1. 诊断系统权限、浏览器调试端口与运行环境
anycu doctor

# 2. 启动托盘 + 悬浮胶囊 + 本地守护进程（--background 静默启动）
anycu --background

# 3. 为任意编程助手生成 MCP 配置
anycu install-mcp --client antigravity   # 可选 claude | codex | cursor | opencode
```

### 从源码编译运行（`Rust >= 1.90`、`Node.js >= 22`、`pnpm >= 10`）

```bash
# 1. 克隆仓库
git clone https://github.com/caixy-plus/any-cu.git
cd any-cu

# 2. 构建 Tauri 前端静态资源
pnpm --dir crates/anycu-ui/frontend install --frozen-lockfile
pnpm --dir crates/anycu-ui/frontend build

# 3. 编译统一 Release 二进制
cargo build --release -p anycu

# 4. 运行诊断并静默启动
./target/release/anycu doctor
./target/release/anycu --background
```

> [!NOTE]
> Linux 环境下需先安装系统开发依赖：`libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libsoup-3.0-dev libx11-dev libxcb1-dev libssl-dev pkg-config`。

---

## 开发者参考

<details>
<summary><b>系统架构与执行通道</b></summary>

```mermaid
%%{init: {'theme': 'neutral'}}%%
flowchart LR
  MCP["MCP 客户端 / QuickJS 剧本"] --> Daemon["anycu-daemon (ActionRouter & PreviewHub)"]
  Daemon --> DOM["Stealth CDP (dom)"]
  Daemon --> A11y["AX / UIA / AT-SPI + 本地 OCR"]
  Daemon --> Msg["后台窗口消息 (bg_msg)"]
  Daemon --> Iso["隔离工作台 (Child Sessions / Headless Wayland)"]
  Daemon --> HUD["Tauri v2 非激活态 HUD 与托盘"]
```

- **macOS 后台窗口模式**：在菜单栏切换 **后台窗口模式**（`原位后台` 默认 / `智能收边` / `强制收边`），设置独立于画中画预览持久化保存。
- **文本写入与等待机制**：macOS `type_text` / `set_value` 读回后才标记 `verified:true`，安全输入开启时返回 `secure_input_active`；浏览器 `goto`/`reload` 支持 `wait_for_settle:true` 等待网络与 DOM 稳定。

</details>

<details>
<summary><b>工作区 Crate 结构</b></summary>

| Crate / App | 职责说明 |
| :--- | :--- |
| [`apps/anycu`](apps/anycu) | 统一命令行与 GUI 入口（`anycu`、`anycu mcp`、`anycu daemon`、`anycu doctor`、`anycu install-mcp`、`anycu lock-helper`） |
| [`crates/anycu-core`](crates/anycu-core) | 纯领域类型、紧凑 UI 树与增量 diff、快照校验、安全策略、`vision_hash`、`anchor_cache`、`som`、`playbook` |
| [`crates/anycu-browser`](crates/anycu-browser) | 免扩展 Stealth CDP 客户端（Pipe + WebSocket）、浏览器二进制探测、ARIA/DOM 建树 |
| [`crates/anycu-platform`](crates/anycu-platform) | `DesktopBackend` / `IsolatedWorkspaceProvider` 抽象及 macOS / Windows / Linux 原生实现 |
| [`crates/anycu-script`](crates/anycu-script) | Persistent / Cell `rquickjs` 脚本内核、`anycu` 异步 SDK 及 `_meta.receipts` 审计 |
| [`crates/anycu-daemon`](crates/anycu-daemon) | 4 通道 `ActionRouter`、目标级串行锁、按需 `PreviewHub`、本地 IPC 服务 |
| [`crates/anycu-mcp`](crates/anycu-mcp) | 官方 `rmcp` MCP Server（17 个工具：15 个原子工具 + `run_script`/`reset_script`）与自教导指令 |
| [`crates/anycu-ui`](crates/anycu-ui) | Tauri v2 + React 非激活态悬浮胶囊、控制面板、系统托盘与权限引导 |
| [`crates/anycu-macos-lock-helper`](crates/anycu-macos-lock-helper) | 可选 macOS L3 锁屏守护辅助 crate |

</details>

<details>
<summary><b>全量校验命令</b></summary>

```bash
pnpm --dir crates/anycu-ui/frontend build
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

</details>

---

## 社区与开源协议

- 问题反馈与功能建议：[GitHub Issues](https://github.com/caixy-plus/any-cu/issues) · [Releases](https://github.com/caixy-plus/any-cu/releases)
- 欢迎通过 Issue 和 Pull Request 参与贡献；提交前请确保 `cargo test --workspace` 与 `cargo clippy --workspace --all-targets -- -D warnings` 全部通过。

基于 [Apache License, Version 2.0](LICENSE) 开源。
