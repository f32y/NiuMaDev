use std::fs;
use std::process::{Command, Output};

use tempfile::TempDir;

const CLEAN: &str = "fn run() {\n    let value = 1;\n\n    if value > 0 {\n        consume(value);\n    } else {\n        fallback();\n    }\n}\n";
const CROWDED: &str = "fn run() {\n    let value = 1;\n    if value > 0 {\n        consume(value);\n    } else {\n        fallback();\n    }\n}\n";
const SOURCE: &str = "crates/demo/src/lib.rs";

struct Repository(TempDir);

impl Repository {
    fn new() -> Self {
        let repo = Self(tempfile::tempdir().unwrap());

        repo.git(&["init", "-q"]);
        repo.git(&["config", "user.email", "test@example.com"]);
        repo.git(&["config", "user.name", "ReadabilityTest"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.git(&["config", "core.hooksPath", ".git/no-hooks"]);
        repo.git(&["config", "commit.gpgsign", "false"]);

        repo
    }

    fn write(&self, path: &str, source: &str) {
        let path = self.0.path().join(path);

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }

    fn git(&self, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(self.0.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(arguments)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        String::from_utf8(output.stdout).unwrap()
    }

    fn tool(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_nmd-readability"))
            .current_dir(self.0.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(arguments)
            .output()
            .unwrap()
    }

    fn baseline(&self, source: &str) {
        self.write(SOURCE, source);
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", "baseline"]);
    }
}

#[test]
fn staged_check_reads_the_index_in_both_partial_staging_directions() {
    let repo = Repository::new();

    repo.baseline(CLEAN);
    repo.write(SOURCE, CROWDED);
    repo.git(&["add", SOURCE]);
    repo.write(SOURCE, CLEAN);

    let result = repo.tool(&["--staged"]);
    let output = String::from_utf8_lossy(&result.stdout).replace('\\', "/");

    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(output.contains("crates/demo/src/lib.rs:3:1: spacing/control-flow"));
    assert_eq!(repo.git(&["show", &format!(":{SOURCE}")]), CROWDED);
    assert_eq!(
        fs::read_to_string(repo.0.path().join(SOURCE)).unwrap(),
        CLEAN
    );

    repo.write(SOURCE, &CLEAN.replace('1', "2"));
    repo.git(&["add", SOURCE]);
    repo.write(SOURCE, CROWDED);

    let result = repo.tool(&["--staged"]);

    assert_eq!(result.status.code(), Some(0), "{result:?}");
}

#[test]
fn handles_new_repositories_spaces_renames_and_deletions() {
    let repo = Repository::new();
    let path = "crates/demo/src/a \u{3bb} file.rs";

    repo.write(path, CROWDED);
    repo.git(&["add", "."]);

    let added = repo.tool(&["--staged"]);

    assert_eq!(added.status.code(), Some(1), "{added:?}");
    assert!(String::from_utf8_lossy(&added.stdout).contains("a \u{3bb} file.rs:3:1:"));

    repo.git(&["commit", "-qm", "baseline"]);
    repo.git(&["mv", path, SOURCE]);

    let renamed = repo.tool(&["--staged"]);

    assert_eq!(renamed.status.code(), Some(1), "{renamed:?}");

    repo.git(&["commit", "-qm", "rename"]);
    repo.git(&["rm", SOURCE]);

    let deleted = repo.tool(&["--staged"]);

    assert_eq!(deleted.status.code(), Some(0), "{deleted:?}");
}

#[test]
fn excludes_other_sources_and_reports_invalid_staged_rust() {
    let repo = Repository::new();

    repo.baseline(CLEAN);
    repo.write("third_party/demo.rs", CROWDED);
    repo.write("crates/demo/script.js", "this is not Rust");
    repo.git(&["add", "."]);

    let other = repo.tool(&["--staged"]);

    assert_eq!(other.status.code(), Some(0), "{other:?}");

    repo.write(SOURCE, "fn broken( {");
    repo.git(&["add", SOURCE]);
    repo.write(SOURCE, CLEAN);

    let invalid = repo.tool(&["--staged"]);

    assert_eq!(invalid.status.code(), Some(2), "{invalid:?}");
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("lib.rs"));
}

#[test]
fn staged_declaration_checks_follow_both_changed_items_and_the_index() {
    let repo = Repository::new();

    repo.baseline("pub use std::io;\n\npub(crate) use std::fmt;\n");
    repo.write(SOURCE, "use std::io;\n\npub(crate) use std::fmt;\n");
    repo.git(&["add", SOURCE]);
    repo.write(SOURCE, "pub use std::fmt;\n\nuse std::io;\n");

    let order = repo.tool(&["--staged"]);

    assert_eq!(order.status.code(), Some(1), "{order:?}");
    assert!(String::from_utf8_lossy(&order.stdout).contains("declarations/order"));

    repo.git(&["add", SOURCE]);
    repo.git(&["commit", "-qm", "ordered declarations"]);
    repo.write(SOURCE, "fn run() {}\n\npub use std::fmt;\n\nuse std::io;\n");
    repo.git(&["add", SOURCE]);

    let header = repo.tool(&["--staged"]);

    assert_eq!(header.status.code(), Some(1), "{header:?}");
    assert!(String::from_utf8_lossy(&header.stdout).contains("declarations/header"));
}

const SWIFT: &str = "mobile/ios/App/Model.swift";
const SWIFT_CROWDED: &str = "func run() {\n    let value = 1\n    if value > 0 {\n        consume(value)\n    } else {\n        fallback()\n    }\n}\n";

#[test]
fn staged_swift_check_reports_only_changed_boundaries() {
    let repo = Repository::new();

    repo.baseline(CLEAN);
    repo.write(SWIFT, SWIFT_CROWDED);
    repo.git(&["add", SWIFT]);
    repo.git(&["commit", "-qm", "swift"]);

    repo.write(
        SWIFT,
        &format!("{SWIFT_CROWDED}\nfunc other() {{\n    let count = 0\n    if count == 0 {{\n        finish()\n    }} else {{\n        retry()\n    }}\n}}\n"),
    );

    repo.git(&["add", SWIFT]);

    let result = repo.tool(&["--staged"]);
    let output = String::from_utf8_lossy(&result.stdout).replace('\\', "/");

    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(output.contains("mobile/ios/App/Model.swift:12:1: spacing/control-flow"));
    assert!(!output.contains(":3:1:"), "{output}");

    let fixed = repo.tool(&["--fix", SWIFT]);

    assert_eq!(fixed.status.code(), Some(0), "{fixed:?}");
    assert_eq!(
        fs::read_to_string(repo.0.path().join(SWIFT)).unwrap(),
        "func run() {\n    let value = 1\n\n    if value > 0 {\n        consume(value)\n    } else {\n        fallback()\n    }\n}\n\nfunc other() {\n    let count = 0\n\n    if count == 0 {\n        finish()\n    } else {\n        retry()\n    }\n}\n"
    );

    repo.git(&["add", SWIFT]);

    let result = repo.tool(&["--staged"]);

    assert_eq!(result.status.code(), Some(0), "{result:?}");
}

#[test]
fn staged_cargo_toml_checks_only_changed_dependencies_including_multiline_features() {
    let repo = Repository::new();

    repo.write(
        "Cargo.toml",
        r#"[workspace]
members = ["crates/demo"]

[workspace.dependencies]
anyhow = "1.0"
serde = "1.0"
windows = "0.62"
"#,
    );
    repo.write(
        "crates/demo/Cargo.toml",
        r#"[package]
name = "nmd_demo"

[dependencies]
anyhow = { workspace = true }
serde.workspace = true

[target.'cfg(windows)'.dependencies]
windows = { workspace = true, features = [
    "Foundation",
] }
"#,
    );
    repo.git(&["add", "."]);
    repo.git(&["commit", "-m", "baseline"]);

    // Edit only inside the multiline windows features array; the older inline
    // anyhow table higher in the file must stay unreported in --staged mode.
    repo.write(
        "crates/demo/Cargo.toml",
        r#"[package]
name = "nmd_demo"

[dependencies]
anyhow = { workspace = true }
serde.workspace = true

[target.'cfg(windows)'.dependencies]
windows = { workspace = true, features = [
    "Foundation",
    "Win32_Foundation",
] }
"#,
    );
    repo.git(&["add", "crates/demo/Cargo.toml"]);

    let staged = repo.tool(&["--staged"]);
    let output = String::from_utf8_lossy(&staged.stdout).replace('\\', "/");

    assert_eq!(staged.status.code(), Some(1), "{staged:?}");
    assert!(
        output.contains("crates/demo/Cargo.toml:9:31: dependencies/member-features"),
        "{output}"
    );
    assert!(!output.contains("dotted-workspace"), "{output}");
}

#[test]
fn forbids_super_imports_and_paths_in_non_test_code_across_modes() {
    let repo = Repository::new();
    let baseline =
        "use super::Legacy;\n\npub(super) fn keep() {}\n\nfn run() {\n    let value = 1;\n}\n";

    repo.baseline(baseline);

    // Editing an unrelated line in a file with untouched legacy `use super::`
    // passes `--staged`, while `--check` reports the existing violation.
    let unrelated_edit = baseline.replace("let value = 1;", "let value = 2;");
    repo.write(SOURCE, &unrelated_edit);
    repo.git(&["add", SOURCE]);

    let staged = repo.tool(&["--staged"]);

    assert_eq!(staged.status.code(), Some(0), "{staged:?}");

    let full = repo.tool(&["--check", SOURCE]);
    let full_output = String::from_utf8_lossy(&full.stdout).replace('\\', "/");

    assert_eq!(full.status.code(), Some(1), "{full:?}");
    assert!(
        full_output.contains("crates/demo/src/lib.rs:1:5: declarations/super-path"),
        "{full_output}"
    );

    // Staging a new inline `super::foo()` call is caught by `--staged`, while
    // `pub(super)` declarations and test files/modules using `super::` pass.
    let with_super_call = baseline.replace("let value = 1;", "super::helper();");
    repo.write(SOURCE, &with_super_call);
    repo.write(
        "crates/demo/src/feature/tests.rs",
        "use super::*;\n\n#[test]\nfn check() {\n    super::helper();\n}\n",
    );
    repo.git(&["add", SOURCE, "crates/demo/src/feature/tests.rs"]);

    let staged = repo.tool(&["--staged"]);
    let staged_output = String::from_utf8_lossy(&staged.stdout).replace('\\', "/");

    assert_eq!(staged.status.code(), Some(1), "{staged:?}");
    assert!(
        staged_output.contains("crates/demo/src/lib.rs:6:5: declarations/super-path"),
        "{staged_output}"
    );
    assert!(
        !staged_output.contains("feature/tests.rs"),
        "{staged_output}"
    );
}
