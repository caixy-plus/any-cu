import type {
  DetectedBrowserSummary,
  TargetFilter,
  TargetId,
  TargetSummary,
} from "../types";
import { channelBadge, targetKey } from "../types";

interface TargetsTabProps {
  isMacos?: boolean;
  browsers: DetectedBrowserSummary[];
  filteredTargets: TargetSummary[];
  targetFilter: TargetFilter;
  loadingTargets: boolean;
  onChangeFilter: (f: TargetFilter) => void;
  onRefresh: () => void;
  onConnectBrowser: (stealth: boolean) => void;
  onPreviewTarget: (target: TargetId) => void;
}

export function TargetsTab({
  isMacos = false,
  browsers,
  filteredTargets,
  targetFilter,
  loadingTargets,
  onChangeFilter,
  onRefresh,
  onConnectBrowser,
  onPreviewTarget,
}: TargetsTabProps) {
  const filters: { id: TargetFilter; label: string }[] = [
    { id: "all", label: "全部" },
    { id: "browser", label: "浏览器 DOM" },
    { id: "desktop", label: "桌面 AX" },
  ];

  return (
    <div className="h-full w-full overflow-y-auto bg-[#f5f7fa] p-[18px]">
      <div className="mx-auto flex max-w-[604px] flex-col gap-[11px]">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-col gap-[2px]">
            <h1 className="m-0 text-[15px] font-semibold tracking-[-0.01em] text-[#0f172a]">
              在线窗口与无扩展浏览器
            </h1>
            <p className="m-0 text-[11.5px] text-[#64748b]">
              {isMacos
                ? "通过 macOS 系统状态栏录屏指示器可随时预览后台捕获窗口"
                : "点「胶囊预览」可把任意后台窗口/菜单栏项调入右上角浮窗"}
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

        <div className="flex w-full flex-col rounded-[12px] border border-black/[0.07] bg-white shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
          <div className="flex items-center justify-between border-b border-black/[0.05] px-[14px] py-[9px]">
            <span className="text-[12.5px] font-medium text-[#0f172a]">
              在线目标（共 {filteredTargets.length} 项）
            </span>
            <span className="text-[10.5px] text-[#64748b]">支持菜单栏 [MenuBar] 与常规窗口</span>
          </div>
          {filteredTargets.length === 0 ? (
            <div className="py-[22px] text-center text-[11.5px] text-[#64748b]">
              {loadingTargets ? "正在扫描窗口与浏览器标签…" : "暂无在线目标"}
            </div>
          ) : (
            filteredTargets.slice(0, 40).map((t) => {
              const sub = t.url && t.url.length > 0 ? t.url : t.title;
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
