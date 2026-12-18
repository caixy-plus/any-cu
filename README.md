<div align="center">

<img src="crates/anycu-ui/frontend/public/app-icon.png" width="110" alt="anyCu" />

<h1>anyCu</h1>

<p><strong>Cross-Platform Zero-Hijack Computer Use Runtime &amp; Stealth CDP Browser Driver</strong></p>

<p>Observe, ground, and act across desktop apps and browsers in the background without moving your physical cursor, stealing window focus, or wasting idle CPU.</p>

<p>
  <a href="https://github.com/caixy-plus/any-cu/releases/latest"><img src="https://img.shields.io/github/v/release/caixy-plus/any-cu?style=flat-square&label=Release&color=blue" alt="Latest Release" /></a>
  <img src="https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux-555555?style=flat-square" alt="Platforms" />
  <img src="https://img.shields.io/badge/Core-Rust_%2B_Tauri_v2_%2B_17--Tool_MCP-7c3aed?style=flat-square" alt="Rust + Tauri v2 + 17-Tool MCP" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue?style=flat-square" alt="Apache 2.0 License" /></a>
</p>

<p>
  <strong>English</strong> ·
  <a href="README.zh-CN.md">简体中文</a>
</p>

<p>
  <a href="#highlights">Highlights</a> ·
  <a href="#screenshots">Screenshots</a> ·
  <a href="#architecture-invariants">Architecture Invariants</a> ·
  <a href="#download--install">Download</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#for-developers">For Developers</a>
</p>

<br />

<img src="docs/design/anycu-02-overview-targets.png" width="880" alt="anyCu Control Panel Overview" />

</div>

---

## Highlights

- **Four Zero-Hijack Execution Channels** — Automates browser tabs via extensionless **Stealth CDP (`dom`)**, native accessibility trees via **AX / UIA / AT-SPI (`ax` / `uia` / `atspi`)**, cursor-safe **Window Messages (`bg_msg`)**, and lock-screen-safe **Isolated Workspaces (`isolated`)**.
- **Low-Latency Perception & Grounding (`S1–S3` & `W1–W3`)** — Combines a 3-second sliding burst frame pool (macOS `SCStream` / Windows `WGC` D3D11 with `fast_jpeg` and `16×16` dirty-ROI detection), L0 layout anchor hot cache (`AnchorCache` with 256-entry LRU), and Set-of-Mark (`som: true`) `[N]` overlays mapped to `ref=eN`.
- **Verified & Self-Healing Actions** — Performs read-back value verification for `type_text` / `set_value` on macOS, focus-aware Return submission, safe checkbox checks without double-toggling, and owner-window popup grounding on Windows.
- **Embedded QuickJS Kernel & Playbooks** — Bundles an `rquickjs` sandbox (`anycu-script`) exposing `anycu.waitSettled`, speculative `anycu.batch` with automatic re-observe and circuit breaking, `_meta.receipts` auditing, and parameterized `savePlaybook` / `runPlaybook` JSON workflows.
- **17-Tool MCP Server & One-Click Setup** — Ships an official `rmcp` server (`15` atomic tools + `run_script` / `reset_script`) with `anycu install-mcp --client` generators for Antigravity, Claude Code, Cursor, Codex, and OpenCode.
- **Unobtrusive Companion HUD** — Features a non-activating Tauri v2 floating HUD capsule, a clean system tray menu, real-time TCC/UIPI permission diagnostics, and flexible macOS background window placement modes (**原位后台 / 智能收边 / 强制收边**).

---

## Screenshots

### Real-Time Permissions & Capability Verification
Distinguishes native vs. host-inherited macOS TCC permissions and verifies live Accessibility, Screen Recording, and Stealth CDP connectivity.

<p align="center">
  <img src="docs/design/anycu-01-permissions.png" width="820" alt="anyCu Permissions and Verification" />
</p>

### One-Click MCP Integration Hub
Generates ready-to-paste configurations for Antigravity, Claude Code, Cursor, Codex, and OpenCode with background daemon auto-launch.

<p align="center">
  <img src="docs/design/anycu-03-mcp-hub.png" width="820" alt="anyCu MCP Hub" />
</p>

### Floating HUD Capsule, Tray Menu & Permission Guide
Non-activating floating capsule (`0 FPS` when hidden) paired with a streamlined tray menu and drag-to-authorize guidance.

<p align="center">
  <img src="docs/design/anycu-04-companions.png" width="820" alt="anyCu Floating Capsule and Tray" />
</p>

---

## Architecture Invariants

Every change is gated by automated workspace invariant suites ([invariants.rs](crates/anycu-core/tests/invariants.rs) and [stealth_cdp_invariants.rs](crates/anycu-browser/tests/stealth_cdp_invariants.rs)):

1. **`NO_GLOBAL_HID_INJECTION`** — Never calls global cursor, keyboard, or focus hijacking APIs (`SendInput`, `SetCursorPos`, `SetForegroundWindow`, `kCGHIDEventTap`, `CGWarpMouseCursorPosition`, `CGDisplayMoveCursorToPoint`, host `xdotool`/`ydotool`).
2. **`NO_VIRTUAL_CURSOR_OVERLAY`** — Never paints fake cursors or full-screen desktop overlays; live feedback stays inside the non-activating Tauri v2 floating HUD capsule and system tray.
3. **`GROUNDED_ACTIONS_ONLY`** — Every UI/DOM action binds to a verified `SnapshotId`, `ScreenshotId` (60s TTL), or `Semantic` / `AnchorCache` target with structured error codes.
4. **`STEALTH_FIRST_NO_EXTENSION_DEFAULT`** — Browser automation uses extensionless Stealth CDP (`chrome://inspect/#remote-debugging` or `--remote-debugging-pipe`) and hard-blocks `Runtime.enable`, `Console.enable`, `Page.bringToFront`, and `Target.activateTarget`.
5. **`ZERO_IDLE_OVERHEAD`** — Sliding 3-second capture leases tear down all streams on idle (`0 FPS` and zero polling loops when idle or collapsed).

---

## Download & Install

Prebuilt binaries and installers are published on [GitHub Releases](https://github.com/caixy-plus/any-cu/releases):

| Platform | Package | Download |
| :--- | :--- | :--- |
| **macOS** (Apple Silicon) | `.dmg` / `.tar.gz` | [Latest Release](https://github.com/caixy-plus/any-cu/releases/latest) |
| **Windows** (x64) | `.zip` | [Latest Release](https://github.com/caixy-plus/any-cu/releases/latest) |
| **Linux** (x64) | `.tar.gz` | [Latest Release](https://github.com/caixy-plus/any-cu/releases/latest) |
| **Checksums** | `SHA256SUMS.txt` | [Latest Release](https://github.com/caixy-plus/any-cu/releases/latest) |

---

## Quick Start

### Using a Prebuilt Binary (Recommended)

```bash
# 1. Inspect system permissions, browsers, and diagnostics
anycu doctor

# 2. Launch the Tauri tray + floating HUD + local daemon silently
anycu --background

# 3. Generate MCP config for your AI coding client
anycu install-mcp --client antigravity   # or claude | codex | cursor | opencode
```

### Building from Source (`Rust >= 1.90`, `Node.js >= 22`, `pnpm >= 10`)

```bash
# 1. Clone the repository
git clone https://github.com/caixy-plus/any-cu.git
cd any-cu

# 2. Build the Tauri frontend bundle
pnpm --dir crates/anycu-ui/frontend install --frozen-lockfile
pnpm --dir crates/anycu-ui/frontend build

# 3. Build the unified release binary
cargo build --release -p anycu

# 4. Run diagnostics and start in background mode
./target/release/anycu doctor
./target/release/anycu --background
```

> [!NOTE]
> On Linux, install system development packages first: `libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libsoup-3.0-dev libx11-dev libxcb1-dev libssl-dev pkg-config`.

---

## For Developers

<details>
<summary><b>Architecture &amp; Execution Channels</b></summary>

```mermaid
%%{init: {'theme': 'neutral'}}%%
flowchart LR
  MCP["MCP Clients / QuickJS Playbooks"] --> Daemon["anycu-daemon (ActionRouter & PreviewHub)"]
  Daemon --> DOM["Stealth CDP (dom)"]
  Daemon --> A11y["AX / UIA / AT-SPI + Local OCR"]
  Daemon --> Msg["Cursor-Safe Window Messages (bg_msg)"]
  Daemon --> Iso["Isolated Workspaces (Child Sessions / Headless Wayland)"]
  Daemon --> HUD["Tauri v2 Non-Activating HUD & Tray"]
```

- **macOS Window Placement**: Switch **后台窗口模式** in the menu bar (`原位后台` default, `智能收边`, `强制收边`). Preferences persist independently of PiP preview.
- **Verified Text & Submission**: `type_text` and `set_value` read back the field before reporting `verified:true`; persistent Secure Event Input reports `secure_input_active`; AX Return submission fires only while the written field holds focus.
- **Windows Popups & Browser Settle**: Re-observe the owner window after opening menus to ground popup coordinates; use `wait_for_settle:true` on `browser_tab` `goto`/`reload` or `wait_for` for specific elements.

</details>

<details>
<summary><b>Workspace Crates &amp; Responsibilities</b></summary>

| Crate / App | Responsibility |
| :--- | :--- |
| [`apps/anycu`](apps/anycu) | Unified binary (`anycu`, `anycu mcp`, `anycu daemon`, `anycu doctor`, `anycu install-mcp`, `anycu lock-helper`) |
| [`crates/anycu-core`](crates/anycu-core) | Pure domain types, compact tree/diff engine, snapshot store, policy, `vision_hash`, `anchor_cache`, `som`, `playbook` |
| [`crates/anycu-browser`](crates/anycu-browser) | Extensionless Stealth CDP client (Pipe + WebSocket), browser binary discovery, ARIA tree builder |
| [`crates/anycu-platform`](crates/anycu-platform) | `DesktopBackend` / `IsolatedWorkspaceProvider` + macOS (`SCStream`/`AX`/`Vision OCR`), Windows (`WGC`/`UIA Cache`/`Media.Ocr`/`Child Sessions`/UIPI), Linux (`AT-SPI`/`X11`) |
| [`crates/anycu-script`](crates/anycu-script) | Persistent / cell `rquickjs` runtime, `anycu` async SDK (`batch`, `waitSettled`, `Playbook`), `_meta.receipts` |
| [`crates/anycu-daemon`](crates/anycu-daemon) | 4-channel `ActionRouter`, per-target serial locks, on-demand `PreviewHub`, local IPC server |
| [`crates/anycu-mcp`](crates/anycu-mcp) | Official `rmcp` MCP server (`17` tools: 15 atomic + `run_script`/`reset_script`) and self-teaching instructions |
| [`crates/anycu-ui`](crates/anycu-ui) | Tauri v2 + React non-activating floating HUD capsule, Control Panel, system tray, and permission guide |
| [`crates/anycu-macos-lock-helper`](crates/anycu-macos-lock-helper) | Optional macOS lock-screen helper crate |

</details>

<details>
<summary><b>Verification Commands</b></summary>

```bash
pnpm --dir crates/anycu-ui/frontend build
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

</details>

---

## Community & License

- Feedback, bug reports, and ideas: [GitHub Issues](https://github.com/caixy-plus/any-cu/issues) · [Releases](https://github.com/caixy-plus/any-cu/releases)
- Pull requests are welcome! Ensure `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` pass before submitting.

Licensed under the [Apache License, Version 2.0](LICENSE).
