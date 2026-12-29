//! Unit tests for ACP protocol normalization.

use nmd_agent_core::agent_client::{
    ClientEvent, InlineImageSource, TranscriptEvent, TranscriptTarget,
};
use nmd_protocol::chat::PlanStepStatus;
use serde_json::json;

use super::normalize_session_update_params;
use super::tools::{normalize_diff_entry, normalize_tool_locations};

#[test]
fn normalizes_acp_plan_update_items_markdown_and_plan_removed() {
    let items_payload = json!({
        "update": {
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "p-1",
                "entries": [
                    { "content": "Inspect codebase", "status": "completed", "priority": "high" },
                    { "content": "Build task panel", "status": "in_progress", "priority": "medium" },
                    { "content": "Run tests", "status": "pending", "priority": "low" }
                ]
            }
        }
    });
    let events = normalize_session_update_params(&items_payload);
    assert_eq!(events.len(), 1);

    match &events[0] {
        ClientEvent::PlanUpdated(steps) => {
            assert_eq!(steps.len(), 3);
            assert_eq!(steps[0].status, PlanStepStatus::Completed);
            assert_eq!(steps[1].status, PlanStepStatus::InProgress);
            assert_eq!(steps[2].status, PlanStepStatus::Pending);
        }
        _ => panic!("expected PlanUpdated event"),
    }

    let md_payload = json!({
        "update": {
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "markdown",
                "planId": "p-2",
                "content": "- [x] Done step\n- [/] Active step\n- [ ] Todo step\n"
            }
        }
    });
    let md_events = normalize_session_update_params(&md_payload);

    match &md_events[0] {
        ClientEvent::PlanUpdated(steps) => {
            assert_eq!(steps.len(), 3);
            assert_eq!(steps[0].content, "Done step");
            assert_eq!(steps[1].status, PlanStepStatus::InProgress);
            assert_eq!(steps[2].content, "Todo step");
        }
        _ => panic!("expected markdown PlanUpdated event"),
    }

    let removed_payload = json!({
        "update": {
            "sessionUpdate": "plan_removed",
            "planId": "p-2"
        }
    });
    let removed_events = normalize_session_update_params(&removed_payload);
    assert!(matches!(
        removed_events.as_slice(),
        [ClientEvent::PlanUpdated(steps)] if steps.is_empty()
    ));
}

#[test]
fn normalizes_assistant_and_tool_inline_images() {
    let msg_payload = json!({
        "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {
                "type": "image",
                "mimeType": "image/png",
                "data": "iVBORw0KGgo="
            }
        }
    });
    let msg_events = normalize_session_update_params(&msg_payload);

    assert!(matches!(
        msg_events.as_slice(),
        [ClientEvent::Transcript {
            target: TranscriptTarget::Main,
            event: TranscriptEvent::AssistantImage(InlineImageSource::Base64 {
                media_type: Some(mime),
                base64_data,
            }),
        }] if mime == "image/png" && base64_data == "iVBORw0KGgo="
    ));

    let tool_payload = json!({
        "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-img-1",
            "status": "completed",
            "content": [
                {
                    "type": "content",
                    "content": {
                        "type": "image",
                        "mimeType": "image/jpeg",
                        "data": "/9j/4AAQ"
                    }
                },
                {
                    "type": "text",
                    "text": "Captured viewport"
                }
            ]
        }
    });
    let tool_events = normalize_session_update_params(&tool_payload);

    match tool_events.as_slice() {
        [
            ClientEvent::Transcript {
                target: TranscriptTarget::Main,
                event: TranscriptEvent::ToolCallUpdated(update),
            },
        ] => {
            assert_eq!(update.output_text.as_deref(), Some("Captured viewport"));
            assert_eq!(update.images.len(), 1);
            assert!(matches!(
                &update.images[0],
                InlineImageSource::Base64 {
                    media_type: Some(mime),
                    base64_data,
                } if mime == "image/jpeg" && base64_data == "/9j/4AAQ"
            ));
        }
        _ => panic!("expected ToolCallUpdated with inline image"),
    }
}

#[test]
fn normalizes_generic_acp_subagent_summary_and_meta_attributed_tools() {
    use nmd_protocol::chat::SubagentStatus;

    let spawned = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "subagent.spawned",
            "subagentId": "acp-sub-1",
            "label": "Docs Writer",
            "agentType": "writer"
        }
    }));

    match spawned.as_slice() {
        [ClientEvent::SubagentUpserted(delta)] => {
            assert_eq!(delta.subagent_id.as_str(), "acp-sub-1");
            assert_eq!(delta.status, Some(SubagentStatus::Running));
            assert_eq!(delta.has_transcript, Some(false));
        }
        _ => panic!("expected SubagentUpserted for subagent.spawned"),
    }

    let failed = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "subagent_failed",
            "subagentId": "acp-sub-1",
            "error": "timed out"
        }
    }));

    match failed.as_slice() {
        [ClientEvent::SubagentUpserted(delta)] => {
            assert_eq!(delta.status, Some(SubagentStatus::Failed));
            assert_eq!(delta.error.as_deref(), Some("timed out"));
        }
        _ => panic!("expected SubagentUpserted for subagent_failed"),
    }

    let meta_tool = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-cog-1",
            "name": "read_file",
            "title": "Read main.rs",
            "kind": "read",
            "status": "in_progress",
            "_meta": {
                "cognition.ai/subagent_id": "cog-1",
                "cognition.ai/subagent_label": "Reviewer"
            }
        }
    }));

    assert_eq!(meta_tool.len(), 2);
    assert!(matches!(meta_tool[0], ClientEvent::SubagentUpserted(_)));
    assert!(matches!(
        &meta_tool[1],
        ClientEvent::Transcript {
            target: TranscriptTarget::Subagent { subagent_id, .. },
            event: TranscriptEvent::ToolCallStarted { .. },
        } if subagent_id.as_str() == "cog-1"
    ));
}

#[test]
fn acp_paths_normalize_windows_file_uris_and_leading_slashes() {
    let diff_raw = json!({
        "path": "file:///C:/Projects/Demo/crates/chat_ui/src/diff_stats.rs",
        "oldText": "old\n",
        "newText": "new\n"
    });
    let diff = normalize_diff_entry(diff_raw.as_object().unwrap()).unwrap();
    assert_eq!(
        diff.path,
        "C:/Projects/Demo/crates/chat_ui/src/diff_stats.rs"
    );

    let slash_diff_raw = json!({
        "path": "/C:/Projects/Demo/crates/chat_ui/src/diff_card.rs",
        "oldText": "old\n",
        "newText": "new\n"
    });
    let slash_diff = normalize_diff_entry(slash_diff_raw.as_object().unwrap()).unwrap();
    assert_eq!(
        slash_diff.path,
        "C:/Projects/Demo/crates/chat_ui/src/diff_card.rs"
    );

    let locs = normalize_tool_locations(Some(&json!([
        { "path": "file:///c%3A/Projects/My%20Repo/src/lib.rs", "line": 42 }
    ])));
    assert_eq!(locs.len(), 1);
    assert_eq!(locs[0].path, "c:/Projects/My Repo/src/lib.rs");
    assert_eq!(locs[0].line, Some(42));
}

#[test]
fn acp_extract_tool_output_merges_raw_output_skips_metadata_only_and_parses_exit_code() {
    // 1. Short content summary plus structured rawOutput stdout merges both without losing stdout.
    let update_merged = json!({
        "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-cmd-1",
            "kind": "execute",
            "status": "completed",
            "content": [{ "type": "text", "text": "Command exited with code 0." }],
            "rawOutput": { "stdout": "all 42 tests passed\n", "exitCode": 0 }
        }
    });
    let events_merged = normalize_session_update_params(&update_merged);

    assert!(matches!(
        events_merged.as_slice(),
        [ClientEvent::Transcript {
            event: TranscriptEvent::ToolCallUpdated(update),
            ..
        }] if update.exit_code == Some(0)
            && update.output_text.as_deref().is_some_and(|t| t.contains("all 42 tests passed"))
    ));

    // 2. Metadata-only completion frame (`{"exitCode": 0}`) must yield `output_text: None`
    //    so it never overwrites previously streamed command output in the reducer.
    let update_meta_only = json!({
        "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-cmd-1",
            "kind": "execute",
            "status": "completed",
            "rawOutput": { "exitCode": 0, "durationMs": 120 }
        }
    });
    let events_meta = normalize_session_update_params(&update_meta_only);

    assert!(matches!(
        events_meta.as_slice(),
        [ClientEvent::Transcript {
            event: TranscriptEvent::ToolCallUpdated(update),
            ..
        }] if update.exit_code == Some(0) && update.output_text.is_none()
    ));

    // 3. String content and text-embedded exit code fallback extract output and exit code.
    let update_text_exit = json!({
        "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-cmd-2",
            "status": "failed",
            "content": "Command exited with code 2.\nCommand output:\npermission denied"
        }
    });
    let events_text_exit = normalize_session_update_params(&update_text_exit);

    assert!(matches!(
        events_text_exit.as_slice(),
        [ClientEvent::Transcript {
            event: TranscriptEvent::ToolCallUpdated(update),
            ..
        }] if update.exit_code == Some(2)
            && update.output_text.as_deref().is_some_and(|t| t.contains("permission denied"))
    ));
}
