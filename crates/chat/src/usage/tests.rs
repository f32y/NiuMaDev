use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::NaiveDate;
use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::utils::parse_embedded_json_object;
use nmd_protocol::token_usage::{
    TOKEN_USAGE_MAX_RECENT_SESSIONS, TokenUsageSnapshot, TokenUsageStatus, TokenUsageTotals,
    TokenUsageUnavailableReason,
};
use serde_json::json;
use tokio::sync::Notify;

use super::ccusage::{
    apply_ccusage_env, build_ccusage_args, compute_since_date, format_iso_date,
    normalize_ccusage_response,
};
use super::service::{
    RefreshTokenUsageOptions, ResolvedTokenUsageContext, TokenUsageProbeBackend, TokenUsageService,
    TokenUsageServiceConfig,
};

#[test]
fn build_args_supports_online_offline_and_sessions() {
    let since = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();

    let daily_only = build_ccusage_args(since, "Asia/Shanghai", false, false);

    assert_eq!(
        daily_only,
        vec![
            "--yes",
            "ccusage@latest",
            "--json",
            "--by-agent",
            "--offline",
            "--no-color",
            "--since",
            "20261104",
            "--timezone",
            "Asia/Shanghai",
        ]
    );

    let with_sessions_offline = build_ccusage_args(since, "UTC", true, true);

    assert_eq!(
        with_sessions_offline,
        vec![
            "--yes",
            "--offline",
            "ccusage",
            "--json",
            "--by-agent",
            "--offline",
            "--no-color",
            "--since",
            "20261104",
            "--timezone",
            "UTC",
            "--sections",
            "daily,session",
        ]
    );
}

#[test]
fn apply_env_sets_silent_npx_overrides() {
    let mut env = BTreeMap::new();
    env.insert("PATH".to_string(), "/usr/bin".to_string());
    env.insert("NO_COLOR".to_string(), "0".to_string());
    apply_ccusage_env(&mut env, &[("CUSTOM_DISABLE_UPDATE", "true")]);

    assert_eq!(env.get("NO_COLOR").map(String::as_str), Some("1"));
    assert_eq!(env.get("CI").map(String::as_str), Some("1"));
    assert_eq!(
        env.get("npm_config_update_notifier").map(String::as_str),
        Some("false")
    );
    assert_eq!(
        env.get("CUSTOM_DISABLE_UPDATE").map(String::as_str),
        Some("true")
    );
}

#[test]
fn parse_ccusage_json_skips_npx_banners_and_trailing_lines() {
    let noisy = "npm warn exec The following package was not found\n{\"daily\":[],\"totals\":{}}\n";
    let parsed = parse_embedded_json_object(noisy).expect("should extract embedded JSON object");
    assert!(parsed.contains_key("daily"));
    let trailing_line = "some warning {not json}\n{\"daily\":[]}";
    let parsed2 =
        parse_embedded_json_object(trailing_line).expect("should scan JSON line from bottom");
    assert!(parsed2.contains_key("daily"));

    assert!(parse_embedded_json_object("   \n  ").is_none());
}

#[test]
fn normalize_response_handles_agents_sole_fallback_and_fair_session_cap() {
    let mut raw_sessions = Vec::new();

    // 60 sessions from claude and 5 from codex: codex must survive the 50-session cap.
    for i in 0..60 {
        raw_sessions.push(json!({
            "sessionId": format!("claude-{i:02}"),
            "agent": "claude",
            "lastActivity": format!("2026-12-15T10:{:02}:00Z", i % 60),
            "inputTokens": 1000,
            "outputTokens": 500,
            "cacheCreationTokens": 0,
            "cacheReadTokens": 0,
            "totalTokens": 1500,
            "totalCost": 0.05,
            "modelsUsed": ["claude-sonnet-4-5"]
        }));
    }

    for i in 0..5 {
        raw_sessions.push(json!({
            "sessionId": format!("codex-{i}"),
            "agent": "codex",
            "lastActivity": format!("2026-12-10T08:0{i}:00Z"),
            "inputTokens": 400,
            "outputTokens": 100,
            "cacheCreationTokens": 0,
            "cacheReadTokens": 0,
            "totalTokens": 500,
            "totalCost": 0.01,
            "modelsUsed": ["gpt-5"]
        }));
    }

    let payload = json!({
        "daily": [
            {
                "date": "2026-12-15",
                "inputTokens": 1000,
                "outputTokens": 500,
                "cacheCreationTokens": 200,
                "cacheReadTokens": 300,
                "totalTokens": 2000,
                "totalCost": 0.12,
                "metadata": { "agents": ["claude"] },
                "modelBreakdowns": [
                    {
                        "modelName": "claude-sonnet-4-5",
                        "inputTokens": 1000,
                        "outputTokens": 500,
                        "cacheCreationTokens": 200,
                        "cacheReadTokens": 300,
                        "totalTokens": 2000,
                        "cost": 0.12
                    }
                ]
            },
            {
                "date": "2026-12-14",
                "inputTokens": 500,
                "outputTokens": 250,
                "cacheCreationTokens": 0,
                "cacheReadTokens": 0,
                "totalTokens": 750,
                "totalCost": 0.04,
                "agents": [
                    {
                        "agent": "codex",
                        "inputTokens": 500,
                        "outputTokens": 250,
                        "totalTokens": 750,
                        "totalCost": 0.04,
                        "modelsUsed": ["gpt-5"]
                    }
                ]
            }
        ],
        "sessions": raw_sessions
    });

    let snap = normalize_ccusage_response(
        payload.as_object(),
        42,
        "Asia/Shanghai".to_string(),
        "2026-11-04".to_string(),
        true,
        1_700_000_000_000,
    )
    .expect("normalize succeeds");

    assert_eq!(snap.status, TokenUsageStatus::Ok);
    assert_eq!(snap.daily.len(), 2);
    // Sorted ascending by date.
    assert_eq!(snap.daily[0].date, "2026-12-14");
    assert_eq!(snap.daily[1].date, "2026-12-15");
    // Sole-agent fallback populated agents[0] = claude.
    assert_eq!(snap.daily[1].agents.len(), 1);
    assert_eq!(snap.daily[1].agents[0].agent, "claude");
    // Totals summed from daily when omitted.
    assert_eq!(snap.totals.total_tokens, 2750);
    // Bounded fair recent sessions.
    assert!(snap.sessions_loaded);
    assert_eq!(snap.sessions.len(), TOKEN_USAGE_MAX_RECENT_SESSIONS);

    let codex_count = snap.sessions.iter().filter(|s| s.agent == "codex").count();
    assert_eq!(codex_count, 5);
}

struct MockTokenBackend {
    now: Arc<AtomicU64>,
    calls: Arc<AtomicUsize>,
    fail_mode: Arc<AtomicUsize>, // 0 = ok, 1 = error, 2 = npx_not_found
    blocker: Option<Arc<Notify>>,
    first_call_started: Option<Arc<Notify>>,
}

impl TokenUsageProbeBackend for MockTokenBackend {
    fn resolve_context(&self) -> BoxFuture<'_, Result<ResolvedTokenUsageContext, ChatError>> {
        Box::pin(async {
            Ok(ResolvedTokenUsageContext {
                env: BTreeMap::new(),
                cwd: PathBuf::from("."),
                timezone: "UTC".to_string(),
                extra_silent_env: Vec::new(),
            })
        })
    }

    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::Relaxed)
    }

    fn timezone(&self) -> String {
        "UTC".to_string()
    }

    fn probe_token_usage(
        &self,
        range_days: u32,
        include_sessions: bool,
        _timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<TokenUsageSnapshot, ChatError>> {
        let call_num = self.calls.fetch_add(1, Ordering::SeqCst);
        let now_ms = self.now_ms();
        let mode = self.fail_mode.load(Ordering::Relaxed);
        let blocker = self.blocker.clone();
        let started = self.first_call_started.clone();

        Box::pin(async move {
            if call_num == 0 {
                if let Some(s) = started {
                    s.notify_one();
                }
                if let Some(notify) = blocker {
                    notify.notified().await;
                }
            }

            match mode {
                1 => Err(ChatError::internal("synthetic failure")),
                2 => Ok(TokenUsageSnapshot {
                    status: TokenUsageStatus::Unavailable,
                    range_days,
                    timezone: "UTC".to_string(),
                    since_date: format_iso_date(compute_since_date(
                        range_days,
                        super::ccusage::local_date_from_ms(now_ms),
                    )),
                    daily: Vec::new(),
                    totals: TokenUsageTotals::default(),
                    sessions: Vec::new(),
                    sessions_loaded: false,
                    checked_at_ms: now_ms,
                    updated_at_ms: None,
                    unavailable_reason: Some(TokenUsageUnavailableReason::NpxNotFound),
                    error: None,
                    retry_at_ms: None,
                }),
                _ => Ok(TokenUsageSnapshot {
                    status: TokenUsageStatus::Ok,
                    range_days,
                    timezone: "UTC".to_string(),
                    since_date: format_iso_date(compute_since_date(
                        range_days,
                        super::ccusage::local_date_from_ms(now_ms),
                    )),
                    daily: Vec::new(),
                    totals: TokenUsageTotals {
                        total_tokens: if include_sessions { 2_000 } else { 1_000 },
                        ..TokenUsageTotals::default()
                    },
                    sessions: Vec::new(),
                    sessions_loaded: include_sessions,
                    checked_at_ms: now_ms,
                    updated_at_ms: Some(now_ms),
                    unavailable_reason: None,
                    error: None,
                    retry_at_ms: None,
                }),
            }
        })
    }
}

#[tokio::test]
async fn service_respects_ttl_preserves_sessions_and_backs_off_on_errors() {
    let now = Arc::new(AtomicU64::new(1_765_800_000_000));
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_mode = Arc::new(AtomicUsize::new(0));

    let backend = Arc::new(MockTokenBackend {
        now: Arc::clone(&now),
        calls: Arc::clone(&calls),
        fail_mode: Arc::clone(&fail_mode),
        blocker: None,
        first_call_started: None,
    });

    let (service, runner) = TokenUsageService::channel();

    tokio::spawn(runner.run(
        backend,
        TokenUsageServiceConfig {
            auto_refresh_ttl_ms: 60_000,
            probe_timeout: Duration::from_secs(5),
        },
    ));

    // 1. Initial refresh loads sessions.
    let s1 = service
        .refresh(RefreshTokenUsageOptions {
            force: false,
            range_days: Some(42),
            include_sessions: true,
        })
        .await
        .unwrap();
    assert_eq!(s1.status, TokenUsageStatus::Ok);
    assert!(s1.sessions_loaded);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 2. Within TTL -> returns cached without probing.
    now.fetch_add(10_000, Ordering::Relaxed);
    let _ = service
        .refresh(RefreshTokenUsageOptions::default())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 3. After TTL, daily-only refresh preserves previously loaded sessions.
    now.fetch_add(60_000, Ordering::Relaxed);

    let s3 = service
        .refresh(RefreshTokenUsageOptions {
            force: false,
            range_days: Some(42),
            include_sessions: false,
        })
        .await
        .unwrap();

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(s3.sessions_loaded);

    // 4. Error retains previous data and enforces backoff.
    fail_mode.store(1, Ordering::Relaxed);
    now.fetch_add(70_000, Ordering::Relaxed);
    let s4 = service
        .refresh(RefreshTokenUsageOptions::default())
        .await
        .unwrap();
    assert_eq!(s4.status, TokenUsageStatus::Error);
    assert!(s4.updated_at_ms.is_some());
    assert!(s4.retry_at_ms.is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    // Within backoff window -> skipped.
    now.fetch_add(5_000, Ordering::Relaxed);
    let _ = service
        .refresh(RefreshTokenUsageOptions::default())
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    service.shutdown();
}

#[tokio::test]
async fn service_upgrades_in_flight_daily_probe_when_sessions_requested() {
    let now = Arc::new(AtomicU64::new(1_765_800_000_000));
    let calls = Arc::new(AtomicUsize::new(0));
    let blocker = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());

    let backend = Arc::new(MockTokenBackend {
        now: Arc::clone(&now),
        calls: Arc::clone(&calls),
        fail_mode: Arc::new(AtomicUsize::new(0)),
        blocker: Some(Arc::clone(&blocker)),
        first_call_started: Some(Arc::clone(&started)),
    });

    let (service, runner) = TokenUsageService::channel();
    tokio::spawn(runner.run(backend, TokenUsageServiceConfig::default()));
    let svc1 = service.clone();

    let t1 = tokio::spawn(async move {
        svc1.refresh(RefreshTokenUsageOptions {
            force: false,
            range_days: Some(42),
            include_sessions: false,
        })
        .await
        .unwrap()
    });

    started.notified().await;

    // Requesting sessions while daily-only probe is in flight aborts it and upgrades to sessions.
    let s2 = service
        .refresh(RefreshTokenUsageOptions {
            force: false,
            range_days: Some(42),
            include_sessions: true,
        })
        .await
        .unwrap();

    let s1 = t1.await.unwrap();
    assert!(s2.sessions_loaded);
    assert!(s1.sessions_loaded);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    service.shutdown();
}
