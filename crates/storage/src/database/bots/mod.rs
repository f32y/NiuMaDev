//! SQLite persistence for Bots, Bot Items (with optimistic locking and timeline events),
//! Bot Automations & Runs, and `MEMORY.md` audit history.

mod automations;
mod items;
mod memory;
mod records;

/// Maximum number of retained substantive automation run records per automation.
pub const DEFAULT_BOT_AUTOMATION_RUNS_RETENTION: usize = 100;

/// Maximum number of retained skipped/no-op automation run records (`skipped_precheck`,
/// `skipped_unavailable`) per automation so frequent polling skips cannot evict real runs.
pub const DEFAULT_BOT_AUTOMATION_SKIPPED_RUNS_RETENTION: usize = 20;

/// Maximum number of retained `MEMORY.md` history records per bot.
pub const DEFAULT_BOT_MEMORY_HISTORY_RETENTION: usize = 50;

pub(super) fn clamp_usize_limit(limit: usize) -> i64 {
    limit.min(i64::MAX as usize) as i64
}

pub(super) fn clamp_opt_limit(limit: Option<usize>) -> i64 {
    limit.map_or(i64::MAX, clamp_usize_limit)
}
