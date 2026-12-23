export type DashboardTab = "overview" | "permissions" | "targets" | "mcp";
export type TargetFilter = "all" | "browser" | "desktop" | "mobile";

export type PermissionKind =
  | "accessibility"
  | "screen_recording"
  | "chrome_remote_debugging";

export type ChannelKind =
  | "dom"
  | "ax"
  | "uia"
  | "at_spi"
  | "bg_msg"
  | "isolated"
  | "adb"
  | "mobile";

export type MobilePlatform = "android" | "ios";
export type MobileDeviceType = "emulator" | "simulator" | "real";
export type EmulatorKind =
  | "android_studio_avd"
  | "mumu"
  | "ld_player"
  | "blue_stacks"
  | "nox"
  | "genymotion"
  | "scrcpy"
  | "wsa"
  | "ios_simulator"
  | "unknown";

export type McpClientId =
  | "antigravity"
  | "claude"
  | "cursor"
  | "codex"
  | "opencode";

export type HudStateKind =
  | "idle"
  | "active_desktop"
  | "active_browser"
  | "permission_alert"
  | "paused";

export interface Rect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export type TargetId =
  | {
      kind: "desktop_window";
      app_id: string;
      pid: number;
      window_id: number;
    }
  | {
      kind: "browser_tab";
      browser_id: string;
      tab_id: string;
    }
  | {
      kind: "workspace_window";
      workspace_id: string;
      window_id: number;
    }
  | {
      kind: "mobile_device";
      device_id: string;
      platform: MobilePlatform;
    };

export interface LinkedEmulatorWindow {
  window_target: TargetId;
  emulator_kind: EmulatorKind;
  window_bounds: Rect;
  viewport_rect: Rect;
  calibrated: boolean;
}

export interface MobileDeviceInfo {
  device_id: string;
  name: string;
  platform: MobilePlatform;
  device_type: MobileDeviceType;
  os_version: string;
  state: string;
  screen_size: [number, number] | null;
  linked_window: LinkedEmulatorWindow | null;
}

export interface OfflineEmulatorProfile {
  name: string;
  platform: MobilePlatform;
  emulator_kind: EmulatorKind;
}

export interface MobileEnvironmentStatus {
  adb_path: string | null;
  emulator_path: string | null;
  simctl_available: boolean;
  devices: MobileDeviceInfo[];
  offline_emulators: OfflineEmulatorProfile[];
}

export interface MobileUiActionResult {
  ok: boolean;
  detail: string;
  targets: TargetSummary[];
  mobile: MobileEnvironmentStatus;
}

export interface TargetSummary {
  target: TargetId;
  label: string;
  title: string;
  channel: ChannelKind;
  url: string | null;
  bounds: Rect | null;
  is_minimized: boolean;
}

export interface PermissionStatus {
  kind: PermissionKind;
  granted: boolean;
  detail: string;
  settings_uri: string | null;
  inherited_from?: string | null;
  evidence?: string | null;
}

export interface SystemPermissionsReport {
  items: PermissionStatus[];
}

export interface DetectedBrowserSummary {
  name: string;
  executable: string;
  native_ws_endpoint: string | null;
}

export interface RecentActionRow {
  channel: ChannelKind | null;
  summary: string;
  elapsed_ms: number | null;
}

export interface HudSnapshot {
  state: HudStateKind;
  paused: boolean;
  expanded: boolean;
  target_label: string | null;
  active_channel: ChannelKind | null;
  summary: string;
  elapsed_ms: number | null;
  missing_permission: PermissionKind | null;
  highlight_norm: Rect | null;
  recent_rows: RecentActionRow[];
}

export interface BootstrapState {
  is_macos: boolean;
  current_version: string;
  exe_path: string;
  ipc_socket: string;
  paused: boolean;
  privacy_curtain: boolean;
  hud_state: HudStateKind;
  summary: string;
  permissions: SystemPermissionsReport;
  browsers: DetectedBrowserSummary[];
  mobile: MobileEnvironmentStatus;
  mcp_config_json: string;
  hud: HudSnapshot;
}

export interface ProbeResultPayload {
  kind: PermissionKind;
  ok: boolean;
  detail: string;
}

export interface BrowserActionResult {
  ok: boolean;
  detail: string;
  targets: TargetSummary[];
  browsers: DetectedBrowserSummary[];
}

export interface TargetsPayload {
  targets: TargetSummary[];
  browsers: DetectedBrowserSummary[];
  mobile: MobileEnvironmentStatus;
}

export interface PreviewFramePayload {
  target: TargetId;
  width: number;
  height: number;
  png_base64: string;
  highlight_norm: Rect | null;
}

export interface UpdateCheckResult {
  current_version: string;
  latest_version: string;
  update_available: boolean;
  release_url: string;
  release_notes: string;
  published_at: string | null;
  asset_name: string | null;
  asset_url: string | null;
  asset_size: number | null;
  checksums_url: string | null;
  expected_sha256: string | null;
}

export interface UpdateApplyResult {
  updated: boolean;
  from_version: string;
  to_version: string;
  installed_path: string | null;
  restart_required: boolean;
  message: string;
}

export function channelBadge(channel: ChannelKind | null | undefined): string {
  switch (channel) {
    case "dom":
      return "DOM";
    case "ax":
      return "AX";
    case "uia":
      return "UIA";
    case "at_spi":
      return "AT-SPI";
    case "bg_msg":
      return "MSG";
    case "isolated":
      return "ISO";
    case "adb":
      return "ADB";
    case "mobile":
      return "MOBILE";
    default:
      return "ZERO";
  }
}

export function permissionDisplayName(kind: PermissionKind): string {
  switch (kind) {
    case "accessibility":
      return "辅助功能 (Accessibility)";
    case "screen_recording":
      return "录屏与系统录音 (Screen Recording)";
    case "chrome_remote_debugging":
      return "Chrome 原生调试连接";
  }
}

export function targetKey(t: TargetId): string {
  if (t.kind === "desktop_window") {
    return `desktop:${t.app_id}:${t.pid}:${t.window_id}`;
  }
  if (t.kind === "browser_tab") {
    return `browser:${t.browser_id}:${t.tab_id}`;
  }
  if (t.kind === "mobile_device") {
    return `mobile:${t.platform}:${t.device_id}`;
  }
  return `workspace:${t.workspace_id}:${t.window_id}`;
}
