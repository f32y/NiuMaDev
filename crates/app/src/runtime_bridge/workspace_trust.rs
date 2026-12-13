//! Workspace repository script inspection and pre-trust approval operations.

use std::collections::BTreeMap;
use std::env;
use std::sync::Arc;

use nmd_protocol::provider::ProviderConfig;
use nmd_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, WorkspaceTrustApproveResult,
    WorkspaceTrustPrepareResult,
};
use nmd_protocol::workspace::WorkspaceConfig;
use nmd_runtime::provider_ops::{
    apply_driver_dir_env, apply_resolved_env, resolve_effective_provider_env,
};
use nmd_runtime::workspace::{
    WORKSPACE_PRETRUST_TARGET_KEY, WorkspaceTrustEnvOptions,
    approve_workspace_scripts_and_pre_trust, prepare_workspace_pre_trust,
    resolve_agent_trust_preset, should_pre_trust_workspace,
};

use super::{RuntimeBridge, now_ms};

impl RuntimeBridge {
    pub fn should_prepare_workspace_trust(
        &self,
        workspace: &WorkspaceConfig,
        provider: &ProviderConfig,
        global_auto_pre_trust: bool,
    ) -> bool {
        should_pre_trust_workspace(global_auto_pre_trust, workspace.trust_policy)
            && resolve_agent_trust_preset(provider.kind()).is_some()
    }

    pub async fn prepare_workspace_trust(
        &self,
        workspace: &WorkspaceConfig,
        provider: &ProviderConfig,
        global_auto_pre_trust: bool,
    ) -> WorkspaceTrustPrepareResult {
        let _ = self.inner.db.flush().await;

        let ws_id = workspace.id.clone();

        let stored_trust = self
            .inner
            .db
            .read(move |db| db.get_repo_script_trust(&ws_id, WORKSPACE_PRETRUST_TARGET_KEY))
            .await
            .ok()
            .flatten();

        let env_opts = self.trust_env_options_for_provider(provider).await;
        let workspace = workspace.clone();
        let provider_kind = provider.kind();

        self.run_on_background(move || {
            prepare_workspace_pre_trust(
                &workspace,
                provider_kind,
                global_auto_pre_trust,
                stored_trust.as_ref(),
                &env_opts,
            )
        })
        .await
    }

    pub async fn approve_workspace_trust(
        &self,
        workspace: &WorkspaceConfig,
        provider: &ProviderConfig,
        global_auto_pre_trust: bool,
        bundle_hash: String,
        files: Vec<RepoScriptFileDigest>,
        mode: RepoScriptApprovalMode,
    ) -> WorkspaceTrustApproveResult {
        let _ = self.inner.db.flush().await;

        let ws_id = workspace.id.clone();

        let existing = self
            .inner
            .db
            .read(move |db| db.get_repo_script_trust(&ws_id, WORKSPACE_PRETRUST_TARGET_KEY))
            .await
            .ok()
            .flatten();

        let env_opts = self.trust_env_options_for_provider(provider).await;
        let workspace = workspace.clone();
        let provider_kind = provider.kind();
        let timestamp_ms = now_ms();

        let (result, to_persist) = self
            .run_on_background(move || {
                let mut to_persist = None;

                let result = approve_workspace_scripts_and_pre_trust(
                    &workspace,
                    Some(provider_kind),
                    global_auto_pre_trust,
                    existing.as_ref(),
                    bundle_hash,
                    files,
                    mode,
                    timestamp_ms,
                    |record| {
                        to_persist = Some(record.clone());
                    },
                    &env_opts,
                );

                (result, to_persist)
            })
            .await;

        if let Some(record) = to_persist {
            let _ = self
                .inner
                .db
                .write(move |db| db.upsert_repo_script_trust(&record))
                .await;
        }

        result
    }

    async fn run_on_background<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        if let Some(bg) = self.inner.background_executor.get() {
            return bg.spawn(async move { f() }).await;
        }

        if tokio::runtime::Handle::try_current().is_ok() {
            return nmd_platform::blocking::run_blocking(f)
                .await
                .expect("workspace trust blocking task must not panic");
        }

        f()
    }

    pub(super) async fn trust_env_options_for_provider(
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

        let provider_clone = provider.clone();
        let cipher = Arc::clone(&self.inner.cipher);

        let effective = self
            .inner
            .db
            .read(move |db| {
                let provider_secrets = db
                    .list_provider_secrets(&provider_clone.id)
                    .unwrap_or_default();

                let global_env = db.get_global_env().unwrap_or_default();
                let global_secrets = db.list_global_secrets().unwrap_or_default();

                Ok(resolve_effective_provider_env(
                    &provider_clone,
                    &provider_secrets,
                    &global_env,
                    &global_secrets,
                    &cipher,
                ))
            })
            .await
            .unwrap_or_default();

        apply_resolved_env(&mut env_map, &effective);

        apply_driver_dir_env(&mut env_map, &provider.options);

        WorkspaceTrustEnvOptions {
            agent_home,
            env: env_map,
        }
    }
}
