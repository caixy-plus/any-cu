use std::path::PathBuf;
use std::sync::Arc;

use anycu_core::{
    ActionChannelPreference, ActionRequest, BrowserTabAction, DaemonRequest, DaemonResponse,
    MouseButton, ObservationMode, ObservationView, PasteFormat, Point, Rect, ScreenshotId,
    SnapshotId, TargetId, TargetLocator, WorkspaceAction,
};
use anycu_daemon::{AnyCuEngine, send_ipc_request};
use async_trait::async_trait;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    schemars,
    service::RequestContext,
    tool, tool_handler, tool_router,
};
use serde::Deserialize;

use crate::instructions::{MCP_GUIDE_MARKDOWN, MCP_INSTRUCTIONS};

#[async_trait]
pub trait DaemonClient: Send + Sync {
    async fn send(&self, req: DaemonRequest) -> Result<DaemonResponse, String>;
}

pub struct InProcessDaemonClient {
    engine: Arc<AnyCuEngine>,
}

impl InProcessDaemonClient {
    pub fn new(engine: Arc<AnyCuEngine>) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl DaemonClient for InProcessDaemonClient {
    async fn send(&self, req: DaemonRequest) -> Result<DaemonResponse, String> {
        Ok(self.engine.dispatch(req).await)
    }
}

pub struct IpcDaemonClient {
    socket_path: Option<PathBuf>,
}

impl IpcDaemonClient {
    pub fn new(socket_path: Option<PathBuf>) -> Self {
        Self { socket_path }
    }
}

#[async_trait]
impl DaemonClient for IpcDaemonClient {
    async fn send(&self, req: DaemonRequest) -> Result<DaemonResponse, String> {
        send_ipc_request(self.socket_path.as_deref(), &req)
            .await
            .map_err(|e| e.to_string())
    }
}

#[derive(Clone)]
pub struct AnyCuMcpServer {
    client: Arc<dyn DaemonClient>,
    pub tool_router: ToolRouter<Self>,
}

impl AnyCuMcpServer {
    pub fn new(client: Arc<dyn DaemonClient>) -> Self {
        Self {
            client,
            tool_router: Self::tool_router(),
        }
    }

    async fn call_daemon(&self, req: DaemonRequest) -> Result<DaemonResponse, McpError> {
        self.client
            .send(req)
            .await
            .map_err(|e| McpError::internal_error(format!("anyCu daemon IPC error: {e}"), None))
    }
}

fn json_result(val: &impl serde::Serialize) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string_pretty(val)
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn build_locator(
    ref_id: Option<String>,
    snapshot_id: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    screenshot_id: Option<String>,
    selector: Option<String>,
) -> Result<TargetLocator, McpError> {
    if let (Some(r), Some(s)) = (ref_id, snapshot_id) {
        return Ok(TargetLocator::Ref {
            ref_id: r,
            snapshot_id: SnapshotId(s),
        });
    }
    if let (Some(px), Some(py), Some(shot)) = (x, y, screenshot_id) {
        return Ok(TargetLocator::Coords {
            x: px,
            y: py,
            screenshot_id: ScreenshotId(shot),
        });
    }
    if let Some(css) = selector {
        return Ok(TargetLocator::Semantic {
            role: None,
            name: None,
            label: None,
            placeholder: None,
            css: Some(css),
        });
    }
    Err(McpError::invalid_params(
        "grounded locator required: provide (ref_id + snapshot_id) OR (x + y + screenshot_id) OR selector",
        None,
    ))
}

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct ListTargetsParams {
    /// If true (default), lists only running apps alongside windows, browser tabs, and workspaces.
    pub running_only: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LaunchAppParams {
    /// Bundle ID, executable name, or path of the app to launch in background.
    pub app_id: String,
    /// Launch inside an isolated background workspace instead of host desktop.
    pub isolated: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ObserveParams {
    pub target: TargetId,
    /// "tree" | "image" | "full" (default "full").
    pub mode: Option<ObservationMode>,
    /// "compact" | "interactive" (default "compact").
    pub view: Option<ObservationView>,
    pub filter: Option<String>,
    pub rect: Option<Rect>,
    pub disable_diff: Option<bool>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    /// Fast JPEG Q80 encoding (1280px max width, ~45KB, <4ms) via sliding burst stream.
    pub fast_jpeg: Option<bool>,
    /// None = auto ANE/WinRT OCR fallback when AX/UIA tree is sparse (< 6 interactive nodes); Some(true/false) forces or skips OCR.
    pub include_ocr: Option<bool>,
    /// Annotate screenshot with numbered Set-of-Mark badges `[N]` matching node refs.
    pub som: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClickParams {
    pub target: TargetId,
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub screenshot_id: Option<String>,
    pub selector: Option<String>,
    pub button: Option<MouseButton>,
    pub count: Option<u8>,
    pub hold_ms: Option<u64>,
    pub channel_pref: Option<ActionChannelPreference>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct TypeTextParams {
    pub target: TargetId,
    pub text: String,
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub screenshot_id: Option<String>,
    pub selector: Option<String>,
    pub clear: Option<bool>,
    pub submit: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SetValueParams {
    pub target: TargetId,
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub screenshot_id: Option<String>,
    pub selector: Option<String>,
    pub value: String,
    pub autosubmit: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PasteParams {
    pub target: TargetId,
    pub text: String,
    pub format: Option<PasteFormat>,
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PressKeyParams {
    pub target: TargetId,
    /// Key chord or space-separated sequence, e.g. "cmd+f" or "ctrl+a backspace".
    pub keys: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScrollParams {
    pub target: TargetId,
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub page: Option<f64>,
    pub dx: Option<f64>,
    pub dy: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SelectParams {
    pub target: TargetId,
    pub ref_id: Option<String>,
    pub snapshot_id: Option<String>,
    pub selector: Option<String>,
    pub value: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DragParams {
    pub target: TargetId,
    pub from: Point,
    pub to: Point,
    pub screenshot_id: String,
    pub steps: Option<u16>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BrowserTabParams {
    #[serde(flatten)]
    pub action: BrowserTabAction,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BrowserEvalParams {
    pub target: TargetId,
    /// JavaScript expression evaluated inside an isolated world (no Runtime.enable leak).
    pub code: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkspaceParams {
    #[serde(flatten)]
    pub action: WorkspaceAction,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RunScriptParams {
    /// JavaScript code executed in embedded QuickJS kernel with `anycu` async SDK.
    pub code: String,
    /// "persistent" (default) or "cell".
    pub scope: Option<String>,
    /// Execution timeout in milliseconds (default 30000, max 45000).
    pub timeout_ms: Option<u64>,
}

#[tool_router]
impl AnyCuMcpServer {
    #[tool(description = "List running apps, desktop windows, connected browser tabs, and isolated workspaces.")]
    async fn list_targets(
        &self,
        Parameters(p): Parameters<ListTargetsParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ListTargets {
                running_only: p.running_only.unwrap_or(true),
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Launch an app in the background without stealing focus, or inside an isolated workspace.")]
    async fn launch_app(
        &self,
        Parameters(p): Parameters<LaunchAppParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::LaunchApp {
                app_id: p.app_id,
                isolated: p.isolated.unwrap_or(false),
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Observe a desktop window or browser tab (UI tree + diff + occlusion-safe screenshot). Returns snapshot_id and screenshot_id for grounded actions.")]
    async fn observe(
        &self,
        Parameters(p): Parameters<ObserveParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::Observe {
                target: p.target,
                mode: p.mode.unwrap_or_default(),
                view: p.view.unwrap_or_default(),
                filter: p.filter,
                rect: p.rect,
                disable_diff: p.disable_diff.unwrap_or(false),
                offset: p.offset.unwrap_or(0),
                limit: p.limit.unwrap_or(300),
                fast_jpeg: p.fast_jpeg.unwrap_or(false),
                include_ocr: p.include_ocr,
                som: p.som.unwrap_or(false),
            })
            .await?;

        match resp {
            DaemonResponse::Observed(mut obs) => {
                let img = obs.image_png_base64.take();
                let mime = obs
                    .image_mime
                    .clone()
                    .unwrap_or_else(|| "image/png".to_string());
                let mut blocks = Vec::new();
                let summary = serde_json::to_string_pretty(&obs)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                blocks.push(ContentBlock::text(summary));
                if let Some(b64) = img
                    && !b64.is_empty()
                {
                    blocks.push(ContentBlock::image(b64, mime));
                }
                Ok(CallToolResult::success(blocks))
            }
            other => json_result(&other),
        }
    }

    #[tool(description = "Click a grounded UI/DOM element by ref_id+snapshot_id, x+y+screenshot_id, or selector without moving physical mouse or stealing focus.")]
    async fn click(
        &self,
        Parameters(p): Parameters<ClickParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = build_locator(
            p.ref_id,
            p.snapshot_id,
            p.x,
            p.y,
            p.screenshot_id,
            p.selector,
        )?;
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Click {
                    target: p.target,
                    locator,
                    button: p.button.unwrap_or_default(),
                    count: p.count.unwrap_or(1),
                    hold_ms: p.hold_ms.unwrap_or(35),
                    channel_pref: p.channel_pref.unwrap_or_default(),
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Type text in the background into a grounded target or current target focus.")]
    async fn type_text(
        &self,
        Parameters(p): Parameters<TypeTextParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = if p.ref_id.is_some() || p.x.is_some() || p.selector.is_some() {
            Some(build_locator(
                p.ref_id,
                p.snapshot_id,
                p.x,
                p.y,
                p.screenshot_id,
                p.selector,
            )?)
        } else {
            None
        };
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::TypeText {
                    target: p.target,
                    locator,
                    text: p.text,
                    clear: p.clear.unwrap_or(false),
                    submit: p.submit.unwrap_or(false),
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Directly replace value of a grounded input/control via AX/UIA/DOM without typing keystrokes.")]
    async fn set_value(
        &self,
        Parameters(p): Parameters<SetValueParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = build_locator(
            p.ref_id,
            p.snapshot_id,
            p.x,
            p.y,
            p.screenshot_id,
            p.selector,
        )?;
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::SetValue {
                    target: p.target,
                    locator,
                    value: p.value,
                    autosubmit: p.autosubmit.unwrap_or(false),
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Clipboard-guarded background paste supporting Unicode/CJK/Markdown/HTML without overwriting user's newer copies.")]
    async fn paste(
        &self,
        Parameters(p): Parameters<PasteParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = if let (Some(r), Some(s)) = (p.ref_id, p.snapshot_id) {
            Some(TargetLocator::Ref {
                ref_id: r,
                snapshot_id: SnapshotId(s),
            })
        } else {
            None
        };
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Paste {
                    target: p.target,
                    locator,
                    text: p.text,
                    format: p.format.unwrap_or_default(),
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Send keyboard shortcuts or key sequences (e.g. 'cmd+f' or 'ctrl+a backspace') to a background target.")]
    async fn press_key(
        &self,
        Parameters(p): Parameters<PressKeyParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::PressKey {
                    target: p.target,
                    keys: p.keys,
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Scroll a background window or browser tab by page count (+up/-down) or pixel deltas.")]
    async fn scroll(
        &self,
        Parameters(p): Parameters<ScrollParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = if let (Some(r), Some(s)) = (p.ref_id, p.snapshot_id) {
            Some(TargetLocator::Ref {
                ref_id: r,
                snapshot_id: SnapshotId(s),
            })
        } else {
            None
        };
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Scroll {
                    target: p.target,
                    locator,
                    page: p.page,
                    dx: p.dx,
                    dy: p.dy,
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Select an option or item on a grounded control.")]
    async fn select(
        &self,
        Parameters(p): Parameters<SelectParams>,
    ) -> Result<CallToolResult, McpError> {
        let locator = build_locator(p.ref_id, p.snapshot_id, None, None, None, p.selector)?;
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Select {
                    target: p.target,
                    locator,
                    value: p.value,
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Drag between screenshot coordinates on a grounded target.")]
    async fn drag(
        &self,
        Parameters(p): Parameters<DragParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Drag {
                    target: p.target,
                    from: p.from,
                    to: p.to,
                    screenshot_id: ScreenshotId(p.screenshot_id),
                    steps: p.steps.unwrap_or(12),
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Manage background stealth browser tabs (open, attach, goto, back, forward, reload, close, wait_for, handle_dialog, upload_file, set_download_behavior, cdp).")]
    async fn browser_tab(
        &self,
        Parameters(p): Parameters<BrowserTabParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::BrowserTab {
                    tab_action: p.action,
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Evaluate JavaScript inside an isolated world in a browser tab without triggering Runtime.enable anti-bot leaks.")]
    async fn browser_eval(
        &self,
        Parameters(p): Parameters<BrowserEvalParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::BrowserEval {
                    target: p.target,
                    code: p.code,
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Create, list, launch into, or stop isolated background workspaces for stubborn desktop apps.")]
    async fn workspace(
        &self,
        Parameters(p): Parameters<WorkspaceParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::ExecuteAction {
                request: ActionRequest::Workspace {
                    workspace_action: p.action,
                },
            })
            .await?;
        json_result(&resp)
    }

    #[tool(description = "Inspect anyCu runtime version, OS permissions status, connected stealth browsers, and zero-hijack enforcement status.")]
    pub async fn service_info(&self) -> Result<CallToolResult, McpError> {
        let resp = self.call_daemon(DaemonRequest::ServiceInfo).await?;
        json_result(&resp)
    }

    #[tool(description = "Run multi-step async JavaScript inside the embedded QuickJS kernel with `anycu` SDK and automatic `_meta.receipts` auditing.")]
    pub async fn run_script(
        &self,
        Parameters(p): Parameters<RunScriptParams>,
    ) -> Result<CallToolResult, McpError> {
        let resp = self
            .call_daemon(DaemonRequest::RunScript {
                code: p.code,
                scope: p.scope,
                timeout_ms: p.timeout_ms,
            })
            .await?;

        match resp {
            DaemonResponse::ScriptResult {
                ok,
                console,
                value,
                images_png_base64,
                meta,
                error,
            } => {
                let mut blocks = Vec::new();
                let payload = serde_json::json!({
                    "ok": ok,
                    "console": console,
                    "value": value,
                    "error": error,
                    "_meta": meta,
                });
                blocks.push(ContentBlock::text(
                    serde_json::to_string_pretty(&payload).unwrap_or_default(),
                ));
                for b64 in images_png_base64 {
                    blocks.push(ContentBlock::image(b64, "image/png"));
                }
                if ok {
                    Ok(CallToolResult::success(blocks))
                } else {
                    Ok(CallToolResult::error(blocks))
                }
            }
            other => json_result(&other),
        }
    }

    #[tool(description = "Reset the persistent QuickJS script kernel state.")]
    async fn reset_script(&self) -> Result<CallToolResult, McpError> {
        let resp = self.call_daemon(DaemonRequest::ResetScript).await?;
        json_result(&resp)
    }
}

#[tool_handler]
impl ServerHandler for AnyCuMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new("anycu", env!("CARGO_PKG_VERSION")))
        .with_instructions(MCP_INSTRUCTIONS)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult::with_all_items(vec![
            Resource::new("anycu://guide", "anyCu Agent Guide")
                .with_description("Complete guide for anyCu 4-channel zero-hijack automation & QuickJS SDK")
                .with_mime_type("text/markdown"),
            Resource::new("anycu://status", "anyCu Live Status")
                .with_description("Current OS permissions, paused state, and connected stealth browser count")
                .with_mime_type("application/json"),
        ]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        match request.uri.as_str() {
            "anycu://guide" => Ok(ReadResourceResult::new(vec![
                ResourceContents::TextResourceContents {
                    uri: request.uri,
                    mime_type: Some("text/markdown".into()),
                    text: MCP_GUIDE_MARKDOWN.into(),
                    meta: None,
                },
            ])
            .into()),
            "anycu://status" => {
                let info = self.call_daemon(DaemonRequest::ServiceInfo).await?;
                let text = serde_json::to_string_pretty(&info)
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                Ok(ReadResourceResult::new(vec![
                    ResourceContents::TextResourceContents {
                        uri: request.uri,
                        mime_type: Some("application/json".into()),
                        text,
                        meta: None,
                    },
                ])
                .into())
            }
            other => Err(McpError::resource_not_found(other.to_string(), None)),
        }
    }
}
