use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::{WorkspaceContext, inspect};

fn workspace_with(members: &[&str], dep_packages: &[(&str, &str)]) -> WorkspaceContext {
    WorkspaceContext {
        members: members.iter().map(|name| (*name).to_owned()).collect(),
        workspace_dep_packages: dep_packages
            .iter()
            .map(|(dep, package)| ((*dep).to_owned(), (*package).to_owned()))
            .collect(),
    }
}

fn rules(source: &str, workspace: &WorkspaceContext) -> Vec<(&'static str, usize, usize)> {
    let inspection = inspect(Path::new("crates/demo/Cargo.toml"), source, workspace).unwrap();

    assert!(inspection.spacing.is_empty());

    inspection
        .findings
        .into_iter()
        .map(|finding| (finding.rule, finding.start.line, finding.start.column + 1))
        .collect()
}

#[test]
fn skips_virtual_workspace_manifest() {
    let source = r#"[workspace]
members = ["crates/demo"]

[workspace.dependencies]
serde = { version = "1.0", features = ["derive"] }
"#;

    let inspection = inspect(
        Path::new("Cargo.toml"),
        source,
        &WorkspaceContext::default(),
    )
    .unwrap();

    assert!(inspection.findings.is_empty());
}

#[test]
fn accepts_dotted_workspace_and_optional_true() {
    let source = r#"[package]
name = "nmd_demo"
version.workspace = true

[dependencies]
anyhow.workspace = true
reqwest = { workspace = true, optional = true }
serde.workspace = true
serde.optional = true

[dev-dependencies]
tempfile.workspace = true

[target.'cfg(windows)'.dependencies]
windows.workspace = true

[target.'cfg(windows)'.build-dependencies]
embed-resource.workspace = true
"#;

    assert_eq!(rules(source, &WorkspaceContext::default()), vec![]);
}

#[test]
fn rejects_features_default_features_and_non_workspace_dependencies() {
    let source = r#"[package]
name = "nmd_demo"

[dependencies]
anyhow = "1.0"
hyper = { workspace = true, features = ["http1", "server"] }
reqwest = { workspace = true, optional = true, features = ["system-proxy"] }
tokio = { workspace = true, default-features = false, features = ["sync"] }
serde.workspace = true
serde.features = ["derive"]

[dependencies.url]
workspace = true
features = ["serde"]

[dev-dependencies]
tokio = { workspace = true, features = ["macros"] }

[target.'cfg(target_arch = "wasm32")'.dependencies]
getrandom = { workspace = true, features = ["wasm_js"] }
getrandom_02 = { package = "getrandom", version = "0.2", features = ["js"] }
"#;

    assert_eq!(
        rules(source, &WorkspaceContext::default()),
        vec![
            ("workspace-inheritance", 5, 1),
            ("member-features", 6, 29),
            ("member-features", 7, 48),
            ("member-default-features", 8, 29),
            ("member-features", 8, 55),
            ("member-features", 10, 7),
            ("member-features", 14, 1),
            ("member-features", 17, 29),
            ("member-features", 20, 33),
            ("workspace-inheritance", 21, 1),
            ("member-features", 21, 58),
        ]
    );
}

#[test]
fn rejects_table_forms_when_only_workspace_true_is_present() {
    let source = r#"[package]
name = "nmd_demo"

[dependencies]
serde = { workspace = true }
gpui = { workspace = true }

[dependencies.anyhow]
workspace = true
"#;

    assert_eq!(
        rules(source, &WorkspaceContext::default()),
        vec![
            ("dotted-workspace", 5, 1),
            ("dotted-workspace", 6, 1),
            ("dotted-workspace", 8, 1),
        ]
    );
}

#[test]
fn rejects_disallowed_extra_fields_on_workspace_dependencies() {
    let source = r#"[package]
name = "nmd_demo"

[dependencies]
serde = { workspace = true, optional = false }
other = { workspace = true, package = "real_other" }
"#;

    assert_eq!(
        rules(source, &WorkspaceContext::default()),
        vec![("member-field", 5, 29), ("member-field", 6, 29)]
    );
}

#[test]
fn exempts_workspace_members_and_self_dependencies() {
    let source = r#"[package]
name = "nmd_app"

[dependencies]
nmd_i18n = { workspace = true, features = ["gpui"] }
nmd_remote = { workspace = true, features = ["host"] }
remote_alias = { workspace = true, features = ["client"] }

[dev-dependencies]
nmd_app = { path = ".", features = ["test-support"] }
nmd_chat = { workspace = true, features = ["test-support"] }
"#;

    let workspace = workspace_with(
        &["nmd_app", "nmd_chat", "nmd_i18n", "nmd_remote"],
        &[("remote_alias", "nmd_remote")],
    );

    assert_eq!(rules(source, &workspace), vec![]);
}

#[test]
fn allows_gpui_features_but_still_requires_workspace_inheritance() {
    let source = r#"[package]
name = "nmd_ui"

[dependencies]
gpui.workspace = true

[dev-dependencies]
gpui = { workspace = true, features = ["test-support"] }
"#;

    assert_eq!(rules(source, &WorkspaceContext::default()), vec![]);

    let invalid = r#"[package]
name = "nmd_ui"

[dependencies]
gpui = { git = "https://github.com/f32y/gpui", branch = "nmd", features = ["test-support"] }
gpui_alias = { workspace = true, default-features = false, features = ["test-support"] }
"#;

    let workspace = workspace_with(&[], &[("gpui_alias", "gpui")]);

    assert_eq!(
        rules(invalid, &workspace),
        vec![
            ("workspace-inheritance", 5, 1),
            ("member-default-features", 6, 34),
        ]
    );
}

#[test]
fn multiline_features_finding_spans_entire_array() {
    let source = r#"[package]
name = "nmd_platform"

[target.'cfg(windows)'.dependencies]
windows = { workspace = true, features = [
    "Foundation",
    "Win32_Foundation",
] }
"#;

    let inspection = inspect(
        Path::new("crates/platform/Cargo.toml"),
        source,
        &WorkspaceContext {
            members: BTreeSet::new(),
            workspace_dep_packages: BTreeMap::new(),
        },
    )
    .unwrap();

    assert_eq!(inspection.findings.len(), 1);
    assert_eq!(inspection.findings[0].rule, "member-features");
    assert_eq!(inspection.findings[0].lines, vec![(5, 8)]);
}
