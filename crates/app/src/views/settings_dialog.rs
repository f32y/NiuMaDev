//! Two-column modal Settings dialog backed by persisted `AppPreferences`, specialized section
//! panels, and runtime/storage diagnostics.

use std::any::Any;
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[cfg(test)]
use gpui::point;
use gpui::{
    AnyElement, App, AppContext, Context, ElementId, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Pixels, Render, ScrollHandle, SharedString,
    Size, Styled, Subscription, WeakEntity, Window, div, px,
};
use nmd_i18n::{tr, translate_in_app};
use nmd_ui::{
    ActiveTheme, Icon, IconButton, IconName, Kbd, ModalDialog, ModalResizeConfig,
    OVERLAY_PRIORITY_DIALOG, RailItem, ScrollArea, StyledExt, UiSize, dismiss_active_select,
    ensure_system_fonts_loaded, h_between, h_between_gap, h_stack, text_el, v_flex, v_stack,
};

use crate::app_state::AppState;
use crate::shortcuts::{ACTION_NAV_OPEN_SETTINGS, shortcut_display_label};
use crate::update::UpdaterController;
use crate::views::ShellOverlayState;
use crate::views::settings_about::AboutSettingsPanel;
use crate::views::settings_appearance::AppearanceSettingsPanel;
use crate::views::settings_chat_recap::ChatRecapSettingsPanel;
use crate::views::settings_general::GeneralSettingsPanel;
use crate::views::settings_mcp::McpSettingsPanel;
use crate::views::settings_memory_panel::MemoryDiagnosticsPanel;
use crate::views::settings_notifications::NotificationsSettingsPanel;
use crate::views::settings_providers::ProvidersSettingsPanel;
use crate::views::settings_remote::RemoteSettingsPanel;
use crate::views::settings_sessions::ExternalSessionsSettingsPanel;
use crate::views::settings_shortcuts::ShortcutsSettingsPanel;
use crate::views::settings_terminal::TerminalSettingsPanel;
use crate::views::settings_token_stats::TokenStatsSettingsPanel;
use crate::views::settings_usage::UsageSettingsPanel;
use crate::views::settings_workspaces::WorkspacesSettingsPanel;
use crate::views::shell_overlays::SettingsTarget;
use crate::views::view_helpers::observe_active_theme_locale;
use crate::views::workspace_view::WorkspaceView;

const SETTINGS_BACKDROP_PADDING_PX: f32 = 28.0;
const SETTINGS_MIN_WIDTH_PX: f32 = 740.0;
const SETTINGS_MIN_HEIGHT_PX: f32 = 520.0;
const SETTINGS_DEFAULT_MIN_WIDTH_PX: f32 = 980.0;
const SETTINGS_DEFAULT_MAX_WIDTH_PX: f32 = 1360.0;
const SETTINGS_DEFAULT_MIN_HEIGHT_PX: f32 = 660.0;
const SETTINGS_DEFAULT_MAX_HEIGHT_PX: f32 = 940.0;
const SETTINGS_VIEWPORT_WIDTH_RATIO: f32 = 0.82;
const SETTINGS_VIEWPORT_HEIGHT_RATIO: f32 = 0.84;
const SETTINGS_COMPACT_SIDEBAR_THRESHOLD_PX: f32 = 820.0;
const SETTINGS_SIDEBAR_WIDTH_PX: f32 = 200.0;
const SETTINGS_SIDEBAR_COMPACT_WIDTH_PX: f32 = 176.0;

/// Resolves the Settings modal dimensions against the current window viewport.
///
/// When no user-dragged `custom_size` is active, the dialog scales proportionally with the window
/// within comfortable defaults; in all modes it stays clamped within the available viewport.
fn resolve_settings_dialog_size(
    viewport: Size<Pixels>,
    custom_size: Option<Size<Pixels>>,
) -> (Pixels, Pixels) {
    let avail_w = (f32::from(viewport.width) - SETTINGS_BACKDROP_PADDING_PX * 2.0).max(320.0);
    let avail_h = (f32::from(viewport.height) - SETTINGS_BACKDROP_PADDING_PX * 2.0).max(320.0);

    let (desired_w, desired_h) = match custom_size {
        Some(custom) => (
            f32::from(custom.width).max(SETTINGS_MIN_WIDTH_PX),
            f32::from(custom.height).max(SETTINGS_MIN_HEIGHT_PX),
        ),
        None => (
            (f32::from(viewport.width) * SETTINGS_VIEWPORT_WIDTH_RATIO)
                .clamp(SETTINGS_DEFAULT_MIN_WIDTH_PX, SETTINGS_DEFAULT_MAX_WIDTH_PX),
            (f32::from(viewport.height) * SETTINGS_VIEWPORT_HEIGHT_RATIO).clamp(
                SETTINGS_DEFAULT_MIN_HEIGHT_PX,
                SETTINGS_DEFAULT_MAX_HEIGHT_PX,
            ),
        ),
    };

    (
        px(desired_w.min(avail_w).round()),
        px(desired_h.min(avail_h).round()),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsNavGroup {
    Top,
    Agent,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SectionLayout {
    Scrollable,
    FullBleed,
}

struct SettingsPanelContext {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    updater: Entity<UpdaterController>,
    workspace: WeakEntity<WorkspaceView>,
    cold_start_duration: Duration,
}

pub(crate) struct SettingsSectionSpec {
    pub(crate) section: SettingsSection,
    pub(crate) key: &'static str,
    pub(crate) group: SettingsNavGroup,
    pub(crate) icon: IconName,
    pub(crate) title_key: &'static str,
    pub(crate) layout: SectionLayout,
    pub(crate) close_popovers_only_when_active: bool,
    create_panel: fn(&SettingsPanelContext, &mut App) -> SettingsPanelHandle,
}

/// Uniform lifecycle hooks implemented by every section panel hosted in `SettingsDialog`.
trait SettingsPanel: Sized + 'static {
    fn on_panel_activated(&mut self, _cx: &mut Context<Self>) {}

    fn on_panel_deactivated(&mut self, _cx: &mut Context<Self>) {}

    fn on_panel_navigate(
        &mut self,
        _target: &SettingsTarget,
        entering: bool,
        cx: &mut Context<Self>,
    ) {
        if entering {
            self.on_panel_activated(cx);
        }
    }

    fn flush_panel_pending_saves(&mut self, _cx: &mut Context<Self>) {}

    fn close_panel_transient_popovers(&mut self, _cx: &mut Context<Self>) {}

    fn dismiss_panel_submodal(&mut self, _cx: &mut Context<Self>) -> bool {
        false
    }
}

macro_rules! define_settings_sections {
    (@hook activate) => { fn on_panel_activated(&mut self, cx: &mut Context<Self>) { self.on_activated(cx); } };
    (@hook deactivate) => { fn on_panel_deactivated(&mut self, _cx: &mut Context<Self>) { self.on_deactivated(); } };
    (@hook flush) => { fn flush_panel_pending_saves(&mut self, cx: &mut Context<Self>) { self.flush_pending_saves(cx); } };
    (@hook popovers) => { fn close_panel_transient_popovers(&mut self, cx: &mut Context<Self>) { self.close_transient_popovers(cx); } };
    (@hook submodal) => { fn dismiss_panel_submodal(&mut self, cx: &mut Context<Self>) -> bool { self.dismiss_active_submodal(cx) } };
    (@hook navigate_sessions) => {
        fn on_panel_navigate(&mut self, target: &SettingsTarget, entering: bool, cx: &mut Context<Self>) {
            let workspace = match target {
                SettingsTarget::Sessions(id) => id.clone(),
                _ => None,
            };
            self.activate(workspace, entering, cx);
        }
    };
    (@hook navigate_provider) => {
        fn on_panel_navigate(&mut self, target: &SettingsTarget, entering: bool, cx: &mut Context<Self>) {
            if entering {
                self.on_panel_activated(cx);
            }
            if let SettingsTarget::Provider(id) = target {
                self.select_provider(id.clone(), cx);
            }
        }
    };
    (@hook navigate_workspace) => {
        fn on_panel_navigate(&mut self, target: &SettingsTarget, entering: bool, cx: &mut Context<Self>) {
            if entering {
                self.on_panel_activated(cx);
            }
            if let SettingsTarget::Workspace(id) = target {
                self.select_workspace(id.clone(), cx);
            }
        }
    };
    (@ctor $ty:ty) => {
        |c: &SettingsPanelContext, cx: &mut App| SettingsPanelHandle::new(cx.new(|cx| <$ty>::new(c.store.clone(), c.overlays.clone(), cx)))
    };
    (@ctor $ty:ty, $( $extra:ident ),+ ) => {
        |c: &SettingsPanelContext, cx: &mut App| SettingsPanelHandle::new(cx.new(|cx| <$ty>::new(c.store.clone(), c.overlays.clone(), $( c.$extra.clone(), )+ cx)))
    };
    (@impl $ty:ty ; [ $($hook:ident),* ]) => {
        impl SettingsPanel for $ty { $( define_settings_sections!(@hook $hook); )* }
    };
    (@test_fn $section:ident, $ty:ty ;) => {};
    (@test_fn $section:ident, $ty:ty ; $accessor:ident) => {
        #[cfg(test)]
        pub(crate) fn $accessor(&mut self, cx: &mut Context<Self>) -> Entity<$ty> {
            self.panel_as(SettingsSection::$section, cx)
        }
    };
    ( $(
        $( #[$meta:meta] )*
        $variant:ident ($key:literal, $group:ident, $icon:ident, $title:literal, $layout:ident, $close_active:literal)
            => $panel:ident $( ( $( $extra:ident ),+ ) )? [ $( $hook:ident ),* ] $( @ $accessor:ident )? ;
    )* ) => {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
        pub(crate) enum SettingsSection { $( $( #[$meta] )* $variant, )* }

        impl SettingsSection {
            pub(crate) const ALL: &'static [SettingsSectionSpec] = &[
                $( SettingsSectionSpec {
                    section: Self::$variant,
                    key: $key,
                    group: SettingsNavGroup::$group,
                    icon: IconName::$icon,
                    title_key: $title,
                    layout: SectionLayout::$layout,
                    close_popovers_only_when_active: $close_active,
                    create_panel: define_settings_sections!(@ctor $panel $(, $( $extra ),+ )?),
                }, )*
            ];

            pub(crate) const fn spec(self) -> &'static SettingsSectionSpec { &Self::ALL[self as usize] }
            fn in_group(group: SettingsNavGroup) -> impl Iterator<Item = Self> {
                Self::ALL.iter().filter(move |s| s.group == group).map(|s| s.section)
            }
            const fn is_agent_child(self) -> bool { matches!(self.spec().group, SettingsNavGroup::Agent) }
            const fn is_full_bleed(self) -> bool { matches!(self.spec().layout, SectionLayout::FullBleed) }
            const fn icon(self) -> IconName { self.spec().icon }
            fn label(self, cx: &App) -> SharedString { translate_in_app(cx, self.spec().title_key) }
        }

        $( define_settings_sections!(@impl $panel ; [ $( $hook ),* ]); )*

        #[cfg(test)]
        impl SettingsDialog {
            $( define_settings_sections!(@test_fn $variant, $panel ; $( $accessor )?); )*
        }
    };
}

define_settings_sections! {
    #[default]
    General       ("general",       Top,    SlidersHorizontal, "settings.general",       Scrollable, false) => GeneralSettingsPanel [activate];
    Appearance    ("appearance",    Top,    Palette,           "settings.appearance",    Scrollable, true)  => AppearanceSettingsPanel [activate, popovers, submodal] @ appearance_panel_for_test;
    Notifications ("notifications", Top,    Bell,              "settings.notifications", Scrollable, false) => NotificationsSettingsPanel [activate, flush] @ notifications_panel_for_test;
    Shortcuts     ("shortcuts",     Top,    Keyboard,          "settings.shortcuts",     Scrollable, false) => ShortcutsSettingsPanel [popovers, submodal] @ shortcuts_panel_for_test;
    Workspaces    ("workspaces",    Top,    Folder,            "settings.workspaces",    FullBleed,  false) => WorkspacesSettingsPanel [activate, popovers, submodal, navigate_workspace] @ workspaces_panel_for_test;
    Terminal      ("terminal",      Top,    Terminal,          "settings.terminal",      Scrollable, false) => TerminalSettingsPanel [activate] @ terminal_panel_for_test;
    Remote        ("remote",        Top,    Globe,             "settings.remote",        Scrollable, false) => RemoteSettingsPanel [activate, deactivate] @ remote_panel_for_test;
    Providers     ("providers",     Agent,  Layers,            "settings.providers",     FullBleed,  false) => ProvidersSettingsPanel [activate, flush, submodal, navigate_provider] @ providers_panel_for_test;
    Sessions      ("sessions",      Agent,  History,           "settings.sessions",      FullBleed,  false) => ExternalSessionsSettingsPanel [navigate_sessions] @ sessions_panel_for_test;
    Mcp           ("mcp",           Agent,  Wrench,            "settings.mcp",           Scrollable, false) => McpSettingsPanel [activate, submodal] @ mcp_panel_for_test;
    ChatRecap     ("chat_recap",    Agent,  CalendarDays,      "settings.chat_recap",    Scrollable, false) => ChatRecapSettingsPanel [activate, deactivate] @ chat_recap_panel_for_test;
    TokenStats    ("token_stats",   Agent,  BarChart3,         "settings.token_stats",   Scrollable, false) => TokenStatsSettingsPanel [activate];
    Usage         ("usage",         Agent,  Gauge,             "settings.usage",         Scrollable, false) => UsageSettingsPanel [activate, deactivate];
    Diagnostics   ("diagnostics",   Bottom, Cpu,               "settings.diagnostics",   Scrollable, false) => MemoryDiagnosticsPanel(workspace, cold_start_duration) [activate, deactivate];
    About         ("about",         Bottom, Info,              "settings.about",         Scrollable, false) => AboutSettingsPanel(updater) [];
}

/// Type-erased registry entry owning a lazily allocated settings section panel.
struct SettingsPanelHandle {
    entity: Box<dyn Any>,
    render: fn(&dyn Any) -> AnyElement,
    navigate: fn(&dyn Any, &SettingsTarget, bool, &mut App),
    deactivate: fn(&dyn Any, &mut App),
    flush: fn(&dyn Any, &mut App),
    close_popovers: fn(&dyn Any, &mut App),
    dismiss_submodal: fn(&dyn Any, &mut App) -> bool,
}

impl SettingsPanelHandle {
    fn new<T: SettingsPanel + Render>(entity: Entity<T>) -> Self {
        fn unwrap_entity<T: 'static>(any: &dyn Any) -> &Entity<T> {
            any.downcast_ref::<Entity<T>>()
                .expect("settings panel handle type matches registration")
        }

        Self {
            entity: Box::new(entity),
            render: |any| unwrap_entity::<T>(any).clone().into_any_element(),
            navigate: |any, target, entering, cx| {
                unwrap_entity::<T>(any).update(cx, |panel, cx| {
                    panel.on_panel_navigate(target, entering, cx)
                });
            },
            deactivate: |any, cx| {
                unwrap_entity::<T>(any).update(cx, |panel, cx| panel.on_panel_deactivated(cx));
            },
            flush: |any, cx| {
                unwrap_entity::<T>(any).update(cx, |panel, cx| panel.flush_panel_pending_saves(cx));
            },
            close_popovers: |any, cx| {
                unwrap_entity::<T>(any)
                    .update(cx, |panel, cx| panel.close_panel_transient_popovers(cx));
            },
            dismiss_submodal: |any, cx| {
                unwrap_entity::<T>(any).update(cx, |panel, cx| panel.dismiss_panel_submodal(cx))
            },
        }
    }

    #[cfg(test)]
    fn downcast<T: 'static>(&self) -> Entity<T> {
        self.entity
            .downcast_ref::<Entity<T>>()
            .expect("settings panel handle type matches section")
            .clone()
    }

    fn render(&self) -> AnyElement {
        (self.render)(self.entity.as_ref())
    }

    fn navigate(&self, target: &SettingsTarget, entering: bool, cx: &mut App) {
        (self.navigate)(self.entity.as_ref(), target, entering, cx);
    }

    fn deactivate(&self, cx: &mut App) {
        (self.deactivate)(self.entity.as_ref(), cx);
    }

    fn flush(&self, cx: &mut App) {
        (self.flush)(self.entity.as_ref(), cx);
    }

    fn close_popovers(&self, cx: &mut App) {
        (self.close_popovers)(self.entity.as_ref(), cx);
    }

    fn dismiss_submodal(&self, cx: &mut App) -> bool {
        (self.dismiss_submodal)(self.entity.as_ref(), cx)
    }
}

pub(crate) struct SettingsDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    updater: Entity<UpdaterController>,
    workspace: WeakEntity<WorkspaceView>,
    panels: HashMap<SettingsSection, SettingsPanelHandle>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    section: SettingsSection,
    applied_settings_request_seq: u64,
    was_open: bool,
    custom_size: Option<Size<Pixels>>,
    cold_start_duration: Duration,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsDialog {
    pub fn new(
        started_at: Instant,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        updater: Entity<UpdaterController>,
        workspace: WeakEntity<WorkspaceView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let cold_start_duration = started_at.elapsed();
        let mut last_data_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            let data_rev = store.read(cx).settings_revision();

            if data_rev == last_data_revision {
                return;
            }

            last_data_revision = data_rev;

            if this.was_open {
                cx.notify();
            }
        });

        let overlay_sub = cx.observe(&overlays, |this, _overlays, cx| {
            this.sync_from_overlays(cx);
        });

        let [theme_sub, locale_sub] = observe_active_theme_locale(cx, |this| this.was_open);

        Self {
            store,
            overlays,
            updater,
            workspace,
            panels: HashMap::new(),
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            section: SettingsSection::General,
            applied_settings_request_seq: 0,
            was_open: false,
            custom_size: None,
            cold_start_duration,
            _subscriptions: vec![store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    fn apply_custom_size(&mut self, next: Size<Pixels>, cx: &mut Context<Self>) {
        if let Some(current) = self.custom_size
            && (f32::from(current.width) - f32::from(next.width)).abs() < 0.5
            && (f32::from(current.height) - f32::from(next.height)).abs() < 0.5
        {
            return;
        }

        dismiss_active_select(cx);
        self.custom_size = Some(next);
        cx.notify();
    }

    fn reset_custom_size(&mut self, cx: &mut Context<Self>) {
        if self.custom_size.take().is_some() {
            dismiss_active_select(cx);
            cx.notify();
        }
    }

    fn panel_context(&self) -> SettingsPanelContext {
        SettingsPanelContext {
            store: self.store.clone(),
            overlays: self.overlays.clone(),
            updater: self.updater.clone(),
            workspace: self.workspace.clone(),
            cold_start_duration: self.cold_start_duration,
        }
    }

    fn ensure_panel(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) -> &SettingsPanelHandle {
        if !self.panels.contains_key(&section) {
            let ctx = self.panel_context();
            let handle = (section.spec().create_panel)(&ctx, cx);
            self.panels.insert(section, handle);
        }

        self.panels
            .get(&section)
            .expect("settings panel inserted before lookup")
    }

    #[cfg(test)]
    fn panel_as<T: 'static>(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) -> Entity<T> {
        self.ensure_panel(section, cx).downcast::<T>()
    }

    fn sync_from_overlays(&mut self, cx: &mut Context<Self>) {
        let (is_open, pending_target) = {
            let state = self.overlays.read(cx);
            let pending = state
                .settings_request()
                .filter(|(seq, _)| *seq != self.applied_settings_request_seq)
                .cloned();
            (state.is_settings_open(), pending)
        };

        if is_open {
            if let Some((seq, target)) = pending_target {
                self.applied_settings_request_seq = seq;
                self.navigate_to(target, cx);
            } else if !self.was_open {
                self.select_section(self.section, cx);
            }

            self.was_open = true;
        } else if self.was_open {
            self.was_open = false;
            self.close_all_transient_popovers(cx);

            if let Some(panel) = self.panels.get(&self.section) {
                panel.flush(cx);
            }

            for panel in self.panels.values() {
                panel.deactivate(cx);
            }

            cx.notify();
        }
    }

    pub fn focus_on_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_from_overlays(cx);
        ensure_system_fonts_loaded(cx, false);
        window.focus(&self.focus_handle, cx);
    }

    fn close_all_transient_popovers(&mut self, cx: &mut Context<Self>) {
        dismiss_active_select(cx);

        // Some panels commit font inputs on close; hidden inputs can predate a zoom.
        for (&section, panel) in &self.panels {
            if !section.spec().close_popovers_only_when_active || self.section == section {
                panel.close_popovers(cx);
            }
        }
    }

    fn leave_section(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.panels.get(&self.section) {
            panel.flush(cx);
            panel.deactivate(cx);
        }

        self.close_all_transient_popovers(cx);
    }

    fn select_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if self.was_open && self.section == section {
            return;
        }
        self.navigate_to(SettingsTarget::Section(section), cx);
    }

    fn navigate_to(&mut self, target: SettingsTarget, cx: &mut Context<Self>) {
        let section = match &target {
            SettingsTarget::Section(section) => *section,
            SettingsTarget::Provider(_) => SettingsSection::Providers,
            SettingsTarget::Workspace(_) => SettingsSection::Workspaces,
            SettingsTarget::Sessions(_) => SettingsSection::Sessions,
        };

        let entering = !self.was_open || self.section != section;

        if entering {
            if self.was_open {
                self.leave_section(cx);
            }
            self.section = section;
            self.overlays.read(cx).set_active_settings_section(section);
            cx.notify();
        }

        self.ensure_panel(section, cx)
            .navigate(&target, entering, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_section_for_test(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) {
        self.select_section(section, cx);
    }

    #[cfg(test)]
    pub(crate) fn section(&self) -> SettingsSection {
        self.section
    }

    #[cfg(test)]
    pub(crate) fn initialized_panel_count_for_test(&self) -> usize {
        self.panels.len()
    }

    #[cfg(test)]
    pub(crate) fn scroll_to_bottom_for_test(&self, cx: &mut Context<Self>) {
        self.scroll_handle
            .set_offset(point(px(0.0), -self.scroll_handle.max_offset().y));
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn scroll_to_offset_y_for_test(&self, y: gpui::Pixels, cx: &mut Context<Self>) {
        self.scroll_handle.set_offset(point(px(0.0), -y));
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn scroll_offset_y_for_test(&self) -> f32 {
        f32::from(self.scroll_handle.offset().y)
    }

    #[cfg(test)]
    pub(crate) fn scroll_max_y_for_test(&self) -> f32 {
        f32::from(self.scroll_handle.max_offset().y)
    }
}

impl Render for SettingsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_open = self.overlays.read(cx).is_settings_open();
        let (modal_width, modal_height) =
            resolve_settings_dialog_size(window.viewport_size(), self.custom_size);

        let sidebar_width = if f32::from(modal_width) < SETTINGS_COMPACT_SIDEBAR_THRESHOLD_PX {
            px(SETTINGS_SIDEBAR_COMPACT_WIDTH_PX)
        } else {
            px(SETTINGS_SIDEBAR_WIDTH_PX)
        };

        let content_body: AnyElement = if !is_open {
            div().into_any_element()
        } else if self.section.is_full_bleed() {
            let full_bleed_panel = self.ensure_panel(self.section, cx).render();

            div()
                .flex_min_w_0()
                .min_h_0()
                .child(full_bleed_panel)
                .into_any_element()
        } else {
            let section_body = self.ensure_panel(self.section, cx).render();

            ScrollArea::new("settings-modal-scroll", self.scroll_handle.clone())
                .pad_xy(24.0, 20.0)
                .child(section_body)
                .into_any_element()
        };

        let theme = cx.theme();
        let overlays_dismiss = self.overlays.clone();
        let overlays_close = self.overlays.clone();
        let self_entity = cx.entity().clone();
        let self_resize = self_entity.clone();
        let self_reset = self_entity.clone();

        let shortcut_key = shortcut_display_label(ACTION_NAV_OPEN_SETTINGS, cx);

        let mut nav_list = ScrollArea::fill("settings-nav-scroll")
            .debug_selector(|| "settings-nav-scroll".to_string())
            .gap(px(1.0))
            .px(px(10.0))
            .pb(px(4.0));

        let build_nav_item = |section: SettingsSection, cx: &Context<Self>| {
            let active = self.section == section;

            RailItem::new(
                (ElementId::from("settings-nav-item"), section.spec().key),
                section.label(cx),
            )
            .debug_selector(move || format!("settings-nav-item:{section:?}"))
            .leading_icon(section.icon())
            .selected(active)
            .muted(!active)
            .compact()
            .on_click(cx.listener(move |this, _event, window, cx| {
                this.select_section(section, cx);
                window.focus(&this.focus_handle, cx);
            }))
        };

        for section in SettingsSection::in_group(SettingsNavGroup::Top) {
            nav_list = nav_list.child(build_nav_item(section, cx));
        }

        let agent_active = self.section.is_agent_child();

        let agent_header_fg = if agent_active {
            theme.fg_primary
        } else {
            theme.fg_muted
        };

        let mut agent_children = v_stack(1.0)
            .ml(px(14.0))
            .pl(px(8.0))
            .border_l_1()
            .border_color(theme.border_subtle);

        for section in SettingsSection::in_group(SettingsNavGroup::Agent) {
            agent_children = agent_children.child(build_nav_item(section, cx));
        }

        nav_list = nav_list.child(
            v_stack(1.0)
                .pt(px(2.0))
                .pb(px(1.0))
                .child(
                    div()
                        .debug_selector(|| "settings-nav-group:Agent".to_string())
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .h(px(24.0))
                        .px(px(10.0))
                        .child(
                            Icon::new(IconName::Bot)
                                .size(px(15.0))
                                .color(agent_header_fg),
                        )
                        .child(
                            text_el(12.5, agent_header_fg, tr!(cx, "settings.agent"))
                                .font_weight(FontWeight::SEMIBOLD),
                        ),
                )
                .child(agent_children),
        );

        for section in SettingsSection::in_group(SettingsNavGroup::Bottom) {
            nav_list = nav_list.child(build_nav_item(section, cx));
        }

        let mut sidebar_footer = h_between()
            .flex_shrink_0()
            .pad_xy(14.0, 9.0)
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(text_el(11.0, theme.fg_muted, tr!(cx, "nav.settings")));

        if let Some(key_label) = shortcut_key {
            sidebar_footer = sidebar_footer.child(Kbd::new(key_label));
        }

        let sidebar = v_flex()
            .w(sidebar_width)
            .flex_shrink_0()
            .h_full()
            .rounded_l(px(15.0))
            .bg(theme.bg_frame)
            .border_r_1()
            .border_color(theme.border_subtle)
            .child(
                h_stack(8.0)
                    .flex_shrink_0()
                    .px(px(16.0))
                    .pt(px(14.0))
                    .pb(px(10.0))
                    .child(
                        Icon::new(IconName::Settings)
                            .size(px(15.0))
                            .color(theme.fg_muted),
                    )
                    .child(
                        text_el(14.0, theme.fg_primary, tr!(cx, "nav.settings"))
                            .font_weight(FontWeight::SEMIBOLD),
                    ),
            )
            .child(nav_list)
            .child(sidebar_footer);

        let content = v_flex()
            .flex_min_w_0()
            .h_full()
            .rounded_r(px(15.0))
            .bg(theme.bg_panel)
            .child(
                h_between_gap(12.0)
                    .pad_xy(24.0, 14.0)
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .child(
                        text_el(16.0, theme.fg_primary, self.section.label(cx))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        IconButton::new("settings-modal-close", IconName::X)
                            .size(UiSize::Sm)
                            .outline()
                            .rounded_full()
                            .on_click(move |_event, _window, cx| {
                                overlays_close.update(cx, |overlays, cx| {
                                    overlays.dismiss_dialogs(cx);
                                });
                            }),
                    ),
            )
            .child(content_body);

        let shell = div()
            .flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(sidebar)
            .child(content);

        ModalDialog::new("settings-modal")
            .width(modal_width)
            .height(modal_height)
            .backdrop_padding(px(SETTINGS_BACKDROP_PADDING_PX))
            .show_close_button(false)
            .bleed_body()
            .priority(OVERLAY_PRIORITY_DIALOG)
            .focus_handle(self.focus_handle.clone())
            .open(is_open)
            .resizable(ModalResizeConfig::new(
                px(SETTINGS_MIN_WIDTH_PX),
                px(SETTINGS_MIN_HEIGHT_PX),
            ))
            .on_resize(move |next_size, _window, cx| {
                self_resize.update(cx, |this, cx| this.apply_custom_size(next_size, cx));
            })
            .on_resize_reset(move |_window, cx| {
                self_reset.update(cx, |this, cx| this.reset_custom_size(cx));
            })
            .body(shell)
            .on_escape(move |_window, cx| {
                if dismiss_active_select(cx) {
                    return true;
                }

                self_entity.update(cx, |this, cx| {
                    this.panels
                        .get(&this.section)
                        .is_some_and(|panel| panel.dismiss_submodal(cx))
                })
            })
            .on_close(move |_window, cx| {
                overlays_dismiss.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gpui::{Modifiers, MouseButton, MouseDownEvent, TestAppContext, point, px, size};
    use nmd_i18n::{ResolvedLocale, translate_for};

    use super::{
        SETTINGS_BACKDROP_PADDING_PX, SETTINGS_DEFAULT_MAX_HEIGHT_PX,
        SETTINGS_DEFAULT_MAX_WIDTH_PX, SETTINGS_DEFAULT_MIN_HEIGHT_PX,
        SETTINGS_DEFAULT_MIN_WIDTH_PX, SETTINGS_MIN_HEIGHT_PX, SETTINGS_MIN_WIDTH_PX,
        SettingsSection, resolve_settings_dialog_size,
    };
    use crate::views::test_support::AppTestHarness;

    #[test]
    fn resolve_settings_dialog_size_adapts_to_viewport_and_clamps_custom_size() {
        // Minimum app window clamps cleanly inside viewport minus backdrop padding.
        let (w, h) = resolve_settings_dialog_size(size(px(720.0), px(480.0)), None);
        assert_eq!(f32::from(w), 720.0 - SETTINGS_BACKDROP_PADDING_PX * 2.0);
        assert_eq!(f32::from(h), 480.0 - SETTINGS_BACKDROP_PADDING_PX * 2.0);

        // Standard 1024x768 keeps comfortable default floor bounded by viewport.
        let (w, h) = resolve_settings_dialog_size(size(px(1024.0), px(768.0)), None);
        assert_eq!(f32::from(w), 1024.0 - SETTINGS_BACKDROP_PADDING_PX * 2.0);
        assert_eq!(f32::from(h), SETTINGS_DEFAULT_MIN_HEIGHT_PX);

        // Large 1920x1080 grows smoothly above default minimum and caps width at default max.
        let (w, h) = resolve_settings_dialog_size(size(px(1920.0), px(1080.0)), None);
        assert_eq!(f32::from(w), SETTINGS_DEFAULT_MAX_WIDTH_PX);
        assert!(f32::from(h) > SETTINGS_DEFAULT_MIN_HEIGHT_PX);
        assert!(f32::from(h) <= SETTINGS_DEFAULT_MAX_HEIGHT_PX);

        // Ultrawide caps adaptive height at default max as well.
        let (w, h) = resolve_settings_dialog_size(size(px(2560.0), px(1440.0)), None);
        assert_eq!(f32::from(w), SETTINGS_DEFAULT_MAX_WIDTH_PX);
        assert_eq!(f32::from(h), SETTINGS_DEFAULT_MAX_HEIGHT_PX);

        // User-dragged custom size can exceed adaptive max on large viewports and shrink down
        // to SETTINGS_MIN_* while still clamping cleanly when the window shrinks.
        let custom = Some(size(px(1500.0), px(980.0)));
        let (w, h) = resolve_settings_dialog_size(size(px(1920.0), px(1080.0)), custom);
        assert_eq!(f32::from(w), 1500.0);
        assert_eq!(f32::from(h), 980.0);

        let (w, h) = resolve_settings_dialog_size(size(px(900.0), px(620.0)), custom);
        assert_eq!(f32::from(w), 900.0 - SETTINGS_BACKDROP_PADDING_PX * 2.0);
        assert_eq!(f32::from(h), 620.0 - SETTINGS_BACKDROP_PADDING_PX * 2.0);

        let tiny_custom = Some(size(px(400.0), px(300.0)));
        let (w, h) = resolve_settings_dialog_size(size(px(1440.0), px(900.0)), tiny_custom);
        assert_eq!(f32::from(w), SETTINGS_MIN_WIDTH_PX);
        assert_eq!(f32::from(h), SETTINGS_MIN_HEIGHT_PX);

        let (w, h) = resolve_settings_dialog_size(size(px(1200.0), px(760.0)), None);
        assert!(f32::from(w) >= SETTINGS_DEFAULT_MIN_WIDTH_PX);
        assert!(f32::from(h) >= SETTINGS_DEFAULT_MIN_HEIGHT_PX);
    }

    #[test]
    fn settings_section_specs_have_unique_keys_and_valid_translations() {
        let mut keys = HashSet::new();

        for (index, spec) in SettingsSection::ALL.iter().enumerate() {
            assert_eq!(spec.section as usize, index);
            assert!(
                keys.insert(spec.key),
                "duplicate section key `{}`",
                spec.key
            );

            for locale in [ResolvedLocale::En, ResolvedLocale::ZhCn] {
                let translated = translate_for(locale, spec.title_key);
                assert!(
                    !translated.trim().is_empty() && translated.as_ref() != spec.title_key,
                    "missing translation for `{}` in {locale:?}",
                    spec.title_key
                );
            }
        }
    }

    #[gpui::test]
    async fn settings_dialog_instantiates_panels_lazily_on_first_visit(cx: &mut TestAppContext) {
        let mut h = AppTestHarness::new(cx);
        let overlays = h.overlays();
        let dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));

        // Cold start must allocate zero section panels before Settings is visited.
        assert_eq!(
            dialog.read_with(h.visual_cx, |d, _| d.initialized_panel_count_for_test()),
            0
        );

        // Opening General instantiates only GeneralSettingsPanel.
        overlays.update(h.visual_cx, |o, cx| o.open_settings(cx));
        h.park();
        assert_eq!(
            dialog.read_with(h.visual_cx, |d, _| d.initialized_panel_count_for_test()),
            1
        );

        // The left nav rail sits inside ScrollArea::fill and keeps the last item visible at 660px.
        let nav_bounds = h
            .bounds("settings-nav-scroll")
            .expect("settings-nav-scroll must mount");
        let about_bounds = h
            .bounds("settings-nav-item:About")
            .expect("settings-nav-item:About must mount");

        assert!(
            about_bounds.bottom() <= nav_bounds.bottom(),
            "About nav item must fit inside 660px settings nav viewport (about_bottom={:?}, nav_bottom={:?})",
            about_bounds.bottom(),
            nav_bounds.bottom()
        );

        // Visiting Providers allocates only ProvidersSettingsPanel.
        dialog.update(h.visual_cx, |d, cx| {
            d.set_section_for_test(SettingsSection::Providers, cx);
        });
        h.park();
        assert_eq!(
            dialog.read_with(h.visual_cx, |d, _| d.initialized_panel_count_for_test()),
            2
        );

        // Visiting MCP allocates only McpSettingsPanel.
        dialog.update(h.visual_cx, |d, cx| {
            d.set_section_for_test(SettingsSection::Mcp, cx);
        });
        h.park();
        assert_eq!(
            dialog.read_with(h.visual_cx, |d, _| d.initialized_panel_count_for_test()),
            3
        );
    }

    #[gpui::test]
    async fn settings_dialog_adapts_to_window_resize_and_supports_drag_resize_and_reset(
        cx: &mut TestAppContext,
    ) {
        let mut h = AppTestHarness::new(cx);
        h.visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
        let overlays = h.overlays();
        overlays.update(h.visual_cx, |o, cx| o.open_settings(cx));
        h.park();

        // 1. Expanding the window grows SettingsDialog adaptively.
        h.visual_cx.simulate_resize(size(px(1920.0), px(1080.0)));
        h.park();
        let large_bounds = h
            .bounds("modal-card:settings-modal")
            .expect("settings modal must render on large window");

        assert!(
            (f32::from(large_bounds.size.width) - SETTINGS_DEFAULT_MAX_WIDTH_PX).abs() <= 1.0,
            "expected adaptive width {}, got {:?}",
            SETTINGS_DEFAULT_MAX_WIDTH_PX,
            large_bounds.size
        );
        assert!(
            f32::from(large_bounds.size.height) >= 900.0,
            "expected adaptive height >= 900 on 1080p viewport, got {:?}",
            large_bounds.size
        );

        // 2. Shrinking the window contracts SettingsDialog to stay inside the viewport.
        h.visual_cx.simulate_resize(size(px(800.0), px(560.0)));
        h.park();
        let small_bounds = h
            .bounds("modal-card:settings-modal")
            .expect("settings modal must render on compact window");

        assert!(
            (f32::from(small_bounds.size.width) - (800.0 - SETTINGS_BACKDROP_PADDING_PX * 2.0))
                .abs()
                <= 1.0
        );
        assert!(
            (f32::from(small_bounds.size.height) - (560.0 - SETTINGS_BACKDROP_PADDING_PX * 2.0))
                .abs()
                <= 1.0
        );

        // 3. Dragging the SouthEast corner on a large window sets a custom size beyond the
        // adaptive cap without closing the modal.
        h.visual_cx.simulate_resize(size(px(1920.0), px(1080.0)));
        h.park();
        let before_drag = h
            .bounds("modal-card:settings-modal")
            .expect("settings modal bounds before drag");
        let corner = point(before_drag.right(), before_drag.bottom());
        h.visual_cx
            .simulate_mouse_down(corner, MouseButton::Left, Modifiers::none());

        h.visual_cx.simulate_mouse_move(
            point(corner.x + px(80.0), corner.y + px(35.0)),
            Some(MouseButton::Left),
            Modifiers::none(),
        );

        h.visual_cx.simulate_mouse_up(
            point(corner.x + px(80.0), corner.y + px(35.0)),
            MouseButton::Left,
            Modifiers::none(),
        );

        h.park();

        assert!(overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()));
        let after_drag = h
            .bounds("modal-card:settings-modal")
            .expect("settings modal bounds after drag");

        assert!(
            (f32::from(after_drag.size.width) - (f32::from(before_drag.size.width) + 160.0)).abs()
                <= 2.0,
            "expected symmetric corner drag width +160, before={:?}, after={:?}",
            before_drag.size,
            after_drag.size
        );
        assert!(
            (f32::from(after_drag.size.height) - (f32::from(before_drag.size.height) + 70.0)).abs()
                <= 2.0,
            "expected symmetric corner drag height +70, before={:?}, after={:?}",
            before_drag.size,
            after_drag.size
        );

        // 4. Shrinking then expanding the window clamps the custom size and restores it afterward.
        h.visual_cx.simulate_resize(size(px(900.0), px(620.0)));
        h.park();
        let clamped_custom = h
            .bounds("modal-card:settings-modal")
            .expect("clamped custom bounds");
        assert!(
            f32::from(clamped_custom.size.width)
                <= 900.0 - SETTINGS_BACKDROP_PADDING_PX * 2.0 + 1.0
        );

        h.visual_cx.simulate_resize(size(px(1920.0), px(1080.0)));
        h.park();
        let restored_custom = h
            .bounds("modal-card:settings-modal")
            .expect("restored custom bounds");
        assert!(
            (f32::from(restored_custom.size.width) - f32::from(after_drag.size.width)).abs() <= 1.0
        );
        assert!(
            (f32::from(restored_custom.size.height) - f32::from(after_drag.size.height)).abs()
                <= 1.0
        );

        // 5. Double-clicking an edge resets back to window-adaptive sizing.
        let reset_edge = point(restored_custom.right(), restored_custom.center().y);

        h.visual_cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: reset_edge,
            modifiers: Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });

        h.park();

        let after_reset = h
            .bounds("modal-card:settings-modal")
            .expect("bounds after reset");
        assert!(
            (f32::from(after_reset.size.width) - f32::from(before_drag.size.width)).abs() <= 1.0
        );
        assert!(
            (f32::from(after_reset.size.height) - f32::from(before_drag.size.height)).abs() <= 1.0
        );
    }
}
