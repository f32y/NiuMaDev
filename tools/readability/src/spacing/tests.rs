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
fn allows_compact_bindings_calls_assertions_and_short_returns() {
    let source = r#"fn run() -> Result<Vec<u8>, ()> {
    let transcript = read();
    let mut buf = vec![0u8; 64];
    let written = write_message(
        &transcript,
        &mut buf,
    )?;
    buf.truncate(written);
    merge_update(&mut buf);
    self.record();
    assert!(written > 0);
    self.checked = true;
    cx.notify();
    Ok(buf)
}
"#;
    // Only the final `Ok(buf)` triggers `result` because body_lines > 6; none of
    // binding-mutability, binding-and-action, multiline-binding, call-and-statement,
    // assertions, or view-reaction fire.
    let issues = inspect(source).unwrap();

    assert_eq!(issues.len(), 1);
    assert_eq!(issues.values().next().unwrap().rule, "result");

    let short = "fn write_message(&mut self, payload: &[u8]) -> Result<Vec<u8>, ()> {\n    let mut buf = vec![0u8; 64];\n    let written = self.write(payload, &mut buf)?;\n    buf.truncate(written);\n    Ok(buf)\n}\n";

    assert!(inspect(short).unwrap().is_empty());

    let short_if = "fn short_guard(ready: bool) -> u8 {\n    let value = 1;\n    if !ready {\n        return 0;\n    }\n    value\n}\n";

    assert!(inspect(short_if).unwrap().is_empty());
}

#[test]
fn exempts_single_line_control_flow_and_consecutive_guard_or_light_if_clauses() {
    let source = r#"fn run(opt_a: Option<u8>, opt_b: Option<u8>, ready: bool) -> u8 {
    let label = if ready { "yes" } else { "no" };
    let Some(a) = opt_a else {
        return 0;
    };
    let Some(b) = opt_b else {
        return 0;
    };
    if a == 0 {
        log_zero();
        return 0;
    }
    consume(label, a, b);
    a + b
}
"#;

    let issues = inspect(source).unwrap();

    // Blank line required between single-line `label` and first multiline guard,
    // and between last multiline guard and `consume`, plus `result` before `a + b`
    // because the block exceeds 6 statement lines. Consecutive guards stay compact.
    assert_eq!(
        issues.values().map(|issue| issue.rule).collect::<Vec<_>>(),
        vec!["control-flow", "control-flow", "result"]
    );

    let single_line_guards = "fn run(a: Option<u8>, b: Option<u8>, ready: bool) -> u8 {\n    let x = if ready { 1 } else { 2 };\n    let Some(a) = a else { return 0; };\n    if b.is_none() { return 0; }\n    x + a\n}\n";

    assert!(inspect(single_line_guards).unwrap().is_empty());

    // Consecutive short else-less `if` statements stay grouped together.
    let light_ifs = r#"fn collect(a: Option<&str>, b: Option<&str>) -> String {
    let mut out = String::new();

    if let Some(a) = a {
        out.push_str(a);
    }
    if let Some(b) = b {
        out.push_str(b);
    }

    out
}
"#;

    assert!(inspect(light_ifs).unwrap().is_empty());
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
fn preserves_compact_calls_and_existing_blank_lines() {
    let compact = "fn clear(&mut self) {\n    self.shell_meta.clear();\n    self.shell_meta_order.clear();\n    self.bash_commands.clear();\n    self.bash_command_order.clear();\n}\n";

    for source in [compact.to_owned(), compact.replace(";\n", ";\n\n")] {
        let issues = inspect(&source).unwrap();

        assert!(issues.is_empty());
        assert_eq!(apply(&source, &issues).unwrap(), source);
    }
}

#[test]
fn separates_results_only_in_longer_blocks() {
    for exit in ["finish()", "return finish();", "break;", "continue;"] {
        let short = format!("fn run() {{\n    prepare();\n    {exit}\n}}\n");

        assert!(inspect(&short).unwrap().is_empty(), "{short}");

        let long = format!(
            "fn run() {{\n    step_1();\n    step_2();\n    step_3();\n    step_4();\n    step_5();\n    step_6();\n    {exit}\n}}\n"
        );
        let expected = long.replace("step_6();\n", "step_6();\n\n");
        let issues = inspect(&long).unwrap();

        assert_eq!(issues.len(), 1, "{long}");
        assert_eq!(issues.values().next().unwrap().rule, "result", "{long}");
        assert_eq!(apply(&long, &issues).unwrap(), expected);
        assert!(inspect(&expected).unwrap().is_empty());
    }
}

#[test]
fn keeps_short_groups_and_single_line_items_compact() {
    let source = r#"use std::io;
use std::fmt;

const A: u8 = 1;
const B: u8 = 2;

fn run() {
    let a = 1;
    let b = 2;

    assert_eq!(a, 1);
    assert_eq!(b, 2);

    match a {
        1 => first(),
        2 => second(),
        _ => third(),
    }
}

mod compact { fn a() {} fn b() {} }
"#;

    assert!(inspect(source).unwrap().is_empty());
}

#[test]
fn inserts_before_comments_and_preserves_literal_contents() {
    let source = r##"fn run() {
    let message = r#"first
second
third"#;
    // The message includes its original line breaks.
    if !message.is_empty() {
        consume(message);
    } else {
        fallback();
    }
}
"##;

    let issues = inspect(source).unwrap();
    let fixed = apply(source, &issues).unwrap();

    assert_eq!(issues.len(), 1);
    assert!(fixed.contains("third\"#;\n\n    // The message"));
    assert!(fixed.contains("first\nsecond\nthird"));
    assert!(inspect(&fixed).unwrap().is_empty());
}

#[test]
fn leaves_trailing_multiline_comments_untouched() {
    let source = "fn run() {\n    let value = 1; /* keep\n    this text together */\n    if value > 0 {\n        consume(value);\n    } else {\n        fallback();\n    }\n}\n";

    assert!(inspect(source).unwrap().is_empty());
}

#[test]
fn checks_arm_bodies_without_requiring_match_arm_or_field_spacing() {
    let source = r#"struct Values {
    /// The first value.
    first: u8,
    /// The second value.
    second: u8,
}

fn run(value: u8) {
    match value {
        0 => {
            let value = 1;
            if value > 0 {
                first(value);
            } else {
                fallback();
            }
        }
        _ => second(),
    }
}
"#;

    let issues = inspect(source).unwrap();

    assert_eq!(issues.len(), 1);
    assert!(
        !issues
            .values()
            .any(|reasons| reasons.rule == "documented-fields")
    );
    assert!(!issues.values().any(|reasons| reasons.rule == "match-arms"));
    assert!(
        issues
            .values()
            .any(|reasons| reasons.rule == "control-flow")
    );

    let enabled = spacing::inspect(
        source,
        &syn::parse_file(source).unwrap(),
        &Options {
            documented_fields: true,
            ..Options::default()
        },
    );

    assert_eq!(enabled.len(), 2);
    assert!(
        enabled
            .values()
            .any(|reasons| reasons.rule == "documented-fields")
    );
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
fn leaves_unknown_macro_input_opaque() {
    let source = r#"const SCRIPT: &str = stringify! {
    let value = 1;
    if value > 0 {
        consume(value);
    } else {
        fallback();
    }
};
"#;

    assert!(inspect(source).unwrap().is_empty());
}

#[test]
fn checks_select_branches_and_documented_flags() {
    let source = r#"fn run() {
    tokio::select! {
        value = read() => {
            let value = value?;
            if value > 0 {
                consume(value);
            } else {
                fallback();
            }
        }
        _ = stop() => { return; }
    }
}

bitflags! {
    struct Flags: u8 {
        const A = 1;
        /// The second flag.
        const B = 2;
    }
}
"#;

    let issues = inspect(source).unwrap();
    let fixed = apply(source, &issues).unwrap();

    assert_eq!(issues.len(), 3);
    assert!(inspect(&fixed).unwrap().is_empty());
    assert!(
        inspect("bitflags! { struct F: u8 { const A = 1; const B = 2; } }")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn preserves_crlf_and_missing_final_newline() {
    let source = "fn run() {\r\n    let value = r#\"a\r\nb\"#;\r\n    if !value.is_empty() {\r\n        consume(value);\r\n    } else {\r\n        fallback();\r\n    }\r\n}";
    let fixed = apply(source, &inspect(source).unwrap()).unwrap();

    assert_eq!(
        fixed,
        "fn run() {\r\n    let value = r#\"a\r\nb\"#;\r\n\r\n    if !value.is_empty() {\r\n        consume(value);\r\n    } else {\r\n        fallback();\r\n    }\r\n}"
    );
    assert!(inspect(&fixed).unwrap().is_empty());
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
fn preserves_comment_and_literal_contents_when_removing_blank_lines() {
    let source = r##"enum Value {
    First, /* Keep the nested comment.
    /* Nested detail.

    */

    */

    Second,
}

fn run() {
    match value {
        0 => "first", // This marker is text: /*
<blank>

        1 => "🦀🦀/*", /* Another comment.

        */
<blank>
        _ => "last",
    }
}
"##
    .replace("<blank>", "        ");

    let expected = source
        .replace("    */\n\n    Second", "    */\n    Second")
        .replace("        \n\n", "")
        .replace("        \n", "");

    let issues = inspect(&source).unwrap();

    assert_eq!(issues.len(), 4);
    assert_eq!(apply(&source, &issues).unwrap(), expected);
    assert!(inspect(&expected).unwrap().is_empty());
}

#[test]
fn adds_required_spacing_inside_compacted_groups_and_respects_skip() {
    let source = "enum Value {\n    Named {\n        /// First value.\n        first: u8,\n        /// Second value.\n        second: u8,\n    },\n\n    Empty,\n}\n\nfn run() {\n    match value {\n        0 => {\n            let item = 1;\n            if item > 0 {\n                consume(item);\n            } else {\n                fallback();\n            }\n        }\n\n        1 => one(),\n\n        _ => two(),\n    }\n}\n";

    let expected = source
        .replace("item = 1;\n", "item = 1;\n\n")
        .replace("    },\n\n", "    },\n")
        .replace("one(),\n\n", "one(),\n");

    let issues = inspect(source).unwrap();

    assert_eq!(issues.len(), 3);
    assert_eq!(apply(source, &issues).unwrap(), expected);
    assert!(inspect(&expected).unwrap().is_empty());

    let with_documented_fields = Options {
        documented_fields: true,
        ..Options::default()
    };
    let expected_with_fields = expected.replace("first: u8,\n", "first: u8,\n\n");
    let enabled_issues = spacing::inspect(
        source,
        &syn::parse_file(source).unwrap(),
        &with_documented_fields,
    );

    assert_eq!(enabled_issues.len(), 4);
    assert_eq!(
        apply(source, &enabled_issues).unwrap(),
        expected_with_fields
    );
    assert!(
        spacing::inspect(
            &expected_with_fields,
            &syn::parse_file(&expected_with_fields).unwrap(),
            &with_documented_fields,
        )
        .is_empty()
    );

    let skipped = format!(
        "#[rustfmt::skip]\n{}",
        source.replace("fn run()", "#[rustfmt::skip]\nfn run()")
    );

    assert!(inspect(&skipped).unwrap().is_empty());
}

#[test]
fn separates_visibility_groups_before_attributes_and_comments_with_crlf() {
    let source = "mod outer {\r\n    pub(crate) use crate::api::Public;\r\n    // The helper is shared only inside the parent module.\r\n    #[cfg(test)]\r\n    pub(super) use crate::api::{\r\n        First,\r\n        Second,\r\n    };\r\n    pub(super) use crate::api::Third;\r\n}\r\n";
    let issues = inspect(source).unwrap();
    let fixed = apply(source, &issues).unwrap();

    assert_eq!(issues.len(), 1);
    assert_eq!(issues.values().next().unwrap().rule, "declaration-groups");
    assert_eq!(fixed, source.replace("Public;\r\n", "Public;\r\n\r\n"));
    assert!(inspect(&fixed).unwrap().is_empty());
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
fn compacts_members_while_separating_declaration_groups() {
    let source = "pub use crate::Alpha;\n\npub use crate::Beta;\npub(crate) use crate::Gamma;\npub mod api;\n\npub mod shared;\nmod alpha;\n\nmod beta;\n#[cfg(test)]\npub mod alpha_tests;\n\n#[cfg(test)]\nmod beta_tests;\nuse std::fmt;\n\nuse std::io;\nuse anyhow::Result;\n\nuse serde::Serialize;\nuse crate::Alpha;\n\nuse crate::Beta;\n";
    let expected = "pub use crate::Alpha;\npub use crate::Beta;\n\npub(crate) use crate::Gamma;\n\npub mod api;\npub mod shared;\n\nmod alpha;\nmod beta;\n\n#[cfg(test)]\npub mod alpha_tests;\n#[cfg(test)]\nmod beta_tests;\n\nuse std::fmt;\nuse std::io;\n\nuse anyhow::Result;\nuse serde::Serialize;\n\nuse crate::Alpha;\nuse crate::Beta;\n";

    for (source, expected) in [
        (source.to_owned(), expected.to_owned()),
        (
            format!("mod outer {{\n{source}}}\n"),
            format!("mod outer {{\n{expected}}}\n"),
        ),
    ] {
        let issues = inspect(&source).unwrap();

        assert_eq!(apply(&source, &issues).unwrap(), expected);
        assert!(inspect(&expected).unwrap().is_empty());
    }
}

#[test]
fn compacts_declaration_gaps_without_changing_comments_or_attributes() {
    let source = r#"mod alpha; /* Keep the nested comment.
    /* Nested detail.

    */

*/

// Both modules share the same visibility.

#[cfg(unix)]
mod beta;

use crate::Alpha;

/// The platform-specific type.
#[doc = "First paragraph.

Second paragraph."]
#[cfg(unix)]
use crate::{
    Beta,
    Gamma,
};

use crate::Zeta;
"#;

    let expected = source
        .replace("*/\n\n//", "*/\n//")
        .replace("visibility.\n\n", "visibility.\n")
        .replace("Alpha;\n\n", "Alpha;\n")
        .replace("};\n\n", "};\n");
    let issues = inspect(source).unwrap();

    assert_eq!(issues.len(), 4);
    assert_eq!(apply(source, &issues).unwrap(), expected);
    assert!(inspect(&expected).unwrap().is_empty());
}

#[test]
fn leaves_declaration_spacing_inside_skipped_modules_and_local_blocks_unchanged() {
    for source in [
        "#[rustfmt::skip]\nmod outer {\n    mod alpha;\n\n    mod beta;\n\n    use std::fmt;\n\n    use std::io;\n}\n",
        "fn run() {\n    use std::fmt;\n\n    use std::io;\n}\n",
        "mod alpha {}\n\nmod beta {}\n",
    ] {
        assert!(inspect(source).unwrap().is_empty(), "{source}");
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

#[test]
fn separates_module_documentation_from_code_and_attributes() {
    for (source, expected) in [
        (
            "//! Module details.\n//! More details.\nuse std::fmt;\n",
            "//! Module details.\n//! More details.\n\nuse std::fmt;\n",
        ),
        (
            "//! Module details.\n#![allow(unused)]\nuse std::fmt;\n",
            "//! Module details.\n\n#![allow(unused)]\nuse std::fmt;\n",
        ),
        (
            "mod inner {\r\n    //! Module details.\r\n    /// The entry point.\r\n    fn run() {}\r\n}\r\n",
            "mod inner {\r\n    //! Module details.\r\n\r\n    /// The entry point.\r\n    fn run() {}\r\n}\r\n",
        ),
        (
            "mod inner { //! Module details.\n    use std::fmt;\n}\n",
            "mod inner { //! Module details.\n\n    use std::fmt;\n}\n",
        ),
    ] {
        let issues = inspect(source).unwrap();

        assert_eq!(issues.len(), 1, "{source}");
        assert_eq!(issues.values().next().unwrap().rule, "module-docs");
        assert_eq!(apply(source, &issues).unwrap(), expected);
        assert!(inspect(expected).unwrap().is_empty());
    }

    for source in [
        "//! Documentation only.\n",
        "mod inner {\n    //! Documentation only.\n}\n",
        "/// Function details.\nfn run() {}\n",
        "const TEXT: &str = r#\"//! Literal text.\nuse std::fmt;\"#;\n",
    ] {
        assert!(inspect(source).unwrap().is_empty(), "{source}");
    }
}
