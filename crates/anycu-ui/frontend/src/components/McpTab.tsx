import { Check, Copy } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { getMcpConfigForClient } from "../api";
import type { McpClientId } from "../types";

interface McpTabProps {
  configJson: string;
  exePath?: string;
  onCopyConfig: (configJson: string) => void;
}

const MCP_CLIENTS: { id: McpClientId; label: string; hintPath: string }[] = [
  { id: "antigravity", label: "Antigravity", hintPath: "~/.gemini/config/mcp_config.json" },
  { id: "claude", label: "Claude Code", hintPath: "~/.claude.json" },
  { id: "cursor", label: "Cursor", hintPath: "~/.cursor/mcp.json" },
  { id: "codex", label: "Codex", hintPath: "~/.codex/config.toml" },
  { id: "opencode", label: "OpenCode", hintPath: "~/.config/opencode/opencode.json" },
];

export function McpTab({ configJson, exePath, onCopyConfig }: McpTabProps) {
  const [selectedClient, setSelectedClient] = useState<McpClientId>("antigravity");
  const [renderedConfig, setRenderedConfig] = useState(configJson);
  const [loadingClient, setLoadingClient] = useState(false);
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    if (selectedClient === "antigravity") {
      setRenderedConfig(configJson);
    }
  }, [configJson, selectedClient]);

  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
      }
    };
  }, []);

  const handleSelectClient = (client: McpClientId) => {
    setSelectedClient(client);
    setLoadingClient(true);
    getMcpConfigForClient(client, exePath)
      .then((snippet) => {
        setRenderedConfig(snippet);
      })
      .catch(() => {
        setRenderedConfig(configJson);
      })
      .finally(() => setLoadingClient(false));
  };

  const handleCopy = () => {
    const payload = renderedConfig || configJson;
    onCopyConfig(payload);
    setCopied(true);
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
    }
    timerRef.current = window.setTimeout(() => {
      setCopied(false);
    }, 1800);
  };

  const activeMeta = MCP_CLIENTS.find((c) => c.id === selectedClient) ?? MCP_CLIENTS[0];

  return (
    <div className="h-full w-full overflow-y-auto bg-[#f5f7fa] p-[22px]">
      <div className="mx-auto flex max-w-[580px] flex-col gap-[12px]">
        <div className="flex flex-col gap-[4px]">
          <p className="m-0 text-[13px] font-medium text-[#334155]">
            选择客户端并复制下方 MCP 配置，即可连接 anyCu 本地服务
          </p>
          <p className="m-0 text-[11.5px] text-[#64748b]">
            单个 <code className="rounded bg-[#e9edf3] px-[4px] py-[1px] font-mono text-[11px] text-[#0f172a]">anycu mcp</code> 服务统一提供 桌面 AX + 隐身浏览器 Stealth CDP + 手机 / 安卓模拟器 全部工具，无需额外挂载独立 mobile-mcp。
          </p>
        </div>

        {/* Client Selector */}
        <div className="flex flex-wrap items-center gap-[5px]">
          {MCP_CLIENTS.map((client) => {
            const active = selectedClient === client.id;
            return (
              <button
                key={client.id}
                type="button"
                onClick={() => handleSelectClient(client.id)}
                className={`cursor-pointer rounded-full px-[10px] py-[4px] text-[11.5px] font-medium transition ${
                  active
                    ? "bg-[#0a66ff] text-white shadow-2xs"
                    : "border border-black/[0.08] bg-white text-[#475569] hover:bg-[#eef2f7] hover:text-[#0f172a]"
                }`}
              >
                {client.label}
              </button>
            );
          })}
        </div>

        <div className="flex w-full flex-col gap-[14px] rounded-[14px] border border-black/[0.07] bg-white p-[18px] shadow-[0_1px_3px_rgba(15,23,42,0.04)]">
          <div className="flex items-center justify-between gap-2 border-b border-black/[0.05] pb-[8px]">
            <span className="text-[11.5px] font-medium text-[#0f172a]">
              {activeMeta.label} 配置片段
            </span>
            <span className="font-mono text-[10.5px] text-[#64748b]">
              {activeMeta.hintPath}
            </span>
          </div>

          <pre className="m-0 overflow-x-auto select-text whitespace-pre-wrap break-all font-mono text-[12px] leading-[1.6] text-[#1e293b]">
            {loadingClient ? "正在生成配置…" : renderedConfig || configJson}
          </pre>

          <div className="flex items-center justify-between gap-2">
            <span className="text-[10.5px] text-[#64748b]">
              也可运行 <code className="font-mono text-[#334155]">anycu install-mcp --client {selectedClient}</code> 自动写入
            </span>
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
