//! Namespaced key encoding and zero-allocation queries for `ChatView`'s unified disclosure set.

use std::rc::Rc;
use std::str;

use gpui::{
    App, ClickEvent, Div, InteractiveElement, IntoElement, MouseButton, SharedString, Stateful,
    StatefulInteractiveElement, Window,
};
use nmd_ui::{AnimatedDisclosureSet, CollapsibleReveal, DisclosureMountSnapshot};

/// Shared callback signature for toggling any collapsible transcript disclosure by kind and key.
pub(crate) type DisclosureToggleHandler =
    Rc<dyn Fn(DisclosureKind, SharedString, &mut Window, &mut App)>;

/// Namespaces all collapsible transcript disclosures inside a single `AnimatedDisclosureSet`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DisclosureKind {
    WorkGroup,
    PlanChip,
    SemanticGroup,
    ToolStep,
    SubagentGroup,
    SubagentCard,
    BackgroundTask,
    DiffFooter,
    DiffFile,
}

impl DisclosureKind {
    pub(crate) const fn prefix(self) -> &'static str {
        match self {
            Self::WorkGroup => "wg:",
            Self::PlanChip => "pl:",
            Self::SemanticGroup => "sg:",
            Self::ToolStep => "ts:",
            Self::SubagentGroup => "ag:",
            Self::SubagentCard => "ac:",
            Self::BackgroundTask => "bt:",
            Self::DiffFooter => "df:",
            Self::DiffFile => "dx:",
        }
    }

    pub(crate) const fn remeasure_by_prefix(self) -> bool {
        matches!(
            self,
            Self::SemanticGroup
                | Self::ToolStep
                | Self::SubagentCard
                | Self::BackgroundTask
                | Self::DiffFile
        )
    }

    pub(crate) fn encode(self, key: &str) -> SharedString {
        let prefix = self.prefix();
        let mut out = String::with_capacity(prefix.len() + key.len());
        out.push_str(prefix);
        out.push_str(key);
        SharedString::from(out)
    }

    pub(crate) fn decode(namespaced: &str) -> Option<(Self, &str)> {
        let (prefix, rest) = namespaced.split_at_checked(3)?;

        let kind = match prefix {
            "wg:" => Self::WorkGroup,
            "pl:" => Self::PlanChip,
            "sg:" => Self::SemanticGroup,
            "ts:" => Self::ToolStep,
            "ag:" => Self::SubagentGroup,
            "ac:" => Self::SubagentCard,
            "bt:" => Self::BackgroundTask,
            "df:" => Self::DiffFooter,
            "dx:" => Self::DiffFile,
            _ => return None,
        };

        Some((kind, rest))
    }
}

/// Formats `kind.prefix() + key` on the stack for typical keys (`<= 125` bytes) to keep render
/// lookups allocation-free.
fn with_namespaced_key<R>(kind: DisclosureKind, key: &str, f: impl FnOnce(&str) -> R) -> R {
    let prefix = kind.prefix().as_bytes();
    let key_bytes = key.as_bytes();
    let total = prefix.len() + key_bytes.len();

    if total <= 128 {
        let mut buf = [0u8; 128];
        buf[..prefix.len()].copy_from_slice(prefix);
        buf[prefix.len()..total].copy_from_slice(key_bytes);
        // Both `prefix` and `key` are valid UTF-8, so their concatenation is valid UTF-8.
        let s = str::from_utf8(&buf[..total]).expect("valid UTF-8 disclosure key");
        return f(s);
    }

    let mut owned = String::with_capacity(total);
    owned.push_str(kind.prefix());
    owned.push_str(key);

    f(&owned)
}

/// Mount lookup abstraction shared between live `AnimatedDisclosureSet` and background
/// `DisclosureMountSnapshot`.
pub(crate) trait DisclosureMountQuery {
    fn is_kind_mounted(&self, kind: DisclosureKind, key: &str) -> bool;
}

impl DisclosureMountQuery for AnimatedDisclosureSet {
    fn is_kind_mounted(&self, kind: DisclosureKind, key: &str) -> bool {
        if self.is_empty() {
            return false;
        }
        with_namespaced_key(kind, key, |namespaced| self.is_mounted(namespaced))
    }
}

impl DisclosureMountQuery for DisclosureMountSnapshot {
    fn is_kind_mounted(&self, kind: DisclosureKind, key: &str) -> bool {
        if self.is_empty() {
            return false;
        }
        with_namespaced_key(kind, key, |namespaced| self.is_mounted(namespaced))
    }
}

/// Combined open, mounted, and initial-open flags fetched in a single namespaced lookup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DisclosureState {
    pub open: bool,
    pub mounted: bool,
    pub initial_open: bool,
}

impl DisclosureState {
    pub(crate) fn reveal(
        self,
        id: impl Into<SharedString>,
        body: impl IntoElement,
    ) -> CollapsibleReveal {
        CollapsibleReveal::new(id.into(), self.open, body).initial_open(self.initial_open)
    }
}

/// Attaches a stop-propagation disclosure toggle click handler when `on_toggle` is present.
pub(crate) fn attach_disclosure_toggle(
    el: Stateful<Div>,
    kind: DisclosureKind,
    key: SharedString,
    on_toggle: Option<&DisclosureToggleHandler>,
) -> Stateful<Div> {
    let Some(on_toggle) = on_toggle.map(Rc::clone) else {
        return el;
    };

    el.on_mouse_down(MouseButton::Left, |_, window, cx| {
        window.prevent_default();
        cx.stop_propagation();
    })
    .on_click(move |_event: &ClickEvent, window, cx| {
        cx.stop_propagation();
        on_toggle(kind, key.clone(), window, cx);
    })
}

/// Convenience helpers for querying open/mount/initial-open state from a unified disclosure set.
pub(crate) trait DisclosureStateExt: DisclosureMountQuery {
    fn is_kind_open(&self, kind: DisclosureKind, key: &str) -> bool;

    fn kind_state(&self, kind: DisclosureKind, key: &str) -> DisclosureState;

    #[cfg(test)]
    fn close_kind_immediately(&mut self, kind: DisclosureKind, key: &str);
}

impl DisclosureStateExt for AnimatedDisclosureSet {
    fn is_kind_open(&self, kind: DisclosureKind, key: &str) -> bool {
        if self.is_empty() {
            return false;
        }
        with_namespaced_key(kind, key, |namespaced| self.is_open(namespaced))
    }

    fn kind_state(&self, kind: DisclosureKind, key: &str) -> DisclosureState {
        if self.is_empty() {
            return DisclosureState::default();
        }

        with_namespaced_key(kind, key, |namespaced| DisclosureState {
            open: self.is_open(namespaced),
            mounted: self.is_mounted(namespaced),
            initial_open: self.initial_open(namespaced),
        })
    }

    #[cfg(test)]
    fn close_kind_immediately(&mut self, kind: DisclosureKind, key: &str) {
        if self.is_empty() {
            return;
        }
        with_namespaced_key(kind, key, |namespaced| self.close_immediately(namespaced));
    }
}
