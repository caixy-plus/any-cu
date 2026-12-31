use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anycu_browser::{
    BrowserDiscovery, BrowserError, BrowserManager, LaunchMode, NativeDevToolsDiscovery,
};
use anycu_core::{
    ActionChannelPreference, ActionErrorCode, ActionReceipt, ActionRequest, AnchorCache,
    AppPolicyStore, BrowserTabAction, ChannelKind, DaemonRequest, DaemonResponse, EmulatorKind,
    GridSignature, HudEvent, HudStateKind, LinkedEmulatorWindow, MobileAction, MobileBatchStep,
    MobilePlatform, NodeQuery, ObservationMode, ObservationView, ObserveResult, PasteFormat,
    PermissionKind, PermissionReminderTracker, PermissionStatus, PlaybookSpec, Point,
    PolicyDecision, Rect, RenderTreeOptions, ScreenshotId, SnapshotError, SnapshotStore,
    SystemPermissionsReport, TargetId, TargetLocator, TargetSummary, UiNode, UiTree,
    WorkspaceAction, compute_grid_signature, default_playbooks_dir, diff_dirty_roi, find_nodes,
    load_playbook_from, normalize_scroll_axes, rebase_point_for_window_move,
    rebase_rect_for_window_move, render_som_annotated_jpeg, render_tree_lines_with_options,
    render_tree_with_options, save_playbook_to, substitute_playbook_params,
};
use anycu_mobile::{
    DefaultMobileDriver, MobileError, MobileManager, classify_window_emulator_kind,
    device_to_desktop_screen, estimate_emulator_viewport, rebase_viewport,
};
use anycu_platform::{
    DesktopBackend, DesktopObserveOptions, IsolatedWorkspaceProvider, PlatformError,
    WakeAssertionGuard,
};
use anycu_script::{ScriptHost, ScriptKernel, ScriptScope};
use async_trait::async_trait;
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast};

use crate::audit::{
    AuditEntry, ObserveStageTimings, ObserveStats, now_unix_ms, record_audit_entry,
};
use crate::preview::PreviewHub;

mod reliability;

tokio::task_local! {
    static IN_SCRIPT_CALL: bool;
}

fn current_via_script() -> Option<bool> {
    IN_SCRIPT_CALL.try_with(|v| *v).ok().filter(|v| *v)
}

#[derive(Debug, Clone)]
struct StepSummary {
    op: String,
    ok: bool,
    verified: Option<bool>,
    visual_changed: Option<bool>,
    error_code: Option<String>,
}

#[derive(Default)]
struct StallDetector {
    by_target: HashMap<String, VecDeque<StepSummary>>,
    order: VecDeque<String>,
}

impl StallDetector {
    const MAX_TARGETS: usize = 64;
    const WINDOW: usize = 8;

    fn classify_and_record(&mut self, entry: &AuditEntry) -> (Option<String>, Option<u32>) {
        let key = entry
            .target
            .as_deref()
            .unwrap_or("_global")
            .to_string();
        if !self.by_target.contains_key(&key) {
            if self.by_target.len() >= Self::MAX_TARGETS
                && let Some(evict) = self.order.pop_front()
            {
                self.by_target.remove(&evict);
            }
            self.order.push_back(key.clone());
        }
        let ring = self.by_target.entry(key).or_default();
        if ring.len() >= Self::WINDOW {
            ring.pop_front();
        }
        ring.push_back(StepSummary {
            op: entry.op.clone(),
            ok: entry.ok,
            verified: entry.verified,
            visual_changed: entry.visual_changed,
            error_code: entry.error_code.clone(),
        });

        let stale_streak = ring
            .iter()
            .rev()
            .take_while(|s| {
                matches!(
                    s.error_code.as_deref(),
                    Some("StaleSnapshot" | "StaleScreenshot")
                )
            })
            .count() as u32;
        if stale_streak >= 2 {
            return (Some("stale_id_loop".into()), Some(stale_streak));
        }

        if matches!(
            entry.error_code.as_deref(),
            Some("PermissionRequired" | "BrowserDisconnectedByUser")
        ) {
            return (Some("permission_or_approval_blocked".into()), Some(1));
        }

        if entry.fallback_from.as_deref() == Some("ax") {
            return (Some("ax_press_noop_fallback".into()), None);
        }

        if entry.op == "wait_settled" && entry.verified == Some(false) {
            return (Some("settle_timeout".into()), None);
        }

        let is_action = matches!(
            entry.op.as_str(),
            "click" | "type_text" | "set_value" | "paste" | "press_key" | "scroll" | "select" | "drag"
        );
        if is_action
            && (!entry.ok || entry.visual_changed == Some(false) || entry.verified == Some(false))
        {
            let noop_streak = ring
                .iter()
                .rev()
                .take_while(|s| {
                    s.op == entry.op
                        && (!s.ok || s.visual_changed == Some(false) || s.verified == Some(false))
                })
                .count() as u32;
            if noop_streak >= 2 {
                return (Some("repeated_noop".into()), Some(noop_streak));
            }
        }

        if entry.op == "observe"
            && entry.ok
            && entry.channel.as_deref() == Some("ax")
            && let Some(stats) = &entry.obs_stats
            && stats.mode != "image"
            && stats.ax_nodes < 3
            && stats.ocr_nodes == 0
        {
            return (Some("sparse_ax_no_ocr".into()), None);
        }

        if entry.op == "observe" && entry.elapsed_ms > 400 {
            return (Some("slow_observe".into()), None);
        }

        if is_action && entry.op != "paste" && entry.elapsed_ms > 300 {
            return (Some("slow_action".into()), None);
        }

        (None, None)
    }
}

#[derive(Debug, Clone)]
pub struct DetectedBrowserSummary {
    pub name: String,
    pub executable: String,
    pub native_ws_endpoint: Option<String>,
}

#[derive(Default)]
struct AxPressAffinityCache {
    entries: HashMap<(u32, String), (u8, Instant)>,
}

impl AxPressAffinityCache {
    const MAX_ENTRIES: usize = 128;
    const TTL: Duration = Duration::from_secs(600);

    fn prune_expired(&mut self) {
        self.entries
            .retain(|_, (_, updated_at)| updated_at.elapsed() < Self::TTL);
    }

    fn prefers_bg_msg(&mut self, pid: u32, role: &str) -> bool {
        let key = (pid, role.to_string());
        let Some((count, updated_at)) = self.entries.get(&key).copied() else {
            return false;
        };
        if updated_at.elapsed() >= Self::TTL {
            self.entries.remove(&key);
            return false;
        }
        count >= 2
    }

    fn record_ax_noop_bg_succeeded(&mut self, pid: u32, role: &str) {
        self.prune_expired();
        let key = (pid, role.to_string());
        if !self.entries.contains_key(&key)
            && self.entries.len() >= Self::MAX_ENTRIES
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        let next = self
            .entries
            .get(&key)
            .map(|(c, _)| c.saturating_add(1))
            .unwrap_or(1);
        self.entries.insert(key, (next, Instant::now()));
    }

    fn record_ax_succeeded(&mut self, pid: u32, role: &str) {
        self.entries.remove(&(pid, role.to_string()));
    }
}

const MAX_PERSISTENT_SCRIPT_SESSIONS: usize = 16;

#[derive(Default)]
struct ScriptSessionPool {
    sessions: HashMap<String, (Instant, Arc<Mutex<ScriptKernel>>)>,
}

impl ScriptSessionPool {
    fn session_key(session_id: Option<&str>) -> String {
        match session_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => id.to_string(),
            None => "default".to_string(),
        }
    }

    fn get_existing(&mut self, key: &str) -> Option<Arc<Mutex<ScriptKernel>>> {
        let entry = self.sessions.get_mut(key)?;
        entry.0 = Instant::now();
        Some(Arc::clone(&entry.1))
    }

    fn insert_and_get(
        &mut self,
        key: String,
        kernel: ScriptKernel,
    ) -> Arc<Mutex<ScriptKernel>> {
        if !self.sessions.contains_key(&key)
            && self.sessions.len() >= MAX_PERSISTENT_SCRIPT_SESSIONS
            && let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, (ts, _))| *ts)
                .map(|(k, _)| k.clone())
        {
            self.sessions.remove(&oldest);
        }
        let arc = Arc::new(Mutex::new(kernel));
        self.sessions.insert(key, (Instant::now(), Arc::clone(&arc)));
        arc
    }

    fn take(&mut self, session_id: Option<&str>) -> Vec<Arc<Mutex<ScriptKernel>>> {
        match session_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => self
                .sessions
                .remove(id)
                .into_iter()
                .map(|(_, k)| k)
                .collect(),
            None => self.sessions.drain().map(|(_, (_, k))| k).collect(),
        }
    }
}

pub struct AnyCuEngine {
    desktop: Arc<dyn DesktopBackend>,
    browser: Arc<BrowserManager>,
    workspaces: Arc<dyn IsolatedWorkspaceProvider>,
    mobile: Arc<MobileManager>,
    mobile_platforms: std::sync::Mutex<HashMap<String, MobilePlatform>>,
    mobile_screen_sizes: std::sync::Mutex<HashMap<String, (u32, u32)>>,
    snapshots: Mutex<SnapshotStore>,
    anchors: std::sync::Mutex<AnchorCache>,
    ax_affinity: std::sync::Mutex<AxPressAffinityCache>,
    pending_toggles: std::sync::Mutex<reliability::PendingToggles>,
    stall_detector: std::sync::Mutex<StallDetector>,
    recent_audits: std::sync::Mutex<VecDeque<AuditEntry>>,
    grid_sigs: std::sync::Mutex<HashMap<String, GridSignature>>,
    policy: Mutex<AppPolicyStore>,
    reminders: Mutex<PermissionReminderTracker>,
    target_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    script_kernels: Mutex<ScriptSessionPool>,
    paused: AtomicBool,
    privacy_curtain: AtomicBool,
    privacy_curtain_wake: std::sync::Mutex<Option<WakeAssertionGuard>>,
    active_wake_lease: Arc<std::sync::Mutex<Option<(u64, WakeAssertionGuard)>>>,
    wake_generation: Arc<std::sync::atomic::AtomicU64>,
    hud_tx: broadcast::Sender<HudEvent>,
    preview: Arc<PreviewHub>,
    tokio_handle: std::sync::Mutex<Option<tokio::runtime::Handle>>,
}

impl AnyCuEngine {
    pub fn new(
        desktop: Arc<dyn DesktopBackend>,
        browser: Arc<BrowserManager>,
        workspaces: Arc<dyn IsolatedWorkspaceProvider>,
    ) -> Arc<Self> {
        Self::new_with_mobile(
            desktop,
            browser,
            workspaces,
            Arc::new(MobileManager::noop()),
        )
    }

    pub fn new_with_mobile(
        desktop: Arc<dyn DesktopBackend>,
        browser: Arc<BrowserManager>,
        workspaces: Arc<dyn IsolatedWorkspaceProvider>,
        mobile: Arc<MobileManager>,
    ) -> Arc<Self> {
        let (hud_tx, _) = broadcast::channel(256);
        Arc::new(Self {
            desktop,
            browser,
            workspaces,
            mobile,
            mobile_platforms: std::sync::Mutex::new(HashMap::new()),
            mobile_screen_sizes: std::sync::Mutex::new(HashMap::new()),
            snapshots: Mutex::new(SnapshotStore::default()),
            anchors: std::sync::Mutex::new(AnchorCache::default()),
            ax_affinity: std::sync::Mutex::new(AxPressAffinityCache::default()),
            pending_toggles: Default::default(),
            stall_detector: std::sync::Mutex::new(StallDetector::default()),
            recent_audits: std::sync::Mutex::new(VecDeque::with_capacity(64)),
            grid_sigs: std::sync::Mutex::new(HashMap::new()),
            policy: Mutex::new(AppPolicyStore::load_default()),
            reminders: Mutex::new(PermissionReminderTracker::default()),
            target_locks: Mutex::new(HashMap::new()),
            script_kernels: Mutex::new(ScriptSessionPool::default()),
            paused: AtomicBool::new(false),
            privacy_curtain: AtomicBool::new(false),
            privacy_curtain_wake: std::sync::Mutex::new(None),
            active_wake_lease: Arc::new(std::sync::Mutex::new(None)),
            wake_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            hud_tx,
            preview: Arc::new(PreviewHub::new()),
            tokio_handle: std::sync::Mutex::new(tokio::runtime::Handle::try_current().ok()),
        })
    }

    pub fn set_runtime_handle(&self, handle: tokio::runtime::Handle) {
        *self
            .tokio_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
        let preview = Arc::clone(&self.preview);
        handle.clone().spawn(async move {
            preview.set_runtime_handle(handle).await;
        });
    }

    pub fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.tokio_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
    }

    /// Extends a 90-second display/system wake assertion across active multi-turn MCP automation
    /// so the OS does not idle-lock between tool calls while the agent thinks, dropping cleanly to
    /// zero assertions once idle (`ZERO_IDLE_OVERHEAD`).
    fn refresh_active_wake_lease(&self, reason: &str) {
        let generation = self
            .wake_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        {
            let mut lease = self
                .active_wake_lease
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let guard = match lease.take() {
                Some((_, existing)) => existing,
                None => WakeAssertionGuard::acquire(reason),
            };
            *lease = Some((generation, guard));
        }
        if let Some(handle) = self.runtime_handle() {
            let lease_arc = Arc::clone(&self.active_wake_lease);
            let gen_arc = Arc::clone(&self.wake_generation);
            handle.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(90)).await;
                if gen_arc.load(std::sync::atomic::Ordering::SeqCst) == generation {
                    let mut lease = lease_arc.lock().unwrap_or_else(|e| e.into_inner());
                    if lease.as_ref().is_some_and(|(g, _)| *g == generation) {
                        *lease = None;
                    }
                }
            });
        }
    }

    /// Dispatches a `DaemonRequest` onto the Tokio runtime safely from non-Tokio threads (e.g. GPUI UI).
    pub fn spawn_dispatch(self: &Arc<Self>, req: DaemonRequest) {
        let handle_opt = self
            .tokio_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle_opt {
            let eng = Arc::clone(self);
            handle.spawn(async move {
                let _ = eng.dispatch(req).await;
            });
        }
    }

    pub fn new_default() -> Arc<Self> {
        let engine = Self::new_with_mobile(
            Arc::from(anycu_platform::create_desktop_backend()),
            Arc::new(BrowserManager::new()),
            Arc::from(anycu_platform::create_workspace_provider()),
            Arc::new(MobileManager::system()),
        );
        let recovered = engine.desktop.recover_tucked_windows_on_startup();
        if recovered > 0 {
            tracing::info!("recovered {recovered} tucked desktop windows from previous crash");
        }
        engine
    }

    pub fn set_window_tuck_enabled(&self, enabled: bool) {
        self.desktop.set_window_tuck_enabled(enabled);
    }

    pub fn is_window_tuck_enabled(&self) -> bool {
        self.desktop.is_window_tuck_enabled()
    }

    pub fn restore_tucked_windows(&self) -> usize {
        self.desktop.restore_tucked_windows()
    }

    pub fn recent_audits(&self) -> Vec<AuditEntry> {
        self.recent_audits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn record_audit_with_stall(&self, mut entry: AuditEntry) {
        if entry.via_script.is_none() {
            entry.via_script = current_via_script();
        }
        let (stall_tag, repeat_streak) = self
            .stall_detector
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .classify_and_record(&entry);
        entry.stall_tag = stall_tag;
        entry.repeat_streak = repeat_streak;
        record_audit_entry(&entry);
        let mut ring = self.recent_audits.lock().unwrap_or_else(|e| e.into_inner());
        if ring.len() >= 64 {
            ring.pop_front();
        }
        ring.push_back(entry);
    }

    #[allow(clippy::too_many_arguments)]
    fn record_error_audit(
        &self,
        op: &str,
        target: Option<&str>,
        channel: Option<ChannelKind>,
        elapsed_ms: u64,
        code: ActionErrorCode,
        locator_kind: Option<String>,
        note: &str,
    ) {
        self.record_audit_with_stall(AuditEntry {
            ts_unix_ms: now_unix_ms(),
            op: op.to_string(),
            target: target.map(ToString::to_string),
            channel: channel.map(|c| channel_name(c).to_string()),
            ok: false,
            verified: Some(false),
            elapsed_ms,
            error_code: Some(format!("{code:?}")),
            delivery_note: Some(sanitize_note(note)),
            locator_kind,
            ..Default::default()
        });
    }

    pub fn subscribe_hud(&self) -> broadcast::Receiver<HudEvent> {
        self.hud_tx.subscribe()
    }

    pub fn emit_hud(&self, event: HudEvent) {
        let _ = self.hud_tx.send(event);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn is_privacy_curtain_active(&self) -> bool {
        self.privacy_curtain.load(Ordering::Relaxed)
    }

    pub fn preview_hub(&self) -> &Arc<PreviewHub> {
        &self.preview
    }

    pub fn desktop_backend(&self) -> &Arc<dyn DesktopBackend> {
        &self.desktop
    }

    pub fn mobile_manager(&self) -> &Arc<MobileManager> {
        &self.mobile
    }

    pub fn check_permissions(&self) -> SystemPermissionsReport {
        let mut report = self.desktop.check_permissions();
        let discovery = BrowserDiscovery::discover_native_devtools_status();
        let hint_ws = self.browser.active_native_ws_hint();

        let status = match discovery {
            NativeDevToolsDiscovery::Active { ws_url, source } => PermissionStatus {
                kind: PermissionKind::ChromeRemoteDebugging,
                granted: true,
                detail: format!(
                    "检测到本机调试端口 ({ws_url} · {source})；anyCu 仅在执行浏览器操作或点「连接并保持」时连接 1 次并常驻复用，不会后台重复弹窗"
                ),
                settings_uri: Some("chrome://inspect/#remote-debugging".into()),
                inherited_from: None,
                evidence: Some(ws_url),
            },
            NativeDevToolsDiscovery::PermissionDenied { path, message } => {
                if let Some(ws) = hint_ws {
                    PermissionStatus {
                        kind: PermissionKind::ChromeRemoteDebugging,
                        granted: true,
                        detail: format!(
                            "已通过 MCP 调用方宿主传入原生 Chrome 端点 ({ws})；anyCu.app 自身读取 {} 仍受 macOS 权限限制，如需在面板独立连接可在系统设置授予「完全磁盘访问权限」",
                            path.display()
                        ),
                        settings_uri: Some(
                            "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"
                                .into(),
                        ),
                        inherited_from: Some("MCP 调用方宿主".into()),
                        evidence: Some(format!("{ws} · 独立读取受限 ({})", path.display())),
                    }
                } else {
                    PermissionStatus {
                        kind: PermissionKind::ChromeRemoteDebugging,
                        granted: false,
                        detail: format!(
                            "macOS 拒绝 anyCu.app 读取 {} ({message})。如需接入原生 Chrome：在「系统设置 -> 隐私与安全性 -> 完全磁盘访问权限」中点击 + 选择 /Applications/anyCu.app（勿选终端命令行）并重启生效；或将 `ws://127.0.0.1:<port>/devtools/browser/<id>` 写入 ~/.anycu/chrome-devtools-ws，或直接点「免弹窗启动」",
                            path.display()
                        ),
                        settings_uri: Some(
                            "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"
                                .into(),
                        ),
                        inherited_from: None,
                        evidence: Some(format!(
                            "permission_denied: {} ({message})",
                            path.display()
                        )),
                    }
                }
            }
            NativeDevToolsDiscovery::StaleOrUnreachable { path, port } => PermissionStatus {
                kind: PermissionKind::ChromeRemoteDebugging,
                granted: false,
                detail: format!(
                    "检测到残留调试端口 127.0.0.1:{port}（来自 {}），但本地端口无响应；请重启 Chrome 或重新启用 chrome://inspect/#remote-debugging，或点「免弹窗启动」",
                    path.display()
                ),
                settings_uri: Some("chrome://inspect/#remote-debugging".into()),
                inherited_from: None,
                evidence: Some(format!(
                    "stale_port: 127.0.0.1:{port} ({})",
                    path.display()
                )),
            },
            NativeDevToolsDiscovery::NotEnabled => PermissionStatus {
                kind: PermissionKind::ChromeRemoteDebugging,
                granted: false,
                detail: "当前未开启原生调试端口（无需额外授权，执行浏览器任务时会自动启动免弹窗无端口隐身管道）".into(),
                settings_uri: Some("chrome://inspect/#remote-debugging".into()),
                inherited_from: None,
                evidence: Some("TCP 探测无活跃端口".into()),
            },
        };
        report.items.push(status);
        report
    }

    pub fn detect_browsers(&self) -> Vec<DetectedBrowserSummary> {
        let mut browsers: Vec<DetectedBrowserSummary> = BrowserDiscovery::detect_installed_browsers()
            .into_iter()
            .map(|b| DetectedBrowserSummary {
                name: b.name,
                executable: b.executable.display().to_string(),
                native_ws_endpoint: b.native_ws_endpoint,
            })
            .collect();
        if let Some(first) = browsers.first_mut()
            && first.native_ws_endpoint.is_none()
        {
            first.native_ws_endpoint = self.browser.active_native_ws_hint();
        }
        browsers
    }

    pub async fn connect_native_browser(&self) -> Result<(String, usize), String> {
        let session = self
            .browser
            .connect_native_chrome()
            .await
            .map_err(|e| e.to_string())?;
        let tabs = self.browser.list_tabs().await;
        Ok((session.browser_id, tabs.len()))
    }

    pub async fn launch_stealth_browser(&self) -> Result<(String, usize), String> {
        let session = self
            .browser
            .launch_stealth_zero_prompt()
            .await
            .map_err(|e| e.to_string())?;
        let tabs = self.browser.list_tabs().await;
        Ok((session.browser_id, tabs.len()))
    }

    pub async fn probe_permission_live(&self, kind: PermissionKind) -> (bool, String) {
        if kind == PermissionKind::ChromeRemoteDebugging {
            let t0 = Instant::now();
            if self
                .browser
                .connected_sessions()
                .await
                .iter()
                .any(|s| s.mode == LaunchMode::NativeRealProfile)
            {
                let tabs = self.browser.list_tabs().await;
                let ms = t0.elapsed().as_millis();
                return (
                    true,
                    format!("已复用现有原生 Chrome 长连接（{ms}ms，不再弹窗）：当前共 {} 个标签页", tabs.len()),
                );
            }
            if self.browser.active_native_ws_hint().is_none() {
                match BrowserDiscovery::discover_native_devtools_status() {
                    NativeDevToolsDiscovery::Active { .. } => {}
                    NativeDevToolsDiscovery::PermissionDenied { path, message } => {
                        return (
                            false,
                            format!(
                                "macOS 拒绝 anyCu.app 读取 {} ({message})：请点上方「授权引导」，或在「系统设置 -> 隐私与安全性 -> 完全磁盘访问权限」中点击 + 选择 /Applications/anyCu.app（勿选终端命令行）并重启生效；也可写入 ~/.anycu/chrome-devtools-ws 或点「免弹窗启动」",
                                path.display()
                            ),
                        );
                    }
                    NativeDevToolsDiscovery::StaleOrUnreachable { path, port } => {
                        return (
                            false,
                            format!(
                                "发现残留调试端口 127.0.0.1:{port}（来自 {}）但未监听；请重启 Chrome 或重新启用 chrome://inspect/#remote-debugging",
                                path.display()
                            ),
                        );
                    }
                    NativeDevToolsDiscovery::NotEnabled => {
                        return (
                            false,
                            "未检测到原生 Chrome 调试端口；点左侧「免弹窗启动」可永久免确认".into(),
                        );
                    }
                }
            }
            return match self.browser.connect_native_chrome().await {
                Ok(_) => {
                    let tabs = self.browser.list_tabs().await;
                    let ms = t0.elapsed().as_millis();
                    (
                        true,
                        format!(
                            "已建立持久长连接（{ms}ms，共 {} 个标签页；保持 daemon 运行期间不再重复弹窗）",
                            tabs.len()
                        ),
                    )
                }
                Err(e) => (
                    false,
                    format!("未连接原生 Chrome（{e}）；可点「启动免弹窗浏览器」永久免确认"),
                ),
            };
        }
        self.desktop.probe_permission_live(kind).await
    }

    async fn lock_for_target(&self, target: &TargetId) -> Arc<Mutex<()>> {
        let key = match target {
            TargetId::DesktopWindow { pid, window_id, .. } => format!("desktop:{pid}:{window_id}"),
            _ => target.key(),
        };
        let mut map = self.target_locks.lock().await;
        map.entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn notify_missing_permission(&self, kind: PermissionKind, action_label: &str) {
        if self.reminders.lock().await.should_notify(kind) {
            let _ = self.hud_tx.send(HudEvent::PermissionRequired {
                kind,
                action_label: action_label.to_string(),
            });
            let _ = self.hud_tx.send(HudEvent::StatusChanged {
                state: HudStateKind::PermissionAlert,
                target_label: None,
                channel: None,
                summary: format!("缺少{}，点击授权", kind.display_name()),
                elapsed_ms: None,
                highlight_norm: None,
            });
        }
    }

    pub async fn dispatch(self: &Arc<Self>, req: DaemonRequest) -> DaemonResponse {
        match req {
            DaemonRequest::Ping => DaemonResponse::Pong {
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            DaemonRequest::ServiceInfo => {
                let connected_browsers = self.browser.connected_count().await;
                DaemonResponse::ServiceInfo {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    os: std::env::consts::OS.to_string(),
                    paused: self.is_paused(),
                    permissions: self.check_permissions(),
                    connected_browsers,
                    zero_hijack_enforced: true,
                    ocr_engine: self.desktop.active_ocr_engine(),
                }
            }
            DaemonRequest::CheckPermissions => {
                let perms = self.check_permissions();
                let _ = self.hud_tx.send(HudEvent::PermissionsUpdated(perms.clone()));
                DaemonResponse::Permissions(perms)
            }
            DaemonRequest::OpenPermissionSettings { kind } => {
                match self.desktop.open_permission_settings(kind) {
                    Ok(()) => DaemonResponse::Ack {
                        ok: true,
                        message: None,
                    },
                    Err(e) => DaemonResponse::Error {
                        code: ActionErrorCode::InternalError,
                        message: e.to_string(),
                        missing_permission: None,
                        suggested_action: None,
                    },
                }
            }
            DaemonRequest::RequestPermission { kind, reset_stale } => {
                #[cfg(target_os = "macos")]
                if reset_stale && kind == PermissionKind::Accessibility {
                    let _ = anycu_platform::macos::permissions::reset_own_accessibility_tcc();
                }
                let _ = reset_stale;
                let granted = self.desktop.request_system_permission(kind);
                let perms = self.check_permissions();
                let _ = self.hud_tx.send(HudEvent::PermissionsUpdated(perms));
                DaemonResponse::Ack {
                    ok: granted,
                    message: None,
                }
            }
            DaemonRequest::RegisterNativeBrowserHint { ws_url } => {
                match self.browser.set_native_ws_hint(ws_url) {
                    Ok(()) => {
                        let _ = self.hud_tx.send(HudEvent::PermissionsUpdated(
                            self.check_permissions(),
                        ));
                        DaemonResponse::Ack {
                            ok: true,
                            message: None,
                        }
                    }
                    Err(e) => DaemonResponse::Error {
                        code: ActionErrorCode::InternalError,
                        message: e.to_string(),
                        missing_permission: None,
                        suggested_action: None,
                    },
                }
            }
            DaemonRequest::ShowDashboard => {
                let _ = self.hud_tx.send(HudEvent::OpenDashboard);
                DaemonResponse::Ack {
                    ok: true,
                    message: None,
                }
            }
            DaemonRequest::SetPaused { paused } => {
                self.paused.store(paused, Ordering::Relaxed);
                if paused {
                    self.desktop.release_active_capture_sessions();
                    self.desktop.restore_tucked_windows();
                    let _ = self.mobile.stop_all_recordings().await;
                }
                let _ = self.hud_tx.send(HudEvent::PausedChanged(paused));
                let _ = self.hud_tx.send(HudEvent::StatusChanged {
                    state: if paused {
                        HudStateKind::Paused
                    } else {
                        HudStateKind::Idle
                    },
                    target_label: None,
                    channel: None,
                    summary: if paused {
                        "已由用户暂停".into()
                    } else {
                        "空闲待命中".into()
                    },
                    elapsed_ms: None,
                    highlight_norm: None,
                });
                DaemonResponse::Ack {
                    ok: true,
                    message: None,
                }
            }
            DaemonRequest::SetPrivacyCurtain { enabled } => {
                self.privacy_curtain.store(enabled, Ordering::Relaxed);
                {
                    let mut wake_guard = self
                        .privacy_curtain_wake
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if enabled {
                        if wake_guard.is_none() {
                            *wake_guard =
                                Some(WakeAssertionGuard::acquire("anyCu privacy curtain active"));
                        }
                    } else {
                        *wake_guard = None;
                    }
                }
                let _ = self.hud_tx.send(HudEvent::PrivacyCurtainChanged(enabled));
                DaemonResponse::Ack {
                    ok: true,
                    message: None,
                }
            }
            DaemonRequest::EmergencyStop => {
                self.paused.store(true, Ordering::Relaxed);
                self.desktop.release_active_capture_sessions();
                self.desktop.restore_tucked_windows();
                let _ = self.mobile.stop_all_recordings().await;
                let sessions = self.script_kernels.lock().await.take(None);
                for k in sessions {
                    let _ = k.lock().await.reset().await;
                }
                let _ = self.hud_tx.send(HudEvent::PausedChanged(true));
                let _ = self.hud_tx.send(HudEvent::StatusChanged {
                    state: HudStateKind::Paused,
                    target_label: None,
                    channel: None,
                    summary: "已紧急停止全部任务".into(),
                    elapsed_ms: None,
                    highlight_norm: None,
                });
                DaemonResponse::Ack {
                    ok: true,
                    message: Some("emergency stopped".into()),
                }
            }
            DaemonRequest::SetPreviewSubscription { target, enabled } => {
                self.preview
                    .set_subscription(
                        target,
                        enabled,
                        self.desktop.clone(),
                        self.browser.clone(),
                        self.mobile.clone(),
                        self.hud_tx.clone(),
                    )
                    .await;
                DaemonResponse::Ack {
                    ok: true,
                    message: None,
                }
            }
            DaemonRequest::ListTargets { running_only } => self.handle_list_targets(running_only).await,
            DaemonRequest::LaunchApp { app_id, isolated } => {
                self.handle_launch_app(&app_id, isolated).await
            }
            DaemonRequest::Observe {
                target,
                mode,
                view,
                filter,
                rect,
                disable_diff,
                offset,
                limit,
                fast_jpeg,
                include_ocr,
                som,
                include_offscreen,
                wait_for_ms,
                wait_gone,
            } => {
                self.handle_observe(
                    target,
                    mode,
                    view,
                    filter,
                    rect,
                    disable_diff,
                    offset,
                    limit,
                    fast_jpeg,
                    include_ocr,
                    som,
                    include_offscreen,
                    wait_for_ms,
                    wait_gone,
                )
                .await
            }
            DaemonRequest::WaitSettled {
                target,
                stable,
                min_quiet_ms,
                timeout_ms,
            } => {
                self.handle_wait_settled(target, min_quiet_ms, timeout_ms, stable)
                    .await
            }
            DaemonRequest::Check {
                target,
                locator,
                checked,
                channel_pref,
            } => {
                self.handle_action(
                    ActionRequest::Click {
                        target,
                        locator,
                        button: Default::default(),
                        count: 1,
                        hold_ms: 35,
                        channel_pref,
                    },
                    Some(checked),
                )
                .await
            }
            DaemonRequest::ExecuteAction { request } => self.handle_action(request, None).await,
            DaemonRequest::RunScript {
                code,
                scope,
                timeout_ms,
                session_id,
            } => {
                self.handle_run_script(&code, scope.as_deref(), timeout_ms, session_id.as_deref())
                    .await
            }
            DaemonRequest::ResetScript { session_id } => {
                let _sessions = self
                    .script_kernels
                    .lock()
                    .await
                    .take(session_id.as_deref());
                DaemonResponse::Ack {
                    ok: true,
                    message: Some("script kernel reset".into()),
                }
            }
        }
    }

    async fn handle_list_targets(&self, running_only: bool) -> DaemonResponse {
        let t0 = Instant::now();
        let (apps_res, windows_res, tabs, workspaces, raw_mobile_env) = tokio::join!(
            self.desktop.list_apps(running_only),
            self.desktop.list_windows(None),
            self.browser.list_tabs(),
            self.workspaces.list_workspaces(),
            self.mobile
                .probe_raw_environment(Some(Duration::from_millis(350))),
        );
        let apps = apps_res.unwrap_or_default();
        let windows = windows_res.unwrap_or_default();
        let mobile_env = self
            .mobile
            .link_environment_windows(raw_mobile_env, &windows)
            .await;

        let mut targets = Vec::with_capacity(
            windows.len() + tabs.len() + workspaces.len() + mobile_env.devices.len(),
        );
        targets.extend(tabs);
        for w in windows {
            targets.push(TargetSummary {
                target: w.target,
                label: w.app_name,
                title: w.title,
                channel: ChannelKind::Ax,
                url: None,
                bounds: Some(w.bounds),
                is_minimized: w.is_minimized,
            });
        }
        for dev in &mobile_env.devices {
            self.cache_mobile_device_meta(dev);
            if dev.state != "online" {
                continue;
            }
            let channel = mobile_channel_for_platform(dev.platform);
            let plat_label = match dev.platform {
                MobilePlatform::Android => "Android",
                MobilePlatform::Ios => "iOS",
            };
            let title = if let Some(lw) = &dev.linked_window {
                format!(
                    "{} · {} {} · linked:{}",
                    dev.device_id,
                    plat_label,
                    dev.os_version,
                    lw.window_target.app_identifier()
                )
            } else {
                format!("{} · {} {}", dev.device_id, plat_label, dev.os_version)
            };
            let bounds = dev
                .linked_window
                .as_ref()
                .map(|lw| lw.window_bounds)
                .or_else(|| {
                    dev.screen_size.map(|(w, h)| Rect {
                        x: 0.0,
                        y: 0.0,
                        width: f64::from(w),
                        height: f64::from(h),
                    })
                });
            targets.push(TargetSummary {
                target: TargetId::MobileDevice {
                    device_id: dev.device_id.clone(),
                    platform: dev.platform,
                },
                label: dev.name.clone(),
                title,
                channel,
                url: None,
                bounds,
                is_minimized: false,
            });
        }
        for ws in workspaces {
            let ws_windows = self
                .workspaces
                .list_workspace_windows(&ws.id)
                .await
                .unwrap_or_default();
            if ws_windows.is_empty() {
                targets.push(TargetSummary {
                    target: TargetId::WorkspaceWindow {
                        workspace_id: ws.id.clone(),
                        window_id: 0,
                    },
                    label: format!("Workspace: {}", ws.id),
                    title: ws.backend,
                    channel: ChannelKind::Isolated,
                    url: None,
                    bounds: None,
                    is_minimized: false,
                });
            } else {
                for w in ws_windows {
                    let window_id = match w.target {
                        TargetId::DesktopWindow { window_id, .. }
                        | TargetId::WorkspaceWindow { window_id, .. } => window_id,
                        _ => 0,
                    };
                    targets.push(TargetSummary {
                        target: TargetId::WorkspaceWindow {
                            workspace_id: ws.id.clone(),
                            window_id,
                        },
                        label: format!("[{}] {}", ws.id, w.app_name),
                        title: w.title,
                        channel: ChannelKind::Isolated,
                        url: None,
                        bounds: Some(w.bounds),
                        is_minimized: w.is_minimized,
                    });
                }
            }
        }

        self.record_audit_with_stall(AuditEntry {
            ts_unix_ms: now_unix_ms(),
            op: "list_targets".into(),
            target: None,
            channel: None,
            ok: true,
            verified: None,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            error_code: None,
            delivery_note: Some(format!("apps={} targets={}", apps.len(), targets.len())),
            ..Default::default()
        });
        DaemonResponse::Targets {
            apps,
            targets,
            mobile: Some(mobile_env),
        }
    }

    async fn handle_launch_app(&self, app_id: &str, isolated: bool) -> DaemonResponse {
        let t0 = Instant::now();
        if self.is_paused() {
            let msg = "anyCu 已被用户暂停".to_string();
            self.record_error_audit(
                "launch_app",
                Some(app_id),
                None,
                0,
                ActionErrorCode::PausedByUser,
                None,
                &msg,
            );
            return DaemonResponse::Error {
                code: ActionErrorCode::PausedByUser,
                message: msg,
                missing_permission: None,
                suggested_action: None,
            };
        }
        if isolated {
            match self.workspaces.create_workspace(None).await {
                Ok(ws) => match self.workspaces.launch_in_workspace(&ws.id, app_id, &[]).await {
                    Ok(()) => {
                        self.record_audit_with_stall(AuditEntry {
                            ts_unix_ms: now_unix_ms(),
                            op: "launch_app".into(),
                            target: Some(app_id.into()),
                            channel: Some("isolated".into()),
                            ok: true,
                            verified: Some(true),
                            elapsed_ms: t0.elapsed().as_millis() as u64,
                            ..Default::default()
                        });
                        DaemonResponse::Launched {
                            ok: true,
                            message: format!("launched in isolated workspace `{}`", ws.id),
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        self.record_error_audit(
                            "launch_app",
                            Some(app_id),
                            Some(ChannelKind::Isolated),
                            t0.elapsed().as_millis() as u64,
                            ActionErrorCode::BackgroundDeliveryUnsupported,
                            None,
                            &msg,
                        );
                        DaemonResponse::Error {
                            code: ActionErrorCode::BackgroundDeliveryUnsupported,
                            message: msg,
                            missing_permission: None,
                            suggested_action: None,
                        }
                    }
                },
                Err(e) => {
                    let msg = e.to_string();
                    self.record_error_audit(
                        "launch_app",
                        Some(app_id),
                        Some(ChannelKind::Isolated),
                        t0.elapsed().as_millis() as u64,
                        ActionErrorCode::InternalError,
                        None,
                        &msg,
                    );
                    DaemonResponse::Error {
                        code: ActionErrorCode::InternalError,
                        message: msg,
                        missing_permission: None,
                        suggested_action: None,
                    }
                }
            }
        } else {
            match self.desktop.launch_app_background(app_id).await {
                Ok(()) => {
                    self.record_audit_with_stall(AuditEntry {
                        ts_unix_ms: now_unix_ms(),
                        op: "launch_app".into(),
                        target: Some(app_id.into()),
                        channel: Some("ax".into()),
                        ok: true,
                        verified: Some(true),
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                        ..Default::default()
                    });
                    DaemonResponse::Launched {
                        ok: true,
                        message: format!("launched `{app_id}` in background"),
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    self.record_error_audit(
                        "launch_app",
                        Some(app_id),
                        Some(ChannelKind::Ax),
                        t0.elapsed().as_millis() as u64,
                        ActionErrorCode::TargetNotFound,
                        None,
                        &msg,
                    );
                    DaemonResponse::Error {
                        code: ActionErrorCode::TargetNotFound,
                        message: msg,
                        missing_permission: None,
                        suggested_action: None,
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::result_large_err)]
    async fn fetch_observe_snapshot(
        &self,
        target: &TargetId,
        mode: ObservationMode,
        rect: Option<Rect>,
        fast_jpeg: bool,
        include_ocr: Option<bool>,
        som: bool,
        t0: Instant,
    ) -> Result<RawObserveData, DaemonResponse> {
        let mut capture = None;
        let mut mobile_full_bounds: Option<Rect> = None;
        let target_label = target.app_identifier().to_string();
        let (
            channel,
            tree,
            png_bytes,
            image_mime,
            rgba_bytes,
            width,
            height,
            browser_view_bounds,
            screen_locked,
            window_minimized,
            desktop_timings,
        ) = match target {
            TargetId::BrowserTab { browser_id, tab_id } => {
                match self
                    .browser
                    .observe_tab(browser_id, tab_id, mode, fast_jpeg)
                    .await
                {
                    Ok(data) => {
                        let mime = data
                            .image_mime
                            .or_else(|| data.png_bytes.as_ref().map(|_| "image/png".to_string()));
                        (
                            ChannelKind::Dom,
                            data.tree,
                            data.png_bytes,
                            mime,
                            None,
                            data.width.unwrap_or(0),
                            data.height.unwrap_or(0),
                            data.view_bounds,
                            false,
                            false,
                            None,
                        )
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        let (code, missing_permission, suggested_action) = match e {
                            BrowserError::NotFound(_) => (ActionErrorCode::TargetNotFound, None, None),
                            BrowserError::StealthPolicyBlocked(_) => {
                                (ActionErrorCode::StealthPolicyBlocked, None, None)
                            }
                            BrowserError::DisconnectedByUser => (
                                ActionErrorCode::BrowserDisconnectedByUser,
                                None,
                                Some(
                                    "switch_to_isolated_profile_or_ask_user_before_native_retry"
                                        .into(),
                                ),
                            ),
                            BrowserError::AwaitingUserApproval(_)
                            | BrowserError::PermissionDenied { .. } => (
                                ActionErrorCode::PermissionRequired,
                                Some(PermissionKind::ChromeRemoteDebugging),
                                Some(
                                    "grant_anycu_full_disk_access_or_use_isolated_profile".into(),
                                ),
                            ),
                            BrowserError::Timeout => (
                                ActionErrorCode::InternalError,
                                None,
                                Some("retry_with_mode_tree_or_fast_jpeg".into()),
                            ),
                            _ => (ActionErrorCode::InternalError, None, None),
                        };
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ChannelKind::Dom),
                            t0.elapsed().as_millis() as u64,
                            code,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code,
                            message: msg,
                            missing_permission,
                            suggested_action,
                        });
                    }
                }
            }
            TargetId::DesktopWindow { pid, window_id, .. } => {
                let want_rgba = matches!(mode, ObservationMode::Image | ObservationMode::Full);
                let opts = DesktopObserveOptions {
                    fast_jpeg: fast_jpeg || som,
                    include_ocr,
                };
                match self
                    .desktop
                    .observe_window_with_options(*pid, *window_id, mode, rect, want_rgba, opts)
                    .await
                {
                    Ok(data) => {
                        capture = data.capture;
                        let mime = data
                            .image_mime
                            .or_else(|| data.png_bytes.as_ref().map(|_| "image/png".to_string()));
                        (
                            ChannelKind::Ax,
                            data.tree,
                            data.png_bytes,
                            mime,
                            data.rgba_bytes,
                            data.width,
                            data.height,
                            None,
                            data.screen_locked,
                            data.window_minimized,
                            data.timings,
                        )
                    }
                    Err(PlatformError::PermissionRequired(kind)) => {
                        self.notify_missing_permission(kind, "观测桌面窗口").await;
                        let msg = format!("缺少系统权限：{}", kind.display_name());
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ChannelKind::Ax),
                            t0.elapsed().as_millis() as u64,
                            ActionErrorCode::PermissionRequired,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::PermissionRequired,
                            message: msg,
                            missing_permission: Some(kind),
                            suggested_action: Some("open_permission_guide".into()),
                        });
                    }
                    Err(PlatformError::ScreenLocked) => {
                        let msg = "屏幕处于锁定状态，仅图像模式无法截屏；请改用 mode='full'/'tree' 获取 AX 语义树、Stealth CDP 或 await anycu.waitUntilUnlocked()".to_string();
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ChannelKind::Ax),
                            t0.elapsed().as_millis() as u64,
                            ActionErrorCode::ScreenLocked,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::ScreenLocked,
                            message: msg,
                            missing_permission: None,
                            suggested_action: Some("wait_until_unlocked".into()),
                        });
                    }
                    Err(PlatformError::WindowMinimized) => {
                        let msg = "目标窗口处于最小化状态".to_string();
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ChannelKind::Ax),
                            t0.elapsed().as_millis() as u64,
                            ActionErrorCode::WindowMinimized,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::WindowMinimized,
                            message: msg,
                            missing_permission: None,
                            suggested_action: None,
                        });
                    }
                    Err(PlatformError::NotFound(msg)) => {
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ChannelKind::Ax),
                            t0.elapsed().as_millis() as u64,
                            ActionErrorCode::TargetNotFound,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::TargetNotFound,
                            message: msg,
                            missing_permission: None,
                            suggested_action: Some("list_targets".into()),
                        });
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ChannelKind::Ax),
                            t0.elapsed().as_millis() as u64,
                            ActionErrorCode::InternalError,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::InternalError,
                            message: msg,
                            missing_permission: None,
                            suggested_action: None,
                        });
                    }
                }
            }
            TargetId::WorkspaceWindow {
                workspace_id,
                window_id,
            } => {
                match self
                    .workspaces
                    .observe_workspace_window(workspace_id, *window_id, mode, rect)
                    .await
                {
                    Ok(data) => {
                        capture = data.capture;
                        let mime = data
                            .image_mime
                            .or_else(|| data.png_bytes.as_ref().map(|_| "image/png".to_string()));
                        (
                            ChannelKind::Isolated,
                            data.tree,
                            data.png_bytes,
                            mime,
                            data.rgba_bytes,
                            data.width,
                            data.height,
                            None,
                            false,
                            data.window_minimized,
                            data.timings,
                        )
                    }
                    Err(PlatformError::BackgroundDeliveryUnsupported(msg)) => {
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ChannelKind::Isolated),
                            t0.elapsed().as_millis() as u64,
                            ActionErrorCode::BackgroundDeliveryUnsupported,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::BackgroundDeliveryUnsupported,
                            message: msg,
                            missing_permission: None,
                            suggested_action: None,
                        });
                    }
                    Err(PlatformError::NotFound(msg)) => {
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ChannelKind::Isolated),
                            t0.elapsed().as_millis() as u64,
                            ActionErrorCode::TargetNotFound,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::TargetNotFound,
                            message: msg,
                            missing_permission: None,
                            suggested_action: None,
                        });
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ChannelKind::Isolated),
                            t0.elapsed().as_millis() as u64,
                            ActionErrorCode::InternalError,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::InternalError,
                            message: msg,
                            missing_permission: None,
                            suggested_action: None,
                        });
                    }
                }
            }
            TargetId::MobileDevice {
                device_id,
                platform,
            } => {
                self.cache_mobile_platform(device_id, *platform);
                match self
                    .observe_mobile_device(
                        device_id,
                        *platform,
                        mode,
                        rect,
                        fast_jpeg,
                        include_ocr,
                        som,
                    )
                    .await
                {
                    Ok(obs) => {
                        mobile_full_bounds = Some(obs.full_bounds);
                        (
                            obs.channel,
                            obs.tree,
                            obs.png_bytes,
                            obs.image_mime,
                            obs.rgba_bytes,
                            obs.width,
                            obs.height,
                            None,
                            false,
                            false,
                            obs.timings,
                        )
                    }
                    Err((code, msg, suggested)) => {
                        let ch = mobile_channel_for_platform(*platform);
                        self.record_error_audit(
                            "observe",
                            Some(&target_label),
                            Some(ch),
                            t0.elapsed().as_millis() as u64,
                            code,
                            None,
                            &msg,
                        );
                        return Err(DaemonResponse::Error {
                            code,
                            message: msg,
                            missing_permission: None,
                            suggested_action: suggested,
                        });
                    }
                }
            }
        };

        Ok(RawObserveData {
            capture,
            mobile_full_bounds,
            channel,
            tree,
            png_bytes,
            image_mime,
            rgba_bytes,
            width,
            height,
            browser_view_bounds,
            screen_locked,
            window_minimized,
            desktop_timings,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_observe(
        &self,
        target: TargetId,
        mode: ObservationMode,
        view: ObservationView,
        filter: Option<String>,
        rect: Option<Rect>,
        disable_diff: bool,
        offset: usize,
        limit: usize,
        fast_jpeg: bool,
        include_ocr: Option<bool>,
        som: bool,
        include_offscreen: Option<bool>,
        wait_for_ms: Option<u64>,
        wait_gone: bool,
    ) -> DaemonResponse {
        let t0 = Instant::now();
        self.refresh_active_wake_lease("anyCu observe");
        let lock = self.lock_for_target(&target).await;
        let t_lock = Instant::now();
        let _guard = lock.lock().await;
        let lock_wait_ms = t_lock.elapsed().as_millis() as u64;

        if let TargetId::DesktopWindow {
            app_id,
            pid,
            window_id,
        } = &target
        {
            let desktop = Arc::clone(&self.desktop);
            let app_id_owned = app_id.clone();
            let pid_val = *pid;
            let wid_val = *window_id;
            let matches = tokio::task::spawn_blocking(move || {
                desktop.matches_window_identity(&app_id_owned, pid_val, wid_val)
            })
            .await
            .unwrap_or(false);
            if !matches {
                let msg = "application, PID and window identity do not match".to_string();
                self.record_error_audit(
                    "observe",
                    Some(app_id),
                    Some(ChannelKind::Ax),
                    t0.elapsed().as_millis() as u64,
                    ActionErrorCode::TargetNotFound,
                    None,
                    &msg,
                );
                return DaemonResponse::Error {
                    code: ActionErrorCode::TargetNotFound,
                    message: msg,
                    missing_permission: None,
                    suggested_action: Some("list_targets".into()),
                };
            }
        }

        if let TargetId::DesktopWindow {
            app_id,
            pid,
            window_id,
        } = &target
            && *window_id > 0
            && !self.desktop.is_screen_locked()
        {
            let desktop = Arc::clone(&self.desktop);
            let pid = *pid;
            let window_id = *window_id;
            let app_id = app_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                desktop.tuck_desktop_window(pid, window_id, &app_id);
            })
            .await;
        }

        let effective_include_offscreen = include_offscreen.unwrap_or(filter.is_some());
        let wait_active = wait_for_ms.is_some_and(|ms| ms > 0)
            && filter.as_deref().is_some_and(|f| !f.trim().is_empty())
            && matches!(mode, ObservationMode::Tree | ObservationMode::Full);

        let mut wait_matched: Option<bool> = None;
        let raw = if wait_active {
            let budget = Duration::from_millis(wait_for_ms.unwrap_or(0).min(30_000));
            let deadline = tokio::time::Instant::now() + budget;
            let mut matched = false;
            let last_raw = loop {
                let poll = match self
                    .fetch_observe_snapshot(
                        &target,
                        ObservationMode::Tree,
                        rect,
                        fast_jpeg,
                        include_ocr,
                        false,
                        t0,
                    )
                    .await
                {
                    Ok(d) => d,
                    Err(err_resp) => return err_resp,
                };
                if let Some(ref poll_tree) = poll.tree {
                    let poll_base = match &target {
                        TargetId::DesktopWindow { window_id, .. } => {
                            self.desktop.window_bounds(*window_id)
                        }
                        TargetId::BrowserTab { .. } => poll.browser_view_bounds,
                        TargetId::WorkspaceWindow { .. } => None,
                        TargetId::MobileDevice { .. } => poll.mobile_full_bounds,
                    };
                    let poll_sb = if !matches!(target, TargetId::BrowserTab { .. }) {
                        poll_base
                    } else {
                        None
                    };
                    let poll_vp = poll_sb.or(poll.browser_view_bounds).map(|r| Rect {
                        x: 0.0,
                        y: 0.0,
                        width: r.width,
                        height: r.height,
                    });
                    let projected = project_tree(poll_tree, poll_sb, None);
                    let opts = RenderTreeOptions {
                        viewport: poll_vp,
                        include_offscreen: effective_include_offscreen,
                    };
                    let hits =
                        render_tree_lines_with_options(&projected, view, filter.as_deref(), opts);
                    matched = if wait_gone {
                        hits.is_empty()
                    } else {
                        !hits.is_empty()
                    };
                }
                let now = tokio::time::Instant::now();
                if matched || self.is_paused() || now >= deadline {
                    break poll;
                }
                tokio::time::sleep(Duration::from_millis(180).min(deadline - now)).await;
            };
            wait_matched = Some(matched);
            if mode == ObservationMode::Full {
                match self
                    .fetch_observe_snapshot(&target, mode, rect, fast_jpeg, include_ocr, som, t0)
                    .await
                {
                    Ok(d) => d,
                    Err(err_resp) => return err_resp,
                }
            } else {
                last_raw
            }
        } else {
            match self
                .fetch_observe_snapshot(&target, mode, rect, fast_jpeg, include_ocr, som, t0)
                .await
            {
                Ok(d) => d,
                Err(err_resp) => return err_resp,
            }
        };

        let RawObserveData {
            capture,
            mobile_full_bounds,
            channel,
            tree,
            mut png_bytes,
            mut image_mime,
            rgba_bytes,
            width,
            height,
            browser_view_bounds,
            screen_locked,
            window_minimized,
            desktop_timings,
        } = raw;

        let dirty_roi_norm = if let Some(ref rgba) = rgba_bytes
            && let Some(sig) = compute_grid_signature(rgba, width, height)
        {
            let mut sigs = self.grid_sigs.lock().unwrap_or_else(|e| e.into_inner());
            let roi = sigs
                .get(&target.key())
                .and_then(|prev| diff_dirty_roi(prev, &sig, 8));
            sigs.insert(target.key(), sig);
            roi
        } else {
            None
        };

        let (base_bounds, screenshot_view_bounds, captured_regions) = if let Some(frame) = capture {
            (Some(frame.window), Some(frame.view), frame.regions)
        } else {
            let base = match &target {
                TargetId::DesktopWindow { window_id, .. } => self.desktop.window_bounds(*window_id),
                TargetId::BrowserTab { .. } => browser_view_bounds,
                TargetId::WorkspaceWindow { .. } => None,
                TargetId::MobileDevice { .. } => mobile_full_bounds,
            };
            (
                base,
                base.map(|wb| compute_view_bounds(wb, rect)),
                Vec::new(),
            )
        };

        if som
            && let (Some(rgba), Some(t)) = (rgba_bytes.as_deref(), tree.as_ref())
            && width > 0
            && height > 0
        {
            let view_bounds = screenshot_view_bounds.unwrap_or_else(|| {
                let fallback = Rect {
                    x: 0.0,
                    y: 0.0,
                    width: f64::from(width),
                    height: f64::from(height),
                };
                compute_view_bounds(fallback, rect)
            });
            let sx = f64::from(width) / view_bounds.width.max(1.0);
            let sy = f64::from(height) / view_bounds.height.max(1.0);
            let mut candidates = Vec::new();
            for node in t.flatten() {
                if candidates.len() >= 60 {
                    break;
                }
                if !(node.role == "AXOcrText" || node.is_interactive()) {
                    continue;
                }
                let Some(b) = node.bounds else {
                    continue;
                };
                if b.width < 4.0 || b.height < 4.0 {
                    continue;
                }
                let Some(num) = node
                    .ref_id
                    .strip_prefix('e')
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                candidates.push((
                    num,
                    Rect {
                        x: (b.x - view_bounds.x) * sx,
                        y: (b.y - view_bounds.y) * sy,
                        width: b.width * sx,
                        height: b.height * sy,
                    },
                ));
            }
            if !candidates.is_empty()
                && let Ok(som_jpeg) = render_som_annotated_jpeg(rgba, width, height, &candidates)
            {
                png_bytes = Some(som_jpeg);
                image_mime = Some("image/jpeg".to_string());
            }
        }

        let screen_bounds = if !matches!(target, TargetId::BrowserTab { .. }) {
            if png_bytes.is_some() {
                screenshot_view_bounds
            } else {
                base_bounds
            }
        } else {
            None
        };
        let window_bounds = screen_bounds.zip(base_bounds).map(|(area, window)| Rect {
            x: area.x - window.x,
            y: area.y - window.y,
            ..area
        });
        let image_bounds = (png_bytes.is_some() && width > 0 && height > 0).then_some(Rect {
            x: 0.,
            y: 0.,
            width: width.into(),
            height: height.into(),
        });
        let tree_space = screen_bounds.and(tree.as_ref()).map(|_| {
            if image_bounds.is_some() {
                "image_px"
            } else {
                "window_pt"
            }
            .to_owned()
        });
        let display_geometry = Some(anycu_core::snapshot::DisplayGeometry {
            screen_bounds,
            image_bounds,
            include_offscreen: effective_include_offscreen,
        });
        let render_opts = RenderTreeOptions {
            viewport: image_bounds
                .or_else(|| {
                    screen_bounds.map(|sb| Rect {
                        x: 0.0,
                        y: 0.0,
                        width: sb.width,
                        height: sb.height,
                    })
                })
                .or_else(|| {
                    browser_view_bounds.map(|vb| Rect {
                        x: 0.0,
                        y: 0.0,
                        width: vb.width,
                        height: vb.height,
                    })
                }),
            include_offscreen: effective_include_offscreen,
        };
        let mut snapshots = self.snapshots.lock().await;
        let mut observation = tree.as_ref().map(|t| {
            let base = if disable_diff {
                None
            } else {
                snapshots
                    .latest_snapshot(&target)
                    .filter(|rec| rec.display == display_geometry)
                    .map(|rec| {
                        (
                            rec.id.clone(),
                            project_tree(&rec.tree, screen_bounds, image_bounds),
                        )
                    })
            };
            let display = project_tree(t, screen_bounds, image_bounds);
            render_tree_with_options(
                &display,
                view,
                filter.as_deref(),
                offset,
                limit,
                base.as_ref().map(|(id, tr)| (id, tr.as_ref())),
                render_opts,
            )
        });

        if screen_locked
            && let Some(ref mut obs) = observation
        {
            let empty_roots = tree.as_ref().is_some_and(|t| t.roots.is_empty());
            if empty_roots && matches!(target, TargetId::DesktopWindow { .. }) {
                obs.tree_text = format!(
                    "[screen_locked=true: OS lock screen masks console desktop AX trees unless L3 AnyCuLockGuardian is installed; Stealth CDP browsers & isolated workspaces remain active]\n{}",
                    obs.tree_text
                );
            } else {
                obs.tree_text = format!(
                    "[screen_locked=true: screenshot unavailable, AX semantic refs active]\n{}",
                    obs.tree_text
                );
            }
        }

        let snapshot_id = tree.clone().map(|t| {
            snapshots.insert_observation(target.clone(), t, base_bounds, display_geometry)
        });

        let t_enc = Instant::now();
        let image_png_base64 = png_bytes
            .as_ref()
            .map(|b| base64::engine::general_purpose::STANDARD.encode(b));
        let encode_ms = t_enc.elapsed().as_millis() as u64;
        let scale_factor = screenshot_view_bounds
            .filter(|vb| vb.width > 0.0 && width > 0)
            .map(|vb| f64::from(width) / vb.width)
            .unwrap_or(1.0);
        let screenshot_id = png_bytes.as_ref().map(|_| {
            snapshots.insert_screenshot_with_regions(
                target.clone(),
                width,
                height,
                scale_factor,
                rect,
                screenshot_view_bounds,
                base_bounds,
                captured_regions,
            )
        });

        if matches!(
            target,
            TargetId::DesktopWindow { .. }
                | TargetId::BrowserTab { .. }
                | TargetId::MobileDevice { .. }
        ) {
            self.preview
                .set_active_target(
                    target.clone(),
                    self.desktop.clone(),
                    self.browser.clone(),
                    self.mobile.clone(),
                    self.hud_tx.clone(),
                )
                .await;
        }

        let _ = self.hud_tx.send(HudEvent::StatusChanged {
            state: if channel == ChannelKind::Dom {
                HudStateKind::ActiveBrowser
            } else {
                HudStateKind::ActiveDesktop
            },
            target_label: Some(target.app_identifier().to_string()),
            channel: Some(channel),
            summary: if screen_locked {
                "锁屏直通 AX 语义观测".into()
            } else {
                "已观测界面状态".into()
            },
            elapsed_ms: Some(t0.elapsed().as_millis() as u64),
            highlight_norm: None,
        });

        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let ax_nodes_count = tree.as_ref().map_or(0, count_non_ocr_nodes);
        let payload_bytes = image_png_base64.as_ref().map_or(0, String::len)
            + observation.as_ref().map_or(0, |o| o.tree_text.len());
        let ocr_nodes_count = desktop_timings.as_ref().map_or(0, |t| t.ocr_nodes);
        let ocr_cached = desktop_timings.as_ref().is_some_and(|t| t.ocr_cached);
        let mode_str = match mode {
            ObservationMode::Tree => "tree",
            ObservationMode::Image => "image",
            ObservationMode::Full => if fast_jpeg { "full_jpeg" } else { "full" },
        };
        let stages_ms = Some(ObserveStageTimings {
            lock_wait_ms: Some(lock_wait_ms),
            ax_ms: desktop_timings.as_ref().and_then(|t| t.ax_ms),
            capture_ms: desktop_timings.as_ref().and_then(|t| t.capture_ms),
            ocr_ms: desktop_timings.as_ref().and_then(|t| t.ocr_ms),
            encode_ms: Some(encode_ms),
        });
        let obs_stats = Some(ObserveStats {
            mode: mode_str.to_string(),
            ax_nodes: ax_nodes_count,
            ocr_nodes: ocr_nodes_count,
            ocr_cached,
            dirty_roi: dirty_roi_norm.is_some(),
            payload_bytes,
        });
        self.record_audit_with_stall(AuditEntry {
            ts_unix_ms: now_unix_ms(),
            op: "observe".into(),
            target: Some(target.app_identifier().to_string()),
            channel: Some(channel_name(channel).into()),
            ok: true,
            verified: Some(true),
            elapsed_ms,
            stages_ms,
            obs_stats,
            visual_changed: dirty_roi_norm.as_ref().map(|_| true),
            ..Default::default()
        });

        DaemonResponse::Observed(Box::new(ObserveResult {
            target,
            channel,
            snapshot_id,
            screenshot_id,
            observation,
            tree,
            image_png_base64,
            image_mime,
            image_width: if width > 0 { Some(width) } else { None },
            image_height: if height > 0 { Some(height) } else { None },
            screen_bounds,
            window_bounds,
            image_bounds,
            scale_factor: image_bounds.and(screen_bounds).map(|_| scale_factor),
            tree_space,
            dirty_roi_norm,
            screen_locked,
            window_minimized,
            wait_matched,
        }))
    }

    async fn handle_action(&self, req: ActionRequest, checked: Option<bool>) -> DaemonResponse {
        // Serialize all targeted BrowserTabAction commands (navigation, close,
        // wait_for, handle_dialog, upload_file, set_download_behavior, cdp) before
        // evaluating pause and policy so queued commands observe pause state and
        // never race on the same tab.
        let paused = self.is_paused();
        let _tab_lock = if !paused
            && let ActionRequest::BrowserTab { tab_action } = &req
            && let Some(target) = browser_tab_action_target(tab_action)
        {
            Some(self.lock_for_target(target).await.lock_owned().await)
        } else {
            None
        };
        if paused || self.is_paused() {
            let msg = "anyCu 已被用户暂停，请在浮窗或托盘点击恢复";
            self.record_error_audit(
                action_op_name(&req),
                action_target(&req).map(|t| t.app_identifier()),
                None,
                0,
                ActionErrorCode::PausedByUser,
                action_locator_kind(&req),
                msg,
            );
            return DaemonResponse::Error {
                code: ActionErrorCode::PausedByUser,
                message: msg.into(),
                missing_permission: None,
                suggested_action: None,
            };
        }

        self.refresh_active_wake_lease("anyCu action");

        match self.policy.lock().await.evaluate(&req) {
            PolicyDecision::Allow => {}
            PolicyDecision::PromptUser { reason } | PolicyDecision::Deny { reason } => {
                self.record_error_audit(
                    action_op_name(&req),
                    action_target(&req).map(|t| t.app_identifier()),
                    None,
                    0,
                    ActionErrorCode::PolicyDenied,
                    action_locator_kind(&req),
                    &reason,
                );
                return DaemonResponse::Error {
                    code: ActionErrorCode::PolicyDenied,
                    message: reason,
                    missing_permission: None,
                    suggested_action: None,
                };
            }
        }

        if let ActionRequest::Workspace { workspace_action } = &req {
            return self.handle_workspace_action(workspace_action).await;
        }

        if let ActionRequest::Mobile { mobile_action } = &req {
            return self.handle_mobile_action(mobile_action).await;
        }

        if let ActionRequest::BrowserTab { tab_action } = &req {
            let upload_target = match tab_action {
                BrowserTabAction::UploadFile { target, .. } => Some(target.clone()),
                _ => None,
            };
            let mut req = req;
            let (resolved_backend_node_id, resolved_rect) = if let Some(target) = upload_target {
                match self.ground_action(&target, &mut req).await {
                    Ok((backend_key, rect, _, _)) => (
                        backend_key.as_deref().and_then(|k| k.parse::<i64>().ok()),
                        rect,
                    ),
                    Err(resp) => {
                        if let DaemonResponse::Error { code, message, .. } = &resp {
                            self.record_error_audit(
                                "browser_tab",
                                Some(target.app_identifier()),
                                Some(ChannelKind::Dom),
                                0,
                                *code,
                                action_locator_kind(&req),
                                message,
                            );
                        }
                        return resp;
                    }
                }
            } else {
                (None, None)
            };
            let receipt = self
                .browser
                .execute_action(&req, resolved_backend_node_id, resolved_rect)
                .await;
            if let Some(kind) = receipt.missing_permission {
                self.notify_missing_permission(kind, "等待你在 Chrome 点击「允许」远程调试")
                    .await;
            }
            self.record_audit_with_stall(AuditEntry {
                ts_unix_ms: now_unix_ms(),
                op: "browser_tab".into(),
                target: Some("browser".into()),
                channel: Some(channel_name(receipt.channel).into()),
                ok: receipt.ok,
                verified: Some(receipt.verified),
                elapsed_ms: receipt.elapsed_ms,
                error_code: receipt.error_code.map(|c| format!("{c:?}")),
                delivery_note: receipt.delivery_note.as_deref().map(sanitize_note),
                ..Default::default()
            });
            return DaemonResponse::Action(receipt);
        }

        let Some(target) = action_target(&req).cloned() else {
            self.record_error_audit(
                action_op_name(&req),
                None,
                None,
                0,
                ActionErrorCode::InternalError,
                action_locator_kind(&req),
                "missing target",
            );
            return DaemonResponse::Error {
                code: ActionErrorCode::InternalError,
                message: "missing target".into(),
                missing_permission: None,
                suggested_action: None,
            };
        };

        let lock = self.lock_for_target(&target).await;
        let _guard = lock.lock().await;
        if let TargetId::DesktopWindow {
            app_id,
            pid,
            window_id,
        } = &target
        {
            let desktop = Arc::clone(&self.desktop);
            let app_id_owned = app_id.clone();
            let pid_val = *pid;
            let wid_val = *window_id;
            let matches = tokio::task::spawn_blocking(move || {
                desktop.matches_window_owner(&app_id_owned, pid_val, wid_val)
            })
            .await
            .unwrap_or(false);
            if !matches {
                let msg = "application, PID and window identity do not match".to_string();
                self.record_error_audit(
                    action_op_name(&req),
                    Some(app_id),
                    Some(ChannelKind::Ax),
                    0,
                    ActionErrorCode::TargetNotFound,
                    action_locator_kind(&req),
                    &msg,
                );
                return DaemonResponse::Error {
                    code: ActionErrorCode::TargetNotFound,
                    message: msg,
                    missing_permission: None,
                    suggested_action: Some("list_targets".into()),
                };
            }
        }

        struct InFlightDesktopGuard<'a>(&'a dyn DesktopBackend);
        impl Drop for InFlightDesktopGuard<'_> {
            fn drop(&mut self) {
                self.0.set_desktop_action_in_flight(false);
            }
        }
        let in_flight = if let TargetId::DesktopWindow { window_id, .. } = &target
            && *window_id > 0
            && !self.desktop.is_screen_locked()
        {
            self.desktop.set_desktop_action_in_flight(true);
            Some(InFlightDesktopGuard(self.desktop.as_ref()))
        } else {
            None
        };

        let action_started = Instant::now();
        let mut req = req;
        let locator_kind = action_locator_kind(&req);
        let grounded = async {
            let toggle = self.ground_toggle(&req, checked).await?;
            if in_flight.is_some()
                && self.desktop.is_window_tuck_enabled()
                && let TargetId::DesktopWindow {
                    app_id,
                    pid,
                    window_id,
                } = target.clone()
            {
                // Reject invalid locators before moving a window. Ground again after
                // placement for fresh geometry and TTL; drag rewrites both endpoints.
                if toggle.is_none() {
                    self.ground_action(&target, &mut req.clone()).await?;
                }
                let desktop = Arc::clone(&self.desktop);
                let _ = tokio::task::spawn_blocking(move || {
                    desktop.tuck_desktop_window(pid, window_id, &app_id);
                })
                .await;
            }
            if let Some(toggle) = toggle {
                let node = &toggle.node;
                return Ok((
                    (
                        node.backend_key.clone(),
                        node.bounds,
                        Some(node.role.clone()),
                        Some(node.clone()),
                    ),
                    Some(toggle),
                ));
            }
            self.ground_action(&target, &mut req)
                .await
                .map(|ground| (ground, None))
        }
        .await;
        let ((backend_key, resolved_rect, resolved_role, resolved_node), toggle) = match grounded {
            Ok(result) => result,
            Err(resp) => {
                if let DaemonResponse::Error { code, message, .. } = &resp {
                    self.record_error_audit(
                        action_op_name(&req),
                        Some(target.app_identifier()),
                        None,
                        action_started.elapsed().as_millis() as u64,
                        *code,
                        locator_kind.clone(),
                        message,
                    );
                }
                return resp;
            }
        };

        let req = if let ActionRequest::Click {
            target: click_target,
            locator,
            button,
            count,
            hold_ms,
            channel_pref: ActionChannelPreference::Auto,
        } = &req
            && toggle.is_none()
            && let TargetId::DesktopWindow { pid, .. } = &target
            && resolved_rect.is_some()
            && let Some(role) = resolved_role.as_deref()
            && self
                .ax_affinity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .prefers_bg_msg(*pid, role)
        {
            ActionRequest::Click {
                target: click_target.clone(),
                locator: locator.clone(),
                button: *button,
                count: *count,
                hold_ms: *hold_ms,
                channel_pref: ActionChannelPreference::BgMsg,
            }
        } else {
            req
        };

        let click_check_before = if let ActionRequest::Click {
            channel_pref: ActionChannelPreference::Auto,
            locator,
            ..
        } = &req
            && toggle.is_none()
            && !matches!(locator, TargetLocator::Coords { .. })
            && let TargetId::DesktopWindow { window_id, .. } = &target
            && resolved_rect.is_some()
            && !self.desktop.is_screen_locked()
        {
            self.desktop.sample_window_luma_signature(*window_id).await
        } else {
            None
        };

        let mut fallback_from = None;
        let mut receipt = match (&target, toggle.as_ref()) {
            (TargetId::BrowserTab { .. }, _) => {
                let backend_node_id = backend_key.as_deref().and_then(|k| k.parse::<i64>().ok());
                self.browser
                    .execute_action(&req, backend_node_id, resolved_rect)
                    .await
            }
            (TargetId::DesktopWindow { pid, window_id, .. }, Some(toggle)) => {
                let (mut receipt, retried) = self
                    .execute_toggle(&req, *pid, *window_id, toggle, checked)
                    .await;
                if retried {
                    fallback_from = Some("ax".into());
                }
                receipt.elapsed_ms = action_started.elapsed().as_millis() as u64;
                receipt
            }
            (TargetId::DesktopWindow { .. }, None) => {
                self.desktop
                    .execute_action_with_node(
                        &req,
                        resolved_node.as_ref(),
                        backend_key.as_deref(),
                        resolved_rect,
                    )
                    .await
            }
            (TargetId::WorkspaceWindow { workspace_id, .. }, _) => {
                self.workspaces
                    .execute_workspace_action(
                        workspace_id,
                        &req,
                        backend_key.as_deref(),
                        resolved_rect,
                    )
                    .await
            }
            (
                TargetId::MobileDevice {
                    device_id,
                    platform,
                },
                _,
            ) => {
                self.cache_mobile_platform(device_id, *platform);
                match self
                    .execute_mobile_target_action(
                        device_id,
                        *platform,
                        &req,
                        resolved_rect,
                        action_started,
                    )
                    .await
                {
                    Ok(r) => r,
                    Err(err_resp) => {
                        if let DaemonResponse::Error { code, message, .. } = &err_resp {
                            self.record_error_audit(
                                action_op_name(&req),
                                Some(target.app_identifier()),
                                Some(mobile_channel_for_platform(*platform)),
                                action_started.elapsed().as_millis() as u64,
                                *code,
                                locator_kind.clone(),
                                message,
                            );
                        }
                        return err_resp;
                    }
                }
            }
        };

        // Qt/CEF apps (e.g. WPS) may return `kAXErrorSuccess` on `AXPress` without triggering any
        // UI change. Verify luma visual delta and automatically fall back once to `CGEventPostToPid`,
        // updating `(pid, role)` channel affinity so repeated no-op probes are skipped.
        let mut visual_changed: Option<bool> = None;
        if receipt.ok
            && receipt.channel == ChannelKind::Ax
            && let Some(before) = click_check_before
            && let TargetId::DesktopWindow { pid, window_id, .. } = &target
            && let ActionRequest::Click {
                target: click_target,
                locator,
                button,
                count,
                hold_ms,
                channel_pref: ActionChannelPreference::Auto,
            } = &req
        {
            tokio::time::sleep(std::time::Duration::from_millis(45)).await;
            let after_ax = self.desktop.sample_window_luma_signature(*window_id).await;
            let ax_changed = after_ax
                .as_ref()
                .is_some_and(|after| diff_dirty_roi(&before, after, 6).is_some());
            if ax_changed {
                visual_changed = Some(true);
                if let Some(role) = resolved_role.as_deref() {
                    self.ax_affinity
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_ax_succeeded(*pid, role);
                }
            } else if after_ax.is_some() && !self.is_paused() && !self.desktop.is_screen_locked() {
                fallback_from = Some("ax".into());
                let fb_req = ActionRequest::Click {
                    target: click_target.clone(),
                    locator: locator.clone(),
                    button: *button,
                    count: *count,
                    hold_ms: *hold_ms,
                    channel_pref: ActionChannelPreference::BgMsg,
                };
                let fb_receipt = self
                    .desktop
                    .execute_action(&fb_req, None, resolved_rect)
                    .await;
                if fb_receipt.ok {
                    tokio::time::sleep(std::time::Duration::from_millis(35)).await;
                    let after_fb = self.desktop.sample_window_luma_signature(*window_id).await;
                    let fb_changed = after_fb
                        .as_ref()
                        .is_some_and(|after| diff_dirty_roi(&before, after, 6).is_some());
                    visual_changed = Some(fb_changed);
                    if fb_changed
                        && let Some(role) = resolved_role.as_deref()
                    {
                        self.ax_affinity
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .record_ax_noop_bg_succeeded(*pid, role);
                    }
                    receipt.channel = fb_receipt.channel;
                    receipt.verified = fb_changed;
                    receipt.elapsed_ms = action_started.elapsed().as_millis() as u64;
                    receipt.delivery_note = Some(if fb_changed {
                        "AXPress had no visual effect; succeeded via CGEventPostToPid fallback"
                            .into()
                    } else {
                        "AXPress had no visual effect; auto-retried via CGEventPostToPid (no visual diff detected)"
                            .into()
                    });
                }
            }
        }

        self.record_audit_with_stall(AuditEntry {
            ts_unix_ms: now_unix_ms(),
            op: if checked.is_some() {
                "check"
            } else {
                action_op_name(&req)
            }
            .into(),
            target: Some(target.app_identifier().to_string()),
            channel: Some(channel_name(receipt.channel).into()),
            ok: receipt.ok,
            verified: Some(receipt.verified),
            elapsed_ms: receipt.elapsed_ms,
            error_code: receipt.error_code.map(|c| format!("{c:?}")),
            delivery_note: receipt.delivery_note.as_deref().map(sanitize_note),
            locator_kind,
            target_role: resolved_role.clone(),
            visual_changed,
            fallback_from,
            ..Default::default()
        });

        if let Some(kind) = receipt.missing_permission {
            self.notify_missing_permission(kind, "执行后台动作").await;
        } else if receipt.ok {
            if matches!(
                target,
                TargetId::DesktopWindow { .. }
                    | TargetId::BrowserTab { .. }
                    | TargetId::MobileDevice { .. }
            ) {
                self.preview
                    .set_active_target(
                        target.clone(),
                        self.desktop.clone(),
                        self.browser.clone(),
                        self.mobile.clone(),
                        self.hud_tx.clone(),
                    )
                    .await;
            }
            let highlight_norm = match &target {
                TargetId::DesktopWindow { window_id, .. } => self
                    .desktop
                    .window_bounds(*window_id)
                    .and_then(|win_bounds| {
                        let act_rect = action_coords_rect(&req, resolved_rect);
                        act_rect.and_then(|r| compute_highlight_norm(win_bounds, r))
                    }),
                TargetId::BrowserTab { .. } => {
                    let tab_bounds = self
                        .snapshots
                        .lock()
                        .await
                        .latest_screenshot(&target)
                        .map(|rec| {
                            rec.view_bounds.unwrap_or_else(|| {
                                let sf = rec.scale_factor.max(1.0);
                                Rect {
                                    x: 0.0,
                                    y: 0.0,
                                    width: f64::from(rec.width) / sf,
                                    height: f64::from(rec.height) / sf,
                                }
                            })
                        });
                    tab_bounds.and_then(|tb| {
                        let act_rect = action_coords_rect(&req, resolved_rect);
                        act_rect.and_then(|r| compute_highlight_norm(tb, r))
                    })
                }
                TargetId::MobileDevice { device_id, .. } => {
                    let (dw, dh) = self.cached_mobile_screen_size(device_id).unwrap_or((1080, 2400));
                    let dev_bounds = Rect {
                        x: 0.0,
                        y: 0.0,
                        width: f64::from(dw.max(1)),
                        height: f64::from(dh.max(1)),
                    };
                    action_coords_rect(&req, resolved_rect)
                        .and_then(|r| compute_highlight_norm(dev_bounds, r))
                }
                TargetId::WorkspaceWindow { .. } => None,
            };
            self.preview
                .set_highlight(Some(target.key()), highlight_norm)
                .await;
            let _ = self.hud_tx.send(HudEvent::StatusChanged {
                state: if receipt.channel == ChannelKind::Dom {
                    HudStateKind::ActiveBrowser
                } else {
                    HudStateKind::ActiveDesktop
                },
                target_label: Some(target.app_identifier().to_string()),
                channel: Some(receipt.channel),
                summary: action_summary(&req),
                elapsed_ms: Some(receipt.elapsed_ms),
                highlight_norm,
            });
        }

        DaemonResponse::Action(receipt)
    }

    async fn handle_wait_settled(
        &self,
        target: TargetId,
        min_quiet_ms: u64,
        timeout_ms: u64,
        stable: bool,
    ) -> DaemonResponse {
        let started = Instant::now();
        let quiet_ms = min_quiet_ms.clamp(16, 2_000);
        let max_ms = timeout_ms.clamp(quiet_ms, 10_000);
        let no_change_cap_ms = (quiet_ms * 3).min(max_ms);
        let key = target.key();

        let (receipt, visual_changed) = match &target {
            TargetId::DesktopWindow { pid, window_id, .. } if stable => {
                self.wait_stable(*pid, *window_id, quiet_ms, timeout_ms)
                    .await
            }
            TargetId::DesktopWindow { window_id, .. } => {
                let mut changed = false;
                let mut dirty_roi = None;
                let mut last_change_at = Instant::now();

                if let Some(mut last_sig) =
                    self.desktop.sample_window_luma_signature(*window_id).await
                {
                    {
                        let mut sigs = self.grid_sigs.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(prev) = sigs.get(&key)
                            && let Some(roi) = diff_dirty_roi(prev, &last_sig, 6)
                        {
                            changed = true;
                            dirty_roi = Some(roi);
                            last_change_at = Instant::now();
                        }
                        sigs.insert(key.clone(), last_sig.clone());
                    }

                    let mut settled = false;
                    loop {
                        let elapsed_total = started.elapsed().as_millis() as u64;
                        if changed && (last_change_at.elapsed().as_millis() as u64) >= quiet_ms {
                            settled = true;
                            break;
                        }
                        if !changed && elapsed_total >= no_change_cap_ms {
                            settled = true;
                            break;
                        }
                        if elapsed_total >= max_ms {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(16)).await;
                        if let Some(curr) =
                            self.desktop.sample_window_luma_signature(*window_id).await
                        {
                            if let Some(roi) = diff_dirty_roi(&last_sig, &curr, 6) {
                                changed = true;
                                dirty_roi = Some(roi);
                                last_change_at = Instant::now();
                            }
                            last_sig = curr;
                        }
                    }

                    self.grid_sigs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(key, last_sig);

                    let elapsed = started.elapsed().as_millis() as u64;
                    let mut r = ActionReceipt::success(ChannelKind::Ax, elapsed, settled);
                    r.delivery_note = Some(if changed {
                        format!("settled after change in {elapsed}ms")
                    } else {
                        format!("quiet steady in {elapsed}ms")
                    });
                    r.data = Some(json!({
                        "settled": settled,
                        "changed": changed,
                        "elapsed_ms": elapsed,
                        "dirty_roi_norm": dirty_roi,
                    }));
                    (r, Some(changed))
                } else {
                    let elapsed = started.elapsed().as_millis() as u64;
                    let mut r = ActionReceipt::success(ChannelKind::Ax, elapsed, false);
                    r.delivery_note = Some("window luma signature unavailable".into());
                    r.data = Some(json!({
                        "settled": false,
                        "changed": false,
                        "elapsed_ms": elapsed,
                        "dirty_roi_norm": Value::Null,
                    }));
                    (r, None)
                }
            }
            TargetId::BrowserTab { .. } => {
                let probe_js = "JSON.stringify({ready:document.readyState,len:(document.body&&document.body.innerText?document.body.innerText.length:0),nodes:document.getElementsByTagName('*').length})";
                let mut last_state: Option<String> = None;
                let mut changed = false;
                let mut last_change_at = Instant::now();
                let settled: bool;

                loop {
                    let elapsed_total = started.elapsed().as_millis() as u64;
                    let receipt = self
                        .browser
                        .execute_action(
                            &ActionRequest::BrowserEval {
                                target: target.clone(),
                                code: probe_js.into(),
                            },
                            None,
                            None,
                        )
                        .await;
                    let curr_str = receipt
                        .data
                        .as_ref()
                        .and_then(|d| {
                            d.as_str()
                                .or_else(|| d.get("result").and_then(|v| v.as_str()))
                        })
                        .map(ToString::to_string)
                        .unwrap_or_default();
                    let ready_complete = curr_str.contains("\"complete\"");
                    if let Some(ref prev) = last_state
                        && *prev != curr_str
                    {
                        changed = true;
                        last_change_at = Instant::now();
                    }
                    last_state = Some(curr_str);

                    if ready_complete
                        && ((changed && (last_change_at.elapsed().as_millis() as u64) >= quiet_ms)
                            || (!changed && elapsed_total >= no_change_cap_ms))
                    {
                        settled = true;
                        break;
                    }
                    if elapsed_total >= max_ms {
                        settled = !stable && ready_complete;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(16)).await;
                }

                let elapsed = started.elapsed().as_millis() as u64;
                let mut r = ActionReceipt::success(ChannelKind::Dom, elapsed, settled);
                r.data = Some(json!({
                    "settled": settled,
                    "changed": changed,
                    "elapsed_ms": elapsed,
                    "dirty_roi_norm": Value::Null,
                }));
                (r, Some(changed))
            }
            TargetId::WorkspaceWindow { .. } => {
                tokio::time::sleep(std::time::Duration::from_millis(quiet_ms)).await;
                let elapsed = started.elapsed().as_millis() as u64;
                let mut r = ActionReceipt::success(ChannelKind::Isolated, elapsed, true);
                r.data = Some(json!({
                    "settled": true,
                    "changed": false,
                    "elapsed_ms": elapsed,
                    "dirty_roi_norm": Value::Null,
                }));
                (r, Some(false))
            }
            TargetId::MobileDevice {
                device_id,
                platform,
            } => {
                self.wait_settled_mobile(&target, device_id, *platform, quiet_ms, max_ms, started)
                    .await
            }
        };

        self.record_audit_with_stall(AuditEntry {
            ts_unix_ms: now_unix_ms(),
            op: "wait_settled".into(),
            target: Some(target.app_identifier().to_string()),
            channel: Some(channel_name(receipt.channel).into()),
            ok: receipt.ok,
            verified: Some(receipt.verified),
            elapsed_ms: receipt.elapsed_ms,
            delivery_note: receipt.delivery_note.as_deref().map(sanitize_note),
            visual_changed,
            ..Default::default()
        });
        DaemonResponse::Action(receipt)
    }

    #[allow(clippy::result_large_err)]
    async fn ground_action(
        &self,
        target: &TargetId,
        req: &mut ActionRequest,
    ) -> Result<(Option<String>, Option<Rect>, Option<String>, Option<UiNode>), DaemonResponse> {
        let map_snap_err = |e: SnapshotError| -> DaemonResponse {
            let code = match e {
                SnapshotError::StaleScreenshot(_) => ActionErrorCode::StaleScreenshot,
                SnapshotError::OutsideFrame(..) => ActionErrorCode::TargetNotFound,
                SnapshotError::TransparentEdge => ActionErrorCode::BackgroundDeliveryUnsupported,
                _ => ActionErrorCode::StaleSnapshot,
            };
            DaemonResponse::Error {
                code,
                message: e.to_string(),
                missing_permission: None,
                suggested_action: matches!(
                    code,
                    ActionErrorCode::StaleSnapshot | ActionErrorCode::StaleScreenshot
                )
                .then(|| "re_observe".into()),
            }
        };

        if let ActionRequest::Drag {
            screenshot_id,
            from,
            to,
            ..
        } = req
        {
            let snapshots = self.snapshots.lock().await;
            let rec = snapshots
                .verify_screenshot(screenshot_id, target)
                .map_err(map_snap_err)?;
            let (start, key) = rec.ground_pixel(from.x, from.y).map_err(map_snap_err)?;
            let end = rec.checked_point(to.x, to.y).map_err(map_snap_err)?;
            let live = match target {
                TargetId::DesktopWindow { window_id, .. } => self.desktop.window_bounds(*window_id),
                _ => None,
            };
            *from = rebase_point_for_window_move(start, rec.window_bounds, live);
            *to = rebase_point_for_window_move(end, rec.window_bounds, live);
            return Ok((key, None, None, None));
        }

        let locator = match &*req {
            ActionRequest::Click { locator, .. }
            | ActionRequest::SetValue { locator, .. }
            | ActionRequest::Select { locator, .. } => Some(locator),
            ActionRequest::TypeText { locator, .. }
            | ActionRequest::Paste { locator, .. }
            | ActionRequest::Scroll { locator, .. } => locator.as_ref(),
            ActionRequest::BrowserTab {
                tab_action: BrowserTabAction::UploadFile { locator, .. },
            } => Some(locator),
            _ => None,
        };

        let Some(loc) = locator else {
            return Ok((None, None, None, None));
        };

        match loc {
            TargetLocator::Ref {
                ref_id,
                snapshot_id,
            } => {
                let snapshots = self.snapshots.lock().await;
                let (rec, node) = snapshots
                    .resolve_ref(snapshot_id, target, ref_id)
                    .map_err(map_snap_err)?;
                let live_wb = if let TargetId::DesktopWindow { window_id, .. } = target {
                    self.desktop.window_bounds(*window_id)
                } else {
                    None
                };
                let bounds = node
                    .bounds
                    .map(|b| rebase_rect_for_window_move(b, rec.window_bounds, live_wb));
                let mut rebased_node = node.clone();
                rebased_node.bounds = bounds;
                Ok((
                    node.backend_key.clone(),
                    bounds,
                    Some(node.role.clone()),
                    Some(rebased_node),
                ))
            }
            TargetLocator::Coords {
                x,
                y,
                screenshot_id,
            } => {
                let snapshots = self.snapshots.lock().await;
                let rec = snapshots
                    .verify_screenshot(screenshot_id, target)
                    .map_err(map_snap_err)?;
                let (raw_pt, key) = rec.ground_pixel(*x, *y).map_err(map_snap_err)?;
                let live_wb = if let TargetId::DesktopWindow { window_id, .. } = target {
                    self.desktop.window_bounds(*window_id)
                } else {
                    None
                };
                let pt = rebase_point_for_window_move(raw_pt, rec.window_bounds, live_wb);
                Ok((
                    key,
                    Some(Rect {
                        x: pt.x,
                        y: pt.y,
                        width: 0.0,
                        height: 0.0,
                    }),
                    None,
                    None,
                ))
            }
            TargetLocator::Semantic {
                role,
                name,
                label,
                placeholder,
                css,
            } => {
                if matches!(target, TargetId::BrowserTab { .. }) {
                    let snapshots = self.snapshots.lock().await;
                    if css.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                        if snapshots.latest_snapshot(target).is_none()
                            && snapshots.latest_screenshot(target).is_none()
                        {
                            return Err(DaemonResponse::Error {
                                code: ActionErrorCode::StaleSnapshot,
                                message:
                                    "no fresh browser snapshot or screenshot for CSS locator; call observe first"
                                        .into(),
                                missing_permission: None,
                                suggested_action: Some("re_observe".into()),
                            });
                        }
                        return Ok((None, None, None, None));
                    }
                    let Some(rec) = snapshots.latest_snapshot(target) else {
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::StaleSnapshot,
                            message:
                                "no fresh browser snapshot for semantic locator; call observe first"
                                    .into(),
                            missing_permission: None,
                            suggested_action: Some("re_observe".into()),
                        });
                    };
                    let query = NodeQuery {
                        role: role.clone(),
                        name: name.clone().or_else(|| label.clone()),
                        value: None,
                        url: None,
                        identifier: None,
                        contains: placeholder.clone(),
                        limit: Some(1),
                    };
                    let matches = find_nodes(&rec.tree, &query);
                    let Some(first) = matches.first() else {
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::TargetNotFound,
                            message:
                                "semantic locator matched no node in latest browser snapshot".into(),
                            missing_permission: None,
                            suggested_action: Some("re_observe".into()),
                        });
                    };
                    let Some(node) = rec.tree.find_by_ref(&first.ref_id) else {
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::TargetNotFound,
                            message: "resolved ref missing in browser snapshot tree".into(),
                            missing_permission: None,
                            suggested_action: Some("re_observe".into()),
                        });
                    };
                    return Ok((
                        node.backend_key.clone(),
                        node.bounds,
                        Some(node.role.clone()),
                        Some(node.clone()),
                    ));
                }

                let q_key = format!(
                    "r={}|n={}|l={}|p={}|c={}",
                    role.as_deref().unwrap_or(""),
                    name.as_deref().unwrap_or(""),
                    label.as_deref().unwrap_or(""),
                    placeholder.as_deref().unwrap_or(""),
                    css.as_deref().unwrap_or(""),
                );

                // L0 layout anchor cache (1-2ms fast path with 8x8 local patch fingerprint verification)
                if let TargetId::DesktopWindow {
                    app_id, window_id, ..
                } = target
                    && let Some(wb) = self.desktop.window_bounds(*window_id)
                {
                    let peeked_center = self
                        .anchors
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .peek(app_id, wb, &q_key)
                        .map(|a| a.center_norm());
                    if let Some(center) = peeked_center {
                        let live_hash = self.desktop.sample_window_patch_8x8(*window_id, center).await;
                        if let Some((rect, bkey)) = self
                            .anchors
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .resolve_verified(app_id, wb, &q_key, live_hash)
                        {
                            return Ok((bkey, Some(rect), role.clone(), None));
                        }
                    }
                }

                // L1 AX / L2 OCR snapshot fallback + auto-record into L0 cache
                let (backend_key, bounds, resolved_role, resolved_node) = {
                    let snapshots = self.snapshots.lock().await;
                    let Some(rec) = snapshots.latest_snapshot(target) else {
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::StaleSnapshot,
                            message:
                                "no fresh desktop snapshot for semantic locator; call observe first"
                                    .into(),
                            missing_permission: None,
                            suggested_action: Some("re_observe".into()),
                        });
                    };
                    let query = NodeQuery {
                        role: role.clone(),
                        name: name.clone().or_else(|| label.clone()),
                        value: None,
                        url: None,
                        identifier: None,
                        contains: placeholder.clone().or_else(|| css.clone()),
                        limit: Some(1),
                    };
                    let matches = find_nodes(&rec.tree, &query);
                    let Some(first) = matches.first() else {
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::TargetNotFound,
                            message: "semantic locator matched no node in latest snapshot".into(),
                            missing_permission: None,
                            suggested_action: Some("re_observe".into()),
                        });
                    };
                    let Some(node) = rec.tree.find_by_ref(&first.ref_id) else {
                        return Err(DaemonResponse::Error {
                            code: ActionErrorCode::TargetNotFound,
                            message: "resolved ref missing in snapshot tree".into(),
                            missing_permission: None,
                            suggested_action: Some("re_observe".into()),
                        });
                    };
                    let live_wb = if let TargetId::DesktopWindow { window_id, .. } = target {
                        self.desktop.window_bounds(*window_id)
                    } else {
                        None
                    };
                    let rebased_bounds = node
                        .bounds
                        .map(|b| rebase_rect_for_window_move(b, rec.window_bounds, live_wb));
                    let mut rebased_node = node.clone();
                    rebased_node.bounds = rebased_bounds;
                    (
                        node.backend_key.clone(),
                        rebased_bounds,
                        Some(node.role.clone()),
                        Some(rebased_node),
                    )
                };

                if let (
                    TargetId::DesktopWindow {
                        app_id, window_id, ..
                    },
                    Some(target_rect),
                ) = (target, bounds)
                    && let Some(wb) = self.desktop.window_bounds(*window_id)
                    && wb.width > 1.0
                    && wb.height > 1.0
                {
                    let cx = ((target_rect.x + target_rect.width * 0.5 - wb.x) / wb.width)
                        .clamp(0.0, 1.0);
                    let cy = ((target_rect.y + target_rect.height * 0.5 - wb.y) / wb.height)
                        .clamp(0.0, 1.0);
                    let patch_hash = self
                        .desktop
                        .sample_window_patch_8x8(*window_id, (cx, cy))
                        .await;
                    self.anchors
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record(app_id, wb, &q_key, target_rect, patch_hash, backend_key.clone());
                }

                Ok((backend_key, bounds, resolved_role, resolved_node))
            }
        }
    }

    fn cache_mobile_platform(&self, device_id: &str, platform: MobilePlatform) {
        self.mobile_platforms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(device_id.to_string(), platform);
    }

    fn cache_mobile_screen_size(&self, device_id: &str, size: (u32, u32)) {
        if size.0 > 0 && size.1 > 0 {
            self.mobile_screen_sizes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(device_id.to_string(), size);
        }
    }

    fn cache_mobile_device_meta(&self, dev: &anycu_core::MobileDeviceInfo) {
        self.cache_mobile_platform(&dev.device_id, dev.platform);
        if let Some(sz) = dev.screen_size {
            self.cache_mobile_screen_size(&dev.device_id, sz);
        }
    }

    fn cached_mobile_screen_size(&self, device_id: &str) -> Option<(u32, u32)> {
        self.mobile_screen_sizes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .copied()
    }

    async fn resolve_mobile_platform(&self, device_id: &str) -> MobilePlatform {
        if let Some(p) = self
            .mobile_platforms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .copied()
        {
            return p;
        }
        if let Ok(devices) = self.mobile.driver().list_devices().await {
            for d in &devices {
                self.cache_mobile_device_meta(d);
            }
            if let Some(found) = devices.into_iter().find(|d| d.device_id == device_id) {
                return found.platform;
            }
        }
        if DefaultMobileDriver::looks_like_ios_device_id(device_id) {
            MobilePlatform::Ios
        } else {
            MobilePlatform::Android
        }
    }

    async fn resolve_mobile_screen_size_opt(&self, device_id: &str) -> Option<(u32, u32)> {
        if let Some(sz) = self.cached_mobile_screen_size(device_id) {
            return Some(sz);
        }
        if let Ok(sz) = self.mobile.driver().get_screen_size(device_id).await {
            let pair = (sz.width, sz.height);
            self.cache_mobile_screen_size(device_id, pair);
            return Some(pair);
        }
        None
    }

    async fn resolve_mobile_screen_size(
        &self,
        device_id: &str,
        platform: MobilePlatform,
    ) -> (u32, u32) {
        self.resolve_mobile_screen_size_opt(device_id)
            .await
            .unwrap_or(match platform {
                MobilePlatform::Android => (1080, 2400),
                MobilePlatform::Ios => (390, 844),
            })
    }

    async fn resolve_mobile_linked_window(
        &self,
        device_id: &str,
    ) -> Option<LinkedEmulatorWindow> {
        let windows = self.desktop.list_windows(None).await.unwrap_or_default();
        if let Some(custom) = self
            .mobile
            .resolve_linked_window(device_id, &[], &windows)
            .await
        {
            return Some(custom);
        }
        let devices = self.mobile.driver().list_devices().await.unwrap_or_default();
        for d in &devices {
            self.cache_mobile_device_meta(d);
        }
        self.mobile
            .resolve_linked_window(device_id, &devices, &windows)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn observe_mobile_device(
        &self,
        device_id: &str,
        platform: MobilePlatform,
        mode: ObservationMode,
        rect: Option<Rect>,
        fast_jpeg: bool,
        include_ocr: Option<bool>,
        som: bool,
    ) -> Result<MobileObserveOutput, (ActionErrorCode, String, Option<String>)> {
        let channel = mobile_channel_for_platform(platform);
        let include_tree = !matches!(mode, ObservationMode::Image);
        let include_image = !matches!(mode, ObservationMode::Tree);

        let mut obs = match self
            .mobile
            .driver()
            .observe(device_id, include_tree, include_image)
            .await
        {
            Ok(data) => data,
            Err(MobileError::DeviceNotFound(msg)) => {
                return Err((ActionErrorCode::TargetNotFound, msg, Some("list_targets".into())));
            }
            Err(MobileError::DeviceOffline { device_id, state }) => {
                return Err((
                    ActionErrorCode::TargetNotFound,
                    format!("mobile device '{device_id}' is {state}"),
                    Some("list_targets".into()),
                ));
            }
            Err(MobileError::CommandFailed { .. }) if include_image => {
                // Retry tree-only so FLAG_SECURE fallback can supply pixels from linked window.
                let tree_obs = self
                    .mobile
                    .driver()
                    .observe(device_id, include_tree, false)
                    .await
                    .ok();
                anycu_mobile::MobileObserveData {
                    tree: tree_obs.as_ref().and_then(|o| o.tree.clone()),
                    png_bytes: None,
                    width: tree_obs.as_ref().map_or(0, |o| o.width),
                    height: tree_obs.as_ref().map_or(0, |o| o.height),
                    scale_factor: 1.0,
                    display_id: tree_obs.and_then(|o| o.display_id),
                    flag_secure_suspected: true,
                }
            }
            Err(e) => return Err((map_mobile_error(&e), e.to_string(), None)),
        };

        if obs.width > 0 && obs.height > 0 {
            self.cache_mobile_screen_size(device_id, (obs.width, obs.height));
        } else if let Some((cw, ch)) = self.resolve_mobile_screen_size_opt(device_id).await {
            obs.width = cw;
            obs.height = ch;
        } else {
            let (dw, dh) = match platform {
                MobilePlatform::Android => (1080, 2400),
                MobilePlatform::Ios => (390, 844),
            };
            obs.width = dw;
            obs.height = dh;
        }

        let dev_w = obs.width.max(1);
        let dev_h = obs.height.max(1);
        let full_bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: f64::from(dev_w),
            height: f64::from(dev_h),
        };
        let view_device_bounds = compute_view_bounds(full_bounds, rect);

        let mut tree = obs.tree.take();
        let mut png_bytes = obs.png_bytes.take();
        let mut image_mime = png_bytes.as_ref().map(|_| "image/png".to_string());
        let mut rgba_bytes: Option<Vec<u8>> = None;
        let mut out_w = if png_bytes.is_some() { dev_w } else { 0 };
        let mut out_h = if png_bytes.is_some() { dev_h } else { 0 };
        let mut timings = None;
        let mut used_img_fallback = false;

        let need_img_fallback = include_image && (obs.flag_secure_suspected || png_bytes.is_none());
        let need_tree_fallback =
            include_tree && tree.as_ref().is_none_or(|t| t.roots.is_empty());

        if (need_img_fallback || need_tree_fallback) && !self.desktop.is_screen_locked()
            && let Some(linked) = self.resolve_mobile_linked_window(device_id).await
            && let TargetId::DesktopWindow {
                app_id,
                pid,
                window_id,
            } = &linked.window_target
        {
            // Strict lock ordering: caller holds MobileDevice lock; acquire DesktopWindow lock second.
            let win_lock = self.lock_for_target(&linked.window_target).await;
            let _win_guard = win_lock.lock().await;

            if let Ok(live_wb) = self
                .verify_live_linked_desktop_window(app_id, *pid, *window_id)
                .await
            {
                let live_vp = rebase_viewport(&linked, live_wb);
                let desktop_crop = Rect {
                    x: live_vp.x + view_device_bounds.x * (live_vp.width / f64::from(dev_w)),
                    y: live_vp.y + view_device_bounds.y * (live_vp.height / f64::from(dev_h)),
                    width: (view_device_bounds.width * (live_vp.width / f64::from(dev_w)))
                        .max(1.0),
                    height: (view_device_bounds.height * (live_vp.height / f64::from(dev_h)))
                        .max(1.0),
                };
                let fb_mode = match (need_img_fallback, need_tree_fallback) {
                    (true, true) => ObservationMode::Full,
                    (true, false) => ObservationMode::Image,
                    (false, true) => ObservationMode::Tree,
                    (false, false) => ObservationMode::Tree,
                };
                let fb_opts = DesktopObserveOptions {
                    fast_jpeg: fast_jpeg || som,
                    include_ocr: Some(include_ocr.unwrap_or(true)),
                };
                if let Ok(fb) = self
                    .desktop
                    .observe_window_with_options(
                        *pid,
                        *window_id,
                        fb_mode,
                        Some(desktop_crop),
                        need_img_fallback || som,
                        fb_opts,
                    )
                    .await
                {
                    let cap_win = fb.capture.as_ref().map(|c| c.window).unwrap_or(live_wb);
                    if need_img_fallback && fb.png_bytes.is_some() {
                        png_bytes = fb.png_bytes;
                        image_mime = fb
                            .image_mime
                            .or_else(|| png_bytes.as_ref().map(|_| "image/png".to_string()));
                        rgba_bytes = fb.rgba_bytes;
                        out_w = fb.width;
                        out_h = fb.height;
                        used_img_fallback = true;
                    }
                    if need_tree_fallback
                        && let Some(mut fb_tree) = fb.tree
                        && !fb_tree.roots.is_empty()
                    {
                        let origin_x = cap_win.x + live_vp.x;
                        let origin_y = cap_win.y + live_vp.y;
                        let sx = f64::from(dev_w) / live_vp.width.max(1.0);
                        let sy = f64::from(dev_h) / live_vp.height.max(1.0);
                        translate_desktop_tree_to_device(
                            &mut fb_tree,
                            origin_x,
                            origin_y,
                            sx,
                            sy,
                        );
                        tree = Some(fb_tree);
                    }
                    timings = fb.timings;
                }
            }
        }

        if !used_img_fallback
            && let Some(raw_png) = png_bytes.take()
        {
            let needs_reencode = rect.is_some() || fast_jpeg;
            let processed = tokio::task::spawn_blocking(move || {
                let mut img = image::load_from_memory(&raw_png).ok()?;
                if rect.is_some() {
                    let sx = f64::from(img.width()) / f64::from(dev_w);
                    let sy = f64::from(img.height()) / f64::from(dev_h);
                    let cx = (view_device_bounds.x * sx).round().max(0.0) as u32;
                    let cy = (view_device_bounds.y * sy).round().max(0.0) as u32;
                    let cw = (view_device_bounds.width * sx).round().max(1.0) as u32;
                    let ch = (view_device_bounds.height * sy).round().max(1.0) as u32;
                    let cw = cw.min(img.width().saturating_sub(cx).max(1));
                    let ch = ch.min(img.height().saturating_sub(cy).max(1));
                    img = img.crop_imm(cx, cy, cw, ch);
                }
                if fast_jpeg && (img.width() > 1280 || img.height() > 1280) {
                    img = img.resize(1280, 1280, image::imageops::FilterType::Triangle);
                }
                let rgba = img.to_rgba8();
                let w = rgba.width();
                let h = rgba.height();
                let rgba_raw = rgba.into_raw();

                let (final_bytes, mime) = if fast_jpeg {
                    let mut out = std::io::Cursor::new(Vec::new());
                    let dyn_img = image::DynamicImage::ImageRgba8(
                        image::RgbaImage::from_raw(w, h, rgba_raw.clone())?,
                    );
                    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82);
                    enc.encode_image(&dyn_img).ok()?;
                    (out.into_inner(), "image/jpeg".to_string())
                } else if needs_reencode {
                    let mut out = std::io::Cursor::new(Vec::new());
                    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
                    (out.into_inner(), "image/png".to_string())
                } else {
                    (raw_png, "image/png".to_string())
                };
                Some((final_bytes, mime, rgba_raw, w, h))
            })
            .await
            .ok()
            .flatten();

            if let Some((final_bytes, mime, rgba_raw, w, h)) = processed {
                png_bytes = Some(final_bytes);
                image_mime = Some(mime);
                rgba_bytes = Some(rgba_raw);
                out_w = w;
                out_h = h;
            } else {
                return Err((
                    ActionErrorCode::InternalError,
                    "failed to decode mobile screenshot bytes".into(),
                    None,
                ));
            }
        }

        if include_image && png_bytes.is_none() && tree.as_ref().is_none_or(|t| t.roots.is_empty())
        {
            return Err((
                ActionErrorCode::InternalError,
                "mobile screenshot failed (FLAG_SECURE suspected and no linked emulator window available for fallback)"
                    .into(),
                Some("link_window".into()),
            ));
        }

        Ok(MobileObserveOutput {
            channel,
            tree,
            png_bytes,
            image_mime,
            rgba_bytes,
            width: out_w,
            height: out_h,
            full_bounds,
            timings,
        })
    }

    async fn wait_settled_mobile(
        &self,
        target: &TargetId,
        device_id: &str,
        platform: MobilePlatform,
        quiet_ms: u64,
        max_ms: u64,
        started: Instant,
    ) -> (ActionReceipt, Option<bool>) {
        let no_change_cap_ms = (quiet_ms * 3).min(max_ms);
        // Strict lock order: MobileDevice -> DesktopWindow
        let mobile_lock = self.lock_for_target(target).await;
        let _mobile_guard = mobile_lock.lock().await;

        let channel = mobile_channel_for_platform(platform);
        let key = target.key();

        if !self.desktop.is_screen_locked()
            && let Some(linked) = self.resolve_mobile_linked_window(device_id).await
            && let TargetId::DesktopWindow {
                app_id,
                pid,
                window_id,
            } = &linked.window_target
        {
            let win_lock = self.lock_for_target(&linked.window_target).await;
            let _win_guard = win_lock.lock().await;
            if self
                .verify_live_linked_desktop_window(app_id, *pid, *window_id)
                .await
                .is_ok()
                && let Some(mut last_sig) =
                    self.desktop.sample_window_luma_signature(*window_id).await
            {
                let mut changed = false;
                let mut dirty_roi = None;
                let mut last_change_at = Instant::now();
                {
                    let mut sigs = self.grid_sigs.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(prev) = sigs.get(&key)
                        && let Some(roi) = diff_dirty_roi(prev, &last_sig, 6)
                    {
                        changed = true;
                        dirty_roi = Some(roi);
                        last_change_at = Instant::now();
                    }
                    sigs.insert(key.clone(), last_sig.clone());
                }

                let mut settled = false;
                loop {
                    let elapsed_total = started.elapsed().as_millis() as u64;
                    if changed && (last_change_at.elapsed().as_millis() as u64) >= quiet_ms {
                        settled = true;
                        break;
                    }
                    if !changed && elapsed_total >= no_change_cap_ms {
                        settled = true;
                        break;
                    }
                    if elapsed_total >= max_ms {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(16)).await;
                    if let Some(curr) =
                        self.desktop.sample_window_luma_signature(*window_id).await
                    {
                        if let Some(roi) = diff_dirty_roi(&last_sig, &curr, 6) {
                            changed = true;
                            dirty_roi = Some(roi);
                            last_change_at = Instant::now();
                        }
                        last_sig = curr;
                    }
                }

                self.grid_sigs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key, last_sig);

                let elapsed = started.elapsed().as_millis() as u64;
                let mut r = ActionReceipt::success(channel, elapsed, settled);
                r.delivery_note = Some(if changed {
                    format!("settled via linked emulator luma in {elapsed}ms")
                } else {
                    format!("quiet steady via linked emulator luma in {elapsed}ms")
                });
                r.data = Some(json!({
                    "settled": settled,
                    "changed": changed,
                    "elapsed_ms": elapsed,
                    "dirty_roi_norm": dirty_roi,
                }));
                return (r, Some(changed));
            }
        }

        let bounded_sleep = quiet_ms.clamp(16, 500);
        tokio::time::sleep(Duration::from_millis(bounded_sleep)).await;
        let elapsed = started.elapsed().as_millis() as u64;
        let mut r = ActionReceipt::success(channel, elapsed, true);
        r.delivery_note = Some(format!("bounded mobile quiet wait ({bounded_sleep}ms)"));
        r.data = Some(json!({
            "settled": true,
            "changed": false,
            "elapsed_ms": elapsed,
            "dirty_roi_norm": Value::Null,
        }));
        (r, Some(false))
    }

    async fn verify_live_linked_desktop_window(
        &self,
        app_id: &str,
        pid: u32,
        window_id: u64,
    ) -> Result<Rect, (ActionErrorCode, String)> {
        if !self.desktop.matches_window_owner(app_id, pid, window_id) {
            return Err((
                ActionErrorCode::TargetNotFound,
                "linked emulator window owner mismatch or window closed".into(),
            ));
        }

        let live_win = self.desktop.list_windows(None).await.ok().and_then(|wins| {
            wins.into_iter().find(|w| {
                matches!(
                    w.target,
                    TargetId::DesktopWindow {
                        window_id: wid,
                        ..
                    } if wid == window_id
                )
            })
        });

        if live_win.as_ref().is_some_and(|w| w.is_minimized) {
            return Err((
                ActionErrorCode::WindowMinimized,
                "linked emulator window is minimized".into(),
            ));
        }

        let Some(bounds) = self
            .desktop
            .window_bounds(window_id)
            .or_else(|| live_win.as_ref().map(|w| w.bounds))
        else {
            return Err((
                ActionErrorCode::TargetNotFound,
                "linked emulator window bounds unavailable".into(),
            ));
        };

        if !bounds.x.is_finite()
            || !bounds.y.is_finite()
            || !bounds.width.is_finite()
            || !bounds.height.is_finite()
            || bounds.width < 200.0
            || bounds.height < 200.0
            || bounds.x <= -30000.0
            || bounds.y <= -30000.0
        {
            return Err((
                ActionErrorCode::TargetNotFound,
                format!(
                    "linked emulator window is zero-sized, too small, or off-screen ({:.0}x{:.0} at {:.0},{:.0})",
                    bounds.width, bounds.height, bounds.x, bounds.y
                ),
            ));
        }

        Ok(bounds)
    }

    #[allow(clippy::result_large_err)]
    async fn dispatch_mobile_to_linked_desktop(
        &self,
        device_id: &str,
        platform: MobilePlatform,
        action_started: Instant,
        builder: impl FnOnce(
            TargetId,
            (u32, u32),
            Rect,
            Rect,
        ) -> (ActionRequest, Option<Rect>),
    ) -> Result<ActionReceipt, DaemonResponse> {
        let elapsed = || action_started.elapsed().as_millis() as u64;
        let Some(linked) = self.resolve_mobile_linked_window(device_id).await else {
            return Ok(ActionReceipt::failure(
                ChannelKind::BgMsg,
                elapsed(),
                ActionErrorCode::BackgroundDeliveryUnsupported,
                format!(
                    "device '{device_id}' has no linked emulator window; call mobile(link_window) or ensure emulator window is open"
                ),
            ));
        };

        let TargetId::DesktopWindow {
            app_id,
            pid,
            window_id,
        } = &linked.window_target
        else {
            return Ok(ActionReceipt::failure(
                ChannelKind::BgMsg,
                elapsed(),
                ActionErrorCode::BackgroundDeliveryUnsupported,
                "linked_window must be a DesktopWindow target",
            ));
        };

        // Strict lock ordering: caller holds MobileDevice lock; acquire DesktopWindow lock second.
        let win_lock = self.lock_for_target(&linked.window_target).await;
        let _win_guard = win_lock.lock().await;

        let live_wb = match self
            .verify_live_linked_desktop_window(app_id, *pid, *window_id)
            .await
        {
            Ok(b) => b,
            Err((code, message)) => {
                return Err(DaemonResponse::Error {
                    code,
                    message,
                    missing_permission: None,
                    suggested_action: Some("list_targets".into()),
                });
            }
        };

        let live_vp = rebase_viewport(&linked, live_wb);
        let dev_size = self.resolve_mobile_screen_size(device_id, platform).await;
        let (rewritten_req, rewritten_resolved_rect) =
            builder(linked.window_target.clone(), dev_size, live_wb, live_vp);

        match self.policy.lock().await.evaluate(&rewritten_req) {
            PolicyDecision::Allow => {}
            PolicyDecision::PromptUser { reason } | PolicyDecision::Deny { reason } => {
                return Err(DaemonResponse::Error {
                    code: ActionErrorCode::PolicyDenied,
                    message: reason,
                    missing_permission: None,
                    suggested_action: None,
                });
            }
        }

        let mut receipt = self
            .desktop
            .execute_action(&rewritten_req, None, rewritten_resolved_rect)
            .await;
        receipt.cursor_moved = false;
        receipt.foreground_changed = false;
        receipt.elapsed_ms = elapsed();
        Ok(receipt)
    }

    #[allow(clippy::too_many_arguments, clippy::result_large_err)]
    async fn execute_mobile_type_pipeline(
        &self,
        device_id: &str,
        platform: MobilePlatform,
        text: &str,
        submit: bool,
        focus_pt: Option<Point>,
        clear: bool,
        action_started: Instant,
    ) -> Result<ActionReceipt, DaemonResponse> {
        let ch = mobile_channel_for_platform(platform);
        let elapsed = || action_started.elapsed().as_millis() as u64;

        if let Some(pt) = focus_pt {
            let _ = self.mobile.driver().tap(device_id, pt.x, pt.y, 1, 35).await;
        }
        if clear {
            let _ = self
                .mobile
                .driver()
                .press_button(device_id, "KEYCODE_MOVE_END")
                .await;
            let _ = self
                .mobile
                .driver()
                .press_button(device_id, "KEYCODE_DEL")
                .await;
        }

        match self.mobile.driver().type_text(device_id, text, submit).await {
            Ok(()) => {
                let mut r = ActionReceipt::success(ch, elapsed(), true);
                r.delivery_note = Some("typed on mobile device".into());
                Ok(r)
            }
            Err(MobileError::NonAsciiInput(msg)) => {
                if self.resolve_mobile_linked_window(device_id).await.is_some() {
                    let paste_text = text.to_string();
                    let mut receipt = self
                        .dispatch_mobile_to_linked_desktop(
                            device_id,
                            platform,
                            action_started,
                            move |win_target, _, _, _| {
                                let req = ActionRequest::Paste {
                                    target: win_target,
                                    locator: None,
                                    text: paste_text,
                                    format: PasteFormat::Text,
                                };
                                (req, None)
                            },
                        )
                        .await?;
                    if receipt.ok && submit {
                        let _ = self.mobile.driver().press_button(device_id, "enter").await;
                    }
                    receipt.delivery_note.get_or_insert_with(|| {
                        "non-ASCII mobile text delivered via clipboard-guarded Paste on linked window"
                            .into()
                    });
                    Ok(receipt)
                } else {
                    Ok(ActionReceipt::failure(
                        ch,
                        elapsed(),
                        ActionErrorCode::BackgroundDeliveryUnsupported,
                        format!(
                            "non-ASCII/CJK input requires ADBKeyboard (com.android.adbkeyboard) or a linked emulator window: {msg}"
                        ),
                    ))
                }
            }
            Err(e) => Ok(ActionReceipt::failure(
                ch,
                elapsed(),
                map_mobile_error(&e),
                e.to_string(),
            )),
        }
    }

    #[allow(clippy::result_large_err)]
    async fn execute_mobile_target_action(
        &self,
        device_id: &str,
        platform: MobilePlatform,
        req: &ActionRequest,
        resolved_rect: Option<Rect>,
        action_started: Instant,
    ) -> Result<ActionReceipt, DaemonResponse> {
        let ch = mobile_channel_for_platform(platform);
        let elapsed = || action_started.elapsed().as_millis() as u64;

        match req {
            ActionRequest::Click {
                button,
                count,
                hold_ms,
                channel_pref,
                ..
            } => {
                let Some(rect) = resolved_rect else {
                    return Ok(ActionReceipt::failure(
                        ch,
                        elapsed(),
                        ActionErrorCode::TargetNotFound,
                        "mobile click requires grounded ref or coordinates",
                    ));
                };
                let dev_pt = rect.center();
                let btn = *button;
                let cnt = *count;
                let hms = *hold_ms;

                if *channel_pref == ActionChannelPreference::BgMsg {
                    return self
                        .dispatch_mobile_to_linked_desktop(
                            device_id,
                            platform,
                            action_started,
                            move |win_target, dev_size, live_wb, live_vp| {
                                let screen_pt =
                                    device_to_desktop_screen(dev_pt, dev_size, live_wb, live_vp);
                                let rewritten = ActionRequest::Click {
                                    target: win_target,
                                    locator: TargetLocator::Coords {
                                        x: screen_pt.x,
                                        y: screen_pt.y,
                                        screenshot_id: ScreenshotId("r2_mapped".into()),
                                    },
                                    button: btn,
                                    count: cnt,
                                    hold_ms: hms,
                                    channel_pref: ActionChannelPreference::BgMsg,
                                };
                                (
                                    rewritten,
                                    Some(Rect {
                                        x: screen_pt.x,
                                        y: screen_pt.y,
                                        width: 0.0,
                                        height: 0.0,
                                    }),
                                )
                            },
                        )
                        .await;
                }

                if *channel_pref == ActionChannelPreference::Skylight {
                    return Ok(ActionReceipt::failure(
                        ch,
                        elapsed(),
                        ActionErrorCode::BackgroundDeliveryUnsupported,
                        "channel_pref=skylight is unsupported for MobileDevice targets",
                    ));
                }

                match self
                    .mobile
                    .driver()
                    .tap(device_id, dev_pt.x, dev_pt.y, cnt, hms)
                    .await
                {
                    Ok(()) => {
                        let mut r = ActionReceipt::success(ch, elapsed(), true);
                        r.delivery_note = Some(format!(
                            "tapped ({:.0}, {:.0}) via {}",
                            dev_pt.x,
                            dev_pt.y,
                            ch.badge()
                        ));
                        Ok(r)
                    }
                    Err(e) => {
                        if *channel_pref == ActionChannelPreference::Auto
                            && self.resolve_mobile_linked_window(device_id).await.is_some()
                        {
                            let mut fb = self
                                .dispatch_mobile_to_linked_desktop(
                                    device_id,
                                    platform,
                                    action_started,
                                    move |win_target, dev_size, live_wb, live_vp| {
                                        let screen_pt = device_to_desktop_screen(
                                            dev_pt, dev_size, live_wb, live_vp,
                                        );
                                        let rewritten = ActionRequest::Click {
                                            target: win_target,
                                            locator: TargetLocator::Coords {
                                                x: screen_pt.x,
                                                y: screen_pt.y,
                                                screenshot_id: ScreenshotId("r2_mapped".into()),
                                            },
                                            button: btn,
                                            count: cnt,
                                            hold_ms: hms,
                                            channel_pref: ActionChannelPreference::BgMsg,
                                        };
                                        (
                                            rewritten,
                                            Some(Rect {
                                                x: screen_pt.x,
                                                y: screen_pt.y,
                                                width: 0.0,
                                                height: 0.0,
                                            }),
                                        )
                                    },
                                )
                                .await?;
                            fb.delivery_note = Some(format!(
                                "mobile primary failed ({e}); delivered via R2 BgMsg fallback"
                            ));
                            return Ok(fb);
                        }
                        Ok(ActionReceipt::failure(
                            ch,
                            elapsed(),
                            map_mobile_error(&e),
                            e.to_string(),
                        ))
                    }
                }
            }
            ActionRequest::Drag {
                from,
                to,
                steps,
                channel_pref,
                ..
            } => {
                let f_pt = *from;
                let t_pt = *to;
                let drag_steps = *steps;

                if *channel_pref == ActionChannelPreference::BgMsg {
                    return self
                        .dispatch_mobile_to_linked_desktop(
                            device_id,
                            platform,
                            action_started,
                            move |win_target, dev_size, live_wb, live_vp| {
                                let sf =
                                    device_to_desktop_screen(f_pt, dev_size, live_wb, live_vp);
                                let st =
                                    device_to_desktop_screen(t_pt, dev_size, live_wb, live_vp);
                                let rewritten = ActionRequest::Drag {
                                    target: win_target,
                                    from: sf,
                                    to: st,
                                    screenshot_id: ScreenshotId("r2_mapped".into()),
                                    steps: drag_steps,
                                    channel_pref: ActionChannelPreference::BgMsg,
                                };
                                (rewritten, None)
                            },
                        )
                        .await;
                }

                if *channel_pref == ActionChannelPreference::Skylight {
                    return Ok(ActionReceipt::failure(
                        ch,
                        elapsed(),
                        ActionErrorCode::BackgroundDeliveryUnsupported,
                        "channel_pref=skylight is unsupported for MobileDevice targets",
                    ));
                }

                let dur_ms = (u64::from(drag_steps) * 28).clamp(150, 2000);
                match self
                    .mobile
                    .driver()
                    .swipe(device_id, f_pt.x, f_pt.y, t_pt.x, t_pt.y, dur_ms)
                    .await
                {
                    Ok(()) => Ok(ActionReceipt::success(ch, elapsed(), true)),
                    Err(e) => {
                        if *channel_pref == ActionChannelPreference::Auto
                            && self.resolve_mobile_linked_window(device_id).await.is_some()
                        {
                            return self
                                .dispatch_mobile_to_linked_desktop(
                                    device_id,
                                    platform,
                                    action_started,
                                    move |win_target, dev_size, live_wb, live_vp| {
                                        let sf = device_to_desktop_screen(
                                            f_pt, dev_size, live_wb, live_vp,
                                        );
                                        let st = device_to_desktop_screen(
                                            t_pt, dev_size, live_wb, live_vp,
                                        );
                                        let rewritten = ActionRequest::Drag {
                                            target: win_target,
                                            from: sf,
                                            to: st,
                                            screenshot_id: ScreenshotId("r2_mapped".into()),
                                            steps: drag_steps,
                                            channel_pref: ActionChannelPreference::BgMsg,
                                        };
                                        (rewritten, None)
                                    },
                                )
                                .await;
                        }
                        Ok(ActionReceipt::failure(
                            ch,
                            elapsed(),
                            map_mobile_error(&e),
                            e.to_string(),
                        ))
                    }
                }
            }
            ActionRequest::Scroll {
                page,
                dx,
                dy,
                channel_pref,
                ..
            } => {
                let (dev_w, dev_h) = self.resolve_mobile_screen_size(device_id, platform).await;
                let anchor = resolved_rect.map(|r| r.center()).unwrap_or(Point {
                    x: f64::from(dev_w) * 0.5,
                    y: f64::from(dev_h) * 0.5,
                });
                let p_val = *page;
                let dx_val = *dx;
                let dy_val = *dy;

                if *channel_pref == ActionChannelPreference::BgMsg {
                    return self
                        .dispatch_mobile_to_linked_desktop(
                            device_id,
                            platform,
                            action_started,
                            move |win_target, dev_size, live_wb, live_vp| {
                                let screen_pt =
                                    device_to_desktop_screen(anchor, dev_size, live_wb, live_vp);
                                let rewritten = ActionRequest::Scroll {
                                    target: win_target,
                                    locator: Some(TargetLocator::Coords {
                                        x: screen_pt.x,
                                        y: screen_pt.y,
                                        screenshot_id: ScreenshotId("r2_mapped".into()),
                                    }),
                                    page: p_val,
                                    dx: dx_val,
                                    dy: dy_val,
                                    channel_pref: ActionChannelPreference::BgMsg,
                                };
                                (
                                    rewritten,
                                    Some(Rect {
                                        x: screen_pt.x,
                                        y: screen_pt.y,
                                        width: 0.0,
                                        height: 0.0,
                                    }),
                                )
                            },
                        )
                        .await;
                }

                // Viewport deltaY > 0 (down) -> swipe finger UP (y2 < y1)
                if *channel_pref == ActionChannelPreference::Skylight {
                    return Ok(ActionReceipt::failure(
                        ch,
                        elapsed(),
                        ActionErrorCode::BackgroundDeliveryUnsupported,
                        "channel_pref=skylight is unsupported for MobileDevice targets",
                    ));
                }

                let delta_y = dy_val.unwrap_or_else(|| -p_val.unwrap_or(-1.0) * 480.0);
                let delta_x = dx_val.unwrap_or(0.0);
                let x2 = (anchor.x - delta_x).clamp(4.0, f64::from(dev_w).max(8.0) - 4.0);
                let y2 = (anchor.y - delta_y).clamp(4.0, f64::from(dev_h).max(8.0) - 4.0);
                match self
                    .mobile
                    .driver()
                    .swipe(device_id, anchor.x, anchor.y, x2, y2, 320)
                    .await
                {
                    Ok(()) => Ok(ActionReceipt::success(ch, elapsed(), true)),
                    Err(e) => {
                        if *channel_pref == ActionChannelPreference::Auto
                            && self.resolve_mobile_linked_window(device_id).await.is_some()
                        {
                            return self
                                .dispatch_mobile_to_linked_desktop(
                                    device_id,
                                    platform,
                                    action_started,
                                    move |win_target, dev_size, live_wb, live_vp| {
                                        let screen_pt = device_to_desktop_screen(
                                            anchor, dev_size, live_wb, live_vp,
                                        );
                                        let rewritten = ActionRequest::Scroll {
                                            target: win_target,
                                            locator: Some(TargetLocator::Coords {
                                                x: screen_pt.x,
                                                y: screen_pt.y,
                                                screenshot_id: ScreenshotId("r2_mapped".into()),
                                            }),
                                            page: p_val,
                                            dx: dx_val,
                                            dy: dy_val,
                                            channel_pref: ActionChannelPreference::BgMsg,
                                        };
                                        (
                                            rewritten,
                                            Some(Rect {
                                                x: screen_pt.x,
                                                y: screen_pt.y,
                                                width: 0.0,
                                                height: 0.0,
                                            }),
                                        )
                                    },
                                )
                                .await;
                        }
                        Ok(ActionReceipt::failure(
                            ch,
                            elapsed(),
                            map_mobile_error(&e),
                            e.to_string(),
                        ))
                    }
                }
            }
            ActionRequest::TypeText {
                text,
                clear,
                submit,
                ..
            } => {
                self.execute_mobile_type_pipeline(
                    device_id,
                    platform,
                    text,
                    *submit,
                    resolved_rect.map(|r| r.center()),
                    *clear,
                    action_started,
                )
                .await
            }
            ActionRequest::SetValue {
                value, autosubmit, ..
            } => {
                let Some(rect) = resolved_rect else {
                    return Ok(ActionReceipt::failure(
                        ch,
                        elapsed(),
                        ActionErrorCode::TargetNotFound,
                        "mobile set_value requires a grounded ref or bounds",
                    ));
                };
                self.execute_mobile_type_pipeline(
                    device_id,
                    platform,
                    value,
                    *autosubmit,
                    Some(rect.center()),
                    true,
                    action_started,
                )
                .await
            }
            ActionRequest::Paste { text, .. } => {
                if let Some(pt) = resolved_rect.map(|r| r.center()) {
                    let _ = self.mobile.driver().tap(device_id, pt.x, pt.y, 1, 35).await;
                }
                match self.mobile.driver().type_text(device_id, text, false).await {
                    Ok(()) => Ok(ActionReceipt::success(ch, elapsed(), true)),
                    Err(MobileError::NonAsciiInput(msg)) => {
                        if self.mobile.driver().set_clipboard(device_id, text).await.is_ok()
                            && self
                                .mobile
                                .driver()
                                .press_button(device_id, "KEYCODE_PASTE")
                                .await
                                .is_ok()
                        {
                            return Ok(ActionReceipt::success(ch, elapsed(), true));
                        }
                        if self.resolve_mobile_linked_window(device_id).await.is_some() {
                            let paste_text = text.clone();
                            return self
                                .dispatch_mobile_to_linked_desktop(
                                    device_id,
                                    platform,
                                    action_started,
                                    move |win_target, _, _, _| {
                                        let req = ActionRequest::Paste {
                                            target: win_target,
                                            locator: None,
                                            text: paste_text,
                                            format: PasteFormat::Text,
                                        };
                                        (req, None)
                                    },
                                )
                                .await;
                        }
                        Ok(ActionReceipt::failure(
                            ch,
                            elapsed(),
                            ActionErrorCode::BackgroundDeliveryUnsupported,
                            format!(
                                "non-ASCII paste requires ADBKeyboard, device clipboard paste, or linked emulator window: {msg}"
                            ),
                        ))
                    }
                    Err(e) => Ok(ActionReceipt::failure(
                        ch,
                        elapsed(),
                        map_mobile_error(&e),
                        e.to_string(),
                    )),
                }
            }
            ActionRequest::Select { .. } => {
                let Some(rect) = resolved_rect else {
                    return Ok(ActionReceipt::failure(
                        ch,
                        elapsed(),
                        ActionErrorCode::BackgroundDeliveryUnsupported,
                        "select on MobileDevice requires a grounded ref or coordinates",
                    ));
                };
                let pt = rect.center();
                match self.mobile.driver().tap(device_id, pt.x, pt.y, 1, 35).await {
                    Ok(()) => Ok(ActionReceipt::success(ch, elapsed(), true)),
                    Err(e) => Ok(ActionReceipt::failure(
                        ch,
                        elapsed(),
                        map_mobile_error(&e),
                        e.to_string(),
                    )),
                }
            }
            ActionRequest::PressKey { keys, .. } => {
                for token in keys.split_whitespace() {
                    if let Err(e) = self.mobile.driver().press_button(device_id, token).await {
                        return Ok(ActionReceipt::failure(
                            ch,
                            elapsed(),
                            map_mobile_error(&e),
                            e.to_string(),
                        ));
                    }
                }
                Ok(ActionReceipt::success(ch, elapsed(), true))
            }
            _ => Ok(ActionReceipt::failure(
                ch,
                elapsed(),
                ActionErrorCode::BackgroundDeliveryUnsupported,
                "action unsupported for MobileDevice target",
            )),
        }
    }

    async fn handle_mobile_action(&self, action: &MobileAction) -> DaemonResponse {
        let t0 = Instant::now();
        let elapsed = || t0.elapsed().as_millis() as u64;

        let ok_json = |ch: ChannelKind, data: Value| -> DaemonResponse {
            let mut r = ActionReceipt::success(ch, elapsed(), true);
            r.data = Some(data);
            DaemonResponse::Action(r)
        };
        let err_resp = |code: ActionErrorCode, msg: String| -> DaemonResponse {
            DaemonResponse::Error {
                code,
                message: msg,
                missing_permission: None,
                suggested_action: None,
            }
        };

        let resp = match action {
            MobileAction::ListDevices => {
                let windows = self.desktop.list_windows(None).await.unwrap_or_default();
                let env = self.mobile.discover_environment(&windows).await;
                for d in &env.devices {
                    self.cache_mobile_device_meta(d);
                }
                ok_json(
                    ChannelKind::Adb,
                    serde_json::to_value(env).unwrap_or(Value::Null),
                )
            }
            MobileAction::Connect { address } => match self.mobile.driver().connect(address).await {
                Ok(msg) => ok_json(ChannelKind::Adb, json!({ "message": msg })),
                Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
            },
            MobileAction::Disconnect { address } => {
                match self.mobile.driver().disconnect(address).await {
                    Ok(msg) => ok_json(ChannelKind::Adb, json!({ "message": msg })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::LaunchEmulator {
                name,
                platform,
                headless,
            } => {
                let ch = platform.map_or(ChannelKind::Adb, mobile_channel_for_platform);
                match self
                    .mobile
                    .driver()
                    .launch_emulator(name, *platform, headless.unwrap_or(false))
                    .await
                {
                    Ok(msg) => ok_json(ch, json!({ "message": msg })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::LinkWindow {
                device_id,
                window_target,
                viewport,
            } => {
                let platform = self.resolve_mobile_platform(device_id).await;
                let mobile_target = TargetId::MobileDevice {
                    device_id: device_id.clone(),
                    platform,
                };
                let mobile_lock = self.lock_for_target(&mobile_target).await;
                let _mobile_guard = mobile_lock.lock().await;

                match window_target {
                    None => match self.mobile.set_linked_window(device_id, None).await {
                        Ok(()) => ok_json(
                            mobile_channel_for_platform(platform),
                            json!({ "device_id": device_id, "linked": false }),
                        ),
                        Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                    },
                    Some(wt) => {
                        let TargetId::DesktopWindow {
                            app_id,
                            pid,
                            window_id,
                        } = wt
                        else {
                            return err_resp(
                                ActionErrorCode::BackgroundDeliveryUnsupported,
                                "link_window requires a DesktopWindow target".into(),
                            );
                        };
                        let win_lock = self.lock_for_target(wt).await;
                        let _win_guard = win_lock.lock().await;
                        let win_bounds = match self
                            .verify_live_linked_desktop_window(app_id, *pid, *window_id)
                            .await
                        {
                            Ok(b) => b,
                            Err((code, msg)) => return err_resp(code, msg),
                        };
                        let windows = self.desktop.list_windows(None).await.unwrap_or_default();
                        let kind = windows
                            .iter()
                            .find(|w| w.target == *wt)
                            .and_then(classify_window_emulator_kind)
                            .unwrap_or(EmulatorKind::Unknown);
                        let dev_size = self.resolve_mobile_screen_size_opt(device_id).await;
                        let vp = viewport.unwrap_or_else(|| {
                            estimate_emulator_viewport(kind, win_bounds, dev_size)
                        });
                        let linked = LinkedEmulatorWindow {
                            window_target: wt.clone(),
                            emulator_kind: kind,
                            window_bounds: win_bounds,
                            viewport_rect: vp,
                            calibrated: viewport.is_some(),
                        };
                        match self
                            .mobile
                            .set_linked_window(device_id, Some(linked.clone()))
                            .await
                        {
                            Ok(()) => ok_json(
                                mobile_channel_for_platform(platform),
                                serde_json::to_value(linked).unwrap_or(Value::Null),
                            ),
                            Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                        }
                    }
                }
            }
            MobileAction::ListApps { device_id } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self.mobile.driver().list_apps(device_id).await {
                    Ok(apps) => ok_json(ch, json!({ "apps": apps })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::ForegroundApp { device_id } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self.mobile.driver().foreground_app(device_id).await {
                    Ok(pkg) => ok_json(ch, json!({ "package_name": pkg })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::LaunchApp {
                device_id,
                package_name,
                locale,
                arguments,
                environment,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .driver()
                    .launch_app(
                        device_id,
                        package_name,
                        locale.as_deref(),
                        arguments.as_deref(),
                        environment.as_ref(),
                    )
                    .await
                {
                    Ok(()) => ok_json(ch, json!({ "package_name": package_name })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::TerminateApp {
                device_id,
                package_name,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .driver()
                    .terminate_app(device_id, package_name)
                    .await
                {
                    Ok(()) => ok_json(ch, json!({ "package_name": package_name })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::ClearAppData {
                device_id,
                package_name,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .driver()
                    .clear_app_data(device_id, package_name)
                    .await
                {
                    Ok(()) => ok_json(ch, json!({ "package_name": package_name })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::InstallApp { device_id, path } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .driver()
                    .install_app(device_id, std::path::Path::new(path))
                    .await
                {
                    Ok(()) => ok_json(ch, json!({ "installed": path })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::UninstallApp {
                device_id,
                package_name,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .driver()
                    .uninstall_app(device_id, package_name)
                    .await
                {
                    Ok(()) => ok_json(ch, json!({ "package_name": package_name })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::OpenUrl { device_id, url } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self.mobile.driver().open_url(device_id, url).await {
                    Ok(()) => ok_json(ch, json!({ "url": url })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::PressButton { device_id, button } => {
                let platform = self.resolve_mobile_platform(device_id).await;
                let mobile_target = TargetId::MobileDevice {
                    device_id: device_id.clone(),
                    platform,
                };
                let mobile_lock = self.lock_for_target(&mobile_target).await;
                let _mobile_guard = mobile_lock.lock().await;
                let ch = mobile_channel_for_platform(platform);
                match self.mobile.driver().press_button(device_id, button).await {
                    Ok(()) => ok_json(ch, json!({ "button": button })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::Swipe {
                device_id,
                direction,
                x,
                y,
                screenshot_id,
                distance,
                channel_pref,
            } => {
                let platform = self.resolve_mobile_platform(device_id).await;
                let mobile_target = TargetId::MobileDevice {
                    device_id: device_id.clone(),
                    platform,
                };
                let mobile_lock = self.lock_for_target(&mobile_target).await;
                let _mobile_guard = mobile_lock.lock().await;
                let ch = mobile_channel_for_platform(platform);

                let (dev_w, dev_h) = self.resolve_mobile_screen_size(device_id, platform).await;
                let start_pt = if x.is_some() || y.is_some() {
                    let Some(shot_id) = screenshot_id else {
                        return err_resp(
                            ActionErrorCode::StaleScreenshot,
                            "swipe with x/y requires screenshot_id from observe()".into(),
                        );
                    };
                    let sx = x.unwrap_or(0.0);
                    let sy = y.unwrap_or(0.0);
                    let snapshots = self.snapshots.lock().await;
                    let rec = match snapshots.verify_screenshot(shot_id, &mobile_target) {
                        Ok(r) => r,
                        Err(e) => return err_resp(ActionErrorCode::StaleScreenshot, e.to_string()),
                    };
                    match rec.ground_pixel(sx, sy) {
                        Ok((pt, _)) => pt,
                        Err(e) => return err_resp(ActionErrorCode::TargetNotFound, e.to_string()),
                    }
                } else {
                    Point {
                        x: f64::from(dev_w) * 0.5,
                        y: f64::from(dev_h) * 0.5,
                    }
                };

                let default_dist = f64::from(dev_w.min(dev_h)) * 0.45;
                let dist = distance
                    .filter(|d| d.is_finite() && *d > 0.0)
                    .unwrap_or(default_dist)
                    .clamp(20.0, f64::from(dev_w.max(dev_h)));

                let (dx, dy) = match direction.trim().to_ascii_lowercase().as_str() {
                    "up" => (0.0, -dist),
                    "down" => (0.0, dist),
                    "left" => (-dist, 0.0),
                    "right" => (dist, 0.0),
                    other => {
                        return err_resp(
                            ActionErrorCode::InternalError,
                            format!(
                                "invalid swipe direction '{other}': expected up, down, left, or right"
                            ),
                        );
                    }
                };
                let end_pt = Point {
                    x: (start_pt.x + dx).clamp(4.0, f64::from(dev_w).max(8.0) - 4.0),
                    y: (start_pt.y + dy).clamp(4.0, f64::from(dev_h).max(8.0) - 4.0),
                };

                if *channel_pref == ActionChannelPreference::Skylight {
                    return err_resp(
                        ActionErrorCode::BackgroundDeliveryUnsupported,
                        "channel_pref=skylight is unsupported for MobileDevice targets".into(),
                    );
                }
                if *channel_pref == ActionChannelPreference::BgMsg {
                    match self
                        .dispatch_mobile_to_linked_desktop(
                            device_id,
                            platform,
                            t0,
                            move |win_target, dev_size, live_wb, live_vp| {
                                let sf = device_to_desktop_screen(
                                    start_pt, dev_size, live_wb, live_vp,
                                );
                                let st =
                                    device_to_desktop_screen(end_pt, dev_size, live_wb, live_vp);
                                let rewritten = ActionRequest::Drag {
                                    target: win_target,
                                    from: sf,
                                    to: st,
                                    screenshot_id: ScreenshotId("r2_mapped".into()),
                                    steps: 12,
                                    channel_pref: ActionChannelPreference::BgMsg,
                                };
                                (rewritten, None)
                            },
                        )
                        .await
                    {
                        Ok(r) => DaemonResponse::Action(r),
                        Err(e) => e,
                    }
                } else {
                    match self
                        .mobile
                        .driver()
                        .swipe(device_id, start_pt.x, start_pt.y, end_pt.x, end_pt.y, 320)
                        .await
                    {
                        Ok(()) => ok_json(ch, json!({ "from": start_pt, "to": end_pt })),
                        Err(e) => {
                            if *channel_pref == ActionChannelPreference::Auto
                                && self.resolve_mobile_linked_window(device_id).await.is_some()
                            {
                                match self
                                    .dispatch_mobile_to_linked_desktop(
                                        device_id,
                                        platform,
                                        t0,
                                        move |win_target, dev_size, live_wb, live_vp| {
                                            let sf = device_to_desktop_screen(
                                                start_pt, dev_size, live_wb, live_vp,
                                            );
                                            let st = device_to_desktop_screen(
                                                end_pt, dev_size, live_wb, live_vp,
                                            );
                                            let rewritten = ActionRequest::Drag {
                                                target: win_target,
                                                from: sf,
                                                to: st,
                                                screenshot_id: ScreenshotId("r2_mapped".into()),
                                                steps: 12,
                                                channel_pref: ActionChannelPreference::BgMsg,
                                            };
                                            (rewritten, None)
                                        },
                                    )
                                    .await
                                {
                                    Ok(r) => DaemonResponse::Action(r),
                                    Err(err_r) => err_r,
                                }
                            } else {
                                err_resp(map_mobile_error(&e), e.to_string())
                            }
                        }
                    }
                }
            }
            MobileAction::GetOrientation { device_id } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self.mobile.driver().get_orientation(device_id).await {
                    Ok(ori) => ok_json(ch, json!({ "orientation": ori })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::SetOrientation {
                device_id,
                orientation,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .driver()
                    .set_orientation(device_id, orientation)
                    .await
                {
                    Ok(()) => ok_json(ch, json!({ "orientation": orientation })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::Fold {
                device_id,
                posture,
                angle,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .driver()
                    .fold(device_id, posture.as_deref(), *angle)
                    .await
                {
                    Ok(()) => ok_json(ch, json!({ "posture": posture, "angle": angle })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::SetLocation {
                device_id,
                latitude,
                longitude,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .driver()
                    .set_location(device_id, *latitude, *longitude)
                    .await
                {
                    Ok(()) => ok_json(
                        ch,
                        json!({ "latitude": latitude, "longitude": longitude }),
                    ),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::Clipboard { device_id, text } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match text {
                    Some(t) => match self.mobile.driver().set_clipboard(device_id, t).await {
                        Ok(()) => ok_json(ch, json!({ "set": true })),
                        Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                    },
                    None => match self.mobile.driver().get_clipboard(device_id).await {
                        Ok(val) => ok_json(ch, json!({ "text": val })),
                        Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                    },
                }
            }
            MobileAction::GetLogs {
                device_id,
                limit,
                filter,
                save_to,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .get_logs(device_id, *limit, filter.as_deref(), save_to.as_deref())
                    .await
                {
                    Ok(lines) => ok_json(ch, json!({ "lines": lines, "count": lines.len() })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::SaveScreenshot {
                device_id,
                save_to,
                max_size,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .save_screenshot(device_id, save_to, *max_size)
                    .await
                {
                    Ok(path) => ok_json(ch, json!({ "path": path.display().to_string() })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::StartRecording {
                device_id,
                output,
                time_limit,
            } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self
                    .mobile
                    .start_recording(device_id, output.as_deref(), *time_limit)
                    .await
                {
                    Ok(rec) => ok_json(
                        ch,
                        json!({
                            "device_id": rec.device_id,
                            "remote_path": rec.remote_path,
                            "host_output_path": rec.host_output_path.display().to_string(),
                        }),
                    ),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::StopRecording { device_id } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self.mobile.stop_recording(device_id).await {
                    Ok(path) => ok_json(ch, json!({ "path": path.display().to_string() })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::ListCrashes { device_id } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self.mobile.driver().list_crashes(device_id).await {
                    Ok(crashes) => ok_json(ch, json!({ "crashes": crashes })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::GetCrash { device_id, id } => {
                let ch = mobile_channel_for_platform(self.resolve_mobile_platform(device_id).await);
                match self.mobile.driver().get_crash(device_id, id).await {
                    Ok(content) => ok_json(ch, json!({ "id": id, "content": content })),
                    Err(e) => err_resp(map_mobile_error(&e), e.to_string()),
                }
            }
            MobileAction::Batch {
                device_id,
                steps,
                stop_on_error,
                observe_after,
            } => {
                let platform = self.resolve_mobile_platform(device_id).await;
                let ch = mobile_channel_for_platform(platform);
                let target = TargetId::MobileDevice {
                    device_id: device_id.clone(),
                    platform,
                };
                let stop_early = stop_on_error.unwrap_or(true);
                let mut step_results = Vec::with_capacity(steps.len());
                let mut all_ok = true;
                let mut first_error_code = None;
                let mut first_error_msg = None;

                for (idx, step) in steps.iter().enumerate() {
                    if self.is_paused() {
                        return err_resp(
                            ActionErrorCode::PausedByUser,
                            "anyCu paused during mobile batch".into(),
                        );
                    }
                    if let MobileBatchStep::Delay { milliseconds } = step {
                        let ms = (*milliseconds).clamp(1, 10_000);
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        step_results.push(json!({ "step": idx, "op": "delay", "ok": true, "ms": ms }));
                        continue;
                    }

                    let step_req = match step {
                        MobileBatchStep::Click {
                            locator,
                            count,
                            hold_ms,
                            channel_pref,
                        } => ActionRequest::Click {
                            target: target.clone(),
                            locator: locator.clone(),
                            button: Default::default(),
                            count: *count,
                            hold_ms: *hold_ms,
                            channel_pref: *channel_pref,
                        },
                        MobileBatchStep::TypeText {
                            text,
                            locator,
                            clear,
                            submit,
                        } => ActionRequest::TypeText {
                            target: target.clone(),
                            locator: locator.clone(),
                            text: text.clone(),
                            clear: *clear,
                            submit: *submit,
                        },
                        MobileBatchStep::PressButton { button } => ActionRequest::Mobile {
                            mobile_action: MobileAction::PressButton {
                                device_id: device_id.clone(),
                                button: button.clone(),
                            },
                        },
                        MobileBatchStep::Swipe {
                            direction,
                            x,
                            y,
                            screenshot_id,
                            distance,
                            channel_pref,
                        } => ActionRequest::Mobile {
                            mobile_action: MobileAction::Swipe {
                                device_id: device_id.clone(),
                                direction: direction.clone(),
                                x: *x,
                                y: *y,
                                screenshot_id: screenshot_id.clone(),
                                distance: *distance,
                                channel_pref: *channel_pref,
                            },
                        },
                        MobileBatchStep::Drag {
                            from,
                            to,
                            screenshot_id,
                            steps,
                            channel_pref,
                        } => ActionRequest::Drag {
                            target: target.clone(),
                            from: *from,
                            to: *to,
                            screenshot_id: screenshot_id.clone(),
                            steps: *steps,
                            channel_pref: *channel_pref,
                        },
                        MobileBatchStep::LaunchApp { package_name } => ActionRequest::Mobile {
                            mobile_action: MobileAction::LaunchApp {
                                device_id: device_id.clone(),
                                package_name: package_name.clone(),
                                locale: None,
                                arguments: None,
                                environment: None,
                            },
                        },
                        MobileBatchStep::TerminateApp { package_name } => ActionRequest::Mobile {
                            mobile_action: MobileAction::TerminateApp {
                                device_id: device_id.clone(),
                                package_name: package_name.clone(),
                            },
                        },
                        MobileBatchStep::OpenUrl { url } => ActionRequest::Mobile {
                            mobile_action: MobileAction::OpenUrl {
                                device_id: device_id.clone(),
                                url: url.clone(),
                            },
                        },
                        MobileBatchStep::Delay { .. } => unreachable!(),
                    };

                    // Route through handle_action with no outer MobileDevice lock held so each step
                    // enforces paused, AppPolicyStore, MobileDevice -> DesktopWindow locking, and grounding.
                    let step_resp = Box::pin(self.handle_action(step_req, None)).await;
                    match step_resp {
                        DaemonResponse::Action(r) => {
                            let step_ok = r.ok;
                            step_results.push(json!({
                                "step": idx,
                                "ok": step_ok,
                                "channel": channel_name(r.channel),
                                "error_code": r.error_code,
                                "delivery_note": r.delivery_note,
                            }));
                            if !step_ok {
                                all_ok = false;
                                first_error_code.get_or_insert(
                                    r.error_code.unwrap_or(ActionErrorCode::InternalError),
                                );
                                first_error_msg = first_error_msg.or(r.delivery_note);
                                if stop_early {
                                    break;
                                }
                            }
                        }
                        DaemonResponse::Error { code, message, .. } => {
                            all_ok = false;
                            first_error_code.get_or_insert(code);
                            first_error_msg.get_or_insert_with(|| message.clone());
                            step_results.push(json!({
                                "step": idx,
                                "ok": false,
                                "error_code": format!("{code:?}"),
                                "message": message,
                            }));
                            if stop_early {
                                break;
                            }
                        }
                        other => {
                            step_results.push(json!({ "step": idx, "ok": true, "resp": other }));
                        }
                    }
                }

                let after_obs = if observe_after.unwrap_or(false) && !self.is_paused() {
                    match Box::pin(self.handle_observe(
                        target,
                        ObservationMode::Full,
                        ObservationView::Compact,
                        None,
                        None,
                        false,
                        0,
                        120,
                        true,
                        None,
                        false,
                        None,
                        None,
                        false,
                    ))
                    .await
                    {
                        DaemonResponse::Observed(o) => Some(json!({
                            "snapshot_id": o.snapshot_id,
                            "screenshot_id": o.screenshot_id,
                            "observation": o.observation,
                        })),
                        _ => None,
                    }
                } else {
                    None
                };

                if all_ok {
                    ok_json(
                        ch,
                        json!({
                            "steps_completed": step_results.len(),
                            "results": step_results,
                            "after_observe": after_obs,
                        }),
                    )
                } else {
                    let mut receipt = ActionReceipt::failure(
                        ch,
                        elapsed(),
                        first_error_code.unwrap_or(ActionErrorCode::InternalError),
                        first_error_msg.unwrap_or_else(|| "mobile batch step failed".into()),
                    );
                    receipt.data = Some(json!({
                        "steps_completed": step_results.len(),
                        "results": step_results,
                        "after_observe": after_obs,
                    }));
                    DaemonResponse::Action(receipt)
                }
            }
        };

        match &resp {
            DaemonResponse::Action(r) => {
                self.record_audit_with_stall(AuditEntry {
                    ts_unix_ms: now_unix_ms(),
                    op: "mobile".into(),
                    target: mobile_action_target_label(action),
                    channel: Some(channel_name(r.channel).into()),
                    ok: r.ok,
                    verified: Some(r.verified),
                    elapsed_ms: r.elapsed_ms,
                    error_code: r.error_code.map(|c| format!("{c:?}")),
                    delivery_note: r.delivery_note.as_deref().map(sanitize_note),
                    ..Default::default()
                });
            }
            DaemonResponse::Error { code, message, .. } => {
                self.record_error_audit(
                    "mobile",
                    mobile_action_target_label(action).as_deref(),
                    None,
                    elapsed(),
                    *code,
                    None,
                    message,
                );
            }
            _ => {}
        }

        resp
    }

    async fn handle_workspace_action(&self, action: &WorkspaceAction) -> DaemonResponse {
        match action {
            WorkspaceAction::List => {
                let list = self.workspaces.list_workspaces().await;
                let mut r = ActionReceipt::success(ChannelKind::Isolated, 0, true);
                r.data = serde_json::to_value(list).ok();
                DaemonResponse::Action(r)
            }
            WorkspaceAction::Create { name } => {
                match self.workspaces.create_workspace(name.as_deref()).await {
                    Ok(ws) => {
                        let mut r = ActionReceipt::success(ChannelKind::Isolated, 0, true);
                        r.data = serde_json::to_value(ws).ok();
                        DaemonResponse::Action(r)
                    }
                    Err(e) => DaemonResponse::Error {
                        code: ActionErrorCode::InternalError,
                        message: e.to_string(),
                        missing_permission: None,
                        suggested_action: None,
                    },
                }
            }
            WorkspaceAction::Launch {
                workspace_id,
                command,
                args,
            } => match self
                .workspaces
                .launch_in_workspace(workspace_id, command, args)
                .await
            {
                Ok(()) => DaemonResponse::Action(ActionReceipt::success(ChannelKind::Isolated, 0, true)),
                Err(e) => DaemonResponse::Error {
                    code: ActionErrorCode::BackgroundDeliveryUnsupported,
                    message: e.to_string(),
                    missing_permission: None,
                    suggested_action: None,
                },
            },
            WorkspaceAction::Stop { workspace_id } => {
                match self.workspaces.stop_workspace(workspace_id).await {
                    Ok(()) => {
                        DaemonResponse::Action(ActionReceipt::success(ChannelKind::Isolated, 0, true))
                    }
                    Err(e) => DaemonResponse::Error {
                        code: ActionErrorCode::TargetNotFound,
                        message: e.to_string(),
                        missing_permission: None,
                        suggested_action: None,
                    },
                }
            }
        }
    }

    async fn handle_run_script(
        self: &Arc<Self>,
        code: &str,
        scope: Option<&str>,
        timeout_ms: Option<u64>,
        session_id: Option<&str>,
    ) -> DaemonResponse {
        self.refresh_active_wake_lease("anyCu run_script");
        let parsed_scope = ScriptScope::from_opt(scope);
        let t0 = Instant::now();

        let out = if parsed_scope == ScriptScope::Cell {
            let host = Arc::new(EngineScriptHost {
                engine: Arc::clone(self),
            });
            let mut ephemeral = match ScriptKernel::new(host).await {
                Ok(k) => k,
                Err(e) => {
                    let msg = e.to_string();
                    self.record_error_audit(
                        "run_script",
                        None,
                        None,
                        0,
                        ActionErrorCode::InternalError,
                        None,
                        &msg,
                    );
                    return DaemonResponse::Error {
                        code: ActionErrorCode::InternalError,
                        message: msg,
                        missing_permission: None,
                        suggested_action: None,
                    };
                }
            };
            ephemeral.run(code, ScriptScope::Cell, timeout_ms).await
        } else {
            let key = ScriptSessionPool::session_key(session_id);
            let existing = self.script_kernels.lock().await.get_existing(&key);
            let session_kernel = match existing {
                Some(k) => k,
                None => {
                    let host = Arc::new(EngineScriptHost {
                        engine: Arc::clone(self),
                    });
                    let created = match ScriptKernel::new(host).await {
                        Ok(k) => k,
                        Err(e) => {
                            let msg = e.to_string();
                            self.record_error_audit(
                                "run_script",
                                None,
                                None,
                                0,
                                ActionErrorCode::InternalError,
                                None,
                                &msg,
                            );
                            return DaemonResponse::Error {
                                code: ActionErrorCode::InternalError,
                                message: msg,
                                missing_permission: None,
                                suggested_action: None,
                            };
                        }
                    };
                    let mut pool = self.script_kernels.lock().await;
                    pool.get_existing(&key)
                        .unwrap_or_else(|| pool.insert_and_get(key, created))
                }
            };
            let mut kernel = session_kernel.lock().await;
            kernel
                .run(code, ScriptScope::Persistent, timeout_ms)
                .await
        };

        let script_note = if out.ok {
            format!("receipts={}", out.meta.receipts.len())
        } else {
            sanitize_note(&format!(
                "receipts={} err={}",
                out.meta.receipts.len(),
                out.error.as_deref().unwrap_or("unknown")
            ))
        };
        self.record_audit_with_stall(AuditEntry {
            ts_unix_ms: now_unix_ms(),
            op: "run_script".into(),
            target: None,
            channel: None,
            ok: out.ok,
            verified: Some(out.ok),
            elapsed_ms: t0.elapsed().as_millis() as u64,
            error_code: if out.ok {
                None
            } else {
                Some("script_error".into())
            },
            delivery_note: Some(script_note),
            ..Default::default()
        });

        DaemonResponse::ScriptResult {
            ok: out.ok,
            console: out.console,
            value: out.value,
            images_png_base64: out.images_png_base64,
            meta: out.meta,
            error: out.error,
        }
    }
}

struct EngineScriptHost {
    engine: Arc<AnyCuEngine>,
}

#[async_trait]
impl ScriptHost for EngineScriptHost {
    async fn call(&self, method: &str, args: Value) -> Result<Value, String> {
        if method == "is_screen_locked" {
            return Ok(json!({
                "ok": true,
                "screen_locked": self.engine.desktop.is_screen_locked()
            }));
        }
        if method == "save_playbook" {
            let spec: PlaybookSpec =
                serde_json::from_value(args).map_err(|e| format!("invalid playbook spec: {e}"))?;
            let name = spec.name.clone();
            let path = save_playbook_to(&default_playbooks_dir(), &spec)?;
            return Ok(json!({
                "ok": true,
                "name": name,
                "path": path.to_string_lossy(),
            }));
        }
        if method == "load_playbook" {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or("missing playbook name")?;
            let mut playbook = load_playbook_from(&default_playbooks_dir(), name)?;
            if let Some(params_map) = args.get("params").and_then(|v| v.as_object()) {
                let mut str_params = HashMap::with_capacity(params_map.len());
                for (k, v) in params_map {
                    let s = v
                        .as_str()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| v.to_string());
                    str_params.insert(k.clone(), s);
                }
                playbook.target = substitute_playbook_params(&playbook.target, &str_params);
                playbook.steps = playbook
                    .steps
                    .iter()
                    .map(|step| substitute_playbook_params(step, &str_params))
                    .collect();
            }
            return Ok(json!({
                "ok": true,
                "playbook": playbook,
            }));
        }
        if method == "wait_settled" {
            let target: TargetId = serde_json::from_value(
                args.get("target").cloned().ok_or("missing target")?,
            )
            .map_err(|e| e.to_string())?;
            let min_quiet_ms = args
                .get("min_quiet_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(28);
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(450);
            let resp = IN_SCRIPT_CALL
                .scope(
                    true,
                    self.engine.dispatch(DaemonRequest::WaitSettled {
                        target,
                        stable: args.get("settle").and_then(Value::as_str) == Some("stable"),
                        min_quiet_ms,
                        timeout_ms,
                    }),
                )
                .await;
            return match resp {
                DaemonResponse::Action(receipt) => {
                    let mut out = receipt.data.unwrap_or_else(|| json!({}));
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("ok".into(), Value::Bool(receipt.ok));
                        obj.insert("verified".into(), Value::Bool(receipt.verified));
                    }
                    Ok(out)
                }
                other => serde_json::to_value(other).map_err(|e| e.to_string()),
            };
        }
        let req = match method {
            "service_info" => DaemonRequest::ServiceInfo,
            "list_targets" => DaemonRequest::ListTargets {
                running_only: args
                    .get("running_only")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
            },
            "launch_app" => DaemonRequest::LaunchApp {
                app_id: args
                    .get("app_id")
                    .and_then(|v| v.as_str())
                    .ok_or("missing app_id")?
                    .to_string(),
                isolated: args
                    .get("isolated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            },
            "observe" => {
                let target: TargetId = serde_json::from_value(
                    args.get("target").cloned().ok_or("missing target")?,
                )
                .map_err(|e| e.to_string())?;
                let mode = args
                    .get("mode")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or(ObservationMode::Full);
                let view = args
                    .get("view")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or(ObservationView::Compact);
                let filter = args
                    .get("filter")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let rect = args
                    .get("rect")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                let disable_diff = args
                    .get("disable_diff")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                DaemonRequest::Observe {
                    target,
                    mode,
                    view,
                    filter,
                    rect,
                    disable_diff,
                    offset: args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                    limit: args.get("limit").and_then(|v| v.as_u64()).unwrap_or(300) as usize,
                    fast_jpeg: args
                        .get("fast_jpeg")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    include_ocr: args.get("include_ocr").and_then(|v| v.as_bool()),
                    som: args.get("som").and_then(|v| v.as_bool()).unwrap_or(false),
                    include_offscreen: args.get("include_offscreen").and_then(|v| v.as_bool()),
                    wait_for_ms: args.get("wait_for_ms").and_then(|v| v.as_u64()),
                    wait_gone: args
                        .get("wait_gone")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                }
            }
            "check" => {
                let map = args.as_object().ok_or("check expects an object")?;
                if map.get("button").is_some_and(|b| b != "left")
                    || map.get("count").is_some_and(|n| n != 1)
                    || map.contains_key("hold_ms")
                    || map.contains_key("x")
                    || map.contains_key("y")
                    || map.contains_key("screenshot_id")
                {
                    return Err("check requires a single default left click by name or ref".into());
                }
                let locator = map
                    .get("locator")
                    .cloned()
                    .or_else(|| build_locator_from_flat(map))
                    .ok_or("check needs name or ref + snapshot_id")?;
                if (map.contains_key("ref_id")
                    || map.contains_key("ref")
                    || map.contains_key("snapshot_id"))
                    && locator["op"] != "ref"
                {
                    return Err("check requires a complete ref + snapshot_id".into());
                }
                DaemonRequest::Check {
                    target: serde_json::from_value(args["target"].clone())
                        .map_err(|e| e.to_string())?,
                    locator: serde_json::from_value(locator).map_err(|e| e.to_string())?,
                    checked: args["checked"]
                        .as_bool()
                        .ok_or("check requires checked: boolean")?,
                    channel_pref: map
                        .get("channel_pref")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|e| e.to_string())?
                        .unwrap_or_default(),
                }
            }
            "click" | "type_text" | "set_value" | "paste" | "press_key" | "scroll"
            | "select" | "drag" | "browser_tab" | "browser_eval" | "workspace" | "mobile" => {
                let mut map = match args {
                    Value::Object(m) => m,
                    _ => return Err("args must be an object".into()),
                };
                if method == "browser_tab" {
                    let tab_action: BrowserTabAction =
                        serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())?;
                    DaemonRequest::ExecuteAction {
                        request: ActionRequest::BrowserTab { tab_action },
                    }
                } else if method == "workspace" {
                    let workspace_action: WorkspaceAction =
                        serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())?;
                    DaemonRequest::ExecuteAction {
                        request: ActionRequest::Workspace { workspace_action },
                    }
                } else if method == "mobile" {
                    if !map.contains_key("device_id")
                        && let Some(dev_id) = map
                            .get("target")
                            .and_then(|t| t.get("device_id"))
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                    {
                        map.insert("device_id".into(), Value::String(dev_id));
                    }
                    let mobile_action: MobileAction =
                        serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())?;
                    DaemonRequest::ExecuteAction {
                        request: ActionRequest::Mobile { mobile_action },
                    }
                } else {
                    if !map.contains_key("locator")
                        && matches!(
                            method,
                            "click" | "type_text" | "set_value" | "paste" | "scroll" | "select"
                        )
                        && (map.contains_key("x") || map.contains_key("y"))
                        && !map.contains_key("screenshot_id")
                    {
                        return Err(
                            "coordinate locator requires a fresh screenshot_id from observe() (or use ref_id + snapshot_id)"
                                .into(),
                        );
                    }
                    if method == "scroll"
                        && let Some(dir) = map
                            .get("direction")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                    {
                        let (norm_page, norm_dx, norm_dy) = normalize_scroll_axes(
                            Some(&dir),
                            map.get("page").and_then(|v| v.as_f64()),
                            map.get("dx").and_then(|v| v.as_f64()),
                            map.get("dy").and_then(|v| v.as_f64()),
                        )?;
                        map.insert(
                            "page".into(),
                            norm_page.map_or(Value::Null, |v| json!(v)),
                        );
                        if let Some(vx) = norm_dx {
                            map.insert("dx".into(), json!(vx));
                        }
                        if let Some(vy) = norm_dy {
                            map.insert("dy".into(), json!(vy));
                        }
                    }
                    map.insert("action".into(), Value::String(method.into()));
                    if !map.contains_key("locator")
                        && let Some(loc) = build_locator_from_flat(&map)
                    {
                        map.insert("locator".into(), loc);
                    }
                    let action_req: ActionRequest =
                        serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())?;
                    DaemonRequest::ExecuteAction {
                        request: action_req,
                    }
                }
            }
            other => return Err(format!("unknown SDK method: {other}")),
        };

        let resp = IN_SCRIPT_CALL.scope(true, self.engine.dispatch(req)).await;
        serde_json::to_value(resp).map_err(|e| e.to_string())
    }
}

fn build_locator_from_flat(map: &serde_json::Map<String, Value>) -> Option<Value> {
    if let (Some(ref_id), Some(snap)) = (
        map.get("ref_id").or_else(|| map.get("ref")),
        map.get("snapshot_id"),
    ) {
        return Some(json!({ "op": "ref", "ref_id": ref_id, "snapshot_id": snap }));
    }
    if let (Some(x), Some(y), Some(shot)) =
        (map.get("x"), map.get("y"), map.get("screenshot_id"))
    {
        return Some(json!({ "op": "coords", "x": x, "y": y, "screenshot_id": shot }));
    }
    if map.contains_key("selector")
        || map.contains_key("role")
        || map.contains_key("name")
        || map.contains_key("label")
        || map.contains_key("placeholder")
    {
        return Some(json!({
            "op": "semantic",
            "role": map.get("role").cloned().unwrap_or(Value::Null),
            "name": map.get("name").cloned().unwrap_or(Value::Null),
            "label": map.get("label").cloned().unwrap_or(Value::Null),
            "placeholder": map.get("placeholder").cloned().unwrap_or(Value::Null),
            "css": map.get("selector").cloned().unwrap_or(Value::Null),
        }));
    }
    None
}

/// Project only the display copy. Snapshot grounding and script tree bounds stay in screen points.
fn project_tree(
    tree: &UiTree,
    area: Option<Rect>,
    image: Option<Rect>,
) -> std::borrow::Cow<'_, UiTree> {
    let Some(area) = area else {
        return std::borrow::Cow::Borrowed(tree);
    };
    let sx = image.map_or(1., |i| i.width / area.width.max(1.));
    let sy = image.map_or(1., |i| i.height / area.height.max(1.));
    fn walk(nodes: &mut [anycu_core::UiNode], area: Rect, sx: f64, sy: f64) {
        for node in nodes {
            if let Some(b) = &mut node.bounds {
                b.x = (b.x - area.x) * sx;
                b.y = (b.y - area.y) * sy;
                b.width *= sx;
                b.height *= sy;
            }
            walk(&mut node.children, area, sx, sy);
        }
    }
    let mut display = tree.clone();
    walk(&mut display.roots, area, sx, sy);
    std::borrow::Cow::Owned(display)
}

fn compute_view_bounds(base_bounds: Rect, crop: Option<Rect>) -> Rect {
    match crop {
        Some(c) => {
            let cx = c.x.clamp(0.0, base_bounds.width.max(0.0));
            let cy = c.y.clamp(0.0, base_bounds.height.max(0.0));
            let max_w = (base_bounds.width - cx).max(1.0);
            let max_h = (base_bounds.height - cy).max(1.0);
            Rect {
                x: base_bounds.x + cx,
                y: base_bounds.y + cy,
                width: c.width.clamp(1.0, max_w),
                height: c.height.clamp(1.0, max_h),
            }
        }
        None => base_bounds,
    }
}

/// Computes a normalized `[0.0, 1.0]` highlight rectangle relative to `window_bounds` for HUD preview.
pub fn compute_highlight_norm(window_bounds: Rect, action_rect: Rect) -> Option<Rect> {
    if window_bounds.width <= 0.0 || window_bounds.height <= 0.0 {
        return None;
    }
    let x0 = ((action_rect.x - window_bounds.x) / window_bounds.width).clamp(0.0, 1.0);
    let y0 = ((action_rect.y - window_bounds.y) / window_bounds.height).clamp(0.0, 1.0);
    let x1 = (((action_rect.x + action_rect.width) - window_bounds.x) / window_bounds.width)
        .clamp(0.0, 1.0);
    let y1 = (((action_rect.y + action_rect.height) - window_bounds.y) / window_bounds.height)
        .clamp(0.0, 1.0);
    Some(Rect {
        x: x0,
        y: y0,
        width: (x1 - x0).clamp(0.0, 1.0 - x0),
        height: (y1 - y0).clamp(0.0, 1.0 - y0),
    })
}

fn action_coords_rect(req: &ActionRequest, resolved_rect: Option<Rect>) -> Option<Rect> {
    if let Some(r) = resolved_rect {
        return Some(if r.width <= 1.0 && r.height <= 1.0 {
            Rect {
                x: r.x - 14.0,
                y: r.y - 14.0,
                width: 28.0,
                height: 28.0,
            }
        } else {
            r
        });
    }
    let coords = match req {
        ActionRequest::Click {
            locator: TargetLocator::Coords { x, y, .. },
            ..
        }
        | ActionRequest::SetValue {
            locator: TargetLocator::Coords { x, y, .. },
            ..
        }
        | ActionRequest::Select {
            locator: TargetLocator::Coords { x, y, .. },
            ..
        } => Some((*x, *y)),
        ActionRequest::TypeText {
            locator: Some(TargetLocator::Coords { x, y, .. }),
            ..
        }
        | ActionRequest::Paste {
            locator: Some(TargetLocator::Coords { x, y, .. }),
            ..
        }
        | ActionRequest::Scroll {
            locator: Some(TargetLocator::Coords { x, y, .. }),
            ..
        } => Some((*x, *y)),
        ActionRequest::Drag { to, .. } => Some((to.x, to.y)),
        _ => None,
    };
    coords.map(|(x, y)| Rect {
        x: x - 14.0,
        y: y - 14.0,
        width: 28.0,
        height: 28.0,
    })
}

fn browser_tab_action_target(tab_action: &BrowserTabAction) -> Option<&TargetId> {
    match tab_action {
        BrowserTabAction::Open { .. } | BrowserTabAction::Attach { .. } => None,
        BrowserTabAction::Goto { target, .. }
        | BrowserTabAction::Back { target }
        | BrowserTabAction::Forward { target }
        | BrowserTabAction::Reload { target, .. }
        | BrowserTabAction::Close { target }
        | BrowserTabAction::WaitFor { target, .. }
        | BrowserTabAction::HandleDialog { target, .. }
        | BrowserTabAction::UploadFile { target, .. }
        | BrowserTabAction::SetDownloadBehavior { target, .. }
        | BrowserTabAction::Cdp { target, .. } => Some(target),
    }
}

struct RawObserveData {
    capture: Option<anycu_platform::CapturedFrame>,
    mobile_full_bounds: Option<Rect>,
    channel: ChannelKind,
    tree: Option<UiTree>,
    png_bytes: Option<Vec<u8>>,
    image_mime: Option<String>,
    rgba_bytes: Option<Vec<u8>>,
    width: u32,
    height: u32,
    browser_view_bounds: Option<Rect>,
    screen_locked: bool,
    window_minimized: bool,
    desktop_timings: Option<anycu_platform::DesktopObserveTimings>,
}

struct MobileObserveOutput {
    channel: ChannelKind,
    tree: Option<UiTree>,
    png_bytes: Option<Vec<u8>>,
    image_mime: Option<String>,
    rgba_bytes: Option<Vec<u8>>,
    width: u32,
    height: u32,
    full_bounds: Rect,
    timings: Option<anycu_platform::DesktopObserveTimings>,
}

fn mobile_channel_for_platform(platform: MobilePlatform) -> ChannelKind {
    match platform {
        MobilePlatform::Android => ChannelKind::Adb,
        MobilePlatform::Ios => ChannelKind::Mobile,
    }
}

fn map_mobile_error(err: &MobileError) -> ActionErrorCode {
    match err {
        MobileError::DeviceNotFound(_) | MobileError::DeviceOffline { .. } => {
            ActionErrorCode::TargetNotFound
        }
        MobileError::NonAsciiInput(_) | MobileError::Unsupported(_) => {
            ActionErrorCode::BackgroundDeliveryUnsupported
        }
        _ => ActionErrorCode::InternalError,
    }
}

fn mobile_action_target_label(action: &MobileAction) -> Option<String> {
    match action {
        MobileAction::ListDevices => Some("mobile".into()),
        MobileAction::Connect { address } | MobileAction::Disconnect { address } => {
            Some(address.clone())
        }
        MobileAction::LaunchEmulator { name, .. } => Some(name.clone()),
        MobileAction::LinkWindow { device_id, .. }
        | MobileAction::ListApps { device_id }
        | MobileAction::ForegroundApp { device_id }
        | MobileAction::LaunchApp { device_id, .. }
        | MobileAction::TerminateApp { device_id, .. }
        | MobileAction::ClearAppData { device_id, .. }
        | MobileAction::InstallApp { device_id, .. }
        | MobileAction::UninstallApp { device_id, .. }
        | MobileAction::OpenUrl { device_id, .. }
        | MobileAction::PressButton { device_id, .. }
        | MobileAction::Swipe { device_id, .. }
        | MobileAction::GetOrientation { device_id }
        | MobileAction::SetOrientation { device_id, .. }
        | MobileAction::Fold { device_id, .. }
        | MobileAction::SetLocation { device_id, .. }
        | MobileAction::Clipboard { device_id, .. }
        | MobileAction::GetLogs { device_id, .. }
        | MobileAction::SaveScreenshot { device_id, .. }
        | MobileAction::StartRecording { device_id, .. }
        | MobileAction::StopRecording { device_id }
        | MobileAction::ListCrashes { device_id }
        | MobileAction::GetCrash { device_id, .. }
        | MobileAction::Batch { device_id, .. } => Some(device_id.clone()),
    }
}

fn translate_desktop_tree_to_device(
    tree: &mut UiTree,
    origin_x: f64,
    origin_y: f64,
    sx: f64,
    sy: f64,
) {
    fn walk(nodes: &mut [anycu_core::UiNode], ox: f64, oy: f64, sx: f64, sy: f64) {
        for node in nodes {
            if let Some(b) = &mut node.bounds {
                b.x = (b.x - ox) * sx;
                b.y = (b.y - oy) * sy;
                b.width *= sx;
                b.height *= sy;
            }
            node.backend_key = None;
            walk(&mut node.children, ox, oy, sx, sy);
        }
    }
    walk(&mut tree.roots, origin_x, origin_y, sx, sy);
}

fn action_target(req: &ActionRequest) -> Option<&TargetId> {
    match req {
        ActionRequest::Click { target, .. }
        | ActionRequest::TypeText { target, .. }
        | ActionRequest::SetValue { target, .. }
        | ActionRequest::Paste { target, .. }
        | ActionRequest::PressKey { target, .. }
        | ActionRequest::Scroll { target, .. }
        | ActionRequest::Select { target, .. }
        | ActionRequest::Drag { target, .. }
        | ActionRequest::BrowserEval { target, .. } => Some(target),
        ActionRequest::BrowserTab { .. }
        | ActionRequest::Workspace { .. }
        | ActionRequest::Mobile { .. } => None,
    }
}

fn channel_name(ch: ChannelKind) -> &'static str {
    match ch {
        ChannelKind::Dom => "dom",
        ChannelKind::Ax => "ax",
        ChannelKind::Uia => "uia",
        ChannelKind::AtSpi => "atspi",
        ChannelKind::BgMsg => "bg_msg",
        ChannelKind::Isolated => "isolated",
        ChannelKind::Adb => "adb",
        ChannelKind::Mobile => "mobile",
    }
}

fn action_op_name(req: &ActionRequest) -> &'static str {
    match req {
        ActionRequest::Click { .. } => "click",
        ActionRequest::TypeText { .. } => "type_text",
        ActionRequest::SetValue { .. } => "set_value",
        ActionRequest::Paste { .. } => "paste",
        ActionRequest::PressKey { .. } => "press_key",
        ActionRequest::Scroll { .. } => "scroll",
        ActionRequest::Select { .. } => "select",
        ActionRequest::Drag { .. } => "drag",
        ActionRequest::BrowserEval { .. } => "browser_eval",
        ActionRequest::BrowserTab { .. } => "browser_tab",
        ActionRequest::Workspace { .. } => "workspace",
        ActionRequest::Mobile { .. } => "mobile",
    }
}

fn action_summary(req: &ActionRequest) -> String {
    match req {
        ActionRequest::Click { .. } => "点击目标控件".into(),
        ActionRequest::TypeText { .. } => "后台输入文本".into(),
        ActionRequest::SetValue { .. } => "直接写入控件值".into(),
        ActionRequest::Paste { .. } => "剪贴板保护粘贴".into(),
        ActionRequest::PressKey { keys, .. } => format!("按键 {keys}"),
        ActionRequest::Scroll { .. } => "滚动视图".into(),
        ActionRequest::Select { value, .. } => format!("选择「{value}」"),
        ActionRequest::Drag { .. } => "后台拖拽".into(),
        ActionRequest::BrowserEval { .. } => "隔离世界脚本读取".into(),
        ActionRequest::BrowserTab { .. } => "浏览器标签操作".into(),
        ActionRequest::Workspace { .. } => "隔离工作台操作".into(),
        ActionRequest::Mobile { .. } => "移动设备操控".into(),
    }
}

fn action_locator_kind(req: &ActionRequest) -> Option<String> {
    let loc = match req {
        ActionRequest::Click { locator, .. }
        | ActionRequest::SetValue { locator, .. }
        | ActionRequest::Select { locator, .. } => Some(locator),
        ActionRequest::TypeText { locator, .. }
        | ActionRequest::Paste { locator, .. }
        | ActionRequest::Scroll { locator, .. } => locator.as_ref(),
        ActionRequest::BrowserTab {
            tab_action: BrowserTabAction::UploadFile { locator, .. },
        } => Some(locator),
        ActionRequest::Drag { .. } => return Some("coords".into()),
        _ => None,
    }?;
    Some(
        match loc {
            TargetLocator::Ref { .. } => "ref",
            TargetLocator::Coords { .. } => "coords",
            TargetLocator::Semantic { .. } => "semantic",
        }
        .into(),
    )
}

fn count_non_ocr_nodes(tree: &UiTree) -> usize {
    fn count_node(node: &anycu_core::UiNode) -> usize {
        let is_ocr = node.role.eq_ignore_ascii_case("ocr_text")
            || node
                .backend_key
                .as_deref()
                .is_some_and(|k| k.starts_with("ocr:"));
        let self_count = usize::from(!is_ocr);
        self_count + node.children.iter().map(count_node).sum::<usize>()
    }
    tree.roots.iter().map(count_node).sum()
}

fn sanitize_note(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(200));
    let mut prev_space = false;
    for ch in raw.chars() {
        let mapped = if ch.is_control() { ' ' } else { ch };
        if mapped.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
            }
            prev_space = true;
        } else {
            prev_space = false;
            out.push(mapped);
        }
        if out.chars().count() >= 200 {
            out.push_str("...");
            break;
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_navigation_observes_pause_before_dispatch() {
        let engine = AnyCuEngine::new(
            Arc::from(anycu_platform::create_desktop_backend()),
            Arc::new(BrowserManager::new()),
            Arc::from(anycu_platform::create_workspace_provider()),
        );
        let target = TargetId::BrowserTab {
            browser_id: "test".into(),
            tab_id: "paused".into(),
        };
        for tab_action in [
            BrowserTabAction::Reload {
                target: target.clone(),
                wait_for_settle: true,
                timeout_ms: None,
            },
            BrowserTabAction::Cdp {
                target: target.clone(),
                method: "Page.navigate".into(),
                params: Some(serde_json::json!({"url":"about:blank"})),
            },
        ] {
            engine.paused.store(false, Ordering::Relaxed);
            let held = engine.lock_for_target(&target).await.lock_owned().await;
            let queued = engine.handle_action(ActionRequest::BrowserTab { tab_action }, None);
            tokio::pin!(queued);
            tokio::select! {
                biased;
                _ = &mut queued => panic!("navigation bypassed an in-flight tab action"),
                _ = std::future::ready(()) => {}
            }
            engine.paused.store(true, Ordering::Relaxed);
            drop(held);
            assert!(matches!(
                queued.await,
                DaemonResponse::Error {
                    code: ActionErrorCode::PausedByUser,
                    ..
                }
            ));
        }
    }

    #[test]
    fn ax_press_affinity_cache_promotes_after_two_noops_and_resets_on_ax_success() {
        let mut cache = AxPressAffinityCache::default();
        assert!(!cache.prefers_bg_msg(100, "AXButton"));

        cache.record_ax_noop_bg_succeeded(100, "AXButton");
        assert!(!cache.prefers_bg_msg(100, "AXButton"));

        cache.record_ax_noop_bg_succeeded(100, "AXButton");
        assert!(cache.prefers_bg_msg(100, "AXButton"));
        assert!(!cache.prefers_bg_msg(100, "AXTextField"));

        cache.record_ax_succeeded(100, "AXButton");
        assert!(!cache.prefers_bg_msg(100, "AXButton"));
    }

    #[test]
    fn stall_detector_tags_stale_loop_repeated_noop_fallback_and_slow_observe() {
        let mut detector = StallDetector::default();

        let e1 = AuditEntry {
            op: "click".into(),
            target: Some("com.tencent.xinWeChat".into()),
            ok: false,
            error_code: Some("StaleSnapshot".into()),
            ..Default::default()
        };
        assert_eq!(detector.classify_and_record(&e1), (None, None));

        let e2 = AuditEntry {
            op: "click".into(),
            target: Some("com.tencent.xinWeChat".into()),
            ok: false,
            error_code: Some("StaleSnapshot".into()),
            ..Default::default()
        };
        assert_eq!(
            detector.classify_and_record(&e2),
            (Some("stale_id_loop".into()), Some(2))
        );

        let fb = AuditEntry {
            op: "click".into(),
            target: Some("cn.wps.mac".into()),
            ok: true,
            verified: Some(true),
            fallback_from: Some("ax".into()),
            ..Default::default()
        };
        assert_eq!(
            detector.classify_and_record(&fb),
            (Some("ax_press_noop_fallback".into()), None)
        );

        let n1 = AuditEntry {
            op: "click".into(),
            target: Some("com.tencent.qq".into()),
            ok: true,
            verified: Some(false),
            visual_changed: Some(false),
            ..Default::default()
        };
        assert_eq!(detector.classify_and_record(&n1), (None, None));
        let n2 = n1.clone();
        assert_eq!(
            detector.classify_and_record(&n2),
            (Some("repeated_noop".into()), Some(2))
        );

        let slow_obs = AuditEntry {
            op: "observe".into(),
            target: Some("com.apple.finder".into()),
            channel: Some("ax".into()),
            ok: true,
            elapsed_ms: 480,
            obs_stats: Some(ObserveStats {
                mode: "full".into(),
                ax_nodes: 24,
                ocr_nodes: 0,
                ocr_cached: false,
                dirty_roi: false,
                payload_bytes: 1024,
            }),
            ..Default::default()
        };
        assert_eq!(
            detector.classify_and_record(&slow_obs),
            (Some("slow_observe".into()), None)
        );

        let sparse_obs = AuditEntry {
            op: "observe".into(),
            target: Some("com.custom.canvas".into()),
            channel: Some("ax".into()),
            ok: true,
            elapsed_ms: 95,
            obs_stats: Some(ObserveStats {
                mode: "full".into(),
                ax_nodes: 1,
                ocr_nodes: 0,
                ocr_cached: false,
                dirty_roi: false,
                payload_bytes: 512,
            }),
            ..Default::default()
        };
        assert_eq!(
            detector.classify_and_record(&sparse_obs),
            (Some("sparse_ax_no_ocr".into()), None)
        );

        let image_only_obs = AuditEntry {
            op: "observe".into(),
            target: Some("xunpu.exe".into()),
            channel: Some("ax".into()),
            ok: true,
            elapsed_ms: 65,
            obs_stats: Some(ObserveStats {
                mode: "image".into(),
                ax_nodes: 0,
                ocr_nodes: 0,
                ocr_cached: false,
                dirty_roi: true,
                payload_bytes: 155376,
            }),
            ..Default::default()
        };
        assert_eq!(detector.classify_and_record(&image_only_obs), (None, None));
    }

    struct DenyOwnerDesktopBackend;

    #[async_trait]
    impl DesktopBackend for DenyOwnerDesktopBackend {
        async fn list_apps(
            &self,
            _running_only: bool,
        ) -> Result<Vec<anycu_core::AppInfo>, PlatformError> {
            Ok(vec![])
        }

        async fn list_windows(
            &self,
            _app_id: Option<&str>,
        ) -> Result<Vec<anycu_core::WindowInfo>, PlatformError> {
            Ok(vec![])
        }

        async fn launch_app_background(&self, _app_id: &str) -> Result<(), PlatformError> {
            Ok(())
        }

        async fn observe_window(
            &self,
            _pid: u32,
            _window_id: u64,
            _mode: ObservationMode,
            _crop: Option<Rect>,
            _include_raw_rgba: bool,
        ) -> Result<anycu_platform::DesktopObserveData, PlatformError> {
            panic!("observe_window must not be called when matches_window_owner returns false");
        }

        async fn execute_action(
            &self,
            _req: &ActionRequest,
            _resolved_backend_key: Option<&str>,
            _resolved_rect: Option<Rect>,
        ) -> ActionReceipt {
            panic!("execute_action must not be called when matches_window_owner returns false");
        }

        fn check_permissions(&self) -> SystemPermissionsReport {
            SystemPermissionsReport { items: vec![] }
        }

        fn open_permission_settings(&self, _kind: PermissionKind) -> Result<(), PlatformError> {
            Ok(())
        }

        fn request_system_permission(&self, _kind: PermissionKind) -> bool {
            true
        }

        fn is_system_settings_active(&self) -> bool {
            false
        }

        fn matches_window_owner(&self, _app_id: &str, _pid: u32, _window_id: u64) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn matches_window_owner_rejects_observe_and_non_click_actions() {
        let engine = AnyCuEngine::new(
            Arc::new(DenyOwnerDesktopBackend),
            Arc::new(BrowserManager::new()),
            Arc::from(anycu_platform::create_workspace_provider()),
        );
        let target = TargetId::DesktopWindow {
            app_id: "com.example.App".into(),
            pid: 1234,
            window_id: 56,
        };

        let obs = engine
            .dispatch(DaemonRequest::Observe {
                target: target.clone(),
                mode: ObservationMode::Tree,
                view: ObservationView::Compact,
                filter: None,
                rect: None,
                disable_diff: false,
                offset: 0,
                limit: 50,
                fast_jpeg: false,
                include_ocr: None,
                som: false,
                include_offscreen: None,
                wait_for_ms: None,
                wait_gone: false,
            })
            .await;
        assert!(matches!(
            obs,
            DaemonResponse::Error {
                code: ActionErrorCode::TargetNotFound,
                ..
            }
        ));

        let key_resp = engine
            .dispatch(DaemonRequest::ExecuteAction {
                request: ActionRequest::PressKey {
                    target,
                    keys: "Enter".into(),
                },
            })
            .await;
        assert!(matches!(
            key_resp,
            DaemonResponse::Error {
                code: ActionErrorCode::TargetNotFound,
                ..
            }
        ));

        // window_id == 0 (macOS AXExtrasMenuBar) must still enforce ownership.
        let menubar_target = TargetId::DesktopWindow {
            app_id: "com.apple.Finder".into(),
            pid: 9999,
            window_id: 0,
        };
        let mb_obs = engine
            .dispatch(DaemonRequest::Observe {
                target: menubar_target.clone(),
                mode: ObservationMode::Tree,
                view: ObservationView::Compact,
                filter: None,
                rect: None,
                disable_diff: false,
                offset: 0,
                limit: 50,
                fast_jpeg: false,
                include_ocr: None,
                som: false,
                include_offscreen: None,
                wait_for_ms: None,
                wait_gone: false,
            })
            .await;
        assert!(matches!(
            mb_obs,
            DaemonResponse::Error {
                code: ActionErrorCode::TargetNotFound,
                ..
            }
        ));
        let mb_click = engine
            .dispatch(DaemonRequest::ExecuteAction {
                request: ActionRequest::Click {
                    target: menubar_target,
                    locator: TargetLocator::Semantic {
                        role: Some("AXMenuBarItem".into()),
                        name: Some("Test".into()),
                        label: None,
                        placeholder: None,
                        css: None,
                    },
                    button: anycu_core::MouseButton::Left,
                    count: 1,
                    hold_ms: 25,
                    channel_pref: anycu_core::ActionChannelPreference::Auto,
                },
            })
            .await;
        assert!(matches!(
            mb_click,
            DaemonResponse::Error {
                code: ActionErrorCode::TargetNotFound,
                ..
            }
        ));
    }

    struct MinimizedWindowDesktopBackend;

    #[async_trait]
    impl DesktopBackend for MinimizedWindowDesktopBackend {
        async fn list_apps(
            &self,
            _running_only: bool,
        ) -> Result<Vec<anycu_core::AppInfo>, PlatformError> {
            Ok(vec![])
        }

        async fn list_windows(
            &self,
            _app_id: Option<&str>,
        ) -> Result<Vec<anycu_core::WindowInfo>, PlatformError> {
            Ok(vec![])
        }

        async fn launch_app_background(&self, _app_id: &str) -> Result<(), PlatformError> {
            Ok(())
        }

        async fn observe_window(
            &self,
            _pid: u32,
            _window_id: u64,
            _mode: ObservationMode,
            _crop: Option<Rect>,
            _include_raw_rgba: bool,
        ) -> Result<anycu_platform::DesktopObserveData, PlatformError> {
            Ok(anycu_platform::DesktopObserveData {
                capture: None,
                tree: Some(anycu_core::UiTree {
                    title: "Minimized".into(),
                    url: None,
                    roots: vec![],
                }),
                png_bytes: None,
                image_mime: None,
                rgba_bytes: None,
                width: 0,
                height: 0,
                screen_locked: false,
                window_minimized: true,
                timings: None,
            })
        }

        async fn execute_action(
            &self,
            _req: &ActionRequest,
            _resolved_backend_key: Option<&str>,
            _resolved_rect: Option<Rect>,
        ) -> ActionReceipt {
            panic!("execute_action must not be called when matches_window_owner returns false");
        }

        fn check_permissions(&self) -> SystemPermissionsReport {
            SystemPermissionsReport { items: vec![] }
        }

        fn open_permission_settings(&self, _kind: PermissionKind) -> Result<(), PlatformError> {
            Ok(())
        }

        fn request_system_permission(&self, _kind: PermissionKind) -> bool {
            true
        }

        fn is_system_settings_active(&self) -> bool {
            false
        }

        fn matches_window_identity(&self, _app_id: &str, _pid: u32, _window_id: u64) -> bool {
            true
        }

        fn matches_window_owner(&self, _app_id: &str, _pid: u32, _window_id: u64) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn minimized_window_allows_observe_but_rejects_actions() {
        let engine = AnyCuEngine::new(
            Arc::new(MinimizedWindowDesktopBackend),
            Arc::new(BrowserManager::new()),
            Arc::from(anycu_platform::create_workspace_provider()),
        );
        let target = TargetId::DesktopWindow {
            app_id: "com.apple.TextEdit".into(),
            pid: 4321,
            window_id: 88,
        };

        let obs = engine
            .dispatch(DaemonRequest::Observe {
                target: target.clone(),
                mode: ObservationMode::Tree,
                view: ObservationView::Compact,
                filter: None,
                rect: None,
                disable_diff: false,
                offset: 0,
                limit: 50,
                fast_jpeg: false,
                include_ocr: None,
                som: false,
                include_offscreen: None,
                wait_for_ms: None,
                wait_gone: false,
            })
            .await;
        assert!(matches!(
            obs,
            DaemonResponse::Observed(ref o) if o.window_minimized
        ));

        let click_resp = engine
            .dispatch(DaemonRequest::ExecuteAction {
                request: ActionRequest::Click {
                    target: target.clone(),
                    locator: TargetLocator::Semantic {
                        role: Some("AXButton".into()),
                        name: Some("OK".into()),
                        label: None,
                        placeholder: None,
                        css: None,
                    },
                    button: anycu_core::MouseButton::Left,
                    count: 1,
                    hold_ms: 25,
                    channel_pref: anycu_core::ActionChannelPreference::Auto,
                },
            })
            .await;
        assert!(matches!(
            click_resp,
            DaemonResponse::Error {
                code: ActionErrorCode::TargetNotFound,
                ..
            }
        ));

        let key_resp = engine
            .dispatch(DaemonRequest::ExecuteAction {
                request: ActionRequest::PressKey {
                    target,
                    keys: "Enter".into(),
                },
            })
            .await;
        assert!(matches!(
            key_resp,
            DaemonResponse::Error {
                code: ActionErrorCode::TargetNotFound,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn browser_tab_upload_file_validates_grounding() {
        let engine = AnyCuEngine::new(
            Arc::from(anycu_platform::create_desktop_backend()),
            Arc::new(BrowserManager::new()),
            Arc::from(anycu_platform::create_workspace_provider()),
        );
        let target = TargetId::BrowserTab {
            browser_id: "b1".into(),
            tab_id: "t1".into(),
        };
        let resp = engine
            .dispatch(DaemonRequest::ExecuteAction {
                request: ActionRequest::BrowserTab {
                    tab_action: BrowserTabAction::UploadFile {
                        target,
                        locator: TargetLocator::Ref {
                            ref_id: "e1".into(),
                            snapshot_id: anycu_core::SnapshotId("stale-snap".into()),
                        },
                        files: vec!["/tmp/a.txt".into()],
                    },
                },
            })
            .await;
        assert!(matches!(
            resp,
            DaemonResponse::Error {
                code: ActionErrorCode::StaleSnapshot,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn browser_tab_non_navigation_actions_acquire_target_lock() {
        let engine = AnyCuEngine::new(
            Arc::from(anycu_platform::create_desktop_backend()),
            Arc::new(BrowserManager::new()),
            Arc::from(anycu_platform::create_workspace_provider()),
        );
        let target = TargetId::BrowserTab {
            browser_id: "test".into(),
            tab_id: "locked".into(),
        };
        let held = engine.lock_for_target(&target).await.lock_owned().await;
        let queued = engine.handle_action(
            ActionRequest::BrowserTab {
                tab_action: BrowserTabAction::Close {
                    target: target.clone(),
                },
            },
            None,
        );
        tokio::pin!(queued);
        tokio::select! {
            biased;
            _ = &mut queued => panic!("Close bypassed an in-flight tab lock"),
            _ = std::future::ready(()) => {}
        }
        engine.paused.store(true, Ordering::Relaxed);
        drop(held);
        assert!(matches!(
            queued.await,
            DaemonResponse::Error {
                code: ActionErrorCode::PausedByUser,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn browser_tab_semantic_css_requires_fresh_snapshot() {
        let engine = AnyCuEngine::new(
            Arc::from(anycu_platform::create_desktop_backend()),
            Arc::new(BrowserManager::new()),
            Arc::from(anycu_platform::create_workspace_provider()),
        );
        let target = TargetId::BrowserTab {
            browser_id: "b1".into(),
            tab_id: "t1".into(),
        };
        let resp = engine
            .dispatch(DaemonRequest::ExecuteAction {
                request: ActionRequest::Click {
                    target,
                    locator: TargetLocator::Semantic {
                        role: None,
                        name: None,
                        label: None,
                        placeholder: None,
                        css: Some("button.submit".into()),
                    },
                    button: anycu_core::MouseButton::Left,
                    count: 1,
                    hold_ms: 25,
                    channel_pref: anycu_core::ActionChannelPreference::Auto,
                },
            })
            .await;
        assert!(matches!(
            resp,
            DaemonResponse::Error {
                code: ActionErrorCode::StaleSnapshot,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn observe_wait_for_ms_polls_until_match_and_wait_gone_and_timeout() {
        struct DynamicDesktop {
            calls: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl DesktopBackend for DynamicDesktop {
            async fn list_apps(&self, _: bool) -> Result<Vec<anycu_core::AppInfo>, PlatformError> { Ok(vec![]) }
            async fn list_windows(&self, _: Option<&str>) -> Result<Vec<anycu_core::WindowInfo>, PlatformError> { Ok(vec![]) }
            async fn launch_app_background(&self, _: &str) -> Result<(), PlatformError> { Ok(()) }
            async fn observe_window(
                &self,
                _: u32,
                _: u64,
                _: ObservationMode,
                _: Option<Rect>,
                _: bool,
            ) -> Result<anycu_platform::DesktopObserveData, PlatformError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let label = match n {
                    0 | 1 => "Running",
                    _ => "Done",
                };
                Ok(anycu_platform::DesktopObserveData {
                    capture: None,
                    tree: Some(UiTree {
                        title: "App".into(),
                        url: None,
                        roots: vec![UiNode {
                            ref_id: "e1".into(),
                            role: "Window".into(),
                            name: Some("App".into()),
                            value: None,
                            description: None,
                            url: None,
                            identifier: None,
                            placeholder: None,
                            bounds: Some(Rect { x: 0.0, y: 0.0, width: 600.0, height: 400.0 }),
                            enabled: true,
                            focused: false,
                            checked: None,
                            actions: vec![],
                            backend_key: None,
                            children: vec![UiNode {
                                ref_id: "e2".into(),
                                role: "Text".into(),
                                name: Some(label.into()),
                                value: None,
                                description: None,
                                url: None,
                                identifier: None,
                                placeholder: None,
                                bounds: Some(Rect { x: 10.0, y: 10.0, width: 80.0, height: 24.0 }),
                                enabled: true,
                                focused: false,
                                checked: None,
                                actions: vec![],
                                backend_key: None,
                                children: vec![],
                            }],
                        }],
                    }),
                    png_bytes: None,
                    image_mime: None,
                    rgba_bytes: None,
                    width: 600,
                    height: 400,
                    screen_locked: false,
                    window_minimized: false,
                    timings: None,
                })
            }
            async fn execute_action(&self, _: &ActionRequest, _: Option<&str>, _: Option<Rect>) -> ActionReceipt {
                ActionReceipt::success(ChannelKind::Uia, 1, true)
            }
            fn check_permissions(&self) -> SystemPermissionsReport { SystemPermissionsReport::default() }
            fn open_permission_settings(&self, _: PermissionKind) -> Result<(), PlatformError> { Ok(()) }
            fn request_system_permission(&self, _: PermissionKind) -> bool { true }
            fn is_system_settings_active(&self) -> bool { false }
            fn is_screen_locked(&self) -> bool { false }
            fn window_bounds(&self, _: u64) -> Option<Rect> {
                Some(Rect { x: 0.0, y: 0.0, width: 600.0, height: 400.0 })
            }
        }

        let engine = AnyCuEngine::new(
            Arc::new(DynamicDesktop { calls: std::sync::atomic::AtomicUsize::new(0) }),
            Arc::new(BrowserManager::new()),
            Arc::from(anycu_platform::create_workspace_provider()),
        );
        let target = TargetId::DesktopWindow {
            app_id: "dyn.exe".into(),
            pid: 42,
            window_id: 99,
        };

        // 1) Wait until "Done" appears (polls through 2 "Running" frames).
        let DaemonResponse::Observed(obs) = engine
            .dispatch(DaemonRequest::Observe {
                target: target.clone(),
                mode: ObservationMode::Tree,
                view: ObservationView::Compact,
                filter: Some("Done".into()),
                rect: None,
                disable_diff: true,
                offset: 0,
                limit: 50,
                fast_jpeg: false,
                include_ocr: None,
                som: false,
                include_offscreen: None,
                wait_for_ms: Some(1500),
                wait_gone: false,
            })
            .await
        else {
            panic!("expected Observed");
        };
        assert_eq!(obs.wait_matched, Some(true));
        assert!(obs.snapshot_id.is_some());
        let txt = obs.observation.unwrap().tree_text;
        assert!(txt.starts_with("- Text \"Done\""), "expected flat line, got {txt:?}");

        // 2) Wait until "Running" is gone (already gone).
        let DaemonResponse::Observed(obs_gone) = engine
            .dispatch(DaemonRequest::Observe {
                target: target.clone(),
                mode: ObservationMode::Tree,
                view: ObservationView::Compact,
                filter: Some("Running".into()),
                rect: None,
                disable_diff: true,
                offset: 0,
                limit: 50,
                fast_jpeg: false,
                include_ocr: None,
                som: false,
                include_offscreen: None,
                wait_for_ms: Some(500),
                wait_gone: true,
            })
            .await
        else {
            panic!("expected Observed");
        };
        assert_eq!(obs_gone.wait_matched, Some(true));

        // 3) Wait for text that never appears -> wait_matched: Some(false).
        let DaemonResponse::Observed(obs_to) = engine
            .dispatch(DaemonRequest::Observe {
                target,
                mode: ObservationMode::Tree,
                view: ObservationView::Compact,
                filter: Some("NeverExists".into()),
                rect: None,
                disable_diff: true,
                offset: 0,
                limit: 50,
                fast_jpeg: false,
                include_ocr: None,
                som: false,
                include_offscreen: None,
                wait_for_ms: Some(100),
                wait_gone: false,
            })
            .await
        else {
            panic!("expected Observed");
        };
        assert_eq!(obs_to.wait_matched, Some(false));
    }
}
