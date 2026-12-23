import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  checkForUpdates,
  connectMobileAdb,
  connectNativeBrowser,
  copyText,
  disconnectMobileDevice,
  EMPTY_MOBILE_ENV,
  emergencyStop,
  getBootstrapState,
  hideDashboard,
  installUpdate,
  launchMobileEmulator,
  launchStealthBrowser,
  listenEvent,
  openPermissionGuide,
  openPermissionSettings,
  previewTarget,
  probeAllPermissions,
  probePermission,
  recheckPermissions,
  refreshTargets,
  requestPermission,
  restartApp,
  setPrivacyCurtain,
  togglePause,
  type HudSnapshot,
  type UpdateApplyResult,
  type UpdateCheckResult,
} from "../api";
import type {
  BrowserActionResult,
  DashboardTab,
  DetectedBrowserSummary,
  MobileEnvironmentStatus,
  MobilePlatform,
  MobileUiActionResult,
  PermissionKind,
  ProbeResultPayload,
  RecentActionRow,
  SystemPermissionsReport,
  TargetFilter,
  TargetId,
  TargetSummary,
} from "../types";
import { McpTab } from "./McpTab";
import { OverviewTab } from "./OverviewTab";
import { PermissionsTab } from "./PermissionsTab";
import { TargetsTab } from "./TargetsTab";

const TABS: { id: DashboardTab; label: string; idx: number }[] = [
  { id: "overview", label: "概览", idx: 0 },
  { id: "permissions", label: "权限", idx: 1 },
  { id: "targets", label: "目标", idx: 2 },
  { id: "mcp", label: "MCP", idx: 3 },
];

export function DashboardApp({
  initialTab,
}: {
  initialTab: DashboardTab;
}) {
  const [activeTab, setActiveTab] = useState<DashboardTab>(initialTab);
  const [tabSlideClass, setTabSlideClass] = useState("");
  const [isMacOs, setIsMacOs] = useState(true);
  const [currentVersion, setCurrentVersion] = useState("0.2.4");
  const [exePath, setExePath] = useState("anycu");
  const [updateInfo, setUpdateInfo] = useState<UpdateCheckResult | null>(null);
  const [checkingUpdate, setCheckingUpdate] = useState(false);
  const [installingUpdate, setInstallingUpdate] = useState(false);
  const [updateResult, setUpdateResult] = useState<UpdateApplyResult | null>(null);
  const [updateError, setUpdateError] = useState<string | null>(null);
  const [ipcSocket, setIpcSocket] = useState("~/.anycu/anycu.sock");
  const [paused, setPaused] = useState(false);
  const [privacyCurtainActive, setPrivacyCurtainActive] = useState(false);
  const [hudState, setHudState] = useState("idle");
  const [permissions, setPermissions] = useState<SystemPermissionsReport>({
    items: [],
  });
  const [probeResults, setProbeResults] = useState<
    Partial<Record<PermissionKind, ProbeResultPayload>>
  >({});
  const [probing, setProbing] = useState(false);
  const [browsers, setBrowsers] = useState<DetectedBrowserSummary[]>([]);
  const [mobile, setMobile] = useState<MobileEnvironmentStatus>(EMPTY_MOBILE_ENV);
  const [busyMobile, setBusyMobile] = useState(false);
  const [targets, setTargets] = useState<TargetSummary[]>([]);
  const [loadingTargets, setLoadingTargets] = useState(false);
  const [targetFilter, setTargetFilter] = useState<TargetFilter>("all");
  const [mcpConfigJson, setMcpConfigJson] = useState("");
  const [recentRows, setRecentRows] = useState<RecentActionRow[]>([]);
  const [notice, setNotice] = useState<{
    text: string;
    exiting: boolean;
    id: number;
  } | null>(null);
  const noticeTimerRef = useRef<number[]>([]);

  const showNotice = useCallback((text: string) => {
    noticeTimerRef.current.forEach((t) => window.clearTimeout(t));
    const id = Date.now();
    setNotice({ text, exiting: false, id });
    const t1 = window.setTimeout(() => {
      setNotice((prev) => (prev && prev.id === id ? { ...prev, exiting: true } : prev));
    }, 3000);
    const t2 = window.setTimeout(() => {
      setNotice((prev) => (prev && prev.id === id ? null : prev));
    }, 3250);
    noticeTimerRef.current = [t1, t2];
  }, []);

  const switchTab = useCallback((next: DashboardTab) => {
    setActiveTab((prev) => {
      if (prev === next) return prev;
      const prevIdx = TABS.find((t) => t.id === prev)?.idx ?? 0;
      const nextIdx = TABS.find((t) => t.id === next)?.idx ?? 0;
      setTabSlideClass(nextIdx > prevIdx ? "anim-tab-right" : "anim-tab-left");
      return next;
    });
    setNotice(null);
    if (next === "permissions") {
      recheckPermissions()
        .then((res) => {
          setPermissions(res.permissions);
          setBrowsers(res.browsers);
        })
        .catch(() => {});
    }
  }, []);

  const handleRefreshTargets = useCallback(() => {
    setLoadingTargets(true);
    refreshTargets()
      .then((res) => {
        setTargets(res.targets);
        setBrowsers(res.browsers);
        setMobile(res.mobile);
      })
      .catch(() => {})
      .finally(() => setLoadingTargets(false));
  }, []);

  const handleCheckUpdates = useCallback(
    (manual = true) => {
      setCheckingUpdate(true);
      setUpdateError(null);
      checkForUpdates()
        .then((res) => {
          setUpdateInfo(res);
          if (manual) {
            showNotice(
              res.update_available
                ? `发现新版本 v${res.latest_version}`
                : `当前已是最新版本 v${res.current_version}`
            );
          }
        })
        .catch((err) => {
          const msg = err instanceof Error ? err.message : String(err);
          if (manual) {
            setUpdateError(msg);
            showNotice(`检查更新失败: ${msg}`);
          }
        })
        .finally(() => setCheckingUpdate(false));
    },
    [showNotice]
  );

  const handleInstallUpdate = useCallback(() => {
    setInstallingUpdate(true);
    setUpdateError(null);
    installUpdate()
      .then((res) => {
        setUpdateResult(res);
        showNotice(res.updated ? `已更新至 v${res.to_version}，点击重启生效` : res.message);
      })
      .catch((err) => {
        const msg = err instanceof Error ? err.message : String(err);
        setUpdateError(msg);
        showNotice(`更新失败: ${msg}`);
      })
      .finally(() => setInstallingUpdate(false));
  }, [showNotice]);

  const handleRestartApp = useCallback(() => {
    restartApp().catch((err) => {
      const msg = err instanceof Error ? err.message : String(err);
      showNotice(`重启失败: ${msg}`);
    });
  }, [showNotice]);

  useEffect(() => {
    let mounted = true;
    getBootstrapState()
      .then((boot) => {
        if (!mounted) return;
        setIsMacOs(boot.is_macos);
        setCurrentVersion(boot.current_version);
        setExePath(boot.exe_path);
        setIpcSocket(boot.ipc_socket);
        setPaused(boot.paused);
        setPrivacyCurtainActive(Boolean(boot.privacy_curtain));
        setHudState(boot.hud_state);
        setPermissions(boot.permissions);
        setBrowsers(boot.browsers);
        setMobile(boot.mobile ?? EMPTY_MOBILE_ENV);
        setMcpConfigJson(boot.mcp_config_json);
        setRecentRows(boot.hud.recent_rows ?? []);
      })
      .catch(() => {});

    handleRefreshTargets();
    handleCheckUpdates(false);

    let disposed = false;
    const unlisteners: (() => void)[] = [];
    const registerUnlisten = (fn: () => void) => {
      if (disposed) fn();
      else unlisteners.push(fn);
    };

    listenEvent<HudSnapshot>("anycu://hud-status", (payload) => {
      setPaused(payload.paused);
      setHudState(payload.state);
      setRecentRows(payload.recent_rows ?? []);
    }).then(registerUnlisten);

    listenEvent<SystemPermissionsReport>("anycu://permissions-updated", (rep) => {
      setPermissions(rep);
    }).then(registerUnlisten);

    listenEvent<boolean>("anycu://privacy-curtain", (enabled) => {
      setPrivacyCurtainActive(Boolean(enabled));
    }).then(registerUnlisten);

    listenEvent<DashboardTab | null>("anycu://select-tab", (tab) => {
      if (tab) {
        switchTab(tab);
      }
    }).then(registerUnlisten);

    listenEvent<unknown>("anycu://trigger-update-check", () => {
      handleCheckUpdates(true);
    }).then(registerUnlisten);

    return () => {
      mounted = false;
      disposed = true;
      unlisteners.forEach((fn) => fn());
      noticeTimerRef.current.forEach((t) => window.clearTimeout(t));
    };
  }, [handleCheckUpdates, handleRefreshTargets, switchTab]);

  const filteredTargets = useMemo(() => {
    return targets.filter((t) => {
      if (targetFilter === "browser") return t.target.kind === "browser_tab";
      if (targetFilter === "desktop") return t.target.kind === "desktop_window";
      if (targetFilter === "mobile") return t.target.kind === "mobile_device";
      return true;
    });
  }, [targets, targetFilter]);

  const handleRecheck = useCallback(() => {
    recheckPermissions()
      .then((res) => {
        setPermissions(res.permissions);
        setBrowsers(res.browsers);
      })
      .catch(() => {});
  }, []);

  const handleProbeAll = useCallback(() => {
    setProbing(true);
    probeAllPermissions()
      .then((list) => {
        setProbeResults((prev) => {
          const next = { ...prev };
          for (const item of list) {
            next[item.kind] = item;
          }
          return next;
        });
      })
      .catch(() => {})
      .finally(() => setProbing(false));
  }, []);

  const handleProbeOne = useCallback((kind: PermissionKind) => {
    setProbing(true);
    probePermission(kind)
      .then((res) => {
        setProbeResults((prev) => ({ ...prev, [kind]: res }));
      })
      .catch(() => {})
      .finally(() => setProbing(false));
  }, []);

  const handleRequestPermission = useCallback(
    (kind: PermissionKind, resetStale?: boolean) => {
      requestPermission(kind, resetStale)
        .then((res) => {
          setPermissions(res.permissions);
          setBrowsers(res.browsers);
          if (!isMacOs) {
            showNotice("已刷新系统权限状态");
          } else if (kind === "accessibility") {
            showNotice(
              resetStale
                ? "已清除旧授权记录并重弹系统窗口，请允许「控制整台 Mac 和所有 App」"
                : "已调用系统授权弹窗，请允许 anyCu 控制整台 Mac 和所有 App；若未弹窗请点「重置重弹」"
            );
          } else if (kind === "screen_recording") {
            showNotice(
              "已调用录屏授权弹窗；若系统之前已拒绝而未弹窗，请点「系统设置」通过 + 添加 anyCu"
            );
          } else {
            showNotice("已打开系统设置与授权引导，请通过 + 添加 anyCu.app");
          }
        })
        .catch(() => {});
    },
    [isMacOs, showNotice]
  );

  const handleConnectBrowser = useCallback(
    (stealth: boolean) => {
      setProbing(true);
      const fn = stealth ? launchStealthBrowser : connectNativeBrowser;
      fn()
        .then((res: BrowserActionResult) => {
          setTargets(res.targets);
          setBrowsers(res.browsers);
          setProbeResults((prev) => ({
            ...prev,
            chrome_remote_debugging: {
              kind: "chrome_remote_debugging",
              ok: res.ok,
              detail: res.detail,
            },
          }));
          showNotice(res.detail);
        })
        .catch(() => {})
        .finally(() => setProbing(false));
    },
    [showNotice]
  );

  const applyMobileResult = useCallback(
    (res: MobileUiActionResult) => {
      setTargets(res.targets);
      setMobile(res.mobile);
      showNotice(res.detail);
    },
    [showNotice]
  );

  const handleConnectAdb = useCallback(
    (address: string) => {
      setBusyMobile(true);
      connectMobileAdb(address)
        .then(applyMobileResult)
        .catch((err) => showNotice(`ADB 连接失败: ${String(err)}`))
        .finally(() => setBusyMobile(false));
    },
    [applyMobileResult, showNotice]
  );

  const handleDisconnectMobile = useCallback(
    (address: string) => {
      setBusyMobile(true);
      disconnectMobileDevice(address)
        .then(applyMobileResult)
        .catch((err) => showNotice(`断开设备失败: ${String(err)}`))
        .finally(() => setBusyMobile(false));
    },
    [applyMobileResult, showNotice]
  );

  const handleLaunchEmulator = useCallback(
    (name: string, platform?: MobilePlatform) => {
      setBusyMobile(true);
      launchMobileEmulator(name, platform)
        .then(applyMobileResult)
        .catch((err) => showNotice(`启动模拟器失败: ${String(err)}`))
        .finally(() => setBusyMobile(false));
    },
    [applyMobileResult, showNotice]
  );

  const handleCopyText = useCallback(
    (text: string, msg: string) => {
      copyText(text)
        .then(() => showNotice(msg))
        .catch((err) => showNotice(`复制失败: ${String(err)}`));
    },
    [showNotice]
  );

  const handleTogglePause = useCallback(() => {
    togglePause()
      .then((next) => setPaused(next))
      .catch(() => {});
  }, []);

  const handleEmergencyStop = useCallback(() => {
    setPaused(true);
    emergencyStop().catch(() => {});
  }, []);

  const handleTogglePrivacyCurtain = useCallback((next: boolean) => {
    setPrivacyCurtain(next)
      .then((enabled) => setPrivacyCurtainActive(Boolean(enabled)))
      .catch(() => {});
  }, []);

  const handlePreviewTarget = useCallback((target: TargetId) => {
    previewTarget(target).catch(() => {});
  }, []);

  useEffect(() => {
    const onKeyDown = (ev: KeyboardEvent) => {
      const cmdOrCtrl = ev.metaKey || ev.ctrlKey;
      if (cmdOrCtrl) {
        switch (ev.key.toLowerCase()) {
          case "1":
            ev.preventDefault();
            switchTab("overview");
            return;
          case "2":
            ev.preventDefault();
            switchTab("permissions");
            return;
          case "3":
            ev.preventDefault();
            switchTab("targets");
            return;
          case "4":
            ev.preventDefault();
            switchTab("mcp");
            return;
          case "r":
            ev.preventDefault();
            if (activeTab === "permissions") handleProbeAll();
            else handleRefreshTargets();
            return;
          case "p":
            ev.preventDefault();
            handleTogglePause();
            return;
          case ".":
            ev.preventDefault();
            handleEmergencyStop();
            return;
          case "c":
            if (activeTab === "mcp" && !window.getSelection()?.toString() && mcpConfigJson) {
              ev.preventDefault();
              handleCopyText(mcpConfigJson, "已复制 MCP 配置到剪贴板 ✓");
            }
            return;
        }
      }

      if (ev.key === "Escape") {
        ev.preventDefault();
        hideDashboard().catch(() => {});
        return;
      }

      if (activeTab === "targets" && ev.key === "Tab") {
        ev.preventDefault();
        setTargetFilter((f) =>
          f === "all"
            ? "browser"
            : f === "browser"
              ? "desktop"
              : f === "desktop"
                ? "mobile"
                : "all"
        );
      }
    };

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    activeTab,
    handleCopyText,
    handleEmergencyStop,
    handleProbeAll,
    handleRefreshTargets,
    handleTogglePause,
    mcpConfigJson,
    switchTab,
  ]);

  const permWarn = permissions.items.some(
    (i) =>
      (i.kind === "accessibility" || i.kind === "screen_recording") &&
      (!i.granted ||
        Boolean(i.inherited_from) ||
        Boolean(i.evidence?.includes("all_apps=false")))
  );

  const isLiveBusy =
    probing ||
    loadingTargets ||
    hudState === "active_desktop" ||
    hudState === "active_browser";

  return (
    <div className="flex h-full w-full flex-col bg-[#f5f7fa] text-[#0f172a]">
      {/* Fixed 3-column grid Toolbar so segmented control NEVER shifts horizontally */}
      <header
        data-tauri-drag-region
        className="grid h-[44px] w-full shrink-0 grid-cols-[1fr_auto_1fr] items-center bg-[#f4f6f9]/95 px-[14px]"
      >
        <div
          data-tauri-drag-region
          className="flex min-w-0 items-center gap-[8px]"
        >
          {isMacOs && <div data-tauri-drag-region className="h-[1px] w-[64px] shrink-0" />}
          <img
            data-tauri-drag-region
            src="/app-icon.png"
            alt="anyCu"
            draggable={false}
            className="h-[19px] w-[19px] shrink-0 select-none rounded-[5px] shadow-[0_1px_3px_rgba(10,88,230,0.32)] ring-1 ring-black/10"
          />
          <span
            data-tauri-drag-region
            className="truncate text-[13px] font-semibold tracking-[-0.015em] text-[#0f172a]"
          >
            anyCu
          </span>
        </div>

        {/* Center Segmented Control — anchored cleanly in center grid column */}
        <nav className="flex items-center rounded-[9px] bg-[#e6eaf0]/90 p-[2.5px] shadow-[inset_0_1px_1px_rgba(15,23,42,0.05)]">
          {TABS.map((tab) => {
            const active = activeTab === tab.id;
            const showDot = tab.id === "permissions" && permWarn;
            return (
              <button
                key={tab.id}
                type="button"
                onClick={() => switchTab(tab.id)}
                className={`relative flex h-[26px] w-[66px] cursor-pointer items-center justify-center rounded-[6.5px] text-[12px] font-medium transition ${
                  active
                    ? "bg-white text-[#0f172a] shadow-[0_1px_2px_rgba(15,23,42,0.08),0_0_0_0.5px_rgba(15,23,42,0.04)]"
                    : "text-[#525e6f] hover:text-[#0f172a]"
                }`}
              >
                <span>{tab.label}</span>
                {showDot && (
                  <span className="absolute right-[9px] top-[6px] h-[5px] w-[5px] rounded-full bg-[#f59e0b]" />
                )}
              </button>
            );
          })}
        </nav>

        {/* Consistent compact right actions across all tabs */}
        <div data-tauri-drag-region className="flex items-center justify-end gap-[6px]">
          <button
            type="button"
            onClick={handleTogglePause}
            className="cursor-pointer rounded-[7px] border border-black/[0.09] bg-white px-[9px] py-[4px] text-[11.5px] font-medium text-[#1e293b] shadow-[0_1px_1px_rgba(15,23,42,0.03)] transition hover:bg-[#f8fafc] active:bg-[#eef2f7]"
          >
            {paused ? "恢复" : "暂停"}
          </button>
          <button
            type="button"
            onClick={handleEmergencyStop}
            className="cursor-pointer rounded-[7px] border border-[#fecaca] bg-[#fff1f2] px-[9px] py-[4px] text-[11.5px] font-medium text-[#dc2626] transition hover:bg-[#ffe4e6] active:bg-[#fecdd3]"
          >
            急停
          </button>
        </div>
      </header>

      <div className="h-[1px] w-full shrink-0 bg-black/[0.06]" />

      {/* Toast Notification */}
      {notice && (
        <div
          key={notice.id}
          className={`mx-[18px] mt-[10px] rounded-[8px] border border-[#bbf7d0] bg-[#dcfce7] px-[12px] py-[6px] text-[11.5px] text-[#15803d] shadow-2xs ${
            notice.exiting ? "anim-toast-out" : "anim-toast-in"
          }`}
        >
          {notice.text}
        </div>
      )}

      {/* Main Viewport */}
      <main className="min-h-0 w-full flex-1 overflow-hidden">
        <div key={activeTab} className={`${tabSlideClass} h-full w-full`}>
          {activeTab === "overview" && (
            <OverviewTab
              isMacos={isMacOs}
              currentVersion={currentVersion}
              paused={paused}
              privacyCurtain={privacyCurtainActive}
              permissions={permissions}
              browsers={browsers}
              mobile={mobile}
              targetsCount={targets.length}
              recentRows={recentRows}
              updateInfo={updateInfo}
              checkingUpdate={checkingUpdate}
              installingUpdate={installingUpdate}
              updateResult={updateResult}
              updateError={updateError}
              onTogglePrivacyCurtain={handleTogglePrivacyCurtain}
              onSwitchTab={switchTab}
              onCheckUpdates={() => handleCheckUpdates(true)}
              onInstallUpdate={handleInstallUpdate}
              onRestartApp={handleRestartApp}
            />
          )}
          {activeTab === "permissions" && (
            <PermissionsTab
              exePath={exePath}
              paused={paused}
              permissions={permissions}
              probeResults={probeResults}
              probing={probing}
              onRecheck={handleRecheck}
              onProbeAll={handleProbeAll}
              onProbeOne={handleProbeOne}
              onRequestPermission={handleRequestPermission}
              onOpenSettings={(k) => openPermissionSettings(k).catch(() => {})}
              onOpenGuide={(k) => openPermissionGuide(k).catch(() => {})}
              onCopyText={handleCopyText}
              onConnectBrowser={handleConnectBrowser}
            />
          )}
          {activeTab === "targets" && (
            <TargetsTab
              isMacos={isMacOs}
              browsers={browsers}
              mobile={mobile}
              filteredTargets={filteredTargets}
              targetFilter={targetFilter}
              loadingTargets={loadingTargets}
              busyMobile={busyMobile}
              onChangeFilter={(f) => setTargetFilter(f)}
              onRefresh={handleRefreshTargets}
              onConnectBrowser={handleConnectBrowser}
              onConnectAdb={handleConnectAdb}
              onDisconnectMobile={handleDisconnectMobile}
              onLaunchEmulator={handleLaunchEmulator}
              onPreviewTarget={handlePreviewTarget}
            />
          )}
          {activeTab === "mcp" && (
            <McpTab
              configJson={mcpConfigJson}
              exePath={exePath}
              onCopyConfig={(json) =>
                handleCopyText(json, "已复制 MCP 配置到剪贴板 ✓")
              }
            />
          )}
        </div>
      </main>

      <div className="h-[1px] w-full shrink-0 bg-black/[0.06]" />

      {/* Slim Footer Status Bar */}
      <footer className="flex h-[36px] w-full shrink-0 items-center justify-between bg-[#f4f6f9] px-[16px]">
        <div className="flex min-w-0 items-center gap-[7px]">
          <span
            className={`h-[6.5px] w-[6.5px] shrink-0 rounded-full ${
              paused
                ? "bg-[#dc2626]"
                : privacyCurtainActive
                  ? "bg-[#0a66ff]"
                  : "bg-[#16a34a]"
            } ${isLiveBusy ? "anim-pulse-soft" : ""}`}
          />
          <span className="truncate font-mono text-[11px] text-[#525e6f]">
            {paused
              ? `任务已暂停 · ${ipcSocket}`
              : privacyCurtainActive
                ? `离开隐私遮罩保护中 · ${ipcSocket}`
                : `守护进程运行中 · ${ipcSocket}`}
          </span>
        </div>

        <div className="flex shrink-0 items-center gap-[10px]">
          <KeycapHint k="⌘1-4" label="切换" />
          <KeycapHint k="⌘P" label={paused ? "恢复" : "暂停"} />
          <KeycapHint k="esc" label="收起" />
        </div>
      </footer>
    </div>
  );
}

function KeycapHint({ k, label }: { k: string; label: string }) {
  return (
    <div className="flex items-center gap-[4px]">
      <kbd className="rounded-[4px] border border-black/[0.09] bg-[#e9edf3] px-[5px] py-[1px] font-sans text-[10px] text-[#475569]">
        {k}
      </kbd>
      <span className="text-[10.5px] text-[#64748b]">{label}</span>
    </div>
  );
}
