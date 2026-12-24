//! Pure row builders for user messages, notices, fork markers, subagents, tasks, and artifacts.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use gpui::SharedString;
use nmd_base::format::format_elapsed_duration_ms;
use nmd_base::id::TranscriptItemId;
use nmd_chat_core::{
    AsyncQuestionReplyEntry, async_question_replies_to_receipt_entries,
    normalize_question_receipt_entries,
};
use nmd_protocol::chat::{
    ArtifactItem, BackgroundTaskItem, NoticeItem, QuestionAnswerItem, QuestionAnswerOutcome,
    SubagentItem, TranscriptItem, UserMessageItem,
};

use super::rows::{
    ArtifactRow, BackgroundTaskEntry, BackgroundTaskGroupRow, ForkBannerInfo, ForkBannerRow,
    ForkBoundaryRow, NoticeRow, PreparedRow, QuestionAnswerRow, SubagentEntry, SubagentGroupRow,
    TurnInterruptedRow, UserRow,
};
use super::{CachedRow, PreparsedTranscriptMarkdown, PrevRowsByKey, reuse_or_build};
use crate::artifact_card::clamp_artifact_card_summary;
use crate::background_task_card::PreformattedInlineOutput;
use crate::markdown::parse_markdown_blocks;

pub(super) fn build_or_reuse_fork_banner(
    info: &ForkBannerInfo,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from("fork-context-banner");

    let mut hasher = DefaultHasher::new();

    info.parent_chat_id.hash(&mut hasher);
    info.parent_title.hash(&mut hasher);
    info.parent_available.hash(&mut hasher);
    info.forked_from_turn.hash(&mut hasher);

    reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
        PreparedRow::ForkBanner(ForkBannerRow {
            key: key.clone(),
            info: info.clone(),
        })
    })
}

pub(super) fn build_or_reuse_fork_boundary(prev_by_key: &PrevRowsByKey) -> CachedRow {
    let key = SharedString::from("fork-boundary-divider");

    reuse_or_build(key, 1u64, prev_by_key, |key| {
        PreparedRow::ForkBoundary(ForkBoundaryRow { key: key.clone() })
    })
}

pub(super) fn build_or_reuse_user_row(
    user: &UserMessageItem,
    async_replies: Option<&[AsyncQuestionReplyEntry]>,
    version: Option<u64>,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    if let Some(replies) = async_replies {
        let key = SharedString::from(format!("user-qa-{}", user.id.as_str()));

        let mut hasher = DefaultHasher::new();

        if let Some(ver) = version {
            3u8.hash(&mut hasher);
            user.id.hash(&mut hasher);
            ver.hash(&mut hasher);
        } else {
            2u8.hash(&mut hasher);
            user.id.hash(&mut hasher);
            user.text.hash(&mut hasher);
        }

        return reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
            PreparedRow::QuestionAnswer(QuestionAnswerRow {
                key: key.clone(),
                turn: user.turn,
                title: None,
                outcome: QuestionAnswerOutcome::Answered,
                entries: async_question_replies_to_receipt_entries(replies),
            })
        });
    }

    let key = SharedString::from(format!("user-{}", user.id.as_str()));

    let mut hasher = DefaultHasher::new();

    if let Some(ver) = version {
        1u8.hash(&mut hasher);
        user.id.hash(&mut hasher);
        ver.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
        user.id.hash(&mut hasher);
        user.text.hash(&mut hasher);
        user.attachments.len().hash(&mut hasher);

        user.references
            .as_ref()
            .map_or(0, Vec::len)
            .hash(&mut hasher);

        user.created_at_ms.hash(&mut hasher);
    }

    reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
        PreparedRow::UserMessage(UserRow {
            key: key.clone(),
            item_id: user.id.clone(),
            turn: user.turn,
            text: SharedString::from(user.text.clone()),
            attachments: user.attachments.clone(),
            references: user.references.clone().unwrap_or_default(),
            created_at_ms: user.created_at_ms,
        })
    })
}

pub(super) fn build_or_reuse_turn_interrupted(
    turn: u32,
    duration_ms: u64,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from(format!("turn-interrupted-{turn}"));

    let mut hasher = DefaultHasher::new();

    turn.hash(&mut hasher);
    duration_ms.hash(&mut hasher);

    reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
        PreparedRow::TurnInterrupted(TurnInterruptedRow {
            key: key.clone(),
            turn,
            duration_ms,
        })
    })
}

pub(super) fn build_or_reuse_notice(
    notice: &NoticeItem,
    version: Option<u64>,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from(format!("notice-{}", notice.id.as_str()));

    let mut hasher = DefaultHasher::new();

    if let Some(ver) = version {
        1u8.hash(&mut hasher);
        notice.id.hash(&mut hasher);
        ver.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
        notice.id.hash(&mut hasher);
        notice.turn.hash(&mut hasher);
        notice.level.hash(&mut hasher);
        notice.notice_type.hash(&mut hasher);
        notice.message.hash(&mut hasher);
    }

    reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
        PreparedRow::Notice(NoticeRow {
            key: key.clone(),
            turn: notice.turn,
            level: notice.level,
            notice_type: notice.notice_type,
            message: SharedString::from(notice.message.clone()),
        })
    })
}

pub(super) fn build_or_reuse_question_answer(
    qa: &QuestionAnswerItem,
    version: Option<u64>,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from(format!("qa-{}", qa.id.as_str()));

    let mut hasher = DefaultHasher::new();

    if let Some(ver) = version {
        1u8.hash(&mut hasher);
        qa.id.hash(&mut hasher);
        ver.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
        qa.id.hash(&mut hasher);
        qa.turn.hash(&mut hasher);
        qa.title.hash(&mut hasher);
        qa.outcome.hash(&mut hasher);
        qa.entries.len().hash(&mut hasher);

        for entry in &qa.entries {
            entry.question.hash(&mut hasher);
            entry.answer.hash(&mut hasher);
            entry.skipped.hash(&mut hasher);
        }
    }

    reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
        PreparedRow::QuestionAnswer(QuestionAnswerRow {
            key: key.clone(),
            turn: qa.turn,
            title: qa.title.clone().map(SharedString::from),
            outcome: qa.outcome,
            entries: normalize_question_receipt_entries(&qa.entries),
        })
    })
}

pub(super) fn build_or_reuse_subagent_group(
    slice: &[TranscriptItem],
    start_index: usize,
    versions: Option<&[u64]>,
    anchor_id: &TranscriptItemId,
    turn: u32,
    mut preparsed: Option<&mut PreparsedTranscriptMarkdown>,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from(format!("subagent-{}", anchor_id.as_str()));

    let mut hasher = DefaultHasher::new();

    anchor_id.hash(&mut hasher);
    turn.hash(&mut hasher);

    if let Some(vers) = versions {
        1u8.hash(&mut hasher);
        vers.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);

        for item in slice {
            if let TranscriptItem::Subagent(sub) = item {
                let s = &sub.summary;

                sub.id.hash(&mut hasher);
                s.subagent_id.hash(&mut hasher);
                s.parent_subagent_id.hash(&mut hasher);
                s.turn.hash(&mut hasher);
                s.label.hash(&mut hasher);
                s.agent_type.hash(&mut hasher);
                s.model.hash(&mut hasher);
                s.effort.hash(&mut hasher);
                s.status.hash(&mut hasher);
                s.started_at_ms.hash(&mut hasher);
                s.settled_at_ms.hash(&mut hasher);
                s.tokens.hash(&mut hasher);
                s.tool_count.hash(&mut hasher);

                if let Some(op) = &s.current_operation {
                    true.hash(&mut hasher);
                    op.tool_name.hash(&mut hasher);
                    op.summary.hash(&mut hasher);
                } else {
                    false.hash(&mut hasher);
                }

                s.last_message.hash(&mut hasher);
                s.error.hash(&mut hasher);
                s.is_background.hash(&mut hasher);
                s.can_stop.hash(&mut hasher);
                s.has_transcript.hash(&mut hasher);
            }
        }
    }

    reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
        let entries = slice
            .iter()
            .enumerate()
            .filter_map(|(offset, item)| match item {
                TranscriptItem::Subagent(sub) => Some(subagent_entry(
                    start_index + offset,
                    sub,
                    preparsed.as_deref_mut(),
                )),
                _ => None,
            })
            .collect();

        PreparedRow::SubagentGroup(SubagentGroupRow {
            key: key.clone(),
            turn,
            entries,
        })
    })
}

fn subagent_entry(
    item_idx: usize,
    sub: &SubagentItem,
    preparsed: Option<&mut PreparsedTranscriptMarkdown>,
) -> SubagentEntry {
    let preview_blocks = sub
        .summary
        .last_message
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            preparsed
                .and_then(|cache| cache.take_subagent_preview(item_idx, &sub.id, text))
                .unwrap_or_else(|| parse_markdown_blocks(text, false))
        });

    SubagentEntry {
        item_id: sub.id.clone(),
        summary: sub.summary.clone(),
        preview_blocks,
    }
}

pub(super) fn build_or_reuse_background_group(
    slice: &[TranscriptItem],
    versions: Option<&[u64]>,
    anchor_id: &TranscriptItemId,
    group_id: &str,
    turn: u32,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from(format!("bgtask-grp-{}", anchor_id.as_str()));

    let mut hasher = DefaultHasher::new();

    group_id.hash(&mut hasher);
    turn.hash(&mut hasher);

    if let Some(vers) = versions {
        1u8.hash(&mut hasher);
        vers.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);

        for item in slice {
            if let TranscriptItem::BackgroundTask(task) = item {
                task.id.hash(&mut hasher);
                task.task_id.hash(&mut hasher);
                task.label.hash(&mut hasher);
                task.command.hash(&mut hasher);
                task.cwd.hash(&mut hasher);
                task.status.hash(&mut hasher);
                task.settled_at_ms.hash(&mut hasher);
                task.duration_ms.hash(&mut hasher);
                task.exit_code.hash(&mut hasher);
                task.summary.hash(&mut hasher);
                task.progress.hash(&mut hasher);
                task.error.hash(&mut hasher);
                task.output_preview.hash(&mut hasher);
                task.output_file.hash(&mut hasher);
                task.can_stop.hash(&mut hasher);
            }
        }
    }

    reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
        let entries = slice
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::BackgroundTask(task) => Some(background_task_entry(task)),
                _ => None,
            })
            .collect();

        PreparedRow::BackgroundTaskGroup(BackgroundTaskGroupRow {
            key: key.clone(),
            turn,
            entries,
        })
    })
}

fn background_task_entry(task: &BackgroundTaskItem) -> BackgroundTaskEntry {
    let detail = task
        .progress
        .clone()
        .or_else(|| task.summary.clone())
        .or_else(|| task.error.clone())
        .map(SharedString::from);

    let error = task.error.clone().map(SharedString::from);
    let output_preview = task.output_preview.clone().map(SharedString::from);

    let fallback_output = output_preview
        .as_ref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| error.as_ref().filter(|s| !s.trim().is_empty()))
        .or_else(|| detail.as_ref().filter(|s| !s.trim().is_empty()))
        .cloned()
        .map(PreformattedInlineOutput::from_text);

    BackgroundTaskEntry {
        item_id: task.id.clone(),
        task_id: task.task_id.clone(),
        task_type: task.task_type,
        is_settlement: task.is_settlement_entry(),
        label: SharedString::from(task.label.clone()),
        command: task.command.clone().map(SharedString::from),
        cwd: task.cwd.clone().map(SharedString::from),
        status: task.status,
        started_at_ms: task.started_at_ms,
        settled_at_ms: task.settled_at_ms,
        duration_ms: task.duration_ms,
        exit_code: task.exit_code,
        detail,
        error,
        output_preview,
        fallback_output,
        output_file: task.output_file.clone().map(SharedString::from),
        can_stop: task.can_stop.unwrap_or(false),
    }
}

pub(super) fn build_or_reuse_artifact_row(
    artifact: &ArtifactItem,
    version: Option<u64>,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from(format!("artifact-{}", artifact.artifact_id));

    let mut hasher = DefaultHasher::new();

    if let Some(ver) = version {
        1u8.hash(&mut hasher);
        artifact.id.hash(&mut hasher);
        ver.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
        artifact.id.hash(&mut hasher);
        artifact.turn.hash(&mut hasher);
        artifact.artifact_id.hash(&mut hasher);
        artifact.artifact_type.hash(&mut hasher);
        artifact.title.hash(&mut hasher);
        artifact.summary.hash(&mut hasher);
        artifact.path.hash(&mut hasher);
        artifact.request_feedback.hash(&mut hasher);
        artifact.status.hash(&mut hasher);
    }

    reuse_or_build(key, hasher.finish(), prev_by_key, |key| {
        PreparedRow::Artifact(ArtifactRow {
            key: key.clone(),
            item_id: artifact.id.clone(),
            turn: artifact.turn,
            artifact_id: SharedString::from(artifact.artifact_id.clone()),
            artifact_type: artifact.artifact_type,
            title: SharedString::from(artifact.title.clone()),
            summary: artifact
                .summary
                .as_deref()
                .and_then(clamp_artifact_card_summary),
            path: artifact.path.clone().map(SharedString::from),
            request_feedback: artifact.request_feedback,
            status: artifact.status,
        })
    })
}

/// Formats an elapsed duration in compact human form (`<1s`, `14s`, `3m`, `1h 12m`).
pub(crate) fn format_elapsed_duration(duration_ms: u64) -> SharedString {
    SharedString::from(format_elapsed_duration_ms(duration_ms))
}
