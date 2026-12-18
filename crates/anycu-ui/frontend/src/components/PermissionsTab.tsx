import { Check, RefreshCw, ShieldAlert } from "lucide-react";
import type {
  PermissionKind,
  PermissionStatus,
  ProbeResultPayload,
  SystemPermissionsReport,
} from "../types";
import { permissionDisplayName } from "../types";

interface PermissionsTabProps {
  exePath: string;
  paused: boolean;
  permissions: SystemPermissionsReport;
  probeResults: Partial<Record<PermissionKind, ProbeResultPayload>>;
  probing: boolean;
  onRecheck: () => void;
  onProbeAll: () => void;
  onProbeOne: (kind: PermissionKind) => void;
  onRequestPermission: (kind: PermissionKind, resetStale?: boolean) => void;
  onOpenSettings: (kind: PermissionKind) => void;
  onOpenGuide: (kind: PermissionKind) => void;
  onCopyText: (text: string, notice: string) => void;
  onConnectBrowser: (stealth: boolean) => void;
}

export function PermissionsTab({
  exePath,
  permissions,
  probeResults,
  probing,
  onRecheck,
  onProbeAll,
  onProbeOne,
  onRequestPermission,
  onOpenSettings,
  onOpenGuide,
  onCopyText,
  onConnectBrowser,
}: PermissionsTabProps) {
  const inheritedHost = permissions.items.find((i) => i.inherited_from)?.inherited_from;
  const contextDesc = inheritedHost
    ? `当前由宿主 ${inheritedHost} 拉起（${exePath}），TCC 权限已继承宿主应用。`
    : `当前可执行上下文：${exePath}`;

  return (
    <div className="h-full w-full overflow-y-auto bg-[#f5f7fa] p-[18px]">
      <div className="mx-auto flex max-w-[604px] flex-col gap-[11px]">
        <div className="flex items-center justify-between gap-3">
          <div className="flex min-w-0 flex-col gap-[2px]">
            <h1 className="m-0 text-[15px] font-semibold tracking-[-0.01em] text-[#0f172a]">
              权限归属与真实能力实测
            </h1>
            <p className="m-0 truncate text-[11.5px] text-[#64748b]">
              区分独立授权、宿主继承与 CDP 端口连通，实测拒绝假阳性
            </p>
          </div>
          <div className="flex shrink-0 items-center gap-[7px]">
            <button
              type="button"
              onClick={onRecheck}
              className="inline-flex cursor-pointer items-center gap-1.5 rounded-[7px] border border-black/[0.09] bg-white px-[10px] py-[5px] text-[11.5px] font-medium text-[#1e293b] shadow-2xs transition hover:bg-[#f8fafc]"
            >
              <RefreshCw className="h-3 w-3 text-[#475569]" />
              刷新
            </button>
            <button
              type="button"
              onClick={onProbeAll}
              className={`inline-flex cursor-pointer items-center gap-[6px] rounded-[7px] bg-[#0a66ff] px-[11px] py-[5px] text-[11.5px] font-medium text-white shadow-xs transition hover:bg-[#0056e0] ${
                probing ? "anim-pulse-soft" : ""
              }`}
            >
              <span>{probing ? "实测中…" : "实测全部"}</span>
              <span className="text-[10.5px] text-white/80">⌘R</span>
            </button>
          </div>
        </div>

        <div className="w-full truncate rounded-[9px] border border-[#bfdbfe] bg-[#eff6ff] px-[12px] py-[8px] text-[11.5px] text-[#1e3a8a]">
          {contextDesc}
        </div>

        <div className="w-full overflow-hidden rounded-[12px] border border-black/[0.07] bg-white shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
          {permissions.items.map((item, idx) => (
            <div key={item.kind}>
              {idx > 0 && <div className="h-[1px] w-full bg-black/[0.05]" />}
              <PermissionRow
                item={item}
                probe={probeResults[item.kind]}
                onRequestPermission={onRequestPermission}
                onOpenSettings={onOpenSettings}
                onOpenGuide={onOpenGuide}
                onProbeOne={onProbeOne}
                onCopyText={onCopyText}
                onConnectBrowser={onConnectBrowser}
              />
            </div>
          ))}
        </div>

        <div className="flex items-center gap-[7px] px-[2px]">
          <span className="inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-full bg-[#dcfce7] text-[#15803d]">
            <Check className="h-2.5 w-2.5" />
          </span>
          <span className="text-[11px] text-[#64748b]">
            anyCu 全程零鼠标/焦点抢占，无桌面假光标，空闲保持 0 FPS 待机。
          </span>
        </div>
      </div>
    </div>
  );
}

function PermissionRow({
  item,
  probe,
  onRequestPermission,
  onOpenSettings,
  onOpenGuide,
  onProbeOne,
  onCopyText,
  onConnectBrowser,
}: {
  item: PermissionStatus;
  probe?: ProbeResultPayload;
  onRequestPermission: (kind: PermissionKind, resetStale?: boolean) => void;
  onOpenSettings: (kind: PermissionKind) => void;
  onOpenGuide: (kind: PermissionKind) => void;
  onProbeOne: (kind: PermissionKind) => void;
  onCopyText: (text: string, notice: string) => void;
  onConnectBrowser: (stealth: boolean) => void;
}) {
  const { kind } = item;

  const isChromePermissionDenied =
    kind === "chrome_remote_debugging" &&
    !item.granted &&
    Boolean(item.evidence?.startsWith("permission_denied:"));

  const isScopedAxOnly =
    kind === "accessibility" &&
    item.granted &&
    Boolean(item.evidence?.includes("all_apps=false"));

  let tileLabel = "AX";
  let tileCls = "bg-[#dcfce7] text-[#15803d]";
  if (!item.granted) {
    if (kind === "chrome_remote_debugging") {
      tileLabel = "CDP";
      tileCls = isChromePermissionDenied
        ? "bg-[#fef3c7] text-[#b45309]"
        : "bg-[#f1f5f9] text-[#64748b]";
    } else {
      tileLabel = kind === "accessibility" ? "AX" : "SC";
      tileCls = "bg-[#fee2e2] text-[#dc2626]";
    }
  } else if (isScopedAxOnly) {
    tileLabel = "AX";
    tileCls = "bg-[#fef3c7] text-[#b45309]";
  } else if (item.inherited_from) {
    if (kind === "chrome_remote_debugging") {
      tileLabel = "CDP";
      tileCls = "bg-[#dcfce7] text-[#15803d]";
    } else {
      tileLabel = kind === "accessibility" ? "AX" : "SC";
      tileCls = "bg-[#fef3c7] text-[#b45309]";
    }
  } else {
    tileLabel =
      kind === "accessibility"
        ? "AX"
        : kind === "screen_recording"
          ? "SC"
          : "CDP";
    tileCls = "bg-[#dcfce7] text-[#15803d]";
  }

  let badgeText = "独立已授权";
  let badgeCls = "border-[#bbf7d0] bg-[#dcfce7] text-[#15803d]";
  if (!item.granted) {
    if (kind === "chrome_remote_debugging") {
      badgeText = isChromePermissionDenied ? "需磁盘权限" : "隐身管道待命";
      badgeCls = isChromePermissionDenied
        ? "border-[#fde68a] bg-[#fef3c7] text-[#b45309]"
        : "border-[#e2e8f0] bg-[#f1f5f9] text-[#475569]";
    } else {
      badgeText = "未授权";
      badgeCls = "border-[#fecaca] bg-[#fee2e2] text-[#dc2626]";
    }
  } else if (isScopedAxOnly) {
    badgeText = "局部 App 授权";
    badgeCls = "border-[#fde68a] bg-[#fef3c7] text-[#b45309]";
  } else if (item.inherited_from) {
    badgeText = "宿主继承";
    badgeCls = "border-[#fde68a] bg-[#fef3c7] text-[#b45309]";
  } else if (kind === "chrome_remote_debugging") {
    badgeText = "端口已连通";
  }

  return (
    <div className="flex flex-col gap-[8px] px-[14px] py-[12px]">
      <div className="flex items-center justify-between gap-[10px]">
        <div className="flex min-w-0 items-center gap-[9px]">
          <div
            className={`flex h-[28px] w-[28px] shrink-0 items-center justify-center rounded-[7px] text-[10.5px] font-semibold ${tileCls}`}
          >
            {tileLabel}
          </div>
          <span className="truncate text-[12.5px] font-medium text-[#0f172a]">
            {permissionDisplayName(kind)}
          </span>
          <span
            className={`shrink-0 rounded-full border px-[7px] py-[1px] text-[10px] font-medium ${badgeCls}`}
          >
            {badgeText}
          </span>
        </div>

        <div className="flex shrink-0 items-center gap-[5px]">
          {kind === "chrome_remote_debugging" ? (
            <>
              {isChromePermissionDenied && (
                <>
                  <button
                    type="button"
                    onClick={() => onOpenSettings(kind)}
                    className="cursor-pointer rounded-[6px] border border-[#fde68a] bg-[#fef3c7] px-[8px] py-[4px] text-[11px] font-medium text-[#b45309] transition hover:bg-[#fde68a]"
                  >
                    系统设置
                  </button>
                  <button
                    type="button"
                    onClick={() => onOpenGuide(kind)}
                    className="cursor-pointer rounded-[6px] border border-[#fde68a] bg-[#fef3c7] px-[8px] py-[4px] text-[11px] font-medium text-[#b45309] transition hover:bg-[#fde68a]"
                  >
                    授权引导
                  </button>
                </>
              )}
              <button
                type="button"
                onClick={() =>
                  onCopyText(
                    "chrome://inspect/#remote-debugging",
                    "已复制 chrome://inspect/#remote-debugging ✓"
                  )
                }
                className="cursor-pointer rounded-[6px] border border-black/[0.09] bg-white px-[8px] py-[4px] text-[11px] text-[#1e293b] transition hover:bg-[#f8fafc]"
              >
                复制地址
              </button>
              <button
                type="button"
                onClick={() => onConnectBrowser(true)}
                className="cursor-pointer rounded-[6px] border border-black/[0.09] bg-white px-[8px] py-[4px] text-[11px] text-[#1e293b] transition hover:bg-[#f8fafc]"
              >
                免弹窗启动
              </button>
              <button
                type="button"
                onClick={() => onConnectBrowser(false)}
                className="cursor-pointer rounded-[6px] bg-[#0a66ff] px-[9px] py-[4px] text-[11px] font-medium text-white transition hover:bg-[#0056e0]"
              >
                连接 Chrome
              </button>
            </>
          ) : (
            <>
              <button
                type="button"
                onClick={() => onRequestPermission(kind)}
                className="cursor-pointer rounded-[6px] border border-[#bfdbfe] bg-[#eff6ff] px-[8px] py-[4px] text-[11px] font-medium text-[#0a66ff] transition hover:bg-[#dcebff]"
              >
                请求授权
              </button>
              {kind === "accessibility" && (!item.granted || isScopedAxOnly) && (
                <button
                  type="button"
                  onClick={() => onRequestPermission(kind, true)}
                  className="cursor-pointer rounded-[6px] border border-[#fde68a] bg-[#fef3c7] px-[8px] py-[4px] text-[11px] font-medium text-[#b45309] transition hover:bg-[#fde68a]"
                >
                  重置重弹
                </button>
              )}
              <button
                type="button"
                onClick={() => onOpenSettings(kind)}
                className="cursor-pointer rounded-[6px] border border-black/[0.09] bg-white px-[8px] py-[4px] text-[11px] text-[#1e293b] transition hover:bg-[#f8fafc]"
              >
                系统设置
              </button>
              <button
                type="button"
                onClick={() => onOpenGuide(kind)}
                className="cursor-pointer rounded-[6px] border border-black/[0.09] bg-white px-[8px] py-[4px] text-[11px] text-[#1e293b] transition hover:bg-[#f8fafc]"
              >
                引导
              </button>
              <button
                type="button"
                onClick={() => onProbeOne(kind)}
                className="cursor-pointer rounded-[6px] bg-[#0a66ff] px-[9px] py-[4px] text-[11px] font-medium text-white transition hover:bg-[#0056e0]"
              >
                实测
              </button>
            </>
          )}
        </div>
      </div>

      <div className="pl-[37px] text-[11.5px] leading-[1.45] text-[#475569]">
        {item.detail}
      </div>
      {item.evidence && (
        <div className="truncate pl-[37px] font-mono text-[10.5px] text-[#64748b]">
          {item.evidence}
        </div>
      )}
      {probe && (
        <div
          key={`${kind}-${probe.detail}`}
          className={`anim-toast-in ml-[37px] flex items-center gap-1.5 rounded-[6px] px-[8px] py-[4px] text-[11px] ${
            probe.ok ? "bg-[#dcfce7] text-[#15803d]" : "bg-[#fee2e2] text-[#dc2626]"
          }`}
        >
          {!probe.ok && <ShieldAlert className="h-3.5 w-3.5 shrink-0" />}
          <span>{probe.detail}</span>
        </div>
      )}
    </div>
  );
}
