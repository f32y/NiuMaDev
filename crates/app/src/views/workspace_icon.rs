//! Reusable workspace folder icon with unified bottom-right corner badge for temporary or pinned
//! workspace state built on `nmd_ui::BadgedIcon`.

use gpui::{App, Hsla, IntoElement, Pixels, RenderOnce, SharedString, Window, px};
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{BadgedIcon, CornerBadge, Icon, IconCorner, IconName};

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Corner badge state displayed at the bottom-right corner of a [`WorkspaceIcon`].
///
/// Temporary and pinned workspace states are mutually exclusive; if legacy data has both flags
/// set, `Temporary` takes precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceIconBadge {
    Temporary,
    Pinned,
}

/// Workspace folder icon (`Folder` / `FolderOpen`) with an optional bottom-right corner badge
/// (`Clock` for temporary workspaces, `Pin` for pinned workspaces).
#[derive(IntoElement)]
pub(crate) struct WorkspaceIcon {
    open: bool,
    badge: Option<WorkspaceIconBadge>,
    size: Pixels,
    color: Option<Hsla>,
    group_hover_color: Option<(SharedString, Hsla)>,
    cutout_bg: Option<Hsla>,
    cutout_group_hover_bg: Option<(SharedString, Hsla)>,
    badge_debug_selector: Option<DebugSelectorFn>,
}

impl WorkspaceIcon {
    pub fn new(temporary: bool, pinned: bool) -> Self {
        let badge = if temporary {
            Some(WorkspaceIconBadge::Temporary)
        } else if pinned {
            Some(WorkspaceIconBadge::Pinned)
        } else {
            None
        };

        Self {
            open: false,
            badge,
            size: px(16.0),
            color: None,
            group_hover_color: None,
            cutout_bg: None,
            cutout_group_hover_bg: None,
            badge_debug_selector: None,
        }
    }

    pub fn from_workspace(ws: &WorkspaceConfig) -> Self {
        Self::new(ws.temporary, ws.pinned)
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    pub fn group_hover_color(mut self, group: impl Into<SharedString>, color: Hsla) -> Self {
        self.group_hover_color = Some((group.into(), color));
        self
    }

    pub fn cutout_bg(mut self, color: Hsla) -> Self {
        self.cutout_bg = Some(color);
        self
    }

    pub fn cutout_group_hover_bg(mut self, group: impl Into<SharedString>, color: Hsla) -> Self {
        self.cutout_group_hover_bg = Some((group.into(), color));
        self
    }

    pub fn badge_debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.badge_debug_selector = Some(Box::new(selector));
        self
    }
}

impl RenderOnce for WorkspaceIcon {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let folder_icon = if self.open {
            IconName::FolderOpen
        } else {
            IconName::Folder
        };

        let mut base = Icon::new(folder_icon).size(self.size);

        if let Some(color) = self.color {
            base = base.color(color);
        }

        if let Some((group, hover_color)) = self.group_hover_color {
            base = base.group_hover_color(group, hover_color);
        }

        let mut badged = BadgedIcon::new(base);

        if let Some(cutout_bg) = self.cutout_bg {
            badged = badged.cutout_bg(cutout_bg);
        }

        if let Some((group, hover_bg)) = self.cutout_group_hover_bg {
            badged = badged.cutout_group_hover_bg(group, hover_bg);
        }

        if let Some(kind) = self.badge {
            let badge_icon = match kind {
                WorkspaceIconBadge::Temporary => IconName::Clock,
                WorkspaceIconBadge::Pinned => IconName::Pin,
            };

            let mut corner = CornerBadge::icon(IconCorner::BottomRight, badge_icon);

            if let Some(selector) = self.badge_debug_selector {
                corner = corner.debug_selector(selector);
            }

            badged = badged.badge(corner);
        }

        badged
    }
}
