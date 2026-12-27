//! Two-column modal Settings dialog backed by persisted `AppPreferences`, specialized section
//! panels, and runtime/storage diagnostics.

use std::any::Any;
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[cfg(test)]
use gpui::point;
use gpui::{
    AnyElement, App, AppContext, Context, ElementId, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, div, px,
};
use nmd_i18n::{tr, translate_in_app};
use nmd_ui::{
    ActiveTheme, Icon, IconButton, IconName, Kbd, ModalDialog, OVERLAY_PRIORITY_DIALOG, ScrollArea,
    StyledExt, UiSize, dismiss_active_select, ensure_system_fonts_loaded, h_between, h_between_gap,
    h_stack, text_el, trunc_text, v_flex, v_stack,
};

use crate::app_state::AppState;
use crate::shortcuts::{ACTION_NAV_OPEN_SETTINGS, shortcut_display_label};
use crate::update::UpdaterController;
use crate::views::ShellOverlayState;
use crate::views::settings_about::AboutSettingsPanel;
use crate::views::settings_appearance::AppearanceSettingsPanel;
use crate::views::settings_chat_recap::ChatRecapSettingsPanel;
use crate::views::settings_general::GeneralSettingsPanel;
use crate::views::settings_helpers::observe_active_theme_locale;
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
use crate::views::workspace_view::WorkspaceView;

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
            cold_start_duration,
            _subscriptions: vec![store_sub, overlay_sub, theme_sub, locale_sub],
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_open = self.overlays.read(cx).is_settings_open();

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
        let hover_bg = theme.bg_control_hover;
        let overlays_dismiss = self.overlays.clone();
        let overlays_close = self.overlays.clone();
        let self_entity = cx.entity().clone();

        let shortcut_key = shortcut_display_label(ACTION_NAV_OPEN_SETTINGS, cx);
        let mut nav_list = v_stack(2.0).flex_1().px(px(10.0));

        let build_nav_item = |section: SettingsSection, compact: bool, cx: &Context<Self>| {
            let active = self.section == section;

            let fg = if active {
                theme.fg_primary
            } else {
                theme.fg_muted
            };

            let mut item = div()
                .id((ElementId::from("settings-nav-item"), section.spec().key))
                .debug_selector(move || format!("settings-nav-item:{section:?}"))
                .flex()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .h(px(if compact { 29.0 } else { 32.0 }))
                .px(px(10.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.select_section(section, cx);

                    window.focus(&this.focus_handle, cx);
                }))
                .child(
                    Icon::new(section.icon())
                        .size(px(if compact { 14.0 } else { 15.0 }))
                        .color(fg),
                )
                .child(
                    trunc_text(if compact { 12.5 } else { 13.0 }, fg, section.label(cx))
                        .font_weight(if active {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        }),
                );

            if active {
                item = item.bg(theme.bg_control);
            }

            item
        };

        for section in SettingsSection::in_group(SettingsNavGroup::Top) {
            nav_list = nav_list.child(build_nav_item(section, false, cx));
        }

        let agent_active = self.section.is_agent_child();

        let agent_header_fg = if agent_active {
            theme.fg_primary
        } else {
            theme.fg_muted
        };

        let mut agent_children = v_stack(2.0)
            .ml(px(14.0))
            .pl(px(8.0))
            .border_l_1()
            .border_color(theme.border_subtle);

        for section in SettingsSection::in_group(SettingsNavGroup::Agent) {
            agent_children = agent_children.child(build_nav_item(section, true, cx));
        }

        nav_list = nav_list.child(
            v_stack(2.0)
                .pt(px(4.0))
                .pb(px(2.0))
                .child(
                    div()
                        .debug_selector(|| "settings-nav-group:Agent".to_string())
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .h(px(28.0))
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
            nav_list = nav_list.child(build_nav_item(section, false, cx));
        }

        let mut sidebar_footer = h_between()
            .pad_xy(14.0, 12.0)
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(text_el(11.0, theme.fg_muted, tr!(cx, "nav.settings")));

        if let Some(key_label) = shortcut_key {
            sidebar_footer = sidebar_footer.child(Kbd::new(key_label));
        }

        let sidebar = v_flex()
            .w(px(200.0))
            .flex_shrink_0()
            .h_full()
            .rounded_l(px(15.0))
            .bg(theme.bg_frame)
            .border_r_1()
            .border_color(theme.border_subtle)
            .child(
                h_stack(8.0)
                    .px(px(16.0))
                    .pt(px(18.0))
                    .pb(px(14.0))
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
            .width(px(980.0))
            .height(px(640.0))
            .backdrop_padding(px(28.0))
            .show_close_button(false)
            .bleed_body()
            .priority(OVERLAY_PRIORITY_DIALOG)
            .focus_handle(self.focus_handle.clone())
            .open(is_open)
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

    use gpui::TestAppContext;
    use nmd_i18n::{ResolvedLocale, translate_for};

    use super::SettingsSection;
    use crate::views::test_support::AppTestHarness;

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
}
