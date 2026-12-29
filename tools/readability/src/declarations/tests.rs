use std::path::Path;

use crate::declarations::{Issue, inspect as inspect_file};

fn inspect(source: &str) -> Vec<Issue> {
    inspect_at("crates/demo/src/lib.rs", source)
}

fn inspect_at(path: &str, source: &str) -> Vec<Issue> {
    inspect_file(Path::new(path), &syn::parse_file(source).unwrap())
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
