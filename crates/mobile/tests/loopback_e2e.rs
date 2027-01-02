#![cfg(not(target_os = "ios"))]

use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nmd_base::id::{ToolCallId, TranscriptItemId, WorkspaceId};
use nmd_chat::harness::MockHarness;
use nmd_chat::runtime::{ChatRuntime, ChatRuntimeConfig};
use nmd_mobile::{AppPhase, CoreObserver, MobileCore, StateObserver};
use nmd_protocol::chat::{
    AssistantMessageItem, NoticeItem, NoticeLevel, NoticeType, PlanStep, PlanStepStatus,
    QuestionAnswerItem, QuestionAnswerOutcome, QuestionAnswerReceiptEntry,
    QuestionAnswerRequestType, ToolCallItem, ToolCallStatus, ToolCallType, TranscriptItem,
    TurnOutcome, TurnStatusItem, UserMessageItem,
};
use nmd_protocol::workspace::{ChatLifecycle, WorkspaceType};
use nmd_remote::RemoteHostService;
use nmd_remote_core::protocol::RemoteHostConfigUpdate;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::records::WorkspaceConfig;
use serde_json::Value;
use tempfile::tempdir;
use tokio::runtime::Builder as TokioBuilder;

struct CountingCoreObserver {
    changes: Arc<AtomicUsize>,
}

impl CoreObserver for CountingCoreObserver {
    fn hosts_changed(&self) {
        self.changes.fetch_add(1, Ordering::Relaxed);
    }

    fn host_data_changed(&self, _host_id: String) {
        self.changes.fetch_add(1, Ordering::Relaxed);
    }

    fn feed_changed(&self) {
        self.changes.fetch_add(1, Ordering::Relaxed);
    }
}

struct CountingChatObserver {
    changes: Arc<AtomicUsize>,
}

impl StateObserver for CountingChatObserver {
    fn changed(&self) {
        self.changes.fetch_add(1, Ordering::Relaxed);
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }

    pred()
}

#[test]
fn mobile_core_e2e_web_pairing_temporary_ws_archive_delete_and_recent_transcript_rows() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
    let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

    let host_rt = TokioBuilder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let (
        host,
        runtime,
        main_chat_id,
        archived_chat_id,
        closed_chat_id,
        side_chat_id,
        web_pairing_url,
    ) = host_rt.block_on(async {
        let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
            db.clone(),
            Arc::clone(&blobs),
            Arc::clone(&html_renders),
            MockHarness::registry_with_default_profiles(),
        ))
        .await
        .unwrap();
        let providers = runtime.ensure_default_providers().await.unwrap();
        let provider = providers.first().cloned().unwrap();

        let normal_ws = WorkspaceConfig {
            id: WorkspaceId::from("ws-main"),
            name: "NiuMaDev".to_string(),
            root_path: dir.path().to_string_lossy().into_owned(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: Some(provider.id.clone()),
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: false,
            pinned: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        };

        let temp_ws = WorkspaceConfig {
            id: WorkspaceId::from("ws-temp"),
            name: "Scratch Pad".to_string(),
            root_path: dir.path().join("scratch").to_string_lossy().into_owned(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: Some(provider.id.clone()),
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: true,
            pinned: false,
            created_at_ms: 110,
            updated_at_ms: 110,
        };

        runtime.upsert_workspace(&normal_ws, Some(0)).await.unwrap();
        runtime.upsert_workspace(&temp_ws, Some(1)).await.unwrap();

        let main_chat = runtime
            .create_local_chat(
                &normal_ws.id,
                &provider,
                normal_ws.root_path.clone(),
                Some("iOS Sync Showcase".to_string()),
            )
            .await
            .unwrap();

        let archived_chat = runtime
            .create_local_chat(
                &temp_ws.id,
                &provider,
                temp_ws.root_path.clone(),
                Some("Archived Scratch".to_string()),
            )
            .await
            .unwrap();

        runtime
            .set_chat_lifecycle(&archived_chat.chat_id, ChatLifecycle::Archived)
            .await
            .unwrap();

        let closed_chat = runtime
            .create_local_chat(
                &normal_ws.id,
                &provider,
                normal_ws.root_path.clone(),
                Some("Closed History Tab".to_string()),
            )
            .await
            .unwrap();
        runtime.close_chat(&closed_chat.chat_id).await;
        let side_chat = runtime
            .create_side_chat(&main_chat.chat_id, Some("Side Inquiry".to_string()))
            .await
            .unwrap();

        // Seed rich transcript rows covering all recent v3 desktop features.
        let items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-1"),
                turn: 1,
                text: "Inspect MCP tools and summarize".to_string(),
                text_bytes: None,
                text_omitted: false,
                attachments: Vec::new(),
                references: None,
                async_question_replies: None,
                created_at_ms: 1000,
            })),
            TranscriptItem::ToolCall(Arc::new(ToolCallItem {
                id: TranscriptItemId::from("tc-1"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-mcp-1"),
                name: "mcp__github__search_issues".to_string(),
                title: "Search GitHub issues".to_string(),
                tool_type: ToolCallType::Search,
                status: ToolCallStatus::Completed,
                locations: Vec::new(),
                diffs: None,
                images: None,
                html_render: None,
                input_text: Some(Arc::from(
                    "{\"query\":\"ios companion\",\"state\":\"open\"}",
                )),
                input_bytes: None,
                input_omitted: false,
                output_text: Some(Arc::from("Found 2 matching issues")),
                output_bytes: None,
                output_omitted: false,
                exit_code: None,
                input_summary: None,
                local_image_paths: None,
                mcp_target: None,
                is_internal_progress: false,
                focus_label: None,
                created_at_ms: 1100,
            })),
            TranscriptItem::QuestionAnswer(Box::new(QuestionAnswerItem {
                id: TranscriptItemId::from("qa-1"),
                turn: 1,
                request_type: QuestionAnswerRequestType::Form,
                title: Some("Release scope".to_string()),
                entries: vec![
                    QuestionAnswerReceiptEntry {
                        question: "Target platform?".to_string(),
                        answer: "iOS".to_string(),
                        skipped: None,
                    },
                    QuestionAnswerReceiptEntry {
                        question: "Optional free-form answer to: Target platform?".to_string(),
                        answer: "Include iPad split view".to_string(),
                        skipped: None,
                    },
                ],
                outcome: QuestionAnswerOutcome::Answered,
                url: None,
                display_host: None,
                elicitation_id: None,
                completed_at_ms: Some(1200),
                created_at_ms: 1200,
            })),
            TranscriptItem::Notice(Box::new(NoticeItem {
                id: TranscriptItemId::from("n-compact"),
                turn: 1,
                level: NoticeLevel::Info,
                notice_type: NoticeType::ContextCompacted,
                message: "Context compacted".to_string(),
                created_at_ms: 1250,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-1"),
                turn: 1,
                text: "Everything is synced and verified.".to_string(),
                text_bytes: None,
                text_omitted: false,
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1300,
            })),
            TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                id: TranscriptItemId::from("ts-1"),
                turn: 1,
                status: TurnOutcome::Completed,
                started_at_ms: 1000,
                ended_at_ms: 1350,
                duration_ms: 350,
                plan: Some(vec![
                    PlanStep {
                        content: "Sync Web pairing QR".to_string(),
                        status: PlanStepStatus::Completed,
                        priority: None,
                    },
                    PlanStep {
                        content: "Render MCP input & dividers".to_string(),
                        status: PlanStepStatus::Completed,
                        priority: None,
                    },
                ]),
                created_at_ms: 1350,
            })),
            TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                id: TranscriptItemId::from("ts-2"),
                turn: 2,
                status: TurnOutcome::Cancelled,
                started_at_ms: 1400,
                ended_at_ms: 1500,
                duration_ms: 100,
                plan: None,
                created_at_ms: 1500,
            })),
        ];

        let main_chat_id_write = main_chat.chat_id.clone();
        db.write(move |db| db.append_transcript_items(&main_chat_id_write, 0, &items))
            .await
            .unwrap();

        let host = RemoteHostService::start_with_options(
            Arc::clone(&runtime),
            "3.0.56-test".to_string(),
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            false,
        )
        .await
        .unwrap();

        let status = host
            .update_config(RemoteHostConfigUpdate {
                enabled: Some(true),
                device_name: Some("Loopback Studio".to_string()),
                lan_enabled: Some(true),
                lan_port: Some(47493),
                lan_announce: Some(false),
                ..RemoteHostConfigUpdate::default()
            })
            .await
            .unwrap();
        assert!(status.enabled);

        let pairing = host.start_pairing().await.unwrap();
        let web_url = pairing
            .web_pairing_url
            .expect("web pairing URL should be generated");

        (
            host,
            runtime,
            main_chat.chat_id,
            archived_chat.chat_id,
            closed_chat.chat_id,
            side_chat.chat_id,
            web_url,
        )
    });

    // Boot real `MobileCore` and pair using the Web pairing URL (`https://nmd.f32.io/#pair=...`).
    let core_changes = Arc::new(AtomicUsize::new(0));
    let mobile_dir = dir.path().join("mobile-state");

    let core = MobileCore::new(
        mobile_dir.to_string_lossy().into_owned(),
        "Test iPhone 18 Pro".to_string(),
        "ios".to_string(),
        "3.0.56".to_string(),
        Box::new(CountingCoreObserver {
            changes: Arc::clone(&core_changes),
        }),
    )
    .unwrap();
    let paired: Value = serde_json::from_str(&core.pair_json(web_pairing_url).unwrap()).unwrap();
    let host_id = paired["hostId"].as_str().unwrap().to_string();

    assert_eq!(paired["hostName"], "Loopback Studio");

    // Wait until connected over LAN and host data synced.
    assert!(
        wait_until(Duration::from_secs(5), || {
            let hosts: Value = serde_json::from_str(&core.paired_hosts_json()).unwrap();

            hosts.as_array().is_some_and(|list| {
                list.iter()
                    .any(|h| h["hostId"] == host_id && h["status"]["kind"] == "online_lan")
            }) && core.workspaces(host_id.clone()).len() == 2
                && core.chats(host_id.clone()).len() == 2
        }),
        "mobile core should come online and sync workspaces & chats"
    );

    let workspaces = core.workspaces(host_id.clone());
    let temp_ws = workspaces.iter().find(|w| w.id == "ws-temp").unwrap();
    let main_ws = workspaces.iter().find(|w| w.id == "ws-main").unwrap();
    assert!(temp_ws.temporary);
    assert!(!main_ws.temporary);

    let chats = core.chats(host_id.clone());
    assert!(
        chats.iter().all(|c| c.chat_id != closed_chat_id.as_str()),
        "closed chats must not appear in remote chat list"
    );
    assert!(
        chats.iter().all(|c| c.chat_id != side_chat_id.as_str()),
        "side chats must not appear in remote chat list"
    );

    let archived_summary = chats
        .iter()
        .find(|c| c.chat_id == archived_chat_id.as_str())
        .unwrap();
    assert!(archived_summary.is_archived);
    assert_eq!(archived_summary.lifecycle, "archived");

    // Reopening a closed chat adds it to the remote list; closing removes it again.
    host_rt.block_on(async {
        runtime
            .set_chat_lifecycle(&closed_chat_id, ChatLifecycle::Open)
            .await
            .unwrap();
    });

    assert!(
        wait_until(Duration::from_secs(5), || {
            core.chats(host_id.clone())
                .iter()
                .find(|c| c.chat_id == closed_chat_id.as_str())
                .is_some_and(|c| !c.is_archived && c.lifecycle == "open")
        }),
        "reopened chat should appear in remote chat list"
    );

    core.close_chat(host_id.clone(), closed_chat_id.as_str().to_string())
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(5), || {
            core.chats(host_id.clone())
                .iter()
                .all(|c| c.chat_id != closed_chat_id.as_str())
        }),
        "closing a chat should remove it from remote chat list"
    );

    // Promoting a side chat to main makes it visible on remote clients.
    host_rt.block_on(async {
        runtime.promote_side_chat(&side_chat_id).await.unwrap();
    });

    assert!(
        wait_until(Duration::from_secs(5), || {
            core.chats(host_id.clone())
                .iter()
                .find(|c| c.chat_id == side_chat_id.as_str())
                .is_some_and(|c| !c.is_archived && c.lifecycle == "open")
        }),
        "promoted side chat should appear in remote chat list"
    );

    // Test unarchive -> archive -> delete round-trips!
    core.unarchive_chat(host_id.clone(), archived_chat_id.as_str().to_string())
        .unwrap();
    core.refresh_all();

    assert!(
        wait_until(Duration::from_secs(5), || {
            core.chats(host_id.clone())
                .iter()
                .find(|c| c.chat_id == archived_chat_id.as_str())
                .is_some_and(|c| !c.is_archived && c.lifecycle == "open")
        }),
        "chat should become open after unarchive"
    );

    core.archive_chat(host_id.clone(), archived_chat_id.as_str().to_string())
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(5), || {
            core.chats(host_id.clone())
                .iter()
                .find(|c| c.chat_id == archived_chat_id.as_str())
                .is_some_and(|c| c.is_archived)
        }),
        "chat should return to archived"
    );

    core.delete_chat(host_id.clone(), archived_chat_id.as_str().to_string())
        .unwrap();

    assert!(
        core.chats(host_id.clone())
            .iter()
            .all(|c| c.chat_id != archived_chat_id.as_str())
    );

    // Open main chat and inspect render_state_json().
    let chat_changes = Arc::new(AtomicUsize::new(0));

    let session = core
        .open_chat(
            host_id.clone(),
            main_chat_id.as_str().to_string(),
            Box::new(CountingChatObserver {
                changes: Arc::clone(&chat_changes),
            }),
        )
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(5), || {
            let val: Value = serde_json::from_str(&session.render_state_json()).unwrap();

            val["rows"].as_array().is_some_and(|rows| !rows.is_empty())
        }),
        "chat session should load seeded transcript rows"
    );

    let payload: Value = serde_json::from_str(&session.render_state_json()).unwrap();
    let rows = payload["rows"].as_array().unwrap();

    // Verify ToolCall.inputText survived full host -> transport -> replica -> mobile JSON pipeline.
    let has_mcp_input = rows.iter().any(|row| {
        row["kind"] == "single_tool_call"
            && row["item"]["inputText"]
                .as_str()
                .is_some_and(|s| s.contains("ios companion"))
    });

    assert!(
        has_mcp_input,
        "expected ToolCall inputText in rows: {rows:?}"
    );

    // Verify QuestionAnswer receipt normalized companion freeform entry.
    let qa_row = rows
        .iter()
        .find(|row| row["kind"] == "question_answer")
        .expect("expected question_answer row");
    let qa_entries = qa_row["item"]["entries"].as_array().unwrap();
    assert_eq!(qa_entries.len(), 1);
    assert_eq!(
        qa_entries[0]["answer"],
        "iOS, Include iPad split view (write-in)"
    );

    // Verify ContextCompacted noticeType.
    let has_compact_notice = rows
        .iter()
        .any(|row| row["kind"] == "notice" && row["item"]["noticeType"] == "context_compacted");
    assert!(has_compact_notice, "expected context_compacted notice");

    // Verify TurnStatus settled plan and interrupted (cancelled) row.
    let has_settled_plan = rows.iter().any(|row| {
        row["kind"] == "turn_status"
            && row["item"]["plan"]
                .as_array()
                .is_some_and(|steps| steps.len() == 2)
    });
    assert!(has_settled_plan, "expected settled plan in TurnStatus");
    let has_interrupted = rows
        .iter()
        .any(|row| row["kind"] == "turn_status" && row["item"]["status"] == "cancelled");
    assert!(has_interrupted, "expected cancelled TurnStatus row");
    session.detach();

    // Simulate backgrounded/cold-start open (e.g., tapping a push notification before reconnect):
    // opening the chat while disconnected should stay loading without flashing a disconnect error,
    // then attach automatically once the host comes back online.
    core.set_app_phase(AppPhase::Background);

    assert!(
        wait_until(Duration::from_secs(3), || {
            let hosts: Value = serde_json::from_str(&core.paired_hosts_json()).unwrap();

            hosts.as_array().is_some_and(|list| {
                list.iter()
                    .any(|h| h["hostId"] == host_id && h["status"]["kind"] == "disconnected")
            })
        }),
        "mobile core should disconnect when backgrounded"
    );

    let cold_changes = Arc::new(AtomicUsize::new(0));

    let cold_session = core
        .open_chat(
            host_id.clone(),
            main_chat_id.as_str().to_string(),
            Box::new(CountingChatObserver {
                changes: Arc::clone(&cold_changes),
            }),
        )
        .unwrap();

    // Give the background initial_attach task time to settle while still disconnected.
    thread::sleep(Duration::from_millis(100));
    let pending_payload: Value = serde_json::from_str(&cold_session.render_state_json()).unwrap();
    assert_eq!(pending_payload["isLoading"], Value::Bool(true));
    assert!(
        pending_payload["errorMessage"].is_null(),
        "opening a chat while connecting/disconnected should not flash an error: {pending_payload:?}"
    );
    core.set_app_phase(AppPhase::Active);

    assert!(
        wait_until(Duration::from_secs(5), || {
            let val: Value = serde_json::from_str(&cold_session.render_state_json()).unwrap();

            val["isLoading"] == Value::Bool(false)
                && val["errorMessage"].is_null()
                && val["rows"].as_array().is_some_and(|rows| !rows.is_empty())
        }),
        "chat opened before reconnect should attach automatically once host returns online"
    );

    cold_session.detach();
    core.shutdown();
    host_rt.block_on(async move {
        host.shutdown();
        drop(runtime);
    });
}

#[test]
fn mobile_core_e2e_workspace_fs_streaming_transfer_and_git() {
    use std::fs;
    use std::process::Command as StdCommand;

    let dir = tempdir().unwrap();
    let ws_root = dir.path().join("repo");
    fs::create_dir_all(&ws_root).unwrap();

    let run_git = |args: &[&str]| {
        let status = StdCommand::new("git")
            .current_dir(&ws_root)
            .args(args)
            .status()
            .expect("git installed");
        assert!(status.success(), "git {args:?} failed");
    };

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "ios@niumadev.local"]);
    run_git(&["config", "user.name", "iOS Test"]);
    fs::write(ws_root.join("notes.txt"), "hello mobile\n").unwrap();
    run_git(&["add", "notes.txt"]);
    run_git(&["commit", "-m", "init"]);

    let db = Database::open_in_memory().unwrap();
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
    let html_renders = Arc::new(HtmlRenderStore::open(dir.path().join("html")).unwrap());

    let host_rt = TokioBuilder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let (host, runtime, pairing_uri) = host_rt.block_on(async {
        let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
            db.clone(),
            Arc::clone(&blobs),
            Arc::clone(&html_renders),
            MockHarness::registry_with_default_profiles(),
        ))
        .await
        .unwrap();

        let provider = runtime
            .ensure_default_providers()
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();

        let ws = WorkspaceConfig {
            id: WorkspaceId::from("ws-mobile-fs"),
            name: "Mobile Repo".to_string(),
            root_path: ws_root.to_string_lossy().into_owned(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: Some(provider.id.clone()),
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: false,
            pinned: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        };
        runtime.upsert_workspace(&ws, Some(0)).await.unwrap();

        let _chat = runtime
            .create_local_chat(
                &ws.id,
                &provider,
                ws.root_path.clone(),
                Some("Mobile FS Chat".to_string()),
            )
            .await
            .unwrap();

        let host = RemoteHostService::start_with_options(
            Arc::clone(&runtime),
            "3.9.0-test".to_string(),
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            false,
        )
        .await
        .unwrap();

        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        host.update_config(RemoteHostConfigUpdate {
            enabled: Some(true),
            device_name: Some("Mobile FS Host".to_string()),
            lan_enabled: Some(true),
            lan_port: Some(port),
            lan_announce: Some(false),
            ..RemoteHostConfigUpdate::default()
        })
        .await
        .unwrap();

        let pairing = host.start_pairing().await.unwrap();
        (host, runtime, pairing.pairing_uri)
    });

    let mobile_dir = tempdir().unwrap();
    let changes = Arc::new(AtomicUsize::new(0));

    let core = MobileCore::new(
        mobile_dir.path().to_string_lossy().into_owned(),
        "iPhone Test".to_string(),
        "ios".to_string(),
        "3.9.0".to_string(),
        Box::new(CountingCoreObserver {
            changes: Arc::clone(&changes),
        }),
    )
    .unwrap();

    let paired_json = core.pair_json(pairing_uri).unwrap();
    let paired_val: Value = serde_json::from_str(&paired_json).unwrap();
    let host_id = paired_val["hostId"].as_str().unwrap().to_string();

    assert!(
        wait_until(Duration::from_secs(5), || {
            let hosts: Value = serde_json::from_str(&core.paired_hosts_json()).unwrap();

            hosts.as_array().is_some_and(|list| {
                list.iter().any(|h| {
                    h["hostId"].as_str() == Some(host_id.as_str())
                        && h["status"]["kind"].as_str() == Some("online_lan")
                })
            }) && !core.workspaces(host_id.clone()).is_empty()
        }),
        "mobile core should connect online"
    );

    // 1. Workspace list exposes live git_branch via UniFFI WorkspaceRecord.
    let workspaces = core.workspaces(host_id.clone());
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].git_branch.as_deref(), Some("main"));

    // 2. FsReadText + FsWriteText + FsListDir via MobileCore UniFFI methods.
    let read_val: Value = serde_json::from_str(
        &core
            .fs_read_text_json(
                host_id.clone(),
                "ws-mobile-fs".to_string(),
                "notes.txt".to_string(),
                None,
                None,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(read_val["text"].as_str(), Some("hello mobile\n"));
    let orig_hash = read_val["sha256"].as_str().unwrap().to_string();

    core.fs_write_text_json(
        host_id.clone(),
        "ws-mobile-fs".to_string(),
        "notes.txt".to_string(),
        "hello mobile\nupdated from phone\n".to_string(),
        Some(orig_hash),
    )
    .unwrap();

    // 3. Streaming file upload & download via MobileCore UniFFI methods.
    let phone_src = mobile_dir.path().join("photo.bin");
    let phone_bytes = vec![0x42u8; 512 * 1024];
    fs::write(&phone_src, &phone_bytes).unwrap();

    let up_res = core
        .fs_upload_file(
            host_id.clone(),
            "ws-mobile-fs".to_string(),
            "uploads/photo.bin".to_string(),
            phone_src.to_string_lossy().into_owned(),
        )
        .unwrap();
    assert_eq!(up_res.byte_length, phone_bytes.len() as u64);

    let phone_dst = mobile_dir.path().join("downloaded.bin");

    let dl_res = core
        .fs_download_file(
            host_id.clone(),
            "ws-mobile-fs".to_string(),
            "uploads/photo.bin".to_string(),
            phone_dst.to_string_lossy().into_owned(),
        )
        .unwrap();
    assert_eq!(dl_res.sha256, up_res.sha256);
    assert_eq!(fs::read(&phone_dst).unwrap(), phone_bytes);

    // 4. Git status + diff + stage + commit via MobileCore UniFFI methods.
    let git_status: Value = serde_json::from_str(
        &core
            .workspace_git_status_json(host_id.clone(), "ws-mobile-fs".to_string())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(git_status["isRepo"], Value::Bool(true));
    assert_eq!(git_status["branch"].as_str(), Some("main"));

    let git_diff: Value = serde_json::from_str(
        &core
            .workspace_git_diff_json(
                host_id.clone(),
                "ws-mobile-fs".to_string(),
                Some("notes.txt".to_string()),
                Some(false),
                None,
                None,
            )
            .unwrap(),
    )
    .unwrap();

    assert!(
        git_diff["diff"]
            .as_str()
            .unwrap()
            .contains("+updated from phone")
    );

    let stage_out: Value = serde_json::from_str(
        &core
            .workspace_git_action_json(
                host_id.clone(),
                "ws-mobile-fs".to_string(),
                "stage".to_string(),
                vec!["notes.txt".to_string()],
                None,
                None,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stage_out["ok"], Value::Bool(true));

    let commit_out: Value = serde_json::from_str(
        &core
            .workspace_git_action_json(
                host_id.clone(),
                "ws-mobile-fs".to_string(),
                "commit".to_string(),
                Vec::new(),
                Some("feat: mobile edit".to_string()),
                None,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(commit_out["ok"], Value::Bool(true));

    // 5. Workbench UniFFI calls: FTS search, diagnostics, MCP list, and paired peers.
    let diag_val: Value =
        serde_json::from_str(&core.workbench_diagnostics_json(host_id.clone()).unwrap()).unwrap();
    assert_eq!(diag_val["workspaceCount"].as_u64(), Some(1));
    assert_eq!(diag_val["connectedDeviceCount"].as_u64(), Some(1));

    let mcp_cmd_json = r#"{"op":"mcp_server_upsert","name":"mobile-docs","scope":"global","transport":"stdio","command":"echo","args":["ok"],"enabled":true}"#;

    let mcp_created: Value = serde_json::from_str(
        &core
            .workbench_command_json(host_id.clone(), mcp_cmd_json.to_string())
            .unwrap(),
    )
    .unwrap();
    let mcp_id = mcp_created["id"].as_str().unwrap().to_string();

    let mcp_list: Value =
        serde_json::from_str(&core.mcp_server_list_json(host_id.clone(), None).unwrap()).unwrap();
    assert_eq!(mcp_list.as_array().map(Vec::len), Some(1));

    core.mcp_server_delete(host_id.clone(), mcp_id).unwrap();

    let peers_val: Value =
        serde_json::from_str(&core.remote_peers_list_json(host_id.clone()).unwrap()).unwrap();
    assert_eq!(peers_val.as_array().map(Vec::len), Some(1));

    let search_val: Value = serde_json::from_str(
        &core
            .chats_search_json(host_id, "FS Chat".to_string(), None, Some(10))
            .unwrap(),
    )
    .unwrap();

    assert!(
        search_val["hits"]
            .as_array()
            .is_some_and(|hits| !hits.is_empty())
    );

    core.shutdown();
    host_rt.block_on(async move {
        host.shutdown();
        drop(runtime);
    });
}
