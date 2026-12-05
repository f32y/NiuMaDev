use serde::{Deserialize, Serialize};

use crate::id::WorkspaceId;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkspaceTrustPolicy {
    #[default]
    #[serde(rename = "pre-trust")]
    PreTrust,
    #[serde(rename = "agent-asks")]
    AgentAsks,
}

impl WorkspaceTrustPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreTrust => "pre-trust",
            Self::AgentAsks => "agent-asks",
        }
    }

    pub fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("agent-asks") => Self::AgentAsks,
            _ => Self::PreTrust,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoScriptFileStatus {
    New,
    Modified,
    Unchanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoScriptFileDigest {
    pub display_path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectedRepoScriptFile {
    pub display_path: String,
    pub absolute_path: String,
    pub sha256: String,
    pub status: RepoScriptFileStatus,
    pub content: String,
    pub truncated: bool,
    pub byte_size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceTrustDisabledReason {
    GlobalOff,
    WorkspaceAgentAsks,
    UnsupportedHarness,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkspaceTrustPrepareResult {
    Disabled {
        reason: WorkspaceTrustDisabledReason,
    },
    #[serde(rename_all = "camelCase")]
    TooBroad { skipped_dirs: Vec<String> },
    #[serde(rename_all = "camelCase")]
    Trusted {
        pre_trusted_dirs: Vec<String>,
        skipped_dirs: Vec<String>,
        bundle_hash: Option<String>,
        file_count: u64,
    },
    #[serde(rename_all = "camelCase")]
    NeedsApproval {
        workspace_id: WorkspaceId,
        workspace_name: String,
        #[serde(rename = "harnessId")]
        backend_id: String,
        target_dirs: Vec<String>,
        skipped_dirs: Vec<String>,
        bundle_hash: String,
        previously_approved: bool,
        files: Vec<InspectedRepoScriptFile>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoScriptApprovalMode {
    Hash,
    Always,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTrustApproveResult {
    pub approved: bool,
    pub always_trust: bool,
    pub pre_trusted_dirs: Vec<String>,
    pub skipped_dirs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTrustRecordSummary {
    pub workspace_id: WorkspaceId,
    pub latest_hash: Option<String>,
    pub approved_hash_count: u64,
    pub always_trust: bool,
    pub approved_files: Vec<RepoScriptFileDigest>,
    pub approved_at_ms: u64,
    pub updated_at_ms: u64,
}
