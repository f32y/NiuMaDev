use std::path::Path;

use crate::declarations::{Issue, inspect as inspect_file};

fn inspect(source: &str) -> Vec<Issue> {
    inspect_file(
        Path::new("crates/demo/src/lib.rs"),
        &syn::parse_file(source).unwrap(),
    )
}

#[test]
fn orders_import_sources_within_each_visibility_group() {
    let mut header = String::new();

    for visibility in ["pub ", "pub(crate) ", "pub(super) ", ""] {
        for import in [
            "::core::mem",
            "std::fmt",
            "{alloc::vec::Vec, std::io}",
            "r#serde as serialization",
            "{anyhow::Result, {serde::Serialize}}",
            "crate::api::{self, Public}",
        ] {
            header.push_str(&format!("{visibility}use {import};\n\n"));
        }
    }

    for source in [header.clone(), format!("mod inner {{\n{header}}}\n")] {
        assert!(inspect(&source).is_empty(), "{source}");
    }
}

#[test]
fn checks_alphabetical_order_within_each_visibility_and_source_group() {
    for visibility in ["pub ", "pub(crate) ", "pub(super) ", ""] {
        for (earlier, later) in [
            ("std::fmt", "std::io"),
            ("anyhow::Result", "serde::Serialize"),
            ("crate::alpha::Value", "crate::zeta::Value"),
        ] {
            let ordered = format!("{visibility}use {earlier};\n\n{visibility}use {later};\n");

            let reversed = format!(
                "{visibility}use {later};\n\n// Available on Unix systems.\n#[cfg(unix)]\n{visibility}use {earlier};\n"
            );

            assert!(inspect(&ordered).is_empty());

            let issues = inspect(&reversed);

            assert_eq!(issues.len(), 1, "{reversed}");
            assert_eq!(issues[0].rule, "import-alphabetical");
            assert_eq!(issues[0].span.start().line, 4);
            assert_eq!(issues[0].related.start().line, 1);
        }
    }

    let source = "pub use crate::zeta::Value;\n\npub(crate) use crate::alpha::Value;\n\nuse std::fmt;\n\nuse anyhow::Result;\n\nuse crate::alpha::Value;\n";

    assert!(inspect(source).is_empty());
}

#[test]
fn checks_nested_import_lists_and_keeps_the_earlier_out_of_order_path() {
    let source =
        "use crate::api::{\n    Zebra,\n    Alpha,\n    Beta,\n    nested::{Zulu, Alpha},\n};\n";

    let issues = inspect(source);

    assert_eq!(issues.len(), 3);
    assert!(
        issues
            .iter()
            .all(|issue| issue.rule == "import-alphabetical")
    );
    assert_eq!(issues[0].span.start().line, 3);
    assert_eq!(issues[0].related.start().line, 2);
    assert_eq!(issues[1].span.start().line, 4);
    assert_eq!(issues[1].related.start().line, 2);
    assert_eq!(issues[2].span.start().line, 5);

    let source = "use crate::zeta::Value;\nuse crate::alpha::Value;\nuse crate::beta::Value;\n";
    let issues = inspect(source);

    assert_eq!(issues.len(), 2);
    assert!(issues.iter().all(|issue| issue.related.start().line == 1));
}
