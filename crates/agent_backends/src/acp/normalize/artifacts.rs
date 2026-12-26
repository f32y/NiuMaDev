//! ACP plan and file artifact extraction helpers.

use nmd_agent_core::agent_client::ArtifactUpsertData;
use nmd_agent_core::json_serde::{
    default_on_error, lenient_bool, lenient_opt_bool, non_empty_trimmed, parse_map_ref,
    parse_value_ref,
};
use nmd_base::path::normalize_local_path;
use nmd_chat_core::format_assistant_reply_preview;
use nmd_protocol::chat::{ArtifactStatus, ArtifactType, ToolLocation};
use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AcpArtifactPayloadDto {
    path: Option<String>,
    file_path: Option<String>,
    uri: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    title: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    name: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    artifact_id: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    id: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    summary: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    description: Option<String>,
    #[serde(alias = "request_feedback", deserialize_with = "lenient_bool")]
    request_feedback: bool,
    artifact_kind: Option<String>,
    artifact_type: Option<String>,
    kind: Option<String>,
    status: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AcpToolArtifactMetaDto {
    #[serde(
        rename = "UserFacing",
        alias = "userFacing",
        deserialize_with = "lenient_opt_bool"
    )]
    user_facing: Option<bool>,
    #[serde(
        rename = "Summary",
        alias = "summary",
        deserialize_with = "non_empty_trimmed"
    )]
    summary: Option<String>,
    #[serde(
        rename = "RequestFeedback",
        alias = "requestFeedback",
        deserialize_with = "lenient_bool"
    )]
    request_feedback: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AcpToolArtifactInputDto {
    #[serde(
        rename = "ArtifactMetadata",
        alias = "artifactMetadata",
        deserialize_with = "default_on_error"
    )]
    artifact_metadata: Option<AcpToolArtifactMetaDto>,
    #[serde(rename = "Path")]
    path_pascal: Option<String>,
    path: Option<String>,
    file_path: Option<String>,
    #[serde(rename = "TargetFile")]
    target_file: Option<String>,
    #[serde(rename = "Content", alias = "content")]
    content: Option<String>,
}

impl AcpToolArtifactInputDto {
    fn normalized_path(&self, include_snake_file_path: bool) -> Option<String> {
        let raw = self
            .path_pascal
            .as_deref()
            .or(self.path.as_deref())
            .or_else(|| {
                include_snake_file_path
                    .then_some(self.file_path.as_deref())
                    .flatten()
            })
            .or(self.target_file.as_deref())?;
        let normalized = normalize_local_path(raw);
        (!normalized.is_empty()).then_some(normalized)
    }
}

pub(super) fn normalize_artifact_update(update: &Map<String, Value>) -> Option<ArtifactUpsertData> {
    let payload = update
        .get("artifact")
        .and_then(Value::as_object)
        .unwrap_or(update);
    let dto: AcpArtifactPayloadDto = parse_map_ref(payload)?;

    let path = dto
        .path
        .or(dto.file_path)
        .or(dto.uri)
        .map(|raw| normalize_local_path(&raw))
        .filter(|s| !s.is_empty());

    let title = dto.title.or(dto.name).or_else(|| {
        path.as_deref()
            .and_then(basename_from_path)
            .map(ToString::to_string)
    })?;

    let artifact_id = dto
        .artifact_id
        .or(dto.id)
        .or_else(|| path.clone())
        .unwrap_or_else(|| title.clone());

    let summary = dto.summary.or(dto.description);
    let request_feedback = dto.request_feedback;

    let kind_raw = dto
        .artifact_kind
        .or(dto.artifact_type)
        .or(dto.kind)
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

    let status_raw = dto.status.unwrap_or_default().to_ascii_lowercase();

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
    let input = raw_input.and_then(parse_value_ref::<AcpToolArtifactInputDto>);

    if let Some(meta) = input
        .as_ref()
        .and_then(|dto| dto.artifact_metadata.as_ref())
    {
        if !meta.user_facing.unwrap_or(true) {
            return None;
        }

        let path = input
            .as_ref()
            .and_then(|dto| dto.normalized_path(false))
            .or_else(|| locations.first().map(|loc| loc.path.clone()));

        let title = path
            .as_deref()
            .and_then(basename_from_path)
            .unwrap_or("implementation_plan.md")
            .to_string();

        let request_feedback = meta.request_feedback;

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
            summary: meta.summary.clone(),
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

    let path = input
        .as_ref()
        .and_then(|dto| dto.normalized_path(true))
        .or_else(|| locations.first().map(|loc| loc.path.clone()))?;

    if !is_plan_artifact_path(&path) {
        return None;
    }

    let title = basename_from_path(&path)
        .unwrap_or("implementation_plan.md")
        .to_string();

    let summary = input
        .as_ref()
        .and_then(|dto| dto.content.as_deref())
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
