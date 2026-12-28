//! Persistent Bot domain runtime: Bot Home directory management, anti-deletion `MEMORY.md`
//! guard, dynamic prompt injection, built-in MCP tool handlers, and single-owner actor service.

pub use self::error::{BotError, BotResult};
pub use self::extensions::{
    BotBackgroundMaintenance, BotMaintenanceType, BotWorkerDispatcher, BotWorkerHandle,
    BotWorkerSpec, ExternalConnector, ExternalConversationRouter, ExternalThreadAddress,
    InboundExternalMessage, NoopBotBackgroundMaintenance, NoopBotWorkerDispatcher,
    OutboundExternalMessage,
};
pub use self::home::{
    AGENTS_FILE_NAME, BotHomeFiles, MEMORY_FILE_NAME, MEMORY_TOPICS_DIR, SKILLS_DIR,
    SOUL_FILE_NAME, allocate_unique_slug, extract_specialty_preview, initialize_bot_home,
    is_starter_soul, is_valid_bot_slug, resolve_bot_home_dir, resolve_home_subpath,
    slugify_bot_name,
};
pub use self::items::{
    AnswerBotItemResult, BotItemDetail, BotItemRef, CreateBotItemRequest, UpdateBotItemRequest,
    build_needs_you_attention_event, format_item_answer_context_note, format_item_answer_prompt,
    sanitize_item_question, should_emit_needs_you_attention, validate_item_create,
    validate_item_update,
};
pub use self::mcp_tools::{
    BOT_AUTOMATION_CREATE_TOOL_NAME, BOT_AUTOMATION_LIST_TOOL_NAME,
    BOT_AUTOMATION_UPDATE_TOOL_NAME, BOT_ITEM_ADD_TOOL_NAME, BOT_ITEM_LIST_TOOL_NAME,
    BOT_ITEM_SHOW_TOOL_NAME, BOT_ITEM_UPDATE_TOOL_NAME, BOT_MEMORY_FORGET_TOOL_NAME,
    BotMcpToolProvider,
};
pub use self::memory_guard::{
    BotMemoryGuard, MemoryForgetOutcome, MemoryReconcileOutcome, normalize_memory_line_key,
};
pub use self::pipeline::{
    AutomationPipelineExecutor, ChatRuntimePipelineExecutor, DEFAULT_SUMMARY_TURN_TIMEOUT_SECS,
    MAX_PIPELINE_REPORT_READ_BYTES, PipelineTargetExecutionRequest, PipelineTaskOutcome,
    ScriptDryRunItemPreview, ScriptDryRunResult, ScriptDryRunTargetPreview, build_results_markdown,
    format_script_error_alert, pipeline_summary_correlation_id, pipeline_target_correlation_id,
    preview_script_dry_run, read_report_file_bounded, resolve_effective_pipeline_cwd,
};
pub use self::preamble::{
    MAX_INLINE_MEMORY_LINES, MEMORY_FENCE_END, MEMORY_FENCE_START, build_bot_context_update,
    build_bot_preamble, build_fenced_memory_block,
};
pub use self::precheck::{
    MAX_JSON_SCRIPT_STDOUT_BYTES, MAX_PRECHECK_OUTPUT_BYTES, SCRIPT_EXIT_NOOP, ScriptEvaluation,
    evaluate_script_outcome, format_script_error_entry, precheck_passed, resolve_script_cwd,
    run_precheck,
};
pub use self::schedule::{
    MAX_JITTER_SECS, MIN_JITTER_INTERVAL_MS, ScheduleTimezone, compute_deterministic_jitter_ms,
    compute_next_run_at_ms, describe_schedule, parse_schedule_timezone, parse_strict_5field_cron,
    schedule_to_cron_expression, validate_schedule,
};
pub use self::scheduler::{
    AutomationPrecheckRunner, AutomationRunDispatcher, AutomationSchedulerConfig,
    AutomationSchedulerService, ChatRuntimeAutomationDispatcher, DEFAULT_SCHEDULER_TICK_INTERVAL,
    ProcessPrecheckRunner, SCRIPT_ERROR_ALERT_COOLDOWN_MS, SchedulerClock, SystemSchedulerClock,
    automation_run_correlation_id, format_automation_prompt,
};
pub use self::service::{
    BotRuntimeService, BotServiceConfig, CreateBotAutomationRequest, CreateBotChatRequest,
    CreateBotInput, MemoryForgetResult, UpdateBotAutomationRequest,
};
pub use self::template::{
    SummaryTargetValues, TemplateContext, TemplateRenderOutput, default_scratch_dir_for_cwd,
    render_template, render_template_strict, resolve_report_path,
};
pub use self::turn_context::BotTurnContext;

pub mod error;
pub mod extensions;
pub mod home;
pub mod items;
pub mod mcp_tools;
pub mod memory_guard;
pub mod pipeline;
pub mod preamble;
pub mod precheck;
pub mod schedule;
pub mod scheduler;
pub mod service;
pub mod template;
pub mod turn_context;

#[cfg(test)]
mod tests;
