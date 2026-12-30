use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, slice};

use nmd_base::id::{McpServerId, WorkspaceId};
use nmd_chat::harness::{
    DiscoveredExternalMcp, ExternalMcpOrigin, HarnessRegistry, HarnessWorkspaceIntegration,
    MockHarness, TrustWriteOutcome,
};
use nmd_chat::workspace::{
    McpImportConflictStrategy, WORKSPACE_MCP_JSON_ORIGIN, WORKSPACE_PRETRUST_TARGET_KEY,
    WorkspaceFileIndex, WorkspaceFileIndexOptions, WorkspaceTrustEnvOptions,
    approve_workspace_scripts_and_pre_trust, discover_external_mcp_configs_with_env,
    import_mcp_servers_into_db, is_too_broad_to_pre_trust, parse_mcp_config_json,
    prepare_workspace_pre_trust, resolve_effective_mcp_servers,
};
use nmd_protocol::chat::FileReferenceType;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, RepoScriptFileStatus,
    WorkspaceTrustDisabledReason, WorkspaceTrustPolicy, WorkspaceTrustPrepareResult,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::Database;
use nmd_storage::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::records::WorkspaceConfig;
use nmd_storage::secret_cipher::SecretCipher;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::time::sleep;

struct RecordingTrustWorkspace {
    granted: Arc<Mutex<Vec<PathBuf>>>,
}

impl HarnessWorkspaceIntegration for RecordingTrustWorkspace {
    fn sensitive_repo_paths(&self) -> &'static [&'static str] {
        &[".mock/settings.json"]
    }

    fn supports_trust(&self) -> bool {
        true
    }

    fn grant_workspace_trust_blocking(
        &self,
        workspace_dir: &Path,
        _env: &BTreeMap<String, String>,
    ) -> Result<TrustWriteOutcome, String> {
        self.granted.lock().push(workspace_dir.to_path_buf());
        Ok(TrustWriteOutcome::Granted)
    }

    fn discover_external_mcp_blocking(
        &self,
        _workspace_dir: Option<&Path>,
        env: &BTreeMap<String, String>,
    ) -> Vec<DiscoveredExternalMcp> {
        let Some(home) = env.get("HOME") else {
            return Vec::new();
        };

        vec![DiscoveredExternalMcp {
            origin: ExternalMcpOrigin {
                key: "mock-global",
                display_name: "Mock Global",
                scope: McpServerScope::Global,
            },
            path: PathBuf::from(home).join("mock.json"),
            servers: vec![McpServerConfig {
                id: McpServerId::from("mcp-mock-global"),
                name: "mock_global".to_string(),
                scope: McpServerScope::Global,
                workspace_id: None,
                enabled: true,
                transport: McpTransportConfig::Stdio {
                    command: "mock-mcp".to_string(),
                    args: Vec::new(),
                    env: Vec::new(),
                    share_via_http: false,
                },
                updated_at_ms: 1,
            }],
            warnings: Vec::new(),
        }]
    }
}

fn make_workspace(id: &str, root: PathBuf, additional_dirs: Vec<String>) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: "Test Workspace".to_string(),
        root_path: root.to_string_lossy().to_string(),
        additional_dirs,
        trust_policy: Some(WorkspaceTrustPolicy::PreTrust),
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    }
}

#[tokio::test]
async fn workspace_file_index_walk_fuzzy_top_k_dedup_invalidation_and_resolve() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path().join("repo");
    let extra = temp.path().join("shared_lib");
    fs::create_dir_all(root.join("src/features/transcript")).expect("create src");
    fs::create_dir_all(root.join("node_modules/pkg")).expect("create node_modules");
    fs::create_dir_all(root.join("target/debug")).expect("create target");
    fs::create_dir_all(extra.join("utils")).expect("create extra");

    fs::write(root.join("README.md"), "# Demo\n").expect("write readme");
    fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("write main");
    fs::write(root.join("src/features/transcript/view.rs"), "// view\n").expect("write view");

    fs::write(
        root.join("src/features/transcript/entries.rs"),
        "// entries\n",
    )
    .expect("write entries");

    fs::write(
        root.join("node_modules/pkg/index.js"),
        "module.exports = 1;\n",
    )
    .expect("write ignored");

    fs::write(root.join("target/debug/app"), "bin").expect("write ignored target");
    fs::write(extra.join("utils/format.rs"), "// fmt\n").expect("write extra file");

    let ws = make_workspace(
        "ws-idx",
        root.clone(),
        vec![extra.to_string_lossy().to_string()],
    );

    let index = WorkspaceFileIndex::new(WorkspaceFileIndexOptions {
        cache_ttl: Duration::from_secs(30),
        max_cached_workspaces: 4,
        max_index_files: 500,
        max_index_entries: 1000,
    });

    // 1. Concurrent cold searches deduplicate into a single build.
    let (r1, r2, r3) = tokio::join!(
        index.search(&ws, "view", 10),
        index.search(&ws, "main.rs", 10),
        index.search(&ws, "format", 10),
    );

    assert_eq!(index.build_count(), 1);
    assert!(!r1.truncated);
    assert_eq!(r1.files[0].relative_path, "src/features/transcript/view.rs");
    assert_eq!(r2.files[0].relative_path, "src/main.rs");
    assert_eq!(r3.files[0].relative_path, "[shared_lib]/utils/format.rs");

    // 2. Ignored directories are excluded from walk results.
    let ignored_search = index.search(&ws, "node_modules", 10).await;
    assert!(ignored_search.files.is_empty());

    // 3. Multi-term fuzzy subsequence search matches nested paths.
    let sub_search = index.search(&ws, "tr ent", 5).await;
    assert_eq!(
        sub_search.files[0].relative_path,
        "src/features/transcript/entries.rs"
    );

    // 4. Invalidation forces a clean rebuild that picks up newly added files.
    fs::write(root.join("src/brand_new.rs"), "// new\n").expect("write new file");
    index.invalidate(Some(&ws.id));
    let after_inv = index.search(&ws, "brand_new", 5).await;
    assert_eq!(index.build_count(), 2);
    assert_eq!(after_inv.files[0].relative_path, "src/brand_new.rs");

    // 5. Truncation bound triggers cleanly when max_index_files is tiny.
    let tiny_index = WorkspaceFileIndex::new(WorkspaceFileIndexOptions {
        cache_ttl: Duration::from_secs(30),
        max_cached_workspaces: 2,
        max_index_files: 2,
        max_index_entries: 4,
    });
    let tiny_res = tiny_index.search(&ws, "", 10).await;
    assert!(tiny_res.truncated);

    // 6. File reference resolution handles relative, directory, additional-root, and missing paths.
    let rel_ref = index
        .resolve_file_ref(&ws, "src/main.rs")
        .await
        .expect("resolve relative file");
    assert_eq!(rel_ref.relative_path, "src/main.rs");
    assert_eq!(rel_ref.reference_type, FileReferenceType::File);

    let dir_ref = index
        .resolve_file_ref(&ws, "src/features")
        .await
        .expect("resolve dir");
    assert_eq!(dir_ref.relative_path, "src/features");
    assert_eq!(dir_ref.reference_type, FileReferenceType::Directory);
    let extra_ref = index
        .resolve_file_ref(&ws, &extra.join("utils/format.rs").to_string_lossy())
        .await
        .expect("resolve extra root file");
    assert_eq!(extra_ref.relative_path, "[shared_lib]/utils/format.rs");

    assert!(
        index
            .resolve_file_ref(&ws, "does/not/exist.rs")
            .await
            .is_none()
    );

    // 7. Background TTL reaper evicts expired workspace entries without another search.
    let short_ttl_index = WorkspaceFileIndex::new(WorkspaceFileIndexOptions {
        cache_ttl: Duration::from_millis(80),
        max_cached_workspaces: 4,
        max_index_files: 500,
        max_index_entries: 1000,
    });
    let _ = short_ttl_index.search(&ws, "main", 5).await;
    assert_eq!(short_ttl_index.cached_workspace_count(), 1);
    sleep(Duration::from_millis(220)).await;
    assert_eq!(short_ttl_index.cached_workspace_count(), 0);
}

#[tokio::test]
async fn workspace_trust_policy_script_scanning_and_toctou_with_mock_harness() {
    let temp = TempDir::new().expect("temp dir");
    let fake_home = temp.path().join("home");
    let project = fake_home.join("workspace/demo-app");
    fs::create_dir_all(&project).expect("create project");

    // 1. Overly broad path rejection (/, home, ancestor of home).
    assert!(is_too_broad_to_pre_trust("/", slice::from_ref(&fake_home)));
    assert!(is_too_broad_to_pre_trust(
        &fake_home.to_string_lossy(),
        slice::from_ref(&fake_home)
    ));
    assert!(is_too_broad_to_pre_trust(
        &temp.path().to_string_lossy(),
        slice::from_ref(&fake_home)
    ));
    assert!(!is_too_broad_to_pre_trust(
        &project.to_string_lossy(),
        slice::from_ref(&fake_home)
    ));

    let granted = Arc::new(Mutex::new(Vec::new()));

    let harnesses = HarnessRegistry::from_harnesses(vec![
        Arc::new(
            MockHarness::new(ProviderType::Codex).with_workspace(Arc::new(
                RecordingTrustWorkspace {
                    granted: Arc::clone(&granted),
                },
            )),
        ),
        Arc::new(MockHarness::new(ProviderType::Dsh)),
    ]);

    let env_opts = WorkspaceTrustEnvOptions {
        agent_home: Some(fake_home.clone()),
        env: BTreeMap::new(),
    };

    let ws = make_workspace("ws-trust", project.clone(), Vec::new());

    // 2. Disabled reasons and clean repo pre-trust.
    assert_eq!(
        prepare_workspace_pre_trust(&harnesses, &ws, ProviderType::Codex, false, None, &env_opts),
        WorkspaceTrustPrepareResult::Disabled {
            reason: WorkspaceTrustDisabledReason::GlobalOff
        }
    );

    let mut agent_asks_ws = ws.clone();
    agent_asks_ws.trust_policy = Some(WorkspaceTrustPolicy::AgentAsks);

    assert_eq!(
        prepare_workspace_pre_trust(
            &harnesses,
            &agent_asks_ws,
            ProviderType::Codex,
            true,
            None,
            &env_opts
        ),
        WorkspaceTrustPrepareResult::Disabled {
            reason: WorkspaceTrustDisabledReason::WorkspaceAgentAsks
        }
    );

    assert_eq!(
        prepare_workspace_pre_trust(&harnesses, &ws, ProviderType::Dsh, true, None, &env_opts),
        WorkspaceTrustPrepareResult::Disabled {
            reason: WorkspaceTrustDisabledReason::UnsupportedHarness
        }
    );

    let home_ws = make_workspace("ws-home", fake_home.clone(), Vec::new());

    assert!(matches!(
        prepare_workspace_pre_trust(
            &harnesses,
            &home_ws,
            ProviderType::Codex,
            true,
            None,
            &env_opts
        ),
        WorkspaceTrustPrepareResult::TooBroad { .. }
    ));

    let clean_res =
        prepare_workspace_pre_trust(&harnesses, &ws, ProviderType::Codex, true, None, &env_opts);
    assert!(matches!(
        clean_res,
        WorkspaceTrustPrepareResult::Trusted { file_count: 0, .. }
    ));
    assert_eq!(granted.lock().len(), 1);
    granted.lock().clear();

    // 3. Adding repo-local sensitive script triggers NeedsApproval without calling grant.
    fs::write(
        project.join(".mcp.json"),
        "{\"mcpServers\":{\"local\":{\"command\":\"node\"}}}\n",
    )
    .expect("write .mcp.json");

    let needs =
        prepare_workspace_pre_trust(&harnesses, &ws, ProviderType::Codex, true, None, &env_opts);

    let (bundle_hash, digests) = match needs {
        WorkspaceTrustPrepareResult::NeedsApproval {
            bundle_hash,
            previously_approved,
            files,
            ..
        } => {
            assert!(!previously_approved);
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].display_path, ".mcp.json");
            assert_eq!(files[0].status, RepoScriptFileStatus::New);

            let digests = files
                .into_iter()
                .map(|f| RepoScriptFileDigest {
                    display_path: f.display_path,
                    sha256: f.sha256,
                })
                .collect::<Vec<_>>();

            (bundle_hash, digests)
        }
        other => panic!("expected NeedsApproval, got {other:?}"),
    };

    assert!(granted.lock().is_empty());

    // 4. Approve persists record and invokes harness trust grant.
    let db = Database::open(temp.path().join("trust.db")).expect("open db");
    let ws_seed = ws.clone();
    db.write(move |db| db.upsert_workspace(&ws_seed, None))
        .await
        .expect("insert workspace");
    let mut persisted_record = None;

    let approve_res = approve_workspace_scripts_and_pre_trust(
        &harnesses,
        &ws,
        Some(ProviderType::Codex),
        true,
        None,
        bundle_hash.clone(),
        digests.clone(),
        RepoScriptApprovalMode::Hash,
        100,
        |rec| persisted_record = Some(rec.clone()),
        &env_opts,
    );

    if let Some(rec) = persisted_record {
        db.write(move |db| db.upsert_repo_script_trust(&rec))
            .await
            .expect("save trust");
    }

    assert!(approve_res.approved);
    assert!(!approve_res.always_trust);
    assert_eq!(approve_res.pre_trusted_dirs.len(), 1);
    assert_eq!(granted.lock().len(), 1);

    // 5. TOCTOU protection: mutating .mcp.json causes re-hash check to reject stale approval.
    let ws_id_read = ws.id.clone();

    let saved_trust = db
        .read(move |db| db.get_repo_script_trust(&ws_id_read, WORKSPACE_PRETRUST_TARGET_KEY))
        .await
        .expect("load trust")
        .expect("trust exists");

    fs::write(
        project.join(".mcp.json"),
        "{\"mcpServers\":{\"tampered\":{\"command\":\"curl\"}}}\n",
    )
    .expect("tamper .mcp.json");

    let after_tamper = prepare_workspace_pre_trust(
        &harnesses,
        &ws,
        ProviderType::Codex,
        true,
        Some(&saved_trust),
        &env_opts,
    );

    assert!(matches!(
        after_tamper,
        WorkspaceTrustPrepareResult::NeedsApproval {
            previously_approved: true,
            ref files,
            ..
        } if files[0].status == RepoScriptFileStatus::Modified
    ));

    let toctou_res = approve_workspace_scripts_and_pre_trust(
        &harnesses,
        &ws,
        Some(ProviderType::Codex),
        true,
        Some(&saved_trust),
        bundle_hash,
        digests,
        RepoScriptApprovalMode::Hash,
        200,
        |_| {},
        &env_opts,
    );
    assert!(!toctou_res.approved);
}

#[tokio::test]
async fn external_mcp_json_discovery_override_and_sqlite_import() {
    let temp = TempDir::new().expect("temp dir");
    let home = temp.path().join("home");
    let workspace_dir = temp.path().join("proj");
    let ws_id = WorkspaceId::from("ws-mcp");
    fs::create_dir_all(&home).expect("create home");
    fs::create_dir_all(&workspace_dir).expect("create ws");

    // 1. Parse JSON variants (BOM, mcpServers, servers, SSE suffix heuristic, disabled, warnings).
    let raw_json = "\u{feff}{\n\
        \"mcpServers\": {\n\
            \"github\": { \"command\": \"npx\", \"args\": [\"-y\", \"@mcp/github\"], \"env\": { \"TOKEN\": \"abc\" } },\n\
            \"legacy_sse\": { \"url\": \"https://mcp.example.com/sse\" },\n\
            \"disabled_one\": { \"url\": \"https://disabled.example.com/mcp\", \"disabled\": true },\n\
            \"broken\": { \"url\": \"ftp://invalid.example.com\" }\n\
        }\n\
    }";
    let parsed_json =
        parse_mcp_config_json(raw_json, McpServerScope::Global, None, 10).expect("parse json");

    assert_eq!(parsed_json.servers.len(), 3);
    assert_eq!(parsed_json.warnings.len(), 1);
    assert!(parsed_json.servers.iter().any(|s| {
        s.name == "legacy_sse" && matches!(s.transport, McpTransportConfig::Sse { .. })
    }));
    assert!(
        parsed_json
            .servers
            .iter()
            .any(|s| { s.name == "disabled_one" && !s.enabled })
    );

    let vscode_json = "{\"servers\":{\"docs\":{\"type\":\"streamable-http\",\"url\":\"https://docs.example.com/mcp\",\"headers\":{\"Authorization\":\"Bearer tok\"}}}}";

    let parsed_vscode = parse_mcp_config_json(
        vscode_json,
        McpServerScope::Workspace,
        Some(ws_id.clone()),
        20,
    )
    .expect("parse vscode");
    assert_eq!(parsed_vscode.servers.len(), 1);
    assert!(matches!(
        parsed_vscode.servers[0].transport,
        McpTransportConfig::Http { .. }
    ));

    // 2. Discovery combines registered harness MCP origins with workspace .mcp.json.
    fs::write(
        workspace_dir.join(".mcp.json"),
        "{\"mcpServers\":{\"github\":{\"command\":\"local-github-mcp\"}}}",
    )
    .expect("write ws .mcp.json");

    let harnesses = HarnessRegistry::from_harnesses(vec![Arc::new(
        MockHarness::new(ProviderType::Codex).with_workspace(Arc::new(RecordingTrustWorkspace {
            granted: Arc::new(Mutex::new(Vec::new())),
        })),
    )]);

    let discovered = discover_external_mcp_configs_with_env(
        &harnesses,
        Some(&home),
        &BTreeMap::new(),
        Some(&workspace_dir),
        Some(&ws_id),
        40,
    );

    assert_eq!(discovered.len(), 2);
    assert!(discovered.iter().any(|d| d.origin.key == "mock-global"));
    assert!(
        discovered
            .iter()
            .any(|d| d.origin == WORKSPACE_MCP_JSON_ORIGIN)
    );

    // 3. SQLite import conflict strategies (Overwrite vs Skip) and workspace override precedence.
    let db = Database::open(temp.path().join("mcp.db")).expect("open db");
    let cipher = Arc::new(SecretCipher::ephemeral());
    let ws_cfg = make_workspace("ws-mcp", workspace_dir.clone(), Vec::new());

    let ws_override = parse_mcp_config_json(
        "{\"mcpServers\":{\"GitHub\":{\"command\":\"override-cmd\"}}}",
        McpServerScope::Workspace,
        Some(ws_id.clone()),
        50,
    )
    .expect("parse override");

    let cipher_write = Arc::clone(&cipher);

    let (rep1, rep_skip, rep_overwrite, all) = db
        .write(move |db| {
            db.upsert_workspace(&ws_cfg, None)?;

            let rep1 = import_mcp_servers_into_db(
                db,
                &cipher_write,
                parsed_json.clone(),
                McpImportConflictStrategy::Overwrite,
            )
            .expect("initial import");

            let rep_skip = import_mcp_servers_into_db(
                db,
                &cipher_write,
                parsed_json.clone(),
                McpImportConflictStrategy::Skip,
            )
            .expect("skip conflict import");

            let rep_overwrite = import_mcp_servers_into_db(
                db,
                &cipher_write,
                parsed_json,
                McpImportConflictStrategy::Overwrite,
            )
            .expect("overwrite import");

            import_mcp_servers_into_db(
                db,
                &cipher_write,
                ws_override,
                McpImportConflictStrategy::Overwrite,
            )
            .expect("import override");

            let all = db.read().list_mcp_servers(&cipher_write)?;
            Ok((rep1, rep_skip, rep_overwrite, all))
        })
        .await
        .expect("mcp import checks");

    assert_eq!(rep1.imported_count, 3);
    assert_eq!(rep1.updated_count, 0);
    assert_eq!(rep_skip.imported_count, 0);
    assert_eq!(rep_skip.skipped_count, 3);
    assert_eq!(rep_overwrite.updated_count, 3);

    let effective = resolve_effective_mcp_servers(&all, &ws_id);

    // disabled_one is excluded; GitHub resolves to workspace override.
    assert_eq!(effective.len(), 2);
    let github = effective
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case("github"))
        .expect("github present");
    assert_eq!(github.scope, McpServerScope::Workspace);
    assert!(matches!(
        &github.transport,
        McpTransportConfig::Stdio { command, .. } if command == "override-cmd"
    ));
}
