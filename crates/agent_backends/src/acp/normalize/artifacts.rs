//! ACP plan and file artifact extraction helpers.

use nmd_agent_core::agent_client::ArtifactUpsertData;
use nmd_base::path::normalize_local_path;
use nmd_chat_core::format_assistant_reply_preview;
use nmd_protocol::chat::{ArtifactStatus, ArtifactType, ToolLocation};
use serde_json::{Map, Value};

pub(super) fn normalize_artifact_update(update: &Map<String, Value>) -> Option<ArtifactUpsertData> {
    let payload = update
        .get("artifact")
        .and_then(Value::as_object)
        .unwrap_or(update);

    let path = payload
        .get("path")
        .or_else(|| payload.get("filePath"))
        .or_else(|| payload.get("uri"))
        .and_then(Value::as_str)
        .map(normalize_local_path)
        .filter(|s| !s.is_empty());

    let title = payload
        .get("title")
        .or_else(|| payload.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            path.as_deref()
                .and_then(basename_from_path)
                .map(ToString::to_string)
        })?;

    let artifact_id = payload
        .get("artifactId")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| path.clone())
        .unwrap_or_else(|| title.clone());

    let summary = payload
        .get("summary")
        .or_else(|| payload.get("description"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let request_feedback = payload
        .get("requestFeedback")
        .or_else(|| payload.get("request_feedback"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let kind_raw = payload
        .get("artifactKind")
        .or_else(|| payload.get("artifactType"))
        .or_else(|| payload.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    let artifact_kind =
        if kind_raw.contains("plan") || is_plan_artifact_path(path.as_deref().unwrap_or(&title)) {
            ArtifactType::Plan
        } else if kind_raw.contains("doc") || kind_raw.contains("markdown") {
            ArtifactType::Document
        } else {
            ArtifactType::Other
        };

    let status_raw = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    let status = match status_raw.as_str() {
        "approved" | "accepted" | "proceeded" => ArtifactStatus::Approved,
        "dismissed" | "rejected" | "cancelled" => ArtifactStatus::Dismissed,
        "awaiting_review" | "pending_review" | "needs_review" => ArtifactStatus::AwaitingReview,
        _ if request_feedback => ArtifactStatus::AwaitingReview,
        _ => ArtifactStatus::Draft,
    };

    Some(ArtifactUpsertData {
        artifact_id,
        artifact_type: artifact_kind,
        title,
        summary,
        path,
        request_feedback,
        status,
    })
}

pub(super) fn extract_artifact_from_tool_call(
    tool_name: &str,
    raw_input: Option<&Value>,
    locations: &[ToolLocation],
) -> Option<ArtifactUpsertData> {
    let lower_tool = tool_name.to_ascii_lowercase();
    let is_write_tool = matches!(
        lower_tool.as_str(),
        "write_file" | "edit_file" | "write_to_file" | "replace_file_content" | "write" | "edit"
    );
    let input_obj = raw_input.and_then(Value::as_object);

    if let Some(meta) = input_obj
        .and_then(|obj| {
            obj.get("ArtifactMetadata")
                .or_else(|| obj.get("artifactMetadata"))
        })
        .and_then(Value::as_object)
    {
        let user_facing = meta
            .get("UserFacing")
            .or_else(|| meta.get("userFacing"))
            .and_then(Value::as_bool)
            .unwrap_or(true);

        if !user_facing {
            return None;
        }

        let path = input_obj
            .and_then(|obj| {
                obj.get("Path")
                    .or_else(|| obj.get("path"))
                    .or_else(|| obj.get("TargetFile"))
                    .and_then(Value::as_str)
            })
            .map(normalize_local_path)
            .filter(|s| !s.is_empty())
            .or_else(|| locations.first().map(|loc| loc.path.clone()));

        let title = path
            .as_deref()
            .and_then(basename_from_path)
            .unwrap_or("implementation_plan.md")
            .to_string();

        let summary = meta
            .get("Summary")
            .or_else(|| meta.get("summary"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let request_feedback = meta
            .get("RequestFeedback")
            .or_else(|| meta.get("requestFeedback"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let artifact_kind =
            if is_plan_artifact_path(path.as_deref().unwrap_or(&title)) || request_feedback {
                ArtifactType::Plan
            } else {
                ArtifactType::Document
            };

        return Some(ArtifactUpsertData {
            artifact_id: path.clone().unwrap_or_else(|| title.clone()),
            artifact_type: artifact_kind,
            title,
            summary,
            path,
            request_feedback,
            status: if request_feedback {
                ArtifactStatus::AwaitingReview
            } else {
                ArtifactStatus::Draft
            },
        });
    }

    if !is_write_tool {
        return None;
    }

    let path = input_obj
        .and_then(|obj| {
            obj.get("Path")
                .or_else(|| obj.get("path"))
                .or_else(|| obj.get("file_path"))
                .or_else(|| obj.get("TargetFile"))
                .and_then(Value::as_str)
        })
        .map(normalize_local_path)
        .filter(|s| !s.is_empty())
        .or_else(|| locations.first().map(|loc| loc.path.clone()))?;

    if !is_plan_artifact_path(&path) {
        return None;
    }

    let title = basename_from_path(&path)
        .unwrap_or("implementation_plan.md")
        .to_string();

    let summary = input_obj
        .and_then(|obj| {
            obj.get("Content")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)
        })
        .and_then(|content| format_assistant_reply_preview(content, 240));

    Some(ArtifactUpsertData {
        artifact_id: path.clone(),
        artifact_type: ArtifactType::Plan,
        title,
        summary,
        path: Some(path),
        request_feedback: true,
        status: ArtifactStatus::AwaitingReview,
    })
}

pub(super) fn basename_from_path(path: &str) -> Option<&str> {
    path.rsplit(['/', '\\']).find(|part| !part.is_empty())
}

pub(super) fn is_plan_artifact_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = basename_from_path(&lower).unwrap_or(&lower);
    base == "implementation_plan.md"
        || base == "plan.md"
        || base.ends_with(".plan.md")
        || base.ends_with("_plan.md")
}
