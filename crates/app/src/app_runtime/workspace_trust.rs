//! Workspace repository script inspection and pre-trust approval operations.

use std::collections::BTreeMap;
use std::env;

use gpui::{BackgroundExecutor, Task};
use nmd_base::id::WorkspaceId;
use nmd_chat::provider_ops::apply_resolved_env;
use nmd_chat::workspace::{
    WORKSPACE_PRETRUST_TARGET_KEY, WorkspaceTrustEnvOptions,
    approve_workspace_scripts_and_pre_trust, harness_supports_workspace_trust,
    prepare_workspace_pre_trust, should_pre_trust_workspace,
};
use nmd_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, WorkspaceTrustApproveResult,
    WorkspaceTrustPrepareResult,
};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{RepoScriptTrustRecord, WorkspaceConfig};

use crate::app_runtime::{AppRuntime, now_ms};

impl AppRuntime {
    pub fn should_prepare_workspace_trust(
        &self,
        workspace: &WorkspaceConfig,
        provider: &ProviderConfig,
        global_auto_pre_trust: bool,
    ) -> bool {
        should_pre_trust_workspace(global_auto_pre_trust, workspace.trust_policy)
            && harness_supports_workspace_trust(self.harnesses(), provider.ty())
    }

    async fn load_trust_context(
        &self,
        workspace_id: &WorkspaceId,
        provider: &ProviderConfig,
    ) -> (Option<RepoScriptTrustRecord>, WorkspaceTrustEnvOptions) {
        let _ = self.inner.db.flush().await;
        let ws_id = workspace_id.clone();

        let stored_trust = self
            .inner
            .db
            .read(move |db| db.get_repo_script_trust(&ws_id, WORKSPACE_PRETRUST_TARGET_KEY))
            .await
            .ok()
            .flatten();

        let env_opts = self.trust_env_options_for_provider(provider).await;
        (stored_trust, env_opts)
    }

    /// Evaluates repository script trust for `workspace` on `bg` so filesystem scans never run on
    /// GPUI's UI thread.
    pub fn prepare_workspace_trust(
        &self,
        workspace: WorkspaceConfig,
        provider: ProviderConfig,
        global_auto_pre_trust: bool,
        bg: &BackgroundExecutor,
    ) -> Task<WorkspaceTrustPrepareResult> {
        let this = self.clone();

        bg.spawn(async move {
            let (stored_trust, env_opts) = this.load_trust_context(&workspace.id, &provider).await;

            prepare_workspace_pre_trust(
                this.harnesses(),
                &workspace,
                provider.ty(),
                global_auto_pre_trust,
                stored_trust.as_ref(),
                &env_opts,
            )
        })
    }

    /// Applies repository script approval and writes native agent trust config on `bg`.
    #[allow(clippy::too_many_arguments)]
    pub fn approve_workspace_trust(
        &self,
        workspace: WorkspaceConfig,
        provider: ProviderConfig,
        global_auto_pre_trust: bool,
        bundle_hash: String,
        files: Vec<RepoScriptFileDigest>,
        mode: RepoScriptApprovalMode,
        bg: &BackgroundExecutor,
    ) -> Task<WorkspaceTrustApproveResult> {
        let this = self.clone();

        bg.spawn(async move {
            let (existing, env_opts) = this.load_trust_context(&workspace.id, &provider).await;
            let mut to_persist = None;

            let result = approve_workspace_scripts_and_pre_trust(
                this.harnesses(),
                &workspace,
                Some(provider.ty()),
                global_auto_pre_trust,
                existing.as_ref(),
                bundle_hash,
                files,
                mode,
                now_ms(),
                |record| to_persist = Some(record.clone()),
                &env_opts,
            );

            if let Some(record) = to_persist {
                let _ = this
                    .inner
                    .db
                    .write(move |db| db.upsert_repo_script_trust(&record))
                    .await;
            }

            result
        })
    }

    async fn trust_env_options_for_provider(
        &self,
        provider: &ProviderConfig,
    ) -> WorkspaceTrustEnvOptions {
        let (agent_home, mut env_map) = if let Some(agent_home) = &self.inner.trust_agent_home {
            let home_str = agent_home.to_string_lossy().to_string();
            let mut map = BTreeMap::new();
            map.insert("HOME".to_string(), home_str.clone());
            map.insert("USERPROFILE".to_string(), home_str);
            (Some(agent_home.clone()), map)
        } else {
            (None, env::vars().collect())
        };

        let effective = self
            .inner
            .chat_runtime
            .resolve_effective_provider_env_for(provider)
            .await
            .unwrap_or_default();

        apply_resolved_env(&mut env_map, &effective);

        if let Some(harness) = self.harnesses().get(provider.ty()) {
            harness
                .config_ops()
                .apply_dir_env(&mut env_map, &provider.options);
        }

        WorkspaceTrustEnvOptions {
            agent_home,
            env: env_map,
        }
    }
}
