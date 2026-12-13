# anyCu

[English](README.md) | [简体中文](README_ZH.md)

**anyCu** is a cross-platform (**macOS / Windows / Linux**) Rust + Tauri v2 **zero-hijack Computer Use runtime**, **no-extension Stealth CDP browser driver**, embedded **QuickJS automation kernel**, and **17-tool MCP server**.

Agents run full observe → ground → act → settle flows in the background without ever moving your physical mouse cursor, stealing window focus, painting fake desktop cursors, or polling in idle loops.

---

## Five Non-Negotiable Architecture Invariants

Every change is gated by workspace invariant suites ([invariants.rs](crates/anycu-core/tests/invariants.rs) and [stealth_cdp_invariants.rs](crates/anycu-browser/tests/stealth_cdp_invariants.rs)):

1. **`NO_GLOBAL_HID_INJECTION`** — Never calls global cursor/keyboard/focus hijacking APIs (`SendInput`, `SetCursorPos`, `SetForegroundWindow`, `kCGHIDEventTap`, `CGWarpMouseCursorPosition`, `CGDisplayMoveCursorToPoint`, host `xdotool`/`ydotool`).
2. **`NO_VIRTUAL_CURSOR_OVERLAY`** — Never renders fake cursors or full-screen desktop overlays; live visual feedback stays strictly inside the non-activating Tauri v2 floating HUD capsule and system tray.
3. **`GROUNDED_ACTIONS_ONLY`** — Every UI/DOM action binds to a verified `SnapshotId`, `ScreenshotId` (60s TTL), or `Semantic` / `AnchorCache` target with structured error codes.
4. **`STEALTH_FIRST_NO_EXTENSION_DEFAULT`** — Browser automation uses extensionless Stealth CDP (`chrome://inspect/#remote-debugging` or `--remote-debugging-pipe`) and hard-blocks `Runtime.enable`, `Console.enable`, `Page.bringToFront`, and `Target.activateTarget`.
5. **`ZERO_IDLE_OVERHEAD`** — Sliding 3-second capture leases tear down all streams on idle (`0 FPS` when idle or when the HUD capsule is collapsed).

---

## Key Capabilities

### Four Zero-Hijack Execution Channels
1. **DOM (`dom`)**: Extensionless Stealth CDP with isolated-world execution (`Page.createIsolatedWorld`), ARIA/DOM compaction, incremental diffs, and background tabs.
2. **Semantic Accessibility (`ax` / `uia` / `atspi`)**:
   - **macOS**: `AXUIElement` tree + `AXExtrasMenuBar` (`window_id: 0`, `"[MenuBar]"`) + local Apple Neural Engine `Vision.framework` OCR fusion (`AXOcrText`) when AX trees are sparse (e.g., Qt / Electron custom-rendered windows).
   - **Windows**: `IUIAutomationCacheRequest` single-RPC `TreeScope_Subtree` snapshots + coordinate hit-test `InvokePattern` + offline `Windows.Media.Ocr` (`OcrText`) + UIPI `TokenIntegrityLevel` / `TokenUIAccess` preflight diagnostics.
   - **Linux**: AT-SPI2 over D-Bus.
3. **Targeted Window Messages (`bg_msg`)**: Cursor-safe `CGEventPostToPid` (macOS), `PostMessageW` (Windows), and `XSendEvent` (Linux X11).
4. **Isolated Workspace (`isolated`)**: Off-screen/headless execution (`CreateDesktopW` + dedicated `SetThreadDesktop` worker / Windows `Child Sessions` PiP routing, Linux `weston --backend=headless` / `Xvfb`, macOS background session routing) that continues uninterrupted during lock screens.

### macOS window placement
Choose **后台窗口模式** from the anyCu menu bar icon. The selection persists independently of the PiP preview.

- **原位后台 (default)**: Leave windows in place during observation and actions.
- **智能收边 (smart)**: Tuck eligible background windows. Leave WeChat, foreground apps, popups and windows with overlays in place.
- **强制收边 (forced)**: Use the previous edge placement and idle restoration policy, retaining safeguards such as the full-screen exclusion.

If an action is in progress, the menu asks you to retry the mode change when it finishes. If window restoration fails, anyCu keeps the original coordinates. Check Accessibility permission, then select the same mode again to retry.

### Verified actions
- **macOS text**: `type_text` and `set_value` report `verified:true` only after reading the target field back. Key and paste delivery alone do not verify the value. Observe the field before retrying. Persistent Secure Event Input returns `secure_input_active` for keyboard actions.
- **macOS submission**: After an AX write, anyCu sends Return only if the written field has focus. On failure, `data.delivered:true` means the write was acknowledged, while `data.delivery_unknown:true` means no reply was received. If `data.value_verified:true` and `data.submitted:false`, the text was verified but Return was withheld. Use `observe_after:true` before retrying.
- **macOS**: `anycu.check({target, role:"checkbox", name, checked:true})` sets a known state without toggling it twice. For MCP use `click` with `checked`. Inspect `verified` and `data.pending` before retrying. Add `observe_after:true, settle:"stable", timeout_ms:1500` to also wait for UI changes.
- **Windows**: After opening a menu, observe the owner window again. Clicks, scrolling and drags use popup regions from that screenshot, including in local isolated desktops. Use pixels inside the image and avoid transparent popup edges. If the popup changes, take a fresh screenshot.
- **Browser**: `browser_tab` returns `target` directly on `open` and `attach`. For `goto` and `reload`, `wait_for_settle:true` waits for network and DOM quiet. Check `data.settled` and `data.timed_out`; use `wait_for` for a specific element.

### Low-Latency Perception & Multi-Level Grounding (`S1–S3` & `W1–W3`)
- **3-Second Sliding Burst Frame Pool**: macOS `SCStream` (`burst_stream.rs`) and Windows `Windows.Graphics.Capture` D3D11 (`wgc.rs`) with `fast_jpeg` (1280px JPEG Q80) and `16×16` luminance `GridSignature` dirty-ROI detection (`dirty_roi_norm`).
- **L0 Layout Anchor Hot Cache (`AnchorCache`)**: 256-entry LRU keyed by `(app_id, 32px_bucket, query)` with live `8×8` local patch Hamming-distance verification.
- **Set-of-Mark (`som: true`)**: Pure-Rust `[N]` numbered bounding boxes mapped directly to `ref=eN`.
- **Reactive Settle Barrier & Playbooks (`anycu-script`)**: Embedded `rquickjs` sandbox with `anycu.waitSettled`, speculative `anycu.batch` (auto re-observe + circuit break), and parameterized `savePlaybook` / `runPlaybook` JSON workflows.

---

## Workspace Crates

| Crate / App | Responsibility |
|---|---|
| [`apps/anycu`](apps/anycu) | Unified binary (`anycu`, `anycu mcp`, `anycu daemon`, `anycu doctor`, `anycu install-mcp`, `anycu lock-helper`) |
| [`crates/anycu-core`](crates/anycu-core) | Pure domain types, compact tree/diff engine, snapshot store, policy, `vision_hash`, `anchor_cache`, `som`, `playbook` |
| [`crates/anycu-browser`](crates/anycu-browser) | Extensionless Stealth CDP client (Pipe + WebSocket), browser binary discovery, ARIA tree builder |
| [`crates/anycu-platform`](crates/anycu-platform) | `DesktopBackend` / `IsolatedWorkspaceProvider` + macOS (`SCStream`/`AX`/`Vision OCR`), Windows (`WGC`/`UIA Cache`/`Media.Ocr`/`Child Sessions`/UIPI), Linux (`AT-SPI`/`X11`) |
| [`crates/anycu-script`](crates/anycu-script) | Persistent / cell `rquickjs` runtime, `anycu` async SDK (`batch`, `waitSettled`, `Playbook`), `_meta.receipts` |
| [`crates/anycu-daemon`](crates/anycu-daemon) | 4-channel `ActionRouter`, per-target serial locks, on-demand `PreviewHub`, local IPC server |
| [`crates/anycu-mcp`](crates/anycu-mcp) | Official `rmcp` MCP server (`17` tools: 15 atomic + `run_script`/`reset_script`) and self-teaching `instructions` |
| [`crates/anycu-ui`](crates/anycu-ui) | Tauri v2 + React non-activating floating HUD capsule, Control Panel, system tray, and permission guide |
| [`crates/anycu-macos-lock-helper`](crates/anycu-macos-lock-helper) | Optional unprivileged/privileged macOS lock-screen helper crate |

---

## Quick Start

### Prerequisites
- **Rust** `1.90.0+` (`cargo`)
- **Node.js** `22+` and **pnpm** `10+`
- **Linux additional packages**: `libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev libsoup-3.0-dev libx11-dev libxcb1-dev libssl-dev pkg-config`

### Build & Run
```bash
# 1. Build Tauri frontend bundle
pnpm --dir crates/anycu-ui/frontend install --frozen-lockfile
pnpm --dir crates/anycu-ui/frontend build

# 2. Build Release binary
cargo build --release -p anycu

# 3. Inspect system permissions, browsers, and diagnostics
./target/release/anycu doctor

# 4. Launch Tauri tray + floating HUD + local daemon (add --background to hide dashboard window)
./target/release/anycu --background
```

### MCP Client Configuration
Generate ready-to-paste MCP server configuration for Claude Code, Cursor, Codex, Antigravity, or OpenCode:
```bash
./target/release/anycu install-mcp --client claude
./target/release/anycu install-mcp --client codex
./target/release/anycu install-mcp --client cursor
./target/release/anycu install-mcp --client antigravity
./target/release/anycu install-mcp --client opencode
```

---

## Verification

```bash
pnpm --dir crates/anycu-ui/frontend build
cargo check --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

---

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
