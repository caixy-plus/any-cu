import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  BootstrapState,
  BrowserActionResult,
  DashboardTab,
  HudSnapshot,
  PermissionKind,
  PreviewFramePayload,
  ProbeResultPayload,
  SystemPermissionsReport,
  TargetId,
  TargetsPayload,
  UpdateApplyResult,
  UpdateCheckResult,
} from "./types";

function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export async function getBootstrapState(): Promise<BootstrapState> {
  if (!isTauriRuntime()) {
    return {
      is_macos: true,
      current_version: "0.2.4",
      exe_path: "/usr/local/bin/anycu",
      ipc_socket: "~/.anycu/anycu.sock",
      paused: false,
      privacy_curtain: false,
      hud_state: "idle",
      summary: "空闲待命中 · 零抢占",
      permissions: { items: [] },
      browsers: [],
      mcp_config_json: JSON.stringify(
        {
          mcpServers: {
            anycu: {
              command: "/Applications/anyCu.app/Contents/MacOS/anycu",
              args: ["mcp"],
            },
          },
        },
        null,
        2
      ),
      hud: {
        state: "idle",
        paused: false,
        expanded: false,
        target_label: null,
        active_channel: null,
        summary: "空闲待命中 · 零抢占",
        elapsed_ms: null,
        missing_permission: null,
        highlight_norm: null,
        recent_rows: [],
      },
    };
  }
  return invoke<BootstrapState>("get_bootstrap_state");
}

export async function refreshTargets(): Promise<TargetsPayload> {
  return invoke<TargetsPayload>("refresh_targets");
}

export async function recheckPermissions(): Promise<{
  permissions: SystemPermissionsReport;
  browsers: TargetsPayload["browsers"];
}> {
  return invoke("recheck_permissions");
}

export async function probePermission(kind: PermissionKind): Promise<ProbeResultPayload> {
  return invoke<ProbeResultPayload>("probe_permission", { kind });
}

export async function probeAllPermissions(): Promise<ProbeResultPayload[]> {
  return invoke<ProbeResultPayload[]>("probe_all_permissions");
}

export async function connectNativeBrowser(): Promise<BrowserActionResult> {
  return invoke<BrowserActionResult>("connect_native_browser");
}

export async function launchStealthBrowser(): Promise<BrowserActionResult> {
  return invoke<BrowserActionResult>("launch_stealth_browser");
}

export async function openPermissionSettings(kind: PermissionKind): Promise<void> {
  await invoke("open_permission_settings", { kind });
}

export async function openPermissionGuide(kind: PermissionKind): Promise<void> {
  await invoke("open_permission_guide", { kind });
}

export async function requestPermission(
  kind: PermissionKind,
  resetStale?: boolean
): Promise<{
  permissions: SystemPermissionsReport;
  browsers: TargetsPayload["browsers"];
}> {
  return invoke("request_permission", { kind, resetStale: Boolean(resetStale) });
}

export async function revealAppInFinder(): Promise<void> {
  await invoke("reveal_app_in_finder");
}

export async function triggerHudPermissionGuide(kind: PermissionKind): Promise<void> {
  await invoke("trigger_hud_permission_guide", { kind });
}

export async function togglePause(): Promise<boolean> {
  return invoke<boolean>("toggle_pause");
}

export async function emergencyStop(): Promise<void> {
  await invoke("emergency_stop");
}

export async function copyText(text: string): Promise<void> {
  if (isTauriRuntime()) {
    try {
      await invoke("copy_text", { text });
      return;
    } catch (err) {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(text);
        return;
      }
      throw err;
    }
  }
  if (navigator.clipboard?.writeText) {
    await navigator.clipboard.writeText(text);
    return;
  }
  throw new Error("Clipboard API unavailable in this environment");
}

export async function previewTarget(target: TargetId): Promise<void> {
  await invoke("preview_target", { target });
}

export async function setHudExpanded(expanded: boolean): Promise<boolean> {
  return invoke<boolean>("set_hud_expanded", { expanded });
}

export async function openDashboard(tab?: DashboardTab): Promise<void> {
  await invoke("open_dashboard", { tab: tab ?? null });
}

export async function hideDashboard(): Promise<void> {
  await invoke("hide_dashboard");
}

export async function setPrivacyCurtain(enabled: boolean): Promise<boolean> {
  return invoke<boolean>("set_privacy_curtain", { enabled });
}

export async function triggerCurtainRelock(): Promise<void> {
  await invoke("trigger_curtain_relock");
}

export async function checkForUpdates(): Promise<UpdateCheckResult> {
  if (!isTauriRuntime()) {
    return {
      current_version: "0.2.4",
      latest_version: "0.2.4",
      update_available: false,
      release_url: "https://github.com/caixy-plus/any-cu/releases",
      release_notes: "",
      published_at: null,
      asset_name: null,
      asset_url: null,
      asset_size: null,
      checksums_url: null,
      expected_sha256: null,
    };
  }
  return invoke<UpdateCheckResult>("check_for_updates");
}

export async function installUpdate(): Promise<UpdateApplyResult> {
  return invoke<UpdateApplyResult>("install_update");
}

export async function restartApp(): Promise<void> {
  await invoke("restart_app");
}

export async function listenEvent<T>(
  name: string,
  handler: (payload: T) => void
): Promise<UnlistenFn> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  return listen<T>(name, (ev) => handler(ev.payload));
}

export type { HudSnapshot, PreviewFramePayload, UpdateApplyResult, UpdateCheckResult };
