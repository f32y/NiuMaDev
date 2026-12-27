//! Plan card / chip builders and turn-aligned insertion slot placement helpers.

use std::hash::Hash;

use gpui::SharedString;
use nmd_protocol::chat::PlanStep;

use crate::grouper::rows::{PlanCardRow, PlanChipRow, PreparedRow};
use crate::grouper::{CachedRow, PrevRowsByKey, fingerprint_of, hash_plan_steps, reuse_or_build};

pub(super) fn build_or_reuse_plan_card(
    turn: u32,
    plan: &[PlanStep],
    streaming: bool,
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from(format!("plan-card-{turn}"));

    let fp = fingerprint_of(|hasher| {
        turn.hash(hasher);
        streaming.hash(hasher);
        hash_plan_steps(plan, hasher);
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
        PreparedRow::PlanCard(PlanCardRow {
            key: key.clone(),
            turn,
            steps: plan.to_vec(),
            streaming,
        })
    })
}

pub(super) fn build_or_reuse_plan_chip(
    turn: u32,
    steps: &[PlanStep],
    prev_by_key: &PrevRowsByKey,
) -> CachedRow {
    let key = SharedString::from(format!("plan-chip-{turn}"));
    let fp = fingerprint_of(|hasher| {
        turn.hash(hasher);
        hash_plan_steps(steps, hasher);
    });

    reuse_or_build(key, fp, prev_by_key, |key| {
        PreparedRow::PlanChip(PlanChipRow {
            key: key.clone(),
            turn,
            steps: steps.to_vec(),
        })
    })
}

fn turn_content_range(rows: &[CachedRow], target_turn: u32) -> Option<(usize, usize)> {
    let start = if let Some(user_pos) = rows.iter().rposition(|entry| {
        matches!(
            entry.row.as_ref(),
            PreparedRow::UserMessage(user) if user.turn == target_turn
        )
    }) {
        user_pos + 1
    } else {
        rows.iter()
            .position(|entry| row_turn(entry.row.as_ref()) == Some(target_turn))?
    };

    let mut end = start;

    while end < rows.len() {
        if let Some(turn) = row_turn(rows[end].row.as_ref())
            && turn != target_turn
        {
            break;
        }

        end += 1;
    }

    while end > start
        && matches!(
            rows[end - 1].row.as_ref(),
            PreparedRow::TurnFooter(_)
                | PreparedRow::TurnInterrupted(_)
                | PreparedRow::PendingStatus(_)
                | PreparedRow::ForkBoundary(_)
        )
    {
        end -= 1;
    }

    Some((start, end))
}

fn scan_back_assistant_rows(rows: &[CachedRow], start: usize, end: usize) -> usize {
    let mut pos = end - 1;

    while pos > start
        && matches!(
            rows[pos - 1].row.as_ref(),
            PreparedRow::AssistantMarkdown(_)
        )
    {
        pos -= 1;
    }

    pos
}

fn find_plan_insert_index(rows: &[CachedRow], target_turn: u32, before_active_work: bool) -> usize {
    let Some((start, end)) = turn_content_range(rows, target_turn) else {
        return rows.len();
    };
    if start == end {
        return start;
    }

    match rows[end - 1].row.as_ref() {
        PreparedRow::AssistantMarkdown(_) => scan_back_assistant_rows(rows, start, end),
        PreparedRow::WorkGroup(_)
        | PreparedRow::SubagentGroup(_)
        | PreparedRow::BackgroundTaskGroup(_)
            if before_active_work =>
        {
            end - 1
        }
        _ => end,
    }
}

pub(super) fn find_live_plan_card_insert_index(rows: &[CachedRow], plan_turn: u32) -> usize {
    find_plan_insert_index(rows, plan_turn, true)
}

pub(super) fn find_settled_plan_chip_insert_index(rows: &[CachedRow], target_turn: u32) -> usize {
    find_plan_insert_index(rows, target_turn, false)
}

fn row_turn(row: &PreparedRow) -> Option<u32> {
    match row {
        PreparedRow::UserMessage(r) => Some(r.turn),
        PreparedRow::PlanCard(r) => Some(r.turn),
        PreparedRow::PlanChip(r) => Some(r.turn),
        PreparedRow::AssistantMarkdown(r) => Some(r.turn),
        PreparedRow::WorkGroup(r) => Some(r.turn),
        PreparedRow::TurnInterrupted(r) => Some(r.turn),
        PreparedRow::TurnFooter(r) => Some(r.turn),
        PreparedRow::Notice(r) => Some(r.turn),
        PreparedRow::QuestionAnswer(r) => Some(r.turn),
        PreparedRow::SubagentGroup(r) => Some(r.turn),
        PreparedRow::BackgroundTaskGroup(r) => Some(r.turn),
        PreparedRow::Artifact(r) => Some(r.turn),
        PreparedRow::ForkBanner(_)
        | PreparedRow::ForkBoundary(_)
        | PreparedRow::PendingStatus(_) => None,
    }
}
