use std::collections::BTreeSet;

use tree_sitter::Node;

use crate::blank_lines::{BlankLines, Issues};
use crate::paragraph::{
    HEAVY_STATEMENT_LINES, SHORT_BLOCK_LINES, StmtInfo, StmtRole, plan_dense_breaks,
};
use crate::spacing::Options;
use crate::swift::declarations::import_group;
use crate::swift::{comment, end, multiline, position, text};

const LIGHT_FLOW_MAX_LINES: usize = 4;

/// A statement or declaration in a body, with whether a comment starts on a
/// line between it and the previous entry.
#[derive(Clone, Copy)]
struct Entry<'tree> {
    node: Node<'tree>,
    commented: bool,
}

struct Spacing<'a> {
    blank_lines: BlankLines<'a>,
    source: &'a str,
    options: &'a Options,
}

impl Spacing<'_> {
    fn visit(&mut self, node: Node) {
        match node.kind() {
            "statements" => self.statements(node),
            "source_file" => self.members(node, "items"),
            "class_body" | "enum_class_body" | "protocol_body" => self.members(node, "members"),
            "switch_statement" => self.switch_entries(node),
            _ => {}
        }

        let mut cursor = node.walk();

        for child in node.named_children(&mut cursor) {
            if !skips_formatting(child, self.source) {
                self.visit(child);
            }
        }
    }

    fn separate(&mut self, previous: Node, next: Node, rule: &'static str) {
        let end = position(&self.blank_lines.lines, end(previous));
        let start = position(&self.blank_lines.lines, next.start_position());

        self.blank_lines.separate(end, start, rule);
    }

    fn compact(&mut self, previous: Node, next: Node, rule: &'static str) {
        let end = position(&self.blank_lines.lines, end(previous));
        let start = position(&self.blank_lines.lines, next.start_position());

        self.blank_lines.compact(end, start, rule);
    }

    fn statements(&mut self, node: Node) {
        let runs = statement_runs(node);

        for run in runs {
            if run.len() < 2 {
                continue;
            }

            let infos: Vec<_> = run
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    analyze_swift_stmt(
                        entry.node,
                        self.source,
                        &self.blank_lines.lines,
                        index > 0 && entry.commented,
                    )
                })
                .collect();
            let body_lines: usize = infos.iter().map(|info| info.lines).sum();
            let mut effective_breaks = vec![false; run.len() - 1];

            for index in 0..run.len() - 1 {
                let a = run[index];
                let b = run[index + 1];

                if has_blank_line_between(&self.blank_lines.lines, a.node, b.node) {
                    effective_breaks[index] = true;
                }

                if let Some(rule) = hard_boundary(
                    a,
                    b,
                    &infos[index],
                    &infos[index + 1],
                    self.source,
                    &self.blank_lines.lines,
                    body_lines,
                ) {
                    self.separate(a.node, b.node, rule);
                    effective_breaks[index] = true;
                }
            }

            if body_lines > SHORT_BLOCK_LINES {
                for index in plan_dense_breaks(&infos, &effective_breaks) {
                    self.separate(run[index].node, run[index + 1].node, "dense-block");
                }
            }
        }
    }

    fn members(&mut self, node: Node, rule: &'static str) {
        for (a, b) in pairs(node) {
            match (a.node.kind(), b.node.kind()) {
                ("import_declaration", "import_declaration") => {
                    if import_group(a.node, self.source) != import_group(b.node, self.source) {
                        self.separate(a.node, b.node, "import-groups");
                    } else {
                        self.compact(a.node, b.node, "import-blank-lines");
                    }
                }
                ("enum_entry", "enum_entry") => {
                    if !self.options.enum_variants {
                        self.compact(a.node, b.node, "enum-variant-blank-lines");
                    } else if a.commented || b.commented || multiline(a.node) || multiline(b.node) {
                        self.separate(a.node, b.node, "enum-variants");
                    }
                }
                _ if property(a.node) && property(b.node) => {
                    if self.options.documented_fields && (a.commented || b.commented) {
                        self.separate(a.node, b.node, "documented-properties");
                    }
                }
                _ => self.separate(a.node, b.node, rule),
            }
        }
    }

    fn switch_entries(&mut self, node: Node) {
        for (a, b) in pairs(node) {
            if a.node.kind() != "switch_entry" || b.node.kind() != "switch_entry" {
                continue;
            }

            if self.options.match_arms {
                if multiline(a.node) || multiline(b.node) {
                    self.separate(a.node, b.node, "match-arms");
                }
            } else if !multiline(a.node) && !multiline(b.node) {
                self.compact(a.node, b.node, "match-arm-blank-lines");
            }
        }
    }
}

/// Lists adjacent entries of a body. Compiler directives such as `#if` end a
/// run because the entries on either side may belong to different builds.
/// Nodes the parser could not recognize also end a run, since their extent
/// and kind are guesses.
fn pairs(node: Node) -> Vec<(Entry, Entry)> {
    let mut pairs = Vec::new();

    if node.is_error() {
        return pairs;
    }

    let mut previous: Option<Entry> = None;
    let mut last_row = None;
    let mut commented = false;
    let mut cursor = node.walk();

    for child in node.named_children(&mut cursor) {
        if comment(child) {
            commented |= last_row.is_none_or(|row| child.start_position().row > row);

            continue;
        }

        let entry = Entry {
            node: child,
            commented,
        };

        if child.kind() == "directive" || child.has_error() {
            previous = None;
        } else {
            if let Some(previous) = previous {
                pairs.push((previous, entry));
            }

            previous = Some(entry);
        }

        last_row = Some(end(child).row);
        commented = false;
    }

    pairs
}

/// Single-line stored and protocol properties may stay together, as struct
/// fields do. A property with a multiline initializer or accessor body reads
/// as a separate step and needs blank lines like a method.
fn property(node: Node) -> bool {
    matches!(
        node.kind(),
        "property_declaration" | "protocol_property_declaration"
    ) && !multiline(node)
}

fn skips_formatting(node: Node, source: &str) -> bool {
    node.prev_named_sibling().is_some_and(|previous| {
        comment(previous) && {
            let text = text(previous, source).trim_end();

            text == "// swift-format-ignore" || text.starts_with("// swift-format-ignore:")
        }
    })
}

fn unwrapped(node: Node) -> Node {
    match node.kind() {
        "try_expression" | "await_expression" => {
            node.child_by_field_name("expr").map_or(node, unwrapped)
        }
        _ => node,
    }
}

fn callee(node: Node) -> Option<Node> {
    (node.kind() == "call_expression")
        .then(|| node.named_child(0))
        .flatten()
}

fn flow(node: Node, source: &str) -> bool {
    let node = unwrapped(node);

    match node.kind() {
        "if_statement"
        | "guard_statement"
        | "switch_statement"
        | "for_statement"
        | "while_statement"
        | "repeat_while_statement"
        | "do_statement" => true,
        // The grammar parses `defer { ... }` as a call with a trailing closure.
        "call_expression" => callee(node).is_some_and(|callee| text(callee, source) == "defer"),
        "property_declaration" => node
            .child_by_field_name("value")
            .is_some_and(|value| flow(value, source)),
        _ => false,
    }
}

/// Groups contiguous valid statement entries in a `statements` block, splitting
/// at compiler directives (`#if`) or syntax error nodes so pairs never cross them.
fn statement_runs(node: Node) -> Vec<Vec<Entry>> {
    let mut runs = Vec::new();

    if node.is_error() {
        return runs;
    }

    let mut current = Vec::new();
    let mut last_row = None;
    let mut commented = false;
    let mut cursor = node.walk();

    for child in node.named_children(&mut cursor) {
        if comment(child) {
            commented |= last_row.is_none_or(|row| child.start_position().row > row);

            continue;
        }

        if child.kind() == "directive" || child.has_error() {
            if !current.is_empty() {
                runs.push(std::mem::take(&mut current));
            }
        } else {
            current.push(Entry {
                node: child,
                commented,
            });
        }

        last_row = Some(end(child).row);
        commented = false;
    }

    if !current.is_empty() {
        runs.push(current);
    }

    runs
}

fn node_lines(node: Node, source_lines: &[&str]) -> usize {
    let start = node.start_position().row;
    let stop = (end(node).row + 1).min(source_lines.len());

    if start >= stop {
        return 1;
    }

    source_lines[start..stop]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .count()
        .max(1)
}

fn has_blank_line_between(lines: &[&str], a: Node, b: Node) -> bool {
    let start = end(a).row + 1;
    let stop = b.start_position().row;

    if start >= stop || stop > lines.len() {
        return false;
    }

    lines[start..stop].iter().any(|line| line.trim().is_empty())
}

fn is_heavy_flow(node: Node, source: &str, source_lines: &[&str]) -> bool {
    if !multiline(node) || !flow(node, source) {
        return false;
    }

    if node_lines(node, source_lines) >= HEAVY_STATEMENT_LINES {
        return true;
    }

    let inner = unwrapped(node);

    match inner.kind() {
        "switch_statement" => true,
        "if_statement" => has_else_branch(inner, source),
        _ => false,
    }
}

fn has_else_branch(node: Node, source: &str) -> bool {
    let mut cursor = node.walk();

    node.children(&mut cursor)
        .any(|child| !child.is_named() && text(child, source) == "else")
}

fn is_light_groupable_flow(node: Node, source: &str, source_lines: &[&str]) -> bool {
    if guard_clause(node, source) {
        return true;
    }

    let inner = unwrapped(node);

    inner.kind() == "if_statement"
        && node_lines(node, source_lines) <= LIGHT_FLOW_MAX_LINES
        && !has_else_branch(inner, source)
}

fn is_assertion(node: Node, source: &str) -> bool {
    let node = unwrapped(node);

    match node.kind() {
        "call_expression" => callee(node).is_some_and(|callee| {
            let name = text(callee, source);

            callee.kind() == "simple_identifier"
                && ["assert", "precondition", "XCTAssert"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        }),
        "macro_invocation" => node
            .named_child(0)
            .is_some_and(|name| matches!(text(name, source), "expect" | "require")),
        _ => false,
    }
}

fn guard_clause(node: Node, source: &str) -> bool {
    let node = unwrapped(node);

    match node.kind() {
        "guard_statement" => true,
        "if_statement" => {
            if has_else_branch(node, source) {
                return false;
            }

            let mut body_cursor = node.walk();
            let Some(body) = node
                .named_children(&mut body_cursor)
                .find(|child| child.kind() == "statements")
            else {
                return false;
            };

            let mut stmt_cursor = body.walk();
            let stmts: Vec<_> = body
                .named_children(&mut stmt_cursor)
                .filter(|child| !comment(*child))
                .collect();

            !stmts.is_empty()
                && stmts.len() <= 2
                && stmts
                    .last()
                    .is_some_and(|last| last.kind() == "control_transfer_statement")
        }
        _ => false,
    }
}

fn collect_swift_identifiers(node: Node, source: &str, out: &mut BTreeSet<String>) {
    if node.kind() == "simple_identifier" {
        let name = text(node, source);

        if name != "_" {
            out.insert(name.to_owned());
        }

        return;
    }

    if node.kind() == "navigation_expression" {
        // Only collect the base target identifier, not member property/method names.
        if let Some(target) = node.named_child(0) {
            collect_swift_identifiers(target, source, out);
        }

        return;
    }

    let mut cursor = node.walk();

    for child in node.named_children(&mut cursor) {
        collect_swift_identifiers(child, source, out);
    }
}

fn swift_expr_subject(node: Node, source: &str) -> Option<String> {
    let node = unwrapped(node);

    match node.kind() {
        "simple_identifier" => Some(text(node, source).to_owned()),
        "self_expression" => Some("self".to_owned()),
        "navigation_expression" => {
            let target = node.named_child(0)?;
            let suffix = node.named_child(1);
            let base = swift_expr_subject(target, source)?;

            if base == "self"
                && let Some(suffix) = suffix
            {
                let mut cursor = suffix.walk();

                if let Some(member) = suffix
                    .named_children(&mut cursor)
                    .find(|c| c.kind() == "simple_identifier")
                {
                    return Some(format!("self.{}", text(member, source)));
                }
            }

            Some(base)
        }
        "call_expression" => callee(node).and_then(|c| {
            if c.kind() == "navigation_expression" {
                c.named_child(0)
                    .and_then(|target| swift_expr_subject(target, source))
            } else {
                None
            }
        }),
        "assignment" | "directly_assignable_expression" => node
            .named_child(0)
            .and_then(|lhs| swift_expr_subject(lhs, source)),
        _ => None,
    }
}

fn swift_call_name(node: Node, source: &str) -> Option<String> {
    let call = callee(unwrapped(node))?;

    match call.kind() {
        "simple_identifier" => Some(text(call, source).to_owned()),
        "navigation_expression" => {
            let suffix = call.named_child(1)?;
            let mut cursor = suffix.walk();

            suffix
                .named_children(&mut cursor)
                .find(|c| c.kind() == "simple_identifier")
                .map(|c| text(c, source).to_owned())
        }
        _ => None,
    }
}

fn analyze_swift_stmt(
    node: Node,
    source: &str,
    source_lines: &[&str],
    preceded_by_comment: bool,
) -> StmtInfo {
    let lines = node_lines(node, source_lines);
    let mut defs = BTreeSet::new();
    let mut uses = BTreeSet::new();

    if node.kind() == "property_declaration" {
        let mut cursor = node.walk();

        for child in node.named_children(&mut cursor) {
            if child.kind() == "pattern" {
                collect_swift_identifiers(child, source, &mut defs);
            } else if child.kind() != "value_binding_pattern" && child.kind() != "modifiers" {
                collect_swift_identifiers(child, source, &mut uses);
            }
        }
    } else {
        collect_swift_identifiers(node, source, &mut uses);
    }

    let role = if declaration(node) {
        StmtRole::LocalItem
    } else if is_assertion(node, source) {
        StmtRole::Assertion
    } else if flow(node, source) {
        StmtRole::ControlFlow
    } else if node.kind() == "control_transfer_statement" {
        StmtRole::Exit
    } else if node.kind() == "property_declaration" {
        StmtRole::Binding
    } else {
        StmtRole::Action
    };

    let subject = if node.kind() == "property_declaration" && defs.len() == 1 {
        defs.iter().next().cloned()
    } else {
        swift_expr_subject(node, source)
    };

    let is_assignment = node.kind() == "assignment";
    let is_single_line_call = lines == 1 && unwrapped(node).kind() == "call_expression";
    let call_name = if is_single_line_call {
        swift_call_name(node, source)
    } else {
        None
    };

    StmtInfo {
        lines,
        role,
        defs,
        uses,
        subject,
        call_name,
        preceded_by_comment,
        is_light_groupable_flow: is_light_groupable_flow(node, source, source_lines),
        is_guard: guard_clause(node, source),
        is_assignment,
        is_single_line_call,
    }
}

fn declaration(node: Node) -> bool {
    matches!(
        node.kind(),
        "function_declaration"
            | "class_declaration"
            | "protocol_declaration"
            | "typealias_declaration"
    )
}

fn hard_boundary(
    a: Entry,
    b: Entry,
    info_a: &StmtInfo,
    info_b: &StmtInfo,
    source: &str,
    source_lines: &[&str],
    body_lines: usize,
) -> Option<&'static str> {
    if declaration(a.node) || declaration(b.node) {
        return Some("local-items");
    }

    if info_b.preceded_by_comment {
        let same_assertions =
            info_a.role == StmtRole::Assertion && info_b.role == StmtRole::Assertion;
        let same_single_line_bindings = info_a.role == StmtRole::Binding
            && info_b.role == StmtRole::Binding
            && info_a.lines == 1
            && info_b.lines == 1;
        let same_single_line_subject =
            info_a.lines == 1 && info_b.lines == 1 && info_a.shares_subject(info_b);

        if !same_assertions
            && !same_single_line_bindings
            && !same_single_line_subject
            && body_lines > SHORT_BLOCK_LINES
        {
            return Some("comment-section");
        }
    }

    if (info_a.is_guard && info_b.is_guard)
        || (info_a.is_light_groupable_flow && info_b.is_light_groupable_flow)
    {
        return None;
    }

    let a_flow = multiline(a.node) && flow(a.node, source);
    let b_flow = multiline(b.node) && flow(b.node, source);

    if (a_flow || b_flow)
        && (body_lines > SHORT_BLOCK_LINES
            || is_heavy_flow(a.node, source, source_lines)
            || is_heavy_flow(b.node, source, source_lines))
    {
        return Some("control-flow");
    }

    if body_lines <= SHORT_BLOCK_LINES {
        return None;
    }

    let a_heavy = !flow(a.node, source) && info_a.lines >= HEAVY_STATEMENT_LINES;
    let b_heavy = !flow(b.node, source) && info_b.lines >= HEAVY_STATEMENT_LINES;

    if a_heavy || b_heavy {
        let same_assertions =
            info_a.role == StmtRole::Assertion && info_b.role == StmtRole::Assertion;
        let tight_consumer = a_heavy && !b_heavy && info_a.feeds_into(info_b) && info_b.lines <= 2;

        if !same_assertions && !tight_consumer {
            return Some("heavy-statement");
        }
    }

    if info_b.role == StmtRole::Exit {
        let tight_return = info_a.feeds_into(info_b) && info_a.lines <= 2;

        if !tight_return {
            return Some("result");
        }
    }

    None
}

pub(super) fn inspect(source: &str, root: Node, options: &Options) -> Issues {
    let mut spacing = Spacing {
        blank_lines: BlankLines::new(source),
        source,
        options,
    };

    spacing.visit(root);

    spacing.blank_lines.issues
}
