import { ArrowUpCircle, ChevronRight, RefreshCw, RotateCw, Shield, ShieldCheck } from "lucide-react";
import type {
  DashboardTab,
  DetectedBrowserSummary,
  MobileEnvironmentStatus,
  RecentActionRow,
  SystemPermissionsReport,
  UpdateApplyResult,
  UpdateCheckResult,
} from "../types";
import { channelBadge } from "../types";

interface OverviewTabProps {
  isMacos?: boolean;
  currentVersion: string;
  paused: boolean;
  privacyCurtain: boolean;
  permissions: SystemPermissionsReport;
  browsers: DetectedBrowserSummary[];
  mobile: MobileEnvironmentStatus;
  targetsCount: number;
  recentRows: RecentActionRow[];
  updateInfo: UpdateCheckResult | null;
  checkingUpdate: boolean;
  installingUpdate: boolean;
  updateResult: UpdateApplyResult | null;
  updateError: string | null;
  onTogglePrivacyCurtain: (enabled: boolean) => void;
  onSwitchTab: (tab: DashboardTab) => void;
  onCheckUpdates: () => void;
  onInstallUpdate: () => void;
  onRestartApp: () => void;
}

const INVARIANTS = [
  "无鼠标抢占",
  "无焦点劫持",
  "无桌面假光标",
  "无扩展 CDP",
  "空闲 0 FPS",
];

export function OverviewTab({
  isMacos = false,
  currentVersion,
  paused,
  privacyCurtain,
  permissions,
  browsers,
  mobile,
  targetsCount,
  recentRows,
  updateInfo,
  checkingUpdate,
  installingUpdate,
  updateResult,
  updateError,
  onTogglePrivacyCurtain,
  onSwitchTab,
  onCheckUpdates,
  onInstallUpdate,
  onRestartApp,
}: OverviewTabProps) {
  const missingCount = permissions.items.filter(
    (i) =>
      !i.granted &&
      (i.kind === "accessibility" || i.kind === "screen_recording")
  ).length;
  const inherited = permissions.items.some(
    (i) =>
      i.granted &&
      Boolean(i.inherited_from) &&
      (i.kind === "accessibility" || i.kind === "screen_recording")
  );
  const permValue =
    missingCount > 0
      ? `缺失 ${missingCount} 项`
      : inherited
        ? "宿主继承可用"
        : "独立就绪";

  const statusHeadline = paused
    ? "自动化执行已暂停"
    : privacyCurtain
      ? "离开隐私遮罩保护中"
      : "零抢占引擎运行中";

  const statusDotClass = paused
    ? "bg-[#dc2626]"
    : privacyCurtain
      ? "bg-[#0a66ff]"
      : "bg-[#16a34a]";

  return (
    <div className="h-full w-full overflow-y-auto bg-[#f5f7fa] p-[18px]">
      <div className="mx-auto flex max-w-[604px] flex-col gap-[11px]">
        {/* Engine Hero Card */}
        <section className="flex flex-col gap-[10px] rounded-[12px] border border-black/[0.07] bg-white p-[14px] shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
          <div className="flex items-center justify-between gap-3">
            <div className="flex items-center gap-[10px]">
              <div className="flex h-[32px] w-[32px] shrink-0 items-center justify-center rounded-[9px] bg-[#eff6ff] text-[#0a66ff]">
                <ShieldCheck className="h-[17px] w-[17px]" />
              </div>
              <div className="flex flex-col gap-[1px]">
                <div className="flex items-center gap-[6px]">
                  <span className={`h-[7px] w-[7px] rounded-full ${statusDotClass}`} />
                  <h1 className="m-0 text-[14px] font-semibold tracking-[-0.01em] text-[#0f172a]">
                    {statusHeadline}
                  </h1>
                </div>
                <p className="m-0 text-[11.5px] text-[#64748b]">
                  AX 语义树 + 隐身 Stealth CDP + 手机 / ADB 模拟器 · 锁屏不断流 · 防息屏保活
                </p>
              </div>
            </div>

            <button
              type="button"
              onClick={() => onSwitchTab(missingCount > 0 ? "permissions" : "targets")}
              className="inline-flex shrink-0 cursor-pointer items-center gap-[3px] rounded-[7px] border border-black/[0.08] bg-[#f8fafc] px-[10px] py-[5px] text-[11.5px] font-medium text-[#1e293b] transition hover:bg-[#eef2f7]"
            >
              <span>{missingCount > 0 ? "检查权限" : `目标 (${targetsCount})`}</span>
              <ChevronRight className="h-3.5 w-3.5 text-[#64748b]" />
            </button>
          </div>

          <div className="h-[1px] w-full bg-black/[0.05]" />

          <div className="flex flex-wrap items-center gap-[6px]">
            {INVARIANTS.map((label) => (
              <span
                key={label}
                className="rounded-full border border-[#bbf7d0] bg-[#f0fdf4] px-[8px] py-[2px] text-[10.5px] font-medium text-[#15803d]"
              >
                {label}
              </span>
            ))}
          </div>
        </section>

        {/* 3 Compact Metric Cards */}
        <section className="grid grid-cols-3 gap-[10px]">
          <MetricTile
            title="系统权限"
            value={permValue}
            subtitle="AX / 录屏 / CDP"
            warn={missingCount > 0}
            onClick={() => onSwitchTab("permissions")}
          />
          <MetricTile
            title="浏览器与移动设备"
            value={`${browsers.length} 浏览器 · ${mobile.devices.length} 设备`}
            subtitle={
              mobile.offline_emulators.length > 0
                ? `无扩展 CDP · ${mobile.offline_emulators.length} 个待启动模拟器`
                : "无扩展 CDP + ADB/模拟器直连"
            }
            onClick={() => onSwitchTab("targets")}
          />
          <MetricTile
            title="空闲占用"
            value="0 FPS"
            subtitle="无后台轮询驻留"
          />
        </section>

        {/* L1 Leave Privacy Curtain Mode Switch */}
        <section className="flex items-center justify-between gap-[12px] rounded-[12px] border border-black/[0.07] bg-white px-[14px] py-[12px] shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
          <div className="flex min-w-0 items-center gap-[10px]">
            <div
              className={`flex h-[30px] w-[30px] shrink-0 items-center justify-center rounded-[8px] ${
                privacyCurtain
                  ? "bg-[#0a66ff] text-white"
                  : "bg-[#f1f5f9] text-[#475569]"
              }`}
            >
              <Shield className="h-[15px] w-[15px]" />
            </div>
            <div className="flex min-w-0 flex-col gap-[1px]">
              <div className="flex items-center gap-[6px]">
                <span className="text-[13px] font-medium text-[#0f172a]">
                  离开模式 · 隐私遮罩锁 (L1)
                </span>
                {privacyCurtain && (
                  <span className="rounded-full bg-[#eff6ff] px-[6px] py-[1px] text-[10px] font-medium text-[#0a66ff]">
                    已开启
                  </span>
                )}
              </div>
              <span className="truncate text-[11px] text-[#64748b]">
                盖上全屏遮罩并防息屏续跑后台任务；物理触碰任意键鼠立即系统锁屏
              </span>
            </div>
          </div>

          <button
            type="button"
            role="switch"
            aria-checked={privacyCurtain}
            onClick={() => onTogglePrivacyCurtain(!privacyCurtain)}
            className={`relative h-[22px] w-[40px] shrink-0 cursor-pointer rounded-full transition-colors ${
              privacyCurtain ? "bg-[#0a66ff]" : "bg-[#cbd5e1]"
            }`}
          >
            <span
              className={`absolute top-[2px] h-[18px] w-[18px] rounded-full bg-white shadow-xs transition-all ${
                privacyCurtain ? "left-[20px]" : "left-[2px]"
              }`}
            />
          </button>
        </section>

        {/* Software Version & Self-Update Card */}
        <section className="flex items-center justify-between gap-[12px] rounded-[12px] border border-black/[0.07] bg-white px-[14px] py-[11px] shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
          <div className="flex min-w-0 items-center gap-[10px]">
            <div
              className={`flex h-[30px] w-[30px] shrink-0 items-center justify-center rounded-[8px] ${
                updateResult?.updated
                  ? "bg-[#dcfce7] text-[#15803d]"
                  : updateInfo?.update_available
                    ? "bg-[#eff6ff] text-[#0a66ff]"
                    : "bg-[#f1f5f9] text-[#475569]"
              }`}
            >
              <ArrowUpCircle className="h-[15px] w-[15px]" />
            </div>
            <div className="flex min-w-0 flex-col gap-[1px]">
              <div className="flex items-center gap-[6px]">
                <span className="text-[13px] font-medium text-[#0f172a]">
                  软件版本与更新 · v{currentVersion}
                </span>
                {updateResult?.updated ? (
                  <span className="rounded-full bg-[#dcfce7] px-[6px] py-[1px] text-[10px] font-medium text-[#15803d]">
                    v{updateResult.to_version} 已就绪
                  </span>
                ) : updateInfo?.update_available ? (
                  <span className="rounded-full bg-[#eff6ff] px-[6px] py-[1px] text-[10px] font-medium text-[#0a66ff]">
                    新版本 v{updateInfo.latest_version}
                  </span>
                ) : updateInfo ? (
                  <span className="rounded-full bg-[#f0fdf4] px-[6px] py-[1px] text-[10px] font-medium text-[#15803d]">
                    已是最新
                  </span>
                ) : null}
              </div>
              <span className="truncate text-[11px] text-[#64748b]">
                {updateError
                  ? `检查失败：${updateError}`
                  : updateResult?.updated
                    ? `${updateResult.message}，重启后生效`
                    : updateInfo?.update_available
                      ? `GitHub Release v${updateInfo.latest_version}（SHA-256 校验更新）`
                      : "自动检查 GitHub Releases · 支持 SHA-256 校验替换"}
              </span>
            </div>
          </div>

          <div className="flex shrink-0 items-center gap-[6px]">
            {updateResult?.updated ? (
              <button
                type="button"
                onClick={onRestartApp}
                className="inline-flex cursor-pointer items-center gap-[4px] rounded-[7px] bg-[#16a34a] px-[10px] py-[5px] text-[11.5px] font-medium text-white transition hover:bg-[#15803d]"
              >
                <RotateCw className="h-3.5 w-3.5" />
                <span>重启生效</span>
              </button>
            ) : (
              <>
                {updateInfo?.update_available && (
                  <button
                    type="button"
                    disabled={installingUpdate}
                    onClick={onInstallUpdate}
                    className="inline-flex cursor-pointer items-center gap-[4px] rounded-[7px] bg-[#0a66ff] px-[10px] py-[5px] text-[11.5px] font-medium text-white transition hover:bg-[#0052d9] disabled:cursor-not-allowed disabled:opacity-60"
                  >
                    <ArrowUpCircle className="h-3.5 w-3.5" />
                    <span>{installingUpdate ? "更新中..." : "立即更新"}</span>
                  </button>
                )}
                <button
                  type="button"
                  disabled={checkingUpdate || installingUpdate}
                  onClick={onCheckUpdates}
                  className="inline-flex cursor-pointer items-center gap-[4px] rounded-[7px] border border-black/[0.08] bg-[#f8fafc] px-[10px] py-[5px] text-[11.5px] font-medium text-[#1e293b] transition hover:bg-[#eef2f7] disabled:cursor-not-allowed disabled:opacity-60"
                >
                  <RefreshCw className={`h-3.5 w-3.5 text-[#64748b] ${checkingUpdate ? "animate-spin" : ""}`} />
                  <span>{checkingUpdate ? "检查中..." : "检查更新"}</span>
                </button>
              </>
            )}
          </div>
        </section>

        {/* Recent Action Receipts */}
        <section className="flex flex-col overflow-hidden rounded-[12px] border border-black/[0.07] bg-white shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
          <div className="flex items-center justify-between border-b border-black/[0.05] px-[14px] py-[9px]">
            <span className="text-[12px] font-semibold text-[#0f172a]">
              最近动作回执
            </span>
            <span className="text-[11px] text-[#64748b]">
              {recentRows.length > 0 ? `最近 ${Math.min(recentRows.length, 5)} 条` : "待命中"}
            </span>
          </div>

          {recentRows.length === 0 ? (
            <div className="px-[14px] py-[22px] text-center text-[11.5px] leading-[1.5] text-[#64748b]">
              {isMacos
                ? "暂无执行记录。智能体通过 MCP 发起操作时，可通过 macOS 系统状态栏图标及系统录屏预览查看实时状态。"
                : "暂无执行记录。智能体通过 MCP 发起操作时，右上角悬浮胶囊会自动浮现，完成后 4 秒自动隐去。"}
            </div>
          ) : (
            recentRows.slice(0, 5).map((row, idx) => (
              <div
                key={`${idx}-${row.summary}`}
                className="flex items-center justify-between gap-[10px] border-b border-black/[0.04] px-[14px] py-[8px] last:border-b-0"
              >
                <div className="flex min-w-0 items-center gap-[8px]">
                  <span className="shrink-0 rounded-[5px] border border-[#bfdbfe] bg-[#eff6ff] px-[6px] py-[1px] text-[10px] font-semibold text-[#0a66ff]">
                    {channelBadge(row.channel)}
                  </span>
                  <span className="min-w-0 truncate text-[12px] text-[#1e293b]">
                    {row.summary}
                  </span>
                </div>
                <div className="flex shrink-0 items-center gap-[8px]">
                  <span className="text-[10.5px] font-medium text-[#16a34a]">
                    ✓ 零抢占
                  </span>
                  <span className="font-mono text-[10.5px] text-[#64748b]">
                    {row.elapsed_ms != null ? `${row.elapsed_ms}ms` : ""}
                  </span>
                </div>
              </div>
            ))
          )}
        </section>
      </div>
    </div>
  );
}

function MetricTile({
  title,
  value,
  subtitle,
  warn,
  onClick,
}: {
  title: string;
  value: string;
  subtitle: string;
  warn?: boolean;
  onClick?: () => void;
}) {
  const Tag = onClick ? "button" : "div";
  return (
    <Tag
      {...(onClick ? { type: "button" as const, onClick } : {})}
      className={`flex flex-col items-start gap-[2px] rounded-[11px] border border-black/[0.07] bg-white px-[12px] py-[10px] text-left shadow-[0_1px_2px_rgba(15,23,42,0.03)] ${
        onClick ? "cursor-pointer transition hover:border-black/[0.14] hover:bg-[#fcfdff]" : ""
      }`}
    >
      <span className="text-[10.5px] text-[#64748b]">{title}</span>
      <span
        className={`text-[13.5px] font-semibold ${
          warn ? "text-[#d97706]" : "text-[#0f172a]"
        }`}
      >
        {value}
      </span>
      <span className="truncate text-[10px] text-[#64748b]">{subtitle}</span>
    </Tag>
  );
}
