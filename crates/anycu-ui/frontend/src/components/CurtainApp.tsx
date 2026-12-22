import { useEffect, useRef, useState } from "react";
import { Lock, ShieldCheck } from "lucide-react";
import {
  getBootstrapState,
  listenEvent,
  setPrivacyCurtain,
  triggerCurtainRelock,
  type HudSnapshot,
} from "../api";

export function CurtainApp() {
  const [armed, setArmed] = useState(false);
  const [summary, setSummary] = useState("anyCu 正在后台零抢占运行");
  const startPointerRef = useRef<{ x: number; y: number } | null>(null);
  const relockingRef = useRef(false);

  useEffect(() => {
    let disposed = false;
    getBootstrapState()
      .then((boot) => {
        if (!disposed && boot.summary) setSummary(boot.summary);
      })
      .catch(() => {});

    const unlisteners: (() => void)[] = [];
    listenEvent<HudSnapshot>("anycu://hud-status", (snap) => {
      if (snap.summary) setSummary(snap.summary);
    }).then((fn) => {
      if (disposed) fn();
      else unlisteners.push(fn);
    });

    const armTimer = window.setTimeout(() => {
      setArmed(true);
    }, 650);

    return () => {
      disposed = true;
      window.clearTimeout(armTimer);
      unlisteners.forEach((fn) => fn());
    };
  }, []);

  useEffect(() => {
    if (!armed) return;

    const trigger = () => {
      if (relockingRef.current) return;
      relockingRef.current = true;
      triggerCurtainRelock().catch(() => {
        relockingRef.current = false;
      });
    };

    const onKeyDown = (e: KeyboardEvent) => {
      e.preventDefault();
      trigger();
    };
    const onMouseDown = (e: MouseEvent) => {
      if ((e.target as HTMLElement | null)?.closest("[data-curtain-action]")) {
        return;
      }
      trigger();
    };
    const onMouseMove = (e: MouseEvent) => {
      if (!startPointerRef.current) {
        startPointerRef.current = { x: e.clientX, y: e.clientY };
        return;
      }
      const dx = Math.abs(e.clientX - startPointerRef.current.x);
      const dy = Math.abs(e.clientY - startPointerRef.current.y);
      if (dx * dx + dy * dy > 28 * 28) {
        trigger();
      }
    };

    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("mousedown", onMouseDown, true);
    window.addEventListener("mousemove", onMouseMove, true);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("mousedown", onMouseDown, true);
      window.removeEventListener("mousemove", onMouseMove, true);
    };
  }, [armed]);

  return (
    <div className="flex h-full w-full flex-col items-center justify-center bg-[#090d16]/94 px-6 text-white backdrop-blur-2xl">
      <div className="flex max-w-[460px] flex-col items-center gap-4 rounded-[20px] border border-white/12 bg-white/[0.05] px-8 py-7 text-center shadow-[0_24px_80px_rgba(0,0,0,0.55)]">
        <div className="relative flex h-14 w-14 items-center justify-center rounded-[15px] p-[2px] shadow-[0_8px_28px_rgba(14,116,255,0.38)] ring-1 ring-sky-300/30">
          <img
            src="/app-icon.png"
            alt="anyCu"
            draggable={false}
            className="h-full w-full select-none rounded-[13px] object-cover"
          />
          <span className="absolute -bottom-1 -right-1 flex h-5 w-5 items-center justify-center rounded-full border border-white/20 bg-[#0a66ff] text-white shadow-md">
            <ShieldCheck className="h-3 w-3" />
          </span>
        </div>

        <div className="flex flex-col gap-1.5">
          <h1 className="m-0 text-[18px] font-semibold tracking-[-0.015em] text-white">
            anyCu 离开隐私保护模式已开启
          </h1>
          <p className="m-0 text-[13px] leading-[1.55] text-slate-300">
            {armed
              ? "anyCu 正在后台零抢占运行 · 触碰任意键鼠立即锁定系统"
              : "正在激活防窥遮罩与防息屏保护…"}
          </p>
        </div>

        <div className="w-full rounded-[10px] border border-white/10 bg-black/25 px-3.5 py-2.5 text-[12px] text-slate-200">
          当前状态：{summary}
        </div>

        <div className="flex items-center gap-2.5 pt-1" data-curtain-action>
          <button
            type="button"
            onClick={() => triggerCurtainRelock().catch(() => {})}
            className="inline-flex cursor-pointer items-center gap-1.5 rounded-[9px] bg-[#0a66ff] px-4 py-2 text-[12.5px] font-medium text-white transition hover:bg-[#0056e0]"
          >
            <Lock className="h-3.5 w-3.5" />
            立即锁屏
          </button>
          <button
            type="button"
            onClick={() => setPrivacyCurtain(false).catch(() => {})}
            className="cursor-pointer rounded-[9px] border border-white/15 bg-white/[0.08] px-4 py-2 text-[12.5px] text-slate-200 transition hover:bg-white/[0.14]"
          >
            安全退出遮罩
          </button>
        </div>
      </div>
    </div>
  );
}
