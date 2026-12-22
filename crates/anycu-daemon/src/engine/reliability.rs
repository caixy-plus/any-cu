use super::*;
use anycu_core::{MouseButton, SnapshotId, UiNode};
use tokio::time::{sleep, timeout, timeout_at};

pub(super) struct Toggle {
    pub(super) node: UiNode,
    snapshot: SnapshotId,
}

// Prune on use, never by a background timer. The macOS backend key binds the
// AX path and element fingerprint. Names and AX identifiers can repeat in lists.
type ToggleKey = (u32, u64, String);
pub(super) type PendingToggles = HashMap<ToggleKey, (Instant, Option<bool>)>;

fn unavailable(message: &str) -> DaemonResponse {
    DaemonResponse::Error {
        code: ActionErrorCode::TargetNotFound,
        message: message.into(),
        missing_permission: None,
        suggested_action: Some("re_observe".into()),
    }
}

impl AnyCuEngine {
    /// Called under the action lock. Resolve before consulting location-only anchor caches.
    #[allow(clippy::result_large_err)]
    pub(super) async fn ground_toggle(
        &self,
        req: &ActionRequest,
        checked: Option<bool>,
    ) -> Result<Option<Toggle>, DaemonResponse> {
        let ActionRequest::Click {
            target: target @ TargetId::DesktopWindow { pid, window_id, .. },
            locator,
            button,
            count,
            ..
        } = req
        else {
            return if checked.is_some() {
                Err(unavailable(
                    "check requires a desktop AX checkbox or switch",
                ))
            } else {
                Ok(None)
            };
        };
        let check = checked.is_some();
        if check && matches!(locator, TargetLocator::Coords { .. }) {
            return Err(unavailable("check needs a ref or an exact control name"));
        }
        if check
            && let TargetLocator::Semantic {
                name, label, css, ..
            } = locator
        {
            if css.is_some()
                || name
                    .as_ref()
                    .or(label.as_ref())
                    .is_none_or(|s| s.trim().is_empty())
            {
                return Err(unavailable("check needs an exact control name"));
            }
            // Internal observation grounds check even on a cold session. Never recurse into
            // handle_observe: it takes this same target lock.
            let data = self
                .desktop
                .observe_window(*pid, *window_id, ObservationMode::Tree, None, false)
                .await
                .map_err(|e| match e {
                    PlatformError::PermissionRequired(kind) => DaemonResponse::Error {
                        code: ActionErrorCode::PermissionRequired,
                        message: e.to_string(),
                        missing_permission: Some(kind),
                        suggested_action: Some("grant_permission".into()),
                    },
                    _ => unavailable(&e.to_string()),
                })?;
            let tree = data
                .tree
                .ok_or_else(|| unavailable("AX tree unavailable"))?;
            let bounds = self.desktop.window_bounds(*window_id);
            self.snapshots
                .lock()
                .await
                .insert_snapshot_with_bounds(target.clone(), tree, bounds);
        }
        let snapshots = self.snapshots.lock().await;
        let (record, node) = match locator {
            TargetLocator::Ref {
                snapshot_id,
                ref_id,
            } => {
                let Ok(pair) = snapshots.resolve_ref(snapshot_id, target, ref_id) else {
                    // Preserve standard stale/mismatch errors for ordinary clicks.
                    if !check {
                        return Ok(None);
                    }
                    return Err(DaemonResponse::Error {
                        code: ActionErrorCode::StaleSnapshot,
                        message: "stale or mismatched toggle ref".into(),
                        missing_permission: None,
                        suggested_action: Some("re_observe".into()),
                    });
                };
                pair
            }
            TargetLocator::Semantic {
                role,
                name,
                label,
                placeholder,
                css,
            } => {
                let Some(record) = snapshots.latest_snapshot(target) else {
                    return if check {
                        Err(unavailable("no fresh AX snapshot"))
                    } else {
                        Ok(None)
                    };
                };
                let matches = find_nodes(
                    &record.tree,
                    &NodeQuery {
                        role: role.clone(),
                        name: name.clone().or_else(|| label.clone()),
                        contains: placeholder.clone().or_else(|| css.clone()),
                        limit: Some(2),
                        ..Default::default()
                    },
                );
                let first = matches
                    .first()
                    .and_then(|m| record.tree.find_by_ref(&m.ref_id));
                if !check && first.is_none_or(|n| !n.is_toggle()) {
                    return Ok(None);
                }
                if matches.len() != 1 {
                    return Err(unavailable("expected one unique toggle"));
                }
                (record, first.ok_or_else(|| unavailable("toggle missing"))?)
            }
            TargetLocator::Coords { .. } => return Ok(None),
        };
        if !node.is_toggle() || !node.role.starts_with("AX") {
            return if check {
                Err(unavailable("expected AXCheckBox or AXSwitch"))
            } else {
                Ok(None)
            };
        }
        if node.backend_key.is_none() {
            return Err(unavailable("toggle has no AX path"));
        }
        if *button != MouseButton::Left || *count != 1 {
            return Err(unavailable("AX toggle refs require a single left click"));
        }
        Ok(Some(Toggle {
            node: node.clone(),
            snapshot: record.id.clone(),
        }))
    }

    async fn read_same_toggle(&self, pid: u32, window: u64, node: &UiNode) -> Option<UiNode> {
        let path = node.backend_key.as_deref()?;
        let live = timeout(
            Duration::from_millis(350),
            self.desktop.read_toggle(pid, window, path),
        )
        .await
        .ok()??;
        (live.role == node.role
            && live.backend_key == node.backend_key
            && live.name == node.name
            && live.identifier == node.identifier)
            .then_some(live)
    }

    async fn can_deliver_toggle(
        &self,
        req: &ActionRequest,
        toggle: &Toggle,
        live: &UiNode,
        pixel: bool,
    ) -> bool {
        let ActionRequest::Click {
            target: target @ TargetId::DesktopWindow { window_id, .. },
            ..
        } = req
        else {
            return false;
        };
        if !live.enabled
            || self.is_paused()
            || !matches!(
                self.policy.lock().await.evaluate(req),
                PolicyDecision::Allow
            )
            || self
                .snapshots
                .lock()
                .await
                .verify_snapshot(&toggle.snapshot, target)
                .is_err()
        {
            return false;
        }
        !pixel
            || (!self.desktop.is_screen_locked()
                && valid_center(live.bounds, self.desktop.window_bounds(*window_id)))
    }

    pub(super) async fn execute_toggle(
        &self,
        req: &ActionRequest,
        pid: u32,
        window: u64,
        toggle: &Toggle,
        checked: Option<bool>,
    ) -> (ActionReceipt, bool) {
        let reject = |note| {
            (
                ActionReceipt::failure(ChannelKind::Ax, 0, ActionErrorCode::TargetNotFound, note),
                false,
            )
        };
        let Some(before) = self.read_same_toggle(pid, window, &toggle.node).await else {
            return reject("AX toggle changed or unavailable; re-observe");
        };
        let Some(identity) = before.backend_key.as_deref().filter(|s| !s.is_empty()) else {
            return reject("missing AX control identity");
        };
        let key = (pid, window, identity.to_owned());
        {
            let mut pending = self
                .pending_toggles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
            if let Some((_, goal)) = pending.get(&key) {
                if goal.is_none() || *goal != before.checked {
                    let (mut r, _) = reject("prior toggle event still unconfirmed; re-observe");
                    r.data =
                        Some(json!({"pending":true,"delivered":false,"checked":before.checked}));
                    return (r, false);
                }
                pending.remove(&key);
            }
        }
        if checked.is_some() && before.checked == checked {
            let mut receipt = ActionReceipt::success(ChannelKind::Ax, 0, true);
            receipt.data =
                Some(json!({"delivered":false, "checked":checked, "already_satisfied":true}));
            return (receipt, false);
        }
        if checked.is_some() && before.checked.is_none() {
            return reject("unknown or mixed checked state; no event sent");
        }
        let goal = checked.or_else(|| before.checked.map(|b| !b));
        let mut request = req.clone();
        let auto = matches!(
            req,
            ActionRequest::Click {
                channel_pref: ActionChannelPreference::Auto,
                ..
            }
        );
        let pixel = matches!(
            req,
            ActionRequest::Click {
                channel_pref: ActionChannelPreference::BgMsg | ActionChannelPreference::Skylight,
                ..
            }
        );
        if !self.can_deliver_toggle(req, toggle, &before, pixel).await {
            return reject("toggle disabled, stale, blocked or unsafe to click");
        }
        // Reserve before awaiting OS delivery: a cancelled script must not let a
        // second request re-send an event which may still be in the OS queue.
        self.pending_toggles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), (Instant::now(), goal));
        let mut receipt = self.desktop.deliver_toggle(&request, &before, false).await;
        let mut delivered = receipt.ok;
        let mut retried = false;
        let mut final_state = None;
        loop {
            // A backend may confirm synchronous execution, or only acknowledge enqueueing.
            // In particular, a successful macOS AXPress is acceptance-only. No amount
            // of polling proves that a queued action will never run.
            let pending = receipt.ok && !receipt.verified;
            receipt.verified = false;
            let unsupported =
                receipt.error_code == Some(ActionErrorCode::BackgroundDeliveryUnsupported);
            if (!receipt.ok && !unsupported) || goal.is_none() {
                break;
            }
            // Demand consecutive readings of the requested value. Focus, luma and a
            // successful AXPress are not evidence. Lost identity cancels the retry.
            let mut previous = before.checked;
            let mut unchanged = true;
            let mut last = None;
            for delay in [35, 55, 85, 130, 170, 225, 250, 250] {
                if !unsupported {
                    sleep(Duration::from_millis(delay)).await;
                }
                let Some(live) = self.read_same_toggle(pid, window, &before).await else {
                    final_state = None;
                    unchanged = false;
                    break;
                };
                final_state = live.checked;
                unchanged &=
                    live.checked == before.checked && live.enabled && live.bounds == before.bounds;
                if live.checked == goal && previous == goal {
                    receipt.verified = true;
                    receipt.ok = true;
                    break;
                }
                previous = live.checked;
                last = Some(live);
                if unsupported {
                    break;
                }
            }
            if receipt.verified
                || pending
                || !unchanged
                || !auto
                || retried
                || receipt.channel != ChannelKind::Ax
            {
                break;
            }
            let Some(live) = last else { break };
            if !self.can_deliver_toggle(req, toggle, &live, true).await {
                break;
            }
            if let ActionRequest::Click { channel_pref, .. } = &mut request {
                *channel_pref = ActionChannelPreference::BgMsg;
            }
            retried = true;
            receipt = self.desktop.deliver_toggle(&request, &live, true).await;
            delivered |= receipt.ok;
        }
        let unresolved = !receipt.verified
            && (delivered || receipt.error_code == Some(ActionErrorCode::InternalError));
        if !unresolved {
            self.pending_toggles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
        }
        if !receipt.verified {
            if checked.is_some() {
                receipt.ok = false;
            }
            receipt.suggested_action = Some("re_observe".into());
            receipt.delivery_note.get_or_insert_with(|| {
                "toggle effect not verified; inspect before retrying".into()
            });
        }
        receipt.data = Some(json!({
            "delivered":delivered, "before_checked":before.checked, "checked":final_state,
            "expected_checked":goal, "fallback":retried, "pending":unresolved,
        }));
        (receipt, retried)
    }

    /// On-demand only. Require a continuous quiet interval in every available signal.
    pub(super) async fn wait_stable(
        &self,
        pid: u32,
        window: u64,
        quiet_ms: u64,
        timeout_ms: u64,
    ) -> (ActionReceipt, Option<bool>) {
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_millis(timeout_ms.min(10_000));
        let quiet = Duration::from_millis(quiet_ms);
        let mut last_change = start;
        let mut last_tree = None;
        let mut last_frame = None;
        let mut ax_changed = false;
        let mut visual_changed = false;
        let mut settled = false;
        let mut samples = 0;
        while tokio::time::Instant::now() < deadline && !self.is_paused() {
            let sample = async {
                tokio::join!(
                    self.desktop
                        .observe_window(pid, window, ObservationMode::Tree, None, false),
                    self.desktop.sample_window_luma_signature(window)
                )
            };
            let Ok((data, frame)) = timeout_at(deadline, sample).await else {
                break;
            };
            let tree = data
                .ok()
                .and_then(|d| d.tree)
                .filter(|t| !t.roots.is_empty());
            if tree.is_none() && frame.is_none() {
                break;
            }
            let now = tokio::time::Instant::now();
            let ax = last_tree
                .as_ref()
                .zip(tree.as_ref())
                .is_some_and(|(a, b)| a != b);
            let visual = last_frame
                .as_ref()
                .zip(frame.as_ref())
                .is_some_and(|(a, b)| diff_dirty_roi(a, b, 6).is_some());
            if ax
                || visual
                || tree.is_some() != last_tree.is_some()
                || frame.is_some() != last_frame.is_some()
            {
                last_change = now;
            }
            ax_changed |= ax;
            visual_changed |= visual;
            last_tree = tree;
            last_frame = frame;
            samples += 1;
            let guard = if ax_changed || visual_changed {
                quiet
            } else {
                quiet * 3
            };
            if samples >= 2 && now < deadline && now.duration_since(last_change) >= guard {
                settled = true;
                break;
            }
            tokio::time::sleep_until((now + Duration::from_millis(50)).min(deadline)).await;
        }
        let mut r =
            ActionReceipt::success(ChannelKind::Ax, start.elapsed().as_millis() as u64, settled);
        r.data = Some(json!({
            "settled":settled, "changed":ax_changed || visual_changed,
            "ax_changed":ax_changed, "visual_changed":visual_changed,
            "timed_out":!settled && tokio::time::Instant::now() >= deadline,
            "samples":samples, "elapsed_ms":r.elapsed_ms
        }));
        (r, last_frame.map(|_| visual_changed))
    }
}

fn valid_center(bounds: Option<Rect>, window: Option<Rect>) -> bool {
    bounds
        .zip(window)
        .is_some_and(|(b, w)| b.width >= 4. && b.height >= 4. && w.contains(b.center()))
}
