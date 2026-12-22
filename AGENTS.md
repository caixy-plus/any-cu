# AGENTS.md — anyCu Project Guide

anyCu is a cross-platform (Windows / macOS / Linux) Rust + Tauri zero-hijack Computer Use runtime, stealth no-extension browser driver, and dual-track MCP server.

## Five Non-Negotiable Architecture Invariants

1. **`NO_GLOBAL_HID_INJECTION`**: Never call global input/focus hijacking APIs (`SendInput`, `SetCursorPos`, `SetForegroundWindow`, `kCGHIDEventTap`, `CGWarpMouseCursorPosition`, `CGDisplayMoveCursorToPoint`, host `xdotool`/`ydotool`). Enforced by `crates/anycu-core/tests/invariants.rs`.
2. **`NO_VIRTUAL_CURSOR_OVERLAY`**: Never paint a fake/shadow cursor or full-screen overlay on the user's desktop. Visual feedback stays strictly inside the non-activating Tauri v2 floating HUD preview and system tray.
3. **`GROUNDED_ACTIONS_ONLY`**: Every UI/DOM action must reference a fresh `SnapshotId` or `ScreenshotId` (60s TTL); stale or mismatched IDs are rejected with structured errors.
4. **`STEALTH_FIRST_NO_EXTENSION_DEFAULT`**: Browser automation defaults to extensionless Stealth CDP (`chrome://inspect/#remote-debugging` or `--remote-debugging-pipe`). Protocol layer hard-blocks `Runtime.enable`, `Console.enable`, `Page.bringToFront`, and `Target.activateTarget`.
5. **`ZERO_IDLE_OVERHEAD`**: When idle or when the HUD capsule is collapsed, run zero capture/polling loops (0 FPS).

## Module Boundaries (Strict Acyclic DAG)

- `crates/anycu-core`: Pure domain types, compact UI tree & diff engine, snapshot store, policy, permission handoff flow, IPC/receipt contracts. Zero OS/UI dependencies.
- `crates/anycu-browser`: Cross-platform extensionless Stealth CDP client (Pipe + WebSocket), browser binary discovery, ARIA/DOM tree builder, isolated-world eval, humanized background input.
- `crates/anycu-platform`: `DesktopBackend` & `IsolatedWorkspaceProvider` traits + macOS (`ScreenCaptureKit`, `AXUIElement`, `CGEventPostToPid`, optional `SkyLight`, `NSPasteboard` guard), Windows, and Linux implementations.
- `crates/anycu-script`: Embedded `rquickjs` persistent/cell JS kernel with `anycu` async SDK and `_meta.receipts` auditing.
- `crates/anycu-daemon`: 4-channel `ActionRouter`, per-target serial action locks, on-demand `PreviewHub`, local IPC server.
- `crates/anycu-mcp`: Official `rmcp` server exposing self-teaching `instructions`, 15 atomic tools + `run_script`/`reset_script`, resources, and auto-launching stdio proxy.
  - `MCP_INSTRUCTIONS` in `crates/anycu-mcp/src/instructions.rs` must stay strictly `<= 1000` characters (enforced by `crates/anycu-mcp/tests/mcp_integration.rs`) to prevent MCP host truncation; place full references and non-exhaustive app quirks in `MCP_GUIDE_MARKDOWN` (`anycu://guide`).
- `crates/anycu-ui`: Tauri v2 + React non-activating floating HUD, system tray, and macOS native permission guide.
- `apps/anycu`: Unified binary (`anycu`, `anycu mcp`, `anycu daemon`, `anycu doctor`, `anycu install-mcp`).

## Desktop Interaction

- Keep windows in place by default on observation and action. macOS smart/forced tucking is opt-in and independent of PiP. A successful text dispatch alone is not proof of the new field value.

## Build & Verification Commands

- Check all targets: `cargo check --workspace --all-targets`
- Run workspace unit & invariant tests: `cargo test --workspace`
- Lint: `cargo clippy --workspace --all-targets -- -D warnings`
- Diagnostics: `cargo run -p anycu -- doctor`
- Local install & daemon reload (local-first, required after code changes and before remote release waits):
  - Always update the local install **first**—rebuild, update the installed app, and reload the daemon before handoff or waiting on remote GitHub CI/Release—so local MCP clients run the latest build immediately.
  - On macOS, run `./scripts/install-macos-app.sh` (pass `--build-ui` when UI
    assets or version manifests changed) to sync `target/release/anycu`,
    Developer ID sign (`--options runtime --timestamp`), Apple notarize
    (`xcrun notarytool`), staple (`xcrun stapler`), verify (`spctl --assess`),
    and restart the background daemon.
  - macOS TCC preservation invariant: local installs and GitHub Releases must
    use the same Apple Developer ID Application certificate (`com.anycu.app`)
    and fail closed instead of falling back to unsigned or ad-hoc builds;
    in-app updates must swap the whole `.app` bundle from a verified signed
    `.dmg` matching the installed `TeamIdentifier` (never overwrite
    `Contents/MacOS/anycu` in place), and daemon relaunch/auto-launch must go
    through the signed `.app` bundle via LaunchServices (`open`).
