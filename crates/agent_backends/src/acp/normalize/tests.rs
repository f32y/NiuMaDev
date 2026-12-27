//! Unit tests for ACP protocol normalization.

use nmd_agent_core::agent_client::{
    ClientEvent, InlineImageSource, TranscriptEvent, TranscriptTarget,
};
use nmd_protocol::chat::{ArtifactStatus, ArtifactType, McpPermissionTarget, PlanStepStatus};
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
fn normalizes_update_focus_and_update_steps_tool_calls() {
    let focus_payload = json!({
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-focus-1",
            "name": "update_focus",
            "title": "update_focus",
            "status": "completed",
            "rawInput": {
                "focus": "Adding Waiting approval state and runtime APIs"
            }
        }
    });
    let focus_events = normalize_session_update_params(&focus_payload);

    assert!(matches!(
        focus_events.as_slice(),
        [ClientEvent::Transcript {
            target: TranscriptTarget::Main,
            event: TranscriptEvent::ToolCallStarted { name, title, .. },
        }] if name == "update_focus" && title == "Adding Waiting approval state and runtime APIs"
    ));

    let steps_payload = json!({
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-steps-1",
            "name": "update_steps",
            "title": "update_steps",
            "status": "completed",
            "rawInput": {
                "steps": [
                    { "title": "First step", "status": "done" },
                    { "title": "Second step", "status": "in_progress" }
                ]
            }
        }
    });
    let steps_events = normalize_session_update_params(&steps_payload);

    match steps_events.as_slice() {
        [ClientEvent::PlanUpdated(steps)] => {
            assert_eq!(steps.len(), 2);
            assert_eq!(steps[0].status, PlanStepStatus::Completed);
            assert_eq!(steps[1].status, PlanStepStatus::InProgress);
        }
        _ => panic!("expected PlanUpdated from update_steps"),
    }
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
fn normalizes_available_commands_update_with_input_hint() {
    let payload = json!({
        "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                {
                    "name": "/review",
                    "description": "Review branch changes",
                    "input": {
                        "hint": "[branch]"
                    }
                },
                {
                    "name": "compact",
                    "description": "Summarize context",
                    "input": {
                        "hint": "   "
                    }
                }
            ]
        }
    });
    let events = normalize_session_update_params(&payload);

    match events.as_slice() {
        [ClientEvent::CommandsUpdated(commands)] => {
            assert_eq!(commands.len(), 2);
            assert_eq!(commands[0].name, "review");
            assert_eq!(commands[0].description, "Review branch changes");
            assert_eq!(commands[0].argument_hint.as_deref(), Some("[branch]"));
            assert_eq!(commands[1].name, "compact");
            assert_eq!(commands[1].argument_hint, None);
        }
        _ => panic!("expected CommandsUpdated event"),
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
fn normalizes_explicit_and_tool_call_plan_artifacts() {
    let explicit = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "plan_artifact",
            "artifactId": "art-plan-1",
            "title": "implementation_plan.md",
            "summary": "Port Onyx UI primitives into GPUI.",
            "path": "/tmp/implementation_plan.md",
            "requestFeedback": true
        }
    }));

    match explicit.as_slice() {
        [ClientEvent::ArtifactUpserted(art)] => {
            assert_eq!(art.artifact_id, "art-plan-1");
            assert_eq!(art.artifact_type, ArtifactType::Plan);
            assert_eq!(art.title, "implementation_plan.md");
            assert_eq!(art.status, ArtifactStatus::AwaitingReview);
            assert!(art.request_feedback);
        }
        _ => panic!("expected ArtifactUpserted from plan_artifact update"),
    }

    let tool_artifact = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-art-1",
            "name": "write_file",
            "title": "Write implementation_plan.md",
            "kind": "edit",
            "status": "completed",
            "rawInput": {
                "Path": "C:/tmp/brain/implementation_plan.md",
                "ArtifactMetadata": {
                    "UserFacing": true,
                    "RequestFeedback": true,
                    "Summary": "Detailed phased migration plan"
                }
            }
        }
    }));

    assert!(tool_artifact.iter().any(|ev| matches!(
        ev,
        ClientEvent::ArtifactUpserted(art)
            if art.artifact_type == ArtifactType::Plan
                && art.title == "implementation_plan.md"
                && art.request_feedback
                && art.summary.as_deref() == Some("Detailed phased migration plan")
    )));
}

#[test]
fn normalize_diff_entry_precomputes_hunks_past_old_96k_limit() {
    let mut lines = Vec::with_capacity(3_000);

    for idx in 1..=3_000 {
        lines.push(format!(
            "let row_{idx:04} = \"filler_payload_exceeding_ninety_six_kilobytes_{idx:04}\";"
        ));
    }

    let old_text = lines.join("\n");
    assert!(old_text.len() > 150_000);
    lines[2_990] = "let row_2991 = \"edited_near_eof\";".to_string();
    let new_text = lines.join("\n");

    let raw = json!({
        "path": "src/big_file.rs",
        "oldText": old_text,
        "newText": new_text
    });
    let diff = normalize_diff_entry(raw.as_object().unwrap()).expect("diff must normalize");
    assert_eq!(diff.old_text, None);
    assert!(diff.new_text.is_empty());
    assert_eq!(diff.truncated, None);

    let pre = diff.precomputed.expect("precomputed hunks must exist");
    assert_eq!(pre.added, 1);
    assert_eq!(pre.deleted, 1);
    assert_eq!(pre.hunks.len(), 1);
    assert_eq!(pre.hunks[0].old_start, 2_988);
    assert!(
        pre.hunks[0]
            .lines
            .iter()
            .any(|l| l == "+let row_2991 = \"edited_near_eof\";")
    );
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
fn normalize_permission_request_extracts_antigravity_mcp_target() {
    use nmd_protocol::chat::McpPermissionTarget;

    use super::{acp, normalize_permission_request};

    let req: acp::RequestPermissionRequest = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "toolCall": {
            "toolCallId": "call_mcp_1",
            "name": "call_mcp_tool",
            "title": "MCP Tool run",
            "kind": "execute",
            "rawInput": {
                "ServerName": "fastsh",
                "ToolName": "run",
                "Arguments": { "cmd": "echo hi" }
            }
        },
        "options": [
            { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
            { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
        ]
    }))
    .expect("deserialize RequestPermissionRequest");
    let prompt = normalize_permission_request(&req);

    assert_eq!(
        prompt.mcp_target,
        Some(McpPermissionTarget {
            server_name: "fastsh".to_string(),
            tool_name: Some("run".to_string()),
        })
    );

    let non_mcp: acp::RequestPermissionRequest = serde_json::from_value(json!({
        "sessionId": "sess-1",
        "toolCall": {
            "toolCallId": "call_shell_1",
            "name": "run_command",
            "title": "Run cargo test",
            "kind": "execute",
            "rawInput": { "CommandLine": "cargo test" }
        },
        "options": [
            { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
            { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
        ]
    }))
    .expect("deserialize non-MCP RequestPermissionRequest");
    assert_eq!(normalize_permission_request(&non_mcp).mcp_target, None);
}

#[test]
fn normalize_session_update_handles_compaction_variants() {
    let compacted = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "context_compacted",
            "summary": "Trimmed older turns"
        }
    }));
    assert_eq!(compacted.len(), 1);
    assert!(matches!(
        &compacted[0],
        ClientEvent::ContextCompacted { message: Some(msg) } if msg == "Trimmed older turns"
    ));

    let in_progress = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "compaction",
            "status": "in_progress"
        }
    }));
    assert!(in_progress.is_empty());

    let completed = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "compaction",
            "status": "completed"
        }
    }));
    assert_eq!(completed.len(), 1);
    assert!(matches!(
        &completed[0],
        ClientEvent::ContextCompacted { message: None }
    ));
}

#[test]
fn normalize_acp_mcp_tool_call_enriches_title_and_input_text() {
    let events = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-mcp-1",
            "name": "call_mcp_tool",
            "title": "MCP Tool run",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "ServerName": "fastsh",
                "ToolName": "run",
                "Arguments": {
                    "cmd": "git status -s && git log -1 --oneline",
                    "cwd": "C:\\Projects\\Demo"
                }
            }
        }
    }));
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        ClientEvent::Transcript {
            target: TranscriptTarget::Main,
            event: TranscriptEvent::ToolCallStarted {
                title,
                input_text: Some(input),
                ..
            },
        } if title == "fastsh/run: git status -s && git log -1 --oneline"
            && input == "git status -s && git log -1 --oneline"
    ));

    let batch_events = normalize_session_update_params(&json!({
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-mcp-2",
            "title": "MCP Tool run_batch",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "ServerName": "fastsh",
                "ToolName": "run_batch",
                "Arguments": {
                    "cmds": ["rg -n foo crates/", "git status -s"]
                }
            }
        }
    }));
    assert_eq!(batch_events.len(), 1);
    assert!(matches!(
        &batch_events[0],
        ClientEvent::Transcript {
            target: TranscriptTarget::Main,
            event: TranscriptEvent::ToolCallStarted {
                title,
                input_text: Some(input),
                ..
            },
        } if title == "fastsh/run_batch: rg -n foo crates/ (+1 more)"
            && input == "1. rg -n foo crates/\n2. git status -s"
    ));
}

#[test]
fn extracts_antigravity_lazy_mcp_call_from_acp_fields() {
    let raw = json!({
        "name": "call_mcp_tool",
        "title": "MCP Tool run",
        "rawInput": {
            "ServerName": "fastsh",
            "ToolName": "run",
            "Arguments": { "cmd": "echo hi" }
        }
    });
    let target = super::extract_mcp_target_from_acp_fields(raw.as_object(), None);

    assert_eq!(
        target,
        Some(McpPermissionTarget {
            server_name: "fastsh".to_string(),
            tool_name: Some("run".to_string()),
        })
    );
}

#[test]
fn extracts_antigravity_mcp_resource_call_from_acp_fields() {
    let raw = json!({
        "name": "read_resource",
        "title": "Read MCP resource",
        "args": {
            "ServerName": "renderdoc",
            "Uri": "capture://latest"
        }
    });
    let target = super::extract_mcp_target_from_acp_fields(raw.as_object(), None);

    assert_eq!(
        target,
        Some(McpPermissionTarget {
            server_name: "renderdoc".to_string(),
            tool_name: Some("read_resource".to_string()),
        })
    );
}

#[test]
fn ignores_non_mcp_acp_tool_call() {
    let raw = json!({
        "name": "run_command",
        "title": "Run cargo test",
        "rawInput": { "CommandLine": "cargo test" }
    });

    assert_eq!(
        super::extract_mcp_target_from_acp_fields(raw.as_object(), None),
        None
    );
}
