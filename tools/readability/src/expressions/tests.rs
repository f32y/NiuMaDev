use crate::expressions::{self, Issue, Options};

fn inspect(file: &syn::File) -> Vec<Issue> {
    expressions::inspect(
        file,
        &Options {
            fixed_option_returns: true,
        },
    )
}

#[test]
fn rejects_immediate_calls_to_closure_expressions() {
    for expression in [
        "(|| 1)()",
        "(move || value)()",
        "(|value: u8| value + 1)(1)",
        "(((|| 1)))()",
        "(|| -> Result<(), String> { write()?; Ok(()) })()?",
        "(async || 1)().await",
    ] {
        let source = format!("async fn run() {{\n    let result = {expression};\n}}\n");
        let issues = inspect(&syn::parse_file(&source).unwrap());

        assert_eq!(issues.len(), 1, "{source}");
        assert_eq!(issues[0].rule, "immediate-closure-call");
        assert_eq!(issues[0].span.start().line, 2);
    }
}

#[test]
fn rejects_direct_fixed_option_returns() {
    for body in [
        "Some(1)",
        "Some(compute())",
        "None",
        "return Some(1);",
        "return None;",
        "((Some(1)))",
        "Option::Some(1)",
        "Option::<u8>::None",
        "std::option::Option::Some(1)",
        "core::option::Option::None",
        "if ready { return Some(1); } Some(2)",
        "if ready { return None; } None",
        "lookup()?; None",
    ] {
        let source = format!("fn value() -> Option<u8> {{ {body} }}");
        let issues = inspect(&syn::parse_file(&source).unwrap());

        assert_eq!(issues.len(), 1, "{source}");
        assert_eq!(issues[0].rule, "fixed-option-return");
    }
}

#[test]
fn preserves_option_returns_with_propagation_or_unknown_variants() {
    for body in [
        "Some(home_dir()?.join(\".claude\").join(\"projects\"))",
        "let value = lookup()?; Some(value)",
        "if ready { return None; } Some(1)",
        "if ready { return Some(1); } None",
        "if ready { return lookup(); } Some(1)",
        "Some({ if ready { return None; } 1 })",
        "let inner: Option<u8> = try { if ready { return None; } 1 }; Some(1)",
        "lookup()",
        "lookup().map(|value| value + 1)",
        "if ready { Some(1) } else { None }",
        "may_return!(); Some(1)",
        "Some(generate_value!())",
    ] {
        let source = format!("fn value() -> Option<u8> {{ {body} }}");

        assert!(
            inspect(&syn::parse_file(&source).unwrap()).is_empty(),
            "{source}"
        );
    }
}
