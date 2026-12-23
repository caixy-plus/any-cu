import { useState } from "react";
import type {
  DetectedBrowserSummary,
  MobileEnvironmentStatus,
  MobilePlatform,
  TargetFilter,
  TargetId,
  TargetSummary,
} from "../types";
import { channelBadge, targetKey } from "../types";

interface TargetsTabProps {
  isMacos?: boolean;
  browsers: DetectedBrowserSummary[];
  mobile: MobileEnvironmentStatus;
  filteredTargets: TargetSummary[];
  targetFilter: TargetFilter;
  loadingTargets: boolean;
  busyMobile?: boolean;
  onChangeFilter: (f: TargetFilter) => void;
  onRefresh: () => void;
  onConnectBrowser: (stealth: boolean) => void;
  onConnectAdb: (address: string) => void;
  onDisconnectMobile: (address: string) => void;
  onLaunchEmulator: (name: string, platform?: MobilePlatform) => void;
  onPreviewTarget: (target: TargetId) => void;
}

const ADB_PRESETS: { label: string; address: string }[] = [
  { label: "5555 (Android / 雷电 / 蓝叠)", address: "127.0.0.1:5555" },
  { label: "16384 (MuMu)", address: "127.0.0.1:16384" },
  { label: "62001 (夜神 Nox)", address: "127.0.0.1:62001" },
  { label: "58526 (WSA)", address: "127.0.0.1:58526" },
];

function formatDeviceState(state: string): string {
  switch (state) {
    case "online":
      return "在线";
    case "unauthorized":
      return "未授权";
    case "offline":
      return "离线";
    default:
      return state;
  }
}

export function TargetsTab({
  isMacos = false,
  browsers,
  mobile,
  filteredTargets,
  targetFilter,
  loadingTargets,
  busyMobile = false,
  onChangeFilter,
  onRefresh,
  onConnectBrowser,
  onConnectAdb,
  onDisconnectMobile,
  onLaunchEmulator,
  onPreviewTarget,
}: TargetsTabProps) {
  const [adbAddress, setAdbAddress] = useState("127.0.0.1:5555");

  const filters: { id: TargetFilter; label: string }[] = [
    { id: "all", label: "全部" },
    { id: "browser", label: "浏览器 DOM" },
    { id: "desktop", label: "桌面 AX" },
    { id: "mobile", label: "手机 / 模拟器" },
  ];

  const handleConnectAdbSubmit = () => {
    const trimmed = adbAddress.trim();
    if (!trimmed || busyMobile) return;
    onConnectAdb(trimmed);
  };

  return (
    <div className="h-full w-full overflow-y-auto bg-[#f5f7fa] p-[18px]">
      <div className="mx-auto flex max-w-[604px] flex-col gap-[11px]">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-col gap-[2px]">
            <h1 className="m-0 text-[15px] font-semibold tracking-[-0.01em] text-[#0f172a]">
              在线窗口、浏览器与移动设备
            </h1>
            <p className="m-0 text-[11.5px] text-[#64748b]">
              {isMacos
                ? "通过 macOS 系统状态栏录屏指示器可随时预览后台捕获窗口"
                : "点「胶囊预览」可把任意后台窗口/模拟器调入右上角浮窗"}
            </p>
          </div>
          <div className="flex items-center gap-[7px]">
            <div className="flex items-center gap-[4px]">
              {filters.map((f) => {
                const active = targetFilter === f.id;
                return (
                  <button
                    key={f.id}
                    type="button"
                    onClick={() => onChangeFilter(f.id)}
                    className={`cursor-pointer rounded-full px-[9px] py-[3.5px] text-[11px] font-medium transition ${
                      active
                        ? "bg-[#e8f1ff] text-[#0a66ff]"
                        : "bg-[#e9edf3] text-[#475569] hover:bg-[#e2e8f0] hover:text-[#0f172a]"
                    }`}
                  >
                    {f.label}
                  </button>
                );
              })}
            </div>
            <button
              type="button"
              onClick={onRefresh}
              className={`inline-flex cursor-pointer items-center gap-[6px] rounded-[7px] bg-[#0a66ff] px-[10px] py-[4.5px] text-[11.5px] font-medium text-white shadow-xs transition hover:bg-[#0056e0] ${
                loadingTargets ? "anim-pulse-soft" : ""
              }`}
            >
              <span>{loadingTargets ? "刷新中…" : "刷新"}</span>
              <span className="text-[10.5px] text-white/80">⌘R</span>
            </button>
          </div>
        </div>

        <div className="flex w-full flex-col gap-[7px] rounded-[12px] border border-black/[0.07] bg-white p-[13px] shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-[12.5px] font-medium text-[#0f172a]">
              已识别浏览器（Stealth CDP）
            </span>
            <div className="flex items-center gap-[6px]">
              <button
                type="button"
                onClick={() => onConnectBrowser(false)}
                className="cursor-pointer rounded-[6px] border border-black/[0.09] bg-white px-[9px] py-[4px] text-[11px] text-[#1e293b] transition hover:bg-[#f8fafc]"
              >
                连接 Chrome (单次授权)
              </button>
              <button
                type="button"
                onClick={() => onConnectBrowser(true)}
                className="cursor-pointer rounded-[6px] border border-black/[0.09] bg-white px-[9px] py-[4px] text-[11px] text-[#1e293b] transition hover:bg-[#f8fafc]"
              >
                启动免弹窗浏览器
              </button>
            </div>
          </div>

          {browsers.length === 0 ? (
            <div className="text-[11.5px] text-[#64748b]">
              未检测到 Chromium 浏览器；可设置 `ANYCU_CHROME_PATH`。
            </div>
          ) : (
            browsers.map((b) => (
              <div
                key={`${b.name}-${b.executable}`}
                className="flex items-center justify-between gap-[10px] text-[11px]"
              >
                <span className="min-w-0 truncate text-[#334155]">
                  {b.name} · {b.executable}
                </span>
                <span className="shrink-0 font-mono text-[10.5px] text-[#0a66ff]">
                  {b.native_ws_endpoint ?? "无端口 pipe 就绪"}
                </span>
              </div>
            ))
          )}
        </div>

        {/* Connect Mobile / Android Emulator Card */}
        <div className="flex w-full flex-col gap-[9px] rounded-[12px] border border-black/[0.07] bg-white p-[13px] shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-[12.5px] font-medium text-[#0f172a]">
              连接手机与安卓虚拟机 (ADB / 模拟器)
            </span>
            <div className="flex flex-wrap items-center gap-[5px]">
              <span
                className={`rounded-full px-[7px] py-[1.5px] text-[10px] font-medium ${
                  mobile.adb_path
                    ? "border border-[#bbf7d0] bg-[#f0fdf4] text-[#15803d]"
                    : "border border-[#fecaca] bg-[#fff1f2] text-[#dc2626]"
                }`}
                title={mobile.adb_path ?? "未找到 adb"}
              >
                {mobile.adb_path ? "ADB 就绪" : "未检测到 ADB"}
              </span>
              {(isMacos || mobile.simctl_available) && (
                <span
                  className={`rounded-full px-[7px] py-[1.5px] text-[10px] font-medium ${
                    mobile.simctl_available
                      ? "border border-[#bfdbfe] bg-[#eff6ff] text-[#0a66ff]"
                      : "border border-black/[0.08] bg-[#f8fafc] text-[#64748b]"
                  }`}
                >
                  {mobile.simctl_available ? "simctl 就绪" : "simctl 不可用"}
                </span>
              )}
            </div>
          </div>

          {mobile.adb_path && (
            <div className="truncate font-mono text-[10.5px] text-[#64748b]">
              adb: {mobile.adb_path}
            </div>
          )}

          {/* ADB Host:Port Input & Presets */}
          <div className="flex items-center gap-[6px]">
            <input
              type="text"
              value={adbAddress}
              onChange={(e) => setAdbAddress(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  handleConnectAdbSubmit();
                }
              }}
              placeholder="输入 host:port，例如 127.0.0.1:5555"
              className="min-w-0 flex-1 rounded-[7px] border border-black/[0.1] bg-[#f8fafc] px-[9px] py-[5px] font-mono text-[11.5px] text-[#0f172a] outline-none transition focus:border-[#0a66ff] focus:bg-white"
            />
            <button
              type="button"
              disabled={busyMobile || adbAddress.trim().length === 0}
              onClick={handleConnectAdbSubmit}
              className="shrink-0 cursor-pointer rounded-[7px] bg-[#0a66ff] px-[10px] py-[5px] text-[11px] font-medium text-white transition hover:bg-[#0056e0] disabled:cursor-not-allowed disabled:opacity-55"
            >
              {busyMobile ? "处理中…" : "连接 ADB"}
            </button>
          </div>

          <div className="flex flex-wrap items-center gap-[5px]">
            <span className="text-[10.5px] text-[#64748b]">常用端口:</span>
            {ADB_PRESETS.map((preset) => (
              <button
                key={preset.address}
                type="button"
                onClick={() => setAdbAddress(preset.address)}
                className={`cursor-pointer rounded-full border px-[7px] py-[2px] text-[10px] transition ${
                  adbAddress.trim() === preset.address
                    ? "border-[#93c5fd] bg-[#eff6ff] text-[#0a66ff]"
                    : "border-black/[0.08] bg-[#f8fafc] text-[#475569] hover:bg-[#eef2f7]"
                }`}
              >
                {preset.label}
              </button>
            ))}
          </div>

          {/* Connected Mobile Devices / Emulators */}
          {mobile.devices.length === 0 ? (
            <div className="rounded-[8px] border border-dashed border-black/[0.08] bg-[#fafbfc] px-[10px] py-[8px] text-[11px] text-[#64748b]">
              暂无已连接的手机或虚拟机。支持 USB 调试真机、无线 ADB（host:port）及本地 AVD / 模拟器。
            </div>
          ) : (
            <div className="flex flex-col divide-y divide-black/[0.05] rounded-[8px] border border-black/[0.06] bg-[#fafbfc]">
              {mobile.devices.map((dev) => {
                const badge = dev.platform === "android" ? "ADB" : "MOBILE";
                const dims = dev.screen_size
                  ? `${dev.screen_size[0]}×${dev.screen_size[1]}`
                  : null;
                return (
                  <div
                    key={`${dev.platform}:${dev.device_id}`}
                    className="flex items-center justify-between gap-[8px] px-[10px] py-[7px]"
                  >
                    <div className="flex min-w-0 flex-1 flex-col gap-[2px]">
                      <div className="flex min-w-0 items-center gap-[6px]">
                        <span className="shrink-0 rounded-[5px] border border-[#bfdbfe] bg-[#eff6ff] px-[5.5px] py-[1px] text-[9.5px] font-semibold text-[#0a66ff]">
                          {badge}
                        </span>
                        <span className="min-w-0 truncate text-[11.5px] font-medium text-[#0f172a]">
                          {dev.name || dev.device_id}
                        </span>
                        <span
                          className={`shrink-0 rounded-full px-[6px] py-[0.5px] text-[9.5px] font-medium ${
                            dev.state === "online"
                              ? "bg-[#dcfce7] text-[#15803d]"
                              : "bg-[#fef3c7] text-[#b45309]"
                          }`}
                        >
                          {formatDeviceState(dev.state)}
                        </span>
                        {dev.linked_window && (
                          <span className="shrink-0 rounded-full border border-[#bbf7d0] bg-[#f0fdf4] px-[6px] py-[0.5px] text-[9.5px] font-medium text-[#15803d]">
                            已关联桌面窗口
                          </span>
                        )}
                      </div>
                      <div className="flex flex-wrap items-center gap-[8px] font-mono text-[10px] text-[#64748b]">
                        <span>{dev.device_id}</span>
                        <span>
                          {dev.platform === "android" ? "Android" : "iOS"}{" "}
                          {dev.os_version || "未知版本"}
                        </span>
                        {dims && <span>{dims}</span>}
                      </div>
                    </div>

                    <div className="flex shrink-0 items-center gap-[5px]">
                      {!isMacos && dev.state === "online" && (
                        <button
                          type="button"
                          onClick={() =>
                            onPreviewTarget({
                              kind: "mobile_device",
                              device_id: dev.device_id,
                              platform: dev.platform,
                            })
                          }
                          className="cursor-pointer rounded-[6px] border border-black/[0.09] bg-white px-[8px] py-[3px] text-[10.5px] text-[#1e293b] transition hover:bg-[#f1f5f9]"
                        >
                          胶囊预览
                        </button>
                      )}
                      <button
                        type="button"
                        disabled={busyMobile}
                        onClick={() => onDisconnectMobile(dev.device_id)}
                        className="cursor-pointer rounded-[6px] border border-[#fecaca] bg-white px-[8px] py-[3px] text-[10.5px] text-[#dc2626] transition hover:bg-[#fff1f2] disabled:cursor-not-allowed disabled:opacity-55"
                      >
                        断开
                      </button>
                    </div>
                  </div>
                );
              })}
            </div>
          )}

          {/* Offline Emulators (AVDs / Simulators) */}
          {mobile.offline_emulators.length > 0 && (
            <div className="flex flex-col gap-[5px]">
              <span className="text-[11px] font-medium text-[#475569]">
                离线本地模拟器（点击一键启动）
              </span>
              <div className="flex flex-col divide-y divide-black/[0.05] rounded-[8px] border border-black/[0.06] bg-[#fafbfc]">
                {mobile.offline_emulators.map((emu) => (
                  <div
                    key={`${emu.platform}:${emu.name}`}
                    className="flex items-center justify-between gap-[8px] px-[10px] py-[6px]"
                  >
                    <div className="flex min-w-0 items-center gap-[6px]">
                      <span className="shrink-0 rounded-[5px] border border-black/[0.08] bg-white px-[5.5px] py-[1px] text-[9.5px] font-medium text-[#475569]">
                        {emu.platform === "android" ? "AVD" : "SIM"}
                      </span>
                      <span className="min-w-0 truncate text-[11.5px] text-[#1e293b]">
                        {emu.name}
                      </span>
                    </div>
                    <button
                      type="button"
                      disabled={busyMobile}
                      onClick={() => onLaunchEmulator(emu.name, emu.platform)}
                      className="shrink-0 cursor-pointer rounded-[6px] border border-[#bfdbfe] bg-[#eff6ff] px-[9px] py-[3px] text-[10.5px] font-medium text-[#0a66ff] transition hover:bg-[#dbeafe] disabled:cursor-not-allowed disabled:opacity-55"
                    >
                      启动
                    </button>
                  </div>
                ))}
              </div>
            </div>
          )}
        </div>

        <div className="flex w-full flex-col rounded-[12px] border border-black/[0.07] bg-white shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
          <div className="flex items-center justify-between border-b border-black/[0.05] px-[14px] py-[9px]">
            <span className="text-[12.5px] font-medium text-[#0f172a]">
              在线目标（共 {filteredTargets.length} 项）
            </span>
            <span className="text-[10.5px] text-[#64748b]">
              支持菜单栏 [MenuBar]、常规窗口与移动设备
            </span>
          </div>
          {filteredTargets.length === 0 ? (
            <div className="py-[22px] text-center text-[11.5px] text-[#64748b]">
              {loadingTargets ? "正在扫描窗口、浏览器标签与移动设备…" : "暂无在线目标"}
            </div>
          ) : (
            filteredTargets.slice(0, 40).map((t) => {
              const sub = t.url && t.url.length > 0 ? t.url : t.title;
              const mobileLinked =
                t.target.kind === "mobile_device" &&
                mobile.devices.some(
                  (d) =>
                    t.target.kind === "mobile_device" &&
                    d.device_id === t.target.device_id &&
                    d.platform === t.target.platform &&
                    Boolean(d.linked_window)
                );
              return (
                <div
                  key={targetKey(t.target)}
                  className="flex items-center justify-between gap-[10px] border-b border-black/[0.04] px-[14px] py-[7px] transition last:border-b-0 hover:bg-[#f8fafc]"
                >
                  <div className="flex min-w-0 flex-1 items-center gap-[8px]">
                    <span className="shrink-0 rounded-[5px] border border-[#bfdbfe] bg-[#eff6ff] px-[6px] py-[1px] text-[10px] font-semibold text-[#0a66ff]">
                      {channelBadge(t.channel)}
                    </span>
                    <span className="min-w-0 truncate text-[12px] text-[#1e293b]">
                      {t.label}
                      {sub ? ` — ${sub}` : ""}
                    </span>
                    {mobileLinked && (
                      <span className="shrink-0 rounded-full border border-[#bbf7d0] bg-[#f0fdf4] px-[6px] py-[0.5px] text-[9.5px] font-medium text-[#15803d]">
                        已关联桌面窗口
                      </span>
                    )}
                  </div>
                  {!isMacos && (
                    <button
                      type="button"
                      onClick={() => onPreviewTarget(t.target)}
                      className="shrink-0 cursor-pointer rounded-[6px] border border-black/[0.09] bg-white px-[9px] py-[3.5px] text-[11px] text-[#1e293b] transition hover:bg-[#f1f5f9]"
                    >
                      胶囊预览
                    </button>
                  )}
                </div>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
}
