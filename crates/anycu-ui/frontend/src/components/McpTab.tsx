import { Check, Copy } from "lucide-react";
import { useEffect, useRef, useState } from "react";

interface McpTabProps {
  configJson: string;
  onCopyConfig: (configJson: string) => void;
}

export function McpTab({ configJson, onCopyConfig }: McpTabProps) {
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
      }
    };
  }, []);

  const handleCopy = () => {
    onCopyConfig(configJson);
    setCopied(true);
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
    }
    timerRef.current = window.setTimeout(() => {
      setCopied(false);
    }, 1800);
  };

  return (
    <div className="h-full w-full overflow-y-auto bg-[#f5f7fa] p-[22px]">
      <div className="mx-auto flex max-w-[580px] flex-col gap-[14px]">
        <p className="m-0 text-[13px] font-medium text-[#334155]">
          复制下方 MCP 配置指令并发送给你的 Agent，让它自行完成连接
        </p>

        <div className="flex w-full flex-col gap-[16px] rounded-[14px] border border-black/[0.07] bg-white p-[18px] shadow-[0_1px_3px_rgba(15,23,42,0.04)]">
          <pre className="m-0 overflow-x-auto select-text whitespace-pre-wrap break-all font-mono text-[12.5px] leading-[1.6] text-[#1e293b]">
            {configJson}
          </pre>

          <div className="flex justify-end">
            <button
              type="button"
              onClick={handleCopy}
              className="inline-flex cursor-pointer items-center gap-[6px] rounded-[8px] border border-black/[0.1] bg-[#f8fafc] px-[12px] py-[6px] text-[12px] font-medium text-[#0f172a] transition hover:bg-[#eef2f7] active:bg-[#e2e8f0]"
            >
              {copied ? (
                <>
                  <Check className="h-[14px] w-[14px] text-[#16a34a]" />
                  <span>已复制</span>
                </>
              ) : (
                <>
                  <Copy className="h-[14px] w-[14px] text-[#475569]" />
                  <span>复制配置</span>
                </>
              )}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
