pub mod anchor_cache;
pub mod permissions;
pub mod playbook;
pub mod policy;
pub mod protocol;
pub mod snapshot;
pub mod som;
pub mod tree;
pub mod types;
pub mod vision_hash;

pub use anchor_cache::{AnchorCache, AnchorKey, CachedAnchor, MAX_PATCH_HAMMING_DISTANCE};
pub use permissions::{
    PermissionHandoffAction, PermissionHandoffFlow, PermissionKind, PermissionReminderTracker,
    PermissionStatus, SystemPermissionsReport,
};
pub use playbook::{
    PlaybookSpec, default_playbooks_dir, load_playbook_from, save_playbook_to,
    substitute_playbook_params,
};
pub use policy::{AppPolicyStore, PermissionRule, PolicyDecision};
pub use protocol::{
    ActionChannelPreference, ActionErrorCode, ActionReceipt, ActionRequest, BrowserTabAction,
    DaemonEvent, DaemonRequest, DaemonResponse, HudEvent, HudStateKind, MobileAction,
    MobileBatchStep, MouseButton, ObserveResult, PasteFormat, PreviewFrame, ScriptMeta,
    ScriptReceipt, TargetLocator, WorkspaceAction, normalize_scroll_axes,
    sanitize_inline_image_base64,
};
pub use snapshot::{
    CapturedRegion, SnapshotError, SnapshotStore, rebase_point_for_window_move,
    rebase_rect_for_window_move,
};
pub use som::render_som_annotated_jpeg;
pub use tree::{
    NodeMatch, NodeQuery, ObservationOutput, RenderTreeOptions, TreeDiff, UiNode, UiTree,
    diff_trees, find_nodes, render_tree, render_tree_lines, render_tree_lines_with_options,
    render_tree_with_options,
};
pub use types::{
    AppInfo, ChannelKind, EmulatorKind, LinkedEmulatorWindow, MobileDeviceInfo, MobileDeviceType,
    MobileEnvironmentStatus, MobilePlatform, ObservationMode, ObservationView,
    OfflineEmulatorProfile, Point, Rect, ScreenshotId, SnapshotId, TargetId, TargetSummary,
    WindowInfo,
};
pub use vision_hash::{
    GridSignature, compute_grid_signature, diff_dirty_roi, diff_dirty_roi_with_ratio,
    hamming_distance_64, patch_signature_8x8,
};
