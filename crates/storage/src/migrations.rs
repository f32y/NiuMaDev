use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension};

use crate::error::StorageError;

pub const CURRENT_SCHEMA_VERSION: i32 = 14;

const REQUIRED_FORK_COLUMNS: &[&str] = &[
    "session_kind",
    "parent_session_id",
    "forked_from_turn",
    "forked_from_item_id",
    "pending_handoff_text",
];

struct SchemaInspection {
    current_version: i32,
    has_workspaces_table: bool,
    workspace_cols: HashSet<String>,
    has_providers_table: bool,
    provider_cols: HashSet<String>,
    has_provider_model_cache_table: bool,
    has_provider_secrets_table: bool,
    has_mcp_servers_table: bool,
    has_sessions_table: bool,
    session_cols: HashSet<String>,
    has_external_cache_table: bool,
    has_repo_script_trust_table: bool,
    has_remote_host_config_table: bool,
    has_remote_paired_devices_table: bool,
    has_session_subagents_table: bool,
    has_subagent_transcript_items_table: bool,
    has_session_background_tasks_table: bool,
    has_all_fork_columns: bool,
    has_workspace_trust_policy: bool,
    has_workspace_default_provider: bool,
    has_workspace_default_model_cols: bool,
    has_provider_models_col: bool,
    has_provider_cache_ttl_col: bool,
    has_session_provider_cols: bool,
    has_session_hibernated_col: bool,
}

fn has_table(conn: &Connection, table_name: &str) -> Result<bool, StorageError> {
    let found: Option<i32> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            [table_name],
            |row| row.get(0),
        )
        .optional()?;

    Ok(found.is_some())
}

fn get_table_columns(
    conn: &Connection,
    table_name: &str,
    exists: bool,
) -> Result<HashSet<String>, StorageError> {
    let mut columns = HashSet::new();

    if !exists {
        return Ok(columns);
    }

    let sql = format!("PRAGMA table_info({table_name})");

    let mut statement = conn.prepare(&sql)?;

    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;

    for name in rows {
        columns.insert(name?);
    }

    Ok(columns)
}

fn inspect_schema(conn: &Connection) -> Result<SchemaInspection, StorageError> {
    let current_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;

    let has_workspaces_table = has_table(conn, "workspaces")?;
    let workspace_cols = get_table_columns(conn, "workspaces", has_workspaces_table)?;

    let has_providers_table = has_table(conn, "providers")?;
    let provider_cols = get_table_columns(conn, "providers", has_providers_table)?;

    let has_sessions_table = has_table(conn, "sessions")?;
    let session_cols = get_table_columns(conn, "sessions", has_sessions_table)?;

    let has_mcp_servers_table = has_table(conn, "mcp_servers")?;
    let has_external_cache_table = has_table(conn, "external_session_cache")?;
    let has_provider_model_cache_table = has_table(conn, "provider_model_cache")?;
    let has_provider_secrets_table = has_table(conn, "provider_secrets")?;
    let has_repo_script_trust_table = has_table(conn, "repo_script_trust")?;
    let has_remote_host_config_table = has_table(conn, "remote_host_config")?;
    let has_remote_paired_devices_table = has_table(conn, "remote_paired_devices")?;
    let has_session_subagents_table = has_table(conn, "session_subagents")?;
    let has_subagent_transcript_items_table = has_table(conn, "subagent_transcript_items")?;
    let has_session_background_tasks_table = has_table(conn, "session_background_tasks")?;

    let has_all_fork_columns = has_sessions_table
        && REQUIRED_FORK_COLUMNS
            .iter()
            .all(|col| session_cols.contains(*col));

    let has_workspace_trust_policy =
        has_workspaces_table && workspace_cols.contains("trust_policy");

    let has_workspace_default_provider =
        has_workspaces_table && workspace_cols.contains("default_provider_id");

    let has_workspace_default_model_cols = has_workspaces_table
        && workspace_cols.contains("default_model")
        && workspace_cols.contains("default_thought_level");

    let has_provider_models_col = has_providers_table && provider_cols.contains("models_json");

    let has_provider_cache_ttl_col =
        has_providers_table && provider_cols.contains("cache_ttl_json");

    let has_session_provider_cols = has_sessions_table
        && session_cols.contains("provider_id")
        && session_cols.contains("driver");

    let has_session_hibernated_col = has_sessions_table && session_cols.contains("hibernated");

    Ok(SchemaInspection {
        current_version,
        has_workspaces_table,
        workspace_cols,
        has_providers_table,
        provider_cols,
        has_provider_model_cache_table,
        has_provider_secrets_table,
        has_mcp_servers_table,
        has_sessions_table,
        session_cols,
        has_external_cache_table,
        has_repo_script_trust_table,
        has_remote_host_config_table,
        has_remote_paired_devices_table,
        has_session_subagents_table,
        has_subagent_transcript_items_table,
        has_session_background_tasks_table,
        has_all_fork_columns,
        has_workspace_trust_policy,
        has_workspace_default_provider,
        has_workspace_default_model_cols,
        has_provider_models_col,
        has_provider_cache_ttl_col,
        has_session_provider_cols,
        has_session_hibernated_col,
    })
}

fn is_schema_complete(schema: &SchemaInspection) -> bool {
    schema.current_version >= CURRENT_SCHEMA_VERSION
        && schema.has_workspaces_table
        && schema.has_sessions_table
        && schema.has_mcp_servers_table
        && schema.has_all_fork_columns
        && schema.has_external_cache_table
        && schema.has_workspace_trust_policy
        && schema.has_workspace_default_provider
        && schema.has_workspace_default_model_cols
        && schema.has_providers_table
        && schema.has_provider_models_col
        && schema.has_provider_cache_ttl_col
        && schema.has_provider_model_cache_table
        && schema.has_provider_secrets_table
        && schema.has_session_provider_cols
        && schema.has_session_hibernated_col
        && schema.has_repo_script_trust_table
        && schema.has_remote_host_config_table
        && schema.has_remote_paired_devices_table
        && schema.has_session_subagents_table
        && schema.has_subagent_transcript_items_table
        && schema.has_session_background_tasks_table
}

fn migrate_to_v1(conn: &Connection, schema: &mut SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 1 {
        return Ok(());
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS workspaces (
          id TEXT PRIMARY KEY,
          name TEXT NOT NULL,
          root_path TEXT NOT NULL UNIQUE,
          additional_dirs_json TEXT NOT NULL DEFAULT '[]',
          trust_policy TEXT NOT NULL DEFAULT 'pre-trust',
          default_provider_id TEXT,
          default_model TEXT,
          default_thought_level TEXT,
          sort_order INTEGER NOT NULL DEFAULT 0,
          created_at_ms INTEGER NOT NULL,
          updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS providers (
          id TEXT PRIMARY KEY,
          driver TEXT NOT NULL,
          name TEXT NOT NULL,
          icon TEXT NOT NULL,
          accent_color TEXT,
          enabled INTEGER NOT NULL DEFAULT 1,
          is_builtin INTEGER NOT NULL DEFAULT 0,
          config_json TEXT NOT NULL,
          env_json TEXT NOT NULL DEFAULT '[]',
          models_json TEXT,
          cache_ttl_json TEXT,
          sort_order INTEGER NOT NULL DEFAULT 0,
          updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS provider_secrets (
          owner_id TEXT NOT NULL,
          env_name TEXT NOT NULL,
          ciphertext BLOB NOT NULL,
          updated_at_ms INTEGER NOT NULL,
          PRIMARY KEY (owner_id, env_name)
        );

        CREATE TABLE IF NOT EXISTS provider_model_cache (
          provider_id TEXT PRIMARY KEY,
          models_json TEXT NOT NULL DEFAULT '[]',
          updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS sessions (
          session_id TEXT PRIMARY KEY,
          workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
          provider_id TEXT NOT NULL,
          driver TEXT NOT NULL,
          harness_id TEXT NOT NULL,
          external_session_id TEXT NOT NULL,
          cwd TEXT NOT NULL,
          title TEXT NOT NULL DEFAULT '',
          lifecycle TEXT NOT NULL DEFAULT 'open',
          hibernated INTEGER NOT NULL DEFAULT 0,
          session_kind TEXT NOT NULL DEFAULT 'main',
          parent_session_id TEXT,
          forked_from_turn INTEGER,
          forked_from_item_id TEXT,
          pending_handoff_text TEXT,
          tab_order INTEGER NOT NULL DEFAULT 0,
          last_mode_id TEXT,
          last_model_id TEXT,
          last_thought_level TEXT,
          usage_used_tokens INTEGER,
          usage_window_tokens INTEGER,
          plan_json TEXT,
          harness_meta_json TEXT NOT NULL DEFAULT '{}',
          created_at_ms INTEGER NOT NULL,
          updated_at_ms INTEGER NOT NULL,
          archived_at_ms INTEGER
        );

        CREATE INDEX IF NOT EXISTS idx_sessions_ws_lifecycle
          ON sessions(workspace_id, lifecycle, updated_at_ms DESC);

        CREATE INDEX IF NOT EXISTS idx_sessions_harness_external
          ON sessions(harness_id, external_session_id);

        CREATE TABLE IF NOT EXISTS deleted_sessions (
          harness_id TEXT NOT NULL,
          external_session_id TEXT NOT NULL,
          session_id TEXT NOT NULL,
          deleted_at_ms INTEGER NOT NULL,
          PRIMARY KEY (harness_id, external_session_id)
        );

        CREATE INDEX IF NOT EXISTS idx_deleted_sessions_id
          ON deleted_sessions(session_id);

        CREATE TABLE IF NOT EXISTS transcript_items (
          session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
          seq INTEGER NOT NULL,
          item_id TEXT NOT NULL,
          turn INTEGER NOT NULL,
          kind TEXT NOT NULL,
          payload_json TEXT NOT NULL,
          created_at_ms INTEGER NOT NULL,
          PRIMARY KEY (session_id, seq),
          UNIQUE (session_id, item_id)
        );

        CREATE TABLE IF NOT EXISTS session_drafts (
          session_id TEXT PRIMARY KEY REFERENCES sessions(session_id) ON DELETE CASCADE,
          text TEXT NOT NULL,
          updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS app_state (
          key TEXT PRIMARY KEY,
          value_json TEXT NOT NULL,
          updated_at_ms INTEGER NOT NULL
        );
        ",
    )?;

    for col in REQUIRED_FORK_COLUMNS {
        schema.session_cols.insert((*col).to_string());
    }

    schema.session_cols.insert("provider_id".to_string());
    schema.session_cols.insert("driver".to_string());
    schema.session_cols.insert("hibernated".to_string());
    schema.workspace_cols.insert("trust_policy".to_string());

    schema
        .workspace_cols
        .insert("default_provider_id".to_string());

    schema.workspace_cols.insert("default_model".to_string());

    schema
        .workspace_cols
        .insert("default_thought_level".to_string());

    schema.provider_cols.insert("models_json".to_string());
    schema.provider_cols.insert("cache_ttl_json".to_string());

    Ok(())
}

fn migrate_to_v2(conn: &Connection, schema: &SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 2 {
        return Ok(());
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_transcript_session_kind_seq
          ON transcript_items(session_id, kind, seq);

        CREATE INDEX IF NOT EXISTS idx_transcript_kind
          ON transcript_items(kind);
        ",
    )?;

    Ok(())
}

fn migrate_to_v3(conn: &Connection, schema: &SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 3 && schema.has_mcp_servers_table {
        return Ok(());
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS mcp_servers (
          id TEXT PRIMARY KEY,
          name TEXT NOT NULL,
          scope TEXT NOT NULL,
          workspace_id TEXT REFERENCES workspaces(id) ON DELETE CASCADE,
          transport TEXT NOT NULL,
          config_json TEXT NOT NULL,
          enabled INTEGER NOT NULL DEFAULT 1,
          updated_at_ms INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_mcp_servers_scope_ws
          ON mcp_servers(scope, workspace_id, name);
        ",
    )?;

    Ok(())
}

fn migrate_to_v4(conn: &Connection, schema: &mut SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 4 && schema.has_all_fork_columns {
        return Ok(());
    }

    let column_migrations = [
        (
            "session_kind",
            "ALTER TABLE sessions ADD COLUMN session_kind TEXT NOT NULL DEFAULT 'main'",
        ),
        (
            "parent_session_id",
            "ALTER TABLE sessions ADD COLUMN parent_session_id TEXT",
        ),
        (
            "forked_from_turn",
            "ALTER TABLE sessions ADD COLUMN forked_from_turn INTEGER",
        ),
        (
            "forked_from_item_id",
            "ALTER TABLE sessions ADD COLUMN forked_from_item_id TEXT",
        ),
        (
            "pending_handoff_text",
            "ALTER TABLE sessions ADD COLUMN pending_handoff_text TEXT",
        ),
    ];

    for (col_name, ddl) in column_migrations {
        if !schema.session_cols.contains(col_name) {
            conn.execute_batch(ddl)?;
            schema.session_cols.insert(col_name.to_string());
        }
    }

    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_sessions_parent_kind
          ON sessions(parent_session_id, session_kind, updated_at_ms DESC);
        ",
    )?;

    Ok(())
}

fn migrate_to_v5(conn: &Connection, schema: &SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 5 && schema.has_external_cache_table {
        return Ok(());
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS external_session_cache (
          file_path TEXT PRIMARY KEY,
          source TEXT NOT NULL,
          harness_id TEXT NOT NULL,
          external_session_id TEXT NOT NULL,
          mtime_ms INTEGER NOT NULL,
          size_bytes INTEGER NOT NULL,
          cwd TEXT,
          title TEXT NOT NULL DEFAULT '',
          preview_snippet TEXT,
          message_count INTEGER NOT NULL DEFAULT 0,
          created_at_ms INTEGER NOT NULL,
          updated_at_ms INTEGER NOT NULL,
          skipped INTEGER NOT NULL DEFAULT 0,
          cached_at_ms INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_external_session_cache_source
          ON external_session_cache(source, updated_at_ms DESC);
        ",
    )?;

    Ok(())
}

fn migrate_to_v6(conn: &Connection, schema: &mut SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 6
        && schema.has_workspace_trust_policy
        && schema.has_repo_script_trust_table
    {
        return Ok(());
    }

    if !schema.workspace_cols.contains("trust_policy") {
        conn.execute_batch(
            "ALTER TABLE workspaces ADD COLUMN trust_policy TEXT NOT NULL DEFAULT 'pre-trust'",
        )?;

        schema.workspace_cols.insert("trust_policy".to_string());
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS repo_script_trust (
          workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
          target_key TEXT NOT NULL,
          latest_hash TEXT,
          previous_hashes_json TEXT NOT NULL DEFAULT '[]',
          always_trust INTEGER NOT NULL DEFAULT 0,
          approved_files_json TEXT NOT NULL DEFAULT '[]',
          approved_at_ms INTEGER NOT NULL,
          updated_at_ms INTEGER NOT NULL,
          PRIMARY KEY (workspace_id, target_key)
        );

        CREATE INDEX IF NOT EXISTS idx_repo_script_trust_target
          ON repo_script_trust(target_key, updated_at_ms DESC);
        ",
    )?;

    Ok(())
}

fn migrate_to_v7(conn: &Connection, schema: &mut SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 7
        && schema.has_workspace_default_provider
        && schema.has_providers_table
        && schema.has_provider_secrets_table
        && schema.has_session_provider_cols
    {
        return Ok(());
    }

    if !schema.workspace_cols.contains("default_provider_id") {
        conn.execute_batch("ALTER TABLE workspaces ADD COLUMN default_provider_id TEXT")?;

        schema
            .workspace_cols
            .insert("default_provider_id".to_string());
    }

    conn.execute_batch(
        "
        DROP TABLE IF EXISTS profiles;

        CREATE TABLE IF NOT EXISTS providers (
          id TEXT PRIMARY KEY,
          driver TEXT NOT NULL,
          name TEXT NOT NULL,
          icon TEXT NOT NULL,
          accent_color TEXT,
          enabled INTEGER NOT NULL DEFAULT 1,
          is_builtin INTEGER NOT NULL DEFAULT 0,
          config_json TEXT NOT NULL,
          env_json TEXT NOT NULL DEFAULT '[]',
          sort_order INTEGER NOT NULL DEFAULT 0,
          updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS provider_secrets (
          owner_id TEXT NOT NULL,
          env_name TEXT NOT NULL,
          ciphertext BLOB NOT NULL,
          updated_at_ms INTEGER NOT NULL,
          PRIMARY KEY (owner_id, env_name)
        );
        ",
    )?;

    if !schema.session_cols.contains("provider_id") || !schema.session_cols.contains("driver") {
        conn.execute_batch(
            "
            DROP TABLE IF EXISTS session_drafts;
            DROP TABLE IF EXISTS transcript_items;
            DROP TABLE IF EXISTS sessions;

            CREATE TABLE sessions (
              session_id TEXT PRIMARY KEY,
              workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
              provider_id TEXT NOT NULL,
              driver TEXT NOT NULL,
              harness_id TEXT NOT NULL,
              external_session_id TEXT NOT NULL,
              cwd TEXT NOT NULL,
              title TEXT NOT NULL DEFAULT '',
              lifecycle TEXT NOT NULL DEFAULT 'open',
              session_kind TEXT NOT NULL DEFAULT 'main',
              parent_session_id TEXT,
              forked_from_turn INTEGER,
              forked_from_item_id TEXT,
              pending_handoff_text TEXT,
              tab_order INTEGER NOT NULL DEFAULT 0,
              last_mode_id TEXT,
              last_model_id TEXT,
              last_thought_level TEXT,
              usage_used_tokens INTEGER,
              usage_window_tokens INTEGER,
              plan_json TEXT,
              harness_meta_json TEXT NOT NULL DEFAULT '{}',
              created_at_ms INTEGER NOT NULL,
              updated_at_ms INTEGER NOT NULL,
              archived_at_ms INTEGER
            );

            CREATE INDEX idx_sessions_ws_lifecycle
              ON sessions(workspace_id, lifecycle, updated_at_ms DESC);

            CREATE INDEX idx_sessions_harness_external
              ON sessions(harness_id, external_session_id);

            CREATE INDEX idx_sessions_parent_kind
              ON sessions(parent_session_id, session_kind, updated_at_ms DESC);

            CREATE TABLE transcript_items (
              session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
              seq INTEGER NOT NULL,
              item_id TEXT NOT NULL,
              turn INTEGER NOT NULL,
              kind TEXT NOT NULL,
              payload_json TEXT NOT NULL,
              created_at_ms INTEGER NOT NULL,
              PRIMARY KEY (session_id, seq),
              UNIQUE (session_id, item_id)
            );

            CREATE INDEX idx_transcript_session_kind_seq
              ON transcript_items(session_id, kind, seq);

            CREATE INDEX idx_transcript_kind
              ON transcript_items(kind);

            CREATE TABLE session_drafts (
              session_id TEXT PRIMARY KEY REFERENCES sessions(session_id) ON DELETE CASCADE,
              text TEXT NOT NULL,
              updated_at_ms INTEGER NOT NULL
            );
            ",
        )?;

        schema.session_cols.insert("provider_id".to_string());
        schema.session_cols.insert("driver".to_string());
    }

    Ok(())
}

fn migrate_to_v8(conn: &Connection, schema: &mut SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 8
        && schema.has_provider_models_col
        && schema.has_provider_model_cache_table
    {
        return Ok(());
    }

    if !schema.provider_cols.contains("models_json") {
        conn.execute_batch("ALTER TABLE providers ADD COLUMN models_json TEXT")?;
        schema.provider_cols.insert("models_json".to_string());
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS provider_model_cache (
          provider_id TEXT PRIMARY KEY,
          models_json TEXT NOT NULL DEFAULT '[]',
          updated_at_ms INTEGER NOT NULL
        );
        ",
    )?;

    Ok(())
}

fn migrate_to_v9(conn: &Connection, schema: &mut SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 9 && schema.has_provider_cache_ttl_col {
        return Ok(());
    }

    if !schema.provider_cols.contains("cache_ttl_json") {
        conn.execute_batch("ALTER TABLE providers ADD COLUMN cache_ttl_json TEXT")?;
        schema.provider_cols.insert("cache_ttl_json".to_string());
    }

    Ok(())
}

fn migrate_to_v10(conn: &Connection, schema: &SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 10
        && schema.has_remote_host_config_table
        && schema.has_remote_paired_devices_table
    {
        return Ok(());
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS remote_host_config (
          id INTEGER PRIMARY KEY CHECK (id = 1),
          enabled INTEGER NOT NULL DEFAULT 0,
          device_name TEXT NOT NULL,
          lan_enabled INTEGER NOT NULL DEFAULT 1,
          lan_port INTEGER NOT NULL DEFAULT 47470,
          relay_url TEXT,
          relay_access_key_enc BLOB,
          relay_host_token_enc BLOB,
          device_private_key_enc BLOB NOT NULL,
          device_public_key_b64 TEXT NOT NULL,
          updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS remote_paired_devices (
          device_id TEXT PRIMARY KEY,
          public_key_b64 TEXT NOT NULL UNIQUE,
          name TEXT NOT NULL,
          platform TEXT NOT NULL,
          app_version TEXT NOT NULL DEFAULT '',
          paired_at_ms INTEGER NOT NULL,
          last_seen_at_ms INTEGER NOT NULL,
          last_hello_ms INTEGER NOT NULL DEFAULT 0,
          push_endpoint TEXT,
          push_token TEXT,
          push_environment TEXT,
          push_key_enc BLOB,
          push_kinds_json TEXT
        );
        ",
    )?;

    Ok(())
}

fn migrate_to_v11(conn: &Connection, schema: &SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 11
        && schema.has_session_subagents_table
        && schema.has_subagent_transcript_items_table
    {
        return Ok(());
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS session_subagents (
          session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
          subagent_id TEXT NOT NULL,
          parent_subagent_id TEXT,
          group_id TEXT NOT NULL,
          turn INTEGER NOT NULL,
          label TEXT NOT NULL DEFAULT '',
          agent_type TEXT,
          model TEXT,
          effort TEXT,
          status TEXT NOT NULL DEFAULT 'running',
          tokens INTEGER,
          started_at_ms INTEGER NOT NULL,
          settled_at_ms INTEGER,
          last_message TEXT,
          can_stop INTEGER NOT NULL DEFAULT 0,
          has_transcript INTEGER NOT NULL DEFAULT 1,
          updated_at_ms INTEGER NOT NULL,
          PRIMARY KEY (session_id, subagent_id)
        );

        CREATE INDEX IF NOT EXISTS idx_session_subagents_order
          ON session_subagents(session_id, started_at_ms ASC, subagent_id ASC);

        CREATE TABLE IF NOT EXISTS subagent_transcript_items (
          session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
          subagent_id TEXT NOT NULL,
          seq INTEGER NOT NULL,
          item_id TEXT NOT NULL,
          turn INTEGER NOT NULL,
          kind TEXT NOT NULL,
          payload_json TEXT NOT NULL,
          created_at_ms INTEGER NOT NULL,
          PRIMARY KEY (session_id, subagent_id, seq),
          UNIQUE (session_id, subagent_id, item_id)
        );
        ",
    )?;

    Ok(())
}

fn migrate_to_v12(conn: &Connection, schema: &SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 12 && schema.has_session_background_tasks_table {
        return Ok(());
    }

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS session_background_tasks (
          session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
          task_id TEXT NOT NULL,
          group_id TEXT NOT NULL,
          turn INTEGER NOT NULL,
          task_kind TEXT NOT NULL DEFAULT 'unknown',
          label TEXT NOT NULL DEFAULT '',
          command TEXT,
          cwd TEXT,
          status TEXT NOT NULL DEFAULT 'running',
          exit_code INTEGER,
          progress TEXT,
          summary TEXT,
          error TEXT,
          output_preview TEXT,
          output_file TEXT,
          resource_links_json TEXT,
          parent_tool_call_id TEXT,
          parent_subagent_id TEXT,
          started_at_ms INTEGER NOT NULL,
          settled_at_ms INTEGER,
          duration_ms INTEGER,
          can_stop INTEGER NOT NULL DEFAULT 0,
          has_output INTEGER NOT NULL DEFAULT 0,
          updated_at_ms INTEGER NOT NULL,
          PRIMARY KEY (session_id, task_id)
        );

        CREATE INDEX IF NOT EXISTS idx_session_background_tasks_order
          ON session_background_tasks(session_id, started_at_ms ASC, task_id ASC);
        ",
    )?;

    Ok(())
}

fn migrate_to_v13(conn: &Connection, schema: &mut SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 13 && schema.has_workspace_default_model_cols {
        return Ok(());
    }

    if !schema.workspace_cols.contains("default_model") {
        conn.execute_batch("ALTER TABLE workspaces ADD COLUMN default_model TEXT")?;
        schema.workspace_cols.insert("default_model".to_string());
    }

    if !schema.workspace_cols.contains("default_thought_level") {
        conn.execute_batch("ALTER TABLE workspaces ADD COLUMN default_thought_level TEXT")?;

        schema
            .workspace_cols
            .insert("default_thought_level".to_string());
    }

    Ok(())
}

fn migrate_to_v14(conn: &Connection, schema: &mut SchemaInspection) -> Result<(), StorageError> {
    if schema.current_version >= 14 && schema.has_session_hibernated_col {
        return Ok(());
    }

    if !schema.session_cols.contains("hibernated") {
        conn.execute_batch(
            "ALTER TABLE sessions ADD COLUMN hibernated INTEGER NOT NULL DEFAULT 0",
        )?;

        schema.session_cols.insert("hibernated".to_string());
    }

    schema.has_session_hibernated_col = true;

    Ok(())
}

fn apply_pending_migrations(
    conn: &Connection,
    schema: &mut SchemaInspection,
) -> Result<(), StorageError> {
    migrate_to_v1(conn, schema)?;
    migrate_to_v2(conn, schema)?;
    migrate_to_v3(conn, schema)?;
    migrate_to_v4(conn, schema)?;
    migrate_to_v5(conn, schema)?;
    migrate_to_v6(conn, schema)?;
    migrate_to_v7(conn, schema)?;
    migrate_to_v8(conn, schema)?;
    migrate_to_v9(conn, schema)?;
    migrate_to_v10(conn, schema)?;
    migrate_to_v11(conn, schema)?;
    migrate_to_v12(conn, schema)?;
    migrate_to_v13(conn, schema)?;
    migrate_to_v14(conn, schema)?;

    if schema.current_version < CURRENT_SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION}"))?;
    }

    Ok(())
}

pub fn run_migrations(conn: &Connection) -> Result<(), StorageError> {
    let mut schema = inspect_schema(conn)?;

    if is_schema_complete(&schema) {
        return Ok(());
    }

    conn.execute_batch("BEGIN IMMEDIATE")?;

    match apply_pending_migrations(conn, &mut schema) {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;

            Ok(())
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");

            Err(error)
        }
    }
}
