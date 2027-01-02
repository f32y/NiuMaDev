//! Local loopback NiuMaDev v3 remote host seeded with showcase workspaces and chats
//! for live iOS Simulator integration testing.
//!
//! Run: `cargo run -p nmd_mobile --example ios_sim_host`

#![cfg(not(target_os = "ios"))]

use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::{env, fs};

use nmd_base::id::{ToolCallId, TranscriptItemId, WorkspaceId};
use nmd_chat::harness::HarnessRegistryInit;
use nmd_chat::runtime::{ChatRuntime, ChatRuntimeConfig};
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
use tempfile::tempdir;
use tokio::signal;

#[tokio::main]
async fn main() {
    let port: u16 = env::var("NMD_SIM_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(47495);
    let uri_file =
        env::var("NMD_SIM_URI_FILE").unwrap_or_else(|_| "/tmp/nmd-sim-host-uri.txt".to_string());
    let dir = tempdir().expect("tempdir");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("html renders"));

    let harnesses = nmd_agent_backends::builtin_registry(HarnessRegistryInit::default());

    let runtime = ChatRuntime::start(ChatRuntimeConfig::new(
        db.clone(),
        Arc::clone(&blobs),
        Arc::clone(&html_renders),
        harnesses,
    ))
    .await
    .expect("start runtime");
    let providers = runtime.ensure_default_providers().await.expect("providers");
    let provider = providers.first().cloned().expect("default provider");

    let main_ws = WorkspaceConfig {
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
        created_at_ms: 1_733_920_000_000,
        updated_at_ms: 1_733_920_000_000,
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
        created_at_ms: 1_733_920_100_000,
        updated_at_ms: 1_733_920_100_000,
    };

    runtime
        .upsert_workspace(&main_ws, Some(0))
        .await
        .expect("upsert main workspace");
    runtime
        .upsert_workspace(&temp_ws, Some(1))
        .await
        .expect("upsert temp workspace");

    let showcase = runtime
        .create_local_chat(
            &main_ws.id,
            &provider,
            main_ws.root_path.clone(),
            Some("iOS Sync Showcase".to_string()),
        )
        .await
        .expect("create showcase chat");

    let _scratch_active = runtime
        .create_local_chat(
            &temp_ws.id,
            &provider,
            temp_ws.root_path.clone(),
            Some("Quick Follow-up".to_string()),
        )
        .await
        .expect("create temp chat");

    let archived = runtime
        .create_local_chat(
            &temp_ws.id,
            &provider,
            temp_ws.root_path.clone(),
            Some("Archived Scratch".to_string()),
        )
        .await
        .expect("create archived chat");

    runtime
        .set_chat_lifecycle(&archived.chat_id, ChatLifecycle::Archived)
        .await
        .expect("archive chat");

    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-1"),
            turn: 1,
            text: "Inspect MCP tools, summarize the plan, and verify iOS transcript rendering."
                .to_string(),
            text_bytes: None,
            text_omitted: false,
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms: 1_733_920_200_000,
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
                "{\n  \"query\": \"ios companion\",\n  \"state\": \"open\"\n}",
            )),
            input_bytes: None,
            input_omitted: false,
            output_text: Some(Arc::from(
                "Found 2 matching issues:\n#128 Liquid Glass composer\n#142 Web pairing QR",
            )),
            output_bytes: None,
            output_omitted: false,
            exit_code: None,
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: 1_733_920_210_000,
        })),
        TranscriptItem::QuestionAnswer(Box::new(QuestionAnswerItem {
            id: TranscriptItemId::from("qa-1"),
            turn: 1,
            request_type: QuestionAnswerRequestType::Form,
            title: Some("Release scope".to_string()),
            entries: vec![
                QuestionAnswerReceiptEntry {
                    question: "Which target should we verify first?".to_string(),
                    answer: "iOS Simulator".to_string(),
                    skipped: None,
                },
                QuestionAnswerReceiptEntry {
                    question:
                        "Optional free-form answer to: Which target should we verify first?"
                            .to_string(),
                    answer: "Check dark/light & font scaling".to_string(),
                    skipped: None,
                },
            ],
            outcome: QuestionAnswerOutcome::Answered,
            url: None,
            display_host: None,
            elicitation_id: None,
            completed_at_ms: Some(1_733_920_220_000),
            created_at_ms: 1_733_920_220_000,
        })),
        TranscriptItem::Notice(Box::new(NoticeItem {
            id: TranscriptItemId::from("n-compact"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_type: NoticeType::ContextCompacted,
            message: "Context compacted".to_string(),
            created_at_ms: 1_733_920_230_000,
        })),
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a-1"),
            turn: 1,
            text: "## Sync Summary\n\nAll recent v3 features are live on iOS:\n- Web `#pair=` QR & clipboard support\n- Temporary workspace badge & archived chat management\n- Transcript font size stepper (11pt–24pt)\n\n```swift\nlet fontSize = AppModel.shared.transcriptFontSize\n```"
                .to_string(),
            text_bytes: None,
            text_omitted: false,
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: 1_733_920_240_000,
        })),
        TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
            id: TranscriptItemId::from("ts-1"),
            turn: 1,
            status: TurnOutcome::Completed,
            started_at_ms: 1_733_920_200_000,
            ended_at_ms: 1_733_920_250_000,
            duration_ms: 50_000,
            plan: Some(vec![
                PlanStep {
                    content: "Sync Web pairing URL & QR scanner".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
                PlanStep {
                    content: "Render MCP input, dividers, and settled plans".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
                PlanStep {
                    content: "Verify live on iOS Simulator".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
            ]),
            created_at_ms: 1_733_920_250_000,
        })),
        TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
            id: TranscriptItemId::from("ts-2"),
            turn: 2,
            status: TurnOutcome::Cancelled,
            started_at_ms: 1_733_920_260_000,
            ended_at_ms: 1_733_920_265_000,
            duration_ms: 5_000,
            plan: None,
            created_at_ms: 1_733_920_265_000,
        })),
    ];

    let showcase_chat_id = showcase.chat_id.clone();
    db.write(move |db| db.append_transcript_items(&showcase_chat_id, 0, &items))
        .await
        .expect("seed transcript items");

    let host = RemoteHostService::start_with_options(
        Arc::clone(&runtime),
        "3.0.56-sim".to_string(),
        Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        false,
    )
    .await
    .expect("start remote host");

    host.update_config(RemoteHostConfigUpdate {
        enabled: Some(true),
        device_name: Some("Studio Mac (Sim)".to_string()),
        lan_enabled: Some(true),
        lan_port: Some(port),
        lan_announce: Some(false),
        ..RemoteHostConfigUpdate::default()
    })
    .await
    .expect("configure remote host");

    let pairing = host.start_pairing().await.expect("start pairing");
    let web_url = pairing
        .web_pairing_url
        .clone()
        .unwrap_or_else(|| pairing.pairing_uri.clone());
    fs::write(&uri_file, &web_url).expect("write pairing uri file");
    println!("PAIRING_URI={web_url}");
    println!("NATIVE_URI={}", pairing.pairing_uri);
    let _ = io::stdout().flush();

    let _ = signal::ctrl_c().await;
    host.shutdown();
}
