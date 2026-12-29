use std::path::Path;

use super::{WorkspaceContext, inspect};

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
