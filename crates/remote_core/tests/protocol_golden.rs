use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{env, fs};

use nmd_base::id::{
    BackgroundTaskId, BlobId, ChatId, DeviceId, HtmlRenderId, ProviderId, SubagentId, ToolCallId,
    TranscriptItemId, WorkspaceId,
};
use nmd_protocol::chat::{
    ArtifactItem, ArtifactStatus, ArtifactType, AssistantMessageItem, AsyncQuestionAttachment,
    BackgroundTask, BackgroundTaskItem, BackgroundTaskOutputChannel, BackgroundTaskOutputChunk,
    BackgroundTaskOutputDelta, BackgroundTaskOutputSnapshot, BackgroundTaskResourceLink,
    BackgroundTaskStatus, BackgroundTaskType, BlobRef, ChatConfigOption, ChatConfigOptionCategory,
    ChatConfigOptionType, ChatPatch, ChatPhase, ChatSessionStats, ChatSnapshot, ChatTurnMetrics,
    ConfigSelectOption, ContextComposition, ContextSegment, ContextUsage, ContextUsageScope,
    FileReference, FileReferenceType, HtmlRenderRef, McpPermissionTarget, NoticeItem, NoticeLevel,
    NoticeType, PermissionOption, PermissionOptionType, PermissionPrompt, PlanStep,
    PlanStepPriority, PlanStepStatus, PrecomputedToolDiff, QuestionAnswerItem,
    QuestionAnswerOutcome, QuestionAnswerReceiptEntry, QuestionAnswerRequestType, QuestionField,
    QuestionFieldType, QuestionOption, QuestionPrompt, QuestionPromptDeliveryMode,
    QuestionPromptSource, QueuePauseReason, QueuedPromptItem, RewindCapabilities, ScopedTokenUsage,
    SlashCommand, SteeringMode, SubagentItem, SubagentOperation, SubagentStatus, SubagentSummary,
    ThoughtItem, TokenUsageBreakdown, ToolCallItem, ToolCallStatus, ToolCallType, ToolDiff,
    ToolDiffChangeType, ToolDiffHunk, ToolLocation, TranscriptItem, TurnOutcome, TurnStatusItem,
    UrlPrompt, UserMessageItem, ViewCursor, ViewOp, ViewSlotPatch, ViewSlots,
};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ProviderStatus,
    ProviderStatusSnapshot, ProviderType,
};
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus, QuotaExtraUsage, QuotaWindow,
    QuotaWindowType,
};
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_remote_core::protocol::{
    ArtifactReviewAction, PromptSubmitIntent, REMOTE_PROTOCOL_MAJOR, RemoteAttachResult,
    RemoteBlobPutResult, RemoteChatSummary, RemoteCommand, RemoteDevicePlatform, RemoteEvent,
    RemoteFeedBlocker, RemoteFeedBucket, RemoteFeedEntry, RemoteHostInfo, RemoteProviderSummary,
    RemoteWorkspaceSummary,
};
use nmd_remote_core::{ChatViewReplica, compute_diff_payload_json, render_chat_payload_json};
use serde::Serialize;
use serde_json::{Value, json};

const SAMPLE_SHA256_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SAMPLE_SHA256_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteFeedAndHostGolden {
    host_info: RemoteHostInfo,
    feed: Vec<RemoteFeedEntry>,
    background_task_output: BackgroundTaskOutputSnapshot,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteEventsAndCommandsGolden {
    attach_results: Vec<RemoteAttachResult>,
    blob_put_results: Vec<RemoteBlobPutResult>,
    events: Vec<RemoteEvent>,
    commands: Vec<RemoteCommand>,
}

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn assert_or_update_golden(name: &str, value: &Value) {
    let path = fixture_path(name);
    let mut rendered = serde_json::to_string_pretty(value).expect("serialize golden JSON");
    rendered.push('\n');

    if env::var_os("UPDATE_GOLDEN").is_some() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixtures directory");
        }
        fs::write(&path, &rendered).expect("write golden fixture");
        return;
    }

    let expected = fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "missing golden fixture {} ({err}); run with UPDATE_GOLDEN=1 to generate",
            path.display()
        )
    });

    assert_eq!(
        rendered,
        expected,
        "golden fixture {} diverged; run UPDATE_GOLDEN=1 if the schema change is intended",
        path.display()
    );
}

fn sample_file_references() -> Vec<FileReference> {
    vec![
        FileReference {
            relative_path: "crates/protocol/src/chat/transcript.rs".to_string(),
            absolute_path: "/workspace/demo/crates/protocol/src/chat/transcript.rs".to_string(),
            reference_type: FileReferenceType::File,
        },
        FileReference {
            relative_path: "web/src/protocol".to_string(),
            absolute_path: "/workspace/demo/web/src/protocol".to_string(),
            reference_type: FileReferenceType::Directory,
        },
    ]
}

fn sample_blob_ref() -> BlobRef {
    BlobRef {
        blob_id: BlobId::from(SAMPLE_SHA256_A),
        media_type: "image/png".to_string(),
        byte_length: 2048,
    }
}

fn sample_precomputed_tool_diff(path: &str) -> ToolDiff {
    ToolDiff {
        path: path.to_string(),
        old_text: Some("let old = 1;\n".to_string()),
        new_text: "let next = 2;\nlet extra = 3;\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: Some(false),
        precomputed: Some(PrecomputedToolDiff {
            added: 2,
            deleted: 1,
            content_hash: u64::MAX,
            hunks: vec![ToolDiffHunk {
                old_start: 1,
                old_count: 1,
                new_start: 1,
                new_count: 2,
                omitted_before: 0,
                lines: vec![
                    "-let old = 1;".to_string(),
                    "+let next = 2;".to_string(),
                    "+let extra = 3;".to_string(),
                ],
            }],
        }),
    }
}

fn sample_subagent_summary() -> SubagentSummary {
    SubagentSummary {
        subagent_id: SubagentId::from("sub-1"),
        parent_subagent_id: None,
        turn: 1,
        label: "Schema Auditor".to_string(),
        agent_type: Some("research".to_string()),
        model: Some("claude-opus-4-6".to_string()),
        effort: Some("high".to_string()),
        status: SubagentStatus::Running,
        started_at_ms: 1_750_000_001_000,
        settled_at_ms: None,
        tokens: Some(4200),
        tool_count: Some(3),
        current_operation: Some(SubagentOperation {
            tool_name: "read_file".to_string(),
            summary: Some("Reading transcript.rs".to_string()),
        }),
        last_message: Some("Checking serde field names".to_string()),
        error: None,
        is_background: true,
        can_stop: true,
        has_transcript: true,
    }
}

fn sample_stopping_background_task() -> BackgroundTask {
    BackgroundTask {
        task_id: BackgroundTaskId::from("bg-1"),
        group_id: "bg-group-1".to_string(),
        turn: 1,
        task_type: BackgroundTaskType::Command,
        label: "cargo test".to_string(),
        command: Some("cargo test -p nmd_remote_core".to_string()),
        cwd: Some("/workspace/demo".to_string()),
        status: BackgroundTaskStatus::Stopping,
        started_at_ms: 1_750_000_002_000,
        settled_at_ms: None,
        duration_ms: None,
        exit_code: None,
        progress: Some("Stopping test runner".to_string()),
        summary: None,
        error: None,
        output_preview: Some("running 12 tests".to_string()),
        output_file: Some("/tmp/bg-1.log".to_string()),
        resource_links: Some(vec![BackgroundTaskResourceLink {
            name: "log".to_string(),
            uri: "file:///tmp/bg-1.log".to_string(),
            title: Some("Task log".to_string()),
            description: Some("Captured stdout and stderr".to_string()),
        }]),
        parent_tool_call_id: Some(ToolCallId::from("call-1")),
        parent_subagent_id: None,
        can_stop: Some(false),
        has_output: Some(true),
        is_daemon: Some(false),
    }
}

fn sample_background_task_output_snapshot() -> BackgroundTaskOutputSnapshot {
    BackgroundTaskOutputSnapshot {
        chat_id: ChatId::from("chat-golden-1"),
        task_id: BackgroundTaskId::from("bg-1"),
        summary: sample_stopping_background_task(),
        chunks: vec![
            BackgroundTaskOutputChunk {
                text: "running 12 tests\n".to_string(),
                channel: None,
                at_ms: Some(1_750_000_002_100),
                gap_before: Some(true),
            },
            BackgroundTaskOutputChunk {
                text: "warning: shutting down\n".to_string(),
                channel: Some(BackgroundTaskOutputChannel::Stderr),
                at_ms: Some(1_750_000_002_500),
                gap_before: None,
            },
        ],
        truncated: false,
        streaming: true,
        can_refresh: Some(true),
    }
}

fn sample_question_prompt() -> QuestionPrompt {
    QuestionPrompt {
        question_request_id: "q-req-1".to_string(),
        source: QuestionPromptSource::ElicitationForm,
        delivery_mode: QuestionPromptDeliveryMode::Blocking,
        source_message_id: None,
        tool_call_id: Some(ToolCallId::from("call-q-1")),
        message: Some("Confirm deployment targets".to_string()),
        questions: vec![
            QuestionField {
                id: "target".to_string(),
                header: Some("Primary Target".to_string()),
                prompt: "Which target should ship first?".to_string(),
                input_type: QuestionFieldType::SingleSelect,
                options: vec![
                    QuestionOption {
                        id: "ios".to_string(),
                        label: "iOS".to_string(),
                        description: Some("Mobile client".to_string()),
                        recommended: Some(true),
                    },
                    QuestionOption {
                        id: "web".to_string(),
                        label: "Web".to_string(),
                        description: Some("Browser SPA".to_string()),
                        recommended: None,
                    },
                ],
                required: true,
                allow_other: true,
                other_field_id: Some("target_other".to_string()),
                other_placeholder: Some("Specify custom target".to_string()),
                default_value: Some("ios".to_string()),
                min_length: Some(3),
                min_items: None,
                max_items: None,
            },
            QuestionField {
                id: "platforms".to_string(),
                header: Some("Rollout".to_string()),
                prompt: "Select platforms to verify".to_string(),
                input_type: QuestionFieldType::MultiSelect,
                options: vec![
                    QuestionOption {
                        id: "macos".to_string(),
                        label: "macOS".to_string(),
                        description: None,
                        recommended: None,
                    },
                    QuestionOption {
                        id: "ios".to_string(),
                        label: "iOS".to_string(),
                        description: None,
                        recommended: None,
                    },
                    QuestionOption {
                        id: "web".to_string(),
                        label: "Web".to_string(),
                        description: None,
                        recommended: None,
                    },
                ],
                required: true,
                allow_other: true,
                other_field_id: Some("platforms_other".to_string()),
                other_placeholder: Some("Additional platform".to_string()),
                default_value: None,
                min_length: None,
                min_items: Some(1),
                max_items: Some(2),
            },
        ],
        subagent_id: None,
        subagent_label: None,
    }
}

fn sample_view_slots(phase: ChatPhase) -> ViewSlots {
    let awaiting_artifact = ArtifactItem {
        id: TranscriptItemId::from("art-review-1"),
        turn: 1,
        artifact_id: "artifact-plan-1".to_string(),
        artifact_type: ArtifactType::Plan,
        title: "Cross-Platform Schema Alignment".to_string(),
        summary: Some("Align Rust, Web, and iOS payload models.".to_string()),
        path: Some("/workspace/demo/plan.md".to_string()),
        request_feedback: true,
        status: ArtifactStatus::AwaitingReview,
        created_at_ms: 1_750_000_003_500,
    };

    ViewSlots {
        phase,
        title: "Golden Session".to_string(),
        config_options: vec![
            ChatConfigOption {
                id: "model".to_string(),
                name: "Model".to_string(),
                option_category: ChatConfigOptionCategory::Model,
                category: Some("model".to_string()),
                description: Some("Active reasoning model".to_string()),
                option_type: ChatConfigOptionType::Select,
                current_value: "claude-opus-4-6".to_string(),
                options: vec![
                    ConfigSelectOption {
                        value: "claude-opus-4-6".to_string(),
                        name: "Claude Opus 4.6".to_string(),
                        description: Some("Highest capability".to_string()),
                        is_custom: Some(false),
                        is_favorite: Some(true),
                        is_elevated_permission: false,
                    },
                    ConfigSelectOption {
                        value: "bypass-permissions".to_string(),
                        name: "Bypass".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                        is_elevated_permission: true,
                    },
                ],
                presentation: None,
            },
            ChatConfigOption {
                id: "fast_mode".to_string(),
                name: "Fast Mode".to_string(),
                option_category: ChatConfigOptionCategory::Other,
                category: None,
                description: Some("Prefer lower-latency responses.".to_string()),
                option_type: ChatConfigOptionType::Boolean,
                current_value: "true".to_string(),
                options: Vec::new(),
                presentation: None,
            },
        ],
        commands: vec![
            SlashCommand::command("compact", "Compact conversation context")
                .with_argument_hint(Some("[focus]".to_string())),
            SlashCommand::skill(
                "review-pr",
                "Review pull request changes",
                Some("/workspace/demo/.skills/review-pr/SKILL.md".to_string()),
            ),
        ],
        plan: vec![
            PlanStep {
                content: "Audit schema fields".to_string(),
                status: PlanStepStatus::Completed,
                priority: Some(PlanStepPriority::High),
            },
            PlanStep {
                content: "Verify golden JSON fixtures".to_string(),
                status: PlanStepStatus::InProgress,
                priority: Some(PlanStepPriority::Medium),
            },
            PlanStep {
                content: "Ship client updates".to_string(),
                status: PlanStepStatus::Pending,
                priority: Some(PlanStepPriority::Low),
            },
        ],
        turn_focus: None,
        pending_permissions: vec![PermissionPrompt {
            permission_request_id: "perm-req-1".to_string(),
            tool_call_id: ToolCallId::from("call-perm-1"),
            title: "Switch to edit mode".to_string(),
            tool_type: ToolCallType::SwitchMode,
            is_question: false,
            raw_input_preview: Some("{\"mode\":\"edit\"}".to_string()),
            options: vec![
                PermissionOption {
                    option_id: "allow-once".to_string(),
                    name: "Allow once".to_string(),
                    option_type: PermissionOptionType::AllowOnce,
                    warning: Some("Allows modifying files in this turn".to_string()),
                },
                PermissionOption {
                    option_id: "reject-once".to_string(),
                    name: "Reject".to_string(),
                    option_type: PermissionOptionType::RejectOnce,
                    warning: None,
                },
            ],
            subagent_id: Some(SubagentId::from("sub-1")),
            subagent_label: Some("Schema Auditor".to_string()),
            mcp_target: Some(McpPermissionTarget {
                server_name: "niumadev_ui".to_string(),
                tool_name: Some("html_render".to_string()),
            }),
        }],
        pending_questions: Some(vec![sample_question_prompt()]),
        pending_url_elicitations: Some(vec![UrlPrompt {
            elicitation_request_id: "url-req-1".to_string(),
            elicitation_id: "elicit-1".to_string(),
            tool_call_id: Some(ToolCallId::from("call-url-1")),
            message: "Complete OAuth sign-in".to_string(),
            url: "https://auth.example.com/device".to_string(),
            display_host: "auth.example.com".to_string(),
            subagent_id: None,
            subagent_label: None,
        }]),
        usage: Some(ContextUsage {
            used_tokens: 48_000,
            window_tokens: 200_000,
            current: Some(TokenUsageBreakdown {
                total_tokens: 48_000,
                input_tokens: Some(40_000),
                cache_read_input_tokens: Some(30_000),
                cache_write_input_tokens: Some(2_000),
                output_tokens: Some(6_000),
                reasoning_output_tokens: Some(2_000),
            }),
            cumulative: Some(ScopedTokenUsage {
                scope: ContextUsageScope::Thread,
                breakdown: TokenUsageBreakdown::total_only(96_000),
            }),
        }),
        context_composition: Some(ContextComposition {
            segments: vec![ContextSegment {
                label: "Messages".to_string(),
                tokens: 32_000,
                color: Some("#3b82f6".to_string()),
                deferred: false,
            }],
            used_tokens: 48_000,
            max_tokens: Some(200_000),
            raw_max_tokens: Some(200_000),
            auto_compact_threshold: Some(160_000),
        }),
        session_stats: Some(ChatSessionStats {
            turns: 3,
            steps: 5,
            model_ms: 4200,
            tool_ms: 950,
            decode_tokens: 1800,
            decode_ms: 3600,
        }),
        turn_metrics: Some(ChatTurnMetrics {
            turn: 3,
            ttft_ms: Some(320),
            api_ttft_ms: Some(280),
            cache_hit_rate: Some(0.75),
            cached_read_tokens: Some(30_000),
            cache_write_tokens: Some(2_000),
            total_input_tokens: Some(40_000),
            output_tokens: Some(600),
            generation_ms: Some(1500),
            tokens_per_sec: Some(400.0),
            tokens_per_sec_estimated: false,
            streaming: true,
            updated_at_ms: 1_750_000_009_000,
        }),
        last_error: None,
        supports_images: Some(true),
        queued_prompts: Some(vec![QueuedPromptItem {
            id: "queue-1".to_string(),
            text: "Follow up after approval".to_string(),
            async_question_message_id: None,
            async_question_replies: None,
            attachments: Vec::new(),
            references: Some(sample_file_references()),
            created_at_ms: 1_750_000_008_500,
            editing: Some(false),
        }]),
        queue_paused_reason: Some(QueuePauseReason::Manual),
        steering_mode: Some(SteeringMode::PromptInject),
        active_turn_started_at_ms: Some(1_750_000_008_000),
        last_model_activity_at_ms: Some(1_750_000_009_000),
        subagents: Some(vec![sample_subagent_summary()]),
        background_tasks: Some(vec![sample_stopping_background_task()]),
        latest_plan_artifact: Some(awaiting_artifact),
        can_background_tools: Some(true),
        rewind_capabilities: Some(RewindCapabilities {
            conversation: true,
            files: true,
        }),
    }
}

fn sample_chat_snapshot(phase: ChatPhase) -> ChatSnapshot {
    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-1"),
            turn: 1,
            text: "Inspect the schema and prepare a plan.".to_string(),
            attachments: vec![sample_blob_ref()],
            references: Some(sample_file_references()),
            async_question_replies: None,
            created_at_ms: 1_750_000_000_000,
        })),
        TranscriptItem::Thought(Box::new(ThoughtItem {
            id: TranscriptItemId::from("th-1"),
            turn: 1,
            text: "Checking transcript types and diff hashes.".to_string(),
            streaming: false,
            created_at_ms: 1_750_000_000_500,
        })),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("tc-1"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-1"),
            name: "edit_file".to_string(),
            title: "Update transcript.rs".to_string(),
            tool_type: ToolCallType::Edit,
            status: ToolCallStatus::Completed,
            locations: vec![ToolLocation {
                path: "crates/protocol/src/chat/transcript.rs".to_string(),
                line: Some(140),
            }],
            diffs: Some(vec![sample_precomputed_tool_diff(
                "crates/protocol/src/chat/transcript.rs",
            )]),
            images: Some(vec![sample_blob_ref()]),
            html_render: Some(HtmlRenderRef {
                render_id: HtmlRenderId::from(SAMPLE_SHA256_B),
                title: "Diff Summary".to_string(),
                height: 320,
                byte_length: 4096,
            }),
            input_text: Some("{\"path\":\"crates/protocol/src/chat/transcript.rs\"}".to_string()),
            output_text: Some("Updated 1 hunk".to_string()),
            exit_code: Some(0),
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: 1_750_000_001_000,
        })),
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a-1"),
            turn: 1,
            text: "Updated the schema and attached the review plan.".to_string(),
            images: Some(vec![sample_blob_ref()]),
            async_questions: Some(AsyncQuestionAttachment {
                message_id: "a-1".to_string(),
                questions: vec![QuestionField {
                    id: "followup".to_string(),
                    header: Some("Follow-up".to_string()),
                    prompt: "Run full suite now?".to_string(),
                    input_type: QuestionFieldType::Boolean,
                    options: Vec::new(),
                    required: false,
                    allow_other: false,
                    other_field_id: None,
                    other_placeholder: None,
                    default_value: Some("true".to_string()),
                    min_length: None,
                    min_items: None,
                    max_items: None,
                }],
            }),
            streaming: false,
            created_at_ms: 1_750_000_001_500,
        })),
        TranscriptItem::QuestionAnswer(Box::new(QuestionAnswerItem {
            id: TranscriptItemId::from("qa-1"),
            turn: 1,
            request_type: QuestionAnswerRequestType::Form,
            title: Some("Target Confirmation".to_string()),
            entries: vec![QuestionAnswerReceiptEntry {
                question: "Which target should ship first?".to_string(),
                answer: "iOS".to_string(),
                skipped: None,
            }],
            outcome: QuestionAnswerOutcome::Answered,
            url: None,
            display_host: None,
            elicitation_id: None,
            completed_at_ms: Some(1_750_000_001_800),
            created_at_ms: 1_750_000_001_800,
        })),
        TranscriptItem::Notice(Box::new(NoticeItem {
            id: TranscriptItemId::from("n-1"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_type: NoticeType::ContextCompacted,
            message: "Context compacted".to_string(),
            created_at_ms: 1_750_000_002_000,
        })),
        TranscriptItem::Subagent(Box::new(SubagentItem {
            id: TranscriptItemId::from("sub-item-1"),
            summary: sample_subagent_summary(),
            created_at_ms: 1_750_000_002_200,
        })),
        TranscriptItem::BackgroundTask(Box::new(BackgroundTaskItem {
            id: TranscriptItemId::from("bg-item-1"),
            turn: 1,
            task_id: BackgroundTaskId::from("bg-1"),
            group_id: "bg-group-1".to_string(),
            task_type: BackgroundTaskType::Command,
            label: "cargo test".to_string(),
            command: Some("cargo test -p nmd_remote_core".to_string()),
            cwd: Some("/workspace/demo".to_string()),
            status: BackgroundTaskStatus::Stopping,
            started_at_ms: 1_750_000_002_000,
            settled_at_ms: None,
            duration_ms: None,
            exit_code: None,
            progress: Some("Stopping test runner".to_string()),
            summary: None,
            error: None,
            output_preview: Some("running 12 tests".to_string()),
            output_file: Some("/tmp/bg-1.log".to_string()),
            resource_links: None,
            parent_tool_call_id: Some(ToolCallId::from("call-1")),
            parent_subagent_id: None,
            can_stop: Some(false),
            has_output: Some(true),
            created_at_ms: 1_750_000_002_500,
        })),
        TranscriptItem::Artifact(Box::new(ArtifactItem {
            id: TranscriptItemId::from("art-draft-1"),
            turn: 1,
            artifact_id: "artifact-draft-1".to_string(),
            artifact_type: ArtifactType::Document,
            title: "Working Notes".to_string(),
            summary: Some("Draft scratchpad notes.".to_string()),
            path: Some("/workspace/demo/notes.md".to_string()),
            request_feedback: false,
            status: ArtifactStatus::Draft,
            created_at_ms: 1_750_000_003_000,
        })),
        TranscriptItem::Artifact(Box::new(ArtifactItem {
            id: TranscriptItemId::from("art-review-1"),
            turn: 1,
            artifact_id: "artifact-plan-1".to_string(),
            artifact_type: ArtifactType::Plan,
            title: "Cross-Platform Schema Alignment".to_string(),
            summary: Some("Align Rust, Web, and iOS payload models.".to_string()),
            path: Some("/workspace/demo/plan.md".to_string()),
            request_feedback: true,
            status: ArtifactStatus::AwaitingReview,
            created_at_ms: 1_750_000_003_500,
        })),
        TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
            id: TranscriptItemId::from("ts-1"),
            turn: 1,
            status: TurnOutcome::Completed,
            started_at_ms: 1_750_000_000_000,
            ended_at_ms: 1_750_000_004_000,
            duration_ms: 4_000,
            plan: Some(vec![PlanStep {
                content: "Audit schema fields".to_string(),
                status: PlanStepStatus::Completed,
                priority: None,
            }]),
            created_at_ms: 1_750_000_004_000,
        })),
        TranscriptItem::Thought(Box::new(ThoughtItem {
            id: TranscriptItemId::from("th-2"),
            turn: 2,
            text: "Standalone reasoning note.".to_string(),
            streaming: false,
            created_at_ms: 1_750_000_005_000,
        })),
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a-2"),
            turn: 2,
            text: "Running a quick single edit check.".to_string(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: 1_750_000_005_500,
        })),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("tc-2"),
            turn: 2,
            tool_call_id: ToolCallId::from("call-2"),
            name: "edit_file".to_string(),
            title: "Update types.ts".to_string(),
            tool_type: ToolCallType::Edit,
            status: ToolCallStatus::Completed,
            locations: vec![ToolLocation {
                path: "web/src/protocol/types.ts".to_string(),
                line: Some(12),
            }],
            diffs: Some(vec![sample_precomputed_tool_diff(
                "web/src/protocol/types.ts",
            )]),
            images: None,
            html_render: None,
            input_text: None,
            output_text: Some("ok".to_string()),
            exit_code: Some(0),
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: 1_750_000_006_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-3"),
            turn: 3,
            text: "Proceed with permission check.".to_string(),
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms: 1_750_000_008_000,
        })),
    ];

    let total_items = items.len();

    ChatSnapshot {
        chat_id: ChatId::from("chat-golden-1"),
        cursor: ViewCursor {
            revision: 7,
            start_index: 0,
            end_index: total_items,
            total_items,
        },
        items,
        slots: sample_view_slots(phase),
    }
}

fn sample_chat_summary(id: &str, phase: ChatPhase, needs_perm: bool) -> RemoteChatSummary {
    RemoteChatSummary {
        chat_id: ChatId::from(id),
        workspace_id: WorkspaceId::from("ws-main"),
        provider_id: ProviderId::from("claude"),
        title: format!("Session {id}"),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        phase,
        is_hibernated: false,
        has_pending_permission: needs_perm,
        has_pending_question: false,
        has_pending_url_elicitation: false,
        has_artifact_review: false,
        has_unread: phase == ChatPhase::Ready,
        active_subagent_count: u32::from(phase == ChatPhase::Replaying),
        active_bg_task_count: u32::from(phase == ChatPhase::Starting),
        latest_preview: Some("Latest summary preview".to_string()),
        plan_completed: 1,
        plan_total: 3,
        changed_files_count: 2,
        created_at_ms: 1_750_000_000_000,
        updated_at_ms: 1_750_000_010_000,
    }
}

fn sample_host_info() -> RemoteHostInfo {
    RemoteHostInfo {
        host_id: DeviceId::from("0123456789abcdef"),
        host_name: "Studio Mac".to_string(),
        platform: RemoteDevicePlatform::Macos,
        app_version: "3.0.0".to_string(),
        protocol_version: REMOTE_PROTOCOL_MAJOR,
        lan_addresses: vec!["192.168.1.20:47470".to_string()],
        workspaces: vec![
            RemoteWorkspaceSummary {
                id: WorkspaceId::from("ws-main"),
                name: "NiuMaDev".to_string(),
                root_path: "/workspace/demo".to_string(),
                default_provider_id: Some(ProviderId::from("claude")),
                git_branch: Some("main".to_string()),
                temporary: false,
                updated_at_ms: 1_750_000_000_000,
            },
            RemoteWorkspaceSummary {
                id: WorkspaceId::from("ws-temp"),
                name: "Scratchpad".to_string(),
                root_path: "/tmp/scratch".to_string(),
                default_provider_id: None,
                git_branch: None,
                temporary: true,
                updated_at_ms: 1_750_000_005_000,
            },
        ],
        providers: vec![RemoteProviderSummary {
            id: ProviderId::from("claude"),
            provider_type: ProviderType::Claude,
            name: "Claude Code".to_string(),
            icon: Some("claude".to_string()),
            accent_color: Some("#d97757".to_string()),
            enabled: true,
        }],
        provider_quotas: vec![
            ProviderQuotaSnapshot {
                provider_id: ProviderId::from("claude"),
                provider_type: ProviderType::Claude,
                status: ProviderQuotaStatus::Ok,
                source: Some(ProviderQuotaSource::Sdk),
                plan_type: Some("max".to_string()),
                email: Some("dev@example.com".to_string()),
                windows: vec![QuotaWindow {
                    id: "five_hour".to_string(),
                    window_type: QuotaWindowType::Session,
                    label: "5h Session".to_string(),
                    label_i18n_key: None,
                    group: None,
                    group_description: None,
                    used_percent: 42.5,
                    resets_at_ms: Some(1_750_018_000_000),
                    window_duration_mins: Some(300),
                }],
                extra_usage: Some(QuotaExtraUsage::Currency {
                    enabled: true,
                    currency_code: "USD".to_string(),
                    spent: Some(12.5),
                    limit: Some(50.0),
                    spent_percent: Some(25.0),
                    balance: Some(37.5),
                    disabled_reason: None,
                }),
                checked_at_ms: 1_750_000_000_000,
                updated_at_ms: Some(1_750_000_000_000),
                unavailable_reason: None,
                error: None,
                retry_at_ms: None,
            },
            ProviderQuotaSnapshot {
                provider_id: ProviderId::from("codex"),
                provider_type: ProviderType::Codex,
                status: ProviderQuotaStatus::Ok,
                source: Some(ProviderQuotaSource::Rpc),
                plan_type: Some("pro".to_string()),
                email: None,
                windows: Vec::new(),
                extra_usage: Some(QuotaExtraUsage::Credits {
                    enabled: true,
                    balance: Some(500.0),
                    unlimited: false,
                }),
                checked_at_ms: 1_750_000_000_000,
                updated_at_ms: Some(1_750_000_000_000),
                unavailable_reason: None,
                error: None,
                retry_at_ms: None,
            },
        ],
        chats: vec![
            sample_chat_summary("chat-perm", ChatPhase::AwaitingPermission, true),
            sample_chat_summary("chat-replay", ChatPhase::Replaying, false),
            sample_chat_summary("chat-auth", ChatPhase::AuthRequired, false),
            sample_chat_summary("chat-start", ChatPhase::Starting, false),
            sample_chat_summary("chat-ready", ChatPhase::Ready, false),
        ],
    }
}

fn sample_feed_entries() -> Vec<RemoteFeedEntry> {
    vec![
        RemoteFeedEntry {
            chat: sample_chat_summary("chat-perm", ChatPhase::AwaitingPermission, true),
            workspace_name: "NiuMaDev".to_string(),
            provider_name: "Claude Code".to_string(),
            bucket: RemoteFeedBucket::NeedsYou,
            blocker: Some(RemoteFeedBlocker::Permission {
                request_id: "perm-req-1".to_string(),
                tool_name: ToolCallType::SwitchMode.as_str().to_string(),
                title: "Switch to edit mode".to_string(),
                options: vec![PermissionOption {
                    option_id: "allow-once".to_string(),
                    name: "Allow once".to_string(),
                    option_type: PermissionOptionType::AllowOnce,
                    warning: None,
                }],
            }),
        },
        RemoteFeedEntry {
            chat: RemoteChatSummary {
                has_pending_question: true,
                ..sample_chat_summary("chat-question", ChatPhase::Prompting, false)
            },
            workspace_name: "NiuMaDev".to_string(),
            provider_name: "Claude Code".to_string(),
            bucket: RemoteFeedBucket::NeedsYou,
            blocker: Some(RemoteFeedBlocker::Question {
                request_id: "q-req-1".to_string(),
                title: "Confirm deployment targets".to_string(),
            }),
        },
        RemoteFeedEntry {
            chat: RemoteChatSummary {
                has_pending_url_elicitation: true,
                ..sample_chat_summary("chat-url", ChatPhase::Prompting, false)
            },
            workspace_name: "NiuMaDev".to_string(),
            provider_name: "Claude Code".to_string(),
            bucket: RemoteFeedBucket::NeedsYou,
            blocker: Some(RemoteFeedBlocker::UrlElicitation {
                request_id: "url-req-1".to_string(),
                display_host: "auth.example.com".to_string(),
                message: "Complete OAuth sign-in".to_string(),
            }),
        },
        RemoteFeedEntry {
            chat: RemoteChatSummary {
                has_artifact_review: true,
                ..sample_chat_summary("chat-artifact", ChatPhase::Ready, false)
            },
            workspace_name: "NiuMaDev".to_string(),
            provider_name: "Claude Code".to_string(),
            bucket: RemoteFeedBucket::NeedsYou,
            blocker: Some(RemoteFeedBlocker::ArtifactReview {
                artifact_id: "artifact-plan-1".to_string(),
                title: "Cross-Platform Schema Alignment".to_string(),
            }),
        },
        RemoteFeedEntry {
            chat: sample_chat_summary("chat-replay", ChatPhase::Replaying, false),
            workspace_name: "NiuMaDev".to_string(),
            provider_name: "Claude Code".to_string(),
            bucket: RemoteFeedBucket::Working,
            blocker: None,
        },
        RemoteFeedEntry {
            chat: sample_chat_summary("chat-ready", ChatPhase::Ready, false),
            workspace_name: "NiuMaDev".to_string(),
            provider_name: "Claude Code".to_string(),
            bucket: RemoteFeedBucket::Unread,
            blocker: None,
        },
        RemoteFeedEntry {
            chat: sample_chat_summary("chat-auth", ChatPhase::AuthRequired, false),
            workspace_name: "NiuMaDev".to_string(),
            provider_name: "Claude Code".to_string(),
            bucket: RemoteFeedBucket::Earlier,
            blocker: None,
        },
    ]
}

fn sample_chat_patch() -> ChatPatch {
    ChatPatch {
        chat_id: ChatId::from("chat-golden-1"),
        from_revision: 7,
        to_revision: 8,
        ops: vec![
            ViewOp::AppendText {
                item_id: TranscriptItemId::from("a-2"),
                delta: " Done.".to_string(),
            },
            ViewOp::SetStreaming {
                item_id: TranscriptItemId::from("a-2"),
                streaming: false,
            },
            ViewOp::SpliceItems {
                from_index: 15,
                delete_count: 0,
                items: vec![TranscriptItem::Notice(Box::new(NoticeItem {
                    id: TranscriptItemId::from("n-2"),
                    turn: 3,
                    level: NoticeLevel::Warning,
                    notice_type: NoticeType::General,
                    message: "Rate limit nearing threshold".to_string(),
                    created_at_ms: 1_750_000_009_500,
                }))],
            },
            ViewOp::ReplaceSlot {
                slot: ViewSlotPatch::Phase(ChatPhase::Replaying),
            },
        ],
    }
}

#[test]
fn chat_render_payload_golden_fixture_matches_rust_projection() {
    let snapshot = sample_chat_snapshot(ChatPhase::AwaitingPermission);
    let replica = ChatViewReplica::from_snapshot(snapshot);
    let raw = render_chat_payload_json("chat-golden-1", Some(&replica), false, false, None);
    let parsed: Value = serde_json::from_str(&raw).expect("parse rendered chat payload");

    let row_kinds: Vec<&str> = parsed["rows"]
        .as_array()
        .expect("rows array")
        .iter()
        .map(|row| row["kind"].as_str().expect("row kind"))
        .collect();

    for expected_kind in [
        "user",
        "work_group",
        "assistant",
        "question_answer",
        "notice",
        "subagent_group",
        "background_task_group",
        "artifact",
        "turn_diff_rollup",
        "turn_status",
        "single_thought",
        "single_tool_call",
        "turn_divider",
    ] {
        assert!(
            row_kinds.contains(&expected_kind),
            "missing expected row kind {expected_kind} in {row_kinds:?}"
        );
    }

    assert_or_update_golden("chat_render_payload.json", &parsed);
}

#[test]
fn remote_feed_and_host_golden_fixture_matches_rust_serialization() {
    let golden = RemoteFeedAndHostGolden {
        host_info: sample_host_info(),
        feed: sample_feed_entries(),
        background_task_output: sample_background_task_output_snapshot(),
    };
    let value = serde_json::to_value(&golden).expect("serialize remote_feed_and_host");
    assert_or_update_golden("remote_feed_and_host.json", &value);
}

#[test]
fn remote_events_and_commands_golden_fixture_matches_rust_serialization() {
    let host_info = sample_host_info();
    let replaying_snapshot = sample_chat_snapshot(ChatPhase::Replaying);
    let patch = sample_chat_patch();

    let mut answers = BTreeMap::new();
    answers.insert("target".to_string(), json!("ios"));
    answers.insert("target_other".to_string(), json!("Need iPad too"));

    let golden = RemoteEventsAndCommandsGolden {
        attach_results: vec![
            RemoteAttachResult::Snapshot {
                snapshot: Box::new(replaying_snapshot.clone()),
            },
            RemoteAttachResult::Catchup {
                patches: vec![patch.clone()],
                current_revision: 8,
            },
        ],
        blob_put_results: vec![
            RemoteBlobPutResult::AlreadyPresent {
                blob: sample_blob_ref(),
            },
            RemoteBlobPutResult::UploadReady { transfer_id: 42 },
        ],
        events: vec![
            RemoteEvent::HostReady {
                info: Box::new(host_info.clone()),
            },
            RemoteEvent::HostRenamed {
                host_name: "Studio Mac Renamed".to_string(),
            },
            RemoteEvent::WorkspacesChanged {
                workspaces: host_info.workspaces.clone(),
            },
            RemoteEvent::ProvidersChanged {
                providers: host_info.providers.clone(),
            },
            RemoteEvent::ProviderStatus {
                status: Box::new(ProviderStatusSnapshot {
                    provider_id: ProviderId::from("claude"),
                    status: ProviderStatus::Ready,
                    installed: true,
                    resolved_path: Some("/usr/local/bin/claude".to_string()),
                    version: Some("1.2.3".to_string()),
                    checked_at_ms: 1_750_000_000_000,
                    error: None,
                    discovered_models: Some(vec![DiscoveredProviderModel {
                        slug: "claude-opus-4-6".to_string(),
                        name: "Claude Opus 4.6".to_string(),
                        description: Some("Flagship model".to_string()),
                        is_default: Some(true),
                        options: Some(vec![
                            ModelOptionDescriptor::Select {
                                id: "effort".to_string(),
                                label: "Effort".to_string(),
                                description: None,
                                choices: vec![ModelOptionChoice {
                                    value: "high".to_string(),
                                    label: "High".to_string(),
                                    description: None,
                                    is_default: Some(true),
                                }],
                            },
                            ModelOptionDescriptor::Boolean {
                                id: "fast_mode".to_string(),
                                label: "Fast Mode".to_string(),
                                description: None,
                                default_value: Some(false),
                            },
                        ]),
                    }]),
                }),
            },
            RemoteEvent::ProviderQuotas {
                quotas: host_info.provider_quotas.clone(),
            },
            RemoteEvent::ChatSnapshot {
                snapshot: Box::new(replaying_snapshot),
            },
            RemoteEvent::ChatPatch {
                patch: patch.clone(),
            },
            RemoteEvent::ChatSummaryChanged {
                summary: Box::new(sample_chat_summary(
                    "chat-perm",
                    ChatPhase::AwaitingPermission,
                    true,
                )),
            },
            RemoteEvent::ChatDeleted {
                chat_id: ChatId::from("chat-old"),
            },
            RemoteEvent::SubagentPatch {
                chat_id: ChatId::from("chat-golden-1"),
                subagent_id: SubagentId::from("sub-1"),
                patch,
            },
            RemoteEvent::SubagentSummaryUpdated {
                chat_id: ChatId::from("chat-golden-1"),
                summary: Box::new(sample_subagent_summary()),
            },
            RemoteEvent::SubagentRebound {
                chat_id: ChatId::from("chat-golden-1"),
                old_id: SubagentId::from("sub-tmp"),
                new_id: SubagentId::from("sub-1"),
            },
            RemoteEvent::BackgroundTaskOutput {
                chat_id: ChatId::from("chat-golden-1"),
                delta: Box::new(BackgroundTaskOutputDelta {
                    chat_id: ChatId::from("chat-golden-1"),
                    task_id: BackgroundTaskId::from("bg-1"),
                    summary: Some(sample_stopping_background_task()),
                    chunks: vec![BackgroundTaskOutputChunk {
                        text: "draining logs\n".to_string(),
                        channel: None,
                        at_ms: Some(1_750_000_009_100),
                        gap_before: Some(true),
                    }],
                    replace: Some(false),
                    truncated: Some(false),
                    streaming: Some(true),
                }),
            },
        ],
        commands: vec![
            RemoteCommand::PromptSubmit {
                chat_id: ChatId::from("chat-golden-1"),
                text: "Apply patch to these references".to_string(),
                attachments: vec![sample_blob_ref()],
                references: sample_file_references(),
                intent: PromptSubmitIntent::Steer,
            },
            RemoteCommand::WorkspaceSearchFiles {
                workspace_id: WorkspaceId::from("ws-main"),
                query: "transcript".to_string(),
                limit: Some(8),
            },
            RemoteCommand::QuestionRespond {
                chat_id: ChatId::from("chat-golden-1"),
                request_id: "q-req-1".to_string(),
                answers: Some(answers),
            },
            RemoteCommand::ArtifactReview {
                chat_id: ChatId::from("chat-golden-1"),
                artifact_id: "artifact-plan-1".to_string(),
                action: ArtifactReviewAction::Approve,
            },
            RemoteCommand::ConfigSet {
                chat_id: ChatId::from("chat-golden-1"),
                config_id: "fast_mode".to_string(),
                value: "true".to_string(),
            },
        ],
    };

    let value = serde_json::to_value(&golden).expect("serialize remote_events_and_commands");
    assert_or_update_golden("remote_events_and_commands.json", &value);
}

#[test]
fn compute_diff_payload_accepts_js_safe_string_integer_and_rounded_float_hashes() {
    let diff = sample_precomputed_tool_diff("src/lib.rs");
    let canonical_json = serde_json::to_string(&diff).expect("serialize ToolDiff");
    assert!(canonical_json.contains("\"contentHash\":\"18446744073709551615\""));

    let from_string = compute_diff_payload_json(&canonical_json).expect("string contentHash diff");
    let parsed_string: Value = serde_json::from_str(&from_string).expect("parse diff result");

    assert!(
        parsed_string["unifiedPatch"]
            .as_str()
            .expect("patch string")
            .contains("+let extra = 3;")
    );

    let legacy_int_json = canonical_json.replace(
        "\"contentHash\":\"18446744073709551615\"",
        "\"contentHash\":18446744073709551615",
    );
    let from_int = compute_diff_payload_json(&legacy_int_json).expect("integer contentHash diff");
    assert_eq!(from_int, from_string);

    let legacy_float_json = canonical_json.replace(
        "\"contentHash\":\"18446744073709551615\"",
        "\"contentHash\":1.8446744073709552e19",
    );
    let from_float =
        compute_diff_payload_json(&legacy_float_json).expect("rounded float contentHash diff");
    assert_eq!(from_float, from_string);
}
