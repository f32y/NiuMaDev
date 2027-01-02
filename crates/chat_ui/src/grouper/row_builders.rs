//! Pure row builders for user messages, notices, fork markers, subagents, tasks, and artifacts.

use std::hash::Hash;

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

use crate::artifact_card::clamp_artifact_card_summary;
use crate::background_task_card::PreformattedInlineOutput;
use crate::grouper::rows::{
    ArtifactRow, BackgroundTaskEntry, BackgroundTaskGroupRow, ForkBannerInfo, ForkBannerRow,
    ForkBoundaryRow, NoticeRow, PreparedRow, QuestionAnswerRow, SubagentEntry, SubagentGroupRow,
    TurnInterruptedRow, UserRow,
};
use crate::grouper::{
    CachedRow, PreparsedTranscriptMarkdown, PrevRowsByKey, fingerprint_of,
    hash_async_question_answers, hash_versioned_item, hash_versioned_slice, reuse_or_build,
};
use crate::markdown::parse_markdown_blocks;

pub(super) fn build_or_reuse_fork_banner(
    info: &ForkBannerInfo,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from("fork-context-banner");

    let fp = fingerprint_of(|hasher| {
        info.parent_chat_id.hash(hasher);
        info.parent_title.hash(hasher);
        info.parent_available.hash(hasher);
        info.forked_from_turn.hash(hasher);
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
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

        let fp = fingerprint_of(|hasher| {
            hash_versioned_item(hasher, &user.id, version, |h| {
                user.text.hash(h);
                hash_async_question_answers(h, user.async_question_replies.as_deref());
            });
        });

        return reuse_or_build(key, fp, prev_by_key, |key| {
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

    let fp = fingerprint_of(|hasher| {
        hash_versioned_item(hasher, &user.id, version, |h| {
            user.text.hash(h);
            user.text_omitted.hash(h);
            user.attachments.len().hash(h);
            user.references.as_ref().map_or(0, Vec::len).hash(h);
            user.created_at_ms.hash(h);
        });
    });

    let text_omitted_bytes = user
        .text_omitted
        .then(|| user.text_bytes.unwrap_or(user.text.len() as u64));

    reuse_or_build(key, fp, prev_by_key, |key| {
        PreparedRow::UserMessage(UserRow {
            key: key.clone(),
            item_id: user.id.clone(),
            turn: user.turn,
            text: SharedString::from(user.text.clone()),
            text_omitted_bytes,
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
    let fp = fingerprint_of(|hasher| {
        turn.hash(hasher);
        duration_ms.hash(hasher);
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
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

    let fp = fingerprint_of(|hasher| {
        hash_versioned_item(hasher, &notice.id, version, |h| {
            notice.turn.hash(h);
            notice.level.hash(h);
            notice.notice_type.hash(h);
            notice.message.hash(h);
        });
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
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

    let fp = fingerprint_of(|hasher| {
        hash_versioned_item(hasher, &qa.id, version, |h| {
            qa.turn.hash(h);
            qa.title.hash(h);
            qa.outcome.hash(h);
            qa.entries.len().hash(h);

            for entry in &qa.entries {
                entry.question.hash(h);
                entry.answer.hash(h);
                entry.skipped.hash(h);
            }
        });
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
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

    let fp = fingerprint_of(|hasher| {
        anchor_id.hash(hasher);
        turn.hash(hasher);

        hash_versioned_slice(hasher, versions, |h| {
            for item in slice {
                if let TranscriptItem::Subagent(sub) = item {
                    let s = &sub.summary;
                    sub.id.hash(h);

                    s.subagent_id.hash(h);
                    s.parent_subagent_id.hash(h);
                    s.turn.hash(h);
                    s.label.hash(h);
                    s.agent_type.hash(h);
                    s.model.hash(h);
                    s.effort.hash(h);
                    s.status.hash(h);
                    s.started_at_ms.hash(h);
                    s.settled_at_ms.hash(h);
                    s.tokens.hash(h);
                    s.tool_count.hash(h);

                    if let Some(op) = &s.current_operation {
                        true.hash(h);
                        op.tool_name.hash(h);
                        op.summary.hash(h);
                    } else {
                        false.hash(h);
                    }

                    s.last_message.hash(h);
                    s.error.hash(h);
                    s.is_background.hash(h);
                    s.can_stop.hash(h);
                    s.has_transcript.hash(h);
                }
            }
        });
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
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

    let fp = fingerprint_of(|hasher| {
        group_id.hash(hasher);
        turn.hash(hasher);

        hash_versioned_slice(hasher, versions, |h| {
            for item in slice {
                if let TranscriptItem::BackgroundTask(task) = item {
                    task.id.hash(h);
                    task.task_id.hash(h);
                    task.label.hash(h);
                    task.command.hash(h);
                    task.cwd.hash(h);
                    task.status.hash(h);
                    task.settled_at_ms.hash(h);
                    task.duration_ms.hash(h);
                    task.exit_code.hash(h);
                    task.summary.hash(h);
                    task.progress.hash(h);
                    task.error.hash(h);
                    task.output_preview.hash(h);
                    task.output_file.hash(h);
                    task.can_stop.hash(h);
                }
            }
        });
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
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
    let fallback_output = [&output_preview, &error, &detail]
        .into_iter()
        .find_map(|opt| opt.as_ref().filter(|s| !s.trim().is_empty()).cloned())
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

    let fp = fingerprint_of(|hasher| {
        hash_versioned_item(hasher, &artifact.id, version, |h| {
            artifact.turn.hash(h);
            artifact.artifact_id.hash(h);
            artifact.artifact_type.hash(h);
            artifact.title.hash(h);
            artifact.summary.hash(h);
            artifact.path.hash(h);
            artifact.request_feedback.hash(h);
            artifact.status.hash(h);
        });
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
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
