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
use nmd_chat::runtime::{CreateChatRequest, ResumeChatRequest};
use nmd_protocol::bot::{
    BotAutomationPatch, BotAutomationPrecheck, BotAutomationPrecheckResult, BotAutomationRecord,
    BotAutomationRunPatch, BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationTargetMode,
    BotAutomationTriggerType, BotRecord, BotRecordPatch, BotSessionMeta, BotSessionMode,
};
use nmd_protocol::chat::TurnOutcome;
use nmd_storage::{DEFAULT_BOT_AUTOMATION_RUNS_RETENTION, Database};
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval};
use tracing::warn;
use uuid::Uuid;

use crate::error::{BotError, BotResult};
use crate::precheck::{precheck_passed, run_precheck};
use crate::schedule::compute_next_run_at_ms;
use crate::service::BotRuntimeService;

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

/// Pluggable automation turn dispatcher launching or resuming the target Bot chat and submitting
/// the automation prompt.
pub trait AutomationRunDispatcher: Send + Sync + 'static {
    fn dispatch<'a>(
        &'a self,
        bot: &'a BotRecord,
        automation: &'a BotAutomationRecord,
        run: &'a BotAutomationRunRecord,
        precheck: Option<&'a BotAutomationPrecheckResult>,
    ) -> BoxFuture<'a, BotResult<ChatId>>;
}

/// Default dispatcher backed by `ChatRuntime` and `BotRuntimeService`.
pub struct ChatRuntimeAutomationDispatcher {
    db: Database,
    chat_runtime: Arc<ChatRuntime>,
    bot_service: BotRuntimeService,
}

impl ChatRuntimeAutomationDispatcher {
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

impl AutomationRunDispatcher for ChatRuntimeAutomationDispatcher {
    fn dispatch<'a>(
        &'a self,
        bot: &'a BotRecord,
        automation: &'a BotAutomationRecord,
        run: &'a BotAutomationRunRecord,
        precheck: Option<&'a BotAutomationPrecheckResult>,
    ) -> BoxFuture<'a, BotResult<ChatId>> {
        Box::pin(async move {
            let provider_id = bot.provider_id.clone();

            let provider = self
                .db
                .read(move |db| db.get_provider(&provider_id))
                .await?
                .ok_or_else(|| {
                    BotError::NotFound(format!(
                        "Provider `{}` not found for bot `{}`",
                        bot.provider_id.as_str(),
                        bot.name
                    ))
                })?;

            let mcp_servers = self
                .chat_runtime
                .effective_mcp_servers(&bot.workspace_id)
                .await
                .unwrap_or_default();

            let home_dir = self.bot_service.bot_home_dir(&bot.slug)?;
            let cwd = home_dir.to_string_lossy().into_owned();
            let prompt_text = format_automation_prompt(automation, precheck);

            let active = match &automation.target_mode {
                BotAutomationTargetMode::NewChat => {
                    let meta = BotSessionMeta {
                        bot_id: bot.id.clone(),
                        mode: BotSessionMode::Normal,
                        is_home_chat: false,
                        automation_id: Some(automation.id.clone()),
                        automation_run_id: Some(run.id.clone()),
                    };

                    self.chat_runtime
                        .create_chat(CreateChatRequest {
                            workspace_id: bot.workspace_id.clone(),
                            provider,
                            cwd,
                            title: Some(automation.name.clone()),
                            mcp_servers,
                            allow_html_file_read: false,
                            bot_session: Some(meta),
                        })
                        .await?
                }
                BotAutomationTargetMode::HomeChat => {
                    if let Some(home_chat_id) = bot.home_chat_id.clone() {
                        if let Some(live) = self
                            .chat_runtime
                            .get_active_chat(&home_chat_id)
                            .filter(|chat| chat.is_live())
                        {
                            live
                        } else {
                            self.chat_runtime
                                .resume_chat(ResumeChatRequest {
                                    chat_id: home_chat_id,
                                    provider,
                                    mcp_servers,
                                    allow_html_file_read: false,
                                    bot_context: None,
                                })
                                .await?
                        }
                    } else {
                        let meta = BotSessionMeta {
                            bot_id: bot.id.clone(),
                            mode: BotSessionMode::Normal,
                            is_home_chat: true,
                            automation_id: Some(automation.id.clone()),
                            automation_run_id: Some(run.id.clone()),
                        };

                        let created = self
                            .chat_runtime
                            .create_chat(CreateChatRequest {
                                workspace_id: bot.workspace_id.clone(),
                                provider,
                                cwd,
                                title: Some(bot.name.clone()),
                                mcp_servers,
                                allow_html_file_read: false,
                                bot_session: Some(meta),
                            })
                            .await?;

                        let _ = self
                            .bot_service
                            .update_bot(
                                bot.id.clone(),
                                BotRecordPatch {
                                    home_chat_id: FieldPatch::Set(created.chat_id()),
                                    ..BotRecordPatch::default()
                                },
                            )
                            .await;

                        created
                    }
                }
                BotAutomationTargetMode::SpecificChat { chat_id } => {
                    if let Some(live) = self
                        .chat_runtime
                        .get_active_chat(chat_id)
                        .filter(|chat| chat.is_live())
                    {
                        live
                    } else {
                        self.chat_runtime
                            .resume_chat(ResumeChatRequest {
                                chat_id: chat_id.clone(),
                                provider,
                                mcp_servers,
                                allow_html_file_read: false,
                                bot_context: None,
                            })
                            .await?
                    }
                }
            };

            let chat_id = active.chat_id();

            active.submit_prompt(prompt_text, Vec::new(), Vec::new())?;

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

enum WorkerOutcome {
    SkippedPrecheck {
        run_id: BotAutomationRunId,
        automation_id: BotAutomationId,
        precheck: BotAutomationPrecheckResult,
    },
    Dispatched {
        run_id: BotAutomationRunId,
        automation_id: BotAutomationId,
        chat_id: ChatId,
        precheck: Option<BotAutomationPrecheckResult>,
    },
    Failed {
        run_id: BotAutomationRunId,
        automation_id: BotAutomationId,
        precheck: Option<BotAutomationPrecheckResult>,
        error: String,
    },
}

/// Cloneable async handle to the single-owner Bot automation scheduler actor.
#[derive(Clone)]
pub struct AutomationSchedulerService {
    cmd_tx: mpsc::UnboundedSender<SchedulerCommand>,
    _task_slot: Arc<SchedulerTaskSlot>,
}

struct SchedulerTaskSlot {
    handle: Mutex<Option<JoinHandle<()>>>,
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
            in_flight_by_chat: HashMap::new(),
            tick_interval: config.tick_interval.max(Duration::from_millis(50)),
        };

        actor.recover_on_start().await?;

        let handle = tokio::spawn(actor.run(cmd_rx, worker_rx, host_events_rx));

        Ok(Self {
            cmd_tx,
            _task_slot: Arc::new(SchedulerTaskSlot {
                handle: Mutex::new(Some(handle)),
            }),
        })
    }

    /// Triggers an immediate due-automation scan (useful after creating/updating schedules or in tests).
    pub async fn tick_now(&self) -> BotResult<()> {
        let (reply_tx, reply_rx) = oneshot::channel();

        self.cmd_tx
            .send(SchedulerCommand::TickNow { reply: reply_tx })
            .map_err(|_| BotError::Internal("Automation scheduler has shut down".to_string()))?;

        reply_rx
            .await
            .map_err(|_| BotError::Internal("Automation scheduler dropped reply".to_string()))?
    }

    /// Launches an immediate manual execution of `automation_id`, bypassing prechecks while still
    /// enforcing the per-automation serial lane.
    pub async fn run_now(
        &self,
        automation_id: BotAutomationId,
    ) -> BotResult<BotAutomationRunRecord> {
        let (reply_tx, reply_rx) = oneshot::channel();

        self.cmd_tx
            .send(SchedulerCommand::RunNow {
                automation_id,
                reply: reply_tx,
            })
            .map_err(|_| BotError::Internal("Automation scheduler has shut down".to_string()))?;

        reply_rx
            .await
            .map_err(|_| BotError::Internal("Automation scheduler dropped reply".to_string()))?
    }

    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();

        if self
            .cmd_tx
            .send(SchedulerCommand::Shutdown { reply })
            .is_ok()
        {
            let _ = rx.await;
        }

        let handle = self._task_slot.handle.lock().take();

        if let Some(task) = handle {
            let _ = task.await;
        }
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
    in_flight_by_chat: HashMap<ChatId, (BotAutomationRunId, BotAutomationId)>,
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
            let run_id = run.id.clone();

            let _ = self
                .db
                .write(move |db| {
                    db.update_bot_automation_run(
                        &run_id,
                        BotAutomationRunPatch {
                            status: Some(BotAutomationRunStatus::Failed),
                            finished_at_ms: FieldPatch::Set(now),
                            error_text: FieldPatch::Set("Interrupted by host restart".to_string()),
                            ..BotAutomationRunPatch::default()
                        },
                    )
                })
                .await;
        }

        // 2. Evaluate overdue automations using catch-up grace window rules.
        self.evaluate_due(true).await?;

        Ok(())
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

                Some(cmd) = cmd_rx.recv() => {
                    match cmd {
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
                    }
                }

                Some(outcome) = worker_rx.recv() => {
                    self.handle_worker_outcome(outcome).await;
                }

                event = host_events_rx.recv() => {
                    match event {
                        Ok(HostEvent::TurnSettled {
                            chat_id,
                            outcome,
                            assistant_text,
                            ..
                        }) => {
                            self.handle_turn_settled(chat_id, outcome, assistant_text).await;
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "automation scheduler lagged behind host event bus");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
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

        if due_list.is_empty() {
            let _ = self.bot_service.refresh_snapshots().await;

            return Ok(());
        }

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
                let run = BotAutomationRunRecord {
                    id: BotAutomationRunId::from(Uuid::new_v4().to_string()),
                    automation_id: automation.id.clone(),
                    bot_id: bot.id.clone(),
                    trigger_type,
                    status: BotAutomationRunStatus::SkippedUnavailable,
                    scheduled_for_ms: due_at,
                    started_at_ms: Some(now),
                    finished_at_ms: Some(now),
                    chat_id: None,
                    precheck: None,
                    summary_text: None,
                    error_text: Some("Bot is paused".to_string()),
                    created_at_ms: now,
                };

                self.persist_new_run(run).await?;

                continue;
            }

            if is_catch_up && overdue_ms > automation.missed_run_grace_ms {
                let run = BotAutomationRunRecord {
                    id: BotAutomationRunId::from(Uuid::new_v4().to_string()),
                    automation_id: automation.id.clone(),
                    bot_id: bot.id.clone(),
                    trigger_type: BotAutomationTriggerType::CatchUp,
                    status: BotAutomationRunStatus::Failed,
                    scheduled_for_ms: due_at,
                    started_at_ms: Some(now),
                    finished_at_ms: Some(now),
                    chat_id: None,
                    precheck: None,
                    summary_text: None,
                    error_text: Some("Missed scheduled run beyond grace window".to_string()),
                    created_at_ms: now,
                };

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

        let id_read = automation_id.clone();

        let Some(automation) = self
            .db
            .read(move |db| db.get_bot_automation(&id_read))
            .await?
        else {
            return Err(BotError::NotFound(format!(
                "Bot automation `{}` not found",
                automation_id.as_str()
            )));
        };

        let bot_id = automation.bot_id.clone();

        let Some(bot) = self.db.read(move |db| db.get_bot(&bot_id)).await? else {
            return Err(BotError::NotFound(format!(
                "Bot `{}` not found",
                automation.bot_id.as_str()
            )));
        };

        let now = self.clock.now_ms();
        let auto_id_write = automation.id.clone();

        let _ = self
            .db
            .write(move |db| {
                db.update_bot_automation(
                    &auto_id_write,
                    BotAutomationPatch {
                        last_run_at_ms: FieldPatch::Set(now),
                        ..BotAutomationPatch::default()
                    },
                    now,
                )
            })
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

        let auto_id = automation.id.clone();

        self.db
            .write(move |db| db.update_bot_automation(&auto_id, patch, now))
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

        let run = BotAutomationRunRecord {
            id: BotAutomationRunId::from(Uuid::new_v4().to_string()),
            automation_id: automation.id.clone(),
            bot_id: bot.id.clone(),
            trigger_type,
            status: initial_status,
            scheduled_for_ms,
            started_at_ms: Some(now),
            finished_at_ms: None,
            chat_id: None,
            precheck: None,
            summary_text: None,
            error_text: None,
            created_at_ms: now,
        };

        self.persist_new_run(run.clone()).await?;
        self.active_lanes.insert(automation.id.clone());

        let precheck_runner = Arc::clone(&self.precheck_runner);
        let dispatcher = Arc::clone(&self.dispatcher);
        let worker_tx = self.worker_tx.clone();
        let home_dir = self.bot_service.bot_home_dir(&bot.slug)?;
        let run_for_task = run.clone();

        tokio::spawn(async move {
            let mut precheck_result = None;

            if evaluate_precheck && let Some(ref precheck) = automation.precheck {
                let res = precheck_runner.run(precheck, &home_dir).await;

                if !precheck_passed(&res) {
                    let _ = worker_tx.send(WorkerOutcome::SkippedPrecheck {
                        run_id: run_for_task.id,
                        automation_id: automation.id,
                        precheck: res,
                    });

                    return;
                }

                precheck_result = Some(res);
            }

            match dispatcher
                .dispatch(&bot, &automation, &run_for_task, precheck_result.as_ref())
                .await
            {
                Ok(chat_id) => {
                    let _ = worker_tx.send(WorkerOutcome::Dispatched {
                        run_id: run_for_task.id,
                        automation_id: automation.id,
                        chat_id,
                        precheck: precheck_result,
                    });
                }
                Err(error) => {
                    let _ = worker_tx.send(WorkerOutcome::Failed {
                        run_id: run_for_task.id,
                        automation_id: automation.id,
                        precheck: precheck_result,
                        error: error.to_string(),
                    });
                }
            }
        });

        Ok(run)
    }

    async fn handle_worker_outcome(&mut self, outcome: WorkerOutcome) {
        let now = self.clock.now_ms();

        match outcome {
            WorkerOutcome::SkippedPrecheck {
                run_id,
                automation_id,
                precheck,
            } => {
                self.active_lanes.remove(&automation_id);

                let _ = self
                    .db
                    .write(move |db| {
                        db.update_bot_automation_run(
                            &run_id,
                            BotAutomationRunPatch {
                                status: Some(BotAutomationRunStatus::SkippedPrecheck),
                                finished_at_ms: FieldPatch::Set(now),
                                precheck: FieldPatch::Set(precheck),
                                ..BotAutomationRunPatch::default()
                            },
                        )
                    })
                    .await;
            }
            WorkerOutcome::Dispatched {
                run_id,
                automation_id,
                chat_id,
                precheck,
            } => {
                self.in_flight_by_chat
                    .insert(chat_id.clone(), (run_id.clone(), automation_id));

                let _ = self
                    .db
                    .write(move |db| {
                        db.update_bot_automation_run(
                            &run_id,
                            BotAutomationRunPatch {
                                status: Some(BotAutomationRunStatus::Running),
                                chat_id: FieldPatch::Set(chat_id),
                                precheck: FieldPatch::from_option(precheck),
                                ..BotAutomationRunPatch::default()
                            },
                        )
                    })
                    .await;
            }
            WorkerOutcome::Failed {
                run_id,
                automation_id,
                precheck,
                error,
            } => {
                self.active_lanes.remove(&automation_id);

                let _ = self
                    .db
                    .write(move |db| {
                        db.update_bot_automation_run(
                            &run_id,
                            BotAutomationRunPatch {
                                status: Some(BotAutomationRunStatus::Failed),
                                finished_at_ms: FieldPatch::Set(now),
                                precheck: FieldPatch::from_option(precheck),
                                error_text: FieldPatch::Set(error),
                                ..BotAutomationRunPatch::default()
                            },
                        )
                    })
                    .await;
            }
        }

        let _ = self.bot_service.refresh_snapshots().await;
    }

    async fn handle_turn_settled(
        &mut self,
        chat_id: ChatId,
        outcome: TurnOutcome,
        assistant_text: String,
    ) {
        let Some((run_id, automation_id)) = self.in_flight_by_chat.remove(&chat_id) else {
            return;
        };

        self.active_lanes.remove(&automation_id);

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

        let _ = self
            .db
            .write(move |db| {
                db.update_bot_automation_run(
                    &run_id,
                    BotAutomationRunPatch {
                        status: Some(status),
                        finished_at_ms: FieldPatch::Set(now),
                        summary_text: FieldPatch::from_option(summary_text),
                        error_text: FieldPatch::from_option(error_text),
                        ..BotAutomationRunPatch::default()
                    },
                )
            })
            .await;

        let _ = self.bot_service.refresh_snapshots().await;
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
