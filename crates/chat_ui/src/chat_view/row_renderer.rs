//! Per-row transcript dispatch and lightweight inline row renderers (notices, Q&A, fork banners).

use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledText, Window, canvas,
    div, px,
};
use nmd_chat_core::format_assistant_reply_preview;
use nmd_i18n::tr;
use nmd_protocol::chat::{NoticeLevel, NoticeType, QuestionAnswerOutcome};
use nmd_protocol::state::FrameRateLimit;
use nmd_ui::{ActiveTheme, Badge, Button, Divider, Icon, IconName, ShimmerText, UiSize, UiTone};

use super::{ChatView, ChatViewEvent, MessageActionTarget, chat_max_width_px};
use crate::artifact_card::{
    ArtifactActionHandler, ArtifactCardVariant, PlanArtifactCard, PlanArtifactCardData,
};
use crate::background_task_card::{
    BackgroundTaskCardRenderContext, render_background_task_group_row,
};
use crate::chat_find::FindSegmentKey;
use crate::diff_summary::{TurnFooterRenderContext, render_turn_footer};
use crate::grouper::{
    ForkBannerInfo, NoticeRow, PreparedRow, QuestionAnswerRow, format_elapsed_duration,
};
use crate::highlight::HighlightRequest;
use crate::image_cache::{
    ImageDecodeRequest, ImageGalleryItem, InlineImageRenderOpts, render_inline_image_gallery,
};
use crate::markdown::{
    MarkdownPendingRequests, MarkdownRenderContext, collect_message_image_gallery,
    render_markdown_block_iter,
};
use crate::math::MathRenderRequest;
use crate::mermaid::MermaidRenderRequest;
use crate::minimap::MINIMAP_MIN_TURNS;
use crate::plan_card::{render_plan_card, render_standalone_plan_chip};
use crate::selection::{FindSegmentLookup, SelectionRenderContext};
use crate::stream_fade::StreamFadeLookup;
use crate::subagent_card::{SubagentCardRenderContext, render_subagent_group_row};
use crate::user_bubble::{UserBubbleRenderContext, render_user_bubble, user_bubble_expand_key};
use crate::work_group::{WorkGroupRenderContext, render_work_group};

impl ChatView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_row(
        &self,
        index: usize,
        frame_now_ms: u64,
        entity: Entity<Self>,
        pending_highlights: &mut Vec<HighlightRequest>,
        pending_images: &mut Vec<ImageDecodeRequest>,
        pending_mermaid: &mut Vec<MermaidRenderRequest>,
        pending_math: &mut Vec<MathRenderRequest>,
        cx: &App,
    ) -> AnyElement {
        let Some(row) = self.grouper.get(index).cloned() else {
            return div().into_any_element();
        };

        let active_target = self.active_action_target();
        let selection_bg = cx.theme().accent.opacity(0.24);
        let cbs = &self.row_callbacks;

        let fade_duration_ms = if !self.window_visible || cx.reduce_motion() {
            0
        } else {
            cx.theme().motion.stream_fade_ms
        };

        let fade_frame_interval = match self.frame_rate_limit {
            FrameRateLimit::Vsync => None,
            limit => Some(limit.frame_interval(self.display_refresh_interval)),
        };

        let fade_lookup = (!self.stream_fade_items.is_empty() && fade_duration_ms > 0).then(|| {
            StreamFadeLookup {
                items: &self.stream_fade_items,
                states: &self.stream_fade_states,
                now: cx.background_executor().now(),
                duration_ms: fade_duration_ms,
                frame_interval: fade_frame_interval,
            }
        });

        let sel_ctx = SelectionRenderContext::new(
            row.key().clone(),
            index,
            self.selection.as_ref(),
            selection_bg,
            Rc::clone(&self.selection_registry),
        )
        .with_find(self.find_highlight_for_row(index, row.key(), cx));

        let agent_hover_target = match row.as_ref() {
            PreparedRow::AssistantMarkdown(assistant) => {
                Some((assistant.key.clone(), assistant.turn))
            }
            PreparedRow::WorkGroup(work) => Some((work.key.clone(), work.turn)),
            PreparedRow::TurnFooter(footer) => Some((footer.key.clone(), footer.turn)),
            _ => None,
        };

        let content = match row.as_ref() {
            PreparedRow::ForkBanner(banner) => render_fork_banner(&banner.info, entity.clone(), cx),
            PreparedRow::ForkBoundary(_) => render_fork_boundary(cx),
            PreparedRow::UserMessage(user) => {
                let entity_hover = entity.clone();
                let hover_key = user.key.clone();

                let show_actions =
                    active_target.as_ref() == Some(&MessageActionTarget::User(user.key.clone()));

                let rewind_caps = self.slots.rewind_capabilities.unwrap_or_default();

                let on_rewind = (!self.compact_subagent_mode
                    && !self.is_turn_active()
                    && rewind_caps.any())
                .then(|| {
                    let entity_rewind = entity.clone();
                    let chat_id = self.chat_id.clone();
                    let user_text = user.text.clone();

                    Rc::new(move |turn, _window: &mut Window, cx: &mut App| {
                        let chat_id = chat_id.clone();

                        let preview = format_assistant_reply_preview(user_text.as_ref(), 160)
                            .map(SharedString::from);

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

                let has_actions =
                    !user.text.is_empty() || user.created_at_ms > 0 || on_rewind.is_some();

                let on_hover = has_actions.then(|| {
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
                    is_expanded: self.expanded_code_blocks.contains(&user_expand_key),
                    animate_transitions: self.window_visible && !cx.reduce_motion(),
                    frame_interval: fade_frame_interval,
                    selection: Some(&sel_ctx),
                    on_hover,
                    on_copy: Some(Rc::clone(&cbs.on_copy_text)),
                    on_rewind,
                    on_toggle_expand: Some(Rc::clone(&cbs.on_toggle_code_expand)),
                    on_open_image: Some(Rc::clone(&cbs.on_open_image)),
                    on_image_context_menu: Some(Rc::clone(&cbs.on_image_context_menu)),
                };

                render_user_bubble(user, &user_ctx, pending_images, cx)
            }
            PreparedRow::PlanCard(plan_card) => render_plan_card(plan_card, cx),
            PreparedRow::PlanChip(plan_chip) => render_standalone_plan_chip(
                plan_chip,
                self.expanded_plan_chips.is_open(&plan_chip.key),
                self.expanded_plan_chips.is_mounted(&plan_chip.key),
                self.expanded_plan_chips.initial_open(&plan_chip.key),
                Some(Rc::clone(&cbs.on_toggle_plan_chip)),
                cx,
            ),
            PreparedRow::AssistantMarkdown(assistant) => {
                let image_bundle = collect_message_image_gallery(
                    assistant.key.as_ref(),
                    assistant.blocks.iter().map(Arc::as_ref),
                    &assistant.images,
                    self.workspace_root.as_deref(),
                    cx.theme().is_dark(),
                    self.auto_load_external_images,
                    Some(&self.markdown_view_toggles),
                );

                let message_gallery = image_bundle
                    .as_ref()
                    .and_then(|bundle| bundle.gallery.clone());

                let resolved_markdown_images =
                    image_bundle.as_ref().map(|bundle| &bundle.resolved_blocks);

                let md_ctx = MarkdownRenderContext {
                    row_key: assistant.key.as_ref(),
                    workspace_root: self.workspace_root.as_deref(),
                    local_media_epoch: self.local_media_epoch,
                    allow_local_file_images: true,
                    auto_load_external_images: self.auto_load_external_images,
                    message_image_gallery: message_gallery.clone(),
                    resolved_markdown_images,
                    expanded_code_blocks: &self.expanded_code_blocks,
                    markdown_view_toggles: Some(&self.markdown_view_toggles),
                    table_col_widths: (!self.table_col_widths.is_empty())
                        .then_some(&self.table_col_widths),
                    selection: Some(&sel_ctx),
                    stream_fade: fade_lookup
                        .and_then(|lookup| lookup.binding_for(&assistant.item_id)),
                    stable_block_count: assistant.stable_block_count,
                    on_copy_code: Some(Rc::clone(&cbs.on_copy_text)),
                    on_toggle_code_expand: Some(Rc::clone(&cbs.on_toggle_code_expand)),
                    on_toggle_markdown_view: Some(Rc::clone(&cbs.on_toggle_markdown_view)),
                    on_resize_table_columns: Some(Rc::clone(&cbs.on_resize_table_columns)),
                    on_open_image: Some(Rc::clone(&cbs.on_open_image)),
                    on_image_context_menu: Some(Rc::clone(&cbs.on_image_context_menu)),
                    on_open_mermaid: Some(Rc::clone(&cbs.on_open_mermaid)),
                    on_open_url: Some(Rc::clone(&cbs.on_open_url)),
                    on_open_file: Some(Rc::clone(&cbs.on_open_file)),
                    html_preview_owner: Some(entity.entity_id()),
                    on_html_preview_action: Some(Rc::clone(&cbs.on_html_preview_action)),
                };

                let mut body = div().flex().flex_col().gap(px(8.0)).w_full().py(px(4.0));

                if !assistant.blocks.is_empty() {
                    let mut pending_md = MarkdownPendingRequests {
                        highlights: pending_highlights,
                        images: pending_images,
                        mermaid: pending_mermaid,
                        math: pending_math,
                    };

                    body = body.child(render_markdown_block_iter(
                        assistant.blocks.iter().map(Arc::as_ref),
                        &md_ctx,
                        &mut pending_md,
                        cx,
                    ));
                }

                if !assistant.images.is_empty() {
                    let mut gallery_items: Vec<ImageGalleryItem> =
                        Vec::with_capacity(assistant.images.len());

                    for blob in &assistant.images {
                        let candidate = ImageGalleryItem::from_blob_ref(blob);

                        if !gallery_items
                            .iter()
                            .any(|existing| existing.source == candidate.source)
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
                        pending_images,
                        Some(&cbs.on_open_image),
                        cx,
                    ));
                }

                if let Some(async_q) = &assistant.async_questions {
                    let theme = cx.theme();

                    let count_label = if async_q.question_count == 1 {
                        tr!(cx, "prompt.questions_count_one")
                    } else {
                        tr!(cx, "prompt.questions_count", count = async_q.question_count)
                    };

                    let queued = self.slots.queued_prompts.as_deref().is_some_and(|items| {
                        items.iter().any(|item| {
                            item.async_question_message_id.as_deref()
                                == Some(async_q.message_id.as_ref())
                        })
                    });

                    let status_badge = if async_q.answered {
                        Badge::new(tr!(cx, "prompt.outcome_answered")).tone(UiTone::Neutral)
                    } else if queued {
                        Badge::new(tr!(cx, "prompt.queued_badge")).tone(UiTone::Neutral)
                    } else {
                        Badge::new(tr!(cx, "prompt.unanswered_badge")).tone(UiTone::Accent)
                    };

                    let mut bar = div()
                        .debug_selector({
                            let msg_id = async_q.message_id.clone();

                            move || format!("assistant-async-questions-bar:{msg_id}")
                        })
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .w_full()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_control.opacity(0.45))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .min_w_0()
                                .child(
                                    Icon::new(IconName::LiveHelp)
                                        .size(px(13.5))
                                        .color(theme.accent),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_primary)
                                        .child(count_label),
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
                                        SharedString::from(format!(
                                            "reopen-async-q-{}",
                                            async_q.message_id
                                        )),
                                        tr!(cx, "prompt.open_questions"),
                                    )
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .on_click(
                                        move |_event, _window, cx| {
                                            let chat_id = chat_id.clone();
                                            let message_id = message_id.clone();

                                            entity_reopen.update(cx, |_this, cx| {
                                                cx.emit(ChatViewEvent::ReopenAsyncQuestion {
                                                    chat_id,
                                                    message_id,
                                                });
                                            });
                                        },
                                    ),
                                ),
                        );
                    }

                    body = body.child(bar);
                }

                body.into_any_element()
            }
            PreparedRow::WorkGroup(work) => {
                let wg_ctx = WorkGroupRenderContext {
                    now_ms: frame_now_ms,
                    owner_id: Some(entity.entity_id()),
                    workspace_root: self.workspace_root.as_deref(),
                    local_media_epoch: self.local_media_epoch,
                    expanded_groups: &self.expanded_work_groups,
                    expanded_plan_chips: &self.expanded_plan_chips,
                    semantic_groups: &self.semantic_groups,
                    expanded_steps: &self.expanded_tool_steps,
                    markdown_view_toggles: Some(&self.markdown_view_toggles),
                    selection: Some(&sel_ctx),
                    stream_fade: fade_lookup,
                    on_toggle_group: Some(Rc::clone(&cbs.on_toggle_work_group)),
                    on_toggle_plan_chip: Some(Rc::clone(&cbs.on_toggle_plan_chip)),
                    on_toggle_semantic_group: Some(Rc::clone(&cbs.on_toggle_semantic_group)),
                    on_toggle_step: Some(Rc::clone(&cbs.on_toggle_tool_step)),
                    on_toggle_markdown_view: Some(Rc::clone(&cbs.on_toggle_markdown_view)),
                    on_copy_output: Some(Rc::clone(&cbs.on_copy_text)),
                    on_open_file: Some(Rc::clone(&cbs.on_open_file)),
                    on_reveal_file: Some(Rc::clone(&cbs.on_reveal_file)),
                    on_open_image: Some(Rc::clone(&cbs.on_open_image)),
                    on_image_context_menu: Some(Rc::clone(&cbs.on_image_context_menu)),
                    on_html_preview_action: Some(Rc::clone(&cbs.on_html_preview_action)),
                };

                render_work_group(work, &wg_ctx, pending_highlights, pending_images, cx)
            }
            PreparedRow::TurnFooter(footer) => {
                let show_actions =
                    active_target.as_ref() == Some(&MessageActionTarget::AgentTurn(footer.turn));

                let footer_ctx = TurnFooterRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    show_actions,
                    expanded_diff_footers: &self.expanded_diff_footers,
                    expanded_diff_file_lists: &self.expanded_diff_file_lists,
                    expanded_diff_files: &self.expanded_diff_files,
                    markdown_view_toggles: Some(&self.markdown_view_toggles),
                    on_toggle_footer: Some(Rc::clone(&cbs.on_toggle_diff_footer)),
                    on_review_footer: Some(Rc::clone(&cbs.on_review_diff_footer)),
                    on_show_all_files: Some(Rc::clone(&cbs.on_show_all_diff_files)),
                    on_toggle_file: Some(Rc::clone(&cbs.on_toggle_diff_file)),
                    on_toggle_markdown_view: Some(Rc::clone(&cbs.on_toggle_markdown_view)),
                    on_copy: Some(Rc::clone(&cbs.on_copy_text)),
                    on_copy_turn: Some(Rc::clone(&cbs.on_copy_turn)),
                    on_open_file: Some(Rc::clone(&cbs.on_open_file)),
                    on_reveal_file: Some(Rc::clone(&cbs.on_reveal_file)),
                    on_fork: (!self.compact_subagent_mode).then(|| Rc::clone(&cbs.on_fork_turn)),
                };

                render_turn_footer(footer, &footer_ctx, pending_highlights, cx)
            }
            PreparedRow::TurnInterrupted(interrupted) => render_transcript_divider(
                format!("turn-interrupted:{}", interrupted.key),
                tr!(cx, "chat.interrupted"),
                cx,
            ),
            PreparedRow::Notice(notice) => render_notice_row(notice, Some(&sel_ctx), cx),
            PreparedRow::QuestionAnswer(qa) => render_question_answer_row(qa, Some(&sel_ctx), cx),
            PreparedRow::SubagentGroup(group) => {
                let sub_ctx = SubagentCardRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    attention_subagents: &self.attention_subagents,
                    expanded_groups: &self.expanded_subagent_groups,
                    expanded_cards: &self.expanded_subagent_cards,
                    expanded_code_blocks: &self.expanded_code_blocks,
                    markdown_view_toggles: Some(&self.markdown_view_toggles),
                    table_col_widths: (!self.table_col_widths.is_empty())
                        .then_some(&self.table_col_widths),
                    on_toggle_group: Some(Rc::clone(&cbs.on_toggle_subagent_group)),
                    on_toggle_card: Some(Rc::clone(&cbs.on_toggle_subagent_card)),
                    on_open_subagent: Some(Rc::clone(&cbs.on_open_subagent)),
                    on_stop_subagent: Some(Rc::clone(&cbs.on_stop_subagent)),
                    on_copy_code: Some(Rc::clone(&cbs.on_copy_text)),
                    on_toggle_code_expand: Some(Rc::clone(&cbs.on_toggle_code_expand)),
                    on_toggle_markdown_view: Some(Rc::clone(&cbs.on_toggle_markdown_view)),
                    on_resize_table_columns: Some(Rc::clone(&cbs.on_resize_table_columns)),
                    on_open_url: Some(Rc::clone(&cbs.on_open_url)),
                };

                let mut pending_md = MarkdownPendingRequests {
                    highlights: pending_highlights,
                    images: pending_images,
                    mermaid: pending_mermaid,
                    math: pending_math,
                };

                render_subagent_group_row(group, &sub_ctx, &mut pending_md, cx)
            }
            PreparedRow::BackgroundTaskGroup(group) => {
                let bg_ctx = BackgroundTaskCardRenderContext {
                    now_ms: frame_now_ms,
                    workspace_root: self.workspace_root.as_deref(),
                    expanded_entries: &self.expanded_background_tasks,
                    output_states: &self.bg_task_outputs,
                    on_toggle_entry: Some(Rc::clone(&cbs.on_toggle_background_task_entry)),
                    on_open_task: Some(Rc::clone(&cbs.on_open_background_task)),
                    on_stop_task: Some(Rc::clone(&cbs.on_stop_background_task)),
                    on_copy_text: Some(Rc::clone(&cbs.on_copy_text)),
                };

                render_background_task_group_row(group, &bg_ctx, cx)
            }
            PreparedRow::Artifact(artifact) => {
                let data = PlanArtifactCardData {
                    artifact_id: artifact.artifact_id.clone(),
                    artifact_type: artifact.artifact_type,
                    title: artifact.title.clone(),
                    summary: artifact.summary.clone(),
                    path: artifact.path.clone(),
                    request_feedback: artifact.request_feedback,
                    status: artifact.status,
                };

                let chat_id_proceed = self.chat_id.clone();
                let artifact_id_proceed = artifact.artifact_id.clone();
                let title_proceed = artifact.title.clone();
                let path_proceed = artifact.path.clone();
                let entity_proceed = entity.clone();

                let on_proceed: Option<ArtifactActionHandler> =
                    Some(Rc::new(move |_window: &mut Window, cx: &mut App| {
                        let chat_id = chat_id_proceed.clone();
                        let artifact_id = artifact_id_proceed.clone();
                        let title = title_proceed.clone();
                        let path = path_proceed.clone();

                        entity_proceed.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::ProceedArtifact {
                                chat_id,
                                artifact_id,
                                title,
                                path,
                            });
                        });
                    }));

                let chat_id_open = self.chat_id.clone();
                let title_open = artifact.title.clone();
                let path_open = artifact.path.clone();
                let entity_open = entity.clone();

                let on_open: Option<ArtifactActionHandler> = artifact.path.as_ref().map(|_| {
                    Rc::new(move |_window: &mut Window, cx: &mut App| {
                        let chat_id = chat_id_open.clone();
                        let title = title_open.clone();
                        let path = path_open.clone();

                        entity_open.update(cx, |_this, cx| {
                            cx.emit(ChatViewEvent::OpenArtifact {
                                chat_id,
                                title,
                                path,
                            });
                        });
                    }) as ArtifactActionHandler
                });

                PlanArtifactCard::new(artifact.key.clone(), data)
                    .variant(ArtifactCardVariant::Card)
                    .on_proceed(on_proceed)
                    .on_open(on_open)
                    .into_any_element()
            }
            PreparedRow::PendingStatus(status) => {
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

                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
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
                        let duration =
                            format_elapsed_duration(frame_now_ms.saturating_sub(started_at));

                        tr!(cx, "chat.working_for", duration = duration)
                    } else {
                        tr!(cx, "chat.working")
                    };

                    div()
                        .flex()
                        .items_center()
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

        let mut wrapper = div().w_full().px(px(24.0)).child(column_el);

        let record_plan_card = matches!(row.as_ref(), PreparedRow::PlanCard(_));

        let record_active_subagent = !self.compact_subagent_mode
            && matches!(
                row.as_ref(),
                PreparedRow::SubagentGroup(group)
                    if group
                        .entries
                        .iter()
                        .any(|entry| entry.summary.status.is_active())
            );

        let record_minimap_row = self.minimap_turns.len() >= MINIMAP_MIN_TURNS;

        if record_plan_card || record_active_subagent || record_minimap_row {
            let probe = Rc::clone(&self.frame_probe);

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

fn render_notice_row(
    notice: &NoticeRow,
    selection: Option<&SelectionRenderContext<'_>>,
    cx: &App,
) -> AnyElement {
    if notice.notice_type == NoticeType::ContextCompacted {
        return render_transcript_divider(
            format!("context-compacted:{}", notice.key),
            tr!(cx, "chat.context_compacted"),
            cx,
        );
    }

    let theme = cx.theme();

    let (icon, fg, bg) = match notice.level {
        NoticeLevel::Info => (IconName::Info, theme.fg_secondary, theme.bg_control),
        NoticeLevel::Warning => (IconName::TriangleAlert, theme.warn, theme.warn_soft),
        NoticeLevel::Error => (IconName::CircleAlert, theme.danger, theme.danger_soft),
    };

    let msg_el: AnyElement = if !notice.message.is_empty()
        && let Some(sel_ctx) = selection
    {
        sel_ctx
            .wrap_text(
                StyledText::new(notice.message.clone()),
                notice.message.clone(),
                Vec::new(),
                None,
                Some(FindSegmentLookup::Full(FindSegmentKey::notice_message())),
            )
            .into_any_element()
    } else {
        notice.message.clone().into_any_element()
    };

    div()
        .flex()
        .items_start()
        .gap(px(8.0))
        .w_full()
        .my(px(6.0))
        .px(px(12.0))
        .py(px(8.0))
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
        .child(div().flex_1().min_w_0().child(msg_el))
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
        if qa.entries.len() == 1 {
            tr!(cx, "prompt.questions_count_one")
        } else {
            tr!(cx, "prompt.questions_count", count = qa.entries.len())
        }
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

    let show_outcome = !has_entries || qa.outcome != QuestionAnswerOutcome::Answered;

    let mut header = div()
        .debug_selector({
            let key = qa.key.clone();

            move || format!("question-answer-header:{key}")
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .w_full()
        .min_w_0()
        .px(px(8.0))
        .py(px(6.0))
        .text_size(px(12.0))
        .line_height(px(16.0))
        .text_color(theme.fg_secondary)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .flex_1()
                .child(
                    Icon::new(IconName::LiveHelp)
                        .size(px(14.0))
                        .color(theme.fg_secondary.opacity(0.70)),
                )
                .child(div().min_w_0().flex_1().child(header_title)),
        );

    if show_outcome {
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

    let mut card = div()
        .debug_selector({
            let key = qa.key.clone();

            move || format!("question-answer-card:{key}")
        })
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .mt(px(2.0))
        .mb(px(6.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .child(header);

    if has_entries {
        let mut list = div().flex().flex_col().w_full().min_w_0();

        for (idx, entry) in qa.entries.iter().enumerate() {
            let mut row = div()
                .debug_selector({
                    let key = qa.key.clone();

                    move || format!("question-answer-entry:{key}:{idx}")
                })
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap(px(2.0))
                .p(px(8.0));

            if idx > 0 {
                row = row.border_t_1().border_color(theme.border_subtle);
            }

            if !entry.question.is_empty() {
                let q_el: AnyElement = if let Some(sel_ctx) = selection {
                    sel_ctx
                        .wrap_plain_text(
                            SharedString::from(entry.question.clone()),
                            Some(FindSegmentLookup::Full(FindSegmentKey::qa_question(idx))),
                        )
                        .into_any_element()
                } else {
                    entry.question.clone().into_any_element()
                };

                row = row.child(
                    div()
                        .debug_selector({
                            let key = qa.key.clone();

                            move || format!("question-answer-q:{key}:{idx}")
                        })
                        .w_full()
                        .min_w_0()
                        .text_size(px(chat_size))
                        .line_height(chat_line_height)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(q_el),
                );
            }

            let (answer_fg, answer_el): (_, AnyElement) = if !entry.answer.is_empty() {
                let a_el: AnyElement = if let Some(sel_ctx) = selection {
                    sel_ctx
                        .wrap_plain_text(
                            SharedString::from(entry.answer.clone()),
                            Some(FindSegmentLookup::Full(FindSegmentKey::qa_answer(idx))),
                        )
                        .into_any_element()
                } else {
                    entry.answer.clone().into_any_element()
                };

                (theme.fg_secondary, a_el)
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
                div()
                    .debug_selector({
                        let key = qa.key.clone();

                        move || format!("question-answer-a:{key}:{idx}")
                    })
                    .w_full()
                    .min_w_0()
                    .text_size(px(chat_size))
                    .line_height(chat_line_height)
                    .text_color(answer_fg)
                    .child(answer_el),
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

    let mut summary_text = div()
        .flex()
        .items_center()
        .min_w_0()
        .flex_1()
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
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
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

    let summary = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .flex_1()
        .child(
            Icon::new(IconName::GitFork)
                .size(px(13.5))
                .color(theme.accent),
        )
        .child(summary_text);

    let mut banner = div()
        .debug_selector(|| "fork-context-banner".to_owned())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .w_full()
        .mb(px(10.0))
        .px(px(12.0))
        .py(px(7.0))
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control.opacity(0.65))
        .child(summary);

    if info.parent_available {
        let parent_id = info.parent_chat_id.clone();

        banner = banner.child(
            div()
                .id("fork-open-parent-btn")
                .debug_selector(|| "fork-open-parent-btn".to_owned())
                .flex()
                .items_center()
                .gap(px(4.0))
                .flex_shrink_0()
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.accent)
                .hover(|style| style.bg(theme.accent_soft))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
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

fn render_transcript_divider(
    debug_selector: String,
    label: impl Into<SharedString>,
    _cx: &App,
) -> AnyElement {
    div()
        .debug_selector(move || debug_selector.clone())
        .w_full()
        .child(Divider::horizontal().label(label).margin_y(px(10.0)))
        .into_any_element()
}
