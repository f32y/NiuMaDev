//! Shared helpers for settings panels and dialogs: toast dispatch, enum segmented controls,
//! boolean preference rows, file/directory pickers, provider model warm-up, and inline footers.

pub(super) use crate::settings_group;

use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, App, AppContext, AsyncApp, ClickEvent, ClipboardItem, Context, Div, ElementId,
    Entity, FileDialogFilter, Focusable, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, PathPromptOptions, Pixels, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Task, WeakEntity, Window, div, px,
};
use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat_ui::ImageActionNotice;
use nmd_i18n::{UiLocale, tr, translate_in_app};
use nmd_protocol::provider::{ModelDiscoverySource, ProviderStatus};
use nmd_protocol::terminal::{TerminalPreferences, TerminalPreferencesPatch};
use nmd_storage::preferences::{AppPreferences, AppPreferencesPatch, SendShortcut};
use nmd_ui::{
    ActiveTheme, Button, Card, Disableable, Divider, Icon, IconName,
    OVERLAY_PRIORITY_DIALOG_SELECT, RailItem, RailSectionLabel, SegmentOption, SegmentedControl,
    Select, SelectAlign, SelectOption, SettingRow, Spinner, StyledExt, TextAreaView, TextInputView,
    Theme, ToastTone, ToggleSwitch, UiSize, ValueStepper, center_box, h_between_gap, h_stack,
    text_el, v_stack,
};
use tokio::sync::watch;

use crate::app_state::{AppState, ProviderModelNotice};
use crate::shortcuts::send_shortcut_label;
use crate::views::ShellOverlayState;
use crate::views::settings_dialog::SettingsSection;

pub(super) const SETTINGS_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG_SELECT;

/// Ergonomic toast helpers on `Entity<ShellOverlayState>`.
pub(super) trait OverlayToastExt {
    fn toast(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    );

    fn toast_ok(&self, title: impl Into<SharedString>, detail: Option<SharedString>, cx: &mut App) {
        self.toast(ToastTone::Success, title, detail, cx);
    }

    fn toast_info(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Info, title, detail, cx);
    }

    fn toast_warn(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Warning, title, detail, cx);
    }

    fn toast_err(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Error, title, detail, cx);
    }

    fn toast_async(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    );

    fn toast_err_async(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    ) {
        self.toast_async(ToastTone::Error, title, detail, cx);
    }

    fn toast_image_action(&self, notice: &ImageActionNotice, cx: &mut App) {
        match notice {
            ImageActionNotice::Copied => {
                let title = tr!(cx, "lightbox.image_copied");
                self.toast_ok(title, None, cx);
            }
            ImageActionNotice::CopyFailed(err) => {
                let title = tr!(cx, "lightbox.image_copy_failed");
                self.toast_err(title, Some(err.clone()), cx);
            }
            ImageActionNotice::Saved(filename) => {
                let title = tr!(cx, "lightbox.image_saved", filename = filename.as_ref());
                self.toast_ok(title, None, cx);
            }
            ImageActionNotice::SaveFailed(err) => {
                let title = tr!(cx, "lightbox.image_save_failed");
                self.toast_err(title, Some(err.clone()), cx);
            }
        }
    }
}

impl OverlayToastExt for Entity<ShellOverlayState> {
    fn toast(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        let title = title.into();
        self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }

    fn toast_async(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    ) {
        let title = title.into();
        self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }
}

impl OverlayToastExt for WeakEntity<ShellOverlayState> {
    fn toast(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        let title = title.into();
        let _ = self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }

    fn toast_async(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    ) {
        let title = title.into();
        let _ = self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }
}

/// Builds a `SegmentedControl` backed by a slice of `(enum_value, label)` pairs without manual
/// forward/reverse index matching at each call site.
pub(super) fn enum_segmented_control<T: Copy + PartialEq + 'static>(
    id: impl Into<SharedString>,
    items: &[(T, SharedString)],
    current: T,
    on_change: impl Fn(T, &mut Window, &mut App) + 'static,
) -> SegmentedControl {
    let selected = items
        .iter()
        .position(|(value, _)| *value == current)
        .unwrap_or(0);
    let options: Vec<SegmentOption> = items
        .iter()
        .map(|(_, label)| SegmentOption::text(label.clone()))
        .collect();
    let values: Vec<T> = items.iter().map(|(value, _)| *value).collect();

    SegmentedControl::new(id, options, selected).on_select(move |&index, window, cx| {
        if let Some(&value) = values.get(index)
            && value != current
        {
            on_change(value, window, cx);
        }
    })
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

    build_setting_row(title, toggle.into_any_element(), opts)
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

/// Numeric bounds and stepping operations for `PrefsBinder::stepper`.
pub(super) trait StepperValue: Copy + 'static {
    fn step_clamped(self, dir: i8, step: Self, min: Self, max: Self) -> Self;

    fn bounds_state(self, min: Self, max: Self, default: Self, eps: Self) -> (bool, bool, bool);
}

impl StepperValue for u8 {
    fn step_clamped(self, dir: i8, step: Self, min: Self, max: Self) -> Self {
        (i16::from(self) + i16::from(dir) * i16::from(step)).clamp(i16::from(min), i16::from(max))
            as u8
    }

    fn bounds_state(self, min: Self, max: Self, default: Self, _eps: Self) -> (bool, bool, bool) {
        (self <= min, self >= max, self == default)
    }
}

impl StepperValue for f32 {
    fn step_clamped(self, dir: i8, step: Self, min: Self, max: Self) -> Self {
        (((self + f32::from(dir) * step) / step).round() * step).clamp(min, max)
    }

    fn bounds_state(self, min: Self, max: Self, default: Self, eps: Self) -> (bool, bool, bool) {
        (
            self <= min + eps,
            self >= max - eps,
            (self - default).abs() < eps,
        )
    }
}

/// Static range and label formatter specification for a `ValueStepper` preference row.
#[derive(Clone, Copy)]
pub(super) struct StepperSpec<T> {
    pub(super) min: T,
    pub(super) max: T,
    pub(super) step: T,
    pub(super) default: T,
    pub(super) epsilon: T,
    pub(super) format: fn(T) -> SharedString,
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

fn build_setting_row(
    title: impl Into<SharedString>,
    control: AnyElement,
    opts: RowOpts,
) -> SettingRow {
    let primary: AnyElement = match opts.debug_selector {
        Some(sel) => div()
            .debug_selector(move || sel.to_string())
            .child(control)
            .into_any_element(),
        None => control,
    };

    let control_el: AnyElement = match opts.leading_control {
        Some(leading) => h_stack(8.0)
            .child(leading)
            .child(primary)
            .into_any_element(),
        None => primary,
    };

    let mut row = SettingRow::new(title);

    if let Some(desc) = opts.description {
        row = row.description(desc);
    }
    if opts.compact {
        row = row.compact();
    }

    row.control(control_el)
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

        build_setting_row(title, toggle.into_any_element(), opts)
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

        enum_segmented_control(id, items, read(self.snapshot), move |next, window, cx| {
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

        build_setting_row(title, control.into_any_element(), opts)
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

        build_setting_row(title, select.into_any_element(), opts.row)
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
        let current = read(self.snapshot);
        let (at_min, at_max, is_default) =
            current.bounds_state(spec.min, spec.max, spec.default, spec.epsilon);
        let dec_next = current.step_clamped(-1, spec.step, spec.min, spec.max);
        let inc_next = current.step_clamped(1, spec.step, spec.min, spec.max);

        let on_step = |next: T| {
            let dispatch = Rc::clone(&self.dispatch);
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                dispatch_field(&dispatch, set_field, next, window, cx);
            }
        };

        let stepper = ValueStepper::new(id, (spec.format)(current))
            .disabled(opts.disabled)
            .decrement_disabled(at_min)
            .increment_disabled(at_max)
            .on_decrement(on_step(dec_next))
            .on_increment(on_step(inc_next))
            .show_reset(!is_default)
            .on_reset(on_step(spec.default));

        build_setting_row(title, stepper.into_any_element(), opts)
    }
}

/// Shared send-message shortcut preference row reused across `General` and `Shortcuts`.
pub(super) fn send_shortcut_row(
    bind: &PrefsBinder<'_, AppPreferences, AppPreferencesPatch>,
    id: &'static str,
    cx: &App,
) -> SettingRow {
    let mod_label = send_shortcut_label(SendShortcut::ModEnter, cx);

    bind.segmented(
        id,
        tr!(cx, "settings.send_message"),
        &[
            (SendShortcut::Enter, SharedString::new_static("Enter")),
            (SendShortcut::ModEnter, mod_label),
        ],
        |p| p.send_shortcut,
        |p, value| p.send_shortcut = Some(value),
        RowOpts::default(),
    )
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

/// Creates a search-styled `TextInputView` initialized with `placeholder`.
pub(super) fn search_text_input(
    placeholder: impl Into<SharedString>,
    cx: &mut App,
) -> Entity<TextInputView> {
    let placeholder = placeholder.into();
    cx.new(|cx| TextInputView::new(cx).search().placeholder(placeholder))
}

/// Creates a rounded-rectangle `TextInputView` initialized with `placeholder` and `value`.
pub(super) fn rounded_text_input(
    placeholder: impl Into<SharedString>,
    value: impl AsRef<str>,
    cx: &mut App,
) -> Entity<TextInputView> {
    let placeholder = placeholder.into();
    let initial = value.as_ref().to_string();

    cx.new(|cx| {
        TextInputView::new(cx)
            .rounded_rect()
            .placeholder(placeholder)
            .value(initial)
    })
}

/// Creates a compact (`UiSize::Sm`) rounded-rectangle `TextInputView`.
pub(super) fn small_text_input(
    placeholder: impl Into<SharedString>,
    value: impl AsRef<str>,
    cx: &mut App,
) -> Entity<TextInputView> {
    let placeholder = placeholder.into();
    let initial = value.as_ref().to_string();

    cx.new(|cx| {
        TextInputView::new(cx)
            .rounded_rect()
            .height(UiSize::Sm.height())
            .placeholder(placeholder)
            .value(initial)
    })
}

/// Creates a masked rounded-rectangle `TextInputView` for secrets and keys.
pub(super) fn masked_text_input(
    placeholder: impl Into<SharedString>,
    value: impl AsRef<str>,
    cx: &mut App,
) -> Entity<TextInputView> {
    let placeholder = placeholder.into();
    let initial = value.as_ref().to_string();

    cx.new(|cx| {
        TextInputView::new(cx)
            .rounded_rect()
            .placeholder(placeholder)
            .value(initial)
            .masked(true)
    })
}

/// Creates a multiline `TextAreaView` configured with line bounds and placeholder text.
pub(super) fn settings_textarea(
    min_lines: usize,
    max_lines: usize,
    placeholder: impl Into<SharedString>,
    cx: &mut App,
) -> Entity<TextAreaView> {
    let placeholder = placeholder.into();

    cx.new(|cx| {
        TextAreaView::new(cx)
            .min_lines(min_lines)
            .max_lines(max_lines)
            .placeholder(placeholder)
    })
}

/// Wraps an inline text input with `up`/`down` arrow key stepping and a stable debug selector.
pub(super) fn steppable_input_box(
    debug_id: &'static str,
    width: Pixels,
    input: Entity<TextInputView>,
    on_step: impl Fn(i32, bool, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .debug_selector(move || debug_id.to_string())
        .w(width)
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            let dir = match event.keystroke.key.as_str() {
                "up" => 1,
                "down" => -1,
                _ => return,
            };

            cx.stop_propagation();
            on_step(dir, event.keystroke.modifiers.shift, window, cx);
        })
        .child(input)
}

/// Prompts for a single file (`files = true`) or directory (`files = false`) and writes it to `input`.
pub(super) fn pick_path_into_input<V: 'static>(
    input: Option<Entity<TextInputView>>,
    files: bool,
    prompt: SharedString,
    cx: &mut Context<V>,
) {
    let Some(input) = input else {
        return;
    };

    pick_single_path(
        files,
        !files,
        prompt,
        Vec::new(),
        cx,
        move |_this, path, cx| {
            let text = path.to_string_lossy().into_owned();
            input.update(cx, |input, cx| input.set_value(text, cx));
        },
    );
}

/// Renders a 30px square selectable icon chip for profile and provider icon pickers.
pub(super) fn icon_choice_chip(
    id: impl Into<ElementId>,
    selected: bool,
    content: impl IntoElement,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;

    let mut chip = center_box()
        .id(id)
        .size(px(30.0))
        .surface(
            8.0,
            if selected {
                theme.accent_border
            } else {
                theme.border_subtle
            },
            if selected {
                theme.accent_soft
            } else {
                theme.bg_control
            },
        )
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .on_click(on_click)
        .child(content);

    if selected {
        chip = chip.text_color(theme.accent);
    }

    chip.into_any_element()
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

/// Subscribes an always-visible view to `Theme` and `UiLocale` updates.
pub(crate) fn observe_theme_locale<V: 'static>(cx: &mut Context<V>) -> [Subscription; 2] {
    [
        cx.observe_global::<Theme>(|_this, cx| cx.notify()),
        cx.observe_global::<UiLocale>(|_this, cx| cx.notify()),
    ]
}

/// Subscribes a view with an explicit `active` flag to `Theme` and `UiLocale` changes.
pub(crate) fn observe_active_theme_locale<V: 'static>(
    cx: &mut Context<V>,
    is_active: fn(&V) -> bool,
) -> [Subscription; 2] {
    observe_active_theme_locale_with(cx, is_active, |_this, cx| cx.notify())
}

pub(crate) fn observe_active_theme_locale_with<V: 'static>(
    cx: &mut Context<V>,
    is_active: fn(&V) -> bool,
    on_locale: fn(&mut V, &mut Context<V>),
) -> [Subscription; 2] {
    let theme_sub = cx.observe_global::<Theme>(move |this, cx| {
        if is_active(this) {
            cx.notify();
        }
    });

    let locale_sub = cx.observe_global::<UiLocale>(move |this, cx| {
        if is_active(this) {
            on_locale(this, cx);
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

/// Reusable state holder for a validated inline text input paired with a persisted scalar value
/// (such as quiet-hour time inputs or font-size steppers).
pub(super) struct ValidatedInputSlot<T: Copy + PartialEq> {
    pub(super) input: Entity<TextInputView>,
    blur_sub: Option<Subscription>,
    pub(super) last_synced: T,
    pub(super) invalid: bool,
}

impl<T: Copy + PartialEq> ValidatedInputSlot<T> {
    pub(super) fn new(input: Entity<TextInputView>, initial: T) -> Self {
        Self {
            input,
            blur_sub: None,
            last_synced: initial,
            invalid: false,
        }
    }

    pub(super) fn ensure_blur_subscription<V: 'static>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<V>,
        on_blur: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    ) {
        if self.blur_sub.is_some() {
            return;
        }

        let focus = self.input.read(cx).focus_handle(cx);

        self.blur_sub = Some(
            cx.on_focus_out(&focus, window, move |this, _event, window, cx| {
                on_blur(this, window, cx);
            }),
        );
    }

    pub(super) fn sync_from_saved(
        &mut self,
        saved: T,
        format: impl FnOnce(T) -> String,
        cx: &mut App,
    ) {
        if self.last_synced == saved && !self.invalid {
            return;
        }

        self.last_synced = saved;
        self.invalid = false;
        let formatted = format(saved);

        self.input.update(cx, |input, cx| {
            if input.text() != formatted {
                input.set_value(formatted, cx);
            }
        });
    }

    pub(super) fn commit(
        &mut self,
        parse: impl FnOnce(&str) -> Option<T>,
        format: impl FnOnce(T) -> String,
        cx: &mut App,
    ) -> Option<T> {
        let raw = self.input.read(cx).text().trim().to_string();

        let Some(parsed) = parse(&raw) else {
            self.invalid = true;
            return None;
        };

        self.invalid = false;
        self.last_synced = parsed;
        let formatted = format(parsed);

        self.input.update(cx, |input, cx| {
            if input.text() != formatted {
                input.set_value(formatted, cx);
            }
        });

        Some(parsed)
    }

    pub(super) fn reset_to_saved(
        &mut self,
        saved: T,
        format: impl FnOnce(T) -> String,
        cx: &mut App,
    ) {
        self.invalid = true;
        self.sync_from_saved(saved, format, cx);
    }

    pub(super) fn clear_invalid(&mut self) -> bool {
        let was_invalid = self.invalid;
        self.invalid = false;
        was_invalid
    }
}

/// Splits a raw search query into lowercase whitespace-separated tokens.
pub(super) fn tokenize_search_query(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .filter(|tok| !tok.is_empty())
        .collect()
}

/// Returns whether every lowercase search token appears in at least one pre-lowercased field.
pub(super) fn tokens_match_any(fields: &[&str], tokens: &[String]) -> bool {
    tokens
        .iter()
        .all(|tok| fields.iter().any(|field| field.contains(tok.as_str())))
}

/// Revision- and query-keyed cache of filtered row indices plus caller-defined summary payload `M`.
pub(super) struct IndexedFilterCache<K: PartialEq, M = ()> {
    key: Option<(K, String)>,
    indices: Vec<usize>,
    meta: M,
}

impl<K: PartialEq, M: Default> Default for IndexedFilterCache<K, M> {
    fn default() -> Self {
        Self {
            key: None,
            indices: Vec::new(),
            meta: M::default(),
        }
    }
}

impl<K: PartialEq, M: Default> IndexedFilterCache<K, M> {
    pub(super) fn invalidate(&mut self) {
        self.key = None;
    }

    pub(super) fn get_or_compute(
        &mut self,
        key: K,
        query: &str,
        compute: impl FnOnce(&[String]) -> (Vec<usize>, M),
    ) -> (&[usize], &M) {
        let hit = self
            .key
            .as_ref()
            .is_some_and(|(cached_key, cached_query)| *cached_key == key && cached_query == query);

        if !hit {
            let tokens = tokenize_search_query(query);
            let (indices, meta) = compute(&tokens);
            self.indices = indices;
            self.meta = meta;
            self.key = Some((key, query.to_string()));
        }

        (&self.indices, &self.meta)
    }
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

/// Opens a single-item file or directory dialog and invokes `on_pick` on the foreground executor
/// only if the user chose a path.
pub(super) fn pick_single_path<V: 'static>(
    files: bool,
    directories: bool,
    prompt: SharedString,
    file_types: Vec<FileDialogFilter>,
    cx: &mut Context<V>,
    on_pick: impl FnOnce(WeakEntity<V>, PathBuf, &mut AsyncApp) + 'static,
) {
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files,
        directories,
        multiple: false,
        prompt: Some(prompt),
        file_types,
    });

    cx.spawn(async move |this, cx| {
        if let Ok(Ok(Some(paths))) = receiver.await
            && let Some(path) = paths.into_iter().next()
        {
            on_pick(this, path, cx);
        }
    })
    .detach();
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

/// Silently refreshes a provider's discovered model catalog and updates `AppState` in place.
pub(super) fn refresh_provider_models_silently(
    store: &Entity<AppState>,
    provider_id: ProviderId,
    cx: &mut App,
) {
    let bridge = store.read(cx).runtime().clone();
    let store_ref = store.clone();
    let target_id = provider_id.clone();
    let req_epoch = store.update(cx, |store, cx| {
        store.begin_provider_models_refresh(provider_id.clone(), false, cx)
    });

    bridge.bridge_ready_runtime(
        cx,
        "Model discovery failed",
        || Err("Runtime is still starting".to_string()),
        move |rt| async move { rt.refresh_provider_models(&provider_id).await },
        move |outcome, async_cx| {
            store_ref.update(async_cx, |store, cx| {
                if !store.is_provider_models_refresh_current(&target_id, req_epoch, cx) {
                    return;
                }

                match outcome {
                    Ok(result) if result.stale => {
                        store.set_provider_models_refreshing(target_id.clone(), false, cx);
                    }
                    Ok(result) => {
                        let notice = (result.source == ModelDiscoverySource::HarnessCliFallback)
                            .then(|| {
                                ProviderModelNotice::FallbackWarning(
                                    result.endpoint_error.unwrap_or_else(|| {
                                        "Unsupported model list endpoint".to_string()
                                    }),
                                )
                            });

                        store.complete_provider_models_refresh(
                            target_id.clone(),
                            Some(result.models),
                            notice,
                            cx,
                        );
                    }
                    Err(_) => {
                        store.set_provider_models_refreshing(target_id.clone(), false, cx);
                    }
                }
            });
        },
    );
}

/// Probes a provider's local installation/auth status and optionally warms its empty model cache
/// once the probe reports `ProviderStatus::Ready`.
pub(super) fn probe_provider_and_warm_models(
    store: &Entity<AppState>,
    provider_id: ProviderId,
    warm_if_ready: bool,
    cx: &mut App,
) {
    let bridge = store.read(cx).runtime().clone();
    let store_ref = store.clone();

    bridge.probe_provider(provider_id, cx, move |snapshot, async_cx| {
        let Some(snap) = snapshot else {
            return;
        };

        let ready_id = (warm_if_ready && snap.installed && snap.status == ProviderStatus::Ready)
            .then(|| snap.provider_id.clone());
        store_ref.update(async_cx, |store, cx| {
            store.apply_provider_status(snap, cx);
        });

        let Some(ready_id) = ready_id else {
            return;
        };

        let should_refresh = store_ref.read_with(async_cx, |store, app| {
            store.runtime_ready()
                && store.provider_models(&ready_id).is_empty()
                && !store.is_provider_models_refreshing(&ready_id, app)
        });

        if should_refresh {
            async_cx.update(|cx| {
                refresh_provider_models_silently(&store_ref, ready_id, cx);
            });
        }
    });
}

/// Standard footer row for inline paste/import drawers: optional error line on the left and
/// Cancel + Primary submit buttons on the right.
#[allow(clippy::too_many_arguments)]
pub(super) fn inline_drawer_footer(
    error: Option<&str>,
    cancel_id: &'static str,
    cancel_label: SharedString,
    on_cancel: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    submit_id: &'static str,
    submit_label: SharedString,
    submit_disabled: bool,
    on_submit: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    theme: &Theme,
) -> AnyElement {
    let mut row = h_between_gap(8.0);

    if let Some(err) = error {
        row = row.child(text_el(11.5, theme.danger, err.to_string()).flex_min_w_0());
    } else {
        row = row.child(div().flex_1());
    }

    row.child(
        h_stack(8.0)
            .flex_shrink_0()
            .child(
                Button::new(cancel_id, cancel_label)
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(on_cancel),
            )
            .child(
                Button::new(submit_id, submit_label)
                    .size(UiSize::Xs)
                    .primary()
                    .disabled(submit_disabled)
                    .on_click(on_submit),
            ),
    )
    .into_any_element()
}

/// Monotonic generation guard for dropping stale async results.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SeqGuard(u64);

impl SeqGuard {
    pub(super) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1);
        self.0
    }

    pub(super) fn current(&self) -> u64 {
        self.0
    }

    pub(super) fn is_current(&self, seq: u64) -> bool {
        self.0 == seq
    }
}

/// Centered hairline loading card with spinner, title, and optional description.
pub(super) fn loading_card(
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    padding: f32,
    theme: &Theme,
) -> AnyElement {
    let mut content = v_stack(8.0)
        .items_center()
        .child(Spinner::new().size(px(20.0)).color(theme.fg_muted))
        .child(text_el(13.0, theme.fg_primary, title.into()).font_weight(FontWeight::SEMIBOLD));

    if let Some(desc) = description {
        content = content.child(text_el(11.5, theme.fg_muted, desc));
    }

    Card::new()
        .hairline()
        .padding(padding)
        .child(content)
        .into_any_element()
}

/// Horizontal row that stretches equal-width flex children to a uniform height.
pub(super) fn equal_width_row(gap: f32, items: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    let mut row = div().flex().items_stretch().gap(px(gap)).w_full();

    for item in items {
        row = row.child(div().flex().items_stretch().flex_min_w_0().child(item));
    }

    row.into_any_element()
}

/// Two-column horizontal split with custom flex weights and uniform stretched height.
pub(super) fn weighted_split_row(
    gap: f32,
    left: (f32, AnyElement),
    right: (f32, AnyElement),
) -> AnyElement {
    let slot = |(weight, el): (f32, AnyElement)| {
        div()
            .flex()
            .items_stretch()
            .flex_grow(weight)
            .flex_basis(px(0.0))
            .min_w_0()
            .child(el)
    };

    div()
        .flex()
        .items_stretch()
        .gap(px(gap))
        .w_full()
        .child(slot(left))
        .child(slot(right))
        .into_any_element()
}

/// Standard settings section header with title, optional muted subtitle, and optional trailing slot.
pub(super) fn section_header_block(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    trailing: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    let title_el = text_el(12.5, theme.fg_primary, title.into()).font_weight(FontWeight::SEMIBOLD);

    let left: AnyElement = match subtitle {
        Some(sub) => v_stack(2.0)
            .flex_min_w_0()
            .child(title_el)
            .child(text_el(11.5, theme.fg_muted, sub))
            .into_any_element(),
        None => title_el.into_any_element(),
    };

    match trailing {
        Some(right) => h_between_gap(8.0)
            .w_full()
            .child(left)
            .child(right)
            .into_any_element(),
        None => left,
    }
}

/// Standard settings section stack pairing [`section_header_block`] with a body element.
pub(super) fn section_block(
    title: impl Into<SharedString>,
    trailing: Option<AnyElement>,
    body: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
    v_stack(8.0)
        .w_full()
        .child(section_header_block(title, None, trailing, theme))
        .child(body)
        .into_any_element()
}

/// Appends the shared bottom section (divider, label, and selectable item) to a master-detail rail.
#[allow(clippy::too_many_arguments)]
pub(super) fn append_shared_rail_section(
    list: Div,
    section_label: SharedString,
    id: &'static str,
    label: SharedString,
    icon: IconName,
    selected: bool,
    trailing: Option<AnyElement>,
    cx: &App,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let theme = cx.theme();

    let mut row = RailItem::new(id, label)
        .debug_selector(move || id.to_string())
        .selected(selected)
        .muted(!selected)
        .leading(Icon::new(icon).size(px(15.0)).color(if selected {
            theme.fg_primary
        } else {
            theme.fg_muted
        }))
        .on_click(on_click);

    if let Some(trailing) = trailing {
        row = row.trailing(trailing);
    }

    list.child(div().my(px(6.0)).child(Divider::horizontal()))
        .child(RailSectionLabel::new(section_label))
        .child(row)
}

/// Writes `text` to the system clipboard and pushes a success toast with `toast_title`.
pub(super) fn copy_to_clipboard_toast(
    overlays: &Entity<ShellOverlayState>,
    text: impl Into<String>,
    toast_title: impl Into<SharedString>,
    cx: &mut App,
) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
    overlays.toast_ok(toast_title, None, cx);
}

/// Returns the active workspace ID, falling back to the first configured workspace.
pub(super) fn default_workspace_id(store: &AppState) -> Option<WorkspaceId> {
    store
        .active_workspace_id()
        .cloned()
        .or_else(|| store.workspaces().first().map(|ws| ws.id.clone()))
}

/// Navigates to Provider settings targeting `provider_id` (or the first configured provider).
pub(super) fn open_provider_settings_or_first(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    provider_id: Option<ProviderId>,
    cx: &mut App,
) {
    let target_id =
        provider_id.or_else(|| store.read(cx).providers().first().map(|p| p.id.clone()));

    if let Some(pid) = target_id {
        overlays.update(cx, |overlays, cx| {
            overlays.open_provider_settings(pid, cx);
        });
    }
}

/// Spawns a periodic timer task that runs `on_tick` until the view is dropped or `on_tick` returns
/// `false`. Drop the returned `Task` on panel deactivation to stop polling immediately.
pub(super) fn spawn_active_interval_poll<V: 'static>(
    interval: Duration,
    cx: &mut Context<V>,
    mut on_tick: impl FnMut(&mut V, &mut Context<V>) -> bool + 'static,
) -> Task<()> {
    cx.spawn(async move |weak, cx| {
        loop {
            cx.background_executor().timer(interval).await;

            let keep_going = weak
                .update(cx, |this, cx| on_tick(this, cx))
                .unwrap_or(false);

            if !keep_going {
                break;
            }
        }
    })
}

/// Selects an already-open chat or reopens a historical chat, dismissing modal dialogs afterward.
pub(super) fn open_or_reopen_chat_and_dismiss<V: 'static>(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: &ChatId,
    is_open: bool,
    error_title_key: &'static str,
    cx: &mut Context<V>,
) {
    if is_open {
        store.update(cx, |store, cx| {
            store.select_chat(chat_id, cx);
        });
        overlays.update(cx, |overlays, cx| {
            overlays.dismiss_dialogs(cx);
        });

        return;
    }

    reopen_chat_and_dismiss(store, overlays, chat_id, None, None, error_title_key, cx);
}

/// Reopens a historical chat (optionally replacing an empty source tab), dismisses active modal
/// dialogs on success, and emits an optional success or error toast.
pub(super) fn reopen_chat_and_dismiss<V: 'static>(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: &ChatId,
    replace_chat_id: Option<&ChatId>,
    success_toast_key: Option<&'static str>,
    error_title_key: &'static str,
    cx: &mut Context<V>,
) {
    let task = store.update(cx, |store, cx| match replace_chat_id {
        Some(replace_id) => {
            store.reopen_chat_from_history_replacing_empty(chat_id, Some(replace_id), cx)
        }
        None => store.reopen_chat_from_history(chat_id, cx),
    });

    let overlays = overlays.clone();

    cx.spawn(async move |_this, cx| {
        let result = task.await;

        cx.update(|cx| match result {
            Ok(_) => {
                overlays.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);

                    if let Some(toast_key) = success_toast_key {
                        let msg = translate_in_app(cx, toast_key);
                        overlays.push_toast(ToastTone::Success, msg, None, cx);
                    }
                });
            }
            Err(err) => {
                let title = translate_in_app(cx, error_title_key);
                overlays.toast_err(title, Some(SharedString::from(err.to_string())), cx);
            }
        });
    })
    .detach();
}

/// Checks whether `raw.trim()` matches `cached_lower` ASCII case-insensitively without allocating.
pub(super) fn eq_trimmed_ascii_lower(raw: &str, cached_lower: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == cached_lower.len()
        && trimmed
            .bytes()
            .zip(cached_lower.bytes())
            .all(|(lhs, rhs)| lhs.to_ascii_lowercase() == rhs)
}

/// Formats a byte count using integer bytes, integer KB, and one-decimal MB.
///
/// Unlike `nmd_base::format::format_byte_size` (which formats KB with one decimal place and
/// scales up to GB), settings progress bars and session badges keep whole-number KB to reduce
/// width jitter on live download rates and compact metadata rows.
pub(super) fn format_compact_byte_size(bytes: f64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;

    if !bytes.is_finite() || bytes <= 0.0 {
        return "0 B".to_string();
    }

    if bytes >= MIB {
        format!("{:.1} MB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{:.0} KB", bytes / KIB)
    } else {
        format!("{bytes:.0} B")
    }
}

#[cfg(test)]
mod tests {
    use std::iter;

    use nmd_i18n::{ResolvedLocale, translate_for};

    use super::{SHARED_TOGGLE_PREFS, format_compact_byte_size};

    #[test]
    fn format_compact_byte_size_formats_bounds_and_units() {
        assert_eq!(format_compact_byte_size(0.0), "0 B");
        assert_eq!(format_compact_byte_size(-12.5), "0 B");
        assert_eq!(format_compact_byte_size(f64::NAN), "0 B");
        assert_eq!(format_compact_byte_size(f64::INFINITY), "0 B");
        assert_eq!(format_compact_byte_size(512.0), "512 B");
        assert_eq!(format_compact_byte_size(1024.0), "1 KB");
        assert_eq!(format_compact_byte_size(2560.0), "2 KB");
        assert_eq!(format_compact_byte_size(1024.0 * 1024.0), "1.0 MB");
        assert_eq!(format_compact_byte_size(1.5 * 1024.0 * 1024.0), "1.5 MB");
    }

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
