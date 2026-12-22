import { useEffect, useState } from "react";
import {
  getBootstrapState,
  listenEvent,
  openDashboard,
  setHudExpanded,
  togglePause,
  triggerHudPermissionGuide,
  emergencyStop,
  type HudSnapshot,
  type PreviewFramePayload,
} from "../api";
import { channelBadge } from "../types";

export function HudApp() {
  const [hud, setHud] = useState<HudSnapshot>({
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
  });
  const [preview, setPreview] = useState<PreviewFramePayload | null>(null);
  const [expandEpoch, setExpandEpoch] = useState(0);

  useEffect(() => {
    let mounted = true;
    getBootstrapState()
      .then((boot) => {
        if (mounted) {
          setHud(boot.hud);
        }
      })
      .catch(() => {});

    let disposed = false;
    const unlisteners: (() => void)[] = [];
    const registerUnlisten = (fn: () => void) => {
      if (disposed) fn();
      else unlisteners.push(fn);
    };

    listenEvent<HudSnapshot>("anycu://hud-status", (payload) => {
      setHud((prev) => {
        if (!prev.expanded && payload.expanded) {
          setExpandEpoch((n) => n + 1);
        }
        return payload;
      });
      if (!payload.expanded) {
        setPreview(null);
      }
    }).then(registerUnlisten);

    listenEvent<PreviewFramePayload>("anycu://preview-frame", (frame) => {
      setPreview(frame);
    }).then(registerUnlisten);

    return () => {
      mounted = false;
      disposed = true;
      unlisteners.forEach((fn) => fn());
    };
  }, []);

  const dotColor = (() => {
    switch (hud.state) {
      case "idle":
        return "bg-[#94a3b8]";
      case "active_desktop":
        return "bg-[#16a34a]";
      case "active_browser":
        return "bg-[#0a66ff]";
      case "permission_alert":
        return "bg-[#f59e0b]";
      case "paused":
        return "bg-[#dc2626]";
    }
  })();

  const isActiveWork =
    hud.state === "active_desktop" || hud.state === "active_browser";

  const handleToggleExpand = () => {
    const next = !hud.expanded;
    if (next) {
      setExpandEpoch((n) => n + 1);
    } else {
      setPreview(null);
    }
    setHud((prev) => ({ ...prev, expanded: next }));
    setHudExpanded(next).catch(() => {});
  };

  return (
    <div
      className={`flex h-full w-full flex-col overflow-hidden border border-[#d8e0eb] bg-white/92 backdrop-blur-xl transition-all ${
        hud.expanded ? "rounded-[18px]" : "rounded-[22px]"
      } shadow-[0_8px_24px_rgba(15,23,42,0.12)]`}
    >
      {/* Header strip */}
      <div className="anim-hud-in flex h-[44px] w-full shrink-0 items-center justify-between gap-[8px] px-[12px]">
        <div
          data-tauri-drag-region
          className="flex min-w-0 flex-1 cursor-grab items-center gap-[8px] overflow-hidden active:cursor-grabbing"
        >
          <span
            className={`h-[8px] w-[8px] shrink-0 rounded-full ${dotColor} ${
              isActiveWork ? "anim-pulse-soft" : ""
            }`}
          />
          <span className="shrink-0 rounded-[4px] bg-[#e8f1ff] px-[6px] py-[2px] text-[10px] font-semibold text-[#0a66ff]">
            {channelBadge(hud.active_channel)}
          </span>
          <span className="min-w-0 truncate text-[12px] text-[#1e293b]">
            {hud.target_label ? `${hud.target_label} · ` : ""}
            {hud.summary}
          </span>
        </div>

        <div className="flex shrink-0 items-center gap-[5px]">
          {hud.missing_permission && (
            <button
              type="button"
              onClick={() => triggerHudPermissionGuide(hud.missing_permission!)}
              className="cursor-pointer rounded-[6px] border border-[#fde68a] bg-[#fef3c7] px-[8px] py-[3px] text-[11px] font-medium text-[#b45309] transition hover:bg-[#fde68a] active:bg-[#fcd34d]"
            >
              授权
            </button>
          )}
          <button
            type="button"
            onClick={() => openDashboard()}
            className="cursor-pointer rounded-[6px] bg-[#f1f5f9] px-[7px] py-[3px] text-[11px] text-[#475569] transition hover:bg-[#e2e8f0] hover:text-[#0f172a] active:bg-[#cbd5e1]"
          >
            主控
          </button>
          <button
            type="button"
            onClick={() => togglePause()}
            className={`cursor-pointer rounded-[6px] border px-[7px] py-[3px] text-[11px] transition ${
              hud.paused
                ? "border-[#bbf7d0] bg-[#dcfce7] text-[#15803d] hover:bg-[#bbf7d0]"
                : "border-[#f1f5f9] bg-[#f1f5f9] text-[#475569] hover:bg-[#e2e8f0]"
            }`}
          >
            {hud.paused ? "继续" : "暂停"}
          </button>
          <button
            type="button"
            onClick={handleToggleExpand}
            className={`cursor-pointer rounded-[6px] border px-[7px] py-[3px] text-[11px] font-medium transition ${
              hud.expanded
                ? "border-[#0a66ff] bg-[#0a66ff] text-white hover:bg-[#0056e0]"
                : "border-[#bfdbfe] bg-[#eff6ff] text-[#0a66ff] hover:bg-[#dcebff]"
            }`}
          >
            {hud.expanded ? "收起" : "预览"}
          </button>
        </div>
      </div>

      {/* Expanded Preview Body */}
      {hud.expanded && (
        <div
          key={expandEpoch}
          className="anim-hud-expand flex flex-1 flex-col gap-[8px] px-[12px] pb-[10px]"
        >
          <div className="relative flex h-[156px] w-full items-center justify-center overflow-hidden rounded-[10px] border border-[#cbd5e1] bg-[#f1f5f9]">
            {preview ? (
              <img
                src={`data:image/png;base64,${preview.png_base64}`}
                alt="target preview"
                className="h-full w-full object-contain"
              />
            ) : (
              <span className="px-3 text-center text-[11px] text-[#64748b]">
                等待目标画面（展开期间保持显示，收起后空闲自动隐去）
              </span>
            )}
            {(preview?.highlight_norm ?? hud.highlight_norm) && (
              <div
                className="pointer-events-none absolute rounded-[4px] border-2 border-[#0a66ff]"
                style={{
                  left: `${(preview?.highlight_norm ?? hud.highlight_norm)!.x * 100}%`,
                  top: `${(preview?.highlight_norm ?? hud.highlight_norm)!.y * 100}%`,
                  width: `${Math.max(4, (preview?.highlight_norm ?? hud.highlight_norm)!.width * 100)}%`,
                  height: `${Math.max(4, (preview?.highlight_norm ?? hud.highlight_norm)!.height * 100)}%`,
                }}
              />
            )}
          </div>

          <div className="flex flex-1 flex-col gap-[4px] overflow-hidden">
            {hud.recent_rows.slice(0, 3).map((row, idx) => (
              <div
                key={`${idx}-${row.summary}`}
                className="flex items-center justify-between gap-[8px] text-[11px] text-[#475569]"
              >
                <span className="min-w-0 truncate">
                  [{channelBadge(row.channel)}] {row.summary}
                </span>
                <span className="shrink-0 font-mono text-[#64748b]">
                  {row.elapsed_ms != null ? `${row.elapsed_ms}ms` : ""}
                </span>
              </div>
            ))}
          </div>

          <div className="flex items-center justify-between pt-[2px]">
            <button
              type="button"
              onClick={() =>
                triggerHudPermissionGuide(
                  hud.missing_permission ?? "screen_recording"
                )
              }
              className="cursor-pointer rounded-[7px] border border-[#cbd5e1] bg-[#f1f5f9] px-[9px] py-[4px] text-[11px] text-[#475569] transition hover:bg-[#e2e8f0] hover:text-[#0f172a]"
            >
              权限引导
            </button>
            <button
              type="button"
              onClick={() => emergencyStop()}
              className="cursor-pointer rounded-[7px] bg-[#dc2626] px-[11px] py-[4px] text-[11px] font-medium text-white transition hover:bg-[#b91c1c] active:bg-[#991b1b]"
            >
              全部急停
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
