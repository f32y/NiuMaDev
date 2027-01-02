//! Per-row transcript dispatch and lightweight inline row renderers (notices, Q&A, fork banners).

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, canvas, div, px,
};
use nmd_base::format::format_byte_size;
use nmd_base::id::TranscriptItemId;
use nmd_chat_core::format_assistant_reply_preview;
use nmd_i18n::tr;
use nmd_protocol::chat::{NoticeLevel, NoticeType, QuestionAnswerOutcome};
use nmd_protocol::state::FrameRateLimit;
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Divider, Icon, IconName, ShimmerText,
    StreamFadeLookup, StyledExt, UiSize, UiTone, h_between, h_flex, h_stack, text_el, v_flex,
    v_stack,
};

use crate::artifact_card::{
    ArtifactActionHandler, ArtifactCardVariant, PlanArtifactCard, PlanArtifactCardData,
};
use crate::background_task_card::{
    BackgroundTaskCardRenderContext, render_background_task_group_row,
};
use crate::cache_util::PendingAssetQueues;
use crate::chat_find::FindSegmentKey;
use crate::chat_view::{ChatView, ChatViewEvent, MessageActionTarget, chat_max_width_px};
use crate::diff_summary::{TurnFooterRenderContext, render_turn_footer};
use crate::disclosures::{DisclosureKind, DisclosureStateExt};
use crate::grouper::{
    ArtifactRow, AssistantAsyncQuestionsRow, AssistantRow, ForkBannerInfo, NoticeRow,
    PendingStatusRow, PreparedRow, QuestionAnswerRow, UserRow, format_elapsed_duration,
};
use crate::image_cache::{
    ImageDecodeRequest, ImageGalleryItem, InlineImageRenderOpts, render_inline_image_gallery,
};
use crate::markdown::{
    MarkdownRenderContext, collect_message_image_gallery, render_markdown_block_iter,
};
use crate::minimap::MINIMAP_MIN_TURNS;
use crate::plan_card::{render_plan_card, render_standalone_plan_chip};
use crate::selection::{FindSegmentLookup, SelectionRenderContext};
use crate::subagent_card::{SubagentCardRenderContext, render_subagent_group_row};
use crate::user_bubble::{UserBubbleRenderContext, render_user_bubble, user_bubble_expand_key};
use crate::work_group::{WorkGroupRenderContext, render_work_group};

impl ChatView {
    pub(super) fn render_row(
        &self,
        index: usize,
        frame_now_ms: u64,
        entity: Entity<Self>,
        pending: &mut PendingAssetQueues,
        cx: &App,
    ) -> AnyElement {
        let Some(row) = self.transcript.grouper.get(index).cloned() else {
            return div().into_any_element();
        };

        let active_target = self.active_action_target();
        let selection_bg = cx.theme().accent.opacity(0.24);
        let cbs = &self.row_callbacks;
        let fade_duration_ms = self.stream.fade_duration_ms(cx);

        let fade_frame_interval = match self.stream.frame_rate_limit {
            FrameRateLimit::Vsync => None,
            limit => Some(limit.frame_interval(self.stream.display_refresh_interval)),
        };

        let fade_lookup = (!self.stream.fade_items.is_empty() && fade_duration_ms > 0).then(|| {
            StreamFadeLookup {
                items: &self.stream.fade_items,
                states: &self.stream.fade_states,
                now: cx.background_executor().now(),
                duration_ms: fade_duration_ms,
                frame_interval: fade_frame_interval,
            }
        });

        let sel_ctx = SelectionRenderContext::new(
            row.key().clone(),
            index,
            self.selection.range.as_ref(),
            selection_bg,
            Rc::clone(&self.selection.registry),
        )
        .with_find(self.find_highlight_for_row(index, row.key(), cx));

        let agent_hover_target = match row.as_ref() {
            PreparedRow::AssistantMarkdown(r) => Some((r.key.clone(), r.turn)),
            PreparedRow::WorkGroup(r) => Some((r.key.clone(), r.turn)),
            PreparedRow::TurnFooter(r) => Some((r.key.clone(), r.turn)),
            _ => None,
        };

        let content = match row.as_ref() {
            PreparedRow::ForkBanner(banner) => render_fork_banner(&banner.info, entity.clone(), cx),
            PreparedRow::ForkBoundary(_) => render_fork_boundary(cx),
            PreparedRow::UserMessage(user) => self.render_user_message_row(
                user,
                frame_now_ms,
                &active_target,
                fade_frame_interval,
                &sel_ctx,
                &entity,
                &mut pending.images,
                cx,
            ),
            PreparedRow::PlanCard(plan_card) => render_plan_card(plan_card, cx),
            PreparedRow::PlanChip(plan_chip) => {
                let state = self
                    .disclosures
                    .animated
                    .kind_state(DisclosureKind::PlanChip, plan_chip.key.as_ref());

                render_standalone_plan_chip(
                    plan_chip,
                    state.open,
                    state.mounted,
                    state.initial_open,
                    Some(Rc::clone(&cbs.on_toggle_disclosure)),
                    cx,
                )
            }
            PreparedRow::AssistantMarkdown(assistant) => self.render_assistant_markdown_row(
                assistant,
                &sel_ctx,
                fade_lookup,
                &entity,
                pending,
                cx,
            ),
            PreparedRow::WorkGroup(work) => {
                let wg_ctx = WorkGroupRenderContext {
                    now_ms: frame_now_ms,
                    owner_id: Some(entity.entity_id()),
                    workspace_root: self.workspace_root.as_deref(),
                    local_media_epoch: self.local_media_epoch,
                    disclosures: &self.disclosures.animated,
                    markdown_view_toggles: Some(&self.disclosures.markdown_view_toggles),
                    selection: Some(&sel_ctx),
                    stream_fade: fade_lookup,
                    on_toggle_disclosure: Some(Rc::clone(&cbs.on_toggle_disclosure)),
                    on_toggle_markdown_view: Some(Rc::clone(&cbs.on_toggle_markdown_view)),
                    on_copy_output: Some(Rc::clone(&cbs.on_copy_text)),
                    on_open_file: Some(Rc::clone(&cbs.on_open_file)),
                    on_reveal_file: Some(Rc::clone(&cbs.on_reveal_file)),
                    on_open_image: Some(Rc::clone(&cbs.on_open_image)),
                    on_image_context_menu: Some(Rc::clone(&cbs.on_image_context_menu)),
                    on_html_preview_action: Some(Rc::clone(&cbs.on_html_preview_action)),
                };

                render_work_group(
                    work,
                    &wg_ctx,
                    &mut pending.highlights,
                    &mut pending.images,
                    cx,
                )
            }
            PreparedRow::TurnFooter(footer) => {
                let footer_ctx = TurnFooterRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    show_actions: active_target.as_ref()
                        == Some(&MessageActionTarget::AgentTurn(footer.turn)),
                    disclosures: &self.disclosures.animated,
                    expanded_diff_file_lists: &self.disclosures.markdown_view_toggles,
                    markdown_view_toggles: Some(&self.disclosures.markdown_view_toggles),
                    on_toggle_disclosure: Some(Rc::clone(&cbs.on_toggle_disclosure)),
                    on_review_footer: Some(Rc::clone(&cbs.on_review_diff_footer)),
                    on_show_all_files: Some(Rc::clone(&cbs.on_show_all_diff_files)),
                    on_toggle_markdown_view: Some(Rc::clone(&cbs.on_toggle_markdown_view)),
                    on_copy: Some(Rc::clone(&cbs.on_copy_text)),
                    on_copy_turn: Some(Rc::clone(&cbs.on_copy_turn)),
                    on_open_file: Some(Rc::clone(&cbs.on_open_file)),
                    on_reveal_file: Some(Rc::clone(&cbs.on_reveal_file)),
                    on_fork: (!self.compact_subagent_mode).then(|| Rc::clone(&cbs.on_fork_turn)),
                };

                render_turn_footer(footer, &footer_ctx, &mut pending.highlights, cx)
            }
            PreparedRow::TurnInterrupted(interrupted) => render_transcript_divider(
                format!("turn-interrupted:{}", interrupted.key),
                tr!(cx, "chat.interrupted"),
            ),
            PreparedRow::Notice(notice) => render_notice_row(notice, Some(&sel_ctx), cx),
            PreparedRow::QuestionAnswer(qa) => render_question_answer_row(qa, Some(&sel_ctx), cx),
            PreparedRow::SubagentGroup(group) => {
                let sub_ctx = SubagentCardRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    attention_subagents: &self.transcript.attention_subagents,
                    disclosures: &self.disclosures.animated,
                    markdown_view_toggles: Some(&self.disclosures.markdown_view_toggles),
                    table_col_widths: (!self.disclosures.table_col_widths.is_empty())
                        .then_some(&self.disclosures.table_col_widths),
                    on_toggle_disclosure: Some(Rc::clone(&cbs.on_toggle_disclosure)),
                    on_open_subagent: Some(Rc::clone(&cbs.on_open_subagent)),
                    on_stop_subagent: Some(Rc::clone(&cbs.on_stop_subagent)),
                    on_copy_code: Some(Rc::clone(&cbs.on_copy_text)),
                    on_toggle_markdown_view: Some(Rc::clone(&cbs.on_toggle_markdown_view)),
                    on_resize_table_columns: Some(Rc::clone(&cbs.on_resize_table_columns)),
                    on_open_url: Some(Rc::clone(&cbs.on_open_url)),
                };

                let mut pending_md = pending.as_markdown_pending();
                render_subagent_group_row(group, &sub_ctx, &mut pending_md, cx)
            }
            PreparedRow::BackgroundTaskGroup(group) => {
                let bg_ctx = BackgroundTaskCardRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    disclosures: &self.disclosures.animated,
                    output_states: &self.disclosures.bg_task_outputs,
                    on_toggle_entry: Some(Rc::clone(&cbs.on_toggle_background_task_entry)),
                    on_open_task: Some(Rc::clone(&cbs.on_open_background_task)),
                    on_stop_task: Some(Rc::clone(&cbs.on_stop_background_task)),
                    on_copy_text: Some(Rc::clone(&cbs.on_copy_text)),
                };

                render_background_task_group_row(group, &bg_ctx, cx)
            }
            PreparedRow::Artifact(artifact) => self.render_artifact_row(artifact, &entity),
            PreparedRow::PendingStatus(status) => {
                render_pending_status_row(status, frame_now_ms, cx)
            }
        };

        let mut column = div().w_full().mx_auto();

        if let Some(max_w) = chat_max_width_px(self.chat_width) {
            column = column.max_w(px(max_w));
        }

        let column_el: AnyElement = if let Some((row_key, turn)) = agent_hover_target {
            let hover_entity = entity.clone();
            let hover_key = row_key.clone();

            column
                .id(SharedString::from(format!("agent-hover-{row_key}")))
                .on_hover(move |hovered, _window, cx| {
                    hover_entity.update(cx, |this, cx| {
                        this.set_message_row_hover(
                            hover_key.clone(),
                            MessageActionTarget::AgentTurn(turn),
                            *hovered,
                            cx,
                        );
                    });
                })
                .child(content)
                .into_any_element()
        } else {
            column.child(content).into_any_element()
        };

        self.wrap_row_with_frame_probe(index, row.as_ref(), column_el)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_user_message_row(
        &self,
        user: &UserRow,
        frame_now_ms: u64,
        active_target: &Option<MessageActionTarget>,
        fade_frame_interval: Option<Duration>,
        sel_ctx: &SelectionRenderContext<'_>,
        entity: &Entity<Self>,
        pending_images: &mut Vec<ImageDecodeRequest>,
        cx: &App,
    ) -> AnyElement {
        let cbs = &self.row_callbacks;
        let show_actions =
            active_target.as_ref() == Some(&MessageActionTarget::User(user.key.clone()));

        let rewind_caps = self
            .transcript
            .window
            .slots()
            .rewind_capabilities
            .unwrap_or_default();

        let on_rewind = (!self.compact_subagent_mode
            && !self.is_turn_active()
            && rewind_caps.any())
        .then(|| {
            let entity_rewind = entity.clone();
            let chat_id = self.chat_id.clone();
            let user_text = user.text.clone();

            Rc::new(move |turn, _window: &mut Window, cx: &mut App| {
                let chat_id = chat_id.clone();
                let preview =
                    format_assistant_reply_preview(user_text.as_ref(), 160).map(SharedString::from);

                entity_rewind.update(cx, |_this, cx| {
                    cx.emit(ChatViewEvent::RewindTurn {
                        chat_id,
                        turn,
                        preview,
                        capabilities: rewind_caps,
                    });
                });
            }) as Rc<dyn Fn(u32, &mut Window, &mut App)>
        });

        let has_actions = !user.text.is_empty() || user.created_at_ms > 0 || on_rewind.is_some();

        let on_hover = has_actions.then(|| {
            let entity_hover = entity.clone();
            let hover_key = user.key.clone();

            Rc::new(move |hovered: bool, _window: &mut Window, cx: &mut App| {
                let key = hover_key.clone();

                entity_hover.update(cx, |this, cx| {
                    this.set_message_row_hover(
                        key.clone(),
                        MessageActionTarget::User(key),
                        hovered,
                        cx,
                    );
                });
            }) as Rc<dyn Fn(bool, &mut Window, &mut App)>
        });

        let user_expand_key = user_bubble_expand_key(user.key.as_ref());

        let user_ctx = UserBubbleRenderContext {
            now_ms: frame_now_ms,
            show_actions,
            is_expanded: self
                .disclosures
                .markdown_view_toggles
                .contains(&user_expand_key),
            animate_transitions: self.stream.window_visible && !cx.reduce_motion(),
            frame_interval: fade_frame_interval,
            selection: Some(sel_ctx),
            on_hover,
            on_copy: Some(Rc::clone(&cbs.on_copy_text)),
            on_rewind,
            on_toggle_expand: Some(Rc::clone(&cbs.on_toggle_markdown_view)),
            on_open_image: Some(Rc::clone(&cbs.on_open_image)),
            on_image_context_menu: Some(Rc::clone(&cbs.on_image_context_menu)),
        };

        let bubble = render_user_bubble(user, &user_ctx, pending_images, cx);

        if let Some(total_bytes) = user.text_omitted_bytes {
            return v_stack(4.0)
                .w_full()
                .items_end()
                .child(bubble)
                .child(self.render_load_full_message_button(&user.item_id, total_bytes, entity, cx))
                .into_any_element();
        }

        bubble
    }

    fn render_load_full_message_button(
        &self,
        item_id: &TranscriptItemId,
        total_bytes: u64,
        entity: &Entity<Self>,
        _cx: &App,
    ) -> AnyElement {
        let loading = self.disclosures.in_flight_detail_loads.contains(item_id);

        let label = if loading {
            SharedString::from("Loading full message…")
        } else {
            SharedString::from(format!(
                "Load full message ({})",
                format_byte_size(total_bytes)
            ))
        };

        let click_entity = entity.clone();
        let click_id = item_id.clone();

        Button::new(
            SharedString::from(format!("load-full-text-{}", item_id.as_str())),
            label,
        )
        .size(UiSize::Xs)
        .ghost()
        .disabled(loading)
        .on_click(move |_ev, _window, cx| {
            let target_id = click_id.clone();
            click_entity.update(cx, |this, cx| {
                this.request_item_text_load(target_id, cx);
            });
        })
        .into_any_element()
    }

    fn render_assistant_markdown_row(
        &self,
        assistant: &AssistantRow,
        sel_ctx: &SelectionRenderContext<'_>,
        fade_lookup: Option<StreamFadeLookup<'_, TranscriptItemId>>,
        entity: &Entity<Self>,
        pending: &mut PendingAssetQueues,
        cx: &App,
    ) -> AnyElement {
        let cbs = &self.row_callbacks;

        let image_bundle = collect_message_image_gallery(
            assistant.key.as_ref(),
            assistant.blocks.iter().map(Arc::as_ref),
            &assistant.images,
            self.workspace_root.as_deref(),
            cx.theme().is_dark(),
            self.auto_load_external_images,
            Some(&self.disclosures.markdown_view_toggles),
        );
        let message_gallery = image_bundle.as_ref().and_then(|b| b.gallery.clone());
        let resolved_markdown_images = image_bundle.as_ref().map(|b| &b.resolved_blocks);

        let md_ctx =
            MarkdownRenderContext::new(assistant.key.as_ref(), assistant.stable_block_count)
                .workspace_root(self.workspace_root.as_deref())
                .local_media_epoch(self.local_media_epoch)
                .auto_load_external_images(self.auto_load_external_images)
                .message_images(message_gallery.clone(), resolved_markdown_images)
                .view_toggles(
                    Some(&self.disclosures.markdown_view_toggles),
                    Some(Rc::clone(&cbs.on_toggle_markdown_view)),
                )
                .table_columns(
                    (!self.disclosures.table_col_widths.is_empty())
                        .then_some(&self.disclosures.table_col_widths),
                    Some(Rc::clone(&cbs.on_resize_table_columns)),
                )
                .selection(Some(sel_ctx))
                .stream_fade(fade_lookup.and_then(|lookup| lookup.binding_for(&assistant.item_id)))
                .on_copy_code(Some(Rc::clone(&cbs.on_copy_text)))
                .image_handlers(
                    Some(Rc::clone(&cbs.on_open_image)),
                    Some(Rc::clone(&cbs.on_image_context_menu)),
                )
                .on_open_mermaid(Some(Rc::clone(&cbs.on_open_mermaid)))
                .on_open_url(Some(Rc::clone(&cbs.on_open_url)))
                .on_open_file(Some(Rc::clone(&cbs.on_open_file)))
                .html_preview(
                    Some(entity.entity_id()),
                    Some(Rc::clone(&cbs.on_html_preview_action)),
                );

        let mut body = v_stack(8.0).w_full().py(px(4.0));

        if !assistant.blocks.is_empty() {
            let mut pending_md = pending.as_markdown_pending();

            body = body.child(render_markdown_block_iter(
                assistant.blocks.iter().map(Arc::as_ref),
                &md_ctx,
                &mut pending_md,
                cx,
            ));
        }

        if !assistant.images.is_empty() {
            let mut gallery_items = Vec::with_capacity(assistant.images.len());

            for blob in &assistant.images {
                let candidate = ImageGalleryItem::from_blob_ref(blob);

                if !gallery_items
                    .iter()
                    .any(|e: &ImageGalleryItem| e.source == candidate.source)
                {
                    gallery_items.push(candidate);
                }
            }

            let shared_gallery = message_gallery.as_ref().and_then(|gallery| {
                gallery_items.first().and_then(|first| {
                    gallery
                        .iter()
                        .position(|candidate| candidate.source == first.source)
                        .map(|base_idx| (gallery, base_idx))
                })
            });

            body = body.child(render_inline_image_gallery(
                &format!("{}-resp", assistant.key),
                &gallery_items,
                520.0,
                360.0,
                InlineImageRenderOpts {
                    media_epoch: self.local_media_epoch,
                    shared_gallery,
                    on_context_menu: Some(&cbs.on_image_context_menu),
                    on_open_url: Some(&cbs.on_open_url),
                },
                &mut pending.images,
                Some(&cbs.on_open_image),
                cx,
            ));
        }

        if let Some(total_bytes) = assistant.text_omitted_bytes {
            body = body.child(h_stack(0.0).child(self.render_load_full_message_button(
                &assistant.item_id,
                total_bytes,
                entity,
                cx,
            )));
        }

        if let Some(async_q) = &assistant.async_questions {
            body = body.child(self.render_async_questions_bar(async_q, entity, cx));
        }

        body.into_any_element()
    }

    fn render_async_questions_bar(
        &self,
        async_q: &AssistantAsyncQuestionsRow,
        entity: &Entity<Self>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();

        let count_label = questions_count_label(async_q.question_count, cx);

        let queued = self
            .transcript
            .window
            .slots()
            .queued_prompts
            .as_deref()
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.async_question_message_id.as_deref() == Some(async_q.message_id.as_ref())
                })
            });

        let status_badge = if async_q.answered {
            Badge::new(tr!(cx, "prompt.outcome_answered")).tone(UiTone::Neutral)
        } else if queued {
            Badge::new(tr!(cx, "prompt.queued_badge")).tone(UiTone::Neutral)
        } else {
            Badge::new(tr!(cx, "prompt.unanswered_badge")).tone(UiTone::Accent)
        };

        let mut bar = h_between()
            .debug_selector({
                let msg_id = async_q.message_id.clone();
                move || format!("assistant-async-questions-bar:{msg_id}")
            })
            .gap(px(8.0))
            .w_full()
            .pad_xy(10.0, 6.0)
            .surface(10.0, theme.border_subtle, theme.bg_control.opacity(0.45))
            .child(
                h_stack(6.0)
                    .min_w_0()
                    .child(
                        Icon::new(IconName::LiveHelp)
                            .size(px(13.5))
                            .color(theme.accent),
                    )
                    .child(
                        text_el(12.0, theme.fg_primary, count_label)
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .child(status_badge),
            );

        if !async_q.answered && !queued && !self.compact_subagent_mode {
            let chat_id = self.chat_id.clone();
            let message_id = async_q.message_id.clone();
            let entity_reopen = entity.clone();

            bar = bar.child(
                div()
                    .debug_selector({
                        let msg_id = async_q.message_id.clone();
                        move || format!("reopen-async-question-btn:{msg_id}")
                    })
                    .child(
                        Button::new(
                            SharedString::from(format!("reopen-async-q-{}", async_q.message_id)),
                            tr!(cx, "prompt.open_questions"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(move |_event, _window, cx| {
                            let chat_id = chat_id.clone();
                            let message_id = message_id.clone();

                            entity_reopen.update(cx, |_this, cx| {
                                cx.emit(ChatViewEvent::ReopenAsyncQuestion {
                                    chat_id,
                                    message_id,
                                });
                            });
                        }),
                    ),
            );
        }

        bar.into_any_element()
    }

    fn render_artifact_row(&self, artifact: &ArtifactRow, entity: &Entity<Self>) -> AnyElement {
        let data = PlanArtifactCardData {
            artifact_id: artifact.artifact_id.clone(),
            artifact_type: artifact.artifact_type,
            title: artifact.title.clone(),
            summary: artifact.summary.clone(),
            path: artifact.path.clone(),
            request_feedback: artifact.request_feedback,
            status: artifact.status,
        };

        let emit_action = |event: ChatViewEvent| -> ArtifactActionHandler {
            let entity = entity.clone();
            Rc::new(move |_window, cx| {
                let event = event.clone();
                entity.update(cx, |_this, cx| cx.emit(event));
            })
        };

        let on_proceed = Some(emit_action(ChatViewEvent::ProceedArtifact {
            chat_id: self.chat_id.clone(),
            artifact_id: artifact.artifact_id.clone(),
            title: artifact.title.clone(),
            path: artifact.path.clone(),
        }));

        let on_open = artifact.path.as_ref().map(|_| {
            emit_action(ChatViewEvent::OpenArtifact {
                chat_id: self.chat_id.clone(),
                title: artifact.title.clone(),
                path: artifact.path.clone(),
            })
        });

        PlanArtifactCard::new(artifact.key.clone(), data)
            .variant(ArtifactCardVariant::Card)
            .on_proceed(on_proceed)
            .on_open(on_open)
            .into_any_element()
    }

    fn wrap_row_with_frame_probe(
        &self,
        index: usize,
        row: &PreparedRow,
        column_el: AnyElement,
    ) -> AnyElement {
        let mut wrapper = div().w_full().px(px(24.0)).child(column_el);
        let record_plan_card = matches!(row, PreparedRow::PlanCard(_));

        let record_active_subagent = !self.compact_subagent_mode
            && matches!(
                row,
                PreparedRow::SubagentGroup(group)
                    if group.entries.iter().any(|e| e.summary.status.is_active())
            );

        let record_minimap_row = self.viewport.minimap_turns.len() >= MINIMAP_MIN_TURNS;

        if record_plan_card || record_active_subagent || record_minimap_row {
            let probe = Rc::clone(&self.viewport.frame_probe);

            wrapper = wrapper.relative().child(
                canvas(
                    move |bounds, _window, _cx| {
                        let mut probe = probe.borrow_mut();

                        if record_plan_card {
                            probe.plan_card_bounds = Some(bounds);
                        }
                        if record_active_subagent {
                            probe.active_subagent_bounds.push(bounds);
                        }

                        if record_minimap_row {
                            probe.row_bounds.push((
                                index,
                                f32::from(bounds.top()),
                                f32::from(bounds.bottom()),
                            ));
                        }
                    },
                    |_bounds, _state, _window, _cx| {},
                )
                .absolute()
                .inset_0(),
            );
        }

        wrapper.into_any_element()
    }
}

fn wrap_selectable_plain(
    text: &str,
    selection: Option<&SelectionRenderContext<'_>>,
    key: FindSegmentKey,
) -> AnyElement {
    if let Some(sel_ctx) = selection {
        sel_ctx
            .wrap_plain_text(
                SharedString::from(text.to_owned()),
                Some(FindSegmentLookup::Full(key)),
            )
            .into_any_element()
    } else {
        text.to_owned().into_any_element()
    }
}

fn render_pending_status_row(status: &PendingStatusRow, frame_now_ms: u64, cx: &App) -> AnyElement {
    if status.waiting_approval {
        let theme = cx.theme();

        let (icon, label, color) = if status.waiting_input {
            (IconName::Info, tr!(cx, "chat.waiting_input"), theme.accent)
        } else {
            (
                IconName::Shield,
                tr!(cx, "chat.phase_waiting_approval"),
                theme.warn,
            )
        };

        h_stack(5.0)
            .min_h(px(24.0))
            .my(px(6.0))
            .text_size(px(13.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(color)
            .child(Icon::new(icon).size(px(13.0)).color(color))
            .child(label)
            .into_any_element()
    } else {
        let label = if status.stopping {
            tr!(cx, "chat.stopping")
        } else if let Some(custom) = &status.label {
            custom.clone()
        } else if let Some(started_at) = status.started_at_ms {
            let duration = format_elapsed_duration(frame_now_ms.saturating_sub(started_at));
            tr!(cx, "chat.working_for", duration = duration)
        } else {
            tr!(cx, "chat.working")
        };

        h_flex()
            .min_w_0()
            .max_w_full()
            .min_h(px(24.0))
            .my(px(6.0))
            .child(
                ShimmerText::new(status.key.clone(), label)
                    .active(true)
                    .truncate()
                    .font_size(px(13.0)),
            )
            .into_any_element()
    }
}

fn render_notice_row(
    notice: &NoticeRow,
    selection: Option<&SelectionRenderContext<'_>>,
    cx: &App,
) -> AnyElement {
    if notice.notice_type == NoticeType::ContextCompacted {
        return render_transcript_divider(
            format!("context-compacted:{}", notice.key),
            tr!(cx, "chat.context_compacted"),
        );
    }

    let theme = cx.theme();

    let (icon, fg, bg) = match notice.level {
        NoticeLevel::Info => (IconName::Info, theme.fg_secondary, theme.bg_control),
        NoticeLevel::Warning => (IconName::TriangleAlert, theme.warn, theme.warn_soft),
        NoticeLevel::Error => (IconName::CircleAlert, theme.danger, theme.danger_soft),
    };

    let msg_el = if notice.message.is_empty() {
        notice.message.clone().into_any_element()
    } else {
        wrap_selectable_plain(&notice.message, selection, FindSegmentKey::notice_message())
    };

    div()
        .flex()
        .items_start()
        .gap(px(8.0))
        .w_full()
        .my(px(6.0))
        .pad_xy(12.0, 8.0)
        .rounded(px(10.0))
        .bg(bg)
        .text_size(px(12.5))
        .line_height(px(18.0))
        .text_color(fg)
        .child(
            div()
                .pt(px(2.0))
                .child(Icon::new(icon).size(px(14.0)).color(fg)),
        )
        .child(div().flex_min_w_0().child(msg_el))
        .into_any_element()
}

fn render_question_answer_row(
    qa: &QuestionAnswerRow,
    selection: Option<&SelectionRenderContext<'_>>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let chat_size = theme.typography.body_font_size;
    let chat_line_height = px(chat_size * theme.typography.body_line_height);
    let has_entries = !qa.entries.is_empty();

    let header_title: SharedString = if has_entries {
        questions_count_label(qa.entries.len(), cx)
    } else {
        qa.title
            .clone()
            .unwrap_or_else(|| tr!(cx, "prompt.question_title"))
    };

    let outcome_label = match qa.outcome {
        QuestionAnswerOutcome::Answered => tr!(cx, "prompt.outcome_answered"),
        QuestionAnswerOutcome::Accepted => tr!(cx, "prompt.outcome_accepted"),
        QuestionAnswerOutcome::Declined => tr!(cx, "prompt.outcome_declined"),
        QuestionAnswerOutcome::Cancelled => tr!(cx, "prompt.outcome_cancelled"),
    };

    let qa_sel = |kind: &'static str, idx: Option<usize>| {
        let key = qa.key.clone();
        move || match idx {
            Some(i) => format!("question-answer-{kind}:{key}:{i}"),
            None => format!("question-answer-{kind}:{key}"),
        }
    };

    let mut header = h_between()
        .debug_selector(qa_sel("header", None))
        .gap(px(8.0))
        .w_full()
        .min_w_0()
        .pad_xy(8.0, 6.0)
        .text_size(px(12.0))
        .line_height(px(16.0))
        .text_color(theme.fg_secondary)
        .child(
            h_stack(6.0)
                .flex_min_w_0()
                .child(
                    Icon::new(IconName::LiveHelp)
                        .size(px(14.0))
                        .color(theme.fg_secondary.opacity(0.70)),
                )
                .child(div().flex_min_w_0().child(header_title)),
        );

    if !has_entries || qa.outcome != QuestionAnswerOutcome::Answered {
        header = header.child(
            div()
                .flex_shrink_0()
                .text_color(theme.fg_muted)
                .child(outcome_label),
        );
    }

    if has_entries {
        header = header.border_b_1().border_color(theme.border_subtle);
    }

    let mut card = v_flex()
        .debug_selector(qa_sel("card", None))
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .mt(px(2.0))
        .mb(px(6.0))
        .surface(12.0, theme.border_subtle, theme.bg_panel)
        .child(header);

    if has_entries {
        let mut list = v_flex().w_full().min_w_0();

        for (idx, entry) in qa.entries.iter().enumerate() {
            let mut row = v_stack(2.0)
                .debug_selector(qa_sel("entry", Some(idx)))
                .w_full()
                .min_w_0()
                .p(px(8.0));

            if idx > 0 {
                row = row.border_t_1().border_color(theme.border_subtle);
            }

            if !entry.question.is_empty() {
                row = row.child(
                    text_el(
                        chat_size,
                        theme.fg_primary,
                        wrap_selectable_plain(
                            &entry.question,
                            selection,
                            FindSegmentKey::qa_question(idx),
                        ),
                    )
                    .debug_selector(qa_sel("q", Some(idx)))
                    .w_full()
                    .min_w_0()
                    .line_height(chat_line_height)
                    .font_weight(FontWeight::MEDIUM),
                );
            }

            let (answer_fg, answer_el) = if !entry.answer.is_empty() {
                (
                    theme.fg_secondary,
                    wrap_selectable_plain(&entry.answer, selection, FindSegmentKey::qa_answer(idx)),
                )
            } else if entry.skipped == Some(true) {
                (
                    theme.fg_muted,
                    tr!(cx, "prompt.answer_skipped").into_any_element(),
                )
            } else {
                (
                    theme.fg_muted,
                    tr!(cx, "prompt.no_answer_provided").into_any_element(),
                )
            };

            row = row.child(
                text_el(chat_size, answer_fg, answer_el)
                    .debug_selector(qa_sel("a", Some(idx)))
                    .w_full()
                    .min_w_0()
                    .line_height(chat_line_height),
            );

            list = list.child(row);
        }

        card = card.child(list);
    }

    card.into_any_element()
}

pub(super) fn render_fork_banner(
    info: &ForkBannerInfo,
    entity: Entity<ChatView>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let parent_label = if info.parent_available {
        info.parent_title
            .as_ref()
            .filter(|title| !title.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| tr!(cx, "chat.default_title"))
    } else {
        tr!(cx, "chat.branched_from_deleted_parent")
    };

    let mut summary_text = h_flex()
        .flex_min_w_0()
        .text_size(px(12.0))
        .line_height(px(18.0))
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.fg_muted)
                .child(tr!(cx, "chat.branched_from_prefix")),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if info.parent_available {
                    theme.fg_primary
                } else {
                    theme.fg_muted
                })
                .child(parent_label),
        );

    if let Some(turn) = info.forked_from_turn {
        summary_text =
            summary_text.child(div().flex_shrink_0().text_color(theme.fg_muted).child(tr!(
                cx,
                "chat.branched_from_turn",
                turn = turn
            )));
    }

    let mut banner = h_between()
        .debug_selector(|| "fork-context-banner".to_owned())
        .gap(px(12.0))
        .w_full()
        .mb(px(10.0))
        .pad_xy(12.0, 7.0)
        .surface(10.0, theme.border_subtle, theme.bg_control.opacity(0.65))
        .child(
            h_stack(6.0)
                .flex_min_w_0()
                .child(
                    Icon::new(IconName::GitFork)
                        .size(px(13.5))
                        .color(theme.accent),
                )
                .child(summary_text),
        );

    if info.parent_available {
        let parent_id = info.parent_chat_id.clone();

        banner = banner.child(
            h_stack(4.0)
                .id("fork-open-parent-btn")
                .debug_selector(|| "fork-open-parent-btn".to_owned())
                .flex_shrink_0()
                .pad_xy(8.0, 3.0)
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.accent)
                .hover(|style| style.bg(theme.accent_soft))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_event, _window, cx| {
                    cx.stop_propagation();
                    let target = parent_id.clone();
                    entity.update(cx, |_this, cx| {
                        cx.emit(ChatViewEvent::OpenParentChat(target));
                    });
                })
                .child(
                    Icon::new(IconName::ArrowLeft)
                        .size(px(12.0))
                        .color(theme.accent),
                )
                .child(tr!(cx, "chat.open_parent")),
        );
    }

    banner.into_any_element()
}

fn render_fork_boundary(cx: &App) -> AnyElement {
    div()
        .debug_selector(|| "fork-boundary-divider".to_owned())
        .w_full()
        .child(
            Divider::horizontal()
                .pill_with_accent_icon(IconName::GitFork, tr!(cx, "chat.branched_here"))
                .margin_y(px(12.0)),
        )
        .into_any_element()
}

fn questions_count_label(count: usize, cx: &App) -> SharedString {
    if count == 1 {
        tr!(cx, "prompt.questions_count_one")
    } else {
        tr!(cx, "prompt.questions_count", count = count)
    }
}

fn render_transcript_divider(debug_selector: String, label: impl Into<SharedString>) -> AnyElement {
    div()
        .debug_selector(move || debug_selector.clone())
        .w_full()
        .child(Divider::horizontal().label(label).margin_y(px(10.0)))
        .into_any_element()
}
