use nmd_protocol::chat::{
    BackgroundTaskKind, BackgroundTaskStatus, ChatPatch, ChatPhase, ChatSnapshot, NoticeItem,
    NoticeKind, NoticeLevel, PrecomputedToolDiff, QuestionAnswerOutcome, QuestionAnswerRequestKind,
    SubagentStatus, ToolCallKind, ToolCallStatus, ToolDiff, ToolDiffChangeKind, ToolDiffHunk,
    TranscriptItem, TurnOutcome, ViewOp, ViewSlotPatch, build_conversation_outline_entries,
    derive_last_model_activity_at_ms, extract_html_render_ref_from_tool_output,
    format_assistant_reply_preview,
};
use nmd_protocol::id::{ChatId, McpServerId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_protocol::mcp::{McpServerConfig, McpServerScope, McpServerTransport, McpTransportConfig};
use nmd_protocol::provider::{
    ClaudeProviderOptions, PromptCacheTtl, ProviderConfig, ProviderKind, ProviderOptions,
};
use nmd_protocol::state::{
    AppPreferences, AppPreferencesPatch, DesktopUiState, DesktopUiStatePatch, FontAntialiasing,
    ThemePreference, create_default_desktop_ui_state, create_default_preferences,
};
use nmd_protocol::theme::{
    builtin_themes, css_color_to_hex, is_safe_css_color, parse_theme_import_json,
    pick_contrast_foreground,
};
use serde_json::{Value, json};

#[test]
fn v2_chat_snapshot_and_patch_round_trip() {
    let raw_snapshot = json!({
        "sessionId": "sess-vec-1",
        "cursor": { "revision": 10, "startIndex": 4, "endIndex": 6, "totalItems": 6 },
        "items": [
            {
                "kind": "user_message",
                "id": "item-4",
                "turn": 2,
                "text": "Fix the login flow",
                "attachments": [],
                "createdAtMs": 1790000001000u64
            },
            {
                "kind": "assistant_message",
                "id": "item-5",
                "turn": 2,
                "text": "Sure, ",
                "streaming": true,
                "createdAtMs": 1790000001100u64
            }
        ],
        "slots": {
            "phase": "prompting",
            "title": "Login fix",
            "configOptions": [{
                "id": "model",
                "name": "Model",
                "type": "select",
                "currentValue": "claude-sonnet",
                "options": [
                    { "value": "claude-sonnet", "name": "Claude Sonnet" }
                ]
            }],
            "commands": [{ "name": "compact", "description": "Compact history" }],
            "plan": [{ "content": "Inspect auth", "status": "in_progress", "priority": "high" }],
            "pendingPermissions": [],
            "pendingQuestions": [],
            "pendingUrlElicitations": [],
            "usage": { "usedTokens": 1200, "windowTokens": 200000 },
            "lastError": null,
            "supportsImages": true,
            "queuedPrompts": [],
            "queuePausedReason": null,
            "steeringMode": "prompt_inject",
            "activeTurnStartedAtMs": 1790000001000u64,
            "lastModelActivityAtMs": 1790000001100u64
        }
    });

    let snapshot: ChatSnapshot = serde_json::from_value(raw_snapshot).unwrap();

    assert_eq!(snapshot.chat_id, ChatId::from("sess-vec-1"));
    assert_eq!(snapshot.slots.phase, ChatPhase::Prompting);
    assert_eq!(
        derive_last_model_activity_at_ms(&snapshot.items),
        Some(1790000001100)
    );

    let reserialized = serde_json::to_value(&snapshot).unwrap();

    assert_eq!(reserialized["sessionId"], "sess-vec-1");
    assert_eq!(reserialized["slots"]["phase"], "prompting");

    let raw_patch = json!({
        "sessionId": "sess-vec-1",
        "fromRevision": 10,
        "toRevision": 11,
        "ops": [
            { "op": "append_text", "itemId": "item-5", "delta": "looking into it." },
            { "op": "set_streaming", "itemId": "item-5", "streaming": false },
            { "op": "replace_slot", "slot": { "key": "phase", "value": "awaiting_permission" } },
            { "op": "replace_slot", "slot": { "key": "lastError", "value": null } }
        ]
    });

    let patch: ChatPatch = serde_json::from_value(raw_patch.clone()).unwrap();

    assert_eq!(patch.chat_id, ChatId::from("sess-vec-1"));
    assert!(matches!(patch.ops[0], ViewOp::AppendText { .. }));
    assert!(matches!(
        patch.ops[2],
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::AwaitingPermission)
        }
    ));
    assert_eq!(serde_json::to_value(&patch).unwrap(), raw_patch);
}

#[test]
fn all_nine_transcript_item_variants_decode_v2_json() {
    let sha = "a".repeat(64);

    let raw_items = vec![
        json!({
            "kind": "user_message",
            "id": "i1",
            "turn": 1,
            "text": "Hello",
            "attachments": [{ "blobId": sha, "mediaType": "image/png", "byteLength": 128 }],
            "createdAtMs": 10
        }),
        json!({
            "kind": "assistant_message",
            "id": "i2",
            "turn": 1,
            "text": "```rs\nfn main() {}\n```\nDone with **fix**.",
            "streaming": true,
            "createdAtMs": 20
        }),
        json!({
            "kind": "thought",
            "id": "i3",
            "turn": 1,
            "text": "Checking files",
            "streaming": false,
            "createdAtMs": 30
        }),
        json!({
            "kind": "tool_call",
            "id": "i4",
            "turn": 1,
            "toolCallId": "tc-1",
            "name": "niumaterm_ui__html_render",
            "title": "Render chart",
            "toolKind": "other",
            "status": "completed",
            "locations": [{ "path": "src/main.rs", "line": 4 }],
            "htmlRender": { "renderId": sha, "title": "Chart", "height": 320, "byteLength": 512 },
            "outputText": format!("{{\"htmlRender\":{{\"renderId\":\"{sha}\",\"title\":\"Chart\",\"height\":320,\"byteLength\":512}}}}"),
            "exitCode": 0,
            "createdAtMs": 40
        }),
        json!({
            "kind": "question_answer",
            "id": "i5",
            "turn": 1,
            "requestKind": "form",
            "entries": [{ "question": "Port?", "answer": "8080" }],
            "outcome": "answered",
            "createdAtMs": 50
        }),
        json!({
            "kind": "notice",
            "id": "i6",
            "turn": 1,
            "level": "warning",
            "message": "Rate limited",
            "createdAtMs": 60
        }),
        json!({
            "kind": "turn_status",
            "id": "i7",
            "turn": 1,
            "status": "completed",
            "startedAtMs": 10,
            "endedAtMs": 70,
            "durationMs": 60,
            "createdAtMs": 70
        }),
        json!({
            "kind": "subagent",
            "id": "i8",
            "turn": 1,
            "subagentId": "sub-1",
            "label": "Researcher",
            "status": "completed",
            "startedAtMs": 15,
            "settledAtMs": 55,
            "canStop": false,
            "hasTranscript": true,
            "createdAtMs": 15
        }),
        json!({
            "kind": "background_task",
            "id": "i9",
            "turn": 1,
            "taskId": "bg-1",
            "groupId": "grp-2",
            "taskKind": "command",
            "label": "cargo test",
            "status": "running",
            "startedAtMs": 16,
            "canStop": true,
            "hasOutput": true,
            "createdAtMs": 16
        }),
    ];

    let decoded: Vec<TranscriptItem> = raw_items
        .into_iter()
        .map(|val| serde_json::from_value(val).unwrap())
        .collect();

    assert_eq!(decoded.len(), 9);
    assert!(matches!(
        &decoded[3],
        TranscriptItem::ToolCall(tool)
            if tool.tool_kind == ToolCallKind::Other && tool.status == ToolCallStatus::Completed
    ));
    assert!(matches!(
        &decoded[4],
        TranscriptItem::QuestionAnswer(qa)
            if qa.request_kind == QuestionAnswerRequestKind::Form
                && qa.outcome == QuestionAnswerOutcome::Answered
    ));
    assert!(matches!(
        &decoded[5],
        TranscriptItem::Notice(notice)
            if notice.level == NoticeLevel::Warning && notice.notice_kind == NoticeKind::General
    ));
    assert!(
        matches!(&decoded[6], TranscriptItem::TurnStatus(status) if status.status == TurnOutcome::Completed)
    );
    assert!(
        matches!(&decoded[7], TranscriptItem::Subagent(sub) if sub.summary.status == SubagentStatus::Completed)
    );
    assert!(matches!(
        &decoded[8],
        TranscriptItem::BackgroundTask(task)
            if task.task_kind == BackgroundTaskKind::Command
                && task.status == BackgroundTaskStatus::Running
    ));

    let indexed: Vec<(usize, &TranscriptItem)> = decoded.iter().enumerate().collect();
    let outline = build_conversation_outline_entries(&indexed);

    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0].user_preview, "Hello");
    assert_eq!(
        outline[0].assistant_preview.as_deref(),
        Some("Done with fix.")
    );

    let extracted = extract_html_render_ref_from_tool_output(&format!(
        "prefix {{\"htmlRender\":{{\"renderId\":\"{sha}\",\"title\":\"Chart\",\"height\":320,\"byteLength\":512}}}}"
    ));

    assert_eq!(extracted.unwrap().render_id.as_str(), sha);
    assert_eq!(
        format_assistant_reply_preview("```rust\ncode\n```\nSummary line", 80).as_deref(),
        Some("Summary line")
    );
}

#[test]
fn provider_and_mcp_json_match_v2_schema() {
    let provider = ProviderConfig {
        id: ProviderId::from("claude"),
        name: "Claude Code".to_string(),
        icon: "claude".to_string(),
        accent_color: Some("#f59e0b".to_string()),
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: "claude".to_string(),
            config_dir: String::new(),
            allow_bypass_permissions: false,
            extra_args: vec!["--verbose".to_string()],
            debug_log: false,
            custom_api: None,
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: Some(PromptCacheTtl::FiveMinutes),
        sort_order: 1,
    };

    let provider_json: Value = serde_json::to_value(&provider).unwrap();

    assert_eq!(provider_json["driver"], "claude");
    assert_eq!(provider_json["config"]["binaryPath"], "claude");
    assert_eq!(provider_json["promptCacheTtl"]["mode"], "5m");

    let decoded_provider: ProviderConfig = serde_json::from_value(provider_json).unwrap();

    assert_eq!(decoded_provider.kind(), ProviderKind::Claude);
    assert_eq!(decoded_provider, provider);

    let mcp = McpServerConfig {
        id: McpServerId::from("mcp-1"),
        name: "fs".to_string(),
        scope: McpServerScope::Workspace,
        workspace_id: Some(WorkspaceId::from("ws-1")),
        enabled: true,
        updated_at_ms: 100,
        transport: McpTransportConfig::Stdio {
            command: "npx".to_string(),
            args: vec!["-y".to_string()],
            env: Vec::new(),
        },
    };

    let mcp_json: Value = serde_json::to_value(&mcp).unwrap();

    assert_eq!(mcp_json["transport"], "stdio");
    assert_eq!(mcp_json["command"], "npx");

    let decoded_mcp: McpServerConfig = serde_json::from_value(mcp_json).unwrap();

    assert_eq!(decoded_mcp.transport.kind(), McpServerTransport::Stdio);
    assert_eq!(decoded_mcp, mcp);
}

#[test]
fn preferences_and_desktop_ui_json_round_trip() {
    let mut prefs: AppPreferences = create_default_preferences();

    let patch: AppPreferencesPatch = serde_json::from_value(json!({
        "theme": "dark",
        "accentColor": "#2563eb",
        "uiFontFamily": "Inter",
        "monoFontFamily": "Cascadia Mono",
        "fontAntialiasing": "grayscale",
        "fontSize": 16
    }))
    .unwrap();

    prefs.apply_patch(patch);

    assert_eq!(prefs.theme, ThemePreference::Dark);
    assert_eq!(prefs.accent_color.as_deref(), Some("#2563eb"));
    assert_eq!(prefs.ui_font_family.as_deref(), Some("Inter"));
    assert_eq!(prefs.mono_font_family.as_deref(), Some("Cascadia Mono"));
    assert_eq!(prefs.font_antialiasing, FontAntialiasing::Grayscale);
    assert_eq!(prefs.font_size, 16.0);

    let clear_patch: AppPreferencesPatch = serde_json::from_value(json!({
        "accentColor": null,
        "uiFontFamily": null,
        "monoFontFamily": null,
        "fontAntialiasing": "off"
    }))
    .unwrap();

    prefs.apply_patch(clear_patch);

    assert_eq!(prefs.accent_color, None);
    assert_eq!(prefs.ui_font_family, None);
    assert_eq!(prefs.mono_font_family, None);
    assert_eq!(prefs.font_antialiasing, FontAntialiasing::Off);

    let mut ui: DesktopUiState = create_default_desktop_ui_state();

    let ui_patch: DesktopUiStatePatch = serde_json::from_value(json!({
        "activeSessionId": "chat-42",
        "sidebarWidth": 300
    }))
    .unwrap();

    ui.apply_patch(ui_patch);

    assert_eq!(ui.active_chat_id, Some(ChatId::from("chat-42")));
    assert_eq!(
        serde_json::to_value(&ui).unwrap()["activeSessionId"],
        "chat-42"
    );
}

#[test]
fn theme_parsing_and_color_math_match_v2() {
    assert_eq!(builtin_themes().len(), 3);
    assert!(is_safe_css_color("oklch(0.62 0.21 255)"));
    assert!(!is_safe_css_color("url(https://evil.example)"));
    assert_eq!(css_color_to_hex("#abc").as_deref(), Some("#aabbcc"));
    assert_eq!(
        css_color_to_hex("rgb(15, 23, 42)").as_deref(),
        Some("#0f172a")
    );
    assert!(css_color_to_hex("oklch(0.6 0.2 250)").is_some());
    assert_eq!(pick_contrast_foreground("#ffffff"), "#0f172a");
    assert_eq!(pick_contrast_foreground("#0e1015"), "#ffffff");

    let shorthand = json!({
        "name": "Nord Custom",
        "appearance": "dark",
        "colors": {
            "bgApp": "#2e3440",
            "bgSidebar": "#242933",
            "bgPanel": "#3b4252",
            "fgPrimary": "#eceff4",
            "accent": "#88c0d0"
        }
    })
    .to_string();

    let parsed = parse_theme_import_json(&shorthand, false).unwrap();

    assert_eq!(parsed.id.as_str(), "nord-custom");
    assert!(parsed.variants.dark.is_some());
    assert!(parsed.variants.light.is_none());
}

#[test]
fn tool_diff_legacy_and_precomputed_round_trip() {
    let legacy_json = json!({
        "path": "src/main.rs",
        "oldText": "fn a() {}\n",
        "newText": "fn b() {}\n",
        "changeKind": "edited"
    });

    let legacy: ToolDiff = serde_json::from_value(legacy_json).unwrap();

    assert_eq!(legacy.path, "src/main.rs");
    assert_eq!(legacy.old_text.as_deref(), Some("fn a() {}\n"));
    assert_eq!(legacy.new_text, "fn b() {}\n");
    assert_eq!(legacy.change_kind, Some(ToolDiffChangeKind::Edited));
    assert_eq!(legacy.precomputed, None);

    let precomputed = ToolDiff {
        path: "src/huge.rs".to_string(),
        old_text: None,
        new_text: String::new(),
        change_kind: Some(ToolDiffChangeKind::Edited),
        truncated: None,
        precomputed: Some(PrecomputedToolDiff {
            added: 2,
            deleted: 1,
            content_hash: 0x0123_4567_89ab_cdef,
            hunks: vec![ToolDiffHunk {
                old_start: 4200,
                old_count: 3,
                new_start: 4200,
                new_count: 4,
                omitted_before: 4199,
                lines: vec![
                    " context".to_string(),
                    "-old".to_string(),
                    "+new1".to_string(),
                    "+new2".to_string(),
                ],
            }],
        }),
    };

    let encoded = serde_json::to_value(&precomputed).unwrap();

    assert!(encoded.get("oldText").is_none());
    assert_eq!(encoded["precomputed"]["added"], 2);
    assert_eq!(encoded["precomputed"]["hunks"][0]["omittedBefore"], 4199);

    let decoded: ToolDiff = serde_json::from_value(encoded).unwrap();

    assert_eq!(decoded, precomputed);
}

#[test]
fn notice_kind_serializes_without_colliding_with_transcript_tag() {
    let general = TranscriptItem::Notice(Box::new(NoticeItem {
        id: TranscriptItemId::from("n-gen"),
        turn: 1,
        level: NoticeLevel::Info,
        notice_kind: NoticeKind::General,
        message: "General note".to_string(),
        created_at_ms: 100,
    }));

    let general_json = serde_json::to_value(&general).unwrap();

    assert_eq!(general_json["kind"], "notice");
    assert!(general_json.get("noticeKind").is_none());

    let compacted = TranscriptItem::Notice(Box::new(NoticeItem {
        id: TranscriptItemId::from("n-cmp"),
        turn: 2,
        level: NoticeLevel::Info,
        notice_kind: NoticeKind::ContextCompacted,
        message: "Conversation compacted".to_string(),
        created_at_ms: 200,
    }));

    let compacted_json = serde_json::to_value(&compacted).unwrap();

    assert_eq!(compacted_json["kind"], "notice");
    assert_eq!(compacted_json["noticeKind"], "context_compacted");

    let round_trip: TranscriptItem = serde_json::from_value(compacted_json).unwrap();

    assert_eq!(round_trip, compacted);
}
