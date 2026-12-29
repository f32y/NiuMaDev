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
