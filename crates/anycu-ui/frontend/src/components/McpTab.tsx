import type { McpClientInfo } from "../types";

interface McpTabProps {
  clients: McpClientInfo[];
  selectedClientId: string;
  onSelectClient: (id: string) => void;
  onCopyConfig: (client: McpClientInfo) => void;
}

export function McpTab({
  clients,
  selectedClientId,
  onSelectClient,
  onCopyConfig,
}: McpTabProps) {
  const activeClient =
    clients.find((c) => c.id === selectedClientId) ?? clients[0] ?? null;

  return (
    <div className="h-full w-full overflow-y-auto bg-[#f5f7fa] p-[18px]">
      <div className="mx-auto flex max-w-[604px] flex-col gap-[11px]">
        <div className="flex items-center justify-between gap-2">
          <div className="flex flex-col gap-[2px]">
            <h1 className="m-0 text-[15px] font-semibold tracking-[-0.01em] text-[#0f172a]">
              MCP 智能体一键接入
            </h1>
            <p className="m-0 text-[11.5px] text-[#64748b]">
              双轨工具设计 + 自举说明，接入后即可零抢占驱动桌面与浏览器
            </p>
          </div>
          <span className="shrink-0 rounded-full border border-[#bfdbfe] bg-[#eff6ff] px-[8px] py-[2px] text-[10.5px] font-medium text-[#0a66ff]">
            17 工具就绪
          </span>
        </div>

        <div className="grid w-full grid-cols-5 gap-[8px]">
          {clients.map((client) => {
            const selected = activeClient?.id === client.id;
            return (
              <button
                key={client.id}
                type="button"
                onClick={() => onSelectClient(client.id)}
                className={`flex cursor-pointer flex-col items-start gap-[5px] rounded-[10px] border p-[9px] text-left transition ${
                  selected
                    ? "border-[#0a66ff] bg-white shadow-[0_1px_2px_rgba(10,102,255,0.12)]"
                    : "border-black/[0.07] bg-white/80 hover:border-black/[0.15] hover:bg-white"
                }`}
              >
                <span className="w-full truncate text-[12px] font-medium text-[#0f172a]">
                  {client.label}
                </span>
                <span
                  className={`rounded-full border px-[6px] py-[1px] text-[10px] font-medium ${
                    client.installed
                      ? "border-[#bbf7d0] bg-[#dcfce7] text-[#15803d]"
                      : "border-black/[0.07] bg-[#f1f5f9] text-[#64748b]"
                  }`}
                >
                  {client.installed ? "已配置" : "未配置"}
                </span>
              </button>
            );
          })}
        </div>

        {activeClient && (
          <div
            key={activeClient.id}
            className="flex w-full flex-col overflow-hidden rounded-[12px] border border-black/[0.07] bg-white shadow-[0_1px_2px_rgba(15,23,42,0.03)]"
          >
            <div className="flex h-[38px] w-full items-center justify-between border-b border-black/[0.05] bg-[#f8fafc] px-[12px]">
              <div className="flex min-w-0 items-center gap-[7px]">
                <span className="truncate font-mono text-[11px] text-[#334155]">
                  {activeClient.hint_path}
                </span>
                {activeClient.installed && (
                  <span className="shrink-0 rounded-full border border-[#bbf7d0] bg-[#dcfce7] px-[7px] py-[1px] text-[10px] font-medium text-[#15803d]">
                    ✓ 已接入
                  </span>
                )}
              </div>
              <button
                type="button"
                onClick={() => onCopyConfig(activeClient)}
                className="shrink-0 cursor-pointer rounded-[6px] border border-black/[0.09] bg-white px-[9px] py-[3.5px] text-[11px] font-medium text-[#1e293b] transition hover:bg-[#f1f5f9]"
              >
                复制配置
              </button>
            </div>
            <div className="flex flex-col gap-[3px] overflow-x-auto bg-white p-[12px] font-mono">
              {activeClient.snippet.split("\n").map((line, idx) => (
                <div key={idx} className="flex items-center gap-[12px] text-[11px]">
                  <span className="w-[16px] shrink-0 text-right text-[10.5px] text-[#94a3b8]">
                    {idx + 1}
                  </span>
                  <span className="select-text whitespace-pre text-[#1e293b]">
                    {line}
                  </span>
                </div>
              ))}
            </div>
          </div>
        )}

        <div className="grid w-full grid-cols-3 gap-[9px]">
          <CapCard
            title="15 原子工具"
            desc="observe · click · drag · paste(files) · browser_tab"
          />
          <CapCard
            title="QuickJS REPL"
            desc="run_script 批处理 + sleep / waitFor / waitUntilUnlocked"
          />
          <CapCard
            title="--background 常驻"
            desc="MCP 自动拉起守护进程并静默驻留托盘"
          />
        </div>
      </div>
    </div>
  );
}

function CapCard({ title, desc }: { title: string; desc: string }) {
  return (
    <div className="flex flex-col gap-[3px] rounded-[10px] border border-black/[0.07] bg-white p-[11px] shadow-[0_1px_2px_rgba(15,23,42,0.03)]">
      <span className="text-[12px] font-medium text-[#0f172a]">{title}</span>
      <span className="text-[10.5px] leading-[1.45] text-[#64748b]">{desc}</span>
    </div>
  );
}
