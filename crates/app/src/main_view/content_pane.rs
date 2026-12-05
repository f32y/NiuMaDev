use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use gpui_tokio::Tokio;
use nmt_profiling::memory::{MemorySnapshot, read_process_memory};
use nmt_protocol::state::{BusySubmitBehavior, ResolvedLocale, SendShortcut, ThemePreference};
use nmt_ui::{
    ActiveLocale, ActiveTheme, Badge, Banner, Button, Card, Checkbox, Chip, ChoiceCard,
    Collapsible, ColorSwatchPill, ConfirmDialog, ContextMenu, ContextMenuItem, ContextUsageRing,
    Disableable, IconButton, IconName, InsetCanvas, Kbd, ModalDialog, ProgressBar, ProviderIcon,
    ProviderLogo, Radio, Scrollbar, SegmentOption, SegmentedControl, Select, SelectAlign,
    SelectOption, Selectable, SettingFooterLink, SettingGroup, SettingRow, Slider, Spinner,
    StatusDot, SubmitShortcut, TextAreaView, TextInputEvent, TextInputView, Theme, ThemeContrast,
    ToastQueue, ToastTone, ToastViewport, ToggleSwitch, UiLocale, UiSize, UiTone, tooltip_text,
    tooltip_with_shortcut, tr,
};

use super::INSET_MARGIN;
use crate::app_store::{ActiveSurface, AppStore};
use crate::memory::{format_mib, reclaim_unused_memory};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum LayoutPreset {
    KnowledgeWork,
    #[default]
    SoftwareEngineering,
}

const ACCENT_SWATCHES: &[(&str, &str)] = &[
    ("#2F75C3", "Blue"),
    ("#10B981", "Emerald"),
    ("#8B5CF6", "Violet"),
    ("#F59E0B", "Amber"),
    ("#F43F5E", "Rose"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveSelect {
    GalleryPermission,
    SettingsLocalPermission,
    SettingsRemotePermission,
    SettingsThemePreset,
    SettingsMicrophone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveDialog {
    PreviewModal,
    DeleteConfirm,
}

pub(crate) struct ContentPane {
    store: Entity<AppStore>,
    scroll_handle: ScrollHandle,
    toasts: Entity<ToastQueue>,
    search_input: Entity<TextInputView>,
    text_input: Entity<TextInputView>,
    password_input: Entity<TextInputView>,
    prompt_area: Entity<TextAreaView>,
    cold_start_duration: Duration,
    memory_snapshot: Option<MemorySnapshot>,
    tokio_ready: bool,
    open_select: Option<ActiveSelect>,
    open_dialog: Option<ActiveDialog>,
    context_menu_pos: Option<Point<Pixels>>,
    toast_cycle: usize,
    volume_percent: f32,
    microphone_index: usize,
    gallery_select_index: usize,
    gallery_radio_index: usize,
    gallery_toggle: bool,
    gallery_checkbox: bool,
    gallery_segment: usize,
    gallery_collapsible_open: bool,
    local_permission_index: usize,
    remote_permission_index: usize,
    settings_advanced_open: bool,
    layout_preset: LayoutPreset,
    auto_scroll: bool,
    _tokio_probe_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl ContentPane {
    pub fn new(started_at: Instant, store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        let cold_start_duration = started_at.elapsed();
        let memory_snapshot = read_process_memory();
        let probe_task = Tokio::spawn(cx, async {});

        let _tokio_probe_task = cx.spawn(async move |pane, cx| {
            let ready = probe_task.await.is_ok();
            let refreshed_memory = read_process_memory();

            let _ = pane.update(cx, |this, cx| {
                this.tokio_ready = ready;
                this.memory_snapshot = refreshed_memory;

                cx.notify();
            });
        });

        let toasts = cx.new(|_| ToastQueue::new());

        let search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .placeholder("Search settings")
        });

        let text_input = cx.new(|cx| {
            TextInputView::new(cx)
                .placeholder("Type English or Chinese (IME), press Enter to test...")
        });

        let password_input = cx.new(|cx| {
            TextInputView::new(cx)
                .masked(true)
                .value("sk-nmt-demo-token")
                .placeholder("API token")
        });

        let prompt_area = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(2)
                .max_lines(6)
                .placeholder("Ask anything... (Shift+Enter for newline)")
        });

        let prompt_area_for_state = prompt_area.clone();

        let state_sub = cx.observe(&store, move |this, store, cx| {
            this.open_select = None;

            let shortcut = match store.read(cx).preferences().send_shortcut {
                SendShortcut::ModEnter => SubmitShortcut::CmdEnter,
                SendShortcut::Enter => SubmitShortcut::Enter,
            };

            prompt_area_for_state.update(cx, |area, cx| {
                area.set_submit_shortcut(shortcut, cx);
            });

            if store.read(cx).active_surface() != ActiveSurface::Workspace {
                cx.notify();
            }
        });

        let toasts_sub = cx.observe(&toasts, |_this, _toasts, cx| cx.notify());
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        let input_submit_sub =
            cx.subscribe(&text_input, |this, _input, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submit(value) = event {
                    let message = if value.is_empty() {
                        SharedString::new_static("(empty input)")
                    } else {
                        value.clone()
                    };

                    this.push_toast(ToastTone::Success, "Submitted TextInput", Some(message), cx);
                }
            });

        let area_submit_sub =
            cx.subscribe(&prompt_area, |this, _area, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submit(value) = event {
                    let preview = if value.is_empty() {
                        SharedString::new_static("(empty message)")
                    } else {
                        value.clone()
                    };

                    this.push_toast(ToastTone::Info, "Composer submitted", Some(preview), cx);
                }
            });

        Self {
            store,
            scroll_handle: ScrollHandle::new(),
            toasts,
            search_input,
            text_input,
            password_input,
            prompt_area,
            cold_start_duration,
            memory_snapshot,
            tokio_ready: false,
            open_select: None,
            open_dialog: None,
            context_menu_pos: None,
            toast_cycle: 0,
            volume_percent: 100.0,
            microphone_index: 0,
            gallery_select_index: 1,
            gallery_radio_index: 0,
            gallery_toggle: true,
            gallery_checkbox: true,
            gallery_segment: 0,
            gallery_collapsible_open: false,
            local_permission_index: 1,
            remote_permission_index: 3,
            settings_advanced_open: false,
            layout_preset: LayoutPreset::SoftwareEngineering,
            auto_scroll: true,
            _tokio_probe_task,
            _subscriptions: vec![
                state_sub,
                toasts_sub,
                theme_sub,
                locale_sub,
                input_submit_sub,
                area_submit_sub,
            ],
        }
    }

    pub fn tokio_ready(&self) -> bool {
        self.tokio_ready
    }

    fn push_toast(
        &mut self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        description: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.toasts.update(cx, |queue, cx| {
            queue.push(tone, title, description, cx);
        });
    }

    fn push_demo_toast(&mut self, cx: &mut Context<Self>) {
        let (tone, title, desc) = match self.toast_cycle % 4 {
            0 => (
                ToastTone::Info,
                "Synced workspace index",
                "Scanned 420 files in 9 ms.",
            ),
            1 => (
                ToastTone::Success,
                "Saved appearance preferences",
                "Onyx tokens applied across all panes.",
            ),
            2 => (
                ToastTone::Warning,
                "Context window at 78%",
                "Consider starting a fresh chat soon.",
            ),
            _ => (
                ToastTone::Error,
                "Command approval declined",
                "Operation cancelled before execution.",
            ),
        };

        self.toast_cycle += 1;

        self.push_toast(tone, title, Some(SharedString::new_static(desc)), cx);
    }

    fn set_open_select(&mut self, target: ActiveSelect, open: bool, cx: &mut Context<Self>) {
        if open {
            self.open_select = Some(target);
            self.context_menu_pos = None;
        } else if self.open_select == Some(target) {
            self.open_select = None;
        }

        cx.notify();
    }

    fn refresh_memory(&mut self, cx: &mut Context<Self>) {
        self.memory_snapshot = read_process_memory();

        cx.notify();
    }

    fn reclaim_and_refresh(&mut self, cx: &mut Context<Self>) {
        reclaim_unused_memory();

        self.memory_snapshot = read_process_memory();

        cx.notify();
    }

    fn render_gallery(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let collapsible_open = self.gallery_collapsible_open;
        let toggle_on = self.gallery_toggle;
        let checkbox_on = self.gallery_checkbox;
        let segment_idx = self.gallery_segment;
        let radio_idx = self.gallery_radio_index;
        let select_idx = self.gallery_select_index;
        let select_open = self.open_select == Some(ActiveSelect::GalleryPermission);
        let volume = self.volume_percent;

        let mut provider_grid = div().flex().flex_wrap().gap(px(8.0));

        for (index, logo) in ProviderLogo::ALL.iter().copied().enumerate() {
            let dot_hex = ACCENT_SWATCHES[index % ACCENT_SWATCHES.len()].0;

            provider_grid = provider_grid.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .bg(theme.bg_control)
                    .child(
                        ProviderIcon::new(Some(logo))
                            .size(px(16.0))
                            .accent_css(Some(dot_hex)),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(provider_logo_label(logo)),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(760.0))
            .gap(px(20.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_primary)
                                    .child(tr!(cx, "nav.gallery")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(Badge::new("55 Lucide").tone(UiTone::Neutral))
                                    .child(Badge::new("14 Providers").tone(UiTone::Accent))
                                    .child(Badge::new("IME + Overlays").tone(UiTone::Ok)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme.fg_muted)
                            .child(
                                "Onyx design primitives, Chinese IME inputs, modals, menus, toasts, and overlay scrollbars.",
                            ),
                    ),
            )
            .child(
                Card::new()
                    .padding(16.0)
                    .child(section_heading("Text Inputs, Search & Multi-line IME", theme))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .pt(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .gap(px(10.0))
                                    .w_full()
                                    .child(div().w(px(220.0)).child(self.search_input.clone()))
                                    .child(div().flex_1().child(self.text_input.clone())),
                            )
                            .child(div().w(px(260.0)).child(self.password_input.clone()))
                            .child(self.prompt_area.clone()),
                    ),
            )
            .child(
                Card::new()
                    .padding(16.0)
                    .child(section_heading("Overlays, Modals, Menus, Toasts & Slider", theme))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .pt(px(12.0))
                            .child(
                                Button::new("gallery-open-modal", "Open Modal")
                                    .primary()
                                    .tooltip(tooltip_with_shortcut("Open Antigravity modal", "Esc"))
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.open_dialog = Some(ActiveDialog::PreviewModal);

                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("gallery-open-confirm", "Confirm Delete")
                                    .danger()
                                    .icon(IconName::Trash)
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.open_dialog = Some(ActiveDialog::DeleteConfirm);

                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("gallery-open-toast", "Show Toast")
                                    .secondary()
                                    .icon(IconName::Bell)
                                    .tooltip(tooltip_text("Push a timed notification toast"))
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.push_demo_toast(cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("gallery-context-menu-zone")
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .h(px(32.0))
                                    .px(px(12.0))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(theme.border_strong)
                                    .bg(theme.bg_panel)
                                    .text_size(px(12.5))
                                    .text_color(theme.fg_secondary)
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();

                                            this.open_select = None;
                                            this.context_menu_pos = Some(event.position);

                                            cx.notify();
                                        }),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();

                                            this.open_select = None;
                                            this.context_menu_pos = Some(event.position);

                                            cx.notify();
                                        }),
                                    )
                                    .child("Click / Right-click Menu"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pt(px(14.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child("Volume"),
                            )
                            .child(
                                Slider::new("gallery-volume-slider", volume, 0.0, 100.0)
                                    .step(1.0)
                                    .width(px(180.0))
                                    .value_label(format!("{}%", volume.round() as i32))
                                    .on_change(cx.listener(|this, &val, _window, cx| {
                                        this.volume_percent = val;

                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                Card::new()
                    .padding(16.0)
                    .child(section_heading("Buttons & Actions", theme))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .pt(px(12.0))
                            .child(Button::new("btn-primary", "Continue").primary())
                            .child(Button::new("btn-secondary", "Change").secondary())
                            .child(Button::new("btn-outline", "Outline").outline())
                            .child(Button::new("btn-ghost", "Ghost").ghost())
                            .child(
                                Button::new("btn-danger", "Delete")
                                    .danger()
                                    .icon(IconName::Trash),
                            )
                            .child(
                                Button::new("btn-rect", "Review")
                                    .soft()
                                    .rounded_rect()
                                    .icon(IconName::FileText),
                            )
                            .child(Button::new("btn-loading", "Streaming").soft().loading(true))
                            .child(
                                Button::new("btn-disabled", "Disabled")
                                    .soft()
                                    .disabled(true),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .pt(px(12.0))
                            .child(
                                IconButton::new("ib-ghost", IconName::Search)
                                    .ghost()
                                    .tooltip(tooltip_with_shortcut("Search", "Cmd+K")),
                            )
                            .child(
                                IconButton::new("ib-soft", IconName::Paperclip)
                                    .soft()
                                    .tooltip(tooltip_text("Attach image")),
                            )
                            .child(
                                IconButton::new("ib-send", IconName::ArrowUp)
                                    .primary()
                                    .rounded_full()
                                    .tooltip(tooltip_with_shortcut("Send", "Enter")),
                            )
                            .child(Spinner::new().size(px(16.0)).color(theme.accent)),
                    ),
            )
            .child(
                Card::new()
                    .padding(16.0)
                    .child(section_heading("Dropdowns, Segmented & Radio Controls", theme))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(14.0))
                            .pt(px(12.0))
                            .child(
                                Select::new(
                                    "gallery-permission-select",
                                    permission_options(),
                                    select_idx,
                                    select_open,
                                )
                                .align(SelectAlign::Left)
                                .on_open_change(cx.listener(|this, &open, _window, cx| {
                                    this.set_open_select(
                                        ActiveSelect::GalleryPermission,
                                        open,
                                        cx,
                                    );
                                }))
                                .on_select(cx.listener(|this, &index, _window, cx| {
                                    this.gallery_select_index = index;

                                    cx.notify();
                                })),
                            )
                            .child(
                                SegmentedControl::new(
                                    "gallery-segment",
                                    vec![
                                        SegmentOption::text("Enter"),
                                        SegmentOption::text("Cmd+Enter"),
                                    ],
                                    segment_idx,
                                )
                                .on_select(cx.listener(|this, &index, _window, cx| {
                                    this.gallery_segment = index;

                                    cx.notify();
                                })),
                            )
                            .child(
                                ToggleSwitch::new("gallery-toggle", toggle_on).on_toggle(
                                    cx.listener(|this, &checked, _window, cx| {
                                        this.gallery_toggle = checked;

                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                Checkbox::new("gallery-checkbox", checkbox_on)
                                    .label("Unmount closed panels")
                                    .on_toggle(cx.listener(|this, &checked, _window, cx| {
                                        this.gallery_checkbox = checked;

                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(18.0))
                            .pt(px(14.0))
                            .child(
                                Radio::new("gallery-radio-0", "Default approval", radio_idx == 0)
                                    .description("Ask before sensitive operations.")
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.gallery_radio_index = 0;

                                        cx.notify();
                                    })),
                            )
                            .child(
                                Radio::new("gallery-radio-1", "Auto approve", radio_idx == 1)
                                    .description("Automatically decide if commands run.")
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.gallery_radio_index = 1;

                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .pt(px(14.0))
                            .child(ColorSwatchPill::new("swatch-bg", "#FFFFFF"))
                            .child(ColorSwatchPill::new("swatch-fg", "#0A0A0C"))
                            .child(ColorSwatchPill::new("swatch-accent", "#2F75C3")),
                    ),
            )
            .child(
                Card::new()
                    .padding(16.0)
                    .child(section_heading("Badges, Chips & Keycaps", theme))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .pt(px(12.0))
                            .child(Badge::new("Idle").tone(UiTone::Neutral))
                            .child(
                                Badge::new("Active")
                                    .tone(UiTone::Accent)
                                    .icon(IconName::Sparkles),
                            )
                            .child(
                                Badge::new("Connected")
                                    .tone(UiTone::Ok)
                                    .icon(IconName::CircleCheck),
                            )
                            .child(
                                Badge::new("Warning")
                                    .tone(UiTone::Warn)
                                    .icon(IconName::TriangleAlert),
                            )
                            .child(
                                Badge::new("Error")
                                    .tone(UiTone::Danger)
                                    .icon(IconName::CircleAlert),
                            )
                            .child(Chip::code("MainView"))
                            .child(Chip::file("pane_slot.rs"))
                            .child(Kbd::new("Cmd"))
                            .child(Kbd::new("K"))
                            .child(StatusDot::new(UiTone::Ok))
                            .child(StatusDot::new(UiTone::Warn))
                            .child(StatusDot::new(UiTone::Danger)),
                    ),
            )
            .child(
                Card::new()
                    .padding(16.0)
                    .child(section_heading("Transcript, Progress & Banners", theme))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(12.0))
                            .pt(px(12.0))
                            .child(
                                Collapsible::new(
                                    "gallery-collapsible",
                                    "Worked for 1m",
                                    collapsible_open,
                                )
                                .on_toggle(cx.listener(|this, _event, _window, cx| {
                                    this.gallery_collapsible_open = !this.gallery_collapsible_open;

                                    cx.notify();
                                }))
                                .body(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .p(px(10.0))
                                        .rounded(px(8.0))
                                        .bg(theme.bg_control)
                                        .text_size(px(12.0))
                                        .text_color(theme.fg_muted)
                                        .child("Collapsed body stays unmounted when closed:")
                                        .child(Chip::file("crates/ui/src/collapsible.rs")),
                                ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(16.0))
                                    .child(div().flex_1().child(ProgressBar::new(0.62)))
                                    .child(ContextUsageRing::new(0.32))
                                    .child(ContextUsageRing::new(0.72))
                                    .child(ContextUsageRing::new(0.92)),
                            )
                            .child(
                                Banner::new(
                                    UiTone::Accent,
                                    "PaneSlot isolates topbar, sidebar, and main canvas repaint boundaries.",
                                )
                                .title("Flat Pane Isolation"),
                            ),
                    ),
            )
            .child(
                Card::new()
                    .padding(16.0)
                    .child(section_heading("Built-in Provider Logos", theme))
                    .child(div().pt(px(12.0)).child(provider_grid)),
            )
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let locale = cx.ui_locale();
        let store = self.store.read(cx);
        let prefs = store.preferences();

        let appearance_index = match prefs.theme {
            ThemePreference::System => 0,
            ThemePreference::Light => 1,
            ThemePreference::Dark => 2,
        };

        let contrast_index = match store.contrast() {
            ThemeContrast::Default => 0,
            ThemeContrast::Strong => 1,
        };

        let preset_index = match prefs.light_theme_id.as_str() {
            "ocean" => 1,
            "grove" => 2,
            _ => 0,
        };

        let locale_index = match locale {
            ResolvedLocale::En => 0,
            ResolvedLocale::ZhCn => 1,
        };

        let layout_preset = self.layout_preset;

        let queued_index = match prefs.busy_submit_behavior {
            BusySubmitBehavior::Queue => 0,
            BusySubmitBehavior::Steer => 1,
        };

        let send_index = match prefs.send_shortcut {
            SendShortcut::Enter => 0,
            SendShortcut::ModEnter => 1,
        };

        let auto_scroll = self.auto_scroll;
        let notifications = prefs.notify_on_turn_complete;
        let advanced_open = self.settings_advanced_open;
        let local_perm_idx = self.local_permission_index;
        let remote_perm_idx = self.remote_permission_index;
        let mic_idx = self.microphone_index;
        let volume = self.volume_percent;
        let local_perm_open = self.open_select == Some(ActiveSelect::SettingsLocalPermission);
        let remote_perm_open = self.open_select == Some(ActiveSelect::SettingsRemotePermission);
        let preset_open = self.open_select == Some(ActiveSelect::SettingsThemePreset);
        let mic_open = self.open_select == Some(ActiveSelect::SettingsMicrophone);

        let store_appearance = self.store.clone();
        let store_contrast = self.store.clone();
        let store_preset = self.store.clone();
        let store_locale = self.store.clone();
        let store_queued = self.store.clone();
        let store_send = self.store.clone();
        let store_notify = self.store.clone();

        let mut swatch_row = div().flex().flex_wrap().items_center().gap(px(6.0));

        for (index, (hex, _name)) in ACCENT_SWATCHES.iter().enumerate() {
            let store_swatch = self.store.clone();
            let hex_val = *hex;

            swatch_row = swatch_row.child(
                ColorSwatchPill::new(("accent-swatch", index), hex_val).on_click(
                    move |_event, _window, cx| {
                        store_swatch.update(cx, |store, cx| {
                            store.set_accent_color(Some(hex_val), cx);
                        });
                    },
                ),
            );
        }

        let mut permissions_group = SettingGroup::new()
            .title("Permissions")
            .subtitle("Configure what the agent can do in local and remote conversations.")
            .row(
                SettingRow::new("This computer")
                    .description("Controls the actions the agent can take.")
                    .control(
                        Select::new(
                            "settings-local-perm",
                            permission_options(),
                            local_perm_idx,
                            local_perm_open,
                        )
                        .on_open_change(cx.listener(|this, &open, _window, cx| {
                            this.set_open_select(ActiveSelect::SettingsLocalPermission, open, cx);
                        }))
                        .on_select(cx.listener(
                            |this, &index, _window, cx| {
                                this.local_permission_index = index;

                                cx.notify();
                            },
                        )),
                    ),
            )
            .row(
                SettingRow::new("Remote")
                    .description("Controls permissions for remote conversations.")
                    .control(
                        Select::new(
                            "settings-remote-perm",
                            permission_options(),
                            remote_perm_idx,
                            remote_perm_open,
                        )
                        .on_open_change(cx.listener(|this, &open, _window, cx| {
                            this.set_open_select(ActiveSelect::SettingsRemotePermission, open, cx);
                        }))
                        .on_select(cx.listener(
                            |this, &index, _window, cx| {
                                this.remote_permission_index = index;

                                cx.notify();
                            },
                        )),
                    ),
            )
            .row(
                SettingFooterLink::new("settings-advanced-link", "Advanced")
                    .expanded(advanced_open)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.settings_advanced_open = !this.settings_advanced_open;

                        cx.notify();
                    })),
            );

        if advanced_open {
            permissions_group = permissions_group.row(
                SettingRow::new("Active Theme")
                    .description("Pre-resolved Hsla global tokens; zero CSS parsing per frame.")
                    .control(Badge::new(theme.name.clone()).tone(UiTone::Accent)),
            );
        }

        let voice_group = SettingGroup::new()
            .title("Voice mode")
            .row(
                SettingRow::new("Voice")
                    .description("The voice used in Voice mode.")
                    .control(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(theme.fg_muted)
                                    .child("Not set"),
                            )
                            .child(
                                Button::new("settings-voice-change", "Change")
                                    .secondary()
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.open_dialog = Some(ActiveDialog::PreviewModal);

                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .row(
                SettingRow::new("Microphone")
                    .description("Input device for voice mode and dictation.")
                    .control(
                        Select::new(
                            "settings-mic-select",
                            vec![
                                SelectOption::new("System default"),
                                SelectOption::new("MacBook Pro Microphone"),
                                SelectOption::new("Studio USB Audio"),
                            ],
                            mic_idx,
                            mic_open,
                        )
                        .min_width(px(164.0))
                        .on_open_change(cx.listener(|this, &open, _window, cx| {
                            this.set_open_select(ActiveSelect::SettingsMicrophone, open, cx);
                        }))
                        .on_select(cx.listener(
                            |this, &index, _window, cx| {
                                this.microphone_index = index;

                                cx.notify();
                            },
                        )),
                    ),
            )
            .row(
                SettingRow::new("Volume")
                    .description("How loud the assistant voice is.")
                    .control(
                        Slider::new("settings-volume-slider", volume, 0.0, 100.0)
                            .step(1.0)
                            .width(px(168.0))
                            .value_label(format!("{}%", volume.round() as i32))
                            .on_change(cx.listener(|this, &val, _window, cx| {
                                this.volume_percent = val;

                                cx.notify();
                            })),
                    ),
            );

        let appearance_group = SettingGroup::new()
            .title(tr!(cx, "settings.appearance"))
            .subtitle("Live preview of global Theme and UiLocale updates across all panes.")
            .row(
                SettingRow::new(tr!(cx, "settings.theme")).control(
                    SegmentedControl::new(
                        "settings-appearance",
                        vec![
                            SegmentOption::icon(IconName::Monitor),
                            SegmentOption::icon(IconName::Sun),
                            SegmentOption::icon(IconName::Moon),
                        ],
                        appearance_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        store_appearance.update(cx, |store, cx| {
                            let next = match index {
                                1 => ThemePreference::Light,
                                2 => ThemePreference::Dark,
                                _ => ThemePreference::System,
                            };

                            store.set_theme_preference(next, cx);
                        });
                    }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.contrast")).control(
                    SegmentedControl::new(
                        "settings-contrast",
                        vec![
                            SegmentOption::text(tr!(cx, "settings.contrast_default")),
                            SegmentOption::text(tr!(cx, "settings.contrast_strong")),
                        ],
                        contrast_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        store_contrast.update(cx, |store, cx| {
                            let contrast = if index == 1 {
                                ThemeContrast::Strong
                            } else {
                                ThemeContrast::Default
                            };

                            store.set_contrast(contrast, cx);
                        });
                    }),
                ),
            )
            .row(
                SettingRow::new("Preset").control(
                    Select::new(
                        "settings-preset-select",
                        vec![
                            SelectOption::new("Default"),
                            SelectOption::new("Ocean"),
                            SelectOption::new("Grove"),
                        ],
                        preset_index,
                        preset_open,
                    )
                    .on_open_change(cx.listener(|this, &open, _window, cx| {
                        this.set_open_select(ActiveSelect::SettingsThemePreset, open, cx);
                    }))
                    .on_select(move |&index, _window, cx| {
                        store_preset.update(cx, |store, cx| {
                            let theme_id = match index {
                                1 => "ocean",
                                2 => "grove",
                                _ => "default",
                            };

                            store.set_accent_color(None, cx);
                            store.set_theme_id(theme_id, cx);
                        });
                    }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.language")).control(
                    SegmentedControl::new(
                        "settings-locale",
                        vec![SegmentOption::text("EN"), SegmentOption::text("中文")],
                        locale_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        let target = if index == 1 {
                            ResolvedLocale::ZhCn
                        } else {
                            ResolvedLocale::En
                        };

                        store_locale.update(cx, |store, cx| {
                            if store.resolved_locale() != target {
                                store.toggle_locale(cx);
                            }
                        });
                    }),
                ),
            )
            .row(SettingRow::new("Accent").control(swatch_row));

        div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(720.0))
            .gap(px(22.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "settings.general")),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme.fg_muted)
                            .child(
                                "Configure agent execution, queued message delivery, and permissions.",
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(section_heading("Interface Layout", theme))
                    .child(
                        div()
                            .flex()
                            .gap(px(12.0))
                            .w_full()
                            .child(
                                ChoiceCard::new(
                                    "choice-knowledge",
                                    "Knowledge Work",
                                    "Simplified interface for research, writing, and everyday tasks.",
                                )
                                .icon(IconName::Briefcase)
                                .selected(layout_preset == LayoutPreset::KnowledgeWork)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.layout_preset = LayoutPreset::KnowledgeWork;

                                    cx.notify();
                                })),
                            )
                            .child(
                                ChoiceCard::new(
                                    "choice-engineering",
                                    "Software Engineering",
                                    "Full interface for coding, developer tools, and managing agents.",
                                )
                                .icon(IconName::Wrench)
                                .selected(layout_preset == LayoutPreset::SoftwareEngineering)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.layout_preset = LayoutPreset::SoftwareEngineering;

                                    cx.notify();
                                })),
                            ),
                    ),
            )
            .child(permissions_group)
            .child(
                SettingGroup::new()
                    .title("Input Box")
                    .row(
                        SettingRow::new(tr!(cx, "settings.queued_messages"))
                            .description("Configure when follow-up messages are sent.")
                            .control(
                                SegmentedControl::new(
                                    "settings-queued",
                                    vec![
                                        SegmentOption::text(tr!(cx, "settings.queue_option")),
                                        SegmentOption::text(tr!(cx, "settings.steer_option")),
                                    ],
                                    queued_index,
                                )
                                .on_select(move |&index, _window, cx| {
                                    store_queued.update(cx, |store, cx| {
                                        let next = if index == 1 {
                                            BusySubmitBehavior::Steer
                                        } else {
                                            BusySubmitBehavior::Queue
                                        };

                                        store.set_busy_submit_behavior(next, cx);
                                    });
                                }),
                            ),
                    )
                    .row(
                        SettingRow::new(tr!(cx, "settings.send_message"))
                            .description("Choose which key sends a message in the chat composer.")
                            .control(
                                SegmentedControl::new(
                                    "settings-send-key",
                                    vec![
                                        SegmentOption::text("Enter"),
                                        SegmentOption::text("Cmd+Enter"),
                                    ],
                                    send_index,
                                )
                                .on_select(move |&index, _window, cx| {
                                    store_send.update(cx, |store, cx| {
                                        let next = if index == 1 {
                                            SendShortcut::ModEnter
                                        } else {
                                            SendShortcut::Enter
                                        };

                                        store.set_send_shortcut(next, cx);
                                    });
                                }),
                            ),
                    )
                    .row(
                        SettingRow::new("Auto-scroll transcript")
                            .description("Keep the viewport anchored at the latest streaming turn.")
                            .control(
                                ToggleSwitch::new("settings-auto-scroll", auto_scroll).on_toggle(
                                    cx.listener(|this, &checked, _window, cx| {
                                        this.auto_scroll = checked;

                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                    .row(
                        SettingRow::new("Desktop notifications")
                            .description("Alert when a background chat completes or asks approval.")
                            .control(
                                ToggleSwitch::new("settings-notifications", notifications)
                                    .on_toggle(move |&checked, _window, cx| {
                                        store_notify.update(cx, |store, cx| {
                                            store.set_notifications_enabled(checked, cx);
                                        });
                                    }),
                            ),
                    ),
            )
            .child(voice_group)
            .child(appearance_group)
    }

    fn render_baseline(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let cold_start_ms = format!("{:.1} ms", self.cold_start_duration.as_secs_f64() * 1000.0);

        let memory_text = self.memory_snapshot.map_or_else(
            || "N/A".to_string(),
            |sample| format_mib(sample.resident_bytes),
        );

        let tokio_badge = if self.tokio_ready {
            Badge::new("Ready").tone(UiTone::Ok)
        } else {
            Badge::new("Starting...").tone(UiTone::Warn)
        };

        let profiling_badge = if nmt_profiling::is_compiled_in() {
            Badge::new("Compiled In").tone(UiTone::Ok)
        } else {
            Badge::new("Zero-Cost Off").tone(UiTone::Neutral)
        };

        div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(560.0))
            .gap(px(18.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child("NiumaTerm v3 · Native GPUI Baseline"),
                    )
                    .child(
                        div().text_size(px(13.0)).text_color(theme.fg_muted).child(
                            "Single-process Rust + GPUI runtime metrics and memory controls.",
                        ),
                    ),
            )
            .child(
                SettingGroup::new()
                    .row(
                        SettingRow::new("Window Bootstrap")
                            .control(Badge::new(cold_start_ms).tone(UiTone::Neutral)),
                    )
                    .row(
                        SettingRow::new("Live Process RSS")
                            .control(Badge::new(memory_text).tone(UiTone::Accent)),
                    )
                    .row(SettingRow::new("Tokio Runtime").control(tokio_badge))
                    .row(SettingRow::new("Profiling Hooks").control(profiling_badge)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        Button::new("refresh-rss-button", tr!(cx, "settings.refresh_rss"))
                            .size(UiSize::Md)
                            .secondary()
                            .icon(IconName::RefreshCw)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.refresh_memory(cx);
                            })),
                    )
                    .child(
                        Button::new("reclaim-memory-button", tr!(cx, "settings.reclaim_memory"))
                            .size(UiSize::Md)
                            .primary()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.reclaim_and_refresh(cx);
                            })),
                    ),
            )
    }

    fn render_active_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.open_dialog?;
        let entity_close = cx.entity();
        let entity_confirm = cx.entity();

        match dialog {
            ActiveDialog::PreviewModal => {
                let entity_done = cx.entity();

                Some(
                    ModalDialog::new("gallery-preview-modal")
                        .width(px(500.0))
                        .title("Configure Voice & Model")
                        .subtitle("ModalDialog floats cleanly above all PaneSlot surfaces.")
                        .on_close(move |_window, cx| {
                            entity_close.update(cx, |this, cx| {
                                this.open_dialog = None;

                                cx.notify();
                            });
                        })
                        .body(
                            SettingGroup::new()
                                .row(
                                    SettingRow::new("Active Engine")
                                        .description("Native single-process Rust runtime.")
                                        .control(Badge::new("GPUI Metal").tone(UiTone::Accent)),
                                )
                                .row(
                                    SettingRow::new("IME Support")
                                        .description("UTF-16 marked range & candidate bounds.")
                                        .control(Badge::new("Enabled").tone(UiTone::Ok)),
                                ),
                        )
                        .footer(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(Button::new("modal-cancel", "Close").secondary().on_click(
                                    move |_event, _window, cx| {
                                        entity_done.update(cx, |this, cx| {
                                            this.open_dialog = None;

                                            cx.notify();
                                        });
                                    },
                                ))
                                .child(
                                    Button::new("modal-save", "Save Changes")
                                        .primary()
                                        .on_click(move |_event, _window, cx| {
                                            entity_confirm.update(cx, |this, cx| {
                                                this.open_dialog = None;

                                                this.push_toast(
                                                    ToastTone::Success,
                                                    "Modal changes saved",
                                                    None,
                                                    cx,
                                                );

                                                cx.notify();
                                            });
                                        }),
                                ),
                        )
                        .into_any_element(),
                )
            }
            ActiveDialog::DeleteConfirm => Some(
                ConfirmDialog::new(
                    "gallery-confirm-delete",
                    "Delete conversation?",
                    "This removes local transcript history and cached attachments for this chat.",
                )
                .confirm_label("Delete")
                .cancel_label("Cancel")
                .destructive(true)
                .on_cancel(move |_window, cx| {
                    entity_close.update(cx, |this, cx| {
                        this.open_dialog = None;

                        cx.notify();
                    });
                })
                .on_confirm(move |_window, cx| {
                    entity_confirm.update(cx, |this, cx| {
                        this.open_dialog = None;

                        this.push_toast(
                            ToastTone::Error,
                            "Conversation deleted",
                            Some(SharedString::new_static(
                                "Simulated destructive confirmation.",
                            )),
                            cx,
                        );

                        cx.notify();
                    });
                })
                .into_any_element(),
            ),
        }
    }

    fn render_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pos = self.context_menu_pos?;
        let entity_copy = cx.entity();
        let entity_rename = cx.entity();
        let entity_delete = cx.entity();
        let entity_dismiss = cx.entity();

        Some(
            ContextMenu::new(
                "gallery-context-menu",
                pos,
                vec![
                    ContextMenuItem::section("Chat Actions"),
                    ContextMenuItem::action("Rename Chat", move |_window, cx| {
                        entity_rename.update(cx, |this, cx| {
                            this.push_toast(ToastTone::Info, "Rename triggered", None, cx);
                        });
                    })
                    .with_icon(IconName::Pencil)
                    .with_shortcut("F2"),
                    ContextMenuItem::action("Copy Link", move |_window, cx| {
                        entity_copy.update(cx, |this, cx| {
                            this.push_toast(ToastTone::Success, "Copied to clipboard", None, cx);
                        });
                    })
                    .with_icon(IconName::Copy)
                    .with_shortcut("Cmd+C"),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action("Delete Chat", move |_window, cx| {
                        entity_delete.update(cx, |this, cx| {
                            this.open_dialog = Some(ActiveDialog::DeleteConfirm);

                            cx.notify();
                        });
                    })
                    .with_icon(IconName::Trash)
                    .with_shortcut("Cmd+Del")
                    .danger(),
                ],
            )
            .on_dismiss(move |_window, cx| {
                entity_dismiss.update(cx, |this, cx| {
                    this.context_menu_pos = None;

                    cx.notify();
                });
            })
            .into_any_element(),
        )
    }
}

impl Render for ContentPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_surface = self.store.read(cx).active_surface();

        let inner = match active_surface {
            ActiveSurface::Gallery | ActiveSurface::Workspace => {
                self.render_gallery(cx).into_any_element()
            }
            ActiveSurface::Settings => self.render_settings(cx).into_any_element(),
            ActiveSurface::Baseline => self.render_baseline(cx).into_any_element(),
        };

        let mut root = div()
            .flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .pr(px(INSET_MARGIN))
            .pb(px(INSET_MARGIN))
            .child(
                InsetCanvas::new().child(
                    div()
                        .relative()
                        .flex()
                        .flex_1()
                        .size_full()
                        .min_h_0()
                        .child(
                            div()
                                .id("main-canvas-scroll")
                                .track_scroll(&self.scroll_handle)
                                .flex()
                                .flex_col()
                                .items_center()
                                .size_full()
                                .overflow_y_scroll()
                                .px(px(28.0))
                                .py(px(28.0))
                                .child(inner),
                        )
                        .child(Scrollbar::vertical(self.scroll_handle.clone())),
                ),
            )
            .child(ToastViewport::new(self.toasts.clone()));

        if let Some(dialog) = self.render_active_dialog(cx) {
            root = root.child(dialog);
        }

        if let Some(menu) = self.render_context_menu(cx) {
            root = root.child(menu);
        }

        root
    }
}

fn permission_options() -> Vec<SelectOption> {
    vec![
        SelectOption::with_description("Request Review", "Every command requires approval."),
        SelectOption::with_description("Default", "Ask before sensitive operations."),
        SelectOption::with_description("Auto", "Automatically decide if commands run."),
        SelectOption::with_description("Turbo", "Run all commands without restrictions."),
    ]
}

fn section_heading(label: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .text_size(px(14.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.fg_primary)
        .child(label)
}

const fn provider_logo_label(logo: ProviderLogo) -> &'static str {
    match logo {
        ProviderLogo::Amp => "Amp",
        ProviderLogo::Antigravity => "Antigravity",
        ProviderLogo::ClaudeCode => "Claude Code",
        ProviderLogo::Cline => "Cline",
        ProviderLogo::Codex => "Codex",
        ProviderLogo::Cursor => "Cursor",
        ProviderLogo::DeepSeek => "DeepSeek",
        ProviderLogo::GeminiCli => "Gemini CLI",
        ProviderLogo::GitHubCopilot => "GitHub Copilot",
        ProviderLogo::Goose => "Goose",
        ProviderLogo::Kiro => "Kiro",
        ProviderLogo::OpenCode => "OpenCode",
        ProviderLogo::RooCode => "Roo Code",
        ProviderLogo::Windsurf => "Windsurf",
    }
}
