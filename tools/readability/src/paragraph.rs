//! Language-agnostic paragraph density check and Def-Use affinity breakpoint scorer.
//!
//! Splits overly dense statement runs (typically generated without blank lines)
//! at the highest-scoring semantic boundaries while keeping tightly coupled
//! definition-use pairs, same-subject updates, and homogeneous runs intact.

use std::collections::BTreeSet;

/// Blocks whose total statement lines do not exceed this threshold stay exempt
/// from coarse intra-block spacing rules (except local items and section comments).
pub(crate) const SHORT_BLOCK_LINES: usize = 6;

/// Non-control-flow statements spanning at least this many lines are treated as
/// visually heavy blocks that warrant breathing room in longer blocks.
pub(crate) const HEAVY_STATEMENT_LINES: usize = 5;

/// Maximum consecutive code lines allowed in a heterogeneous statement paragraph
/// before `spacing/dense-block` requires a paragraph break.
pub(crate) const MAX_DENSE_LINES: usize = 12;

/// Minimum statement count required before a dense paragraph can be split.
const MIN_DENSE_STATEMENTS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StmtRole {
    LocalItem,
    Binding,
    ControlFlow,
    Assertion,
    Exit,
    Action,
}

#[derive(Clone, Debug)]
pub(crate) struct StmtInfo {
    pub(crate) lines: usize,
    pub(crate) role: StmtRole,
    pub(crate) defs: BTreeSet<String>,
    pub(crate) uses: BTreeSet<String>,
    pub(crate) subject: Option<String>,
    pub(crate) call_name: Option<String>,
    pub(crate) preceded_by_comment: bool,
    pub(crate) is_light_groupable_flow: bool,
    pub(crate) is_guard: bool,
    pub(crate) is_assignment: bool,
    pub(crate) is_single_line_call: bool,
}

impl StmtInfo {
    /// Returns true when `next` directly references a local variable bound by `self`.
    pub(crate) fn feeds_into(&self, next: &Self) -> bool {
        !self.defs.is_empty() && self.defs.iter().any(|name| next.uses.contains(name))
    }

    /// Returns true when both statements operate on the same primary receiver/object.
    pub(crate) fn shares_subject(&self, next: &Self) -> bool {
        self.subject.is_some() && self.subject == next.subject
    }
}

/// Plans additional paragraph breaks inside contiguous statement runs that exceed
/// `MAX_DENSE_LINES`.
///
/// `existing_breaks` has length `stmts.len().saturating_sub(1)`, where
/// `existing_breaks[i]` is true if a blank line already exists or is already
/// scheduled by a hard rule between `stmts[i]` and `stmts[i + 1]`.
///
/// Returns sorted statement indices `i` where a `dense-block` blank line should
/// be inserted after `stmts[i]`. Every resulting sub-paragraph is guaranteed to
/// satisfy the density check on re-inspection (idempotent).
pub(crate) fn plan_dense_breaks(stmts: &[StmtInfo], existing_breaks: &[bool]) -> Vec<usize> {
    if stmts.len() < MIN_DENSE_STATEMENTS {
        return Vec::new();
    }

    debug_assert_eq!(existing_breaks.len(), stmts.len() - 1);

    let mut planned = Vec::new();
    let mut start = 0;

    for (index, has_break) in existing_breaks.iter().copied().enumerate() {
        if has_break {
            split_run(stmts, start, index, &mut planned);
            start = index + 1;
        }
    }

    split_run(stmts, start, stmts.len() - 1, &mut planned);
    planned.sort_unstable();
    planned
}

fn split_run(stmts: &[StmtInfo], lo: usize, hi: usize, planned: &mut Vec<usize>) {
    let count = hi.saturating_sub(lo) + 1;

    if count < MIN_DENSE_STATEMENTS {
        return;
    }

    let total_lines: usize = stmts[lo..=hi].iter().map(|stmt| stmt.lines).sum();

    if total_lines <= MAX_DENSE_LINES || is_homogeneous_run(&stmts[lo..=hi]) {
        return;
    }

    let Some(split_at) = choose_best_split(stmts, lo, hi, total_lines) else {
        return;
    };

    planned.push(split_at);
    split_run(stmts, lo, split_at, planned);
    split_run(stmts, split_at + 1, hi, planned);
}

/// Homogeneous repetitive tables (all assertions, all single-line bindings,
/// all plain assignments, all consecutive guards, or all single-line calls on
/// the same subject) read better intact without artificial splits.
fn is_homogeneous_run(run: &[StmtInfo]) -> bool {
    if run.iter().all(|stmt| stmt.role == StmtRole::LocalItem) {
        return true;
    }

    if run.iter().all(|stmt| stmt.role == StmtRole::Assertion) {
        return true;
    }

    if run.iter().all(|stmt| stmt.is_guard) {
        return true;
    }

    if run.iter().all(|stmt| stmt.is_light_groupable_flow) {
        return true;
    }

    if run.iter().all(|stmt| stmt.is_assignment && stmt.lines <= 2) {
        return true;
    }

    if run
        .iter()
        .all(|stmt| stmt.role == StmtRole::Binding && stmt.lines == 1)
    {
        return true;
    }

    if let Some(first_subject) = run.first().and_then(|stmt| stmt.subject.as_deref())
        && run
            .iter()
            .all(|stmt| stmt.is_single_line_call && stmt.subject.as_deref() == Some(first_subject))
    {
        return true;
    }

    if let Some(first_call) = run.first().and_then(|stmt| stmt.call_name.as_deref())
        && run
            .iter()
            .all(|stmt| stmt.is_single_line_call && stmt.call_name.as_deref() == Some(first_call))
    {
        return true;
    }

    false
}

fn choose_best_split(
    stmts: &[StmtInfo],
    lo: usize,
    hi: usize,
    total_lines: usize,
) -> Option<usize> {
    let mut best: Option<(i32, usize)> = None;
    let mut left_lines = 0usize;
    let mut left_defs: BTreeSet<&str> = BTreeSet::new();

    for i in lo..hi {
        left_lines += stmts[i].lines;

        for name in &stmts[i].defs {
            left_defs.insert(name.as_str());
        }

        let right_lines = total_lines - left_lines;
        let score = score_boundary(stmts, lo, hi, i, left_lines, right_lines, &left_defs);

        if best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, i));
        }
    }

    best.map(|(_, index)| index)
}

fn score_boundary(
    stmts: &[StmtInfo],
    lo: usize,
    hi: usize,
    i: usize,
    left_lines: usize,
    right_lines: usize,
    left_defs: &BTreeSet<&str>,
) -> i32 {
    let a = &stmts[i];
    let b = &stmts[i + 1];
    let mut score = 0i32;

    // 0. Standalone comment introducing `b` is the strongest human section signal.
    if b.preceded_by_comment {
        score += 15;
    }

    // 1. Def-Use affinity: keep direct definition -> immediate consumption together.
    // When `b` starts a multi-assertion verification block (`assert!`, `assert!`, ...),
    // avoid stealing the last setup `let` away from sibling setup bindings.
    let direct_feed = a.feeds_into(b);
    let starts_multi_assert = b.role == StmtRole::Assertion
        && a.role != StmtRole::Assertion
        && i + 2 <= hi
        && stmts[i + 2].role == StmtRole::Assertion;

    if direct_feed {
        score -= if starts_multi_assert { 4 } else { 14 };
    } else if i + 2 <= hi
        && a.feeds_into(&stmts[i + 2])
        && !b.defs.iter().any(|d| a.defs.contains(d))
    {
        score -= 4;
    }

    // 2. Subject/receiver continuity.
    let same_subject = a.shares_subject(b);

    if same_subject {
        score -= 8;
    }

    // 3. Topic / dataflow cut bonus when neither direct Def-Use nor shared subject ties them.
    // Two consecutive bindings (`let a = ...; let b = ...;`) naturally have distinct names
    // and should not be mistaken for a topic switch.
    let both_bindings = a.role == StmtRole::Binding && b.role == StmtRole::Binding;

    if !direct_feed && !same_subject && !both_bindings {
        if a.subject.is_some() || b.subject.is_some() {
            score += 6;
        }

        let right_reuses_left_defs = b.uses.iter().any(|u| left_defs.contains(u.as_str()));

        if !left_defs.is_empty() && !right_reuses_left_defs {
            score += 5;
        }
    }

    // 4. Homogeneous pair protection.
    if a.role == StmtRole::Assertion && b.role == StmtRole::Assertion {
        score -= 12;
    }

    if a.role == StmtRole::Binding && b.role == StmtRole::Binding && a.lines == 1 && b.lines == 1 {
        score -= 5;
    }

    if (a.is_guard && b.is_guard) || (a.is_light_groupable_flow && b.is_light_groupable_flow) {
        score -= 10;
    }

    if a.is_assignment && b.is_assignment && a.lines == 1 && b.lines == 1 {
        score -= 6;
    }

    // 5. Semantic step boundaries.
    if a.role == StmtRole::ControlFlow || b.role == StmtRole::ControlFlow {
        score += 10;
    }

    if a.role == StmtRole::Assertion && b.role != StmtRole::Assertion {
        score += 9;
    }

    if b.role == StmtRole::Assertion && a.role != StmtRole::Assertion {
        score += 7;
    }

    if b.role == StmtRole::Exit {
        score += 6;
    }

    if a.role == StmtRole::Action && b.role == StmtRole::Binding {
        // Finishing an action step and starting a new binding step is one of the
        // strongest natural paragraph boundaries.
        score += 6;
    } else if a.role == StmtRole::Binding && b.role == StmtRole::Action {
        score += 4;
    }

    if a.lines >= 3 {
        score += 3;
    }

    // 6. Visual balance & anti-orphan guard.
    let creates_orphan_left = left_lines <= 1 && i == lo && a.role != StmtRole::ControlFlow;
    let creates_orphan_right = right_lines <= 1
        && i + 1 == hi
        && !matches!(b.role, StmtRole::Exit | StmtRole::ControlFlow);

    if creates_orphan_left || creates_orphan_right {
        score -= 8;
    }

    let total = left_lines + right_lines;
    let diff = left_lines.abs_diff(right_lines);

    if let Some(center_bonus) = ((total - diff) * 3).checked_div(total) {
        // Gentle centering tie-breaker (0..=3) so balanced splits win ties.
        score += center_bonus as i32;
    }

    score
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stmt(
        lines: usize,
        role: StmtRole,
        defs: &[&str],
        uses: &[&str],
        subject: Option<&str>,
    ) -> StmtInfo {
        StmtInfo {
            lines,
            role,
            defs: defs.iter().map(|s| (*s).to_owned()).collect(),
            uses: uses.iter().map(|s| (*s).to_owned()).collect(),
            subject: subject.map(str::to_owned),
            call_name: None,
            preceded_by_comment: false,
            is_light_groupable_flow: false,
            is_guard: false,
            is_assignment: false,
            is_single_line_call: role == StmtRole::Action && lines == 1,
        }
    }

    #[test]
    fn skips_short_runs_and_homogeneous_tables() {
        let short = vec![
            stmt(2, StmtRole::Binding, &["a"], &[], Some("a")),
            stmt(2, StmtRole::Action, &[], &["a"], Some("a")),
            stmt(2, StmtRole::Action, &[], &["b"], Some("b")),
            stmt(2, StmtRole::Exit, &[], &["b"], None),
        ];

        assert!(plan_dense_breaks(&short, &[false, false, false]).is_empty());

        let assertions: Vec<_> = (0..15)
            .map(|_| stmt(1, StmtRole::Assertion, &[], &["v"], None))
            .collect();

        assert!(plan_dense_breaks(&assertions, &[false; 14]).is_empty());
    }

    #[test]
    fn splits_at_topic_change_and_protects_def_use_pairs() {
        // Two 7-line logical groups back-to-back (14 lines total > 12):
        // the request group builds `req` and sends it via `client` (indices 0..=2);
        // the summary group builds `summary` and records/returns it (indices 3..=6).
        let stmts = vec![
            stmt(3, StmtRole::Binding, &["req"], &["input"], Some("req")),
            stmt(2, StmtRole::Action, &[], &["req"], Some("req")),
            stmt(2, StmtRole::Action, &[], &["client", "req"], Some("client")),
            stmt(
                2,
                StmtRole::Binding,
                &["summary"],
                &["state"],
                Some("summary"),
            ),
            stmt(2, StmtRole::Action, &[], &["summary"], Some("metrics")),
            stmt(2, StmtRole::Action, &[], &["summary"], Some("bus")),
            stmt(1, StmtRole::Exit, &[], &["summary"], None),
        ];

        let breaks = plan_dense_breaks(&stmts, &[false; 6]);

        // Must cut cleanly between index 2 (end of the request step) and index 3 (start of summary).
        assert_eq!(breaks, vec![2]);

        // Re-running with that break applied must be strictly idempotent.
        let mut applied = vec![false; 6];
        applied[2] = true;
        assert!(plan_dense_breaks(&stmts, &applied).is_empty());
    }

    #[test]
    fn splits_after_assertion_groups_in_multi_step_tests() {
        let stmts = vec![
            stmt(2, StmtRole::Binding, &["store"], &[], Some("store")),
            stmt(2, StmtRole::Action, &[], &["store"], Some("store")),
            stmt(2, StmtRole::Assertion, &[], &["store"], None),
            stmt(2, StmtRole::Assertion, &[], &["store"], None),
            stmt(2, StmtRole::Binding, &["next"], &["store"], Some("next")),
            stmt(2, StmtRole::Action, &[], &["next", "store"], Some("store")),
            stmt(2, StmtRole::Assertion, &[], &["next"], None),
        ];

        let breaks = plan_dense_breaks(&stmts, &[false; 6]);

        assert_eq!(breaks, vec![3]);
    }

    #[test]
    fn keeps_setup_bindings_together_before_multi_assertion_blocks() {
        let stmts = vec![
            stmt(1, StmtRole::Binding, &["id"], &[], Some("id")),
            stmt(1, StmtRole::Binding, &["base_url"], &[], Some("base_url")),
            stmt(1, StmtRole::Assertion, &[], &["id", "base_url"], None),
            stmt(1, StmtRole::Assertion, &[], &["id", "base_url"], None),
            stmt(4, StmtRole::Assertion, &[], &["id", "base_url"], None),
            stmt(5, StmtRole::Assertion, &[], &["id", "base_url"], None),
        ];

        let breaks = plan_dense_breaks(&stmts, &[false; 5]);

        // Must split cleanly between setup (`id`, `base_url`) and the assertion block,
        // never splitting `id` from `base_url`.
        assert_eq!(breaks, vec![1]);
    }
}
