//! Declarative Fan-out / Fan-in execution engine for Bot automation pipelines.
//!
//! Each script-emitted item acquires a permit from the automation's concurrency semaphore,
//! dispatches all configured Harness targets in parallel as isolated worker sessions, reads
//! bounded report files (or falls back to assistant replies), and delivers a Fan-in summary
//! to the Bot's Home Chat.

use std::collections::HashMap;
use std::future::pending;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::utils::extract_str_ref_any;
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_base::id::{BotAutomationId, BotAutomationRunId, ChatId, WorkspaceId};
use nmd_chat::ChatRuntime;
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::BoxFuture;
use nmd_chat::host_events::HostEvent;
use nmd_platform::path::expand_leading_tilde;
use nmd_protocol::bot::{
    BotAutomationPipeline, BotAutomationPrecheckResult, BotAutomationRecord,
    BotAutomationRunStatus, BotPipelineItemRun, BotPipelineItemStatus, BotPipelineTarget,
    BotPipelineTaskRun, BotPipelineTaskStatus, BotRecord, BotScriptItem, BotSessionMode,
    BotSummaryMode,
};
use nmd_protocol::chat::TurnOutcome;
use nmd_storage::Database;
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tokio::sync::{Semaphore, broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::sleep;
use tracing::warn;

use crate::error::{BotError, BotResult};
use crate::precheck::ScriptEvaluation;
use crate::scheduler::SchedulerClock;
use crate::service::{BotRuntimeService, CreateBotChatRequest, trim_non_empty};
use crate::template::{
    SummaryTargetValues, TemplateContext, default_scratch_dir_for_cwd, render_template,
    render_template_strict, resolve_report_path,
};

/// Maximum bytes read from each target's rendered `report_path` during Fan-in.
pub const MAX_PIPELINE_REPORT_READ_BYTES: usize = 16 * 1024;

/// Default timeout in seconds for a Fan-in LLM summary turn in the Bot Home Chat.
pub const DEFAULT_SUMMARY_TURN_TIMEOUT_SECS: u32 = 300;

const MAX_PIPELINE_SUMMARY_CHARS: usize = 400;

/// Builds the unique correlation token attached to a pipeline target worker turn.
pub fn pipeline_target_correlation_id(
    run_id: &BotAutomationRunId,
    item_index: usize,
    target_id: &str,
) -> String {
    format!(
        "bot-pipeline-task:{}:{item_index}:{target_id}",
        run_id.as_str()
    )
}

/// Builds the unique correlation token attached to a Fan-in summary LLM turn.
pub fn pipeline_summary_correlation_id(run_id: &BotAutomationRunId, item_index: usize) -> String {
    format!("bot-pipeline-summary:{}:{item_index}", run_id.as_str())
}

/// Outcome returned when a single Fan-out target worker session finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineTaskOutcome {
    pub chat_id: Option<ChatId>,
    pub status: BotPipelineTaskStatus,
    pub assistant_text: String,
    pub error_text: Option<String>,
}

/// Parameters describing one Fan-out worker session invocation.
#[derive(Clone, Debug)]
pub struct PipelineTargetExecutionRequest {
    pub bot: BotRecord,
    pub automation: BotAutomationRecord,
    pub run_id: BotAutomationRunId,
    pub item_key: String,
    pub target: BotPipelineTarget,
    pub workspace_id_override: Option<WorkspaceId>,
    pub cwd: String,
    pub prompt: String,
    pub correlation_id: String,
    pub timeout_secs: u32,
}

/// Pluggable executor driving one worker session and Fan-in summary delivery.
pub trait AutomationPipelineExecutor: Send + Sync + 'static {
    fn execute_target<'a>(
        &'a self,
        request: PipelineTargetExecutionRequest,
        cancel_rx: watch::Receiver<bool>,
    ) -> BoxFuture<'a, PipelineTaskOutcome>;

    fn run_llm_summary<'a>(
        &'a self,
        bot: &'a BotRecord,
        prompt: String,
        correlation_id: String,
        timeout_secs: u32,
        cancel_rx: watch::Receiver<bool>,
    ) -> BoxFuture<'a, BotResult<(ChatId, String)>>;

    fn post_direct_summary<'a>(
        &'a self,
        bot: &'a BotRecord,
        text: String,
    ) -> BoxFuture<'a, BotResult<ChatId>>;
}

/// Production pipeline executor backed by `ChatRuntime` and `BotRuntimeService`.
pub struct ChatRuntimePipelineExecutor {
    db: Database,
    chat_runtime: Arc<ChatRuntime>,
    bot_service: BotRuntimeService,
}

impl ChatRuntimePipelineExecutor {
    pub fn new(
        db: Database,
        chat_runtime: Arc<ChatRuntime>,
        bot_service: BotRuntimeService,
    ) -> Self {
        Self {
            db,
            chat_runtime,
            bot_service,
        }
    }
}

impl AutomationPipelineExecutor for ChatRuntimePipelineExecutor {
    fn execute_target<'a>(
        &'a self,
        request: PipelineTargetExecutionRequest,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> BoxFuture<'a, PipelineTaskOutcome> {
        Box::pin(async move {
            if *cancel_rx.borrow() {
                return PipelineTaskOutcome {
                    chat_id: None,
                    status: BotPipelineTaskStatus::Cancelled,
                    assistant_text: String::new(),
                    error_text: Some("Cancelled before launch".to_string()),
                };
            }

            let provider_id = request.target.provider_id.clone();

            let provider = match self.db.read(move |db| db.get_provider(&provider_id)).await {
                Ok(Some(provider)) => provider,
                Ok(None) => {
                    return PipelineTaskOutcome {
                        chat_id: None,
                        status: BotPipelineTaskStatus::Failed,
                        assistant_text: String::new(),
                        error_text: Some(format!(
                            "Provider `{}` not found for target `{}`",
                            request.target.provider_id.as_str(),
                            request.target.id
                        )),
                    };
                }
                Err(err) => {
                    return PipelineTaskOutcome {
                        chat_id: None,
                        status: BotPipelineTaskStatus::Failed,
                        assistant_text: String::new(),
                        error_text: Some(format!("Failed to load provider: {err}")),
                    };
                }
            };

            let title = format!("[{}] {}", request.target.name, request.item_key);

            let record = match self
                .bot_service
                .create_bot_chat(CreateBotChatRequest {
                    bot: request.bot.clone(),
                    provider,
                    title: Some(title),
                    set_as_home_chat: false,
                    mode: BotSessionMode::ReplyOnly,
                    is_worker_session: true,
                    workspace_id_override: request.workspace_id_override,
                    cwd_override: Some(request.cwd),
                    model_override: request.target.model_override.clone(),
                    thought_level_override: request.target.thought_level_override.clone(),
                    permission_mode: request.target.permission_mode.clone(),
                    automation_id: Some(request.automation.id),
                    automation_run_id: Some(request.run_id),
                })
                .await
            {
                Ok(record) => record,
                Err(err) => {
                    return PipelineTaskOutcome {
                        chat_id: None,
                        status: BotPipelineTaskStatus::Failed,
                        assistant_text: String::new(),
                        error_text: Some(format!("Failed to create worker chat: {err}")),
                    };
                }
            };

            let chat_id = record.chat_id;

            // Subscribe before prompt submission so fast turns cannot settle before our listener attaches.
            let mut host_events_rx = self.chat_runtime.subscribe_host_events();

            let active = match self
                .bot_service
                .wake_and_submit_prompt(
                    &chat_id,
                    None,
                    request.prompt,
                    Some(request.correlation_id.clone()),
                )
                .await
            {
                Ok(active) => active,
                Err(err) => {
                    return PipelineTaskOutcome {
                        chat_id: Some(chat_id),
                        status: BotPipelineTaskStatus::Failed,
                        assistant_text: String::new(),
                        error_text: Some(format!("Failed to start worker turn: {err}")),
                    };
                }
            };

            let (status, assistant_text, error_text) = wait_for_correlated_turn(
                &active,
                &mut host_events_rx,
                &request.correlation_id,
                request.timeout_secs,
                &mut cancel_rx,
            )
            .await;

            PipelineTaskOutcome {
                chat_id: Some(chat_id),
                status,
                assistant_text,
                error_text,
            }
        })
    }

    fn run_llm_summary<'a>(
        &'a self,
        bot: &'a BotRecord,
        prompt: String,
        correlation_id: String,
        timeout_secs: u32,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> BoxFuture<'a, BotResult<(ChatId, String)>> {
        Box::pin(async move {
            if *cancel_rx.borrow() {
                return Err(BotError::InvalidInput("Summary cancelled".to_string()));
            }

            let home_chat_id = self.bot_service.ensure_home_chat(bot).await?;
            let mut host_events_rx = self.chat_runtime.subscribe_host_events();

            let active = self
                .bot_service
                .wake_and_submit_prompt(
                    &home_chat_id,
                    Some(bot),
                    prompt,
                    Some(correlation_id.clone()),
                )
                .await?;

            let (status, assistant_text, error_text) = wait_for_correlated_turn(
                &active,
                &mut host_events_rx,
                &correlation_id,
                timeout_secs,
                &mut cancel_rx,
            )
            .await;

            match status {
                BotPipelineTaskStatus::Succeeded => Ok((home_chat_id, assistant_text)),
                _ => Err(BotError::Internal(error_text.unwrap_or_else(|| {
                    format!("Summary turn ended with {status:?}")
                }))),
            }
        })
    }

    fn post_direct_summary<'a>(
        &'a self,
        bot: &'a BotRecord,
        text: String,
    ) -> BoxFuture<'a, BotResult<ChatId>> {
        Box::pin(async move {
            self.bot_service
                .post_direct_message_to_home_chat(bot, text)
                .await
        })
    }
}

/// Preview of a single target rendered during `dry_run_script` (zero LLM tokens).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptDryRunTargetPreview {
    pub target_id: String,
    pub target_name: String,
    pub provider_id: String,
    pub model_override: Option<String>,
    pub thought_level_override: Option<String>,
    pub rendered_prompt: String,
    pub unresolved_prompt_vars: Vec<String>,
    pub rendered_report_path: Option<String>,
    pub unresolved_report_vars: Vec<String>,
}

/// Preview of one script item rendered during `dry_run_script`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptDryRunItemPreview {
    pub item_key: String,
    pub label: Option<String>,
    pub targets: Vec<ScriptDryRunTargetPreview>,
}

/// Structured result returned by `AutomationSchedulerService::dry_run_script`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptDryRunResult {
    pub precheck: BotAutomationPrecheckResult,
    pub evaluation: ScriptEvaluation,
    pub effective_cwd: String,
    pub items: Vec<ScriptDryRunItemPreview>,
}

/// Renders a dry-run preview of all `(item, target)` prompts and report paths without spawning
/// any Harness session or creating database records.
pub fn preview_script_dry_run(
    automation: &BotAutomationRecord,
    precheck_result: BotAutomationPrecheckResult,
    evaluation: ScriptEvaluation,
    default_cwd: &Path,
) -> ScriptDryRunResult {
    let script_root = match &evaluation {
        ScriptEvaluation::Dispatch { root, .. } => root.as_deref(),
        _ => None,
    };

    let effective_cwd =
        resolve_effective_pipeline_cwd(automation.pipeline.as_ref(), script_root, default_cwd);
    let scratch_dir = default_scratch_dir_for_cwd(&effective_cwd);
    let mut previews = Vec::new();

    if let (Some(pipeline), ScriptEvaluation::Dispatch { root, items, .. }) =
        (automation.pipeline.as_ref(), &evaluation)
    {
        for item in items {
            let mut target_previews = Vec::with_capacity(pipeline.targets.len());

            for target in &pipeline.targets {
                let ctx = TemplateContext {
                    item: Some(item),
                    target: Some(target),
                    root: root.as_deref().or(Some(effective_cwd.as_str())),
                    cwd: Some(&effective_cwd),
                    scratch_dir: Some(&scratch_dir),
                    automation_id: Some(automation.id.as_str()),
                    automation_name: Some(automation.name.as_str()),
                    run_id: Some("dry-run"),
                    results_markdown: None,
                    script_errors: None,
                    summary_targets: HashMap::new(),
                };

                let prompt_out = render_template(&target.prompt_template, &ctx);

                let (rendered_report_path, unresolved_report_vars) =
                    match target.report_path_template.as_deref() {
                        Some(tmpl) => {
                            let out = render_template(tmpl, &ctx);
                            (Some(out.text), out.unresolved)
                        }
                        None => (None, Vec::new()),
                    };

                target_previews.push(ScriptDryRunTargetPreview {
                    target_id: target.id.clone(),
                    target_name: target.name.clone(),
                    provider_id: target.provider_id.as_str().to_string(),
                    model_override: target.model_override.clone(),
                    thought_level_override: target.thought_level_override.clone(),
                    rendered_prompt: prompt_out.text,
                    unresolved_prompt_vars: prompt_out.unresolved,
                    rendered_report_path,
                    unresolved_report_vars,
                });
            }

            previews.push(ScriptDryRunItemPreview {
                item_key: item.key.clone(),
                label: extract_item_label(item),
                targets: target_previews,
            });
        }
    }

    ScriptDryRunResult {
        precheck: precheck_result,
        evaluation,
        effective_cwd,
        items: previews,
    }
}

/// Progress updates sent from background pipeline tasks back to the single-owner `SchedulerActor`.
pub(crate) enum PipelineProgressEvent {
    ItemUpdated {
        run_id: BotAutomationRunId,
        item_index: usize,
        item_run: BotPipelineItemRun,
    },
    ItemFinished {
        run_id: BotAutomationRunId,
        automation_id: BotAutomationId,
        item_key: String,
        item_index: usize,
        item_run: BotPipelineItemRun,
    },
    RunFinished {
        run_id: BotAutomationRunId,
        automation_id: BotAutomationId,
        status: BotAutomationRunStatus,
        summary_text: Option<String>,
        error_text: Option<String>,
        chat_id: Option<ChatId>,
    },
}

/// Initial persisted `BotPipelineItemRun` records built before background execution begins.
pub(crate) fn build_initial_item_runs(
    items: &[BotScriptItem],
    pipeline: &BotAutomationPipeline,
) -> Vec<BotPipelineItemRun> {
    items
        .iter()
        .map(|item| BotPipelineItemRun {
            item_key: item.key.clone(),
            label: extract_item_label(item),
            status: BotPipelineItemStatus::Pending,
            tasks: pipeline
                .targets
                .iter()
                .map(|target| BotPipelineTaskRun {
                    target_id: target.id.clone(),
                    target_name: target.name.clone(),
                    provider_id: target.provider_id.clone(),
                    model_override: target.model_override.clone(),
                    thought_level_override: target.thought_level_override.clone(),
                    chat_id: None,
                    report_path: None,
                    status: BotPipelineTaskStatus::Pending,
                    summary_text: None,
                    error_text: None,
                    started_at_ms: None,
                    finished_at_ms: None,
                })
                .collect(),
            summary_chat_id: None,
            summary_text: None,
            error_text: None,
            started_at_ms: None,
            finished_at_ms: None,
        })
        .collect()
}

/// Execution bundle passed to `execute_pipeline_run`.
pub(crate) struct PipelineRunContext {
    pub bot: BotRecord,
    pub automation: BotAutomationRecord,
    pub pipeline: BotAutomationPipeline,
    pub run_id: BotAutomationRunId,
    pub script_root: Option<String>,
    pub items: Vec<BotScriptItem>,
    pub script_errors: Vec<String>,
    pub default_cwd: PathBuf,
    pub semaphore: Arc<Semaphore>,
    pub executor: Arc<dyn AutomationPipelineExecutor>,
    pub clock: Arc<dyn SchedulerClock>,
    pub cancel_rx: watch::Receiver<bool>,
    pub progress_tx: mpsc::UnboundedSender<PipelineProgressEvent>,
}

/// Runs all claimed items through the automation's semaphore, Fan-out target sessions,
/// bounded report file reading, and Fan-in summary delivery, reporting incremental progress
/// over `progress_tx`.
pub(crate) async fn execute_pipeline_run(ctx: PipelineRunContext) {
    let effective_cwd = resolve_effective_pipeline_cwd(
        Some(&ctx.pipeline),
        ctx.script_root.as_deref(),
        &ctx.default_cwd,
    );
    let scratch_dir = default_scratch_dir_for_cwd(&effective_cwd);
    let item_count = ctx.items.len();
    let mut item_join_set = JoinSet::new();

    for (item_index, item) in ctx.items.into_iter().enumerate() {
        let bot = ctx.bot.clone();
        let automation = ctx.automation.clone();
        let pipeline = ctx.pipeline.clone();
        let run_id = ctx.run_id.clone();
        let script_root = ctx.script_root.clone();
        let script_errors = ctx.script_errors.clone();
        let effective_cwd = effective_cwd.clone();
        let scratch_dir = scratch_dir.clone();
        let semaphore = Arc::clone(&ctx.semaphore);
        let executor = Arc::clone(&ctx.executor);
        let clock = Arc::clone(&ctx.clock);
        let cancel_rx = ctx.cancel_rx.clone();
        let progress_tx = ctx.progress_tx.clone();

        item_join_set.spawn(async move {
            let item_run = execute_single_item(SingleItemExecution {
                bot,
                automation,
                pipeline,
                run_id,
                item_index,
                item,
                script_root,
                script_errors,
                effective_cwd,
                scratch_dir,
                semaphore,
                executor,
                clock,
                cancel_rx,
                progress_tx,
            })
            .await;

            (item_index, item_run)
        });
    }

    let mut finished_items: Vec<Option<BotPipelineItemRun>> = vec![None; item_count];

    while let Some(joined) = item_join_set.join_next().await {
        match joined {
            Ok((idx, item_run)) if idx < finished_items.len() => {
                finished_items[idx] = Some(item_run);
            }
            Ok(_) => {}
            Err(err) => {
                warn!(run_id = ctx.run_id.as_str(), %err, "pipeline item task panicked");
            }
        }
    }

    let completed: Vec<BotPipelineItemRun> = finished_items.into_iter().flatten().collect();
    let cancelled = *ctx.cancel_rx.borrow();

    let (status, summary_text, error_text, chat_id) =
        aggregate_run_outcome(&completed, &ctx.script_errors, cancelled);

    let _ = ctx.progress_tx.send(PipelineProgressEvent::RunFinished {
        run_id: ctx.run_id,
        automation_id: ctx.automation.id,
        status,
        summary_text,
        error_text,
        chat_id,
    });
}

struct SingleItemExecution {
    bot: BotRecord,
    automation: BotAutomationRecord,
    pipeline: BotAutomationPipeline,
    run_id: BotAutomationRunId,
    item_index: usize,
    item: BotScriptItem,
    script_root: Option<String>,
    script_errors: Vec<String>,
    effective_cwd: String,
    scratch_dir: String,
    semaphore: Arc<Semaphore>,
    executor: Arc<dyn AutomationPipelineExecutor>,
    clock: Arc<dyn SchedulerClock>,
    cancel_rx: watch::Receiver<bool>,
    progress_tx: mpsc::UnboundedSender<PipelineProgressEvent>,
}

async fn execute_single_item(mut exec: SingleItemExecution) -> BotPipelineItemRun {
    let mut item_run = build_initial_item_runs(slice::from_ref(&exec.item), &exec.pipeline)
        .into_iter()
        .next()
        .expect("single item produces one item run");

    let permit = tokio::select! {
        acquired = Arc::clone(&exec.semaphore).acquire_owned() => acquired.ok(),
        () = wait_until_cancelled(&mut exec.cancel_rx) => None,
    };

    let Some(_permit) = permit else {
        let now = exec.clock.now_ms();
        item_run.status = BotPipelineItemStatus::Cancelled;
        item_run.error_text = Some("Cancelled while waiting for concurrency slot".to_string());
        item_run.finished_at_ms = Some(now);

        for task in &mut item_run.tasks {
            task.status = BotPipelineTaskStatus::Cancelled;
            task.finished_at_ms = Some(now);
        }

        let _ = exec.progress_tx.send(PipelineProgressEvent::ItemFinished {
            run_id: exec.run_id,
            automation_id: exec.automation.id,
            item_key: exec.item.key,
            item_index: exec.item_index,
            item_run: item_run.clone(),
        });

        return item_run;
    };

    let item_started = exec.clock.now_ms();
    item_run.status = BotPipelineItemStatus::Running;
    item_run.started_at_ms = Some(item_started);

    let effective_cwd_path = expand_leading_tilde(&exec.effective_cwd);
    let mut target_join_set = JoinSet::new();
    let mut rendered_report_paths: Vec<Option<PathBuf>> = vec![None; exec.pipeline.targets.len()];

    for (target_idx, target) in exec.pipeline.targets.iter().enumerate() {
        let tmpl_ctx = TemplateContext {
            item: Some(&exec.item),
            target: Some(target),
            root: exec
                .script_root
                .as_deref()
                .or(Some(exec.effective_cwd.as_str())),
            cwd: Some(&exec.effective_cwd),
            scratch_dir: Some(&exec.scratch_dir),
            automation_id: Some(exec.automation.id.as_str()),
            automation_name: Some(exec.automation.name.as_str()),
            run_id: Some(exec.run_id.as_str()),
            results_markdown: None,
            script_errors: None,
            summary_targets: HashMap::new(),
        };

        let prompt_rendered = render_template(&target.prompt_template, &tmpl_ctx).text;

        if let Some(report_tmpl) = target.report_path_template.as_deref() {
            match render_template_strict(report_tmpl, &tmpl_ctx) {
                Ok(rendered_str) if !rendered_str.trim().is_empty() => {
                    let resolved_path = resolve_report_path(&rendered_str, &effective_cwd_path);
                    item_run.tasks[target_idx].report_path = Some(rendered_str);
                    rendered_report_paths[target_idx] = Some(resolved_path);
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(
                        run_id = exec.run_id.as_str(),
                        target_id = target.id.as_str(),
                        %err,
                        "failed to render report_path_template; will fall back to assistant reply"
                    );
                }
            }
        }

        item_run.tasks[target_idx].status = BotPipelineTaskStatus::Running;
        item_run.tasks[target_idx].started_at_ms = Some(item_started);

        let correlation_id =
            pipeline_target_correlation_id(&exec.run_id, exec.item_index, &target.id);
        let executor = Arc::clone(&exec.executor);
        let cancel_rx = exec.cancel_rx.clone();
        let clock = Arc::clone(&exec.clock);

        let req = PipelineTargetExecutionRequest {
            bot: exec.bot.clone(),
            automation: exec.automation.clone(),
            run_id: exec.run_id.clone(),
            item_key: exec.item.key.clone(),
            target: target.clone(),
            workspace_id_override: exec.pipeline.workspace_id.clone(),
            cwd: exec.effective_cwd.clone(),
            prompt: prompt_rendered,
            correlation_id,
            timeout_secs: exec.pipeline.task_timeout_secs,
        };

        target_join_set.spawn(async move {
            let outcome = executor.execute_target(req, cancel_rx).await;
            let finished_at = clock.now_ms();
            (target_idx, outcome, finished_at)
        });
    }

    let _ = exec.progress_tx.send(PipelineProgressEvent::ItemUpdated {
        run_id: exec.run_id.clone(),
        item_index: exec.item_index,
        item_run: item_run.clone(),
    });

    let mut assistant_replies: Vec<String> = vec![String::new(); exec.pipeline.targets.len()];

    while let Some(joined) = target_join_set.join_next().await {
        match joined {
            Ok((target_idx, outcome, finished_at)) if target_idx < item_run.tasks.len() => {
                let task = &mut item_run.tasks[target_idx];
                task.chat_id = outcome.chat_id;
                task.status = outcome.status;
                task.error_text = outcome.error_text;
                task.finished_at_ms = Some(finished_at);

                let trimmed_reply = outcome.assistant_text.trim();

                if !trimmed_reply.is_empty() {
                    task.summary_text = Some(truncate_chars_ascii_ellipsis(
                        trimmed_reply,
                        MAX_PIPELINE_SUMMARY_CHARS,
                    ));
                    assistant_replies[target_idx] = trimmed_reply.to_string();
                }

                let _ = exec.progress_tx.send(PipelineProgressEvent::ItemUpdated {
                    run_id: exec.run_id.clone(),
                    item_index: exec.item_index,
                    item_run: item_run.clone(),
                });
            }
            Ok(_) => {}
            Err(err) => {
                warn!(run_id = exec.run_id.as_str(), %err, "pipeline target task panicked");
            }
        }
    }

    // Read optional report files asynchronously (bounded) and fall back to assistant replies.
    let mut target_reports: Vec<String> = Vec::with_capacity(item_run.tasks.len());

    for (idx, task) in item_run.tasks.iter_mut().enumerate() {
        let from_file = match rendered_report_paths.get(idx).and_then(Option::as_deref) {
            Some(path) => read_report_file_bounded(path, MAX_PIPELINE_REPORT_READ_BYTES).await,
            None => None,
        };

        let effective_report = from_file.unwrap_or_else(|| {
            if !assistant_replies[idx].is_empty() {
                assistant_replies[idx].clone()
            } else if let Some(err) = task.error_text.as_deref() {
                format!("[{}] {err}", task.status.as_str())
            } else {
                format!("[{}]", task.status.as_str())
            }
        });

        if task.summary_text.is_none() && !effective_report.is_empty() {
            task.summary_text = Some(truncate_chars_ascii_ellipsis(
                &effective_report,
                MAX_PIPELINE_SUMMARY_CHARS,
            ));
        }

        target_reports.push(effective_report);
    }

    let final_item_status = classify_item_status(&item_run.tasks, *exec.cancel_rx.borrow());

    if final_item_status != BotPipelineItemStatus::Cancelled
        && exec.pipeline.summary.mode != BotSummaryMode::None
    {
        item_run.status = BotPipelineItemStatus::Summarizing;

        let _ = exec.progress_tx.send(PipelineProgressEvent::ItemUpdated {
            run_id: exec.run_id.clone(),
            item_index: exec.item_index,
            item_run: item_run.clone(),
        });

        deliver_item_summary(&exec, &mut item_run, &target_reports).await;
    }

    item_run.status = final_item_status;

    if item_run.summary_text.is_none() {
        item_run.summary_text = Some(format_compact_item_status(&item_run));
    }

    if final_item_status == BotPipelineItemStatus::Failed && item_run.error_text.is_none() {
        item_run.error_text = item_run
            .tasks
            .iter()
            .find_map(|task| task.error_text.clone())
            .or_else(|| Some("All pipeline targets failed".to_string()));
    }

    item_run.finished_at_ms = Some(exec.clock.now_ms());

    let _ = exec.progress_tx.send(PipelineProgressEvent::ItemFinished {
        run_id: exec.run_id,
        automation_id: exec.automation.id,
        item_key: exec.item.key,
        item_index: exec.item_index,
        item_run: item_run.clone(),
    });

    item_run
}

async fn deliver_item_summary(
    exec: &SingleItemExecution,
    item_run: &mut BotPipelineItemRun,
    target_reports: &[String],
) {
    let results_markdown = build_results_markdown(&exec.item, &item_run.tasks, target_reports);

    let script_errors_text = if exec.script_errors.is_empty() {
        String::new()
    } else {
        exec.script_errors.join("\n")
    };

    let mut summary_targets = HashMap::with_capacity(item_run.tasks.len());

    for (idx, task) in item_run.tasks.iter().enumerate() {
        summary_targets.insert(
            task.target_id.clone(),
            SummaryTargetValues {
                target_id: &task.target_id,
                target_name: &task.target_name,
                status: task.status.as_str(),
                report_path: task.report_path.as_deref(),
                report: target_reports
                    .get(idx)
                    .map(String::as_str)
                    .unwrap_or_default(),
            },
        );
    }

    let tmpl_ctx = TemplateContext {
        item: Some(&exec.item),
        target: None,
        root: exec
            .script_root
            .as_deref()
            .or(Some(exec.effective_cwd.as_str())),
        cwd: Some(&exec.effective_cwd),
        scratch_dir: Some(&exec.scratch_dir),
        automation_id: Some(exec.automation.id.as_str()),
        automation_name: Some(exec.automation.name.as_str()),
        run_id: Some(exec.run_id.as_str()),
        results_markdown: Some(&results_markdown),
        script_errors: Some(&script_errors_text),
        summary_targets,
    };

    match exec.pipeline.summary.mode {
        BotSummaryMode::None => {}
        BotSummaryMode::DirectToHomeChat => {
            let body = if exec.pipeline.summary.prompt_template.trim().is_empty() {
                results_markdown
            } else {
                render_template(&exec.pipeline.summary.prompt_template, &tmpl_ctx).text
            };

            match exec
                .executor
                .post_direct_summary(&exec.bot, body.clone())
                .await
            {
                Ok(chat_id) => {
                    item_run.summary_chat_id = Some(chat_id);
                    item_run.summary_text = Some(truncate_chars_ascii_ellipsis(
                        body.trim(),
                        MAX_PIPELINE_SUMMARY_CHARS,
                    ));
                }
                Err(err) => {
                    item_run.error_text = Some(format!("Failed to post direct summary: {err}"));
                }
            }
        }
        BotSummaryMode::LlmToHomeChat => {
            let prompt = if exec.pipeline.summary.prompt_template.trim().is_empty() {
                build_default_llm_summary_prompt(
                    &exec.automation.name,
                    &exec.item.key,
                    &results_markdown,
                    &script_errors_text,
                )
            } else {
                render_template(&exec.pipeline.summary.prompt_template, &tmpl_ctx).text
            };

            let correlation_id = pipeline_summary_correlation_id(&exec.run_id, exec.item_index);

            match exec
                .executor
                .run_llm_summary(
                    &exec.bot,
                    prompt,
                    correlation_id,
                    DEFAULT_SUMMARY_TURN_TIMEOUT_SECS,
                    exec.cancel_rx.clone(),
                )
                .await
            {
                Ok((chat_id, reply_text)) => {
                    item_run.summary_chat_id = Some(chat_id);
                    let trimmed = reply_text.trim();

                    if !trimmed.is_empty() {
                        item_run.summary_text = Some(truncate_chars_ascii_ellipsis(
                            trimmed,
                            MAX_PIPELINE_SUMMARY_CHARS,
                        ));
                    }
                }
                Err(err) => {
                    warn!(
                        run_id = exec.run_id.as_str(),
                        item_key = exec.item.key.as_str(),
                        %err,
                        "LLM summary failed; posting direct summary fallback to Home Chat"
                    );

                    let fallback = format!("{results_markdown}\n\n_(LLM summary fallback: {err})_");

                    if let Ok(chat_id) =
                        exec.executor.post_direct_summary(&exec.bot, fallback).await
                    {
                        item_run.summary_chat_id = Some(chat_id);
                    }

                    item_run.error_text = Some(format!("LLM summary failed: {err}"));
                }
            }
        }
    }
}

/// Builds a structured Markdown overview combining every target's status and report text.
pub fn build_results_markdown(
    item: &BotScriptItem,
    tasks: &[BotPipelineTaskRun],
    target_reports: &[String],
) -> String {
    let mut sections = vec![format!("### Pipeline Item `{}`", item.key)];

    if let Some(label) = extract_item_label(item) {
        sections.push(format!("Subject: {label}"));
    }

    for (idx, task) in tasks.iter().enumerate() {
        let mut header = format!(
            "#### {} (`{}` - {})",
            task.target_name,
            task.target_id,
            task.status.as_str()
        );

        if let Some(path) = task.report_path.as_deref() {
            header.push_str(&format!("\nReport: `{path}`"));
        }

        let body = target_reports
            .get(idx)
            .map(|text| text.trim())
            .filter(|text| !text.is_empty())
            .unwrap_or("(no output)");

        sections.push(format!("{header}\n\n{body}"));
    }

    sections.join("\n\n")
}

/// Reads up to `max_bytes` from a target's report file asynchronously on Tokio, appending a
/// truncation marker when the file exceeds `max_bytes`. Returns `None` if missing or empty.
pub async fn read_report_file_bounded(path: &Path, max_bytes: usize) -> Option<String> {
    let file = File::open(path).await.ok()?;
    let mut buf = Vec::new();
    let mut reader = file.take((max_bytes + 1) as u64);
    reader.read_to_end(&mut buf).await.ok()?;

    let truncated = buf.len() > max_bytes;

    if truncated {
        buf.truncate(max_bytes);
    }

    let text = String::from_utf8_lossy(&buf);
    let trimmed = text.trim();

    if trimmed.is_empty() {
        return None;
    }

    if truncated {
        Some(format!("{trimmed}\n...[truncated]"))
    } else {
        Some(trimmed.to_string())
    }
}

/// Resolves the effective worker working directory for a pipeline run.
pub fn resolve_effective_pipeline_cwd(
    pipeline: Option<&BotAutomationPipeline>,
    script_root: Option<&str>,
    default_cwd: &Path,
) -> String {
    if let Some(cwd) = pipeline.and_then(|pipe| trim_non_empty(pipe.cwd.clone())) {
        return cwd;
    }

    if let Some(root) = script_root.and_then(|raw| trim_non_empty(Some(raw.to_string()))) {
        return root;
    }

    default_cwd.to_string_lossy().into_owned()
}

/// Formats a deduplicated alert message posted to the Bot Home Chat when a trigger script fails.
pub fn format_script_error_alert(
    automation_name: &str,
    message: &str,
    script_errors: &[String],
) -> String {
    let mut lines = vec![format!(
        "[Automation Script Alert: {}]",
        automation_name.trim()
    )];

    if !message.trim().is_empty() {
        lines.push(message.trim().to_string());
    }

    for entry in script_errors.iter().take(5) {
        if entry.trim() != message.trim() {
            lines.push(format!("- {}", entry.trim()));
        }
    }

    if script_errors.len() > 5 {
        lines.push(format!("- ... (+{} more)", script_errors.len() - 5));
    }

    lines.join("\n")
}

fn build_default_llm_summary_prompt(
    automation_name: &str,
    item_key: &str,
    results_markdown: &str,
    script_errors: &str,
) -> String {
    let mut parts = vec![
        format!("[Automation Pipeline Summary: {automation_name}]"),
        format!(
            "All configured Harness workers have finished processing `{item_key}`. \
             Write a concise, clear summary in this conversation highlighting each Harness's \
             conclusion and noting any failed or timed-out targets."
        ),
        results_markdown.to_string(),
    ];

    if !script_errors.trim().is_empty() {
        parts.push(format!("[Script Warnings]\n{}", script_errors.trim()));
    }

    parts.join("\n\n")
}

fn classify_item_status(
    tasks: &[BotPipelineTaskRun],
    run_cancelled: bool,
) -> BotPipelineItemStatus {
    let succeeded = tasks
        .iter()
        .filter(|task| task.status == BotPipelineTaskStatus::Succeeded)
        .count();

    if run_cancelled && succeeded == 0 {
        return BotPipelineItemStatus::Cancelled;
    }

    if !tasks.is_empty() && succeeded == tasks.len() {
        BotPipelineItemStatus::Succeeded
    } else if succeeded > 0 {
        BotPipelineItemStatus::PartialSucceeded
    } else if tasks
        .iter()
        .all(|task| task.status == BotPipelineTaskStatus::Cancelled)
    {
        BotPipelineItemStatus::Cancelled
    } else {
        BotPipelineItemStatus::Failed
    }
}

fn aggregate_run_outcome(
    items: &[BotPipelineItemRun],
    script_errors: &[String],
    run_cancelled: bool,
) -> (
    BotAutomationRunStatus,
    Option<String>,
    Option<String>,
    Option<ChatId>,
) {
    let succeeded = items
        .iter()
        .filter(|item| item.status == BotPipelineItemStatus::Succeeded)
        .count();
    let partial = items
        .iter()
        .filter(|item| item.status == BotPipelineItemStatus::PartialSucceeded)
        .count();

    let failed = items
        .iter()
        .filter(|item| item.status == BotPipelineItemStatus::Failed)
        .count();
    let cancelled = items
        .iter()
        .filter(|item| item.status == BotPipelineItemStatus::Cancelled)
        .count();

    let status = if run_cancelled && succeeded == 0 && partial == 0 {
        BotAutomationRunStatus::Cancelled
    } else if !items.is_empty() && succeeded == items.len() && script_errors.is_empty() {
        BotAutomationRunStatus::Succeeded
    } else if succeeded > 0 || partial > 0 {
        BotAutomationRunStatus::PartialSucceeded
    } else if cancelled == items.len() && !items.is_empty() {
        BotAutomationRunStatus::Cancelled
    } else {
        BotAutomationRunStatus::Failed
    };

    let summary_text = if items.len() == 1 {
        items[0]
            .summary_text
            .clone()
            .or_else(|| Some(format_compact_item_status(&items[0])))
    } else {
        let mut counts = vec![format!("{} item(s)", items.len())];

        if succeeded > 0 {
            counts.push(format!("{succeeded} succeeded"));
        }

        if partial > 0 {
            counts.push(format!("{partial} partial"));
        }

        if failed > 0 {
            counts.push(format!("{failed} failed"));
        }

        if cancelled > 0 {
            counts.push(format!("{cancelled} cancelled"));
        }

        Some(counts.join(", "))
    };

    let error_text = match status {
        BotAutomationRunStatus::Failed => items
            .iter()
            .find_map(|item| item.error_text.clone())
            .or_else(|| script_errors.first().cloned())
            .or_else(|| Some("Pipeline execution failed".to_string())),
        BotAutomationRunStatus::PartialSucceeded => items
            .iter()
            .find_map(|item| item.error_text.clone())
            .or_else(|| script_errors.first().cloned()),
        _ => None,
    };

    let chat_id = items.iter().find_map(|item| item.summary_chat_id.clone());

    (status, summary_text, error_text, chat_id)
}

fn format_compact_item_status(item: &BotPipelineItemRun) -> String {
    let parts: Vec<String> = item
        .tasks
        .iter()
        .map(|task| format!("{}: {}", task.target_name, task.status.as_str()))
        .collect();

    format!("{} ({})", item.item_key, parts.join(", "))
}

fn extract_item_label(item: &BotScriptItem) -> Option<String> {
    extract_str_ref_any(&item.fields, &["subject", "title", "label", "name"])
        .map(|text| truncate_chars_ascii_ellipsis(text, 120))
}

async fn wait_for_correlated_turn(
    active: &ActiveChat,
    host_events_rx: &mut broadcast::Receiver<HostEvent>,
    correlation_id: &str,
    timeout_secs: u32,
    cancel_rx: &mut watch::Receiver<bool>,
) -> (BotPipelineTaskStatus, String, Option<String>) {
    if *cancel_rx.borrow() {
        let _ = active.cancel_turn().await;

        return (
            BotPipelineTaskStatus::Cancelled,
            String::new(),
            Some("Cancelled".to_string()),
        );
    }

    let deadline = sleep(Duration::from_secs(u64::from(timeout_secs)));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            () = &mut deadline => {
                let _ = active.cancel_turn().await;
                return (
                    BotPipelineTaskStatus::TimedOut,
                    String::new(),
                    Some(format!("Timed out after {timeout_secs}s")),
                );
            }

            () = wait_until_cancelled(cancel_rx) => {
                let _ = active.cancel_turn().await;
                return (
                    BotPipelineTaskStatus::Cancelled,
                    String::new(),
                    Some("Cancelled".to_string()),
                );
            }
            event = host_events_rx.recv() => match event {
                Ok(HostEvent::TurnSettled {
                    outcome,
                    assistant_text,
                    correlation_id: Some(cid),
                    ..
                }) if cid == correlation_id => {
                    return match outcome {
                        TurnOutcome::Completed => {
                            (BotPipelineTaskStatus::Succeeded, assistant_text, None)
                        }
                        TurnOutcome::Cancelled => (
                            BotPipelineTaskStatus::Cancelled,
                            assistant_text,
                            Some("Turn cancelled".to_string()),
                        ),
                        TurnOutcome::Error => (
                            BotPipelineTaskStatus::Failed,
                            assistant_text,
                            Some("Turn failed".to_string()),
                        ),
                    };
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, correlation_id, "pipeline listener lagged behind host events");

                    if !active.phase().is_working() {
                        let preview = active
                            .latest_assistant_preview()
                            .map(|text| text.to_string())
                            .unwrap_or_default();

                        return (BotPipelineTaskStatus::Succeeded, preview, None);
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return (
                        BotPipelineTaskStatus::Failed,
                        String::new(),
                        Some("Host event bus closed".to_string()),
                    );
                }
            },
        }
    }
}

async fn wait_until_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }

    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }

    // If the sender is dropped without cancelling, keep pending so normal execution finishes.
    pending::<()>().await;
}
