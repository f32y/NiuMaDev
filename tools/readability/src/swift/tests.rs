use std::collections::BTreeMap;

use crate::blank_lines::{BlankLineEdit, Issue};
use crate::swift::{apply, inspect};
use crate::{Inspection, Options, spacing};

fn check(source: &str) -> Inspection {
    inspect(source, &Options::default()).unwrap()
}

fn spacing_rules(inspection: &Inspection) -> Vec<(usize, &'static str)> {
    inspection
        .spacing
        .iter()
        .map(|(line, issue)| (line + 1, issue.rule))
        .collect()
}

fn finding_rules(inspection: &Inspection) -> Vec<(usize, &'static str)> {
    inspection
        .findings
        .iter()
        .map(|finding| (finding.start.line, finding.rule))
        .collect()
}

fn fixed(source: &str) -> String {
    apply(source, &check(source).spacing).unwrap()
}

fn assert_fixes(source: &str, expected: &str) {
    assert_eq!(fixed(source), expected);
    assert!(check(expected).spacing.is_empty(), "{expected}");
}

#[test]
fn separates_multiline_control_flow_and_long_block_results() {
    let source = "func read() -> Int {\n    let ready = true\n    if !ready {\n        return 0\n    }\n    step1()\n    step2()\n    step3()\n    return 1\n}\n";

    assert_fixes(
        source,
        "func read() -> Int {\n    let ready = true\n\n    if !ready {\n        return 0\n    }\n\n    step1()\n    step2()\n    step3()\n\n    return 1\n}\n",
    );

    assert_eq!(
        spacing_rules(&check(source)),
        [(3, "control-flow"), (6, "control-flow"), (9, "result")]
    );
}

#[test]
fn removes_blank_lines_only_between_single_line_switch_cases_unless_enabled_otherwise() {
    let source = "func run() {\n    switch value {\n    case 0:\n        first()\n        second()\n\n    case 1: third()\n\n    // The fallback.\n\n    default: fourth()\n    }\n}\n";

    assert_fixes(
        source,
        "func run() {\n    switch value {\n    case 0:\n        first()\n        second()\n\n    case 1: third()\n    // The fallback.\n    default: fourth()\n    }\n}\n",
    );

    let options = Options {
        spacing: spacing::Options {
            match_arms: true,
            ..spacing::Options::default()
        },
        ..Options::default()
    };

    let compact = "func run() {\n    switch value {\n    case 0:\n        first()\n        second()\n    default:\n        third()\n    }\n}\n";
    let inspection = inspect(compact, &options).unwrap();

    assert_eq!(spacing_rules(&inspection), [(6, "match-arms")]);
}

#[test]
fn reports_import_order_position_and_alphabetical_order() {
    let source = "import NiuMaDevCore\n\nimport SwiftUI\nimport Foundation\n@preconcurrency import struct Combine.Published\n\nstruct View {}\n\nimport os\n";

    assert_eq!(
        finding_rules(&check(source)),
        [
            (3, "import-order"),
            (4, "import-order"),
            (5, "import-order"),
            (9, "header"),
            (9, "import-order"),
        ]
    );

    let sorted =
        "import Foundation\nimport SwiftUI\nimport os\nimport Combine\n\nimport NiuMaDevCore\n";

    assert_eq!(finding_rules(&check(sorted)), [(4, "import-alphabetical")]);
}

#[test]
fn rejects_fileprivate_and_open_visibility() {
    let source = "open class Base {\n    fileprivate func tick() {}\n    private(set) var count = 0\n    fileprivate(set) var total = 0\n    public func run() {}\n}\n";

    assert_eq!(
        finding_rules(&check(source)),
        [(1, "visibility"), (2, "visibility"), (4, "visibility")]
    );
}

#[test]
fn splits_dense_swift_block_and_separates_section_comments() {
    let source = r#"func syncSession(id: Int) -> Summary {
    let raw = store.load(id)
    var state = SessionState.parse(raw)
    state.normalize()
    state.recomputeOffsets()
    let hash = state.digest()
    store.save(id, state)
    lastHash = hash
    let summary = Summary.fromState(state)
    metrics.record(summary)
    bus.publish(summary)
    audit.log(summary)
    cache.put(id, summary)
    telemetry.flush()
    return summary
}
"#;
    let inspection = check(source);

    assert!(
        spacing_rules(&inspection)
            .iter()
            .any(|(_, rule)| *rule == "dense-block"),
        "{:?}",
        spacing_rules(&inspection)
    );

    let out = fixed(source);

    assert!(
        out.contains("lastHash = hash\n\n    let summary = Summary.fromState(state)"),
        "{out}"
    );
    assert!(check(&out).spacing.is_empty(), "{out}");

    let commented = r#"func run() {
    let config = loadConfig()
    validate(config)
    // Start background worker.
    let worker = spawnWorker(config)
    worker.start()
    worker.wait()
    worker.stop()
    finish()
}
"#;

    assert_eq!(spacing_rules(&check(commented)), [(4, "comment-section")]);
}

#[test]
fn refuses_edits_that_change_tokens() {
    let source = "let text = \"\"\"\n    first\n    second\n    \"\"\"\n";

    let issues = BTreeMap::from([(
        2,
        Issue {
            rule: "test",
            through_line: 2,
            edit: BlankLineEdit::Insert,
        },
    )]);

    assert!(apply(source, &issues).is_err());
}

#[test]
fn skips_unrecognized_syntax_and_reports_its_position() {
    let source = "func run() async {\n    let broken = @@@\n    let value = 1\n    if value > 0 {\n        consume(value)\n    } else {\n        fallback()\n    }\n}\n\nfunc other() {\n    let value = 1\n    if value > 0 {\n        consume(value)\n    } else {\n        fallback()\n    }\n}\n";
    let inspection = check(source);

    assert!(inspection.unrecognized.is_some());
    assert!(
        spacing_rules(&inspection).contains(&(13, "control-flow")),
        "{:?}",
        spacing_rules(&inspection)
    );
}
