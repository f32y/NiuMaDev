use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use nmd_agent_backends::builtin_registry;
use nmd_agent_core::harness::HarnessRegistryInit;
use nmd_base::id::WorkspaceId;
use nmd_chat::workspace::{
    WORKSPACE_MCP_JSON_ORIGIN, WORKSPACE_PRETRUST_TARGET_KEY, WorkspaceTrustEnvOptions,
    approve_workspace_scripts_and_pre_trust, discover_external_mcp_configs_with_env,
    prepare_workspace_pre_trust,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, RepoScriptFileStatus,
    WorkspaceTrustDisabledReason, WorkspaceTrustPolicy, WorkspaceTrustPrepareResult,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::Database;
use nmd_storage::records::WorkspaceConfig;
use serde_json::Value;
use tempfile::TempDir;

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
async fn workspace_pre_trust_and_toctou_across_builtin_harnesses() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let temp = TempDir::new().expect("temp dir");
    let fake_home = temp.path().join("home");
    let project = fake_home.join("workspace/demo-app");
    fs::create_dir_all(&project).expect("create project");

    let env_opts = WorkspaceTrustEnvOptions {
        agent_home: Some(fake_home.clone()),
        env: BTreeMap::from([(
            "CODEX_HOME".to_string(),
            fake_home.join(".codex").to_string_lossy().to_string(),
        )]),
    };

    let ws = make_workspace("ws-trust", project.clone(), Vec::new());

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

    // Clean workspace pre-trusts immediately and writes Antigravity settings.
    let clean_res = prepare_workspace_pre_trust(
        &harnesses,
        &ws,
        ProviderType::Antigravity,
        true,
        None,
        &env_opts,
    );

    assert!(matches!(
        clean_res,
        WorkspaceTrustPrepareResult::Trusted { file_count: 0, .. }
    ));
    let agy_settings_path = fake_home.join(".gemini/antigravity-cli/settings.json");
    let agy_json: Value =
        serde_json::from_str(&fs::read_to_string(&agy_settings_path).expect("read agy settings"))
            .expect("parse agy json");

    assert_eq!(
        agy_json["trustedWorkspaces"]
            .as_array()
            .expect("array")
            .len(),
        1
    );

    // Adding repo-local sensitive script triggers NeedsApproval without writing Codex trust yet.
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

    assert!(!fake_home.join(".codex/config.toml").exists());

    // Seed existing Codex config.toml with comments and multiline strings; approve and verify upsert.
    fs::create_dir_all(fake_home.join(".codex")).expect("create .codex");
    let initial_toml = "# User Codex config\nmodel = \"gpt-5.4\"\n\n[notes]\nbody = \"\"\"\n[projects.\"/fake\"]\ntrust_level = \"untrusted\"\n\"\"\"\n";
    fs::write(fake_home.join(".codex/config.toml"), initial_toml).expect("write initial toml");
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
    let updated_toml =
        fs::read_to_string(fake_home.join(".codex/config.toml")).expect("read updated toml");
    assert!(updated_toml.contains("# User Codex config"));
    assert!(updated_toml.contains("trust_level = \"trusted\""));
    assert!(updated_toml.contains("[projects.\"/fake\"]"));

    // TOCTOU protection: mutating .mcp.json causes re-hash check to reject stale approval.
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

#[test]
fn external_mcp_discovery_scans_claude_cursor_codex_and_workspace_files() {
    let harnesses = builtin_registry(HarnessRegistryInit::default());
    let temp = TempDir::new().expect("temp dir");
    let home = temp.path().join("home");
    let workspace_dir = temp.path().join("proj");
    let ws_id = WorkspaceId::from("ws-mcp");
    fs::create_dir_all(home.join(".cursor")).expect("create .cursor");
    fs::create_dir_all(home.join(".codex")).expect("create .codex");
    fs::create_dir_all(workspace_dir.join(".cursor")).expect("create ws .cursor");
    fs::create_dir_all(workspace_dir.join(".codex")).expect("create ws .codex");

    let codex_toml = r#"
model = "gpt-5.4"

[mcp_servers.fs_tools]
command = "node"
args = ["fs.js", "--readonly"]

[mcp_servers."remote-http"]
url = "https://codex-mcp.example.com/v1"
http_headers = { "X-Api-Key" = "secret-123" }
enabled = true
"#;

    fs::write(
        home.join(".claude.json"),
        "{\"theme\":\"dark\",\"mcpServers\":{\"claude_global\":{\"command\":\"claude-mcp\"}}}",
    )
    .expect("write claude.json");

    fs::write(
        home.join(".cursor/mcp.json"),
        "{\"mcpServers\":{\"cursor_global\":{\"url\":\"https://cursor.example.com/mcp\"}}}",
    )
    .expect("write cursor global");

    fs::write(home.join(".codex/config.toml"), codex_toml).expect("write codex global");

    fs::write(
        workspace_dir.join(".mcp.json"),
        "{\"mcpServers\":{\"github\":{\"command\":\"local-github-mcp\"}}}",
    )
    .expect("write ws .mcp.json");

    let discovered = discover_external_mcp_configs_with_env(
        &harnesses,
        Some(&home),
        &BTreeMap::new(),
        Some(&workspace_dir),
        Some(&ws_id),
        40,
    );

    assert_eq!(discovered.len(), 4);
    assert!(discovered.iter().any(|d| d.origin.key == "claude-global"));
    assert!(discovered.iter().any(|d| d.origin.key == "cursor-global"));
    assert!(discovered.iter().any(|d| d.origin.key == "codex-global"));
    assert!(
        discovered
            .iter()
            .any(|d| d.origin == WORKSPACE_MCP_JSON_ORIGIN)
    );
}
