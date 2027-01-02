//! Live broadcast stream pump, history pagination, transcript event forwarding, and
//! cross-agent attention resolution for [`SubagentSheet`].

use gpui::{App, Context, SharedString, Task};
use nmd_base::id::SubagentId;
use nmd_chat_core::TranscriptStreamKey;
use nmd_chat_ui::{ChatViewEvent, display_subagent_label};
use nmd_i18n::tr;
use nmd_protocol::chat::{
    PermissionPrompt, QuestionPrompt, SubagentStatus, SubagentStreamEvent, SubagentSummary,
    UrlPrompt, iter_attention_targets, subagent_needs_attention,
};
use tokio::sync::broadcast;

use crate::app_runtime::{DEFAULT_HISTORY_TAIL_SIZE, HISTORY_PAGE_SIZE, OpenedSubagent};
use crate::utils::{BroadcastBatch, recv_broadcast_batch};
use crate::views::app_actions::handle_common_chat_view_event;
use crate::views::chat_stream::prepend_history_page;
use crate::views::subagent_sheet::{SubagentSheet, SubagentSheetEvent};
use crate::views::workspace_view::chat_session_host::load_background_task_output_for_view;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum NeedsYouTarget {
    Main,
    Subagent(SubagentId),
}

pub(super) struct NeedsYouAlert {
    pub(super) target: NeedsYouTarget,
    pub(super) label: SharedString,
}

impl SubagentSheet {
    pub(super) fn open_target(
        &mut self,
        subagent_id: SubagentId,
        emit_changed: bool,
        cx: &mut Context<Self>,
    ) {
        self.open_generation = self.open_generation.wrapping_add(1);
        let generation = self.open_generation;
        self.active_subagent_id = subagent_id.clone();
        self.switcher_open = false;
        self.stopping = false;
        self.loading = true;
        self.stream_task = None;
        self.stream_handle = None;
        self.chat_view.update(cx, |view, cx| {
            view.set_subagent_stream(subagent_id.clone(), cx);
        });

        if let Some(found) = self
            .all_subagents
            .iter()
            .find(|item| item.subagent_id == subagent_id)
        {
            self.summary = found.clone();
        } else {
            self.summary = placeholder_summary(subagent_id.clone());
        }

        self.sync_prompt_cards(cx);
        self.sync_metadata_bar(cx);

        if emit_changed {
            cx.emit(SubagentSheetEvent::SubagentChanged(subagent_id.clone()));
        }

        let weak = cx.weak_entity();
        let chat_id = self.chat_id.clone();

        self.bridge.open_subagent(
            chat_id,
            subagent_id,
            Some(DEFAULT_HISTORY_TAIL_SIZE),
            cx,
            move |opened, async_cx| {
                let _ = weak.update(async_cx, |this, cx| {
                    this.finish_open_target(generation, opened, cx);
                });
            },
        );

        cx.notify();
    }

    fn finish_open_target(
        &mut self,
        generation: u64,
        opened: Option<OpenedSubagent>,
        cx: &mut Context<Self>,
    ) {
        if self.open_generation != generation {
            return;
        }

        self.loading = false;

        let Some(mut opened) = opened else {
            cx.notify();
            return;
        };

        self.summary = opened.summary;
        self.active_subagent_id = opened.subagent_id;

        if !self.summary.status.is_active() {
            self.stopping = false;
        }

        let prepared_view = opened.prepared_view;
        let active_subagent = self.active_subagent_id.clone();
        self.chat_view.update(cx, |view, cx| {
            view.set_subagent_stream(active_subagent, cx);
            view.apply_preparsed_snapshot(prepared_view, cx);
        });
        let receiver = opened.handle.take_receiver();
        self.stream_handle = Some(opened.handle);
        self.stream_task = receiver.map(|rx| self.spawn_stream_pump(generation, rx, cx));
        self.sync_prompt_cards(cx);
        self.sync_metadata_bar(cx);
        cx.notify();
    }

    fn spawn_stream_pump(
        &self,
        generation: u64,
        mut rx: broadcast::Receiver<SubagentStreamEvent>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                match recv_broadcast_batch(&mut rx, Some(64)).await {
                    BroadcastBatch::Items { items, lagged } => {
                        let keep_going = this
                            .update(cx, |this, cx| {
                                if this.open_generation != generation {
                                    return false;
                                }

                                this.apply_stream_events(items, cx);

                                if lagged {
                                    let target = this.active_subagent_id.clone();
                                    this.open_target(target, false, cx);
                                    return false;
                                }

                                true
                            })
                            .unwrap_or(false);

                        if !keep_going {
                            break;
                        }
                    }
                    BroadcastBatch::Lagged => {
                        let _ = this.update(cx, |this, cx| {
                            if this.open_generation == generation {
                                let target = this.active_subagent_id.clone();
                                this.open_target(target, false, cx);
                            }
                        });

                        break;
                    }
                    BroadcastBatch::Closed => break,
                }
            }
        })
    }

    fn apply_stream_events(&mut self, events: Vec<SubagentStreamEvent>, cx: &mut Context<Self>) {
        let mut patches = Vec::new();
        let mut summary_changed = false;

        for event in events {
            match event {
                SubagentStreamEvent::Rebound {
                    from_subagent_id,
                    to_subagent_id,
                } => {
                    if self.active_subagent_id == from_subagent_id {
                        self.active_subagent_id = to_subagent_id.clone();
                        self.summary.subagent_id = to_subagent_id.clone();

                        if let Some(handle) = self.stream_handle.as_mut() {
                            handle.update_subagent_id(to_subagent_id.clone());
                        }

                        self.chat_view.update(cx, |view, cx| {
                            view.set_subagent_stream(to_subagent_id.clone(), cx);
                        });

                        summary_changed = true;
                        cx.emit(SubagentSheetEvent::SubagentRebound {
                            from_subagent_id,
                            to_subagent_id,
                        });
                    }
                }
                SubagentStreamEvent::SummaryUpdated(summary) => {
                    if summary.subagent_id == self.active_subagent_id {
                        self.summary = *summary;
                        if !self.summary.status.is_active() {
                            self.stopping = false;
                        }
                        summary_changed = true;
                    }
                }
                SubagentStreamEvent::Delta { subagent_id, delta } => {
                    if subagent_id == self.active_subagent_id {
                        patches.push(delta);
                    }
                }
            }
        }

        if !patches.is_empty() {
            let apply_summary = self
                .chat_view
                .update(cx, |view, cx| view.apply_deltas_batch(&patches, cx));

            if apply_summary.revision_gap {
                let target = self.active_subagent_id.clone();
                self.open_target(target, false, cx);
                return;
            }
        }

        if summary_changed {
            self.sync_prompt_cards(cx);
            self.sync_metadata_bar(cx);
            cx.notify();
        }
    }

    pub(super) fn handle_chat_view_event(&mut self, event: &ChatViewEvent, cx: &mut Context<Self>) {
        if handle_common_chat_view_event(
            &self.overlays,
            event,
            self.chat_cwd.as_deref(),
            self.workspace_root.as_deref(),
            cx,
        ) {
            return;
        }

        match event {
            ChatViewEvent::QuoteSelection(_)
            | ChatViewEvent::AskInSideChat(_)
            | ChatViewEvent::SendToTerminal(_)
            | ChatViewEvent::AddFileReference(_)
            | ChatViewEvent::LoadItemDetails { .. } => {
                cx.emit(SubagentSheetEvent::ChatEvent(Box::new(event.clone())));
            }
            ChatViewEvent::OpenSubagent { subagent_id, .. } => {
                self.switch_subagent(subagent_id.clone(), cx);
            }
            ChatViewEvent::StopSubagent { subagent_id, .. } => {
                cx.emit(SubagentSheetEvent::StopSubagent(subagent_id.clone()));
            }
            ChatViewEvent::LoadOlderHistory {
                before_index,
                request_epoch,
                ..
            } => {
                self.load_older_subagent_page(*before_index, *request_epoch, cx);
            }
            ChatViewEvent::OpenBackgroundTask { task_id, .. } => {
                cx.emit(SubagentSheetEvent::OpenBackgroundTask(task_id.clone()));
            }
            ChatViewEvent::LoadBackgroundTaskOutput { task_id, .. } => {
                load_background_task_output_for_view(
                    &self.bridge,
                    self.chat_id.clone(),
                    &self.chat_view,
                    task_id.clone(),
                    cx,
                );
            }
            ChatViewEvent::StopBackgroundTask { task_id, .. } => {
                cx.emit(SubagentSheetEvent::StopBackgroundTask(task_id.clone()));
            }
            ChatViewEvent::FocusComposer => {
                cx.emit(SubagentSheetEvent::FocusSheet);
            }
            ChatViewEvent::CopyText(_)
            | ChatViewEvent::OpenUrl(_)
            | ChatViewEvent::OpenFile(_)
            | ChatViewEvent::RevealFile(_)
            | ChatViewEvent::OpenArtifact { .. }
            | ChatViewEvent::OpenImageLightbox(_)
            | ChatViewEvent::OpenMermaidLightbox(_)
            | ChatViewEvent::ImageActionNotice(_)
            | ChatViewEvent::OpenParentChat(_)
            | ChatViewEvent::ProceedArtifact { .. }
            | ChatViewEvent::ReopenAsyncQuestion { .. }
            | ChatViewEvent::ForkTurn { .. }
            | ChatViewEvent::RewindTurn { .. }
            | ChatViewEvent::SlotsChanged { .. }
            | ChatViewEvent::MetricsChanged { .. }
            | ChatViewEvent::PlanDockedChanged { .. }
            | ChatViewEvent::SubagentsDockedChanged { .. }
            | ChatViewEvent::MinimapChanged { .. }
            | ChatViewEvent::FindQueryChanged { .. }
            | ChatViewEvent::LoadEarlierFindMatch { .. } => {}
        }
    }

    fn load_older_subagent_page(
        &self,
        before_index: usize,
        request_epoch: u64,
        cx: &mut Context<Self>,
    ) {
        let chat_view_weak = self.chat_view.downgrade();
        let chat_id = self.chat_id.clone();
        let subagent_id = self.active_subagent_id.clone();
        let stream = TranscriptStreamKey::Subagent {
            chat_id: chat_id.clone(),
            subagent_id: subagent_id.clone(),
        };
        let generation = self.open_generation;
        let weak_self = cx.weak_entity();

        self.bridge.load_subagent_page(
            chat_id,
            subagent_id,
            before_index,
            HISTORY_PAGE_SIZE,
            cx,
            move |page_snapshot, async_cx| {
                let still_matching = weak_self
                    .read_with(async_cx, |this, _| this.open_generation == generation)
                    .unwrap_or(false);

                if !still_matching {
                    let _ = chat_view_weak.update(async_cx, |view, cx| {
                        view.finish_older_history_load(request_epoch, cx);
                    });
                    return;
                }

                match page_snapshot {
                    Some(prepared) => {
                        let _ = chat_view_weak.update(async_cx, |view, cx| {
                            let _ = prepend_history_page(
                                view,
                                stream,
                                request_epoch,
                                before_index,
                                prepared,
                                cx,
                            );
                        });
                    }
                    None => {
                        let _ = chat_view_weak.update(async_cx, |view, cx| {
                            view.finish_older_history_load(request_epoch, cx);
                        });
                    }
                }
            },
        );
    }

    pub(super) fn sync_metadata_bar(&self, cx: &mut Context<Self>) {
        let summary = self.summary.clone();
        let visible = self.window_runtime.window_visible;
        self.metadata_bar.update(cx, |bar, cx| {
            bar.set_state(summary, visible, cx);
        });
    }

    pub(super) fn sync_prompt_cards(&self, cx: &mut Context<Self>) {
        let permissions: Vec<PermissionPrompt> = self
            .pending_permissions
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
            .cloned()
            .collect();

        let questions: Vec<QuestionPrompt> = self
            .pending_questions
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
            .cloned()
            .collect();

        let urls: Vec<UrlPrompt> = self
            .pending_url_elicitations
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
            .cloned()
            .collect();

        self.prompt_cards.update(cx, |panel, cx| {
            panel.sync(permissions, questions, urls, cx);
        });
    }

    pub(super) fn cross_agent_needs_you(&self, cx: &App) -> Option<NeedsYouAlert> {
        iter_attention_targets(
            &self.pending_permissions,
            &self.pending_questions,
            &self.pending_url_elicitations,
        )
        .find(|(id, _)| *id != Some(&self.active_subagent_id))
        .map(|(id, label)| self.build_needs_you_alert(id, label, cx))
    }

    fn build_needs_you_alert(
        &self,
        subagent_id: Option<&SubagentId>,
        subagent_label: Option<&str>,
        cx: &App,
    ) -> NeedsYouAlert {
        let Some(other_id) = subagent_id else {
            return NeedsYouAlert {
                target: NeedsYouTarget::Main,
                label: tr!(cx, "subagent.main_agent"),
            };
        };

        let resolved = subagent_label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| SharedString::from(s.to_string()))
            .or_else(|| {
                self.all_subagents
                    .iter()
                    .find(|item| &item.subagent_id == other_id)
                    .map(|item| display_subagent_label(item, cx))
            })
            .unwrap_or_else(|| tr!(cx, "subagent.default_label"));

        NeedsYouAlert {
            target: NeedsYouTarget::Subagent(other_id.clone()),
            label: resolved,
        }
    }

    pub(super) fn has_attention_for(&self, subagent_id: &SubagentId) -> bool {
        subagent_needs_attention(
            subagent_id,
            &self.pending_permissions,
            &self.pending_questions,
            &self.pending_url_elicitations,
        )
    }
}

pub(super) fn placeholder_summary(subagent_id: SubagentId) -> SubagentSummary {
    SubagentSummary {
        subagent_id,
        parent_subagent_id: None,
        turn: 0,
        label: String::new(),
        agent_type: None,
        model: None,
        effort: None,
        status: SubagentStatus::Unknown,
        started_at_ms: 0,
        settled_at_ms: None,
        tokens: None,
        tool_count: None,
        current_operation: None,
        last_message: None,
        error: None,
        is_background: false,
        can_stop: false,
        has_transcript: true,
    }
}
