//! Bottom sheet drawer for inspecting a subagent's live or persisted transcript,
//! navigating nested subagent trees, and answering subagent-scoped approvals.

mod stream;

use std::rc::Rc;

use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext, ClickEvent, Context, Entity, EventEmitter,
    FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render,
    SharedString, Styled, Subscription, Task, Window, div, px,
};
use nmd_app_core::ToastMessage;
use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_chat::SubagentStreamHandle;
use nmd_chat_ui::{
    ChatTranscriptHost, ChatView, ChatViewEvent, HtmlDocumentLoader, ImageByteLoader,
    PromptCardsPanel, PromptCardsPanelEvent, PromptCardsPanelStyle, SubagentHeaderHandlers,
    SubagentHeaderProps, SubagentMetadataBar, SubagentSwitcherHandlers, SubagentSwitcherProps,
    SubagentTreeGroupSet, render_cross_agent_needs_you_banner, render_subagent_sheet_header,
    render_subagent_tree_switcher,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{
    PermissionDecision, PermissionPrompt, QuestionDecision, QuestionPrompt, SubagentSummary,
    UrlDecision, UrlPrompt,
};
use nmd_protocol::state::ChatWidthPreference;
use nmd_ui::{ActiveTheme, BottomSheet, DotPulseSpinner, center_box, h_stack};

use self::stream::{NeedsYouAlert, NeedsYouTarget, placeholder_summary};
use crate::app_runtime::AppRuntime;
use crate::app_state::WindowRuntimeState;
use crate::shortcuts::FindInChat;
use crate::views::ShellOverlayState;
use crate::views::app_actions::copy_text_with_toast;
use crate::views::chat_stream::{spawn_bound_chat_view, spawn_prompt_cards_panel};
use crate::views::view_helpers::observe_theme_locale;
use crate::views::workspace_view::chat_session_host::WindowRuntimeMirror;

#[derive(Clone, Debug)]
pub(crate) enum SubagentSheetEvent {
    Close,
    FocusSheet,
    SubagentChanged(SubagentId),
    SubagentRebound {
        from_subagent_id: SubagentId,
        to_subagent_id: SubagentId,
    },
    StopSubagent(SubagentId),
    OpenBackgroundTask(BackgroundTaskId),
    StopBackgroundTask(BackgroundTaskId),
    ChatEvent(Box<ChatViewEvent>),
    RespondPermission {
        request_id: String,
        decision: PermissionDecision,
    },
    RespondQuestion {
        request_id: String,
        decision: QuestionDecision,
    },
    RespondUrl {
        request_id: String,
        decision: UrlDecision,
    },
    InvalidUrl {
        title: SharedString,
        detail: SharedString,
    },
}

pub(crate) struct SubagentSheetInit {
    pub bridge: AppRuntime,
    pub overlays: Entity<ShellOverlayState>,
    pub chat_id: ChatId,
    pub subagent_id: SubagentId,
    pub chat_cwd: Option<String>,
    pub workspace_name: SharedString,
    pub workspace_root: Option<SharedString>,
    pub image_loader: Option<ImageByteLoader>,
    pub html_loader: Option<HtmlDocumentLoader>,
    pub chat_width: ChatWidthPreference,
    pub auto_load_external_images: bool,
    pub window_handle: AnyWindowHandle,
    pub window_runtime: Entity<WindowRuntimeState>,
    pub all_subagents: Vec<SubagentSummary>,
    pub pending_permissions: Vec<PermissionPrompt>,
    pub pending_questions: Vec<QuestionPrompt>,
    pub pending_url_elicitations: Vec<UrlPrompt>,
}

pub(crate) struct SubagentSheet {
    pub(super) bridge: AppRuntime,
    pub(super) overlays: Entity<ShellOverlayState>,
    pub(super) chat_id: ChatId,
    pub(super) chat_cwd: Option<String>,
    pub(super) workspace_root: Option<SharedString>,
    pub(super) active_subagent_id: SubagentId,
    pub(super) summary: SubagentSummary,
    pub(super) all_subagents: Vec<SubagentSummary>,
    pub(super) pending_permissions: Vec<PermissionPrompt>,
    pub(super) pending_questions: Vec<QuestionPrompt>,
    pub(super) pending_url_elicitations: Vec<UrlPrompt>,
    pub(super) prompt_cards: Entity<PromptCardsPanel>,
    pub(super) chat_view: Entity<ChatView>,
    chat_host: ChatTranscriptHost,
    pub(super) metadata_bar: Entity<SubagentMetadataBar>,
    pub(super) stream_handle: Option<SubagentStreamHandle>,
    pub(super) stream_task: Option<Task<()>>,
    pub(super) open_generation: u64,
    open: bool,
    pub(super) loading: bool,
    pub(super) stopping: bool,
    pub(super) switcher_open: bool,
    expanded_tree_sections: SubagentTreeGroupSet,
    pub(super) window_runtime: WindowRuntimeMirror,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SubagentSheetEvent> for SubagentSheet {}

impl Focusable for SubagentSheet {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SubagentSheet {
    pub(crate) fn new(init: SubagentSheetInit, cx: &mut Context<Self>) -> Self {
        let initial_summary = init
            .all_subagents
            .iter()
            .find(|item| item.subagent_id == init.subagent_id)
            .cloned()
            .unwrap_or_else(|| placeholder_summary(init.subagent_id.clone()));

        let window_runtime = WindowRuntimeMirror::from_entity(&init.window_runtime, cx);
        let workspace_root = init.workspace_root.clone();

        let mut view_config = window_runtime.chat_view_config(
            init.workspace_root,
            init.window_handle,
            init.auto_load_external_images,
        );
        view_config.image_loader = init.image_loader.clone();
        view_config.html_loader = init.html_loader;
        view_config.side_chat_action_enabled = true;
        view_config.compact_subagent_mode = true;

        let (chat_host, chat_view) = spawn_bound_chat_view(
            init.chat_id.clone(),
            init.workspace_name,
            init.chat_width,
            &view_config,
            cx,
        );

        chat_view.update(cx, |view, cx| {
            view.set_subagent_stream(init.subagent_id.clone(), cx);
        });

        let chat_sub = cx.subscribe(&chat_view, |this, _view, event, cx| {
            this.handle_chat_view_event(event, cx);
        });
        let metadata_bar = cx.new(|cx| {
            SubagentMetadataBar::new(initial_summary.clone(), window_runtime.window_visible, cx)
        });

        let prompt_cards =
            spawn_prompt_cards_panel(PromptCardsPanelStyle::SubagentSheet, init.image_loader, cx);

        let prompt_cards_sub = cx.subscribe(&prompt_cards, |this, _panel, event, cx| match event {
            PromptCardsPanelEvent::RespondPermission {
                request_id,
                decision,
            } => cx.emit(SubagentSheetEvent::RespondPermission {
                request_id: request_id.clone(),
                decision: decision.clone(),
            }),
            PromptCardsPanelEvent::RespondQuestion {
                request_id,
                decision,
            } => cx.emit(SubagentSheetEvent::RespondQuestion {
                request_id: request_id.clone(),
                decision: decision.clone(),
            }),
            PromptCardsPanelEvent::RespondUrl {
                request_id,
                decision,
            } => cx.emit(SubagentSheetEvent::RespondUrl {
                request_id: request_id.clone(),
                decision: *decision,
            }),
            PromptCardsPanelEvent::CopyCode(code) => {
                copy_text_with_toast(
                    &this.overlays,
                    code.as_ref(),
                    ToastMessage::ChatCopied,
                    None,
                    cx,
                );
            }
            PromptCardsPanelEvent::InvalidUrl { title, detail } => {
                cx.emit(SubagentSheetEvent::InvalidUrl {
                    title: title.clone(),
                    detail: detail.clone(),
                });
            }
            PromptCardsPanelEvent::OpenSubagent(_) | PromptCardsPanelEvent::HeightChanged => {}
        });

        let window_runtime_sub = cx.observe(&init.window_runtime, |this, rt, cx| {
            let view = this.chat_view.clone();
            let vis_changed = this.window_runtime.sync_views(*rt.read(cx), &[view], cx);

            if vis_changed {
                this.sync_metadata_bar(cx);
            }
        });

        let [theme_sub, locale_sub] = observe_theme_locale(cx);
        let focus_handle = cx.focus_handle();

        let mut sheet = Self {
            bridge: init.bridge,
            overlays: init.overlays,
            chat_id: init.chat_id,
            chat_cwd: init.chat_cwd,
            workspace_root,
            active_subagent_id: init.subagent_id.clone(),
            summary: initial_summary,
            all_subagents: init.all_subagents,
            pending_permissions: init.pending_permissions,
            pending_questions: init.pending_questions,
            pending_url_elicitations: init.pending_url_elicitations,
            prompt_cards,
            chat_view,
            chat_host,
            metadata_bar,
            stream_handle: None,
            stream_task: None,
            open_generation: 0,
            open: true,
            loading: true,
            stopping: false,
            switcher_open: false,
            expanded_tree_sections: SubagentTreeGroupSet::default(),
            window_runtime,
            focus_handle,
            _subscriptions: vec![
                chat_sub,
                prompt_cards_sub,
                window_runtime_sub,
                theme_sub,
                locale_sub,
            ],
        };
        sheet.sync_prompt_cards(cx);
        sheet.open_target(init.subagent_id, false, cx);

        sheet
    }

    #[cfg(test)]
    pub(crate) fn active_subagent_id(&self) -> &SubagentId {
        &self.active_subagent_id
    }

    pub(crate) fn chat_view(&self) -> &Entity<ChatView> {
        &self.chat_view
    }

    pub(crate) fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open == open {
            return;
        }

        self.open = open;

        if !open {
            self.switcher_open = false;
        }

        cx.notify();
    }

    pub(crate) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.chat_view.read(cx).row_count() == 0 {
            return;
        }
        self.chat_view.update(cx, |view, cx| {
            view.open_find(window, cx);
        });
    }

    pub(crate) fn close_find_if_open(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.chat_view.read(cx).is_find_open() {
            return false;
        }

        self.chat_view.update(cx, |view, cx| {
            view.close_find(cx);
        });

        true
    }

    pub(crate) fn set_chat_width(&mut self, width: ChatWidthPreference, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |view, cx| {
            view.set_chat_width(width, cx);
        });
    }

    pub(crate) fn set_auto_load_external_images(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |view, cx| {
            view.set_auto_load_external_images(enabled, cx);
        });
    }

    /// Switches the open drawer to another subagent (drops the previous RAII handle first).
    pub(crate) fn switch_subagent(&mut self, subagent_id: SubagentId, cx: &mut Context<Self>) {
        if self.active_subagent_id == subagent_id && !self.loading {
            self.switcher_open = false;
            cx.notify();
            return;
        }

        self.open_target(subagent_id, true, cx);
    }

    /// Refreshes the subagent roster and pending interaction slots from the parent chat.
    pub(crate) fn sync_parent_slots(
        &mut self,
        all_subagents: Vec<SubagentSummary>,
        pending_permissions: Vec<PermissionPrompt>,
        pending_questions: Vec<QuestionPrompt>,
        pending_url_elicitations: Vec<UrlPrompt>,
        cx: &mut Context<Self>,
    ) {
        if let Some(updated) = all_subagents
            .iter()
            .find(|item| item.subagent_id == self.active_subagent_id)
        {
            self.summary = updated.clone();
            if !self.summary.status.is_active() {
                self.stopping = false;
            }
        }

        self.all_subagents = all_subagents;
        self.pending_permissions = pending_permissions;
        self.pending_questions = pending_questions;
        self.pending_url_elicitations = pending_url_elicitations;
        self.sync_prompt_cards(cx);
        self.sync_metadata_bar(cx);
        cx.notify();
    }

    pub(crate) fn clear_permission_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.prompt_cards.update(cx, |panel, cx| {
            panel.clear_permission_submitting(request_id, cx);
        });
    }

    pub(crate) fn clear_question_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.prompt_cards.update(cx, |panel, cx| {
            panel.clear_question_submitting(request_id, cx);
        });
    }

    pub(crate) fn clear_url_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.prompt_cards.update(cx, |panel, cx| {
            panel.clear_url_submitting(request_id, cx);
        });
    }

    pub(crate) fn mark_stop_finished(&mut self, cx: &mut Context<Self>) {
        if self.stopping {
            self.stopping = false;
            cx.notify();
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "escape" {
            cx.stop_propagation();

            if self.close_find_if_open(cx) {
                window.focus(&self.focus_handle, cx);
                return;
            }

            if self.switcher_open {
                self.switcher_open = false;
                cx.notify();
            } else {
                cx.emit(SubagentSheetEvent::Close);
            }
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let weak_parent = cx.weak_entity();
        let weak_toggle = cx.weak_entity();
        let weak_stop = cx.weak_entity();
        let weak_close = cx.weak_entity();

        render_subagent_sheet_header(
            &SubagentHeaderProps {
                active_subagent_id: &self.active_subagent_id,
                summary: &self.summary,
                all_subagents: &self.all_subagents,
                active_has_attention: self.has_attention_for(&self.active_subagent_id),
                switcher_open: self.switcher_open,
                stopping: self.stopping,
            },
            SubagentHeaderHandlers {
                on_select_parent: Rc::new(move |parent_id, _window, cx| {
                    let _ = weak_parent.update(cx, |this, cx| {
                        this.switch_subagent(parent_id, cx);
                    });
                }),
                on_toggle_switcher: Rc::new(move |_window, cx| {
                    let _ = weak_toggle.update(cx, |this, cx| {
                        this.switcher_open = !this.switcher_open;
                        cx.notify();
                    });
                }),
                on_stop: Rc::new(move |stop_id, _window, cx| {
                    let _ = weak_stop.update(cx, |this, cx| {
                        if !this.stopping {
                            this.stopping = true;
                            cx.emit(SubagentSheetEvent::StopSubagent(stop_id));
                            cx.notify();
                        }
                    });
                }),
                on_close: Rc::new(move |_window, cx| {
                    let _ = weak_close.update(cx, |_this, cx| {
                        cx.emit(SubagentSheetEvent::Close);
                    });
                }),
            },
            cx,
        )
    }

    fn render_needs_you_banner(&self, alert: NeedsYouAlert, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.weak_entity();
        let target = alert.target;

        render_cross_agent_needs_you_banner(
            alert.label,
            Rc::new(move |_window, cx| {
                let target = target.clone();

                let _ = weak.update(cx, |this, cx| match target {
                    NeedsYouTarget::Main => cx.emit(SubagentSheetEvent::Close),
                    NeedsYouTarget::Subagent(other_id) => {
                        this.switch_subagent(other_id, cx);
                    }
                });
            }),
            cx,
        )
    }

    fn render_switcher_dropdown(&self, cx: &mut Context<Self>) -> AnyElement {
        let weak_main = cx.weak_entity();
        let weak_select = cx.weak_entity();
        let weak_perm = cx.weak_entity();
        let weak_expand = cx.weak_entity();
        let weak_dismiss = cx.weak_entity();

        render_subagent_tree_switcher(
            &SubagentSwitcherProps {
                active_subagent_id: &self.active_subagent_id,
                all_subagents: &self.all_subagents,
                pending_permissions: &self.pending_permissions,
                pending_questions: &self.pending_questions,
                pending_url_elicitations: &self.pending_url_elicitations,
                submitting_permissions: self.prompt_cards.read(cx).submitting_permissions(),
                expanded_tree_sections: self.expanded_tree_sections,
            },
            SubagentSwitcherHandlers {
                on_select_main: Rc::new(move |_window, cx| {
                    let _ = weak_main.update(cx, |_this, cx| {
                        cx.emit(SubagentSheetEvent::Close);
                    });
                }),
                on_select_subagent: Rc::new(move |target_id, _window, cx| {
                    let _ = weak_select.update(cx, |this, cx| {
                        this.switch_subagent(target_id, cx);
                    });
                }),
                on_permission_decision: Rc::new(move |req_id, decision, _window, cx| {
                    let _ = weak_perm.update(cx, |this, cx| {
                        this.prompt_cards.update(cx, |panel, cx| {
                            panel.submit_permission(req_id, decision, cx);
                        });
                    });
                }),
                on_expand_section: Rc::new(move |group_kind, _window, cx| {
                    let _ = weak_expand.update(cx, |this, cx| {
                        this.expanded_tree_sections.insert(group_kind);
                        cx.notify();
                    });
                }),
                on_dismiss: Some(Rc::new(move |_window, cx| {
                    let _ = weak_dismiss.update(cx, |this, cx| {
                        if this.switcher_open {
                            this.switcher_open = false;
                            cx.notify();
                        }
                    });
                })),
            },
            cx,
        )
    }
}

impl Render for SubagentSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fg_muted = cx.theme().fg_muted;
        let accent = cx.theme().accent;
        let has_rows = self.chat_view.read(cx).row_count() > 0;

        let body: AnyElement = if self.loading && !has_rows {
            h_stack(8.0)
                .flex_1()
                .min_h_0()
                .justify_center()
                .text_size(px(13.0))
                .text_color(fg_muted)
                .child(
                    DotPulseSpinner::new("subagent-sheet-loading-dots")
                        .size(px(15.0))
                        .color(accent),
                )
                .child(tr!(cx, "subagent.loading"))
                .into_any_element()
        } else if !has_rows {
            center_box()
                .flex_1()
                .min_h_0()
                .text_size(px(13.0))
                .text_color(fg_muted)
                .child(tr!(cx, "subagent.empty"))
                .into_any_element()
        } else {
            self.chat_host
                .render_stage(self.chat_view.clone(), None)
                .into_any_element()
        };

        let header = self.render_header(cx);
        let metadata_bar = self.metadata_bar.clone();
        let needs_you = self
            .cross_agent_needs_you(cx)
            .map(|alert| self.render_needs_you_banner(alert, cx));
        let has_scoped_prompts = !self.prompt_cards.read(cx).is_empty();
        let switcher_dropdown = self
            .switcher_open
            .then(|| self.render_switcher_dropdown(cx));
        let weak_close = cx.weak_entity();

        let mut drawer = BottomSheet::new("subagent-sheet")
            .open(self.open)
            .min_height(px(280.0))
            .backdrop_px(px(12.0))
            .backdrop_pt(px(12.0))
            .specular_top(false)
            .focus_handle(self.focus_handle.clone())
            .panel_debug_selector(|| "subagent-sheet-drawer".to_string())
            .backdrop_debug_selector(|| "subagent-sheet-backdrop".to_string())
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_panel_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                if this.switcher_open {
                    this.switcher_open = false;
                    cx.notify();
                }
            }))
            .on_close(move |_window, cx| {
                let _ = weak_close.update(cx, |_this, cx| {
                    cx.emit(SubagentSheetEvent::Close);
                });
            })
            .child(header)
            .child(metadata_bar);

        if let Some(banner) = needs_you {
            drawer = drawer.child(banner);
        }

        drawer = drawer.child(body);

        if has_scoped_prompts {
            drawer = drawer.child(self.prompt_cards.clone());
        }
        if let Some(dropdown) = switcher_dropdown {
            drawer = drawer.child(dropdown);
        }

        div()
            .absolute()
            .inset_0()
            .on_action(cx.listener(|this, _: &FindInChat, window, cx| {
                this.open_find(window, cx);
            }))
            .child(drawer)
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use nmd_protocol::chat::{QuestionPromptDeliveryMode, QuestionPromptSource, SubagentStatus};
    use nmd_protocol::fixtures::question_prompt;
    use nmd_protocol::state::FrameRateLimit;

    use super::*;
    use crate::views::test_support::PanelTestHarness;

    #[gpui::test]
    async fn subagent_sheet_ignores_async_questions_for_needs_you_banner(cx: &mut TestAppContext) {
        let subagent_id = SubagentId::from("sa-1");

        let summary = SubagentSummary {
            subagent_id: subagent_id.clone(),
            label: "Worker".into(),
            status: SubagentStatus::Running,
            ..placeholder_summary(subagent_id.clone())
        };

        let mut async_main =
            question_prompt("async-main", QuestionPromptSource::AsyncMessage, Vec::new());
        async_main.delivery_mode = QuestionPromptDeliveryMode::Async;
        async_main.source_message_id = Some("msg-1".into());

        let async_subagent = QuestionPrompt {
            question_request_id: "async-sa".into(),
            subagent_id: Some(subagent_id.clone()),
            subagent_label: Some("Worker".into()),
            ..async_main.clone()
        };

        let blocking_main = QuestionPrompt {
            question_request_id: "rpc-main".into(),
            source: QuestionPromptSource::ElicitationForm,
            delivery_mode: QuestionPromptDeliveryMode::Optional,
            source_message_id: None,
            ..async_main.clone()
        };

        let mut h = PanelTestHarness::mount(cx, {
            let subagent_id = subagent_id.clone();
            let summary = summary.clone();
            let async_main = async_main.clone();
            let async_subagent = async_subagent.clone();

            move |store, overlays, window, cx| {
                let window_runtime = cx.new(|_| WindowRuntimeState::new(FrameRateLimit::default()));

                SubagentSheet::new(
                    SubagentSheetInit {
                        bridge: store.read(cx).runtime().clone(),
                        overlays,
                        chat_id: ChatId::from("chat-1"),
                        subagent_id,
                        chat_cwd: None,
                        workspace_name: "NiuMaDev".into(),
                        workspace_root: None,
                        image_loader: None,
                        html_loader: None,
                        chat_width: ChatWidthPreference::default(),
                        auto_load_external_images: false,
                        window_handle: window.window_handle(),
                        window_runtime,
                        all_subagents: vec![summary],
                        pending_permissions: Vec::new(),
                        pending_questions: vec![async_main, async_subagent],
                        pending_url_elicitations: Vec::new(),
                    },
                    cx,
                )
            }
        });

        assert!(h.bounds("subagent-sheet-needs-you-banner").is_none());
        assert!(
            !h.panel
                .read_with(h.visual_cx, |s, _| s.has_attention_for(&subagent_id))
        );

        h.panel.update(h.visual_cx, |sheet, cx| {
            sheet.sync_parent_slots(
                vec![summary],
                Vec::new(),
                vec![async_main, blocking_main],
                Vec::new(),
                cx,
            );
        });

        h.visual_cx.run_until_parked();
        assert!(h.bounds("subagent-sheet-needs-you-banner").is_some());
    }
}
