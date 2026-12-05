//! Root window view composed of three flat parallel `PaneSlot` islands.

mod content_pane;
mod sidebar_pane;
mod topbar_pane;

#[cfg(test)]
mod tests;

use std::time::Instant;

use gpui::{
    App, AppContext, Context, Entity, IntoElement, ParentElement, Render, Styled, Subscription,
    Window, WindowAppearance, div, px,
};
use nmt_protocol::state::ResolvedLocale;
use nmt_protocol::theme::{DiffPalettePreference, ThemeAppearance};
use nmt_ui::{ActiveTheme, PaneSlot, Theme, ThemeContrast, UiLocale, is_dark_window};

use self::content_pane::ContentPane;
use self::sidebar_pane::SidebarPane;
use self::topbar_pane::TopbarPane;
use crate::window::TITLEBAR_HEIGHT;

pub(crate) const SIDEBAR_WIDTH: f32 = 232.0;
pub(crate) const INSET_MARGIN: f32 = 8.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PreviewSection {
    #[default]
    Gallery,
    Settings,
    Baseline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum AppearanceChoice {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum LayoutPreset {
    KnowledgeWork,
    #[default]
    SoftwareEngineering,
}

pub(crate) struct MainViewState {
    pub active_section: PreviewSection,
    pub sidebar_open: bool,
    pub theme_id: &'static str,
    pub appearance_choice: AppearanceChoice,
    pub system_appearance: WindowAppearance,
    pub contrast: ThemeContrast,
    pub accent_override: Option<&'static str>,
    pub layout_preset: LayoutPreset,
    pub queued_behavior_index: usize,
    pub send_shortcut_index: usize,
    pub auto_scroll: bool,
    pub notifications_enabled: bool,
}

impl MainViewState {
    pub fn new(system_appearance: WindowAppearance) -> Self {
        Self {
            active_section: PreviewSection::Gallery,
            sidebar_open: true,
            theme_id: "default",
            appearance_choice: AppearanceChoice::System,
            system_appearance,
            contrast: ThemeContrast::Default,
            accent_override: None,
            layout_preset: LayoutPreset::SoftwareEngineering,
            queued_behavior_index: 0,
            send_shortcut_index: 0,
            auto_scroll: true,
            notifications_enabled: true,
        }
    }

    pub fn resolved_appearance(&self) -> ThemeAppearance {
        match self.appearance_choice {
            AppearanceChoice::System => {
                if is_dark_window(self.system_appearance) {
                    ThemeAppearance::Dark
                } else {
                    ThemeAppearance::Light
                }
            }
            AppearanceChoice::Light => ThemeAppearance::Light,
            AppearanceChoice::Dark => ThemeAppearance::Dark,
        }
    }

    pub fn apply_theme(&self, cx: &mut App) {
        let resolved = Theme::resolve_builtin(
            self.theme_id,
            self.resolved_appearance(),
            self.contrast,
            self.accent_override,
            DiffPalettePreference::FollowTheme,
        );

        cx.set_global(resolved);
    }

    pub fn toggle_quick_appearance(&mut self, cx: &mut Context<Self>) {
        self.appearance_choice = match self.resolved_appearance() {
            ThemeAppearance::Light => AppearanceChoice::Dark,
            ThemeAppearance::Dark => AppearanceChoice::Light,
        };

        self.apply_theme(cx);

        cx.notify();
    }

    pub fn toggle_locale(&mut self, cx: &mut Context<Self>) {
        let next = match cx
            .try_global::<UiLocale>()
            .map_or(ResolvedLocale::En, |locale| locale.0)
        {
            ResolvedLocale::En => ResolvedLocale::ZhCn,
            ResolvedLocale::ZhCn => ResolvedLocale::En,
        };

        UiLocale::set(cx, next);

        cx.notify();
    }
}

/// Top-level application view hosted by the main desktop window.
pub struct MainView {
    state: Entity<MainViewState>,
    sidebar_open: bool,
    topbar: Entity<TopbarPane>,
    sidebar: Entity<SidebarPane>,
    content: Entity<ContentPane>,
    _subscriptions: Vec<Subscription>,
}

impl MainView {
    /// Creates the root view, parallel cached panes, and Tokio runtime probe.
    pub fn new(started_at: Instant, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance = window.appearance();
        let state = cx.new(|_| MainViewState::new(appearance));
        let topbar = cx.new(|cx| TopbarPane::new(state.clone(), cx));
        let sidebar = cx.new(|cx| SidebarPane::new(state.clone(), cx));
        let content = cx.new(|cx| ContentPane::new(started_at, state.clone(), cx));

        let state_sub = cx.observe(&state, |this, state, cx| {
            let open = state.read(cx).sidebar_open;

            if this.sidebar_open != open {
                this.sidebar_open = open;

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| {
            cx.notify();
        });

        Self {
            state,
            sidebar_open: true,
            topbar,
            sidebar,
            content,
            _subscriptions: vec![state_sub, theme_sub],
        }
    }

    pub fn tokio_ready(&self, cx: &App) -> bool {
        self.content.read(cx).tokio_ready()
    }

    pub fn active_section(&self, cx: &App) -> PreviewSection {
        self.state.read(cx).active_section
    }

    pub fn set_section(&self, section: PreviewSection, cx: &mut App) {
        self.state.update(cx, |state, cx| {
            state.active_section = section;

            cx.notify();
        });
    }

    pub fn toggle_quick_appearance(&self, cx: &mut App) {
        self.state.update(cx, |state, cx| {
            state.toggle_quick_appearance(cx);
        });
    }

    pub fn toggle_locale(&self, cx: &mut App) {
        self.state.update(cx, |state, cx| {
            state.toggle_locale(cx);
        });
    }
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let mut body = div().flex().flex_1().min_h_0().w_full();

        if self.sidebar_open {
            body = body.child(PaneSlot::width(self.sidebar.clone(), px(SIDEBAR_WIDTH)));
        }

        body = body.child(PaneSlot::fill(self.content.clone()));

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.bg_frame)
            .text_color(theme.fg_primary)
            .child(PaneSlot::height(self.topbar.clone(), px(TITLEBAR_HEIGHT)))
            .child(body)
    }
}
