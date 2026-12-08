export type DashboardTab = "overview" | "permissions" | "targets" | "mcp";
export type TargetFilter = "all" | "browser" | "desktop";

export type PermissionKind =
  | "accessibility"
  | "screen_recording"
  | "chrome_remote_debugging";

export type ChannelKind = "dom" | "ax" | "uia" | "at_spi" | "bg_msg" | "isolated";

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
    };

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

export interface McpClientInfo {
  id: string;
  label: string;
  hint_path: string;
  installed: boolean;
  snippet: string;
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
  exe_path: string;
  ipc_socket: string;
  paused: boolean;
  privacy_curtain: boolean;
  hud_state: HudStateKind;
  summary: string;
  permissions: SystemPermissionsReport;
  browsers: DetectedBrowserSummary[];
  mcp_clients: McpClientInfo[];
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
}

export interface PreviewFramePayload {
  target: TargetId;
  width: number;
  height: number;
  png_base64: string;
  highlight_norm: Rect | null;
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
  return `workspace:${t.workspace_id}:${t.window_id}`;
}
