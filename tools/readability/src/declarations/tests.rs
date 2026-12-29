use std::path::Path;

use crate::declarations::{Issue, inspect as inspect_file};

fn inspect(source: &str) -> Vec<Issue> {
    inspect_at("crates/demo/src/lib.rs", source)
}

fn inspect_at(path: &str, source: &str) -> Vec<Issue> {
    inspect_file(Path::new(path), &syn::parse_file(source).unwrap())
}

const GROUPS: [&str; 9] = [
    "pub use crate::api::Public;",
    "pub(crate) use crate::api::Internal;",
    "pub(super) use crate::api::Parent;",
    "pub mod api;",
    "pub(crate) mod shared;",
    "pub(super) mod sibling;",
    "mod private;",
    "#[cfg(test)]\nmod tests;",
    "use std::fmt;",
];

#[test]
fn accepts_ordered_headers_with_attributes_and_nested_modules() {
    let source = format!(
        "//! Library entry points.\n#![allow(unused)]\n\n{}\n\nfn run() {{}}\n",
        GROUPS.join("\n\n")
    );

    assert!(inspect(&source).is_empty());

    let source = "#[cfg(test)]\nmod tests {\n    pub use crate::api::{\n        First,\n        Second,\n    };\n\n    pub(crate) use crate::api::Internal;\n\n    pub(super) use crate::api::Parent;\n\n    pub mod public;\n\n    pub(crate) mod shared;\n\n    pub(super) mod sibling;\n\n    mod private;\n\n    use std::fmt;\n\n    fn run() {}\n}\n";

    assert!(inspect(source).is_empty());
}

#[test]
fn rejects_declarations_after_other_items_in_each_module() {
    for body in [
        "fn run() {}",
        "const N: u8 = 0;",
        "static N: u8 = 0;",
        "struct Value;",
        "enum Value {}",
        "type Value = u8;",
        "impl Value {}",
        "trait Value {}",
        "extern crate demo;",
        "initialize!();",
        "macro_rules! generated { () => {} }",
    ] {
        for declaration in GROUPS {
            let source = format!("{body}\n\n{declaration}\n");
            let issues = inspect(&source);

            assert_eq!(issues.len(), 1, "{source}");
            assert_eq!(issues[0].rule, "header", "{source}");
        }
    }

    let source = "mod outer { mod inner { fn run() {} use std::fmt; } }";
    let issues = inspect(source);

    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].rule, "header");
}

#[test]
fn checks_visibility_on_all_declaration_kinds_and_in_nested_bodies() {
    for declaration in [
        "$vis mod inner;",
        "$vis mod tests {}",
        "$vis use std::fmt;",
        "$vis extern crate demo;",
        "$vis fn run() {}",
        "$vis struct Value;",
        "$vis enum Value { Empty }",
        "$vis union Value { byte: u8 }",
        "$vis type Value = u8;",
        "$vis trait Run {}",
        "$vis trait Run = Send;",
        "$vis const N: u8 = 0;",
        "$vis static N: u8 = 0;",
        "struct Value { $vis field: u8 }",
        "struct Value($vis u8);",
        "union Value { $vis field: u8 }",
        "impl Value { $vis fn run(&self) {} }",
        "impl Value { $vis const N: u8 = 0; }",
        "impl Value { $vis type Output = u8; }",
        "unsafe extern \"C\" { $vis fn run(); }",
        "unsafe extern \"C\" { $vis static N: u8; }",
        "unsafe extern \"C\" { $vis type Opaque; }",
        "mod outer { $vis fn run() {} }",
        "fn run() { $vis use std::fmt; }",
        "fn run() { $vis mod local {} }",
        "fn run() { $vis struct Local; }",
        "impl Value { fn run() { $vis fn local() {} } }",
        "trait Run { fn run() { $vis type Local = u8; } }",
        "const CALLBACK: fn() = || { $vis struct Local; };",
        "#[rustfmt::skip] fn run() { $vis struct Local; }",
        "#[cfg(any())] $vis struct Disabled;",
    ] {
        for (visibility, rejected) in [
            ("pub(self)", true),
            ("pub(in crate)", true),
            ("pub(in crate::outer)", true),
            ("", false),
            ("pub(super)", false),
            ("pub(crate)", false),
            ("pub", false),
        ] {
            let source = declaration.replace("$vis", visibility);
            let issues = inspect(&source);

            assert_eq!(issues.len(), usize::from(rejected), "{source}");
            assert!(
                issues.iter().all(|issue| issue.rule == "visibility"),
                "{source}"
            );
        }
    }
}

#[test]
fn requires_explicit_test_cfg_on_every_matching_module_name() {
    for name in [
        "tests",
        "parser_tests",
        "test_support_extra",
        "contest",
        "r#test",
    ] {
        for attribute in [
            "",
            "#[cfg(windows)]",
            "#[cfg(not(test))]",
            "#[cfg(all(test, windows))]",
            "#[cfg(any(test, windows))]",
            "#[cfg_attr(test, cfg(test))]",
            "#[test]",
        ] {
            let source = format!("{attribute}\nmod {name};\n");
            let issues = inspect(&source);

            assert_eq!(issues.len(), 1, "{source}");
            assert_eq!(issues[0].rule, "test-module-cfg", "{source}");
        }
    }

    let source = "#[cfg(test)]\nmod tests {\n    mod nested_tests;\n}\n";
    let issues = inspect(source);

    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].rule, "test-module-cfg");
    assert_eq!(issues[0].span.start().line, 3);
}

#[test]
fn rejects_super_imports_and_paths_in_non_test_code_while_allowing_pub_super() {
    for source in [
        "use super::Foo;\n",
        "use super::{Alpha, Beta};\n",
        "use super::*;\n",
        "use super::super::Foo;\n",
        "pub use super::Foo;\n",
        "pub(crate) use super::Foo;\n",
        "pub(super) use super::Foo;\n",
        "use {super::beta, crate::alpha};\n",
        "use super as parent;\n",
        "fn run() {\n    use super::Foo;\n}\n",
        "fn run() {\n    super::foo();\n}\n",
        "fn run() {\n    super::super::foo();\n}\n",
        "fn run(value: super::Arg) {}\n",
        "fn run() -> super::Ret {\n    todo!()\n}\n",
        "fn run() {\n    let value = super::Record { id: 1 };\n}\n",
        "fn run(value: Item) {\n    if let super::Enum::Unit = value {}\n}\n",
        "impl super::Trait for Local {}\n",
        "fn run<T: super::Trait>() {}\n",
        "fn run() {\n    call::<super::Arg>();\n}\n",
        "#[rustfmt::skip]\nmod inner {\n    use super::Foo;\n}\n",
        "#[cfg(not(test))]\nuse super::Foo;\n",
        "#[cfg(any(test, unix))]\nuse super::Foo;\n",
        "mod tests {\n    use super::Foo;\n}\n",
    ] {
        let issues = inspect(source);

        assert_eq!(issues.len(), 1, "{source}");
        assert_eq!(issues[0].rule, "super-path", "{source}");
    }

    let nested = "fn run() {\n    super::call::<super::Arg>();\n}\n";
    let issues = inspect(nested);

    assert_eq!(issues.len(), 2);
    assert!(issues.iter().all(|issue| issue.rule == "super-path"));

    let pub_super_source = "pub(super) use crate::api::Parent;\n\npub(super) mod sibling;\n\npub(super) struct Record {\n    pub(super) field: u8,\n}\n\nimpl Record {\n    pub(super) fn run(&self) {\n        self::helper();\n    }\n}\n\npub(super) fn helper() {}\n";

    assert!(inspect(pub_super_source).is_empty());

    let ignored = "// use super::Comment;\nconst TEXT: &str = \"super::foo()\";\n\nmacro_rules! gen { () => { use super::Foo; } }\n\ngen! { super::foo(); }\n";

    assert!(inspect(ignored).is_empty());
}

#[test]
fn permits_super_imports_and_paths_in_test_contexts_and_test_files() {
    for source in [
        "#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn check() {\n        super::helper();\n    }\n}\n",
        "#[cfg(all(test, unix))]\nmod tests {\n    use super::helper;\n\n    fn check() {\n        super::helper();\n    }\n}\n",
        "#[cfg(any(test, feature = \"test-support\"))]\npub fn fixture() {\n    use super::helper;\n    super::helper();\n}\n",
        "#[test]\nfn check() {\n    use super::helper;\n    super::helper();\n}\n",
        "#[tokio::test]\nasync fn check() {\n    super::helper();\n}\n",
        "#[cfg_attr(unix, test)]\nfn check() {\n    super::helper();\n}\n",
        "#[cfg(test)]\nuse super::helper;\n",
        "fn run() {\n    #[cfg(test)]\n    {\n        use super::helper;\n        super::helper();\n    }\n}\n",
        "impl Value {\n    #[cfg(test)]\n    fn check(&self) {\n        super::helper();\n    }\n}\n",
        "#![cfg(test)]\n\nuse super::helper;\n\nfn check() {\n    super::helper();\n}\n",
    ] {
        assert!(inspect(source).is_empty(), "{source}");
    }

    let test_file_source = "use super::*;\n\nfn check() {\n    super::helper();\n}\n";

    for path in [
        "crates/demo/tests/e2e.rs",
        "crates/demo/src/foo/tests.rs",
        "crates/demo/src/foo/tests/helpers.rs",
        "crates/demo/src/foo/domain_tests.rs",
        "crates/demo/src/foo/parser_test.rs",
        "crates/demo/src/test_support.rs",
        "crates/demo/benches/perf.rs",
    ] {
        assert!(inspect_at(path, test_file_source).is_empty(), "{path}");
    }
}
