use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::{fs, slice};

use nmd_base::id::WorkspaceId;
use nmd_chat::workspace::{
    ExternalMcpSource, GitBranchReader, McpImportConflictStrategy, TrustWriteOutcome,
    WORKSPACE_PRETRUST_TARGET_KEY, WorkspaceFileIndex, WorkspaceFileIndexOptions,
    WorkspaceTrustEnvOptions, approve_workspace_scripts_and_pre_trust,
    discover_external_mcp_configs, grant_antigravity_workspace_trust, grant_claude_workspace_trust,
    grant_codex_workspace_trust, import_mcp_servers_into_db, is_too_broad_to_pre_trust,
    is_unc_path, parse_codex_mcp_toml, parse_git_head_content, parse_mcp_config_json,
    prepare_workspace_pre_trust, resolve_effective_mcp_servers, scan_workspace_repo_scripts,
    strip_windows_verbatim_prefix, upsert_codex_project_trust_content,
};
use nmd_protocol::chat::FileReferenceType;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, RepoScriptFileStatus,
    WorkspaceTrustDisabledReason, WorkspaceTrustPolicy, WorkspaceTrustPrepareResult,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::Database;
use nmd_storage::mcp::{McpServerScope, McpTransportConfig};
use nmd_storage::records::WorkspaceConfig;
use nmd_storage::secret_cipher::SecretCipher;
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
}

#[tokio::test]
async fn git_branch_reader_symbolic_detached_worktree_nested_and_cache_recovery() {
    // 1. Pure HEAD parsing cases.
    let sym = parse_git_head_content("ref: refs/heads/feat/v3-runtime\n");

    assert_eq!(sym.branch.as_deref(), Some("feat/v3-runtime"));
    assert!(!sym.detached);

    let tag = parse_git_head_content("ref: refs/tags/v3.0.0\n");

    assert_eq!(tag.branch.as_deref(), Some("v3.0.0"));
    assert!(tag.detached);

    let sha = parse_git_head_content("A1B2C3D4E5F60718293A4B5C6D7E8F9012345678\n");

    assert_eq!(sha.branch, None);
    assert!(sha.detached);
    assert_eq!(sha.commit_short.as_deref(), Some("a1b2c3d"));
    assert_eq!(
        sha.commit_full.as_deref(),
        Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678")
    );

    // 2. Standard .git directory probed from nested subdirectory + branch switch + cache recovery.
    let temp = TempDir::new().expect("temp dir");
    let repo = temp.path().join("repo");
    let nested = repo.join("crates/chat/src");

    fs::create_dir_all(repo.join(".git")).expect("create .git");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");

    let reader = GitBranchReader::new();
    let (b1, b2) = tokio::join!(reader.get_branch(&nested), reader.get_branch(&nested));

    assert_eq!(b1.branch.as_deref(), Some("main"));
    assert_eq!(b2.branch.as_deref(), Some("main"));
    assert_eq!(reader.cached_dir_count(), 1);

    // Switching branch updates immediately without stale branch caching.
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/release/3.0\n").expect("switch branch");

    let switched = reader.get_branch(&nested).await;

    assert_eq!(switched.branch.as_deref(), Some("release/3.0"));

    // Removing .git/HEAD invalidates stale cached gitdir cleanly.
    fs::remove_file(repo.join(".git/HEAD")).expect("remove HEAD");

    let missing = reader.get_branch(&nested).await;

    assert_eq!(missing.branch, None);

    // 3. Worktree `.git` pointer file (`gitdir: ...`).
    let real_gitdir = temp.path().join("bare.git/worktrees/wt1");
    let worktree = temp.path().join("wt1");

    fs::create_dir_all(&real_gitdir).expect("create worktree gitdir");
    fs::create_dir_all(worktree.join("sub")).expect("create worktree subdir");

    fs::write(
        real_gitdir.join("HEAD"),
        "deadbeef1234567890abcdef1234567890abcdef\n",
    )
    .expect("write wt HEAD");

    fs::write(worktree.join(".git"), "gitdir: ../bare.git/worktrees/wt1\n")
        .expect("write .git pointer");

    let wt_info = reader.get_branch(&worktree.join("sub")).await;

    assert!(wt_info.detached);
    assert_eq!(wt_info.commit_short.as_deref(), Some("deadbee"));
}

#[tokio::test]
async fn workspace_trust_policy_script_scanning_toctou_and_native_writers() {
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

    let env_opts = WorkspaceTrustEnvOptions {
        agent_home: Some(fake_home.clone()),
        env: BTreeMap::from([(
            "CODEX_HOME".to_string(),
            fake_home.join(".codex").to_string_lossy().to_string(),
        )]),
    };

    let ws = make_workspace("ws-trust", project.clone(), Vec::new());

    // 2. Disabled reasons and clean repo pre-trust.
    assert_eq!(
        prepare_workspace_pre_trust(&ws, ProviderType::Antigravity, false, None, &env_opts),
        WorkspaceTrustPrepareResult::Disabled {
            reason: WorkspaceTrustDisabledReason::GlobalOff
        }
    );

    let mut agent_asks_ws = ws.clone();

    agent_asks_ws.trust_policy = Some(WorkspaceTrustPolicy::AgentAsks);

    assert_eq!(
        prepare_workspace_pre_trust(
            &agent_asks_ws,
            ProviderType::Antigravity,
            true,
            None,
            &env_opts
        ),
        WorkspaceTrustPrepareResult::Disabled {
            reason: WorkspaceTrustDisabledReason::WorkspaceAgentAsks
        }
    );

    assert_eq!(
        prepare_workspace_pre_trust(&ws, ProviderType::Dsh, true, None, &env_opts),
        WorkspaceTrustPrepareResult::Disabled {
            reason: WorkspaceTrustDisabledReason::UnsupportedHarness
        }
    );

    let home_ws = make_workspace("ws-home", fake_home.clone(), Vec::new());

    assert!(matches!(
        prepare_workspace_pre_trust(&home_ws, ProviderType::Codex, true, None, &env_opts),
        WorkspaceTrustPrepareResult::TooBroad { .. }
    ));

    // Clean workspace (no sensitive scripts) pre-trusts immediately and writes Antigravity settings.
    let clean_res =
        prepare_workspace_pre_trust(&ws, ProviderType::Antigravity, true, None, &env_opts);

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

    // 3. Adding repo-local sensitive script triggers NeedsApproval without writing Codex trust yet.
    fs::write(
        project.join(".mcp.json"),
        "{\"mcpServers\":{\"local\":{\"command\":\"node\"}}}\n",
    )
    .expect("write .mcp.json");

    let needs = prepare_workspace_pre_trust(&ws, ProviderType::Codex, true, None, &env_opts);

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

    // 4. Seed existing Codex config.toml with comments and multiline strings; approve and verify surgical upsert.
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

    // Idempotent second upsert preserves file exactly.
    let canon_proj = fs::canonicalize(&project)
        .expect("canon")
        .to_string_lossy()
        .to_string();

    assert_eq!(
        upsert_codex_project_trust_content(&updated_toml, &canon_proj),
        updated_toml
    );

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

    // 6. Native Claude writer skips missing .claude.json and grants once file exists.
    assert_eq!(
        grant_claude_workspace_trust(
            &[project.to_string_lossy().to_string()],
            &fake_home,
            &env_opts.env
        ),
        TrustWriteOutcome::Skipped
    );

    fs::write(fake_home.join(".claude.json"), "{\"theme\":\"dark\"}\n").expect("seed claude json");

    assert_eq!(
        grant_claude_workspace_trust(
            &[project.to_string_lossy().to_string()],
            &fake_home,
            &env_opts.env
        ),
        TrustWriteOutcome::Granted
    );
    assert_eq!(
        grant_claude_workspace_trust(
            &[project.to_string_lossy().to_string()],
            &fake_home,
            &env_opts.env
        ),
        TrustWriteOutcome::Unchanged
    );
    assert_eq!(
        grant_antigravity_workspace_trust(&[project.to_string_lossy().to_string()], &fake_home),
        TrustWriteOutcome::Unchanged
    );
    assert_eq!(
        grant_codex_workspace_trust(
            &[project.to_string_lossy().to_string()],
            &fake_home,
            &env_opts.env
        ),
        TrustWriteOutcome::Unchanged
    );
}

#[tokio::test]
async fn external_mcp_json_toml_discovery_override_and_sqlite_import() {
    let temp = TempDir::new().expect("temp dir");
    let home = temp.path().join("home");
    let workspace_dir = temp.path().join("proj");
    let ws_id = WorkspaceId::from("ws-mcp");

    fs::create_dir_all(home.join(".cursor")).expect("create .cursor");
    fs::create_dir_all(home.join(".codex")).expect("create .codex");
    fs::create_dir_all(workspace_dir.join(".cursor")).expect("create ws .cursor");
    fs::create_dir_all(workspace_dir.join(".codex")).expect("create ws .codex");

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

    // 2. Parse Codex TOML [mcp_servers.*] with subtables and inline tables.
    let codex_toml = r#"
# Codex config
model = "gpt-5.4"

[mcp_servers.fs_tools]
command = "node"
args = ["fs.js", "--readonly"]

[mcp_servers.fs_tools.env]
ROOT = "/tmp"

[mcp_servers."remote-http"]
url = "https://codex-mcp.example.com/v1"
http_headers = { "X-Api-Key" = "secret-123" }
enabled = true
"#;

    let parsed_toml = parse_codex_mcp_toml(codex_toml, McpServerScope::Global, None, 30);

    assert_eq!(parsed_toml.servers.len(), 2);
    assert!(parsed_toml.warnings.is_empty());
    assert!(parsed_toml.servers.iter().any(|s| {
        s.name == "fs_tools"
            && matches!(
                &s.transport,
                McpTransportConfig::Stdio {
                    command, args, env, ..
                }
                    if command == "node" && args.len() == 2 && env.len() == 1
            )
    }));
    assert!(parsed_toml.servers.iter().any(|s| {
        s.name == "remote-http"
            && matches!(
                &s.transport,
                McpTransportConfig::Http { url, headers, .. }
                    if url == "https://codex-mcp.example.com/v1" && headers.len() == 1
            )
    }));

    // 3. Auto-discovery across Claude, Cursor, and Codex global + workspace files.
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

    let discovered =
        discover_external_mcp_configs(Some(&home), Some(&workspace_dir), Some(&ws_id), 40);

    assert_eq!(discovered.len(), 4);
    assert!(
        discovered
            .iter()
            .any(|d| d.source == ExternalMcpSource::ClaudeGlobal)
    );
    assert!(
        discovered
            .iter()
            .any(|d| d.source == ExternalMcpSource::CursorGlobal)
    );
    assert!(
        discovered
            .iter()
            .any(|d| d.source == ExternalMcpSource::CodexGlobal)
    );
    assert!(
        discovered
            .iter()
            .any(|d| d.source == ExternalMcpSource::WorkspaceMcpJson)
    );

    // 4. SQLite import conflict strategies (Overwrite vs Skip) and workspace override precedence.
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

#[test]
fn workspace_trust_strips_windows_verbatim_prefix_and_guards_unc_paths() {
    assert_eq!(
        strip_windows_verbatim_prefix(r"\\?\C:\Projects\repo"),
        r"C:\Projects\repo"
    );
    assert_eq!(
        strip_windows_verbatim_prefix(r"\\?\UNC\fileserver\share\repo"),
        r"\\fileserver\share\repo"
    );
    assert_eq!(
        strip_windows_verbatim_prefix("//?/C:/Projects/repo"),
        "C:/Projects/repo"
    );
    assert_eq!(
        strip_windows_verbatim_prefix("//?/UNC/fileserver/share/repo"),
        "//fileserver/share/repo"
    );

    assert!(is_unc_path(r"\\fileserver\share\repo"));
    assert!(is_unc_path("//fileserver/share/repo"));
    assert!(is_unc_path(r"\\?\UNC\fileserver\share\repo"));
    assert!(!is_unc_path(r"\\?\C:\Projects\repo"));
    assert!(!is_unc_path(r"C:\Projects\repo"));
    assert!(!is_unc_path("/Users/dev/repo"));

    let home = PathBuf::from(r"C:\Users\dev");

    assert!(is_too_broad_to_pre_trust(
        r"\\?\C:\",
        slice::from_ref(&home)
    ));
    assert!(is_too_broad_to_pre_trust(
        r"\\fileserver\share",
        slice::from_ref(&home)
    ));
    assert!(is_too_broad_to_pre_trust(
        r"\\?\UNC\fileserver\share",
        slice::from_ref(&home)
    ));

    // UNC roots are skipped during repo script scanning to avoid synchronous SMB stalls.
    let scanned_unc =
        scan_workspace_repo_scripts(r"\\nonexistent-smb-host\share\project", &[], None);

    assert!(scanned_unc.files.is_empty());
    assert!(scanned_unc.bundle_hash.is_none());

    // Trust writers never emit `\\?\` or `//?/` prefixes into native CLI config files.
    let dir = TempDir::new().expect("temp dir");
    let fake_home = dir.path().join("home");
    let project = dir.path().join("repo-win");

    fs::create_dir_all(&fake_home).expect("create fake home");
    fs::create_dir_all(&project).expect("create project");

    let claude_json = fake_home.join(".claude.json");

    fs::write(&claude_json, "{}\n").expect("seed claude json");

    let env_map = BTreeMap::from([(
        "CODEX_HOME".to_string(),
        fake_home.join(".codex").to_string_lossy().to_string(),
    )]);

    let targets = vec![project.to_string_lossy().to_string()];

    assert_eq!(
        grant_antigravity_workspace_trust(&targets, &fake_home),
        TrustWriteOutcome::Granted
    );
    assert_eq!(
        grant_codex_workspace_trust(&targets, &fake_home, &env_map),
        TrustWriteOutcome::Granted
    );
    assert_eq!(
        grant_claude_workspace_trust(&targets, &fake_home, &env_map),
        TrustWriteOutcome::Granted
    );

    let agy_raw = fs::read_to_string(fake_home.join(".gemini/antigravity-cli/settings.json"))
        .expect("read antigravity settings");

    let codex_raw =
        fs::read_to_string(fake_home.join(".codex/config.toml")).expect("read codex config");

    let claude_raw = fs::read_to_string(&claude_json).expect("read claude json");

    assert!(!agy_raw.contains(r"\\?\"));
    assert!(!agy_raw.contains("//?/"));
    assert!(!codex_raw.contains(r"\\?\"));
    assert!(!codex_raw.contains("//?/"));
    assert!(!claude_raw.contains(r"\\?\"));
    assert!(!claude_raw.contains("//?/"));
}
