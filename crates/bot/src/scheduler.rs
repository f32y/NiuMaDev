//! Single-owner Tokio automation scheduler actor (`AutomationSchedulerService`) supporting 60s
//! ticks, per-automation serial lanes, precheck command filtering, restart grace catch-up, manual
//! `RunNow`, and `HostEvent::TurnSettled` run completion tracking.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::FieldPatch;
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_base::id::{BotAutomationId, BotAutomationRunId, ChatId};
use nmd_base::time::now_ms;
use nmd_chat::ChatRuntime;
use nmd_chat::agent_client::BoxFuture;
use nmd_chat::host_events::HostEvent;
use nmd_protocol::bot::{
    BotAutomationPatch, BotAutomationPrecheck, BotAutomationPrecheckResult, BotAutomationRecord,
    BotAutomationRunPatch, BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationTargetMode,
    BotAutomationTriggerType, BotRecord, BotSessionMode,
};
use nmd_protocol::chat::TurnOutcome;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::{DEFAULT_BOT_AUTOMATION_RUNS_RETENTION, Database};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::{MissedTickBehavior, interval};
use tracing::warn;
use uuid::Uuid;

use crate::error::{BotError, BotResult};
use crate::precheck::{precheck_passed, run_precheck};
use crate::schedule::compute_next_run_at_ms;
use crate::service::{
    BackgroundActorSlot, BotRuntimeService, CreateBotChatRequest, require_automation, require_bot,
    send_actor_request, shutdown_actor,
};

/// Default scheduler evaluation period (60 seconds).
pub const DEFAULT_SCHEDULER_TICK_INTERVAL: Duration = Duration::from_secs(60);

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
                        cwd_override: None,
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
                            cwd_override: None,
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
        }
    }
}

enum SchedulerCommand {
    TickNow {
        reply: oneshot::Sender<BotResult<()>>,
    },
    RunNow {
        automation_id: BotAutomationId,
        reply: oneshot::Sender<BotResult<BotAutomationRunRecord>>,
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
}

enum WorkerResult {
    SkippedPrecheck,
    Dispatched(ChatId),
    Failed(String),
}

/// Cloneable async handle to the single-owner Bot automation scheduler actor.
#[derive(Clone)]
pub struct AutomationSchedulerService {
    cmd_tx: mpsc::UnboundedSender<SchedulerCommand>,
    _task_slot: Arc<BackgroundActorSlot>,
}

impl AutomationSchedulerService {
    /// Starts the scheduler actor, runs startup recovery for interrupted and missed runs, and
    /// subscribes to `HostEvent::TurnSettled` to track run completion.
    pub async fn start(config: AutomationSchedulerConfig) -> BotResult<Self> {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (worker_tx, worker_rx) = mpsc::unbounded_channel();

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

        let host_events_rx = config.chat_runtime.subscribe_host_events();

        let mut actor = SchedulerActor {
            db: config.db,
            bot_service: config.bot_service,
            clock,
            precheck_runner,
            dispatcher,
            worker_tx,
            active_lanes: HashSet::new(),
            in_flight_by_correlation: HashMap::new(),
            tick_interval: config.tick_interval.max(Duration::from_millis(50)),
        };
        actor.recover_on_start().await?;
        let handle = tokio::spawn(actor.run(cmd_rx, worker_rx, host_events_rx));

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

    /// Launches an immediate manual execution of `automation_id`, bypassing prechecks while still
    /// enforcing the per-automation serial lane.
    pub async fn run_now(
        &self,
        automation_id: BotAutomationId,
    ) -> BotResult<BotAutomationRunRecord> {
        send_actor_request(&self.cmd_tx, "Automation scheduler", |reply| {
            SchedulerCommand::RunNow {
                automation_id,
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
    worker_tx: mpsc::UnboundedSender<WorkerOutcome>,
    active_lanes: HashSet<BotAutomationId>,
    in_flight_by_correlation: HashMap<String, InFlightAutomationRun>,
    tick_interval: Duration,
}

impl SchedulerActor {
    async fn recover_on_start(&mut self) -> BotResult<()> {
        let now = self.clock.now_ms();

        // 1. Mark any leftover non-terminal runs from a previous process lifetime as Failed.
        let stale_runs = self
            .db
            .read(|db| db.list_non_terminal_bot_automation_runs())
            .await?;

        for run in stale_runs {
            self.patch_run(
                run.id,
                BotAutomationRunPatch {
                    status: Some(BotAutomationRunStatus::Failed),
                    finished_at_ms: FieldPatch::Set(now),
                    error_text: FieldPatch::Set("Interrupted by host restart".to_string()),
                    ..BotAutomationRunPatch::default()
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
        mut host_events_rx: broadcast::Receiver<HostEvent>,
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

                Some(cmd) = cmd_rx.recv() => match cmd {
                    SchedulerCommand::TickNow { reply } => {
                        let _ = reply.send(self.evaluate_due(false).await);
                    }
                    SchedulerCommand::RunNow { automation_id, reply } => {
                        let _ = reply.send(self.handle_run_now(automation_id).await);
                    }
                    SchedulerCommand::Shutdown { reply } => {
                        let _ = reply.send(());
                        break;
                    }
                },

                Some(outcome) = worker_rx.recv() => self.handle_worker_outcome(outcome).await,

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
            if self.active_lanes.contains(&automation.id) {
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

            // Advance `next_run_at_ms` strictly past `now` (or disable if one-shot) before
            // dispatching so restarts or slow turns never trigger duplicate bursts.
            self.advance_schedule_after_trigger(&automation, now)
                .await?;

            if bot.paused {
                let mut run = new_run_record(
                    &automation,
                    &bot,
                    trigger_type,
                    BotAutomationRunStatus::SkippedUnavailable,
                    due_at,
                    now,
                );
                run.finished_at_ms = Some(now);
                run.error_text = Some("Bot is paused".to_string());
                self.persist_new_run(run).await?;

                continue;
            }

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
    ) -> BotResult<BotAutomationRunRecord> {
        if self.active_lanes.contains(&automation_id) {
            return Err(BotError::Conflict(format!(
                "Automation `{}` already has a run in progress",
                automation_id.as_str()
            )));
        }

        let automation = require_automation(&self.db, &automation_id).await?;
        let bot = require_bot(&self.db, &automation.bot_id).await?;
        let now = self.clock.now_ms();

        self.patch_automation(
            automation.id.clone(),
            BotAutomationPatch {
                last_run_at_ms: FieldPatch::Set(now),
                ..BotAutomationPatch::default()
            },
            now,
        )
        .await?;

        // Manual RunNow always bypasses prechecks so the owner can force execution.
        let run = self
            .launch_run(
                bot,
                automation,
                BotAutomationTriggerType::Manual,
                now,
                now,
                false,
            )
            .await?;

        let _ = self.bot_service.refresh_snapshots().await;

        Ok(run)
    }

    async fn advance_schedule_after_trigger(
        &self,
        automation: &BotAutomationRecord,
        now: u64,
    ) -> BotResult<()> {
        let patch = if automation.once || automation.schedule.is_once() {
            BotAutomationPatch {
                enabled: Some(false),
                next_run_at_ms: FieldPatch::Clear,
                last_run_at_ms: FieldPatch::Set(now),
                ..BotAutomationPatch::default()
            }
        } else {
            let next_run = compute_next_run_at_ms(
                &automation.id,
                &automation.schedule,
                automation.timezone.as_deref(),
                now,
            )?;

            BotAutomationPatch {
                next_run_at_ms: FieldPatch::from_option(next_run),
                last_run_at_ms: FieldPatch::Set(now),
                ..BotAutomationPatch::default()
            }
        };

        self.patch_automation(automation.id.clone(), patch, now)
            .await
    }

    async fn patch_automation(
        &self,
        automation_id: BotAutomationId,
        patch: BotAutomationPatch,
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
        self.active_lanes.insert(automation.id.clone());

        self.in_flight_by_correlation.insert(
            correlation_id.clone(),
            InFlightAutomationRun {
                run_id: run.id.clone(),
                automation_id: automation.id.clone(),
            },
        );

        let precheck_runner = Arc::clone(&self.precheck_runner);
        let dispatcher = Arc::clone(&self.dispatcher);
        let worker_tx = self.worker_tx.clone();
        let home_dir = self.bot_service.bot_home_dir(&bot.slug)?;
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
        let mut patch = BotAutomationRunPatch {
            precheck: FieldPatch::from_option(outcome.precheck),
            ..BotAutomationRunPatch::default()
        };
        let mut should_patch = !matches!(patch.precheck, FieldPatch::Unchanged);

        match outcome.result {
            WorkerResult::SkippedPrecheck => {
                if self
                    .in_flight_by_correlation
                    .remove(&outcome.correlation_id)
                    .is_some()
                {
                    self.active_lanes.remove(&outcome.automation_id);
                    patch.status = Some(BotAutomationRunStatus::SkippedPrecheck);
                    patch.finished_at_ms = FieldPatch::Set(now);
                    should_patch = true;
                }
            }
            WorkerResult::Dispatched(chat_id) => {
                // If `HostEvent::TurnSettled` already settled this run before `WorkerOutcome`
                // arrived, keep the terminal status intact and only persist any precheck output.
                if self
                    .in_flight_by_correlation
                    .contains_key(&outcome.correlation_id)
                {
                    patch.status = Some(BotAutomationRunStatus::Running);
                    patch.chat_id = FieldPatch::Set(chat_id);
                    should_patch = true;
                }
            }
            WorkerResult::Failed(error) => {
                if self
                    .in_flight_by_correlation
                    .remove(&outcome.correlation_id)
                    .is_some()
                {
                    self.active_lanes.remove(&outcome.automation_id);
                    patch.status = Some(BotAutomationRunStatus::Failed);
                    patch.finished_at_ms = FieldPatch::Set(now);
                    patch.error_text = FieldPatch::Set(error);
                    should_patch = true;
                }
            }
        }

        if should_patch {
            self.patch_run(outcome.run_id, patch).await;
            let _ = self.bot_service.refresh_snapshots().await;
        }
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

        self.active_lanes.remove(&in_flight.automation_id);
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

        self.patch_run(
            in_flight.run_id,
            BotAutomationRunPatch {
                status: Some(status),
                finished_at_ms: FieldPatch::Set(now),
                chat_id: FieldPatch::Set(chat_id),
                summary_text: FieldPatch::from_option(summary_text),
                error_text: FieldPatch::from_option(error_text),
                ..BotAutomationRunPatch::default()
            },
        )
        .await;

        let _ = self.bot_service.refresh_snapshots().await;
    }

    async fn patch_run(&self, run_id: BotAutomationRunId, patch: BotAutomationRunPatch) {
        let run_id_log = run_id.clone();

        if let Err(error) = self
            .db
            .write(move |db| {
                let mut patch = patch;

                if let FieldPatch::Set(ref chat_id) = patch.chat_id
                    && db.read().get_chat(chat_id)?.is_none()
                {
                    patch.chat_id = FieldPatch::Unchanged;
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
