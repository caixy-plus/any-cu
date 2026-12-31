use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anycu_core::{ScriptMeta, ScriptReceipt, sanitize_inline_image_base64};
use async_trait::async_trait;
use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt, Function, Object, Value,
    prelude::{Async, Func, Rest},
};
use serde_json::json;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

const MAX_CONSOLE_BYTES: usize = 1024 * 1024;
const MAX_RECEIPTS: usize = 128;
const MAX_IMAGES: usize = 16;

#[derive(Debug, Error)]
pub enum ScriptError {
    #[error("JS runtime error: {0}")]
    Runtime(String),
    #[error("script timed out after {0} ms (kernel reset)")]
    Timeout(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptScope {
    Persistent,
    Cell,
}

impl ScriptScope {
    pub fn from_opt(raw: Option<&str>) -> Self {
        match raw {
            Some("cell") => Self::Cell,
            _ => Self::Persistent,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Persistent => "persistent",
            Self::Cell => "cell",
        }
    }
}

#[async_trait]
pub trait ScriptHost: Send + Sync {
    async fn call(
        &self,
        method: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String>;
}

#[derive(Default)]
struct ExecutionCapture {
    console: String,
    receipts: Vec<ScriptReceipt>,
    omitted_steps: usize,
    images_png_base64: Vec<String>,
}

impl ExecutionCapture {
    fn clear(&mut self) {
        self.console.clear();
        self.receipts.clear();
        self.omitted_steps = 0;
        self.images_png_base64.clear();
    }

    fn push_log(&mut self, level: &str, msg: &str) {
        if self.console.len() >= MAX_CONSOLE_BYTES {
            return;
        }
        let line = if level == "log" {
            format!("{msg}\n")
        } else {
            format!("[{level}] {msg}\n")
        };
        let remaining = MAX_CONSOLE_BYTES - self.console.len();
        if line.len() <= remaining {
            self.console.push_str(&line);
        } else {
            let mut end = 0;
            for (idx, ch) in line.char_indices() {
                let next = idx + ch.len_utf8();
                if next > remaining {
                    break;
                }
                end = next;
            }
            self.console.push_str(&line[..end]);
        }
    }

    fn push_receipt(&mut self, receipt: ScriptReceipt) {
        if self.receipts.len() < MAX_RECEIPTS {
            self.receipts.push(receipt);
        } else {
            self.omitted_steps += 1;
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScriptRunOutput {
    pub ok: bool,
    pub console: String,
    pub value: serde_json::Value,
    pub images_png_base64: Vec<String>,
    pub meta: ScriptMeta,
    pub error: Option<String>,
}

const SDK_BOOTSTRAP_JS: &str = r#"
if (!globalThis.__anycu_sdk_installed) {
  globalThis.__anycu_sdk_installed = true;
  const invoke = async (method, args) => {
    const raw = await globalThis.__anycu_invoke(method, JSON.stringify(args ?? {}));
    return JSON.parse(raw);
  };
  const act = async (method, args) => {
    const r = await invoke(method, args);
    if (!args?.observe_after || !(r.ok || r.data?.delivered || r.data?.delivery_unknown)) return r;
    const stable = args.settle === "stable";
    const target = args.target;
    const settle = await invoke("wait_settled", { target, settle: args.settle,
      min_quiet_ms: stable ? 120 : 28, timeout_ms: args.timeout_ms ?? (stable ? 1500 : 220) });
    const obs = await invoke("observe", {
      target, mode: "tree", disable_diff: stable,
      limit: stable ? 180 : 100, include_offscreen: false
    });
    if (
      method === "click" &&
      r.ok &&
      !r.verified &&
      r.data?.pending !== true &&
      (settle?.changed || settle?.visual_changed || settle?.ax_changed || obs?.observation?.diff?.unchanged === false)
    ) {
      r.verified = true;
      r.delivery_note = r.delivery_note
        ? `${r.delivery_note}; confirmed by post-action settle/observe change`
        : "confirmed by post-action settle/observe change";
    }
    r.after_observe = { snapshot_id: obs.snapshot_id, observation: obs.observation,
      tree_space: obs.tree_space, settle, error: obs.message };
    return r;
  };
  const matchStr = (hay, needle) => {
    if (!needle) return true;
    if (hay == null) return false;
    return String(hay).toLowerCase().includes(String(needle).toLowerCase());
  };
  const walkTree = (roots, query, out) => {
    for (const node of roots ?? []) {
      if (!node) continue;
      const q = query ?? {};
      const roleOk = matchStr(node.role, q.role);
      const nameOk = matchStr(node.name, q.name ?? q.label);
      const valOk = matchStr(node.value, q.value);
      const idOk = matchStr(node.identifier, q.identifier);
      const phOk = matchStr(node.placeholder, q.placeholder);
      const containsOk = !q.contains || [
        node.role,
        node.name,
        node.value,
        node.description,
        node.identifier,
        node.placeholder,
      ].some((f) => matchStr(f, q.contains));
      if (roleOk && nameOk && valOk && idOk && phOk && containsOk) {
        out.push({
          ref_id: node.ref_id,
          role: node.role,
          name: node.name ?? null,
          value: node.value ?? null,
          bounds: node.bounds ?? null,
          enabled: Boolean(node.enabled),
          checked: node.checked ?? null,
          actions: Array.isArray(node.actions) ? node.actions : [],
        });
        if (q.limit && out.length >= q.limit) return;
      }
      if (Array.isArray(node.children) && node.children.length > 0) {
        walkTree(node.children, q, out);
        if (q.limit && out.length >= q.limit) return;
      }
    }
  };
  globalThis.anycu = {
    listTargets: (opts) => invoke("list_targets", opts ?? {}),
    launchApp: (app_id, opts) => {
      if (app_id && typeof app_id === "object" && !Array.isArray(app_id)) {
        const resolvedId = app_id.app_id ?? app_id.appId ?? app_id.app;
        return invoke("launch_app", { ...app_id, ...(resolvedId ? { app_id: resolvedId } : {}) });
      }
      return invoke("launch_app", { app_id, ...(opts ?? {}) });
    },
    observe: (target, opts) => {
      if (target && typeof target === "object" && "target" in target && opts === undefined) {
        return invoke("observe", target);
      }
      return invoke("observe", { target, ...(opts ?? {}) });
    },
    click: (args) => act(args?.checked == null ? "click" : "check", args),
    check: (args) => act("check", args),
    typeText: (args) => act("type_text", args),
    setValue: (args) => act("set_value", args),
    paste: (args) => act("paste", args),
    pressKey: (args) => act("press_key", args),
    scroll: (args) => act("scroll", args),
    select: (args) => invoke("select", args),
    drag: (args) => invoke("drag", args),
    browserTab: (args) => invoke("browser_tab", args),
    browserEval: (args) => invoke("browser_eval", args),
    workspace: (args) => invoke("workspace", args),
    mobile: (args) => invoke("mobile", args),
    serviceInfo: () => invoke("service_info", {}),
    isScreenLocked: () => invoke("is_screen_locked", {}),
    sleep: (ms) => globalThis.__anycu_sleep(Math.max(0, Math.floor(Number(ms) || 0))),
    findNodes: (obs, query = {}) => {
      const out = [];
      const roots = obs?.tree?.roots ?? obs?.roots ?? [];
      walkTree(roots, query, out);
      return out;
    },
    waitFor: async (target, query = {}, opts = {}) => {
      const rawTimeout = Number(opts.timeout_ms ?? 10000);
      const timeoutMs = Number.isFinite(rawTimeout) && rawTimeout >= 0 ? rawTimeout : 10000;
      const rawInterval = Number(opts.interval_ms ?? 250);
      const intervalMs = Math.max(50, Number.isFinite(rawInterval) ? rawInterval : 250);
      const mode = opts.mode ?? "tree";
      const started = Date.now();
      while (true) {
        const obs = await invoke("observe", { target, mode, disable_diff: true });
        const matches = globalThis.anycu.findNodes(obs, query);
        if (matches.length > 0) {
          return {
            ok: true,
            snapshot_id: obs.snapshot_id ?? null,
            screen_locked: Boolean(obs.screen_locked),
            node: matches[0],
            matches,
            obs,
          };
        }
        if (Date.now() - started >= timeoutMs) {
          return { ok: false, error: "waitFor timed out", matches: [], obs };
        }
        await globalThis.anycu.sleep(intervalMs);
      }
    },
    waitUntilUnlocked: async (opts = {}) => {
      const rawTimeout = Number(opts.timeout_ms ?? 25000);
      const timeoutMs =
        Number.isFinite(rawTimeout) && rawTimeout >= 0
          ? Math.min(44000, rawTimeout)
          : 25000;
      const rawInterval = Number(opts.interval_ms ?? 1000);
      const intervalMs = Math.max(100, Number.isFinite(rawInterval) ? rawInterval : 1000);
      const started = Date.now();
      while (true) {
        const status = await invoke("is_screen_locked", {});
        const waitedMs = Date.now() - started;
        if (status && status.ok !== false && !status.screen_locked) {
          return { ok: true, unlocked: true, waited_ms: waitedMs };
        }
        if (waitedMs >= timeoutMs) {
          return { ok: false, unlocked: false, waited_ms: waitedMs };
        }
        await globalThis.anycu.sleep(intervalMs);
      }
    },
    showImage: (input) => {
      const raw = typeof input === "string"
        ? input
        : (input && typeof input === "object" ? (input.image_png_base64 || input.data || "") : "");
      return globalThis.__anycu_show_image(String(raw ?? ""));
    },
    waitSettled: (target, opts = {}) => invoke("wait_settled", { target, ...(opts ?? {}) }),
    savePlaybook: (name, spec = {}) => invoke("save_playbook", { ...(spec ?? {}), name }),
    batch: async (target, steps = [], opts = {}) => {
      const settle = opts?.settle !== false;
      const stable = opts?.settle === "stable";
      const minQuietMs = Number(opts?.min_quiet_ms ?? (stable ? 120 : 28));
      const timeoutMs = Number(opts?.timeout_ms ?? (stable ? 1500 : 450));
      const list = Array.isArray(steps) ? steps : [];
      const results = [];
      const started = Date.now();
      const mapStep = (step) => {
        if (!step || typeof step !== "object") return null;
        if ("sleep" in step) return { kind: "sleep", ms: Number(step.sleep ?? 0) };
        const pairs = [
          ["click", "click"],
          ["check", "check"],
          ["type_text", "type_text"],
          ["typeText", "type_text"],
          ["set_value", "set_value"],
          ["setValue", "set_value"],
          ["paste", "paste"],
          ["press_key", "press_key"],
          ["pressKey", "press_key"],
          ["scroll", "scroll"],
          ["select", "select"],
          ["drag", "drag"],
          ["mobile", "mobile"],
          ["observe", "observe"],
          ["wait_settled", "wait_settled"],
          ["waitSettled", "wait_settled"],
        ];
        for (const [k, m] of pairs) {
          if (k in step) {
            const p = step[k];
            const payload = p && typeof p === "object" ? { ...p } : {};
            return { kind: "invoke", method: m, payload };
          }
        }
        const m = step.op ?? step.action;
        if (m) {
          const payload = { ...step };
          delete payload.op;
          delete payload.action;
          return { kind: "invoke", method: m, payload };
        }
        return null;
      };
      const isOk = (r) => r && r.ok !== false && r.resp !== "error";
      const isRecoverable = (r) => {
        const c = r?.code ?? r?.error_code;
        return c === "stale_snapshot" || c === "target_not_found";
      };
      for (let i = 0; i < list.length; i++) {
        const mapped = mapStep(list[i]);
        if (!mapped) {
          return {
            ok: false,
            failed_step: i,
            reason: "invalid batch step specification",
            step: list[i],
            results,
            elapsed_ms: Date.now() - started,
          };
        }
        if (mapped.kind === "sleep") {
          await globalThis.anycu.sleep(mapped.ms);
          results.push({ step: i, method: "sleep", ok: true, elapsed_ms: mapped.ms });
          continue;
        }
        const payload = { target, ...mapped.payload };
        if (mapped.method === "mobile" && payload.device_id == null && target?.device_id != null) {
          payload.device_id = target.device_id;
        }
        if (mapped.method === "click" && payload.checked != null) mapped.method = "check";
        let res = await invoke(mapped.method, payload);
        let latestObs = null;
        // Never attach a previous tree's eN to a new snapshot. Check owns its own retries.
        if (!isOk(res) && isRecoverable(res) && mapped.method !== "check" &&
            !payload.snapshot_id && !payload.ref && !payload.ref_id && !payload.locator && !res.data?.delivered) {
          latestObs = await invoke("observe", { target, mode: "full", fast_jpeg: true, disable_diff: true });
          res = await invoke(mapped.method, payload);
        }
        if (!isOk(res)) {
          if (!latestObs) {
            latestObs = await invoke("observe", { target, mode: "full", fast_jpeg: true, som: true, disable_diff: true });
          }
          return {
            ok: false,
            failed_step: i,
            reason: res?.message ?? res?.delivery_note ?? res?.error ?? res?.code ?? "step failed",
            step: list[i],
            receipt: res,
            results,
            latest_observation: latestObs,
            elapsed_ms: Date.now() - started,
          };
        }
        results.push({ step: i, method: mapped.method, ok: true, result: res });
        if (settle && i < list.length - 1 && mapped.method !== "wait_settled" && mapped.method !== "observe") {
          const wait = await invoke("wait_settled", { target: payload.target, settle: opts?.settle, min_quiet_ms: minQuietMs, timeout_ms: timeoutMs });
          if (stable && !wait.settled) {
            return { ok: false, failed_step: i, reason: "interface did not settle", settle: wait, results, elapsed_ms: Date.now() - started };
          }
        }
      }
      return { ok: true, steps_completed: list.length, results, elapsed_ms: Date.now() - started };
    },
    runPlaybook: async (name, params = {}, opts = {}) => {
      const loaded = await invoke("load_playbook", { name, params: params ?? {} });
      if (!loaded || loaded.ok === false || !loaded.playbook) {
        return { ok: false, playbook: name, error: loaded?.error ?? "failed to load playbook" };
      }
      const pb = loaded.playbook;
      const res = await globalThis.anycu.batch(pb.target, pb.steps, {
        settle: opts?.settle ?? pb.settle ?? true,
        ...(opts ?? {}),
      });
      if (!res.ok) {
        return { ...res, playbook: name, broken_step: res.failed_step };
      }
      return { ...res, playbook: name };
    },
    help: () => [
      "anycu QuickJS SDK:",
      "- await anycu.listTargets({ running_only?: true }) // returns { apps, targets }",
      "- await anycu.launchApp(app_id, { isolated? }) | await anycu.launchApp({ app_id, isolated? })",
      "- await anycu.workspace({ sub_action: 'list'|'create'|'launch'|'stop', ... })",
      "- await anycu.mobile({ sub_action: 'list_devices'|'connect'|'launch_emulator'|'link_window'|'launch_app'|'swipe'|'press_button'|'batch'|..., device_id?, ... })",
      "- await anycu.observe(target, { mode?: 'tree'|'image'|'full', view?: 'compact'|'interactive', filter?, rect?, disable_diff?, fast_jpeg?, include_ocr?, som? }) | await anycu.observe({ target, ... })",
      "- await anycu.click({ target, ref_id|ref, snapshot_id } | { target, x, y, screenshot_id, channel_pref? } | { target, selector | role | name })",
      "- await anycu.check({target, role:'checkbox', name, checked:true}) // AX; verify r.verified, r.data.checked. Actions: observe_after:true, settle:'stable', timeout_ms:1500",
      "- await anycu.typeText({ target, text, ref_id?, snapshot_id?, clear?, submit? })",
      "- await anycu.setValue({ target, ref_id, snapshot_id, value, autosubmit? })",
      "- await anycu.paste({ target, text, format?: 'text'|'md'|'html'|'files', ref_id?, snapshot_id?, x?, y?, screenshot_id? })",
      "- await anycu.pressKey({ target, keys })",
      "- await anycu.scroll({ target, direction?: 'up'|'down'|'left'|'right', page?, dx?, dy?, x?, y?, screenshot_id?, ref_id?, snapshot_id?, channel_pref? }) // direction:'up' or page:+1 or dy:-px scrolls UP; direction:'down' or page:-1 or dy:+px scrolls DOWN",
      "- await anycu.select({ target, ref_id, snapshot_id, value })",
      "- await anycu.drag({ target, from, to, screenshot_id, steps?, channel_pref? }) // (x, y, screenshot_id) uses direct image pixels; anyCu auto-maps scaling & crop offsets",
      "- await anycu.browserTab({ sub_action: 'open'|'attach'|'goto'|'back'|'forward'|'reload'|'close'|'wait_for'|'handle_dialog'|'upload_file'|'set_download_behavior'|'cdp', ... }) // open/attach accept profile: 'isolated' (default, no prompt) | 'native' (main Chrome)",
      "- await anycu.browserEval({ target, code })",
      "- browserTab open/attach: use res.target. goto/reload: wait_for_settle:true, timeout_ms:10000; inspect res.data.settled and res.data.timed_out.",
      "- await anycu.waitSettled(target, { min_quiet_ms?: 28, timeout_ms?: 450 })",
      "- await anycu.batch(target, steps, { settle?: true })",
      "- await anycu.savePlaybook(name, { target, steps, settle?, description? }) / await anycu.runPlaybook(name, params?, opts?)",
      "- await anycu.sleep(ms)",
      "- anycu.findNodes(obs, { role?, name?, label?, value?, identifier?, placeholder?, contains?, limit? })",
      "- await anycu.waitFor(target, query, { timeout_ms?, interval_ms?, mode? })",
      "- await anycu.isScreenLocked() / await anycu.waitUntilUnlocked({ timeout_ms?, interval_ms? })",
      "- anycu.showImage(base64OrObservation)"
    ].join("\n")
  };
  Object.assign(globalThis.anycu, {
    list_targets: globalThis.anycu.listTargets,
    launch_app: globalThis.anycu.launchApp,
    type_text: globalThis.anycu.typeText,
    set_value: globalThis.anycu.setValue,
    press_key: globalThis.anycu.pressKey,
    browser_tab: globalThis.anycu.browserTab,
    browser_eval: globalThis.anycu.browserEval,
    service_info: globalThis.anycu.serviceInfo,
    is_screen_locked: globalThis.anycu.isScreenLocked,
    find_nodes: globalThis.anycu.findNodes,
    wait_for: globalThis.anycu.waitFor,
    wait_until_unlocked: globalThis.anycu.waitUntilUnlocked,
    show_image: globalThis.anycu.showImage,
    wait_settled: globalThis.anycu.waitSettled,
  });
}
"#;

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Rewrites top-level statement `const`/`let` declarations into `var` for `ScriptScope::Persistent`
/// so multi-turn REPL calls can safely re-assign top-level scratch variables without `redeclaration`
/// errors, while preserving block-scoped `{ const ... }` and loop headers `for (const ...)`.
fn rewrite_top_level_lexical_to_var(code: &str) -> String {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut stmt_start = true;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < len {
        let ch = bytes[i];
        if in_line_comment {
            if ch == b'\n' {
                in_line_comment = false;
                if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                    stmt_start = true;
                }
            }
            let ch_len = code[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&code[i..i + ch_len]);
            i += ch_len;
            continue;
        }
        if in_block_comment {
            if ch == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                in_block_comment = false;
                out.push_str("*/");
                i += 2;
            } else {
                let ch_len = code[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&code[i..i + ch_len]);
                i += ch_len;
            }
            continue;
        }
        if in_single || in_double || in_backtick {
            if ch == b'\\' && i + 1 < len {
                let next_len = code[i + 1..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&code[i..i + 1 + next_len]);
                i += 1 + next_len;
                continue;
            }
            if (in_single && ch == b'\'')
                || (in_double && ch == b'"')
                || (in_backtick && ch == b'`')
            {
                in_single = false;
                in_double = false;
                in_backtick = false;
            }
            let ch_len = code[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&code[i..i + ch_len]);
            i += ch_len;
            continue;
        }

        if ch == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            in_line_comment = true;
            out.push_str("//");
            i += 2;
            continue;
        }
        if ch == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            in_block_comment = true;
            out.push_str("/*");
            i += 2;
            continue;
        }
        if ch == b'\'' {
            in_single = true;
            stmt_start = false;
            out.push('\'');
            i += 1;
            continue;
        }
        if ch == b'"' {
            in_double = true;
            stmt_start = false;
            out.push('"');
            i += 1;
            continue;
        }
        if ch == b'`' {
            in_backtick = true;
            stmt_start = false;
            out.push('`');
            i += 1;
            continue;
        }

        if ch.is_ascii_whitespace() {
            if ch == b'\n' && brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                stmt_start = true;
            }
            out.push(ch as char);
            i += 1;
            continue;
        }

        if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 && stmt_start {
            let matched_kw = if code[i..].starts_with("const")
                && (i + 5 >= len || !is_ident_continue(bytes[i + 5]))
            {
                Some(5usize)
            } else if code[i..].starts_with("let")
                && (i + 3 >= len || !is_ident_continue(bytes[i + 3]))
            {
                Some(3usize)
            } else {
                None
            };
            if let Some(kw_len) = matched_kw {
                let mut lookahead = i + kw_len;
                while lookahead < len && bytes[lookahead].is_ascii_whitespace() {
                    lookahead += 1;
                }
                if lookahead < len
                    && (is_ident_continue(bytes[lookahead])
                        || bytes[lookahead] == b'{'
                        || bytes[lookahead] == b'[')
                {
                    out.push_str("var");
                    i += kw_len;
                    stmt_start = false;
                    continue;
                }
            }
        }

        match ch {
            b'{' => {
                brace_depth += 1;
                stmt_start = false;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                stmt_start = brace_depth == 0 && paren_depth == 0 && bracket_depth == 0;
            }
            b'(' => {
                paren_depth += 1;
                stmt_start = false;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                stmt_start = false;
            }
            b'[' => {
                bracket_depth += 1;
                stmt_start = false;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                stmt_start = false;
            }
            b';' => {
                stmt_start = brace_depth == 0 && paren_depth == 0 && bracket_depth == 0;
            }
            _ => {
                stmt_start = false;
            }
        }

        let ch_len = code[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&code[i..i + ch_len]);
        i += ch_len;
    }

    out
}

enum KernelCommand {
    Run {
        code: String,
        scope: ScriptScope,
        timeout_ms: Option<u64>,
        reply: oneshot::Sender<ScriptRunOutput>,
    },
    Reset {
        reply: oneshot::Sender<Result<(), ScriptError>>,
    },
}

/// Thread-safe (`Send + Sync`) handle to an isolated QuickJS persistent execution actor.
pub struct ScriptKernel {
    tx: mpsc::UnboundedSender<KernelCommand>,
}

impl ScriptKernel {
    pub async fn new(host: Arc<dyn ScriptHost>) -> Result<Self, ScriptError> {
        let (tx, mut rx) = mpsc::unbounded_channel::<KernelCommand>();
        let (init_tx, init_rx) = oneshot::channel::<Result<(), ScriptError>>();

        std::thread::Builder::new()
            .name("anycu-quickjs".into())
            .spawn(move || {
                let tokio_rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = init_tx.send(Err(ScriptError::Runtime(e.to_string())));
                        return;
                    }
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(&tokio_rt, async move {
                    let mut inner = match InnerKernel::new(host).await {
                        Ok(k) => {
                            let _ = init_tx.send(Ok(()));
                            k
                        }
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    };

                    while let Some(cmd) = rx.recv().await {
                        match cmd {
                            KernelCommand::Run {
                                code,
                                scope,
                                timeout_ms,
                                reply,
                            } => {
                                let out = inner.run(&code, scope, timeout_ms).await;
                                let _ = reply.send(out);
                            }
                            KernelCommand::Reset { reply } => {
                                let res = inner.reset().await;
                                let _ = reply.send(res);
                            }
                        }
                    }
                });
            })
            .map_err(|e| ScriptError::Runtime(e.to_string()))?;

        init_rx
            .await
            .map_err(|_| ScriptError::Runtime("QuickJS actor exited during init".into()))??;

        Ok(Self { tx })
    }

    pub async fn reset(&mut self) -> Result<(), ScriptError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(KernelCommand::Reset { reply: tx })
            .map_err(|_| ScriptError::Runtime("QuickJS actor stopped".into()))?;
        rx.await
            .map_err(|_| ScriptError::Runtime("QuickJS actor dropped reply".into()))?
    }

    pub async fn run(
        &mut self,
        code: &str,
        scope: ScriptScope,
        timeout_ms: Option<u64>,
    ) -> ScriptRunOutput {
        let (tx, rx) = oneshot::channel();
        if self
            .tx
            .send(KernelCommand::Run {
                code: code.to_string(),
                scope,
                timeout_ms,
                reply: tx,
            })
            .is_err()
        {
            return ScriptRunOutput {
                ok: false,
                console: String::new(),
                value: serde_json::Value::Null,
                images_png_base64: Vec::new(),
                meta: ScriptMeta {
                    receipts: Vec::new(),
                    omitted_steps: 0,
                    scope: scope.as_str().to_string(),
                },
                error: Some("QuickJS actor stopped".into()),
            };
        }

        match rx.await {
            Ok(out) => out,
            Err(_) => ScriptRunOutput {
                ok: false,
                console: String::new(),
                value: serde_json::Value::Null,
                images_png_base64: Vec::new(),
                meta: ScriptMeta {
                    receipts: Vec::new(),
                    omitted_steps: 0,
                    scope: scope.as_str().to_string(),
                },
                error: Some("QuickJS actor dropped reply".into()),
            },
        }
    }
}

struct InnerKernel {
    host: Arc<dyn ScriptHost>,
    rt: AsyncRuntime,
    ctx: AsyncContext,
    capture: Arc<Mutex<ExecutionCapture>>,
}

impl InnerKernel {
    async fn new(host: Arc<dyn ScriptHost>) -> Result<Self, ScriptError> {
        let rt = AsyncRuntime::new().map_err(|e| ScriptError::Runtime(e.to_string()))?;
        rt.set_memory_limit(64 * 1024 * 1024).await;
        let ctx = AsyncContext::full(&rt)
            .await
            .map_err(|e| ScriptError::Runtime(e.to_string()))?;
        let capture = Arc::new(Mutex::new(ExecutionCapture::default()));
        let kernel = Self {
            host,
            rt,
            ctx,
            capture,
        };
        kernel.install_bindings().await?;
        Ok(kernel)
    }

    async fn reset(&mut self) -> Result<(), ScriptError> {
        self.rt.set_interrupt_handler(None).await;
        let rt = AsyncRuntime::new().map_err(|e| ScriptError::Runtime(e.to_string()))?;
        rt.set_memory_limit(64 * 1024 * 1024).await;
        let ctx = AsyncContext::full(&rt)
            .await
            .map_err(|e| ScriptError::Runtime(e.to_string()))?;
        self.rt = rt;
        self.ctx = ctx;
        self.capture.lock().unwrap().clear();
        self.install_bindings().await?;
        Ok(())
    }

    async fn install_bindings(&self) -> Result<(), ScriptError> {
        let host = self.host.clone();
        let capture_log = self.capture.clone();
        let capture_warn = self.capture.clone();
        let capture_err = self.capture.clone();
        let capture_img = self.capture.clone();
        let capture_invoke = self.capture.clone();

        let inner: rquickjs::Result<()> = self
            .ctx
            .async_with(async |ctx| {
                let globals = ctx.globals();

                let log_fn = Func::from(move |args: Rest<Value<'_>>| -> rquickjs::Result<()> {
                    let msg = format_js_args(&args.0);
                    capture_log.lock().unwrap().push_log("log", &msg);
                    Ok(())
                });
                let warn_fn = Func::from(move |args: Rest<Value<'_>>| -> rquickjs::Result<()> {
                    let msg = format_js_args(&args.0);
                    capture_warn.lock().unwrap().push_log("warn", &msg);
                    Ok(())
                });
                let err_fn = Func::from(move |args: Rest<Value<'_>>| -> rquickjs::Result<()> {
                    let msg = format_js_args(&args.0);
                    capture_err.lock().unwrap().push_log("error", &msg);
                    Ok(())
                });

                let console_obj = Object::new(ctx.clone())?;
                console_obj.set("log", log_fn)?;
                console_obj.set("warn", warn_fn)?;
                console_obj.set("error", err_fn)?;
                globals.set("console", console_obj)?;

                let show_img = Func::from(move |b64: String| -> rquickjs::Result<()> {
                    let mut cap = capture_img.lock().unwrap();
                    if cap.images_png_base64.len() < MAX_IMAGES
                        && let Some((clean, _mime)) = sanitize_inline_image_base64(&b64)
                    {
                        cap.images_png_base64.push(clean);
                    }
                    Ok(())
                });
                globals.set("__anycu_show_image", show_img)?;

                let invoke = Function::new(
                    ctx.clone(),
                    Async(move |method: String, args_json: String| {
                        let host = host.clone();
                        let cap = capture_invoke.clone();
                        async move {
                            let parsed: serde_json::Value = serde_json::from_str(&args_json)
                                .unwrap_or(serde_json::Value::Object(Default::default()));
                            let target_label = parsed
                                .get("target")
                                .and_then(|t| {
                                    t.get("app_id")
                                        .or_else(|| t.get("tab_id"))
                                        .or_else(|| t.get("workspace_id"))
                                        .or_else(|| t.get("device_id"))
                                })
                                .or_else(|| parsed.get("device_id"))
                                .and_then(|v| v.as_str())
                                .map(ToString::to_string);
                            let t0 = Instant::now();
                            let res = host.call(&method, parsed).await;
                            let elapsed = t0.elapsed().as_millis() as u64;

                            match res {
                                Ok(val) => {
                                    let is_resp_error =
                                        val.get("resp").and_then(|v| v.as_str()) == Some("error");
                                    let ok = if is_resp_error {
                                        false
                                    } else {
                                        val.get("ok").and_then(|v| v.as_bool()).unwrap_or(true)
                                    };
                                    let verified = val.get("verified").and_then(|v| v.as_bool());
                                    let verified = if ok {
                                        verified
                                    } else {
                                        verified.or(Some(false))
                                    };
                                    let error = if ok {
                                        None
                                    } else {
                                        val.get("message")
                                            .or_else(|| val.get("delivery_note"))
                                            .or_else(|| val.get("error"))
                                            .and_then(|v| v.as_str())
                                            .map(ToString::to_string)
                                    };
                                    cap.lock().unwrap().push_receipt(ScriptReceipt {
                                        method,
                                        target: target_label,
                                        elapsed_ms: elapsed,
                                        ok,
                                        verified,
                                        error,
                                    });
                                    rquickjs::Result::Ok(
                                        serde_json::to_string(&val).unwrap_or("null".into()),
                                    )
                                }
                                Err(err_msg) => {
                                    cap.lock().unwrap().push_receipt(ScriptReceipt {
                                        method,
                                        target: target_label,
                                        elapsed_ms: elapsed,
                                        ok: false,
                                        verified: Some(false),
                                        error: Some(err_msg.clone()),
                                    });
                                    rquickjs::Result::Ok(
                                        json!({ "ok": false, "error": err_msg }).to_string(),
                                    )
                                }
                            }
                        }
                    }),
                )?;
                globals.set("__anycu_invoke", invoke)?;

                let sleep_fn = Function::new(
                    ctx.clone(),
                    Async(|ms: u64| async move {
                        let clamped = ms.min(45_000);
                        tokio::time::sleep(Duration::from_millis(clamped)).await;
                        rquickjs::Result::Ok(())
                    }),
                )?;
                globals.set("__anycu_sleep", sleep_fn)?;

                ctx.eval::<(), _>(SDK_BOOTSTRAP_JS)?;
                rquickjs::Result::Ok(())
            })
            .await
            .map_err(|e| ScriptError::Runtime(e.to_string()))?;

        inner.map_err(|e| ScriptError::Runtime(e.to_string()))
    }

    async fn run(
        &mut self,
        code: &str,
        scope: ScriptScope,
        timeout_ms: Option<u64>,
    ) -> ScriptRunOutput {
        self.capture.lock().unwrap().clear();
        let budget_ms = timeout_ms.unwrap_or(30_000).clamp(1, 45_000);
        let budget = Duration::from_millis(budget_ms);
        let start = Instant::now();

        self.rt
            .set_interrupt_handler(Some(Box::new(move || start.elapsed() >= budget)))
            .await;

        let wrapped = match scope {
            ScriptScope::Cell => format!("(async () => {{\n{code}\n}})()"),
            ScriptScope::Persistent => rewrite_top_level_lexical_to_var(code),
        };

        let eval_fut = self.ctx.async_with(async |ctx| {
            let val: Value<'_> = match scope {
                ScriptScope::Cell => {
                    let promise: rquickjs::Promise<'_> =
                        ctx.eval(wrapped).catch(&ctx).map_err(|e| format!("{e}"))?;
                    promise
                        .into_future::<Value<'_>>()
                        .await
                        .catch(&ctx)
                        .map_err(|e| format!("{e}"))?
                }
                ScriptScope::Persistent => {
                    let promise_res = ctx.eval_promise(wrapped).catch(&ctx).map_err(|e| format!("{e}"));
                    match promise_res {
                        Ok(promise) => {
                            let wrapper = promise
                                .into_future::<Value<'_>>()
                                .await
                                .catch(&ctx)
                                .map_err(|e| format!("{e}"))?;
                            let inner = wrapper
                                .as_object()
                                .and_then(|obj| obj.get::<_, Value<'_>>("value").ok())
                                .unwrap_or(wrapper);
                            if let Some(inner_promise) = inner.as_promise().cloned() {
                                inner_promise
                                    .into_future::<Value<'_>>()
                                    .await
                                    .catch(&ctx)
                                    .map_err(|e| format!("{e}"))?
                            } else {
                                inner
                            }
                        }
                        Err(err) if err.contains("return not in a function") => {
                            let iife = format!("(async () => {{\n{code}\n}})()");
                            let promise: rquickjs::Promise<'_> =
                                ctx.eval(iife).catch(&ctx).map_err(|e| format!("{e}"))?;
                            promise
                                .into_future::<Value<'_>>()
                                .await
                                .catch(&ctx)
                                .map_err(|e| format!("{e}"))?
                        }
                        Err(err) => return Err(err),
                    }
                }
            };

            if val.is_undefined() {
                Ok(serde_json::Value::Null)
            } else {
                let json_str = ctx
                    .json_stringify(&val)
                    .catch(&ctx)
                    .map_err(|e| format!("{e}"))?;
                match json_str {
                    Some(s) => {
                        let rust_s = s.to_string().map_err(|e| format!("{e}"))?;
                        Ok(serde_json::from_str(&rust_s).unwrap_or(serde_json::Value::String(rust_s)))
                    }
                    None => Ok(serde_json::Value::Null),
                }
            }
        });

        let timed = tokio::time::timeout(budget + Duration::from_millis(150), eval_fut).await;
        self.rt.set_interrupt_handler(None).await;

        let (ok, value, error) = match timed {
            Err(_) => {
                let _ = self.reset().await;
                (
                    false,
                    serde_json::Value::Null,
                    Some(ScriptError::Timeout(budget_ms).to_string()),
                )
            }
            Ok(Err(e)) => (false, serde_json::Value::Null, Some(format!("Async context error: {e}"))),
            Ok(Ok(Err(js_err))) => {
                if start.elapsed() >= budget {
                    let _ = self.reset().await;
                    (
                        false,
                        serde_json::Value::Null,
                        Some(ScriptError::Timeout(budget_ms).to_string()),
                    )
                } else {
                    (false, serde_json::Value::Null, Some(js_err))
                }
            }
            Ok(Ok(Ok(v))) => (true, v, None),
        };

        let cap = self.capture.lock().unwrap();
        ScriptRunOutput {
            ok,
            console: cap.console.clone(),
            value,
            images_png_base64: cap.images_png_base64.clone(),
            meta: ScriptMeta {
                receipts: cap.receipts.clone(),
                omitted_steps: cap.omitted_steps,
                scope: scope.as_str().to_string(),
            },
            error,
        }
    }
}

fn format_js_args<'js>(args: &[Value<'js>]) -> String {
    args.iter()
        .map(|v| {
            if let Some(s) = v.as_string() {
                s.to_string().unwrap_or_else(|_| "<string>".into())
            } else if let Some(b) = v.as_bool() {
                b.to_string()
            } else if let Some(i) = v.as_int() {
                i.to_string()
            } else if let Some(f) = v.as_float() {
                f.to_string()
            } else if v.is_null() {
                "null".into()
            } else if v.is_undefined() {
                "undefined".into()
            } else if let Some(ctx_val) = v.ctx().json_stringify(v).ok().flatten() {
                ctx_val.to_string().unwrap_or_else(|_| "[object]".into())
            } else {
                "[object]".into()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockHost;

    #[async_trait]
    impl ScriptHost for MockHost {
        async fn call(
            &self,
            method: &str,
            args: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            Ok(json!({
                "ok": true,
                "verified": true,
                "method": method,
                "echo": args
            }))
        }
    }

    #[tokio::test]
    async fn persistent_and_cell_scopes_with_receipts() {
        let mut kernel = ScriptKernel::new(Arc::new(MockHost)).await.unwrap();

        let r1 = kernel
            .run(
                "var count = 10; const res = await anycu.click({ ref: 'e1' }); console.log('clicked', res.ok);",
                ScriptScope::Persistent,
                None,
            )
            .await;
        assert!(r1.ok, "err: {:?}", r1.error);
        assert!(r1.console.contains("clicked true"));
        assert_eq!(r1.meta.receipts.len(), 1);
        assert_eq!(r1.meta.receipts[0].method, "click");

        let r2 = kernel
            .run(
                "const local = count + 5; return { local };",
                ScriptScope::Cell,
                None,
            )
            .await;
        assert!(r2.ok, "err: {:?}", r2.error);
        assert_eq!(r2.value, json!({ "local": 15 }));

        kernel.reset().await.unwrap();
        let r3 = kernel
            .run("return typeof count;", ScriptScope::Cell, None)
            .await;
        assert!(r3.ok);
        assert_eq!(r3.value, json!("undefined"));
    }

    #[tokio::test]
    async fn infinite_loop_triggers_timeout_and_resets() {
        let mut kernel = ScriptKernel::new(Arc::new(MockHost)).await.unwrap();
        let res = kernel
            .run("while (true) {}", ScriptScope::Cell, Some(60))
            .await;
        assert!(!res.ok);
        assert!(res.error.unwrap_or_default().contains("timed out"));

        let after = kernel.run("return 1 + 2;", ScriptScope::Cell, None).await;
        assert!(after.ok);
        assert_eq!(after.value, json!(3));
    }

    #[tokio::test]
    async fn wait_for_find_nodes_and_wait_until_unlocked_work_in_single_turn() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct PollingHost {
            lock_polls: AtomicUsize,
            obs_polls: AtomicUsize,
        }

        #[async_trait]
        impl ScriptHost for PollingHost {
            async fn call(
                &self,
                method: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                match method {
                    "is_screen_locked" => {
                        let n = self.lock_polls.fetch_add(1, Ordering::Relaxed);
                        Ok(json!({ "ok": true, "screen_locked": n == 0 }))
                    }
                    "observe" => {
                        let n = self.obs_polls.fetch_add(1, Ordering::Relaxed);
                        let nodes = if n == 0 {
                            json!([])
                        } else {
                            json!([{
                                "ref_id": "e4",
                                "role": "AXButton",
                                "name": "Export",
                                "value": null,
                                "bounds": { "x": 10.0, "y": 20.0, "width": 50.0, "height": 22.0 },
                                "enabled": true,
                                "actions": ["AXPress"],
                                "children": []
                            }])
                        };
                        Ok(json!({
                            "snapshot_id": "snap_live",
                            "screen_locked": false,
                            "tree": { "title": "App", "url": null, "roots": nodes }
                        }))
                    }
                    _ => Ok(json!({ "ok": true, "verified": true })),
                }
            }
        }

        let host = Arc::new(PollingHost {
            lock_polls: AtomicUsize::new(0),
            obs_polls: AtomicUsize::new(0),
        });
        let mut kernel = ScriptKernel::new(host).await.unwrap();
        let out = kernel
            .run(
                r#"
                const unlocked = await anycu.waitUntilUnlocked({ timeout_ms: 2000, interval_ms: 100 });
                await anycu.sleep(15);
                const found = await anycu.waitFor(
                  { kind: 'desktop_window', app_id: 'com.example.App', pid: 1, window_id: 2 },
                  { role: 'AXButton', name: 'Export' },
                  { timeout_ms: 2000, interval_ms: 50 }
                );
                return { unlocked: unlocked.unlocked, ref_id: found.node.ref_id, snap: found.snapshot_id };
                "#,
                ScriptScope::Cell,
                Some(5000),
            )
            .await;
        assert!(out.ok, "err: {:?}", out.error);
        assert_eq!(out.value["unlocked"], json!(true));
        assert_eq!(out.value["ref_id"], json!("e4"));
        assert_eq!(out.value["snap"], json!("snap_live"));
    }

    #[tokio::test]
    async fn batch_and_playbook_execute_multi_step_flow_and_circuit_break_on_missing_step() {
        use anycu_core::{
            PlaybookSpec, load_playbook_from, save_playbook_to, substitute_playbook_params,
        };
        use std::collections::HashMap;
        use std::sync::Mutex as StdMutex;

        struct BatchMockHost {
            playbook_dir: std::path::PathBuf,
            calls: StdMutex<Vec<(String, serde_json::Value)>>,
        }

        #[async_trait]
        impl ScriptHost for BatchMockHost {
            async fn call(
                &self,
                method: &str,
                args: serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((method.to_string(), args.clone()));
                match method {
                    "save_playbook" => {
                        let spec: PlaybookSpec =
                            serde_json::from_value(args).map_err(|e| e.to_string())?;
                        let path = save_playbook_to(&self.playbook_dir, &spec)?;
                        Ok(json!({ "ok": true, "path": path.to_string_lossy() }))
                    }
                    "load_playbook" => {
                        let name = args.get("name").and_then(|v| v.as_str()).unwrap();
                        let mut pb = load_playbook_from(&self.playbook_dir, name)?;
                        if let Some(map) = args.get("params").and_then(|v| v.as_object()) {
                            let hm: HashMap<String, String> = map
                                .iter()
                                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                                .collect();
                            pb.target = substitute_playbook_params(&pb.target, &hm);
                            pb.steps = pb
                                .steps
                                .iter()
                                .map(|s| substitute_playbook_params(s, &hm))
                                .collect();
                        }
                        Ok(json!({ "ok": true, "playbook": pb }))
                    }
                    "wait_settled" => Ok(json!({
                        "ok": true,
                        "settled": true,
                        "changed": true,
                        "elapsed_ms": 28
                    })),
                    "observe" => Ok(json!({
                        "resp": "observed",
                        "snapshot_id": "snap_reobs",
                        "tree": { "title": "WeChat", "url": null, "roots": [] }
                    })),
                    "click" => {
                        let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        if name == "MissingButton" {
                            Ok(json!({
                                "resp": "error",
                                "code": "target_not_found",
                                "message": "MissingButton not found"
                            }))
                        } else {
                            Ok(json!({ "resp": "action", "ok": true, "verified": true }))
                        }
                    }
                    _ => Ok(json!({ "resp": "action", "ok": true, "verified": true })),
                }
            }
        }

        let tmp_dir = std::env::temp_dir().join(format!(
            "anycu-pb-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let host = Arc::new(BatchMockHost {
            playbook_dir: tmp_dir.clone(),
            calls: StdMutex::new(Vec::new()),
        });
        let mut kernel = ScriptKernel::new(host.clone()).await.unwrap();

        let out = kernel
            .run(
                r#"
                const target = { kind: 'desktop_window', app_id: 'com.tencent.xinWeChat', pid: 10, window_id: 20 };
                await anycu.savePlaybook('send_note', {
                  target,
                  settle: true,
                  steps: [
                    { click: { name: '{{contact}}' } },
                    { type_text: { name: 'Input', text: '{{msg}}', submit: true } }
                  ]
                });
                const okRun = await anycu.runPlaybook('send_note', { contact: '文件传输助手', msg: 'ping' });
                const failRun = await anycu.batch(target, [
                  { click: { name: 'Discover' } },
                  { click: { name: 'MissingButton' } },
                  { click: { name: 'ShouldNeverRun' } }
                ]);
                return { okRun, failRun };
                "#,
                ScriptScope::Cell,
                Some(5000),
            )
            .await;

        let _ = std::fs::remove_dir_all(&tmp_dir);
        assert!(out.ok, "script err: {:?}", out.error);
        assert_eq!(out.value["okRun"]["ok"], json!(true));
        assert_eq!(out.value["okRun"]["playbook"], json!("send_note"));
        assert_eq!(out.value["okRun"]["steps_completed"], json!(2));

        assert_eq!(out.value["failRun"]["ok"], json!(false));
        assert_eq!(out.value["failRun"]["failed_step"], json!(1));
        assert_eq!(
            out.value["failRun"]["latest_observation"]["snapshot_id"],
            json!("snap_reobs")
        );

        let calls = host.calls.lock().unwrap();
        // Verify parameter substitution arrived intact and circuit breaker stopped before step 2.
        assert!(
            calls.iter().any(|(m, a)| m == "click" && a["name"] == "文件传输助手"),
            "playbook should substitute {{{{contact}}}}"
        );
        assert!(
            calls.iter().any(|(m, _)| m == "wait_settled"),
            "batch should wait_settled automatically between steps"
        );
        assert!(
            !calls.iter().any(|(m, a)| m == "click" && a["name"] == "ShouldNeverRun"),
            "circuit breaker must stop after failed step 1"
        );
    }

    #[tokio::test]
    async fn persistent_scope_rewrites_top_level_const_let_and_launch_app_accepts_object() {
        struct CaptureHost {
            calls: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
        }
        #[async_trait]
        impl ScriptHost for CaptureHost {
            async fn call(
                &self,
                method: &str,
                args: serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((method.to_string(), args.clone()));
                Ok(json!({ "ok": true, "method": method, "args": args }))
            }
        }

        let host = Arc::new(CaptureHost {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let mut kernel = ScriptKernel::new(host.clone()).await.unwrap();

        // Two consecutive persistent cells declaring `const x` and `let y` must not collide.
        let r1 = kernel
            .run(
                r#"
                const x = 1;
                let y = "hello";
                for (const k of [1, 2]) { const inner = k; }
                { const inner = 99; }
                const l1 = await anycu.launchApp({ app_id: "/Applications/wpsoffice.app", isolated: false });
                const l2 = await anycu.launchApp("com.example.App");
                const o1 = await anycu.observe({ target: { kind: "desktop_window", app_id: "x", pid: 1, window_id: 2 }, mode: "tree" });
                ({ x, y, l1_id: l1.args.app_id, l2_id: l2.args.app_id, o1_mode: o1.args.mode, help: anycu.help() });
                "#,
                ScriptScope::Persistent,
                None,
            )
            .await;
        assert!(r1.ok, "err: {:?}", r1.error);
        assert_eq!(r1.value["l1_id"], json!("/Applications/wpsoffice.app"));
        assert_eq!(r1.value["l2_id"], json!("com.example.App"));
        assert_eq!(r1.value["o1_mode"], json!("tree"));
        let help = r1.value["help"].as_str().unwrap_or("");
        assert!(help.contains("launchApp"));
        assert!(help.contains("workspace"));
        assert!(help.contains("{ apps, targets }"));

        let r2 = kernel
            .run(
                r#"
                const x = 2;
                let y = "world";
                ({ x, y });
                "#,
                ScriptScope::Persistent,
                None,
            )
            .await;
        assert!(r2.ok, "redeclaration should not occur: {:?}", r2.error);
        assert_eq!(r2.value, json!({ "x": 2, "y": "world" }));

        let rewritten = rewrite_top_level_lexical_to_var(
            "const msg = 'const x = 1;';\nfunction f() { const z = 3; return z; }\nlet arr = [1];",
        );
        assert!(rewritten.starts_with("var msg = 'const x = 1;';"));
        assert!(rewritten.contains("const z = 3;"));
        assert!(rewritten.contains("var arr = [1];"));
    }

    #[tokio::test]
    async fn show_image_strips_data_uri_prefix_and_accepts_observe_object() {
        struct NoopHost;
        #[async_trait]
        impl ScriptHost for NoopHost {
            async fn call(&self, _method: &str, _args: serde_json::Value) -> Result<serde_json::Value, String> {
                Ok(json!({ "ok": true }))
            }
        }

        let mut kernel = ScriptKernel::new(Arc::new(NoopHost)).await.unwrap();
        let out = kernel
            .run(
                r#"
                anycu.showImage('data:image/jpeg;base64,/9j/4AAQSkZJ');
                anycu.showImage({ image_png_base64: 'iVBORw0KGgo=' });
                anycu.showImage('截图失败');
                anycu.showImage('not-an-image');
                anycu.showImage('AAAAAAAA');
                anycu.showImage('   ');
                "#,
                ScriptScope::Cell,
                None,
            )
            .await;

        assert!(out.ok, "err: {:?}", out.error);
        assert_eq!(out.images_png_base64, vec!["/9j/4AAQSkZJ", "iVBORw0KGgo="]);
    }

    #[tokio::test]
    async fn error_response_marks_receipt_not_ok_with_error_message() {
        struct ErrorRespHost;
        #[async_trait]
        impl ScriptHost for ErrorRespHost {
            async fn call(
                &self,
                method: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                if method == "click" {
                    Ok(json!({
                        "resp": "error",
                        "code": "stale_snapshot",
                        "message": "stale or unknown screenshot_id: img_1",
                    }))
                } else {
                    Err("coordinate locator requires a fresh screenshot_id".into())
                }
            }
        }

        let mut kernel = ScriptKernel::new(Arc::new(ErrorRespHost)).await.unwrap();
        let out = kernel
            .run(
                r#"
                const c = await anycu.click({ target: { kind: 'desktop_window', app_id: 'a', pid: 1, window_id: 2 }, x: 10, y: 10, screenshot_id: 'img_1' });
                const s = await anycu.scroll({ target: { kind: 'desktop_window', app_id: 'a', pid: 1, window_id: 2 }, x: 10, y: 10 });
                return { c, s };
                "#,
                ScriptScope::Cell,
                None,
            )
            .await;

        assert!(out.ok, "err: {:?}", out.error);
        assert_eq!(out.meta.receipts.len(), 2);
        assert!(!out.meta.receipts[0].ok);
        assert_eq!(out.meta.receipts[0].verified, Some(false));
        assert_eq!(
            out.meta.receipts[0].error.as_deref(),
            Some("stale or unknown screenshot_id: img_1")
        );
        assert!(!out.meta.receipts[1].ok);
        assert_eq!(
            out.meta.receipts[1].error.as_deref(),
            Some("coordinate locator requires a fresh screenshot_id")
        );
    }

    #[tokio::test]
    async fn persistent_scope_supports_top_level_return_and_snake_case_aliases() {
        struct AliasHost;
        #[async_trait]
        impl ScriptHost for AliasHost {
            async fn call(
                &self,
                method: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                if method == "list_targets" {
                    Ok(json!({ "ok": true, "targets": [{ "id": "t1" }] }))
                } else {
                    Ok(json!({ "ok": true, "method": method }))
                }
            }
        }

        let mut kernel = ScriptKernel::new(Arc::new(AliasHost)).await.unwrap();
        let out = kernel
            .run(
                r#"
                const res = await anycu.list_targets({ running_only: true });
                return res.targets.length;
                "#,
                ScriptScope::Persistent,
                None,
            )
            .await;

        assert!(out.ok, "err: {:?}", out.error);
        assert_eq!(out.value, json!(1));
        assert_eq!(out.meta.receipts.len(), 1);
        assert_eq!(out.meta.receipts[0].method, "list_targets");
    }

    #[test]
    fn push_log_caps_multibyte_cjk_at_max_console_bytes() {
        let mut cap = ExecutionCapture::default();
        let chunk = "中文日志测试".repeat(200);
        for _ in 0..500 {
            cap.push_log("log", &chunk);
        }
        assert!(cap.console.len() <= MAX_CONSOLE_BYTES);

        // Exact UTF-8 boundary: leave 2 bytes remaining and push 3-byte CJK chars.
        cap.clear();
        cap.console = "a".repeat(MAX_CONSOLE_BYTES - 2);
        cap.push_log("log", "中文");
        assert_eq!(cap.console.len(), MAX_CONSOLE_BYTES - 2);
    }

    #[tokio::test]
    async fn wait_for_nan_and_delivery_unknown_and_workspace_target_receipt() {
        struct EdgeHost;
        #[async_trait]
        impl ScriptHost for EdgeHost {
            async fn call(
                &self,
                method: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                match method {
                    "observe" => Ok(json!({
                        "snapshot_id": "snap_edge",
                        "screen_locked": false,
                        "tree": { "title": "Edge", "url": null, "roots": [] },
                        "observation": { "tree_text": "" }
                    })),
                    "is_screen_locked" => Ok(json!({ "ok": true, "screen_locked": true })),
                    "wait_settled" => Ok(json!({ "ok": true, "settled": true })),
                    "click" => Ok(json!({
                        "ok": false,
                        "verified": false,
                        "data": { "delivery_unknown": true }
                    })),
                    _ => Ok(json!({ "ok": true })),
                }
            }
        }

        let mut kernel = ScriptKernel::new(Arc::new(EdgeHost)).await.unwrap();
        let out = kernel
            .run(
                r#"
                const origNow = Date.now;
                let t = 0;
                Date.now = () => {
                  const v = t;
                  t += 400000;
                  return v;
                };
                try {
                  const wf = await anycu.waitFor(
                    { kind: 'workspace_window', workspace_id: 'ws_demo', window_id: 7 },
                    { name: 'Never' },
                    { timeout_ms: NaN, interval_ms: NaN }
                  );
                  const wu = await anycu.waitUntilUnlocked({ timeout_ms: NaN, interval_ms: NaN });
                  const clickRes = await anycu.click({
                    target: { kind: 'workspace_window', workspace_id: 'ws_demo', window_id: 7 },
                    observe_after: true
                  });
                  return { wf_ok: wf.ok, wu_ok: wu.ok, has_after: Boolean(clickRes.after_observe) };
                } finally {
                  Date.now = origNow;
                }
                "#,
                ScriptScope::Cell,
                Some(5000),
            )
            .await;

        assert!(out.ok, "err: {:?}", out.error);
        assert_eq!(out.value["wf_ok"], json!(false));
        assert_eq!(out.value["wu_ok"], json!(false));
        assert_eq!(out.value["has_after"], json!(true));
        assert!(
            out.meta.receipts.iter().any(|r| r.method == "click" && r.target.as_deref() == Some("ws_demo")),
            "expected workspace_id target label in receipt: {:?}",
            out.meta.receipts
        );
    }

    #[tokio::test]
    async fn wait_until_unlocked_clamps_timeout_within_script_budget() {
        struct LockedHost;
        #[async_trait]
        impl ScriptHost for LockedHost {
            async fn call(
                &self,
                method: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                match method {
                    "is_screen_locked" => Ok(json!({ "ok": true, "screen_locked": true })),
                    _ => Ok(json!({ "ok": true })),
                }
            }
        }

        let mut kernel = ScriptKernel::new(Arc::new(LockedHost)).await.unwrap();
        let out = kernel
            .run(
                r#"
                const origNow = Date.now;
                const origSleep = anycu.sleep;
                let t = 0;
                Date.now = () => {
                  const v = t;
                  t += 1000;
                  return v;
                };
                anycu.sleep = async () => {};
                try {
                  const defRes = await anycu.waitUntilUnlocked({ interval_ms: 100 });
                  t = 0;
                  const hugeRes = await anycu.waitUntilUnlocked({ timeout_ms: 300000, interval_ms: 100 });
                  return { defRes, hugeRes };
                } finally {
                  Date.now = origNow;
                  anycu.sleep = origSleep;
                }
                "#,
                ScriptScope::Cell,
                Some(5000),
            )
            .await;

        assert!(out.ok, "err: {:?}", out.error);
        let def_waited = out.value["defRes"]["waited_ms"].as_u64().unwrap();
        let huge_waited = out.value["hugeRes"]["waited_ms"].as_u64().unwrap();
        assert_eq!(out.value["defRes"]["ok"], json!(false));
        assert_eq!(out.value["hugeRes"]["ok"], json!(false));
        assert!(def_waited <= 25_000, "default wait exceeded 25s: {def_waited}");
        assert!(huge_waited <= 44_000, "clamped wait exceeded 44s: {huge_waited}");
    }

    #[tokio::test]
    async fn mobile_sdk_batch_and_channel_pref_pass_through() {
        use std::sync::Mutex as StdMutex;

        struct MobileSdkHost {
            calls: StdMutex<Vec<(String, serde_json::Value)>>,
        }

        #[async_trait]
        impl ScriptHost for MobileSdkHost {
            async fn call(
                &self,
                method: &str,
                args: serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((method.to_string(), args.clone()));
                Ok(json!({ "ok": true, "verified": true, "method": method, "args": args }))
            }
        }

        let host = Arc::new(MobileSdkHost {
            calls: StdMutex::new(Vec::new()),
        });
        let mut kernel = ScriptKernel::new(host.clone()).await.unwrap();
        let out = kernel
            .run(
                r#"
                const mob = { kind: 'mobile_device', device_id: 'emulator-5554', platform: 'android' };
                const m1 = await anycu.mobile({ sub_action: 'launch_app', device_id: 'emulator-5554', package_name: 'com.android.settings' });
                const s1 = await anycu.scroll({ target: mob, direction: 'down', x: 540, y: 1200, screenshot_id: 'img_1', channel_pref: 'bg_msg' });
                const d1 = await anycu.drag({ target: mob, from: { x: 200, y: 800 }, to: { x: 200, y: 300 }, screenshot_id: 'img_1', channel_pref: 'bg_msg' });
                const b1 = await anycu.batch(mob, [
                  { mobile: { sub_action: 'press_button', button: 'home' } },
                  { click: { x: 100, y: 200, screenshot_id: 'img_1', channel_pref: 'bg_msg' } }
                ], { settle: false });
                return {
                  m1_ok: m1.ok,
                  s_pref: s1.args.channel_pref,
                  d_pref: d1.args.channel_pref,
                  b1_steps: b1.steps_completed,
                  help_has_mobile: anycu.help().includes('anycu.mobile')
                };
                "#,
                ScriptScope::Cell,
                Some(5000),
            )
            .await;

        assert!(out.ok, "script err: {:?}", out.error);
        assert_eq!(out.value["m1_ok"], json!(true));
        assert_eq!(out.value["s_pref"], json!("bg_msg"));
        assert_eq!(out.value["d_pref"], json!("bg_msg"));
        assert_eq!(out.value["b1_steps"], json!(2));
        assert_eq!(out.value["help_has_mobile"], json!(true));

        let calls = host.calls.lock().unwrap();
        let batch_mobile = calls
            .iter()
            .find(|(m, a)| m == "mobile" && a["sub_action"] == "press_button")
            .expect("expected mobile press_button from batch");
        assert_eq!(batch_mobile.1["device_id"], json!("emulator-5554"));
        assert_eq!(batch_mobile.1["button"], json!("home"));

        assert!(
            out.meta
                .receipts
                .iter()
                .any(|r| r.method == "mobile" && r.target.as_deref() == Some("emulator-5554")),
            "expected mobile device_id in ScriptReceipt: {:?}",
            out.meta.receipts
        );
    }
}
