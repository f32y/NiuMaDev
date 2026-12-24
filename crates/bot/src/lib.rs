//! Persistent Bot domain runtime: Bot Home directory management, anti-deletion `MEMORY.md`
//! guard, dynamic prompt injection, built-in MCP tool handlers, and single-owner actor service.

pub use self::error::{BotError, BotResult};
pub use self::home::{
    AGENTS_FILE_NAME, BotHomeFiles, CLAUDE_FILE_NAME, MEMORY_FILE_NAME, MEMORY_TOPICS_DIR,
    SKILLS_DIR, SOUL_FILE_NAME, allocate_unique_slug, extract_specialty_preview,
    initialize_bot_home, is_starter_soul, is_valid_bot_slug, resolve_bot_home_dir,
    resolve_home_subpath, slugify_bot_name,
};
pub use self::mcp_tools::{BOT_MEMORY_FORGET_TOOL_NAME, BotMcpToolProvider};
pub use self::memory_guard::{
    BotMemoryGuard, MemoryForgetOutcome, MemoryReconcileOutcome, normalize_memory_line_key,
};
pub use self::preamble::{
    MAX_INLINE_MEMORY_LINES, MEMORY_FENCE_END, MEMORY_FENCE_START, build_bot_context_update,
    build_bot_preamble, build_fenced_memory_block,
};
pub use self::service::{BotRuntimeService, BotServiceConfig, CreateBotInput, MemoryForgetResult};
pub use self::turn_context::BotTurnContext;

pub mod error;
pub mod home;
pub mod mcp_tools;
pub mod memory_guard;
pub mod preamble;
pub mod service;
pub mod turn_context;

#[cfg(test)]
mod tests;
