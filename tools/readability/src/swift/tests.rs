use std::collections::BTreeMap;

use crate::blank_lines::{BlankLineEdit, Issue};
use crate::swift::{apply, inspect};
use crate::{Inspection, Options};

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
