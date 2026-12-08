pub const MCP_INSTRUCTIONS: &str = r#"anyCu is a zero-hijack, cross-platform Computer Use & Stealth DOM runtime.
It NEVER moves the user's physical mouse cursor or steals window focus.

Core workflow:
1. Discover: Call `list_targets` to find desktop windows (`DesktopWindow`), browser tabs (`BrowserTab`), or isolated workspaces (`WorkspaceWindow`). For web tasks, prefer `BrowserTab` (uses extensionless Stealth CDP in the background without triggering `Runtime.enable` leaks). Use `browser_tab({ sub_action: "open", url })` to open a background tab.
2. Observe (Ground): Call `observe({ target, mode: "tree" | "image" | "full" })` before acting. It returns a compact/diff UI tree (`[ref=eN]`), `snapshot_id` (60s TTL), and/or `screenshot_id`. Pass `fast_jpeg: true` for 1280px JPEG Q80 (~45KB, 1-3ms burst warm frames + `dirty_roi_norm`), `som: true` for numbered `[N]` Set-of-Mark annotations matching `ref=eN`, and `include_ocr` (`true`/`false`/auto) for local Apple Neural Engine / WinRT OCR fusion (`AXOcrText`) on sparse custom-rendered apps like WeChat Qt.
3. Act with Grounding: Pass `ref` + `snapshot_id` (preferred), `x` + `y` + `screenshot_id`, or `Semantic` (`role`/`name`/`label`/`placeholder` or `selector`) to `click`, `type_text`, `set_value`, `paste`, `press_key`, `scroll`, `select`, or `drag`. Stale IDs are rejected safely. Semantic lookups hit a 1-2ms L0 layout anchor cache (verified via 8x8 local patch fingerprint).
4. Batch Fast with `run_script`: For multi-step predictable flows, prefer `run_script` (embedded QuickJS with `await anycu.*` SDK including `waitSettled`, `batch`, `savePlaybook`, `runPlaybook`, `sleep`, `findNodes`, `waitFor`, `isScreenLocked`, `waitUntilUnlocked`, and automatic `_meta.receipts`) to finish observe->act->verify in a single round-trip with adaptive settling instead of fixed `sleep(...)`.
5. Lock-Screen & Continuity: Browser (`BrowserTab` Stealth CDP) and isolated workspaces run uninterrupted even while the screen is locked. Desktop `observe(mode: "full")` gracefully degrades to `AX` semantic trees (`screen_locked: true`, Mach IPC `AXPress`/`AXSetValue` active); pixel-only waits can suspend safely via `await anycu.waitUntilUnlocked()`.
6. Honest Diagnostics: If a host window rejects background delivery (`background_delivery_unsupported`), hits `secure_input_active`, or misses OS permission (`permission_required`), never retry blindly—read `anycu://guide` or suggest `workspace` / permission grant."#;

pub const MCP_GUIDE_MARKDOWN: &str = r#"# anyCu Agent Guide

## 1. Zero-Hijack Execution Model
- `anyCu` executes across 4 background channels in priority order:
  1. **DOM (`dom`)**: Extensionless Stealth CDP (never calls `Runtime.enable`, `Console.enable`, `Page.bringToFront`, or `Target.activateTarget`).
  2. **Semantic Accessibility (`ax` / `uia` / `atspi`)**: Direct OS accessibility element actions (`AXPress`, `AXSetValue`, etc.).
  3. **Targeted Window Messages (`bg_msg`)**: Background PID/HWND/X11 window delivery without moving the physical cursor.
  4. **Isolated Workspace (`isolated`)**: Off-screen/headless compositor workspace (`workspace` tool: Windows `CreateDesktopW`, Linux `Weston`/`Xvfb`, macOS isolated background sessions) with full `observe`/`click`/`type_text`/`set_value` routing on `WorkspaceWindow` targets even when host screen is locked.
- Every receipt reports `cursor_moved: false` and `foreground_changed: false`.
- Optional macOS L3 system lock-screen plugin status can be inspected with `anycu lock-helper status` (unprivileged L1/L2 already work out of the box).

## 2. Atomic Tools (15) + Script Kernel (2)
- `list_targets`: Lists running apps, desktop windows, browser tabs, and workspaces.
- `launch_app`: Launches an app in the background (or inside an isolated workspace with `isolated: true`).
- `observe`: Captures tree (`compact`/`interactive` + incremental diff + pagination) and/or occlusion-safe screenshot (`rect` crop supported). Supports `fast_jpeg` (3s sliding burst frame pool + JPEG Q80 + 16x16 `dirty_roi_norm`), `som` (numbered Set-of-Mark `[N]` screenshot boxes), and `include_ocr` (automatic ANE/WinRT OCR `AXOcrText` tree injection when native accessibility nodes `< 6`). Includes macOS `AXExtrasMenuBar` (`window_id: 0`, `"[MenuBar]"`) for menu bar utilities. On screen lock, `mode: "full"` gracefully degrades to AX tree (`screen_locked: true`).
- `click` / `type_text` / `set_value` / `paste` / `press_key` / `scroll` / `select` / `drag`: Grounded actions requiring fresh `snapshot_id`, `screenshot_id`, or desktop/browser `Semantic` locators (`role`, `name`, `label`, `placeholder`, `css`). Desktop `Semantic` lookups automatically warm the L0 256-entry anchor cache (verified via 8x8 patch fingerprint). `paste` supports `format: "files"` with JSON array or newline-separated local file paths.
- `browser_tab`: Background tab management (`open`, `attach`, `goto`, `back`, `forward`, `reload`, `close`, `wait_for`, `handle_dialog`, `upload_file`). Runs uninterrupted on lock screen.
- `browser_eval`: Runs JS inside an isolated world (`Page.createIsolatedWorld`), safe against `Runtime.enable` bot checks.
- `workspace`: Manages isolated background workspaces (`list`, `create`, `launch`, `stop`).
- `service_info`: Inspects OS capabilities, permissions, and connected browsers.
- `run_script` / `reset_script`: Embedded QuickJS sandbox exposing global `anycu` async SDK (`anycu.listTargets`, `anycu.observe`, `anycu.click`, `anycu.typeText`, `anycu.setValue`, `anycu.paste`, `anycu.pressKey`, `anycu.scroll`, `anycu.select`, `anycu.drag`, `anycu.browserTab`, `anycu.browserEval`, `anycu.waitSettled`, `anycu.batch`, `anycu.savePlaybook`, `anycu.runPlaybook`, `anycu.sleep`, `anycu.findNodes`, `anycu.waitFor`, `anycu.isScreenLocked`, `anycu.waitUntilUnlocked`, `anycu.showImage`, `anycu.help`).
"#;
