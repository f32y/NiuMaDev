use nmd_protocol::chat::{ChatPhase, ToolDiff, ViewSlots};
use nmd_remote_core::{
    ChatViewReplica, DiffLine, DiffLineKind, GroupedRow, WorkStep, compute_diff_lines,
    format_unified_patch, group_transcript,
};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebChatRenderPayload<'a> {
    pub chat_id: &'a str,
    pub revision: u64,
    pub start_index: usize,
    pub end_index: usize,
    pub total_items: usize,
    pub has_older: bool,
    pub is_hibernated_preview: bool,
    pub is_loading: bool,
    pub error_message: Option<&'a str>,
    pub slots: &'a ViewSlots,
    pub rows: Vec<WebGroupedRow>,
}

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum WebGroupedRow {
    User {
        item: Value,
    },
    Assistant {
        item: Value,
    },
    WorkGroup {
        id: String,
        turn: u32,
        is_streaming: bool,
        completed_count: usize,
        failed_count: usize,
        active_preview: Option<String>,
        steps: Vec<Value>,
    },
    SingleThought {
        item: Value,
    },
    SingleToolCall {
        item: Value,
    },
    TurnDiffRollup {
        id: String,
        turn: u32,
        total_added: u32,
        total_deleted: u32,
        partial: bool,
        files: Vec<WebFileDiffSummary>,
    },
    QuestionAnswer {
        item: Value,
    },
    Notice {
        item: Value,
    },
    TurnStatus {
        item: Value,
    },
    SubagentGroup {
        id: String,
        turn: u32,
        items: Vec<Value>,
    },
    BackgroundTaskGroup {
        id: String,
        turn: u32,
        items: Vec<Value>,
    },
    Artifact {
        item: Value,
    },
    TurnDivider {
        id: String,
        turn: u32,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebFileDiffSummary {
    pub path: String,
    pub change_kind: String,
    pub added: u32,
    pub deleted: u32,
    pub truncated: bool,
    pub diff: ToolDiff,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebDiffResultPayload {
    pub lines: Vec<WebDiffLine>,
    pub unified_patch: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebDiffLine {
    pub kind: &'static str,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

pub(crate) fn render_replica_json(
    replica: &ChatViewReplica,
    is_hibernated_preview: bool,
    is_loading: bool,
    error_message: Option<&str>,
) -> String {
    let snap = replica.snapshot();

    let active_turn = if matches!(
        snap.slots.phase,
        ChatPhase::Starting | ChatPhase::Prompting | ChatPhase::Cancelling
    ) {
        snap.items.last().map(|item| item.turn())
    } else {
        None
    };

    let rows: Vec<WebGroupedRow> = group_transcript(replica.items(), active_turn)
        .into_iter()
        .map(to_web_row)
        .collect();

    let payload = WebChatRenderPayload {
        chat_id: snap.chat_id.as_str(),
        revision: snap.cursor.revision,
        start_index: snap.cursor.start_index,
        end_index: snap.cursor.end_index,
        total_items: snap.cursor.total_items,
        has_older: replica.has_older_items(),
        is_hibernated_preview,
        is_loading,
        error_message,
        slots: &snap.slots,
        rows,
    };

    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
}

pub(crate) fn render_subagent_rows_json(replica: &ChatViewReplica) -> String {
    let rows: Vec<WebGroupedRow> = group_transcript(replica.items(), None)
        .into_iter()
        .map(to_web_row)
        .collect();

    let snap = replica.snapshot();

    serde_json::to_string(&json!({
        "revision": snap.cursor.revision,
        "startIndex": snap.cursor.start_index,
        "endIndex": snap.cursor.end_index,
        "totalItems": snap.cursor.total_items,
        "hasOlder": replica.has_older_items(),
        "rows": rows,
    }))
    .unwrap_or_else(|_| "{}".to_string())
}

pub(crate) fn compute_diff_payload_json(diff_json: &str) -> Result<String, String> {
    let diff: ToolDiff =
        serde_json::from_str(diff_json).map_err(|err| format!("invalid ToolDiff JSON: {err}"))?;

    let lines = compute_diff_lines(&diff)
        .into_iter()
        .map(to_web_diff_line)
        .collect();

    let unified_patch = format_unified_patch(&diff);

    serde_json::to_string(&WebDiffResultPayload {
        lines,
        unified_patch,
    })
    .map_err(|err| err.to_string())
}

fn to_web_diff_line(line: DiffLine) -> WebDiffLine {
    let kind = match line.kind {
        DiffLineKind::Context => "context",
        DiffLineKind::Added => "added",
        DiffLineKind::Deleted => "deleted",
        DiffLineKind::Gap => "gap",
    };

    WebDiffLine {
        kind,
        old_line: line.old_line,
        new_line: line.new_line,
        text: line.text,
    }
}

fn to_web_row(row: GroupedRow) -> WebGroupedRow {
    match row {
        GroupedRow::User(item) => WebGroupedRow::User {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::Assistant(item) => WebGroupedRow::Assistant {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::WorkGroup(group) => WebGroupedRow::WorkGroup {
            id: group.id,
            turn: group.turn,
            is_streaming: group.is_streaming,
            completed_count: group.completed_count,
            failed_count: group.failed_count,
            active_preview: group.active_preview,
            steps: group
                .steps
                .into_iter()
                .map(|step| match step {
                    WorkStep::Thought(t) => json!({ "kind": "thought", "item": t }),
                    WorkStep::ToolCall(tc) => json!({ "kind": "tool_call", "item": tc }),
                })
                .collect(),
        },
        GroupedRow::SingleThought(item) => WebGroupedRow::SingleThought {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::SingleToolCall(item) => WebGroupedRow::SingleToolCall {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::TurnDiffRollup(rollup) => WebGroupedRow::TurnDiffRollup {
            id: rollup.id,
            turn: rollup.turn,
            total_added: rollup.total_added,
            total_deleted: rollup.total_deleted,
            partial: rollup.partial,
            files: rollup
                .files
                .into_iter()
                .map(|f| WebFileDiffSummary {
                    path: f.path,
                    change_kind: format!("{:?}", f.change_kind).to_ascii_lowercase(),
                    added: f.added,
                    deleted: f.deleted,
                    truncated: f.truncated,
                    diff: f.diff,
                })
                .collect(),
        },
        GroupedRow::QuestionAnswer(item) => WebGroupedRow::QuestionAnswer {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::Notice(item) => WebGroupedRow::Notice {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::TurnStatus(item) => WebGroupedRow::TurnStatus {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::SubagentGroup { id, turn, items } => WebGroupedRow::SubagentGroup {
            id,
            turn,
            items: items
                .into_iter()
                .map(|item| serde_json::to_value(item).unwrap_or(Value::Null))
                .collect(),
        },
        GroupedRow::BackgroundTaskGroup { id, turn, items } => WebGroupedRow::BackgroundTaskGroup {
            id,
            turn,
            items: items
                .into_iter()
                .map(|item| serde_json::to_value(item).unwrap_or(Value::Null))
                .collect(),
        },
        GroupedRow::Artifact(item) => WebGroupedRow::Artifact {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::TurnDivider { id, turn } => WebGroupedRow::TurnDivider { id, turn },
    }
}
