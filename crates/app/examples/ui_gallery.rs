//! Standalone developer UI gallery showcasing `nmd_ui` and `nmd_chat_ui` components.
//!
//! Run with: `cargo run -p nmd_app --example ui_gallery`

use std::borrow::Cow;

use gpui::{
    Anchor, AnyElement, App, AppContext, AssetSource, Bounds, Context, Entity, FontWeight,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, OperatingSystem, ParentElement,
    Pixels, Point, Render, Result, ScrollHandle, SharedString, Styled, Subscription, Window,
    WindowAppearance, WindowBounds, WindowOptions, bounds, div, point, px, size,
};
use gpui_platform::application;
use nmd_base::id::ChatId;
use nmd_chat_ui::{
    AgentStatusIcon, AgentVisualStatus, ArtifactCardVariant, ContextUsageRing, FeedBlockerPreview,
    FeedCardData, FeedCardStatus, FeedPlanPreview, FeedTaskCard, FeedWorkingProgress,
    PlanArtifactCard, PlanArtifactCardData, ProviderIcon, ProviderLogo,
};
use nmd_i18n::{ResolvedLocale, UiLocale, tr};
use nmd_protocol::chat::{ArtifactStatus, ArtifactType};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, Badge, Banner, Button, Card, Checkbox, Chip, Collapsible,
    ColorSwatchPill, ConfirmDialog, ContextMenu, ContextMenuItem, Disableable, DotPulseSpinner,
    IconButton, IconName, InsetCanvas, Kbd, MenuTrigger, ModalDialog, OverlayMotion, ProgressBar,
    PromptCaretIndicator, ProviderAssets, Radio, ScrollArea, SegmentOption, SegmentedControl,
    Select, SelectAlign, SelectOption, SettingGroup, SettingRow, ShimmerText, Slider, Spinner,
    StatusDot, SubmitShortcut, SurfaceRim, TextAreaView, TextInputEvent, TextInputView, Theme,
    ToastQueue, ToastTone, ToastViewport, ToggleSwitch, UiAssets, UiTone, dismiss_active_select,
    primary_shortcut_label, tooltip_text, tooltip_with_shortcut,
};

const ACCENT_SWATCHES: &[(&str, &str)] = &[
    ("#2F75C3", "Blue"),
    ("#10B981", "Emerald"),
    ("#8B5CF6", "Violet"),
    ("#F59E0B", "Amber"),
    ("#F43F5E", "Rose"),
];

struct GalleryAssets;

impl AssetSource for GalleryAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = UiAssets.load(path)? {
            return Ok(Some(bytes));
        }

        ProviderAssets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut results = UiAssets.list(path)?;
        results.extend(ProviderAssets.list(path)?);
        Ok(results)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveDialog {
    PreviewModal,
    DeleteConfirm,
}

#[derive(Clone, Copy, Debug)]
enum GalleryMenuAnchor {
    Cursor(Point<Pixels>),
    Button(Bounds<Pixels>),
}

struct GalleryView {
    scroll_handle: ScrollHandle,
    toasts: Entity<ToastQueue>,
    search_input: Entity<TextInputView>,
    text_input: Entity<TextInputView>,
    password_input: Entity<TextInputView>,
    prompt_area: Entity<TextAreaView>,
    open_dialog: AnimatedPresence<ActiveDialog>,
    context_menu: AnimatedPresence<GalleryMenuAnchor>,
    toast_cycle: usize,
    volume_percent: f32,
    select_index: usize,
    radio_index: usize,
    toggle_on: bool,
    checkbox_on: bool,
    segment_index: usize,
    collapsible_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl GalleryView {
    fn new(cx: &mut Context<Self>) -> Self {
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
                .value("sk-nmd-demo-token")
                .placeholder("API token")
        });

        let prompt_area = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(2)
                .max_lines(6)
                .placeholder("Ask anything... (Shift+Enter for newline)")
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
            scroll_handle: ScrollHandle::new(),
            toasts,
            search_input,
            text_input,
            password_input,
            prompt_area,
            open_dialog: AnimatedPresence::closed(),
            context_menu: AnimatedPresence::closed(),
            toast_cycle: 0,
            volume_percent: 100.0,
            select_index: 1,
            radio_index: 0,
            toggle_on: true,
            checkbox_on: true,
            segment_index: 0,
            collapsible_open: false,
            _subscriptions: vec![
                toasts_sub,
                theme_sub,
                locale_sub,
                input_submit_sub,
                area_submit_sub,
            ],
        }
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

    fn render_gallery(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let is_dark = theme.is_dark();
        let collapsible_open = self.collapsible_open;
        let toggle_on = self.toggle_on;
        let checkbox_on = self.checkbox_on;
        let segment_idx = self.segment_index;
        let radio_idx = self.radio_index;
        let select_idx = self.select_index;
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
                                    .child(Badge::new("IME + Overlays").tone(UiTone::Ok))
                                    .child(
                                        Button::new(
                                            "gallery-toggle-theme",
                                            if is_dark { "Light" } else { "Dark" },
                                        )
                                        .secondary()
                                        .on_click(
                                            |_event, _window, cx| {
                                                let next = if cx.theme().is_dark() {
                                                    Theme::default_light()
                                                } else {
                                                    Theme::default_dark()
                                                };

                                                cx.set_global(next);
                                            },
                                        ),
                                    ),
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
                    .child(section_heading(
                        "Overlays, Modals, Menus, Toasts & Slider",
                        theme,
                    ))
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
                                        this.open_dialog.open(ActiveDialog::PreviewModal, cx);
                                    })),
                            )
                            .child(
                                Button::new("gallery-open-confirm", "Confirm Delete")
                                    .danger()
                                    .icon(IconName::Trash)
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.open_dialog.open(ActiveDialog::DeleteConfirm, cx);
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
                            .child({
                                let this_menu = cx.entity().clone();

                                MenuTrigger::new(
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
                                            cx.listener(
                                                |this, event: &MouseDownEvent, _window, cx| {
                                                    cx.stop_propagation();
                                                    dismiss_active_select(cx);

                                                    this.context_menu.open(
                                                        GalleryMenuAnchor::Cursor(
                                                            event.position
                                                                + point(px(2.0), px(2.0)),
                                                        ),
                                                        cx,
                                                    );
                                                },
                                            ),
                                        )
                                        .child("Click / Right-click Menu"),
                                )
                                .open(self.context_menu.is_open())
                                .on_open(move |bounds, _window, cx| {
                                    this_menu.update(cx, |this, cx| {
                                        dismiss_active_select(cx);
                                        this.context_menu
                                            .open(GalleryMenuAnchor::Button(bounds), cx);
                                    });
                                })
                            }),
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
                                    .secondary()
                                    .rounded_rect()
                                    .icon(IconName::FileText),
                            )
                            .child(
                                Button::new("btn-loading", "Streaming")
                                    .secondary()
                                    .loading(true),
                            )
                            .child(
                                Button::new("btn-disabled", "Disabled")
                                    .secondary()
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
                                    .tooltip(tooltip_with_shortcut(
                                        "Search",
                                        primary_shortcut_label("K", cx.platform_info().os),
                                    )),
                            )
                            .child(
                                IconButton::new("ib-soft", IconName::Paperclip)
                                    .secondary()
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
                    .glass()
                    .hairline()
                    .padding(16.0)
                    .child(section_heading(
                        "Onyx Agent Status, Shadows, Plan Artifact & Feed Cards",
                        theme,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(14.0))
                            .pt(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        DotPulseSpinner::new("gal-dots-12")
                                            .size(px(12.0))
                                            .color(theme.accent),
                                    )
                                    .child(
                                        DotPulseSpinner::new("gal-dots-16")
                                            .size(px(16.0))
                                            .color(theme.accent),
                                    )
                                    .child(
                                        ShimmerText::new(
                                            "gal-shimmer-sync",
                                            "2x2 Dot Chase (1400ms synced)",
                                        )
                                        .active(true)
                                        .font_size(px(12.0)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        PromptCaretIndicator::new("gal-caret")
                                            .size(px(16.0))
                                            .color(theme.accent),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.fg_secondary)
                                            .child("Background Caret (2800ms)"),
                                    ),
                            )
                            .child(
                                AgentStatusIcon::new(
                                    "gal-status-pending",
                                    AgentVisualStatus::PendingInteraction {
                                        icon: IconName::Shield,
                                    },
                                )
                                .size(px(15.0)),
                            )
                            .child(
                                AgentStatusIcon::new(
                                    "gal-status-unread",
                                    AgentVisualStatus::Unread,
                                )
                                .size(px(15.0)),
                            )
                            .child(
                                div()
                                    .relative()
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .bg(theme.bg_panel)
                                    .shadow(theme.shadow_chip.clone())
                                    .text_size(px(11.5))
                                    .text_color(theme.fg_primary)
                                    .child(SurfaceRim::specular_top(
                                        px(12.0),
                                        theme.surface_specular_top,
                                    ))
                                    .child("Onyx Chip Shadow"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .pt(px(12.0))
                            .child(
                                PlanArtifactCard::new(
                                    "gal-artifact-card",
                                    PlanArtifactCardData {
                                        artifact_id: SharedString::new_static("plan-demo"),
                                        artifact_type: ArtifactType::Plan,
                                        title: SharedString::new_static("implementation_plan.md"),
                                        summary: Some(SharedString::new_static(
                                            "Port Onyx multi-layer shadows, 2x2 clockwise dot chase, terminal caret, Plan Artifact cards, and Feed overview.",
                                        )),
                                        path: Some(SharedString::new_static(
                                            "implementation_plan.md",
                                        )),
                                        request_feedback: true,
                                        status: ArtifactStatus::AwaitingReview,
                                    },
                                )
                                .variant(ArtifactCardVariant::Card),
                            )
                            .child(
                                PlanArtifactCard::new(
                                    "gal-artifact-bubble",
                                    PlanArtifactCardData {
                                        artifact_id: SharedString::new_static("plan-bubble-demo"),
                                        artifact_type: ArtifactType::Plan,
                                        title: SharedString::new_static("architecture_notes.md"),
                                        summary: Some(SharedString::new_static(
                                            "Compact horizontal bubble variant for inline plan approvals.",
                                        )),
                                        path: Some(SharedString::new_static(
                                            "architecture_notes.md",
                                        )),
                                        request_feedback: true,
                                        status: ArtifactStatus::AwaitingReview,
                                    },
                                )
                                .variant(ArtifactCardVariant::Bubble),
                            )
                            .child(FeedTaskCard::new(
                                "gal-feed-working",
                                FeedCardData {
                                    chat_id: ChatId::from("demo-working"),
                                    title: SharedString::new_static("Refactor GPUI theme shadows"),
                                    workspace_name: SharedString::new_static("NiuMaDev"),
                                    provider_logo: Some(ProviderLogo::Antigravity),
                                    status: FeedCardStatus::Working,
                                    active_subagents: 2,
                                    active_background_tasks: 1,
                                    changed_files: 6,
                                    relative_time: SharedString::new_static("2m"),
                                    latest_preview: Some(SharedString::new_static(
                                        "Updating Onyx shadow tokens, specular top highlights, and synchronized animations.",
                                    )),
                                    working: Some(FeedWorkingProgress {
                                        completed: 4,
                                        total: 7,
                                        current_step: SharedString::new_static(
                                            "Running cargo test across workspace crates",
                                        ),
                                    }),
                                    plan: Some(FeedPlanPreview {
                                        title: SharedString::new_static("implementation_plan.md"),
                                        summary: Some(SharedString::new_static(
                                            "Phased migration of Onyx UI patterns into Rust GPUI",
                                        )),
                                        path: Some(SharedString::new_static(
                                            "implementation_plan.md",
                                        )),
                                        awaiting_review: false,
                                    }),
                                    blocker: None,
                                    completing_remaining: None,
                                },
                            ))
                            .child(FeedTaskCard::new(
                                "gal-feed-needs-you",
                                FeedCardData {
                                    chat_id: ChatId::from("demo-needs-you"),
                                    title: SharedString::new_static("Deploy release artifacts"),
                                    workspace_name: SharedString::new_static("NiuMaDev"),
                                    provider_logo: Some(ProviderLogo::ClaudeCode),
                                    status: FeedCardStatus::NeedsYou,
                                    active_subagents: 1,
                                    active_background_tasks: 0,
                                    changed_files: 2,
                                    relative_time: SharedString::new_static("just now"),
                                    latest_preview: None,
                                    working: None,
                                    plan: None,
                                    blocker: Some(FeedBlockerPreview {
                                        title: SharedString::new_static("Run shell command"),
                                        detail: Some(SharedString::new_static(
                                            "cargo test --workspace",
                                        )),
                                        approve_label: None,
                                        deny_label: None,
                                    }),
                                    completing_remaining: None,
                                },
                            )),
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
                                Select::auto(
                                    "gallery-permission-select",
                                    permission_options(),
                                    select_idx,
                                )
                                .align(SelectAlign::Left)
                                .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                                    if open {
                                        this.context_menu.close_immediately(cx);
                                    }
                                }))
                                .on_select(cx.listener(|this, &index, _window, cx| {
                                    this.select_index = index;
                                    cx.notify();
                                })),
                            )
                            .child(
                                SegmentedControl::new(
                                    "gallery-segment",
                                    vec![
                                        SegmentOption::text("Enter"),
                                        SegmentOption::text(
                                            if cx.platform_info().os == OperatingSystem::Mac {
                                                "⌘↩"
                                            } else {
                                                "Ctrl+Enter"
                                            },
                                        ),
                                    ],
                                    segment_idx,
                                )
                                .on_select(cx.listener(|this, &index, _window, cx| {
                                    this.segment_index = index;

                                    let shortcut = if index == 0 {
                                        SubmitShortcut::Enter
                                    } else {
                                        SubmitShortcut::CmdEnter
                                    };

                                    this.prompt_area.update(cx, |area, cx| {
                                        area.set_submit_shortcut(shortcut, cx);
                                    });
                                    cx.notify();
                                })),
                            )
                            .child(
                                ToggleSwitch::new("gallery-toggle", toggle_on).on_toggle(
                                    cx.listener(|this, &checked, _window, cx| {
                                        this.toggle_on = checked;
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                Checkbox::new("gallery-checkbox", checkbox_on)
                                    .label("Unmount closed panels")
                                    .on_toggle(cx.listener(|this, &checked, _window, cx| {
                                        this.checkbox_on = checked;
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
                                        this.radio_index = 0;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Radio::new("gallery-radio-1", "Auto approve", radio_idx == 1)
                                    .description("Automatically decide if commands run.")
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.radio_index = 1;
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
                                    this.collapsible_open = !this.collapsible_open;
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

    fn render_active_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (&dialog, is_open) = self.open_dialog.current()?;
        let entity_close = cx.entity();
        let entity_confirm = cx.entity();

        match dialog {
            ActiveDialog::PreviewModal => {
                let entity_done = cx.entity();

                Some(
                    ModalDialog::new("gallery-preview-modal")
                        .open(is_open)
                        .width(px(500.0))
                        .title("Configure Voice & Model")
                        .subtitle("ModalDialog floats cleanly above all PaneSlot surfaces.")
                        .on_close(move |_window, cx| {
                            entity_close.update(cx, |this, cx| {
                                this.open_dialog.close(
                                    OverlayMotion::DIALOG_EXIT_DURATION,
                                    |this| &mut this.open_dialog,
                                    cx,
                                );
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
                                            this.open_dialog.close(
                                                OverlayMotion::DIALOG_EXIT_DURATION,
                                                |this| &mut this.open_dialog,
                                                cx,
                                            );
                                        });
                                    },
                                ))
                                .child(
                                    Button::new("modal-save", "Save Changes")
                                        .primary()
                                        .on_click(move |_event, _window, cx| {
                                            entity_confirm.update(cx, |this, cx| {
                                                this.open_dialog.close(
                                                    OverlayMotion::DIALOG_EXIT_DURATION,
                                                    |this| &mut this.open_dialog,
                                                    cx,
                                                );

                                                this.push_toast(
                                                    ToastTone::Success,
                                                    "Modal changes saved",
                                                    None,
                                                    cx,
                                                );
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
                .open(is_open)
                .confirm_label("Delete")
                .cancel_label("Cancel")
                .destructive(true)
                .on_cancel(move |_window, cx| {
                    entity_close.update(cx, |this, cx| {
                        this.open_dialog.close(
                            OverlayMotion::DIALOG_EXIT_DURATION,
                            |this| &mut this.open_dialog,
                            cx,
                        );
                    });
                })
                .on_confirm(move |_window, cx| {
                    entity_confirm.update(cx, |this, cx| {
                        this.open_dialog.close(
                            OverlayMotion::DIALOG_EXIT_DURATION,
                            |this| &mut this.open_dialog,
                            cx,
                        );

                        this.push_toast(
                            ToastTone::Error,
                            "Conversation deleted",
                            Some(SharedString::new_static(
                                "Simulated destructive confirmation.",
                            )),
                            cx,
                        );
                    });
                })
                .into_any_element(),
            ),
        }
    }

    fn render_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (&anchor, is_open) = self.context_menu.current()?;
        let entity_copy = cx.entity();
        let entity_rename = cx.entity();
        let entity_delete = cx.entity();
        let entity_dismiss = cx.entity();

        let items = vec![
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
            .with_shortcut(primary_shortcut_label("C", cx.platform_info().os)),
            ContextMenuItem::Separator,
            ContextMenuItem::action("Delete Chat", move |_window, cx| {
                entity_delete.update(cx, |this, cx| {
                    this.open_dialog.open(ActiveDialog::DeleteConfirm, cx);
                });
            })
            .with_icon(IconName::Trash)
            .with_shortcut(primary_shortcut_label("Del", cx.platform_info().os))
            .danger(),
        ];

        let menu = match anchor {
            GalleryMenuAnchor::Cursor(pos) => ContextMenu::new("gallery-context-menu", pos, items),
            GalleryMenuAnchor::Button(bounds) => ContextMenu::attached(
                "gallery-context-menu",
                bounds,
                Anchor::BottomLeft,
                Anchor::TopLeft,
                point(px(0.0), px(4.0)),
                items,
            ),
        };

        Some(
            menu.open(is_open)
                .transition_key(self.context_menu.open_epoch())
                .on_dismiss(move |_window, cx| {
                    entity_dismiss.update(cx, |this, cx| {
                        this.context_menu.close(
                            OverlayMotion::POPOVER_EXIT_DURATION,
                            |this| &mut this.context_menu,
                            cx,
                        );
                    });
                })
                .into_any_element(),
        )
    }
}

impl Render for GalleryView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg_frame = cx.theme().bg_frame;
        let inner = self.render_gallery(cx).into_any_element();

        let mut root = div()
            .flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .bg(bg_frame)
            .p(px(8.0))
            .child(
                InsetCanvas::new().child(
                    ScrollArea::new("gallery-canvas-scroll", self.scroll_handle.clone())
                        .px(px(28.0))
                        .py(px(28.0))
                        .child(div().flex().flex_col().items_center().w_full().child(inner)),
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

fn main() {
    application()
        .with_assets(GalleryAssets)
        .run(|cx: &mut App| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::init(cx, ResolvedLocale::En);
            cx.set_smooth_wheel_scrolling(true);

            let window_bounds = WindowBounds::Windowed(bounds(
                point(px(120.0), px(80.0)),
                size(px(960.0), px(820.0)),
            ));

            let options = WindowOptions {
                window_bounds: Some(window_bounds),
                ..WindowOptions::default()
            };

            let task = cx.open_window(options, |_window, cx| cx.new(GalleryView::new));

            cx.spawn(async move |cx| {
                let _ = task.await;
                cx.update(|cx| cx.activate(true));
            })
            .detach();
        });
}
