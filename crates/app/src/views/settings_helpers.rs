//! Settings-specific helpers: declarative preference row builders (`PrefsBinder`,
//! `settings_group!`), active-section revision observers, and `SectionGuard` lifecycle state.

pub(super) use crate::settings_group;

use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, App, Context, Entity, Pixels, SharedString, Subscription, Task, Window, px,
};
use nmd_i18n::{UiLocale, tr, translate_in_app};
use nmd_protocol::terminal::{TerminalPreferences, TerminalPreferencesPatch};
use nmd_storage::preferences::{AppPreferences, AppPreferencesPatch, SendShortcut};
use nmd_ui::{
    Disableable, OVERLAY_PRIORITY_DIALOG_SELECT, SegmentedControl, Select, SelectAlign,
    SelectOption, SettingRow, StepperSpec, StepperValue, Theme, ToggleSwitch, ValueStepper,
};
use tokio::sync::watch;

use crate::app_state::AppState;
use crate::shortcuts::send_shortcut_label;
use crate::views::ShellOverlayState;
use crate::views::settings_dialog::SettingsSection;
use crate::views::view_helpers::spawn_active_interval_poll;

pub(super) const SETTINGS_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG_SELECT;

/// Tracks activation state and an optional active-only background poll task for a settings panel.
/// Deactivating automatically cancels any running poll task so inactive panels perform zero work.
#[derive(Default)]
pub(super) struct SectionGuard {
    active: bool,
    poll_task: Option<Task<()>>,
}

impl SectionGuard {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn is_active(&self) -> bool {
        self.active
    }

    pub(super) fn has_poll_task(&self) -> bool {
        self.poll_task.is_some()
    }

    pub(super) fn activate(&mut self) {
        self.active = true;
    }

    pub(super) fn deactivate(&mut self) {
        self.active = false;
        self.poll_task = None;
    }

    pub(super) fn notify_if_active<V: 'static>(&self, cx: &mut Context<V>) {
        if self.active {
            cx.notify();
        }
    }

    pub(super) fn start_poll<V: 'static>(
        &mut self,
        interval: Duration,
        cx: &mut Context<V>,
        on_tick: impl FnMut(&mut V, &mut Context<V>) -> bool + 'static,
    ) {
        if !self.active {
            self.poll_task = None;
            return;
        }

        self.poll_task = Some(spawn_active_interval_poll(interval, cx, on_tick));
    }

    pub(super) fn set_poll_task(&mut self, task: Option<Task<()>>) {
        self.poll_task = self.active.then_some(task).flatten();
    }

    pub(super) fn stop_poll(&mut self) {
        self.poll_task = None;
    }
}

/// Builds a standard boolean `SettingRow` connected to an arbitrary toggle callback.
pub(super) fn toggle_setting_row(
    id: &'static str,
    title: impl Into<SharedString>,
    checked: bool,
    opts: RowOpts,
    on_toggle: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> SettingRow {
    let toggle = ToggleSwitch::new(id, checked)
        .disabled(opts.disabled)
        .on_toggle(on_toggle);

    apply_row_opts(SettingRow::new(title).control(toggle), opts)
}

type PatchDispatcher<P> = Rc<dyn Fn(P, &mut Window, &mut App)>;

pub(super) type SelectOpenChangeHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

/// Optional row chrome shared across declarative `PrefsBinder` controls.
#[derive(Default)]
pub(super) struct RowOpts {
    pub(super) description: Option<SharedString>,
    pub(super) debug_selector: Option<&'static str>,
    pub(super) disabled: bool,
    pub(super) compact: bool,
    pub(super) leading_control: Option<AnyElement>,
}

/// Configuration for `PrefsBinder::select` and `PrefsBinder::select_indexed`.
pub(super) struct SelectOpts {
    pub(super) row: RowOpts,
    pub(super) min_width: Pixels,
    pub(super) menu_width: Option<Pixels>,
    pub(super) priority: usize,
    pub(super) on_open_change: Option<SelectOpenChangeHandler>,
}

impl Default for SelectOpts {
    fn default() -> Self {
        Self {
            row: RowOpts::default(),
            min_width: px(164.0),
            menu_width: None,
            priority: SETTINGS_SELECT_PRIORITY,
            on_open_change: None,
        }
    }
}

/// Reusable specification for a boolean preference row shared across multiple settings sections.
#[derive(Clone, Copy)]
pub(super) struct TogglePrefSpec<S, P> {
    pub(super) title_key: &'static str,
    pub(super) desc_key: Option<&'static str>,
    pub(super) get: fn(&S) -> bool,
    pub(super) set: fn(&mut P, bool),
}

pub(super) const AUTO_PRE_TRUST_PREF: TogglePrefSpec<AppPreferences, AppPreferencesPatch> =
    TogglePrefSpec {
        title_key: "settings.auto_pre_trust",
        desc_key: Some("settings.auto_pre_trust_desc"),
        get: |p| p.auto_pre_trust_workspaces,
        set: |p, enabled| p.auto_pre_trust_workspaces = Some(enabled),
    };

pub(super) const MONITOR_EXTERNAL_SESSIONS_PREF: TogglePrefSpec<
    AppPreferences,
    AppPreferencesPatch,
> = TogglePrefSpec {
    title_key: "settings.monitor_external_session_changes",
    desc_key: Some("settings.monitor_external_session_changes_desc"),
    get: |p| p.monitor_external_session_changes,
    set: |p, enabled| p.monitor_external_session_changes = Some(enabled),
};

#[cfg(test)]
const SHARED_TOGGLE_PREFS: &[TogglePrefSpec<AppPreferences, AppPreferencesPatch>] =
    &[AUTO_PRE_TRUST_PREF, MONITOR_EXTERNAL_SESSIONS_PREF];

fn apply_row_opts(mut row: SettingRow, opts: RowOpts) -> SettingRow {
    if let Some(desc) = opts.description {
        row = row.description(desc);
    }
    if opts.compact {
        row = row.compact();
    }
    if let Some(sel) = opts.debug_selector {
        row = row.control_debug_selector(sel);
    }
    if let Some(leading) = opts.leading_control {
        row = row.leading_control(leading);
    }

    row
}

fn dispatch_field<P: Default, T>(
    dispatch: &PatchDispatcher<P>,
    set_field: fn(&mut P, T),
    value: T,
    window: &mut Window,
    cx: &mut App,
) {
    let mut patch = P::default();
    set_field(&mut patch, value);
    dispatch(patch, window, cx);
}

/// Declarative row builder binding settings controls to a snapshot `S` and patch dispatcher `P`.
pub(super) struct PrefsBinder<'a, S, P> {
    snapshot: &'a S,
    dispatch: PatchDispatcher<P>,
}

impl<'a> PrefsBinder<'a, AppPreferences, AppPreferencesPatch> {
    pub(super) fn app(store: &Entity<AppState>, prefs: &'a AppPreferences) -> Self {
        let store = store.clone();
        Self::custom(prefs, move |patch, _, cx| {
            store.update(cx, |s, cx| s.patch_preferences(patch, cx));
        })
    }
}

impl<'a> PrefsBinder<'a, TerminalPreferences, TerminalPreferencesPatch> {
    pub(super) fn terminal(store: &Entity<AppState>, prefs: &'a TerminalPreferences) -> Self {
        let store = store.clone();
        Self::custom(prefs, move |patch, _, cx| {
            store.update(cx, |s, cx| s.patch_terminal_preferences(patch, cx));
        })
    }
}

impl<'a, S, P> PrefsBinder<'a, S, P> {
    pub(super) fn custom(
        snapshot: &'a S,
        dispatch: impl Fn(P, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            snapshot,
            dispatch: Rc::new(dispatch),
        }
    }
}

impl<'a, S, P: Default + 'static> PrefsBinder<'a, S, P> {
    pub(super) fn toggle(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        read: fn(&S) -> bool,
        set_field: fn(&mut P, bool),
        opts: RowOpts,
    ) -> SettingRow {
        let dispatch = Rc::clone(&self.dispatch);

        let toggle = ToggleSwitch::new(id, read(self.snapshot))
            .disabled(opts.disabled)
            .on_toggle(move |&checked, window, cx| {
                dispatch_field(&dispatch, set_field, checked, window, cx);
            });

        apply_row_opts(SettingRow::new(title).control(toggle), opts)
    }

    pub(super) fn toggle_spec(
        &self,
        id: &'static str,
        spec: TogglePrefSpec<S, P>,
        mut opts: RowOpts,
        cx: &App,
    ) -> SettingRow {
        if opts.description.is_none()
            && let Some(desc_key) = spec.desc_key
        {
            opts.description = Some(translate_in_app(cx, desc_key));
        }

        self.toggle(
            id,
            translate_in_app(cx, spec.title_key),
            spec.get,
            spec.set,
            opts,
        )
    }

    pub(super) fn segmented_control<T: Copy + PartialEq + 'static>(
        &self,
        id: impl Into<SharedString>,
        items: &[(T, SharedString)],
        read: fn(&S) -> T,
        set_field: fn(&mut P, T),
        compact: bool,
    ) -> SegmentedControl {
        let dispatch = Rc::clone(&self.dispatch);

        SegmentedControl::for_value(id, items, read(self.snapshot), move |next, window, cx| {
            dispatch_field(&dispatch, set_field, next, window, cx);
        })
        .compact(compact)
    }

    pub(super) fn segmented<T: Copy + PartialEq + 'static>(
        &self,
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        items: &[(T, SharedString)],
        read: fn(&S) -> T,
        set_field: fn(&mut P, T),
        mut opts: RowOpts,
    ) -> SettingRow {
        let control_compact = opts.compact;
        opts.compact = false;
        let control = self.segmented_control(id, items, read, set_field, control_compact);

        apply_row_opts(SettingRow::new(title).control(control), opts)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn select<T: Clone + PartialEq + 'static>(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        values: Vec<T>,
        options: Vec<SelectOption>,
        read: fn(&S) -> &T,
        set_field: fn(&mut P, T),
        opts: SelectOpts,
    ) -> SettingRow {
        let current = read(self.snapshot);
        let selected_index = values.iter().position(|v| v == current).unwrap_or(0);

        self.select_indexed(id, title, values, options, selected_index, set_field, opts)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn select_indexed<T: Clone + 'static>(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        values: Vec<T>,
        options: Vec<SelectOption>,
        selected_index: usize,
        set_field: fn(&mut P, T),
        opts: SelectOpts,
    ) -> SettingRow {
        let dispatch = Rc::clone(&self.dispatch);

        let mut select = Select::auto(id, options, selected_index)
            .align(SelectAlign::Right)
            .min_width(opts.min_width)
            .priority(opts.priority)
            .disabled(opts.row.disabled)
            .on_select(move |&index, window, cx| {
                if let Some(next) = values.get(index).cloned() {
                    dispatch_field(&dispatch, set_field, next, window, cx);
                }
            });

        if let Some(menu_width) = opts.menu_width {
            select = select.menu_width(menu_width);
        }
        if let Some(on_open_change) = opts.on_open_change {
            select = select.on_open_change(move |open, w, cx| on_open_change(open, w, cx));
        }

        apply_row_opts(SettingRow::new(title).control(select), opts.row)
    }

    pub(super) fn stepper<T: StepperValue>(
        &self,
        id: &'static str,
        title: impl Into<SharedString>,
        read: fn(&S) -> T,
        spec: StepperSpec<T>,
        set_field: fn(&mut P, T),
        opts: RowOpts,
    ) -> SettingRow {
        let dispatch = Rc::clone(&self.dispatch);

        let stepper =
            ValueStepper::for_value(id, read(self.snapshot), spec, move |next, window, cx| {
                dispatch_field(&dispatch, set_field, next, window, cx);
            })
            .disabled(opts.disabled);

        apply_row_opts(SettingRow::new(title).control(stepper), opts)
    }
}

/// Shared send-message shortcut `SegmentedControl` reused across `General` and `Shortcuts`.
pub(super) fn send_shortcut_control(
    bind: &PrefsBinder<'_, AppPreferences, AppPreferencesPatch>,
    id: &'static str,
    compact: bool,
    cx: &App,
) -> SegmentedControl {
    let mod_label = send_shortcut_label(SendShortcut::ModEnter, cx);

    bind.segmented_control(
        id,
        &[
            (SendShortcut::Enter, SharedString::new_static("Enter")),
            (SendShortcut::ModEnter, mod_label),
        ],
        |p| p.send_shortcut,
        |p, value| p.send_shortcut = Some(value),
        compact,
    )
}

/// Shared send-message shortcut preference row reused across `General` and `Shortcuts`.
pub(super) fn send_shortcut_row(
    bind: &PrefsBinder<'_, AppPreferences, AppPreferencesPatch>,
    id: &'static str,
    cx: &App,
) -> SettingRow {
    SettingRow::new(tr!(cx, "settings.send_message"))
        .control(send_shortcut_control(bind, id, false, cx))
}

/// Declarative builder for `SettingGroup` cards backed by a `PrefsBinder`.
#[macro_export]
macro_rules! settings_group {
    ($bind:expr, $cx:expr $(, title: $title:literal)? ; $($items:tt)*) => {{
        #[allow(unused_imports)]
        use $crate::views::settings_helpers::{RowOpts, SelectOpts};
        #[allow(unused_imports)]
        use gpui::{IntoElement, SharedString};
        #[allow(unused_imports)]
        use nmd_i18n::translate_in_app;
        use nmd_ui::SettingGroup;

        let mut __group = SettingGroup::new();
        $( __group = __group.title(translate_in_app($cx, $title)); )?
        settings_group!(@push __group, $bind, $cx; $($items)*);
        __group
    }};
    (@push $g:ident, $b:expr, $cx:expr;) => {};
    (@push $g:ident, $b:expr, $cx:expr; row($row:expr $(,)?) ; $($rest:tt)*) => {
        $g = $g.row($row);
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; when ($cond:expr) => { $($inner:tt)* } $(;)? $($rest:tt)*) => {
        if $cond { settings_group!(@push $g, $b, $cx; $($inner)*); }
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; toggle($id:expr, $f:ident, $t:literal $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.toggle($id, translate_in_app($cx, $t), |s| s.$f, |p, v| p.$f = Some(v), settings_group!(@row_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; toggle_spec($id:expr, $spec:expr $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.toggle_spec($id, $spec, settings_group!(@row_opts $cx $(, $($k : $v),*)?), $cx));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; nested_toggle($id:expr, $get:expr, $set:expr, $t:literal $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.toggle($id, translate_in_app($cx, $t), $get, $set, settings_group!(@row_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; segmented($id:expr, $f:ident, $t:literal, [ $( ( $($seg:tt)+ ) ),* $(,)? ] $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.segmented($id, translate_in_app($cx, $t), &[ $( settings_group!(@seg $cx; $($seg)+) ),* ], |s| s.$f, |p, v| p.$f = Some(v), settings_group!(@row_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; select($id:expr, $f:ident, $t:literal, $vals:expr, $opts:expr, selected: $idx:expr $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.select_indexed($id, translate_in_app($cx, $t), $vals, $opts, $idx, |p, v| p.$f = Some(v), settings_group!(@select_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; select($id:expr, $f:ident, $t:literal, $vals:expr, $opts:expr $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.select($id, translate_in_app($cx, $t), $vals, $opts, |s| &s.$f, |p, v| p.$f = Some(v), settings_group!(@select_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@push $g:ident, $b:expr, $cx:expr; stepper($id:expr, $f:ident, $t:literal, $spec:expr $(, $($k:ident : $v:expr),* $(,)?)?) ; $($rest:tt)*) => {
        $g = $g.row($b.stepper($id, translate_in_app($cx, $t), |s| s.$f, $spec, |p, v| p.$f = Some(v), settings_group!(@row_opts $cx $(, $($k : $v),*)?)));
        settings_group!(@push $g, $b, $cx; $($rest)*);
    };
    (@seg $cx:expr; $val:expr, $key:literal) => { ($val, translate_in_app($cx, $key)) };
    (@seg $cx:expr; $val:expr => $label:expr) => { ($val, SharedString::from($label)) };
    (@row_opts $cx:expr $(, $($k:ident : $v:expr),* $(,)?)?) => {{
        #[allow(unused_mut)]
        let mut __o = RowOpts::default();
        $( $( settings_group!(@set_row __o, $cx, $k: $v); )* )?
        __o
    }};
    (@set_row $o:ident, $cx:expr, desc: $v:expr) => { $o.description = Some(translate_in_app($cx, $v)); };
    (@set_row $o:ident, $cx:expr, desc_expr: $v:expr) => { $o.description = Some(SharedString::from($v)); };
    (@set_row $o:ident, $cx:expr, debug: $v:expr) => { $o.debug_selector = Some($v); };
    (@set_row $o:ident, $cx:expr, disabled: $v:expr) => { $o.disabled = $v; };
    (@set_row $o:ident, $cx:expr, compact: $v:expr) => { $o.compact = $v; };
    (@set_row $o:ident, $cx:expr, leading: $v:expr) => { $o.leading_control = Some(IntoElement::into_any_element($v)); };
    (@set_row $o:ident, $cx:expr, leading_opt: $v:expr) => { $o.leading_control = $v; };
    (@select_opts $cx:expr $(, $($k:ident : $v:expr),* $(,)?)?) => {{
        #[allow(unused_mut)]
        let mut __o = SelectOpts::default();
        $( $( settings_group!(@set_sel __o, $cx, $k: $v); )* )?
        __o
    }};
    (@set_sel $o:ident, $cx:expr, desc: $v:expr) => { $o.row.description = Some(translate_in_app($cx, $v)); };
    (@set_sel $o:ident, $cx:expr, debug: $v:expr) => { $o.row.debug_selector = Some($v); };
    (@set_sel $o:ident, $cx:expr, disabled: $v:expr) => { $o.row.disabled = $v; };
    (@set_sel $o:ident, $cx:expr, min_width: $v:expr) => { $o.min_width = $v; };
    (@set_sel $o:ident, $cx:expr, menu_width: $v:expr) => { $o.menu_width = Some($v); };
    (@set_sel $o:ident, $cx:expr, priority: $v:expr) => { $o.priority = $v; };
    (@set_sel $o:ident, $cx:expr, on_open_change: $v:expr) => { $o.on_open_change = Some($v); };
}

/// Builds a right-aligned settings `Select::for_value` backed by parallel typed values and options.
pub(super) fn value_select<T: PartialEq + 'static>(
    id: &'static str,
    values: Vec<T>,
    options: Vec<SelectOption>,
    current: &T,
    min_width: Pixels,
    on_select: impl Fn(&T, &mut Window, &mut App) + 'static,
) -> Select {
    Select::for_value(id, values, options, current, on_select)
        .align(SelectAlign::Right)
        .min_width(min_width)
        .priority(SETTINGS_SELECT_PRIORITY)
}

/// Subscribes a settings panel to `Theme` and `UiLocale`, invoking `on_locale` on every locale
/// change and notifying the view only while `section` is active.
pub(super) fn observe_section_theme_and_locale_with<V: 'static>(
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    cx: &mut Context<V>,
    mut on_locale: impl FnMut(&mut V, &mut Context<V>) + 'static,
) -> [Subscription; 2] {
    let overlays_for_theme = overlays.clone();
    let overlays_for_locale = overlays.clone();

    let theme_sub = cx.observe_global::<Theme>(move |_this, cx| {
        if overlays_for_theme
            .read(cx)
            .is_settings_section_active(section)
        {
            cx.notify();
        }
    });

    let locale_sub = cx.observe_global::<UiLocale>(move |this, cx| {
        on_locale(this, cx);

        if overlays_for_locale
            .read(cx)
            .is_settings_section_active(section)
        {
            cx.notify();
        }
    });

    [theme_sub, locale_sub]
}

/// Subscribes a settings panel to an entity's revision key (or every notification when `read_rev`
/// is `None`), firing `on_change` and `cx.notify()` only while `section` is active.
pub(super) fn observe_section_entity_revisions<
    V: 'static,
    E: 'static,
    R: Copy + PartialEq + 'static,
>(
    entity: &Entity<E>,
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    read_rev: Option<fn(&E) -> R>,
    cx: &mut Context<V>,
    mut on_change: impl FnMut(&mut V, &Entity<E>, &mut Context<V>) + 'static,
) -> Subscription {
    let overlays = overlays.clone();
    let mut last_revision = read_rev.map(|read| read(entity.read(cx)));

    cx.observe(entity, move |this, entity, cx| {
        if !overlays.read(cx).is_settings_section_active(section) {
            return;
        }

        if let Some(read) = read_rev {
            let revision = read(entity.read(cx));

            if last_revision == Some(revision) {
                return;
            }

            last_revision = Some(revision);
        }

        on_change(this, &entity, cx);
        cx.notify();
    })
}

/// Subscribes a settings panel to an unversioned entity, notifying only while `section` is active.
pub(super) fn observe_section_entity<V: 'static, E: 'static>(
    entity: &Entity<E>,
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    cx: &mut Context<V>,
) -> Subscription {
    observe_section_entity_revisions::<_, _, ()>(entity, overlays, section, None, cx, |_, _, _| {})
}

/// Subscribes a settings panel to active-section `settings_revision`, `Theme`, and `UiLocale` changes.
pub(super) fn observe_settings_section<V: 'static>(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    cx: &mut Context<V>,
    on_settings_change: impl FnMut(&mut V, &Entity<AppState>, &mut Context<V>) + 'static,
) -> Vec<Subscription> {
    observe_section_revisions(
        store,
        overlays,
        section,
        AppState::settings_revision,
        cx,
        on_settings_change,
    )
}

/// Subscribes a settings panel to an arbitrary revision tuple on `entity` plus `Theme` and
/// `UiLocale`, skipping `cx.notify()` whenever the section is inactive or revisions are unchanged.
pub(super) fn observe_section_revisions<V: 'static, E: 'static, R: Copy + PartialEq + 'static>(
    entity: &Entity<E>,
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    read_rev: fn(&E) -> R,
    cx: &mut Context<V>,
    on_change: impl FnMut(&mut V, &Entity<E>, &mut Context<V>) + 'static,
) -> Vec<Subscription> {
    observe_section_revisions_with_locale(
        entity,
        overlays,
        section,
        read_rev,
        cx,
        on_change,
        |_, _| {},
    )
}

/// Like [`observe_section_revisions`], plus a locale-change hook sharing the single `UiLocale`
/// subscription (for refreshing child input placeholders without registering a second observer).
pub(super) fn observe_section_revisions_with_locale<
    V: 'static,
    E: 'static,
    R: Copy + PartialEq + 'static,
>(
    entity: &Entity<E>,
    overlays: &Entity<ShellOverlayState>,
    section: SettingsSection,
    read_rev: fn(&E) -> R,
    cx: &mut Context<V>,
    on_change: impl FnMut(&mut V, &Entity<E>, &mut Context<V>) + 'static,
    on_locale: impl FnMut(&mut V, &mut Context<V>) + 'static,
) -> Vec<Subscription> {
    let entity_sub =
        observe_section_entity_revisions(entity, overlays, section, Some(read_rev), cx, on_change);
    let [theme_sub, locale_sub] =
        observe_section_theme_and_locale_with(overlays, section, cx, on_locale);
    vec![entity_sub, theme_sub, locale_sub]
}

/// Spawns a watch-channel observer for a settings panel, updating state unconditionally and
/// calling `cx.notify()` only while `section` is currently active.
pub(super) fn spawn_section_watch<V, T>(
    mut rx: watch::Receiver<T>,
    overlays: Entity<ShellOverlayState>,
    section: SettingsSection,
    cx: &mut Context<V>,
    mut apply: impl FnMut(&mut V, T) -> bool + 'static,
) -> Task<()>
where
    V: 'static,
    T: Clone + Send + Sync + 'static,
{
    cx.spawn(async move |this, cx| {
        while rx.changed().await.is_ok() {
            let next = rx.borrow_and_update().clone();

            let alive = this
                .update(cx, |this, cx| {
                    if apply(this, next) && overlays.read(cx).is_settings_section_active(section) {
                        cx.notify();
                    }
                })
                .is_ok();

            if !alive {
                break;
            }
        }
    })
}

/// Patches terminal preferences through `AppState` with a single field-mutation closure.
pub(super) fn patch_terminal_prefs(
    store: &Entity<AppState>,
    cx: &mut App,
    configure: impl FnOnce(&mut TerminalPreferencesPatch),
) {
    let mut patch = TerminalPreferencesPatch::default();
    configure(&mut patch);
    store.update(cx, |store, cx| store.patch_terminal_preferences(patch, cx));
}

#[cfg(test)]
mod tests {
    use std::iter;

    use nmd_i18n::{ResolvedLocale, translate_for};

    use super::SHARED_TOGGLE_PREFS;

    #[test]
    fn shared_toggle_pref_specs_resolve_in_all_locales() {
        for spec in SHARED_TOGGLE_PREFS {
            for key in iter::once(spec.title_key).chain(spec.desc_key) {
                for locale in [ResolvedLocale::En, ResolvedLocale::ZhCn] {
                    let translated = translate_for(locale, key);
                    assert!(
                        !translated.trim().is_empty() && translated.as_ref() != key,
                        "missing translation for `{key}` in {locale:?}"
                    );
                }
            }
        }
    }
}
