//! Single-owner Tokio automation scheduler actor (`AutomationSchedulerService`) supporting 60s
//! ticks, reactive schedule wakeups, decoupled script-polling vs. Fan-out item-execution lanes,
//! per-item deduplication and concurrency limits, restart grace catch-up, manual `RunNow`,
//! `CancelRun`, `DryRunScript`, and `HostEvent::TurnSettled` run completion tracking.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::FieldUpdate;
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_base::id::{BotAutomationId, BotAutomationRunId, BotId, ChatId};
use nmd_base::time::now_ms;
use nmd_chat::ChatRuntime;
use nmd_chat::agent_client::BoxFuture;
use nmd_chat::host_events::HostEvent;
use nmd_protocol::bot::{
    BotAutomationPipeline, BotAutomationPrecheck, BotAutomationPrecheckResult, BotAutomationRecord,
    BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationRunUpdate, BotAutomationSchedule,
    BotAutomationTargetMode, BotAutomationTriggerType, BotAutomationUpdate, BotAutomationsSnapshot,
    BotPipelineItemRun, BotPipelineItemStatus, BotPipelineTaskStatus, BotRecord, BotScriptItem,
    BotScriptMode, BotSessionMode, DEFAULT_BOT_MISSED_RUN_GRACE_MS,
};
use nmd_protocol::chat::TurnOutcome;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::{DEFAULT_BOT_AUTOMATION_RUNS_RETENTION, Database};
use serde_json::Map;
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};
use tokio::time::{MissedTickBehavior, interval};
use tracing::warn;
use uuid::Uuid;

use crate::error::{BotError, BotResult};
use crate::pipeline::{
    AutomationPipelineExecutor, ChatRuntimePipelineExecutor, PipelineProgressEvent,
    PipelineRunContext, ScriptDryRunResult, build_initial_item_runs, execute_pipeline_run,
    format_script_error_alert, preview_script_dry_run,
};
use crate::precheck::{ScriptEvaluation, evaluate_script_outcome, precheck_passed, run_precheck};
use crate::schedule::compute_next_run_at_ms;
use crate::service::{
    BackgroundActorSlot, BotRuntimeService, CreateBotChatRequest, require_automation, require_bot,
    send_actor_request, shutdown_actor,
};

/// Default scheduler evaluation period (60 seconds).
pub const DEFAULT_SCHEDULER_TICK_INTERVAL: Duration = Duration::from_secs(60);

/// Deduplication cooldown for identical script-error alerts posted to a Bot's Home Chat (1 hour).
pub const SCRIPT_ERROR_ALERT_COOLDOWN_MS: u64 = 60 * 60 * 1000;

const MAX_RUN_SUMMARY_CHARS: usize = 400;

/// Clock abstraction allowing deterministic testing of due checks and catch-up grace windows.
pub trait SchedulerClock: Send + Sync + 'static {
    fn now_ms(&self) -> u64;
}

/// Wall-clock implementation backed by `nmd_base::time::now_ms`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSchedulerClock;

impl SchedulerClock for SystemSchedulerClock {
    fn now_ms(&self) -> u64 {
        now_ms()
    }
}

/// Pluggable shell precheck runner (defaults to `crate::precheck::run_precheck`).
pub trait AutomationPrecheckRunner: Send + Sync + 'static {
    fn run<'a>(
        &'a self,
        precheck: &'a BotAutomationPrecheck,
        cwd: &'a Path,
    ) -> BoxFuture<'a, BotAutomationPrecheckResult>;
}

/// Default precheck runner spawning an isolated OS subprocess.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessPrecheckRunner;

impl AutomationPrecheckRunner for ProcessPrecheckRunner {
    fn run<'a>(
        &'a self,
        precheck: &'a BotAutomationPrecheck,
        cwd: &'a Path,
    ) -> BoxFuture<'a, BotAutomationPrecheckResult> {
        Box::pin(run_precheck(precheck, cwd))
    }
}

/// Builds the unique turn correlation token attached to an automation run's prompt submission
/// and matched on `HostEvent::TurnSettled`.
pub fn automation_run_correlation_id(run_id: &BotAutomationRunId) -> String {
    format!("bot-automation-run:{}", run_id.as_str())
}

/// Pluggable automation turn dispatcher launching or resuming the target Bot chat and submitting
/// the automation prompt.
pub trait AutomationRunDispatcher: Send + Sync + 'static {
    fn dispatch<'a>(
        &'a self,
        bot: &'a BotRecord,
        automation: &'a BotAutomationRecord,
        run: &'a BotAutomationRunRecord,
        precheck: Option<&'a BotAutomationPrecheckResult>,
        correlation_id: &'a str,
    ) -> BoxFuture<'a, BotResult<ChatId>>;
}

/// Default dispatcher backed by `BotRuntimeService`.
pub struct ChatRuntimeAutomationDispatcher {
    db: Database,
    bot_service: BotRuntimeService,
}

impl ChatRuntimeAutomationDispatcher {
    pub fn new(
        db: Database,
        _chat_runtime: Arc<ChatRuntime>,
        bot_service: BotRuntimeService,
    ) -> Self {
        Self { db, bot_service }
    }

    async fn require_bot_provider(&self, bot: &BotRecord) -> BotResult<ProviderConfig> {
        let provider_id = bot.provider_id.clone();

        self.db
            .read(move |db| db.get_provider(&provider_id))
            .await?
            .ok_or_else(|| {
                BotError::NotFound(format!(
                    "Provider `{}` not found for bot `{}`",
                    bot.provider_id.as_str(),
                    bot.name
                ))
            })
    }

    async fn resolve_target_chat(
        &self,
        bot: &BotRecord,
        automation: &BotAutomationRecord,
        run: &BotAutomationRunRecord,
    ) -> BotResult<ChatId> {
        match &automation.target_mode {
            BotAutomationTargetMode::NewChat => {
                let provider = self.require_bot_provider(bot).await?;

                let record = self
                    .bot_service
                    .create_bot_chat(CreateBotChatRequest {
                        bot: bot.clone(),
                        provider,
                        title: Some(automation.name.clone()),
                        set_as_home_chat: false,
                        mode: BotSessionMode::Normal,
                        is_worker_session: false,
                        workspace_id_override: None,
                        cwd_override: None,
                        model_override: None,
                        thought_level_override: None,
                        permission_mode: None,
                        automation_id: Some(automation.id.clone()),
                        automation_run_id: Some(run.id.clone()),
                    })
                    .await?;

                Ok(record.chat_id)
            }
            BotAutomationTargetMode::HomeChat => match bot.home_chat_id.clone() {
                Some(chat_id) => Ok(chat_id),
                None => {
                    let provider = self.require_bot_provider(bot).await?;

                    let record = self
                        .bot_service
                        .create_bot_chat(CreateBotChatRequest {
                            bot: bot.clone(),
                            provider,
                            title: Some(bot.name.clone()),
                            set_as_home_chat: true,
                            mode: BotSessionMode::Normal,
                            is_worker_session: false,
                            workspace_id_override: None,
                            cwd_override: None,
                            model_override: None,
                            thought_level_override: None,
                            permission_mode: None,
                            automation_id: Some(automation.id.clone()),
                            automation_run_id: Some(run.id.clone()),
                        })
                        .await?;

                    Ok(record.chat_id)
                }
            },
            BotAutomationTargetMode::SpecificChat { chat_id } => Ok(chat_id.clone()),
        }
    }
}

impl AutomationRunDispatcher for ChatRuntimeAutomationDispatcher {
    fn dispatch<'a>(
        &'a self,
        bot: &'a BotRecord,
        automation: &'a BotAutomationRecord,
        run: &'a BotAutomationRunRecord,
        precheck: Option<&'a BotAutomationPrecheckResult>,
        correlation_id: &'a str,
    ) -> BoxFuture<'a, BotResult<ChatId>> {
        Box::pin(async move {
            let chat_id = self.resolve_target_chat(bot, automation, run).await?;
            let prompt_text = format_automation_prompt(automation, precheck);

            self.bot_service
                .wake_and_submit_prompt(
                    &chat_id,
                    Some(bot),
                    prompt_text,
                    Some(correlation_id.to_string()),
                )
                .await?;

            Ok(chat_id)
        })
    }
}

/// Configuration for starting `AutomationSchedulerService`.
pub struct AutomationSchedulerConfig {
    pub db: Database,
    pub chat_runtime: Arc<ChatRuntime>,
    pub bot_service: BotRuntimeService,
    pub tick_interval: Duration,
    pub clock: Option<Arc<dyn SchedulerClock>>,
    pub precheck_runner: Option<Arc<dyn AutomationPrecheckRunner>>,
    pub dispatcher: Option<Arc<dyn AutomationRunDispatcher>>,
    pub pipeline_executor: Option<Arc<dyn AutomationPipelineExecutor>>,
}

impl AutomationSchedulerConfig {
    pub fn new(
        db: Database,
        chat_runtime: Arc<ChatRuntime>,
        bot_service: BotRuntimeService,
    ) -> Self {
        Self {
            db,
            chat_runtime,
            bot_service,
            tick_interval: DEFAULT_SCHEDULER_TICK_INTERVAL,
            clock: None,
            precheck_runner: None,
            dispatcher: None,
            pipeline_executor: None,
        }
    }
}

enum SchedulerCommand {
    TickNow {
        reply: oneshot::Sender<BotResult<()>>,
    },
    RunNow {
        automation_id: BotAutomationId,
        bypass_script: Option<bool>,
        reply: oneshot::Sender<BotResult<BotAutomationRunRecord>>,
    },
    CancelRun {
        run_id: BotAutomationRunId,
        reply: oneshot::Sender<BotResult<bool>>,
    },
    DryRunScript {
        automation_id: BotAutomationId,
        reply: oneshot::Sender<BotResult<ScriptDryRunResult>>,
    },
    DryRunPrecheck {
        bot_id: BotId,
        precheck: BotAutomationPrecheck,
        pipeline: Option<BotAutomationPipeline>,
        reply: oneshot::Sender<BotResult<ScriptDryRunResult>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

struct WorkerOutcome {
    run_id: BotAutomationRunId,
    automation_id: BotAutomationId,
    correlation_id: String,
    precheck: Option<BotAutomationPrecheckResult>,
    result: WorkerResult,
}

struct InFlightAutomationRun {
    run_id: BotAutomationRunId,
    automation_id: BotAutomationId,
    chat_id: Option<ChatId>,
}

struct ActivePipelineRun {
    automation_id: BotAutomationId,
    item_keys: Vec<String>,
    item_runs: Vec<BotPipelineItemRun>,
    cancel_tx: watch::Sender<bool>,
}

enum WorkerResult {
    SkippedPrecheck,
    Dispatched(ChatId),
    Failed(String),
    PipelineScriptEvaluated {
        bot: Box<BotRecord>,
        automation: Box<BotAutomationRecord>,
        pipeline: Box<BotAutomationPipeline>,
        evaluation: ScriptEvaluation,
    },
}

/// Cloneable async handle to the single-owner Bot automation scheduler actor.
#[derive(Clone)]
pub struct AutomationSchedulerService {
    cmd_tx: mpsc::UnboundedSender<SchedulerCommand>,
    _task_slot: Arc<BackgroundActorSlot>,
}

impl AutomationSchedulerService {
    /// Starts the scheduler actor, runs startup recovery for interrupted and missed runs, and
    /// subscribes to `HostEvent::TurnSettled` and Bot automation snapshots.
    pub async fn start(config: AutomationSchedulerConfig) -> BotResult<Self> {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (worker_tx, worker_rx) = mpsc::unbounded_channel();
        let (progress_tx, progress_rx) = mpsc::unbounded_channel();

        let clock = config
            .clock
            .unwrap_or_else(|| Arc::new(SystemSchedulerClock));
        let precheck_runner = config
            .precheck_runner
            .unwrap_or_else(|| Arc::new(ProcessPrecheckRunner));

        let dispatcher = config.dispatcher.unwrap_or_else(|| {
            Arc::new(ChatRuntimeAutomationDispatcher::new(
                config.db.clone(),
                Arc::clone(&config.chat_runtime),
                config.bot_service.clone(),
            ))
        });

        let pipeline_executor = config.pipeline_executor.unwrap_or_else(|| {
            Arc::new(ChatRuntimePipelineExecutor::new(
                config.db.clone(),
                Arc::clone(&config.chat_runtime),
                config.bot_service.clone(),
            ))
        });

        let host_events_rx = config.chat_runtime.subscribe_host_events();
        let mut automations_rx = config.bot_service.subscribe_automations();
        let _ = automations_rx.borrow_and_update();

        let mut actor = SchedulerActor {
            db: config.db,
            bot_service: config.bot_service,
            clock,
            precheck_runner,
            dispatcher,
            pipeline_executor,
            worker_tx,
            progress_tx,
            active_script_lanes: HashSet::new(),
            in_flight_by_correlation: HashMap::new(),
            active_pipeline_runs: HashMap::new(),
            active_pipeline_items: HashSet::new(),
            pipeline_semaphores: HashMap::new(),
            last_script_error_alert: HashMap::new(),
            tick_interval: config.tick_interval.max(Duration::from_millis(50)),
        };
        actor.recover_on_start().await?;

        let handle = tokio::spawn(actor.run(
            cmd_rx,
            worker_rx,
            progress_rx,
            host_events_rx,
            automations_rx,
        ));

        Ok(Self {
            cmd_tx,
            _task_slot: BackgroundActorSlot::new(handle),
        })
    }

    /// Triggers an immediate due-automation scan (useful after creating/updating schedules or in tests).
    pub async fn tick_now(&self) -> BotResult<()> {
        send_actor_request(&self.cmd_tx, "Automation scheduler", |reply| {
            SchedulerCommand::TickNow { reply }
        })
        .await
    }

    /// Launches an immediate manual execution of `automation_id`.
    ///
    /// For classic single-prompt automations this bypasses prechecks so the owner can force
    /// execution. For Fan-out pipeline automations this executes the configured trigger script
    /// to obtain work items.
    pub async fn run_now(
        &self,
        automation_id: BotAutomationId,
    ) -> BotResult<BotAutomationRunRecord> {
        send_actor_request(&self.cmd_tx, "Automation scheduler", |reply| {
            SchedulerCommand::RunNow {
                automation_id,
                bypass_script: None,
                reply,
            }
        })
        .await
    }

    /// Launches an immediate manual execution with control over whether prechecks are bypassed.
    pub async fn run_now_with_options(
        &self,
        automation_id: BotAutomationId,
        bypass_script: bool,
    ) -> BotResult<BotAutomationRunRecord> {
        send_actor_request(&self.cmd_tx, "Automation scheduler", |reply| {
            SchedulerCommand::RunNow {
                automation_id,
                bypass_script: Some(bypass_script),
                reply,
            }
        })
        .await
    }

    /// Signals cancellation for an active pipeline or classic automation run.
    pub async fn cancel_run(&self, run_id: BotAutomationRunId) -> BotResult<bool> {
        send_actor_request(&self.cmd_tx, "Automation scheduler", |reply| {
            SchedulerCommand::CancelRun { run_id, reply }
        })
        .await
    }

    /// Runs an existing automation's trigger script once and previews rendered prompts and report
    /// paths without creating chats, persisting runs, or invoking any LLM.
    pub async fn dry_run_script(
        &self,
        automation_id: BotAutomationId,
    ) -> BotResult<ScriptDryRunResult> {
        send_actor_request(&self.cmd_tx, "Automation scheduler", |reply| {
            SchedulerCommand::DryRunScript {
                automation_id,
                reply,
            }
        })
        .await
    }

    /// Runs an unsaved trigger script configuration once for a Bot and previews rendered prompts
    /// and report paths without creating chats, persisting runs, or invoking any LLM.
    pub async fn dry_run_precheck(
        &self,
        bot_id: BotId,
        precheck: BotAutomationPrecheck,
        pipeline: Option<BotAutomationPipeline>,
    ) -> BotResult<ScriptDryRunResult> {
        send_actor_request(&self.cmd_tx, "Automation scheduler", |reply| {
            SchedulerCommand::DryRunPrecheck {
                bot_id,
                precheck,
                pipeline,
                reply,
            }
        })
        .await
    }

    pub async fn shutdown(&self) {
        shutdown_actor(&self.cmd_tx, &self._task_slot, |reply| {
            SchedulerCommand::Shutdown { reply }
        })
        .await;
    }
}

struct SchedulerActor {
    db: Database,
    bot_service: BotRuntimeService,
    clock: Arc<dyn SchedulerClock>,
    precheck_runner: Arc<dyn AutomationPrecheckRunner>,
    dispatcher: Arc<dyn AutomationRunDispatcher>,
    pipeline_executor: Arc<dyn AutomationPipelineExecutor>,
    worker_tx: mpsc::UnboundedSender<WorkerOutcome>,
    progress_tx: mpsc::UnboundedSender<PipelineProgressEvent>,
    active_script_lanes: HashSet<BotAutomationId>,
    in_flight_by_correlation: HashMap<String, InFlightAutomationRun>,
    active_pipeline_runs: HashMap<BotAutomationRunId, ActivePipelineRun>,
    active_pipeline_items: HashSet<(BotAutomationId, String)>,
    pipeline_semaphores: HashMap<BotAutomationId, (u32, Arc<Semaphore>)>,
    last_script_error_alert: HashMap<BotAutomationId, (String, u64)>,
    tick_interval: Duration,
}

impl SchedulerActor {
    async fn recover_on_start(&mut self) -> BotResult<()> {
        let now = self.clock.now_ms();

        // 1. Mark any leftover non-terminal runs (and nested pipeline items/tasks) from a
        // previous process lifetime as Failed.
        let stale_runs = self
            .db
            .read(|db| db.list_non_terminal_bot_automation_runs())
            .await?;

        for mut run in stale_runs {
            let item_runs_patch = if run.item_runs.is_empty() {
                None
            } else {
                for item in &mut run.item_runs {
                    if !item.status.is_terminal() {
                        item.status = BotPipelineItemStatus::Failed;
                        item.finished_at_ms = Some(now);

                        if item.error_text.is_none() {
                            item.error_text = Some("Interrupted by host restart".to_string());
                        }
                    }

                    for task in &mut item.tasks {
                        if !task.status.is_terminal() {
                            task.status = BotPipelineTaskStatus::Failed;
                            task.finished_at_ms = Some(now);

                            if task.error_text.is_none() {
                                task.error_text = Some("Interrupted by host restart".to_string());
                            }
                        }
                    }
                }

                Some(run.item_runs)
            };

            self.update_run(
                run.id,
                BotAutomationRunUpdate {
                    status: Some(BotAutomationRunStatus::Failed),
                    finished_at_ms: FieldUpdate::Set(now),
                    item_runs: item_runs_patch,
                    error_text: FieldUpdate::Set("Interrupted by host restart".to_string()),
                    ..BotAutomationRunUpdate::default()
                },
            )
            .await;
        }

        // 2. Evaluate overdue automations using catch-up grace window rules.
        self.evaluate_due(true).await
    }

    async fn run(
        mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<SchedulerCommand>,
        mut worker_rx: mpsc::UnboundedReceiver<WorkerOutcome>,
        mut progress_rx: mpsc::UnboundedReceiver<PipelineProgressEvent>,
        mut host_events_rx: broadcast::Receiver<HostEvent>,
        mut automations_rx: watch::Receiver<Arc<BotAutomationsSnapshot>>,
    ) {
        let mut ticker = interval(self.tick_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        // Consume the immediate first tick so startup recovery is not duplicated right away.
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(error) = self.evaluate_due(false).await {
                        warn!(%error, "automation scheduler tick failed");
                    }
                }

                Ok(()) = automations_rx.changed() => {
                    let now = self.clock.now_ms();

                    let has_due_unblocked = {
                        let snap = automations_rx.borrow_and_update();
                        snap.automations.iter().any(|auto| {
                            auto.enabled
                                && auto.next_run_at_ms.is_some_and(|next| next <= now)
                                && !self.active_script_lanes.contains(&auto.id)
                        })
                    };

                    if has_due_unblocked
                        && let Err(error) = self.evaluate_due(false).await
                    {
                        warn!(%error, "reactive automation due scan failed");
                    }
                }

                Some(cmd) = cmd_rx.recv() => match cmd {
                    SchedulerCommand::TickNow { reply } => {
                        let _ = reply.send(self.evaluate_due(false).await);
                    }
                    SchedulerCommand::RunNow {
                        automation_id,
                        bypass_script,
                        reply,
                    } => {
                        let _ = reply.send(self.handle_run_now(automation_id, bypass_script).await);
                    }
                    SchedulerCommand::CancelRun { run_id, reply } => {
                        let _ = reply.send(self.handle_cancel_run(run_id));
                    }
                    SchedulerCommand::DryRunScript {
                        automation_id,
                        reply,
                    } => {
                        self.handle_dry_run_script(automation_id, reply).await;
                    }
                    SchedulerCommand::DryRunPrecheck {
                        bot_id,
                        precheck,
                        pipeline,
                        reply,
                    } => {
                        self.handle_dry_run_precheck(bot_id, precheck, pipeline, reply).await;
                    }
                    SchedulerCommand::Shutdown { reply } => {
                        for active in self.active_pipeline_runs.values() {
                            let _ = active.cancel_tx.send_replace(true);
                        }
                        let _ = reply.send(());
                        break;
                    }
                },

                Some(outcome) = worker_rx.recv() => self.handle_worker_outcome(outcome).await,

                Some(event) = progress_rx.recv() => self.handle_pipeline_progress(event).await,

                event = host_events_rx.recv() => match event {
                    Ok(HostEvent::TurnSettled {
                        chat_id,
                        outcome,
                        assistant_text,
                        correlation_id,
                        ..
                    }) => {
                        self.handle_turn_settled(chat_id, outcome, assistant_text, correlation_id)
                            .await;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "automation scheduler lagged behind host event bus");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                else => break,
            }
        }
    }

    async fn evaluate_due(&mut self, is_startup_recovery: bool) -> BotResult<()> {
        let now = self.clock.now_ms();
        let due_list = self
            .db
            .read(move |db| db.list_due_bot_automations(now))
            .await?;

        for automation in due_list {
            if self.active_script_lanes.contains(&automation.id) {
                continue;
            }

            let due_at = automation.next_run_at_ms.unwrap_or(now);
            let bot_id = automation.bot_id.clone();

            let Some(bot) = self.db.read(move |db| db.get_bot(&bot_id)).await? else {
                continue;
            };

            let overdue_ms = now.saturating_sub(due_at);
            let is_catch_up = is_startup_recovery || overdue_ms > 60_000;

            let trigger_type = if is_catch_up {
                BotAutomationTriggerType::CatchUp
            } else {
                BotAutomationTriggerType::Scheduled
            };

            if bot.paused {
                // Keep automations completely silent while the Bot is paused: advance the next
                // due slot past `now` without touching `last_run_at_ms` or writing any run record.
                self.advance_schedule_while_paused(&automation, now).await?;
                continue;
            }

            // Advance `next_run_at_ms` strictly past `now` (or disable if one-shot) before
            // dispatching so restarts or slow turns never trigger duplicate bursts.
            self.advance_schedule_after_trigger(&automation, now)
                .await?;

            if is_catch_up && overdue_ms > automation.missed_run_grace_ms {
                let mut run = new_run_record(
                    &automation,
                    &bot,
                    BotAutomationTriggerType::CatchUp,
                    BotAutomationRunStatus::Failed,
                    due_at,
                    now,
                );
                run.finished_at_ms = Some(now);
                run.error_text = Some("Missed scheduled run beyond grace window".to_string());
                self.persist_new_run(run).await?;

                continue;
            }

            let _ = self
                .launch_run(bot, automation, trigger_type, due_at, now, true)
                .await?;
        }

        let _ = self.bot_service.refresh_snapshots().await;

        Ok(())
    }

    async fn handle_run_now(
        &mut self,
        automation_id: BotAutomationId,
        bypass_script: Option<bool>,
    ) -> BotResult<BotAutomationRunRecord> {
        if self.active_script_lanes.contains(&automation_id) {
            return Err(BotError::Conflict(format!(
                "Automation `{}` already has a run in progress",
                automation_id.as_str()
            )));
        }

        let automation = require_automation(&self.db, &automation_id).await?;
        let bot = require_bot(&self.db, &automation.bot_id).await?;

        let evaluate_precheck = match bypass_script {
            Some(bypass) => !bypass,
            None => automation.pipeline.is_some(),
        };

        if !evaluate_precheck
            && automation.pipeline.is_some()
            && automation
                .precheck
                .as_ref()
                .is_some_and(|pre| pre.mode == BotScriptMode::JsonFanOut)
        {
            return Err(BotError::InvalidInput(
                "Fan-out JSON pipeline requires running its trigger script".to_string(),
            ));
        }

        let now = self.clock.now_ms();

        self.update_automation(
            automation.id.clone(),
            BotAutomationUpdate {
                last_run_at_ms: FieldUpdate::Set(now),
                ..BotAutomationUpdate::default()
            },
            now,
        )
        .await?;

        let run = self
            .launch_run(
                bot,
                automation,
                BotAutomationTriggerType::Manual,
                now,
                now,
                evaluate_precheck,
            )
            .await?;

        let _ = self.bot_service.refresh_snapshots().await;

        Ok(run)
    }

    fn handle_cancel_run(&self, run_id: BotAutomationRunId) -> BotResult<bool> {
        if let Some(active) = self.active_pipeline_runs.get(&run_id) {
            let _ = active.cancel_tx.send_replace(true);
            return Ok(true);
        }

        if let Some(in_flight) = self
            .in_flight_by_correlation
            .values()
            .find(|entry| entry.run_id == run_id)
            && let Some(chat_id) = in_flight.chat_id.clone()
        {
            let bot_service = self.bot_service.clone();

            tokio::spawn(async move {
                bot_service.cancel_chat_turn(&chat_id).await;
            });

            return Ok(true);
        }

        Ok(false)
    }

    async fn handle_dry_run_script(
        &self,
        automation_id: BotAutomationId,
        reply: oneshot::Sender<BotResult<ScriptDryRunResult>>,
    ) {
        let automation = match require_automation(&self.db, &automation_id).await {
            Ok(auto) => auto,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let Some(precheck) = automation.precheck.clone() else {
            let _ = reply.send(Err(BotError::InvalidInput(
                "Automation has no trigger script configured".to_string(),
            )));
            return;
        };

        let bot = match require_bot(&self.db, &automation.bot_id).await {
            Ok(bot) => bot,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let home_dir = match self.bot_service.bot_home_dir(&bot.slug) {
            Ok(dir) => dir,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let precheck_runner = Arc::clone(&self.precheck_runner);

        tokio::spawn(async move {
            let result = precheck_runner.run(&precheck, &home_dir).await;
            let evaluation = evaluate_script_outcome(precheck.mode, &result);
            let preview = preview_script_dry_run(&automation, result, evaluation, &home_dir);
            let _ = reply.send(Ok(preview));
        });
    }

    async fn handle_dry_run_precheck(
        &self,
        bot_id: BotId,
        precheck: BotAutomationPrecheck,
        pipeline: Option<BotAutomationPipeline>,
        reply: oneshot::Sender<BotResult<ScriptDryRunResult>>,
    ) {
        let bot = match require_bot(&self.db, &bot_id).await {
            Ok(bot) => bot,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let home_dir = match self.bot_service.bot_home_dir(&bot.slug) {
            Ok(dir) => dir,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let now = self.clock.now_ms();

        let synthetic_automation = BotAutomationRecord {
            id: BotAutomationId::from("dry-run"),
            bot_id,
            name: "Dry Run Preview".to_string(),
            prompt: String::new(),
            schedule: BotAutomationSchedule::Hourly { minute: 0 },
            timezone: None,
            target_mode: BotAutomationTargetMode::HomeChat,
            precheck: Some(precheck.clone()),
            pipeline,
            enabled: false,
            once: false,
            missed_run_grace_ms: DEFAULT_BOT_MISSED_RUN_GRACE_MS,
            next_run_at_ms: None,
            last_run_at_ms: None,
            created_at_ms: now,
            updated_at_ms: now,
        };

        let precheck_runner = Arc::clone(&self.precheck_runner);

        tokio::spawn(async move {
            let result = precheck_runner.run(&precheck, &home_dir).await;
            let evaluation = evaluate_script_outcome(precheck.mode, &result);
            let preview =
                preview_script_dry_run(&synthetic_automation, result, evaluation, &home_dir);
            let _ = reply.send(Ok(preview));
        });
    }

    async fn advance_schedule_while_paused(
        &self,
        automation: &BotAutomationRecord,
        now: u64,
    ) -> BotResult<()> {
        let patch = if automation.once || automation.schedule.is_once() {
            BotAutomationUpdate {
                enabled: Some(false),
                next_run_at_ms: FieldUpdate::Clear,
                ..BotAutomationUpdate::default()
            }
        } else {
            let next_run = compute_next_run_at_ms(
                &automation.id,
                &automation.schedule,
                automation.timezone.as_deref(),
                now,
            )?;

            BotAutomationUpdate {
                next_run_at_ms: FieldUpdate::from_option(next_run),
                ..BotAutomationUpdate::default()
            }
        };

        self.update_automation(automation.id.clone(), patch, now)
            .await
    }

    async fn advance_schedule_after_trigger(
        &self,
        automation: &BotAutomationRecord,
        now: u64,
    ) -> BotResult<()> {
        let patch = if automation.once || automation.schedule.is_once() {
            BotAutomationUpdate {
                enabled: Some(false),
                next_run_at_ms: FieldUpdate::Clear,
                last_run_at_ms: FieldUpdate::Set(now),
                ..BotAutomationUpdate::default()
            }
        } else {
            let next_run = compute_next_run_at_ms(
                &automation.id,
                &automation.schedule,
                automation.timezone.as_deref(),
                now,
            )?;

            BotAutomationUpdate {
                next_run_at_ms: FieldUpdate::from_option(next_run),
                last_run_at_ms: FieldUpdate::Set(now),
                ..BotAutomationUpdate::default()
            }
        };

        self.update_automation(automation.id.clone(), patch, now)
            .await
    }

    async fn update_automation(
        &self,
        automation_id: BotAutomationId,
        patch: BotAutomationUpdate,
        now: u64,
    ) -> BotResult<()> {
        self.db
            .write(move |db| db.update_bot_automation(&automation_id, patch, now))
            .await?;
        Ok(())
    }

    async fn launch_run(
        &mut self,
        bot: BotRecord,
        automation: BotAutomationRecord,
        trigger_type: BotAutomationTriggerType,
        scheduled_for_ms: u64,
        now: u64,
        evaluate_precheck: bool,
    ) -> BotResult<BotAutomationRunRecord> {
        let is_pipeline = automation.pipeline.is_some();

        let initial_status = if evaluate_precheck && automation.precheck.is_some() {
            BotAutomationRunStatus::Prechecking
        } else {
            BotAutomationRunStatus::Running
        };

        let run = new_run_record(
            &automation,
            &bot,
            trigger_type,
            initial_status,
            scheduled_for_ms,
            now,
        );
        self.persist_new_run(run.clone()).await?;
        let correlation_id = automation_run_correlation_id(&run.id);
        let home_dir = self.bot_service.bot_home_dir(&bot.slug)?;

        if is_pipeline {
            let pipeline = automation
                .pipeline
                .clone()
                .expect("pipeline verified present");

            if evaluate_precheck && let Some(precheck) = automation.precheck.clone() {
                self.active_script_lanes.insert(automation.id.clone());

                let precheck_runner = Arc::clone(&self.precheck_runner);
                let worker_tx = self.worker_tx.clone();
                let run_id = run.id.clone();
                let automation_id = automation.id.clone();

                tokio::spawn(async move {
                    let res = precheck_runner.run(&precheck, &home_dir).await;
                    let evaluation = evaluate_script_outcome(precheck.mode, &res);

                    let _ = worker_tx.send(WorkerOutcome {
                        run_id,
                        automation_id,
                        correlation_id,
                        precheck: Some(res),
                        result: WorkerResult::PipelineScriptEvaluated {
                            bot: Box::new(bot),
                            automation: Box::new(automation),
                            pipeline: Box::new(pipeline),
                            evaluation,
                        },
                    });
                });
            } else {
                // Pipeline configured without a trigger script: synthesize one default item.
                let synthetic_item = BotScriptItem {
                    key: format!("run-{}", run.id.as_str()),
                    fields: Map::new(),
                };

                self.start_pipeline_items(
                    bot,
                    automation,
                    pipeline,
                    run.id.clone(),
                    None,
                    vec![synthetic_item],
                    Vec::new(),
                    None,
                )
                .await;
            }

            return Ok(run);
        }

        // Classic single-prompt automation keeps the serial lane until TurnSettled arrives.
        self.active_script_lanes.insert(automation.id.clone());

        self.in_flight_by_correlation.insert(
            correlation_id.clone(),
            InFlightAutomationRun {
                run_id: run.id.clone(),
                automation_id: automation.id.clone(),
                chat_id: None,
            },
        );

        let precheck_runner = Arc::clone(&self.precheck_runner);
        let dispatcher = Arc::clone(&self.dispatcher);
        let worker_tx = self.worker_tx.clone();
        let run_for_task = run.clone();

        tokio::spawn(async move {
            let mut precheck_result = None;

            let result = if evaluate_precheck
                && let Some(ref precheck) = automation.precheck
                && {
                    let res = precheck_runner.run(precheck, &home_dir).await;
                    let passed = precheck_passed(&res);
                    precheck_result = Some(res);
                    !passed
                } {
                WorkerResult::SkippedPrecheck
            } else {
                match dispatcher
                    .dispatch(
                        &bot,
                        &automation,
                        &run_for_task,
                        precheck_result.as_ref(),
                        &correlation_id,
                    )
                    .await
                {
                    Ok(chat_id) => WorkerResult::Dispatched(chat_id),
                    Err(error) => WorkerResult::Failed(error.to_string()),
                }
            };

            let _ = worker_tx.send(WorkerOutcome {
                run_id: run_for_task.id,
                automation_id: automation.id,
                correlation_id,
                precheck: precheck_result,
                result,
            });
        });

        Ok(run)
    }

    async fn handle_worker_outcome(&mut self, outcome: WorkerOutcome) {
        let now = self.clock.now_ms();

        match outcome.result {
            WorkerResult::PipelineScriptEvaluated {
                bot,
                automation,
                pipeline,
                evaluation,
            } => {
                // Release the script-polling lane immediately so future scheduled polls can
                // discover new items while slow Harness analyses run in the background pool.
                self.active_script_lanes.remove(&automation.id);

                self.handle_pipeline_script_evaluated(
                    *bot,
                    *automation,
                    *pipeline,
                    outcome.run_id,
                    outcome.precheck,
                    evaluation,
                    now,
                )
                .await;
            }
            WorkerResult::SkippedPrecheck => {
                let mut patch = BotAutomationRunUpdate {
                    precheck: FieldUpdate::from_option(outcome.precheck),
                    ..BotAutomationRunUpdate::default()
                };

                if self
                    .in_flight_by_correlation
                    .remove(&outcome.correlation_id)
                    .is_some()
                {
                    self.active_script_lanes.remove(&outcome.automation_id);
                    patch.status = Some(BotAutomationRunStatus::SkippedPrecheck);
                    patch.finished_at_ms = FieldUpdate::Set(now);
                    self.update_run(outcome.run_id, patch).await;
                    let _ = self.bot_service.refresh_snapshots().await;
                }
            }
            WorkerResult::Dispatched(chat_id) => {
                let mut patch = BotAutomationRunUpdate {
                    precheck: FieldUpdate::from_option(outcome.precheck),
                    ..BotAutomationRunUpdate::default()
                };
                let mut should_patch = !matches!(patch.precheck, FieldUpdate::Unchanged);

                // If `HostEvent::TurnSettled` already settled this run before `WorkerOutcome`
                // arrived, keep the terminal status intact and only persist any precheck output.
                if let Some(in_flight) = self
                    .in_flight_by_correlation
                    .get_mut(&outcome.correlation_id)
                {
                    in_flight.chat_id = Some(chat_id.clone());
                    patch.status = Some(BotAutomationRunStatus::Running);
                    patch.chat_id = FieldUpdate::Set(chat_id);
                    should_patch = true;
                }

                if should_patch {
                    self.update_run(outcome.run_id, patch).await;
                    let _ = self.bot_service.refresh_snapshots().await;
                }
            }
            WorkerResult::Failed(error) => {
                let mut patch = BotAutomationRunUpdate {
                    precheck: FieldUpdate::from_option(outcome.precheck),
                    ..BotAutomationRunUpdate::default()
                };

                if self
                    .in_flight_by_correlation
                    .remove(&outcome.correlation_id)
                    .is_some()
                {
                    self.active_script_lanes.remove(&outcome.automation_id);
                    patch.status = Some(BotAutomationRunStatus::Failed);
                    patch.finished_at_ms = FieldUpdate::Set(now);
                    patch.error_text = FieldUpdate::Set(error);
                    self.update_run(outcome.run_id, patch).await;
                    let _ = self.bot_service.refresh_snapshots().await;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_pipeline_script_evaluated(
        &mut self,
        bot: BotRecord,
        automation: BotAutomationRecord,
        pipeline: BotAutomationPipeline,
        run_id: BotAutomationRunId,
        precheck_result: Option<BotAutomationPrecheckResult>,
        evaluation: ScriptEvaluation,
        now: u64,
    ) {
        match evaluation {
            ScriptEvaluation::Noop {
                reason,
                script_errors,
            } => {
                if script_errors.is_empty() {
                    self.last_script_error_alert.remove(&automation.id);
                } else if pipeline.summary.alert_on_script_error {
                    self.maybe_post_script_error_alert(
                        &bot,
                        &automation,
                        "Trigger script reported errors during noop cycle",
                        &script_errors,
                        now,
                    );
                }

                self.update_run(
                    run_id,
                    BotAutomationRunUpdate {
                        status: Some(BotAutomationRunStatus::SkippedPrecheck),
                        finished_at_ms: FieldUpdate::Set(now),
                        precheck: FieldUpdate::from_option(precheck_result),
                        script_errors: (!script_errors.is_empty()).then_some(script_errors),
                        summary_text: FieldUpdate::from_option(reason),
                        ..BotAutomationRunUpdate::default()
                    },
                )
                .await;

                let _ = self.bot_service.refresh_snapshots().await;
            }
            ScriptEvaluation::Error {
                message,
                script_errors,
            } => {
                if pipeline.summary.alert_on_script_error {
                    self.maybe_post_script_error_alert(
                        &bot,
                        &automation,
                        &message,
                        &script_errors,
                        now,
                    );
                }

                self.update_run(
                    run_id,
                    BotAutomationRunUpdate {
                        status: Some(BotAutomationRunStatus::Failed),
                        finished_at_ms: FieldUpdate::Set(now),
                        precheck: FieldUpdate::from_option(precheck_result),
                        script_errors: (!script_errors.is_empty()).then_some(script_errors),
                        error_text: FieldUpdate::Set(message),
                        ..BotAutomationRunUpdate::default()
                    },
                )
                .await;

                let _ = self.bot_service.refresh_snapshots().await;
            }
            ScriptEvaluation::Dispatch {
                root,
                mut items,
                script_errors,
            } => {
                if script_errors.is_empty() {
                    self.last_script_error_alert.remove(&automation.id);
                } else if pipeline.summary.alert_on_script_error {
                    self.maybe_post_script_error_alert(
                        &bot,
                        &automation,
                        "Trigger script reported partial errors alongside dispatched items",
                        &script_errors,
                        now,
                    );
                }

                // ExitCode mode with a pipeline emits zero JSON items; synthesize one default item.
                if items.is_empty() {
                    items.push(BotScriptItem {
                        key: format!("run-{}", run_id.as_str()),
                        fields: Map::new(),
                    });
                }

                let total_dispatched = items.len();

                let fresh_items: Vec<BotScriptItem> = items
                    .into_iter()
                    .filter(|item| {
                        !self
                            .active_pipeline_items
                            .contains(&(automation.id.clone(), item.key.clone()))
                    })
                    .collect();

                if fresh_items.is_empty() {
                    self.update_run(
                        run_id,
                        BotAutomationRunUpdate {
                            status: Some(BotAutomationRunStatus::SkippedPrecheck),
                            finished_at_ms: FieldUpdate::Set(now),
                            precheck: FieldUpdate::from_option(precheck_result),
                            script_errors: (!script_errors.is_empty()).then_some(script_errors),
                            summary_text: FieldUpdate::Set(format!(
                                "Skipped {total_dispatched} item(s) already in progress"
                            )),
                            ..BotAutomationRunUpdate::default()
                        },
                    )
                    .await;

                    let _ = self.bot_service.refresh_snapshots().await;

                    return;
                }

                self.start_pipeline_items(
                    bot,
                    automation,
                    pipeline,
                    run_id,
                    root,
                    fresh_items,
                    script_errors,
                    precheck_result,
                )
                .await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_pipeline_items(
        &mut self,
        bot: BotRecord,
        automation: BotAutomationRecord,
        pipeline: BotAutomationPipeline,
        run_id: BotAutomationRunId,
        script_root: Option<String>,
        items: Vec<BotScriptItem>,
        script_errors: Vec<String>,
        precheck_result: Option<BotAutomationPrecheckResult>,
    ) {
        let default_cwd = match self.bot_service.bot_home_dir(&bot.slug) {
            Ok(dir) => dir,
            Err(err) => {
                let now = self.clock.now_ms();

                self.update_run(
                    run_id,
                    BotAutomationRunUpdate {
                        status: Some(BotAutomationRunStatus::Failed),
                        finished_at_ms: FieldUpdate::Set(now),
                        precheck: FieldUpdate::from_option(precheck_result),
                        error_text: FieldUpdate::Set(err.to_string()),
                        ..BotAutomationRunUpdate::default()
                    },
                )
                .await;

                let _ = self.bot_service.refresh_snapshots().await;

                return;
            }
        };

        let item_keys: Vec<String> = items.iter().map(|item| item.key.clone()).collect();

        for key in &item_keys {
            self.active_pipeline_items
                .insert((automation.id.clone(), key.clone()));
        }

        let initial_item_runs = build_initial_item_runs(&items, &pipeline);
        let semaphore =
            self.semaphore_for_automation(&automation.id, pipeline.max_concurrent_items);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        self.active_pipeline_runs.insert(
            run_id.clone(),
            ActivePipelineRun {
                automation_id: automation.id.clone(),
                item_keys,
                item_runs: initial_item_runs.clone(),
                cancel_tx,
            },
        );

        self.update_run(
            run_id.clone(),
            BotAutomationRunUpdate {
                status: Some(BotAutomationRunStatus::Running),
                precheck: FieldUpdate::from_option(precheck_result),
                item_runs: Some(initial_item_runs),
                script_errors: (!script_errors.is_empty()).then_some(script_errors.clone()),
                ..BotAutomationRunUpdate::default()
            },
        )
        .await;

        let _ = self.bot_service.refresh_snapshots().await;

        let ctx = PipelineRunContext {
            bot,
            automation,
            pipeline,
            run_id,
            script_root,
            items,
            script_errors,
            default_cwd,
            semaphore,
            executor: Arc::clone(&self.pipeline_executor),
            clock: Arc::clone(&self.clock),
            cancel_rx,
            progress_tx: self.progress_tx.clone(),
        };

        tokio::spawn(execute_pipeline_run(ctx));
    }

    async fn handle_pipeline_progress(&mut self, event: PipelineProgressEvent) {
        match event {
            PipelineProgressEvent::ItemUpdated {
                run_id,
                item_index,
                item_run,
            } => {
                let updated_items = if let Some(active) = self.active_pipeline_runs.get_mut(&run_id)
                    && item_index < active.item_runs.len()
                {
                    active.item_runs[item_index] = item_run;
                    Some(active.item_runs.clone())
                } else {
                    None
                };

                if let Some(items) = updated_items {
                    self.update_run(
                        run_id,
                        BotAutomationRunUpdate {
                            item_runs: Some(items),
                            ..BotAutomationRunUpdate::default()
                        },
                    )
                    .await;

                    let _ = self.bot_service.refresh_snapshots().await;
                }
            }
            PipelineProgressEvent::ItemFinished {
                run_id,
                automation_id,
                item_key,
                item_index,
                item_run,
            } => {
                self.active_pipeline_items
                    .remove(&(automation_id, item_key));

                let updated_items = if let Some(active) = self.active_pipeline_runs.get_mut(&run_id)
                    && item_index < active.item_runs.len()
                {
                    active.item_runs[item_index] = item_run;
                    Some(active.item_runs.clone())
                } else {
                    None
                };

                if let Some(items) = updated_items {
                    self.update_run(
                        run_id,
                        BotAutomationRunUpdate {
                            item_runs: Some(items),
                            ..BotAutomationRunUpdate::default()
                        },
                    )
                    .await;

                    let _ = self.bot_service.refresh_snapshots().await;
                }
            }
            PipelineProgressEvent::RunFinished {
                run_id,
                automation_id,
                status,
                summary_text,
                error_text,
                chat_id,
            } => {
                let final_item_runs =
                    if let Some(active) = self.active_pipeline_runs.remove(&run_id) {
                        for key in active.item_keys {
                            self.active_pipeline_items
                                .remove(&(active.automation_id.clone(), key));
                        }
                        Some(active.item_runs)
                    } else {
                        let _ = automation_id;
                        None
                    };

                let now = self.clock.now_ms();

                self.update_run(
                    run_id,
                    BotAutomationRunUpdate {
                        status: Some(status),
                        finished_at_ms: FieldUpdate::Set(now),
                        chat_id: FieldUpdate::from_option(chat_id),
                        item_runs: final_item_runs,
                        summary_text: FieldUpdate::from_option(summary_text),
                        error_text: FieldUpdate::from_option(error_text),
                        ..BotAutomationRunUpdate::default()
                    },
                )
                .await;

                let _ = self.bot_service.refresh_snapshots().await;
            }
        }
    }

    fn semaphore_for_automation(
        &mut self,
        automation_id: &BotAutomationId,
        max_concurrent_items: u32,
    ) -> Arc<Semaphore> {
        let permits = max_concurrent_items.max(1);

        if let Some((existing_cap, existing_sem)) = self.pipeline_semaphores.get(automation_id)
            && *existing_cap == permits
        {
            return Arc::clone(existing_sem);
        }

        let sem = Arc::new(Semaphore::new(permits as usize));
        self.pipeline_semaphores
            .insert(automation_id.clone(), (permits, Arc::clone(&sem)));

        sem
    }

    fn maybe_post_script_error_alert(
        &mut self,
        bot: &BotRecord,
        automation: &BotAutomationRecord,
        message: &str,
        script_errors: &[String],
        now: u64,
    ) {
        let fingerprint = format!("{message}\n{}", script_errors.join("\n"));

        if let Some((prev_fp, prev_at)) = self.last_script_error_alert.get(&automation.id)
            && prev_fp == &fingerprint
            && now.saturating_sub(*prev_at) < SCRIPT_ERROR_ALERT_COOLDOWN_MS
        {
            return;
        }

        self.last_script_error_alert
            .insert(automation.id.clone(), (fingerprint, now));

        let alert_text = format_script_error_alert(&automation.name, message, script_errors);
        let executor = Arc::clone(&self.pipeline_executor);
        let bot_clone = bot.clone();

        tokio::spawn(async move {
            if let Err(err) = executor.post_direct_summary(&bot_clone, alert_text).await {
                warn!(
                    bot_id = bot_clone.id.as_str(),
                    %err,
                    "failed to post script error alert to Bot Home Chat"
                );
            }
        });
    }

    async fn handle_turn_settled(
        &mut self,
        chat_id: ChatId,
        outcome: TurnOutcome,
        assistant_text: String,
        correlation_id: Option<String>,
    ) {
        let Some(correlation_id) = correlation_id else {
            return;
        };

        let Some(in_flight) = self.in_flight_by_correlation.remove(&correlation_id) else {
            return;
        };

        self.active_script_lanes.remove(&in_flight.automation_id);
        let now = self.clock.now_ms();

        let status = match outcome {
            TurnOutcome::Completed => BotAutomationRunStatus::Succeeded,
            TurnOutcome::Cancelled => BotAutomationRunStatus::Cancelled,
            TurnOutcome::Error => BotAutomationRunStatus::Failed,
        };

        let trimmed = assistant_text.trim();
        let summary_text = (!trimmed.is_empty())
            .then(|| truncate_chars_ascii_ellipsis(trimmed, MAX_RUN_SUMMARY_CHARS));
        let error_text = (status == BotAutomationRunStatus::Failed)
            .then(|| "Automation turn failed".to_string());

        self.update_run(
            in_flight.run_id,
            BotAutomationRunUpdate {
                status: Some(status),
                finished_at_ms: FieldUpdate::Set(now),
                chat_id: FieldUpdate::Set(chat_id),
                summary_text: FieldUpdate::from_option(summary_text),
                error_text: FieldUpdate::from_option(error_text),
                ..BotAutomationRunUpdate::default()
            },
        )
        .await;

        let _ = self.bot_service.refresh_snapshots().await;
    }

    async fn update_run(&self, run_id: BotAutomationRunId, patch: BotAutomationRunUpdate) {
        let run_id_log = run_id.clone();

        if let Err(error) = self
            .db
            .write(move |db| {
                let mut patch = patch;

                if let FieldUpdate::Set(ref chat_id) = patch.chat_id
                    && db.read().get_chat(chat_id)?.is_none()
                {
                    patch.chat_id = FieldUpdate::Unchanged;
                }

                db.update_bot_automation_run(&run_id, patch)
            })
            .await
        {
            warn!(
                run_id = run_id_log.as_str(),
                %error,
                "failed to persist bot automation run update"
            );
        }
    }

    async fn persist_new_run(&self, run: BotAutomationRunRecord) -> BotResult<()> {
        self.db
            .write(move |db| {
                db.create_bot_automation_run(&run, DEFAULT_BOT_AUTOMATION_RUNS_RETENTION)
            })
            .await?;
        Ok(())
    }
}

fn new_run_record(
    automation: &BotAutomationRecord,
    bot: &BotRecord,
    trigger_type: BotAutomationTriggerType,
    status: BotAutomationRunStatus,
    scheduled_for_ms: u64,
    now: u64,
) -> BotAutomationRunRecord {
    BotAutomationRunRecord {
        id: BotAutomationRunId::from(Uuid::new_v4().to_string()),
        automation_id: automation.id.clone(),
        bot_id: bot.id.clone(),
        trigger_type,
        status,
        scheduled_for_ms,
        started_at_ms: Some(now),
        finished_at_ms: None,
        chat_id: None,
        precheck: None,
        item_runs: Vec::new(),
        script_errors: Vec::new(),
        summary_text: None,
        error_text: None,
        created_at_ms: now,
    }
}

/// Formats the prompt text sent to the Bot session for an automation execution.
pub fn format_automation_prompt(
    automation: &BotAutomationRecord,
    precheck: Option<&BotAutomationPrecheckResult>,
) -> String {
    let mut parts = vec![format!(
        "[Scheduled Automation: {}]",
        automation.name.trim()
    )];

    if let Some(res) = precheck {
        let out = res.stdout.trim();

        if !out.is_empty() {
            parts.push(format!("[Precheck Output]\n{out}"));
        }
    }

    parts.push(automation.prompt.trim().to_string());

    parts.join("\n\n")
}
