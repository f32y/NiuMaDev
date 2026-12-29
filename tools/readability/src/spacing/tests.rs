use std::collections::BTreeMap;

use crate::blank_lines::{BlankLineEdit, Issue, Issues};
use crate::spacing::{self, Options, apply};

fn inspect(source: &str) -> Result<Issues, syn::Error> {
    Ok(spacing::inspect(
        source,
        &syn::parse_file(source)?,
        &Options::default(),
    ))
}

#[test]
fn separates_multiline_control_flow_and_long_block_results() {
    let source = "fn read() -> u8 {\n    let ready = true;\n    if !ready {\n        return 0;\n    }\n    step_one();\n    step_two();\n    step_three();\n    1\n}\n";
    let issues = inspect(source).unwrap();

    assert_eq!(issues.len(), 3);
    assert_eq!(
        issues.values().map(|issue| issue.rule).collect::<Vec<_>>(),
        vec!["control-flow", "control-flow", "result"]
    );
    assert_eq!(
        apply(source, &issues).unwrap(),
        "fn read() -> u8 {\n    let ready = true;\n\n    if !ready {\n        return 0;\n    }\n\n    step_one();\n    step_two();\n    step_three();\n\n    1\n}\n"
    );
}

#[test]
fn separates_section_comments_and_heavy_statements_with_def_use_protection() {
    // Section comment between distinct phases in a longer block requires a blank line,
    // while inline notes between assertions or single-line bindings stay compact.
    let comment_source = r#"fn run() {
    let config = load_config();
    validate(&config);
    // Start background worker.
    let worker = spawn_worker(config);
    worker.start();
    worker.wait_ready();
    assert!(worker.is_running());
    // Worker exposes initial state.
    assert_eq!(worker.pending(), 0);
}
"#;
    let issues = inspect(comment_source).unwrap();

    assert_eq!(issues.len(), 1);
    assert_eq!(issues.values().next().unwrap().rule, "comment-section");
    assert!(
        apply(comment_source, &issues)
            .unwrap()
            .contains("validate(&config);\n\n    // Start background worker.")
    );

    // Heavy statement (>= 5 lines) gets breathing room except before a short direct Def-Use consumer.
    let heavy_source = r#"fn build() -> Vec<u8> {
    prepare();
    let mut items = Vec::from([
        1,
        2,
        3,
        4,
    ]);
    items.sort();
    finalize();
    let result = wrap(items);
    result
}
"#;
    let issues = inspect(heavy_source).unwrap();

    // Separated before the 6-line `items` binding, NOT between `items` and `items.sort()`
    // (direct Def-Use short consumer), and NOT between `let result = ...` and `result`
    // (direct Def-Use short return).
    assert_eq!(issues.len(), 1);
    assert_eq!(issues.values().next().unwrap().rule, "heavy-statement");
}

#[test]
fn splits_dense_agent_wall_of_text_by_def_use_affinity_and_skips_homogeneous_tables() {
    // 14-line unbroken heterogeneous paragraph before the return:
    // the first half loads and persists `state`; the second half builds and publishes `summary`.
    let dense = r#"fn sync_session(&mut self, id: u64) -> Summary {
    let raw = self.store.load(id);
    let mut state = SessionState::parse(&raw);
    state.normalize();
    state.recompute_offsets();
    let hash = state.digest();
    self.store.save(id, &state);
    self.last_hash = hash;
    let summary = Summary::from_state(&state);
    self.metrics.record(&summary);
    self.bus.publish(&summary);
    self.audit.log(&summary);
    self.cache.put(id, &summary);
    self.telemetry.flush();
    summary
}
"#;
    let issues = inspect(dense).unwrap();

    assert!(
        issues.values().any(|issue| issue.rule == "dense-block"),
        "{:?}",
        issues
            .iter()
            .map(|(l, i)| (l + 1, i.rule))
            .collect::<Vec<_>>()
    );

    let fixed = apply(dense, &issues).unwrap();

    // Must break cleanly between `self.last_hash = hash;` and `let summary = ...;`,
    // never between `let raw` -> `let mut state` -> `state.normalize()`.
    assert!(
        fixed.contains("self.last_hash = hash;\n\n    let summary = Summary::from_state(&state);"),
        "{fixed}"
    );
    assert!(
        fixed.contains(
            "let raw = self.store.load(id);\n    let mut state = SessionState::parse(&raw);\n    state.normalize();"
        ),
        "{fixed}"
    );
    // Strictly idempotent after fixing.
    assert!(inspect(&fixed).unwrap().is_empty(), "{fixed}");

    // Homogeneous 14-line `.hash(&mut hasher)` table must stay untouched.
    let hash_table = r#"fn hash_fields(s: &Summary, hasher: &mut Hasher) {
    s.a.hash(hasher);
    s.b.hash(hasher);
    s.c.hash(hasher);
    s.d.hash(hasher);
    s.e.hash(hasher);
    s.f.hash(hasher);
    s.g.hash(hasher);
    s.h.hash(hasher);
    s.i.hash(hasher);
    s.j.hash(hasher);
    s.k.hash(hasher);
    s.l.hash(hasher);
    s.m.hash(hasher);
    s.n.hash(hasher);
}
"#;

    assert!(inspect(hash_table).unwrap().is_empty());

    // Inserting a blank line inside a nested closure must not inflate outer statement
    // line counts and trigger a second-pass `dense-block` (strict 1-pass idempotency).
    let nested_closure = r#"fn detect(hex: &str) -> bool {
    let Some(norm) = parse(hex) else {
        return false;
    };
    let parse_byte = |r| decode(&norm[r]);
    let linearize = |b: u8| {
        let ch = f64::from(b) / 255.0;
        if ch <= 0.03928 {
            ch / 12.92
        } else {
            ((ch + 0.055) / 1.055).powf(2.4)
        }
    };
    let r = linearize(parse_byte(1..3));
    let g = linearize(parse_byte(3..5));
    let b = linearize(parse_byte(5..7));
    let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    lum > 0.35
}
"#;
    let fixed_nested = apply(nested_closure, &inspect(nested_closure).unwrap()).unwrap();

    assert!(inspect(&fixed_nested).unwrap().is_empty(), "{fixed_nested}");
}

#[test]
fn respects_skipped_functions_methods_and_modules() {
    let source = r#"#[rustfmt::skip]
fn run() {
    let value = 1;
    if value > 0 {
        consume(value);
    } else {
        fallback();
    }
}

impl Runner {
    #[rustfmt::skip]
    fn run() {
        let value = 1;
        if value > 0 {
            consume(value);
        } else {
            fallback();
        }
    }
}

#[rustfmt::skip]
mod generated {
    fn run() {
        let value = 1;
        if value > 0 {
            consume(value);
        } else {
            fallback();
        }
    }
}
"#;

    assert!(inspect(source).unwrap().is_empty());
}

#[test]
fn rejects_insertions_that_change_a_string_token() {
    let source = "const TEXT: &str = r#\"one\ntwo\"#;\n";

    let invalid = BTreeMap::from([(
        1,
        Issue {
            rule: "test",
            through_line: 1,
            edit: BlankLineEdit::Insert,
        },
    )]);

    assert!(apply(source, &invalid).is_err());
}

#[test]
fn reports_invalid_rust_without_rewriting_it() {
    assert!(inspect("fn broken( {").is_err());
}

#[test]
fn removes_blank_lines_between_single_line_match_arms_and_enum_variants_only() {
    let source = r#"enum Value {
    First,

    /// The second value.
    Second {
        value: u8,
    },

    #[error("failed")]
    Failed,
}

fn run(value: Value) {
    match value {
        Value::First => {
            first();
        }

        // Blank lines around multiline block arms are allowed.
        Value::Second { .. } => second(),

        // Single-line arms stay compact.

        _ => third(),
    }
}
"#;

    let expected = source
        .replace("    First,\n\n", "    First,\n")
        .replace("    },\n\n", "    },\n")
        .replace("second(),\n\n", "second(),\n")
        .replace("compact.\n\n", "compact.\n");

    for newline in ["\n", "\r\n"] {
        let source = source.trim_end_matches('\n').replace('\n', newline);
        let expected = expected.trim_end_matches('\n').replace('\n', newline);
        let issues = inspect(&source).unwrap();

        assert_eq!(issues.len(), 4);
        assert_eq!(
            issues
                .values()
                .filter(|issue| issue.rule == "match-arm-blank-lines")
                .count(),
            2
        );
        assert_eq!(
            issues
                .values()
                .filter(|issue| issue.rule == "enum-variant-blank-lines")
                .count(),
            2
        );
        assert_eq!(apply(&source, &issues).unwrap(), expected);
        assert!(inspect(&expected).unwrap().is_empty());
    }
}

#[test]
fn removes_blank_lines_inside_declaration_groups() {
    for visibility in ["pub ", "pub(crate) ", "pub(super) ", ""] {
        for (first, second, rule) in [
            ("use std::fmt;", "use std::io;", "import-blank-lines"),
            (
                "use anyhow::Result;",
                "use serde::Serialize;",
                "import-blank-lines",
            ),
            (
                "use crate::Alpha;",
                "use crate::Beta;",
                "import-blank-lines",
            ),
            ("mod alpha;", "mod beta;", "module-blank-lines"),
        ] {
            for newline in ["\n", "\r\n"] {
                let source =
                    format!("{visibility}{first}{newline}  {newline}{newline}{visibility}{second}");
                let expected = format!("{visibility}{first}{newline}{visibility}{second}");
                let issues = inspect(&source).unwrap();

                assert_eq!(issues.len(), 2, "{source}");
                assert!(issues.values().all(|issue| issue.rule == rule), "{source}");
                assert_eq!(apply(&source, &issues).unwrap(), expected);
                assert!(inspect(&expected).unwrap().is_empty());
            }
        }
    }
}

#[test]
fn separates_import_sources_without_detaching_comments_or_attributes() {
    for visibility in ["pub ", "pub(crate) ", "pub(super) ", ""] {
        let source = format!(
            "mod inner {{\r\n    {visibility}use std::fmt;\r\n    {visibility}use core::mem;\r\n    // Serialization types are platform dependent.\r\n    #[cfg(unix)]\r\n    {visibility}use serde::{{\r\n        Serialize,\r\n        Deserialize,\r\n    }};\r\n    {visibility}use crate::api::Public;\r\n}}\r\n"
        );

        let issues = inspect(&source).unwrap();
        let fixed = apply(&source, &issues).unwrap();

        assert_eq!(issues.len(), 2, "{source}");
        assert!(issues.values().all(|issue| issue.rule == "import-groups"));
        assert_eq!(
            fixed,
            source
                .replace("mem;\r\n", "mem;\r\n\r\n")
                .replace("    };\r\n", "    };\r\n\r\n")
        );
        assert!(inspect(&fixed).unwrap().is_empty());
    }
}
