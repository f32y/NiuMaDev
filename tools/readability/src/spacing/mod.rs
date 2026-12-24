#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::error::Error;
use std::iter;

use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use quote::ToTokens;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{AttrStyle, Attribute, Expr, Item, Pat, Stmt};

use crate::blank_lines::{self, BlankLines, Issues};
use crate::declarations::{group, imports};
use crate::paragraph::{
    HEAVY_STATEMENT_LINES, SHORT_BLOCK_LINES, StmtInfo, StmtRole, plan_dense_breaks,
};

const LIGHT_FLOW_MAX_LINES: usize = 4;

#[derive(Default)]
pub(crate) struct Options {
    pub(crate) match_arms: bool,
    pub(crate) enum_variants: bool,
    pub(crate) documented_fields: bool,
}

struct Spacing<'a> {
    blank_lines: BlankLines<'a>,
    block_depth: usize,
    options: &'a Options,
}

impl Spacing<'_> {
    fn module_docs(&mut self, attrs: &[Attribute], items: &[Item]) {
        let mut previous = None;

        for attribute in attrs
            .iter()
            .filter(|attribute| matches!(attribute.style, AttrStyle::Inner(_)))
        {
            let start = attribute.span().start();

            let line_doc = attribute.path().is_ident("doc")
                && self.blank_lines.lines[start.line - 1]
                    .chars()
                    .skip(start.column)
                    .take(3)
                    .eq("//!".chars());

            if line_doc {
                previous = Some(attribute.span());
            } else if let Some(previous) = previous.take() {
                self.separate(previous, attribute.span(), "module-docs");
            }
        }

        if let (Some(previous), Some(next)) = (previous, items.first()) {
            self.separate(previous, next.span(), "module-docs");
        }
    }

    fn separate(&mut self, previous: Span, next: Span, reason: &'static str) {
        self.blank_lines
            .separate(previous.end(), next.start(), reason);
    }

    fn compact(&mut self, previous: Span, next: Span, rule: &'static str) {
        self.blank_lines.compact(previous.end(), next.start(), rule);
    }

    fn items(&mut self, items: &[Item]) {
        for pair in items.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);

            if self.block_depth == 0
                && let (Some(a_group), Some(b_group)) = (group(a), group(b))
            {
                if a_group != b_group {
                    self.separate(a.span(), b.span(), "declaration-groups");
                } else if let (Some(a_source), Some(b_source)) =
                    (imports::group(a), imports::group(b))
                {
                    if a_source != b_source {
                        self.separate(a.span(), b.span(), "import-groups");
                    } else {
                        self.compact(a.span(), b.span(), "import-blank-lines");
                    }
                } else if matches!((a, b), (Item::Mod(_), Item::Mod(_))) {
                    self.compact(a.span(), b.span(), "module-blank-lines");
                }

                continue;
            }

            let grouped = matches!(
                (a, b),
                (Item::Use(_), Item::Use(_)) | (Item::Mod(_), Item::Mod(_))
            ) || matches!(
                (a, b),
                (Item::Const(_), Item::Const(_)) | (Item::Static(_), Item::Static(_))
            ) && a.span().start().line == a.span().end().line
                && b.span().start().line == b.span().end().line;

            if b.span().start().line <= a.span().end().line {
                continue;
            }

            let comment_between = self.blank_lines.lines
                [a.span().end().line..b.span().start().line.saturating_sub(1)]
                .iter()
                .any(|line| line.trim_start().starts_with("//"));

            if !grouped || comment_between && !matches!((a, b), (Item::Use(_), Item::Use(_))) {
                self.separate(a.span(), b.span(), "items");
            }
        }
    }
}

fn documented(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("doc"))
}

fn unwrapped(expr: &Expr) -> &Expr {
    match expr {
        Expr::Try(x) => unwrapped(&x.expr),
        Expr::Await(x) => unwrapped(&x.base),
        Expr::Paren(x) => unwrapped(&x.expr),
        Expr::Group(x) => unwrapped(&x.expr),
        _ => expr,
    }
}

fn flow(expr: &Expr) -> bool {
    matches!(
        unwrapped(expr),
        Expr::If(_)
            | Expr::Match(_)
            | Expr::ForLoop(_)
            | Expr::While(_)
            | Expr::Loop(_)
            | Expr::Block(_)
            | Expr::Unsafe(_)
    )
}

fn span_nonblank_lines(lines: &[&str], span: Span) -> usize {
    let start = span.start().line.saturating_sub(1);
    let end = span.end().line.min(lines.len());

    if start >= end {
        return 1;
    }

    lines[start..end]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .count()
        .max(1)
}

fn stmt_lines(stmt: &Stmt, lines: &[&str]) -> usize {
    span_nonblank_lines(lines, stmt.span())
}

fn multiline(stmt: &Stmt) -> bool {
    stmt.span().end().line > stmt.span().start().line
}

fn stmt_flow(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Expr(expr, _) => flow(expr),
        Stmt::Local(x) => x
            .init
            .as_ref()
            .is_some_and(|init| init.diverge.is_some() || flow(&init.expr)),
        _ => false,
    }
}

fn is_heavy_flow(stmt: &Stmt, lines: &[&str]) -> bool {
    if !multiline(stmt) || !stmt_flow(stmt) {
        return false;
    }

    if stmt_lines(stmt, lines) >= HEAVY_STATEMENT_LINES {
        return true;
    }

    match stmt {
        Stmt::Expr(expr, _) => matches!(
            unwrapped(expr),
            Expr::Match(_)
                | Expr::If(syn::ExprIf {
                    else_branch: Some(_),
                    ..
                })
        ),
        Stmt::Local(local) => local.init.as_ref().is_some_and(|init| {
            matches!(
                unwrapped(&init.expr),
                Expr::Match(_)
                    | Expr::If(syn::ExprIf {
                        else_branch: Some(_),
                        ..
                    })
            )
        }),
        _ => false,
    }
}

fn is_light_groupable_flow(stmt: &Stmt, lines: &[&str]) -> bool {
    if guard_clause(stmt) {
        return true;
    }

    stmt_lines(stmt, lines) <= LIGHT_FLOW_MAX_LINES
        && matches!(
            stmt,
            Stmt::Expr(expr, _)
                if matches!(
                    unwrapped(expr),
                    Expr::If(syn::ExprIf { else_branch: None, .. })
                )
        )
}

fn is_assertion(stmt: &Stmt) -> bool {
    let name = match stmt {
        Stmt::Macro(x) => x.mac.path.segments.last().map(|s| s.ident.to_string()),
        Stmt::Expr(expr, _) => match unwrapped(expr) {
            Expr::Macro(x) => x.mac.path.segments.last().map(|s| s.ident.to_string()),
            _ => None,
        },
        _ => None,
    };

    name.is_some_and(|name| name.starts_with("assert") || name.starts_with("debug_assert"))
}

fn is_control_exit(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Expr(expr, _)
            if matches!(
                unwrapped(expr),
                Expr::Return(_) | Expr::Break(_) | Expr::Continue(_)
            )
    )
}

fn is_exit(stmt: &Stmt, last: bool) -> bool {
    match stmt {
        Stmt::Expr(expr, semi) => {
            matches!(
                unwrapped(expr),
                Expr::Return(_) | Expr::Break(_) | Expr::Continue(_)
            ) || (last && semi.is_none() && !is_assertion(stmt))
        }
        _ => false,
    }
}

fn guard_clause(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Local(local) => local
            .init
            .as_ref()
            .is_some_and(|init| init.diverge.is_some()),
        Stmt::Expr(expr, _) => match unwrapped(expr) {
            Expr::If(if_expr) => {
                if_expr.else_branch.is_none()
                    && !if_expr.then_branch.stmts.is_empty()
                    && if_expr.then_branch.stmts.len() <= 2
                    && if_expr
                        .then_branch
                        .stmts
                        .last()
                        .is_some_and(is_control_exit)
            }
            _ => false,
        },
        _ => false,
    }
}

fn collect_pat_defs(pat: &Pat, defs: &mut BTreeSet<String>) {
    match pat {
        Pat::Ident(ident) => {
            let name = ident.ident.to_string();

            if name != "_" {
                defs.insert(name);
            }

            if let Some((_, subpat)) = &ident.subpat {
                collect_pat_defs(subpat, defs);
            }
        }
        Pat::Or(pat) => {
            for case in &pat.cases {
                collect_pat_defs(case, defs);
            }
        }
        Pat::Paren(pat) => collect_pat_defs(&pat.pat, defs),
        Pat::Reference(pat) => collect_pat_defs(&pat.pat, defs),
        Pat::Slice(pat) => {
            for elem in &pat.elems {
                collect_pat_defs(elem, defs);
            }
        }
        Pat::Struct(pat) => {
            for field in &pat.fields {
                collect_pat_defs(&field.pat, defs);
            }
        }
        Pat::Tuple(pat) => {
            for elem in &pat.elems {
                collect_pat_defs(elem, defs);
            }
        }
        Pat::TupleStruct(pat) => {
            for elem in &pat.elems {
                collect_pat_defs(elem, defs);
            }
        }
        Pat::Type(pat) => collect_pat_defs(&pat.pat, defs),
        _ => {}
    }
}

struct UseCollector {
    uses: BTreeSet<String>,
}

impl UseCollector {
    fn collect_macro_tokens(&mut self, tokens: TokenStream) {
        let items: Vec<_> = tokens.into_iter().collect();

        for (index, token) in items.iter().enumerate() {
            match token {
                TokenTree::Ident(ident) => {
                    let preceded_by_dot_or_colon = index > 0
                        && matches!(
                            &items[index - 1],
                            TokenTree::Punct(p) if p.as_char() == '.' || p.as_char() == ':'
                        );

                    if !preceded_by_dot_or_colon {
                        self.uses.insert(ident.to_string());
                    }
                }
                TokenTree::Group(group) => self.collect_macro_tokens(group.stream()),
                _ => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for UseCollector {
    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        if node.qself.is_none()
            && let Some(first) = node.path.segments.first()
        {
            self.uses.insert(first.ident.to_string());
        }

        visit::visit_expr_path(self, node);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.collect_macro_tokens(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }
}

fn expr_subject(expr: &Expr) -> Option<String> {
    match unwrapped(expr) {
        Expr::Reference(r) => expr_subject(&r.expr),
        Expr::Unary(u) => expr_subject(&u.expr),
        Expr::Field(field) => {
            if let Some(base) = expr_subject(&field.base)
                && base == "self"
                && let syn::Member::Named(ident) = &field.member
            {
                return Some(format!("self.{ident}"));
            }

            expr_subject(&field.base)
        }
        Expr::Index(index) => expr_subject(&index.expr),
        Expr::Path(path) if path.qself.is_none() && path.path.segments.len() == 1 => {
            Some(path.path.segments[0].ident.to_string())
        }
        Expr::MethodCall(call) => expr_subject(&call.receiver),
        Expr::Assign(assign) => expr_subject(&assign.left),
        Expr::Binary(binary)
            if matches!(
                binary.op,
                syn::BinOp::AddAssign(_)
                    | syn::BinOp::SubAssign(_)
                    | syn::BinOp::MulAssign(_)
                    | syn::BinOp::DivAssign(_)
                    | syn::BinOp::RemAssign(_)
                    | syn::BinOp::BitXorAssign(_)
                    | syn::BinOp::BitAndAssign(_)
                    | syn::BinOp::BitOrAssign(_)
                    | syn::BinOp::ShlAssign(_)
                    | syn::BinOp::ShrAssign(_)
            ) =>
        {
            expr_subject(&binary.left)
        }
        Expr::Call(call) => call.args.first().and_then(expr_subject),
        _ => None,
    }
}

fn is_assignment_expr(expr: &Expr) -> bool {
    matches!(
        unwrapped(expr),
        Expr::Assign(_)
            | Expr::Binary(syn::ExprBinary {
                op: syn::BinOp::AddAssign(_)
                    | syn::BinOp::SubAssign(_)
                    | syn::BinOp::MulAssign(_)
                    | syn::BinOp::DivAssign(_)
                    | syn::BinOp::RemAssign(_)
                    | syn::BinOp::BitXorAssign(_)
                    | syn::BinOp::BitAndAssign(_)
                    | syn::BinOp::BitOrAssign(_)
                    | syn::BinOp::ShlAssign(_)
                    | syn::BinOp::ShrAssign(_),
                ..
            })
    )
}

fn expr_call_name(expr: &Expr) -> Option<String> {
    match unwrapped(expr) {
        Expr::MethodCall(call) => Some(call.method.to_string()),
        Expr::Call(call) => match unwrapped(&call.func) {
            Expr::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
            _ => None,
        },
        _ => None,
    }
}

fn analyze_stmt(
    stmt: &Stmt,
    last: bool,
    preceded_by_comment: bool,
    source_lines: &[&str],
) -> StmtInfo {
    let lines = stmt_lines(stmt, source_lines);
    let mut defs = BTreeSet::new();
    let mut collector = UseCollector {
        uses: BTreeSet::new(),
    };

    match stmt {
        Stmt::Local(local) => {
            collect_pat_defs(&local.pat, &mut defs);

            if let Some(init) = &local.init {
                collector.visit_expr(&init.expr);

                if let Some((_, diverge)) = &init.diverge {
                    collector.visit_expr(diverge);
                }
            }
        }
        Stmt::Expr(expr, _) => collector.visit_expr(expr),
        Stmt::Macro(mac) => collector.visit_macro(&mac.mac),
        Stmt::Item(_) => {}
    }

    let is_discard_binding = matches!(stmt, Stmt::Local(_)) && defs.is_empty();

    let role = if matches!(stmt, Stmt::Item(_)) {
        StmtRole::LocalItem
    } else if is_assertion(stmt) {
        StmtRole::Assertion
    } else if stmt_flow(stmt) {
        StmtRole::ControlFlow
    } else if is_exit(stmt, last) {
        StmtRole::Exit
    } else if matches!(stmt, Stmt::Local(_)) && !is_discard_binding {
        StmtRole::Binding
    } else {
        StmtRole::Action
    };

    let subject = match stmt {
        Stmt::Local(_) if defs.len() == 1 => defs.iter().next().cloned(),
        Stmt::Local(local) if is_discard_binding => local
            .init
            .as_ref()
            .and_then(|init| expr_subject(&init.expr)),
        Stmt::Expr(expr, _) => expr_subject(expr),
        _ => None,
    };

    let is_assignment = matches!(stmt, Stmt::Expr(expr, _) if is_assignment_expr(expr));
    let call_expr = match stmt {
        Stmt::Expr(expr, _) => Some(expr),
        Stmt::Local(local) if is_discard_binding => {
            local.init.as_ref().map(|init| init.expr.as_ref())
        }
        _ => None,
    };
    let is_single_line_call = lines == 1
        && call_expr
            .is_some_and(|expr| matches!(unwrapped(expr), Expr::Call(_) | Expr::MethodCall(_)));
    let call_name = if is_single_line_call {
        call_expr.and_then(expr_call_name)
    } else {
        None
    };

    StmtInfo {
        lines,
        role,
        defs,
        uses: collector.uses,
        subject,
        call_name,
        preceded_by_comment,
        is_light_groupable_flow: is_light_groupable_flow(stmt, source_lines),
        is_guard: guard_clause(stmt),
        is_assignment,
        is_single_line_call,
    }
}

fn has_standalone_comment_between(lines: &[&str], previous: Span, next: Span) -> bool {
    let start = previous.end().line;
    let end = next.start().line.saturating_sub(1);

    if start >= end || end > lines.len() {
        return false;
    }

    lines[start..end]
        .iter()
        .any(|line| line.trim_start().starts_with("//"))
}

fn has_blank_line_between(lines: &[&str], previous: Span, next: Span) -> bool {
    let start = previous.end().line;
    let end = next.start().line.saturating_sub(1);

    if start >= end || end > lines.len() {
        return false;
    }

    lines[start..end].iter().any(|line| line.trim().is_empty())
}

fn hard_boundary(
    a: &Stmt,
    b: &Stmt,
    info_a: &StmtInfo,
    info_b: &StmtInfo,
    source_lines: &[&str],
    body_lines: usize,
) -> Option<&'static str> {
    if let (Stmt::Item(a), Stmt::Item(b)) = (a, b) {
        if matches!(
            (a, b),
            (Item::Use(_), Item::Use(_)) | (Item::Mod(_), Item::Mod(_))
        ) {
            return None;
        }

        if matches!((a, b), (Item::Const(_), Item::Const(_)))
            && a.span().start().line == a.span().end().line
            && b.span().start().line == b.span().end().line
        {
            return None;
        }
    }

    if matches!(a, Stmt::Item(_)) || matches!(b, Stmt::Item(_)) {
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

    let a_flow = multiline(a) && stmt_flow(a);
    let b_flow = multiline(b) && stmt_flow(b);

    if (a_flow || b_flow)
        && (body_lines > SHORT_BLOCK_LINES
            || is_heavy_flow(a, source_lines)
            || is_heavy_flow(b, source_lines))
    {
        return Some("control-flow");
    }

    if body_lines <= SHORT_BLOCK_LINES {
        return None;
    }

    let a_heavy = !stmt_flow(a) && info_a.lines >= HEAVY_STATEMENT_LINES;
    let b_heavy = !stmt_flow(b) && info_b.lines >= HEAVY_STATEMENT_LINES;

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

impl<'ast> Visit<'ast> for Spacing<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        let attrs = match item {
            Item::Const(item) => &item.attrs,
            Item::Enum(item) => &item.attrs,
            Item::ExternCrate(item) => &item.attrs,
            Item::Fn(item) => &item.attrs,
            Item::ForeignMod(item) => &item.attrs,
            Item::Impl(item) => &item.attrs,
            Item::Macro(item) => &item.attrs,
            Item::Mod(item) => &item.attrs,
            Item::Static(item) => &item.attrs,
            Item::Struct(item) => &item.attrs,
            Item::Trait(item) => &item.attrs,
            Item::TraitAlias(item) => &item.attrs,
            Item::Type(item) => &item.attrs,
            Item::Union(item) => &item.attrs,
            Item::Use(item) => &item.attrs,
            _ => &[][..],
        };

        if skips_formatting(attrs) {
            return;
        }

        visit::visit_item(self, item);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !skips_formatting(&item.attrs) {
            visit::visit_impl_item_fn(self, item);
        }
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if !skips_formatting(&item.attrs) {
            visit::visit_trait_item_fn(self, item);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = mac
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default();

        if name == "select" {
            let tokens: Vec<_> = mac.tokens.clone().into_iter().collect();
            let mut previous: Option<Span> = None;
            let mut start = 0;

            for (index, token) in tokens.iter().enumerate() {
                if matches!(token, TokenTree::Punct(p) if p.as_char() == ';') {
                    start = index + 1;
                }

                if let TokenTree::Group(group) = token {
                    let arrow = index >= 2
                        && matches!(&tokens[index - 2], TokenTree::Punct(p) if p.as_char() == '=')
                        && matches!(&tokens[index - 1], TokenTree::Punct(p) if p.as_char() == '>');

                    if arrow && group.delimiter() == Delimiter::Brace {
                        while matches!(tokens.get(start), Some(TokenTree::Punct(p)) if p.as_char() == ',')
                        {
                            start += 1;
                        }

                        if let Some(previous) = previous {
                            self.separate(previous, tokens[start].span(), "async-branches");
                        }

                        if let Ok(block) =
                            syn::parse2::<syn::Block>(iter::once(token.clone()).collect())
                        {
                            self.visit_block(&block);
                        }

                        previous = Some(group.span());
                        start = index + 1;
                    }
                }
            }
        } else if name == "bitflags" {
            for token in mac.tokens.clone() {
                if let TokenTree::Group(group) = token
                    && group.delimiter() == Delimiter::Brace
                {
                    let tokens: Vec<_> = group.stream().into_iter().collect();
                    let mut start = 0;
                    let mut previous: Option<Span> = None;

                    for (index, token) in tokens.iter().enumerate() {
                        if matches!(token, TokenTree::Punct(p) if p.as_char() == ';') {
                            let span = tokens[start]
                                .span()
                                .join(token.span())
                                .unwrap_or(tokens[start].span());

                            if let Some(previous) = previous {
                                let has_comment = span.start().line > previous.end().line
                                    && self.blank_lines.lines
                                        [previous.end().line..span.start().line - 1]
                                        .iter()
                                        .any(|line| line.trim_start().starts_with("//"));

                                if has_comment
                                    || previous.start().line != previous.end().line
                                    || span.start().line != span.end().line
                                {
                                    self.separate(previous, span, "flag-constants");
                                }
                            }

                            previous = Some(span);
                            start = index + 1;
                        }
                    }
                }
            }
        }

        visit::visit_macro(self, mac);
    }

    fn visit_file(&mut self, file: &'ast syn::File) {
        self.module_docs(&file.attrs, &file.items);
        self.items(&file.items);
        visit::visit_file(self, file);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if let Some((_, items)) = &item.content {
            self.module_docs(&item.attrs, items);
            self.items(items);
        }

        visit::visit_item_mod(self, item);
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        for pair in item.items.windows(2) {
            self.separate(pair[0].span(), pair[1].span(), "impl-items");
        }

        visit::visit_item_impl(self, item);
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        for pair in item.items.windows(2) {
            self.separate(pair[0].span(), pair[1].span(), "trait-items");
        }

        visit::visit_item_trait(self, item);
    }

    fn visit_item_foreign_mod(&mut self, item: &'ast syn::ItemForeignMod) {
        for pair in item.items.windows(2) {
            self.separate(pair[0].span(), pair[1].span(), "external-items");
        }

        visit::visit_item_foreign_mod(self, item);
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.block_depth += 1;

        let len = block.stmts.len();

        if len >= 2 {
            let infos: Vec<_> = block
                .stmts
                .iter()
                .enumerate()
                .map(|(index, stmt)| {
                    let commented = index > 0
                        && has_standalone_comment_between(
                            &self.blank_lines.lines,
                            block.stmts[index - 1].span(),
                            stmt.span(),
                        );

                    analyze_stmt(stmt, index + 1 == len, commented, &self.blank_lines.lines)
                })
                .collect();
            let body_lines: usize = infos.iter().map(|info| info.lines).sum();
            let mut effective_breaks = vec![false; len - 1];

            for index in 0..len - 1 {
                let a = &block.stmts[index];
                let b = &block.stmts[index + 1];

                if has_blank_line_between(&self.blank_lines.lines, a.span(), b.span()) {
                    effective_breaks[index] = true;
                }

                if let Some(reason) = hard_boundary(
                    a,
                    b,
                    &infos[index],
                    &infos[index + 1],
                    &self.blank_lines.lines,
                    body_lines,
                ) {
                    self.separate(a.span(), b.span(), reason);
                    effective_breaks[index] = true;
                }
            }

            if body_lines > SHORT_BLOCK_LINES {
                for index in plan_dense_breaks(&infos, &effective_breaks) {
                    self.separate(
                        block.stmts[index].span(),
                        block.stmts[index + 1].span(),
                        "dense-block",
                    );
                }
            }
        }

        visit::visit_block(self, block);

        self.block_depth -= 1;
    }

    fn visit_expr_match(&mut self, expr: &'ast syn::ExprMatch) {
        for pair in expr.arms.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            let a_multiline = a.span().start().line != a.span().end().line;
            let b_multiline = b.span().start().line != b.span().end().line;

            if self.options.match_arms {
                if a_multiline || b_multiline {
                    self.separate(a.span(), b.span(), "match-arms");
                }
            } else if !a_multiline && !b_multiline {
                self.compact(a.span(), b.span(), "match-arm-blank-lines");
            }
        }

        visit::visit_expr_match(self, expr);
    }

    fn visit_fields_named(&mut self, fields: &'ast syn::FieldsNamed) {
        if self.options.documented_fields {
            let fields_list: Vec<_> = fields.named.iter().collect();

            for pair in fields_list.windows(2) {
                if documented(&pair[0].attrs) || documented(&pair[1].attrs) {
                    self.separate(pair[0].span(), pair[1].span(), "documented-fields");
                }
            }
        }

        visit::visit_fields_named(self, fields);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        let variants: Vec<_> = item.variants.iter().collect();

        for pair in variants.windows(2) {
            let (a, b) = (pair[0], pair[1]);

            if self.options.enum_variants {
                if documented(&a.attrs)
                    || documented(&b.attrs)
                    || a.attrs
                        .iter()
                        .chain(&b.attrs)
                        .any(|attr| attr.path().is_ident("error"))
                    || a.fields.span().start().line != a.fields.span().end().line
                    || b.fields.span().start().line != b.fields.span().end().line
                {
                    self.separate(a.span(), b.span(), "enum-variants");
                }
            } else {
                self.compact(a.span(), b.span(), "enum-variant-blank-lines");
            }
        }

        visit::visit_item_enum(self, item);
    }
}

fn skips_formatting(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let path = attr.path();

        path.segments.len() == 2
            && path.segments[0].ident == "rustfmt"
            && path.segments[1].ident == "skip"
    })
}

pub(crate) fn inspect(source: &str, parsed: &syn::File, options: &Options) -> Issues {
    let mut spacing = Spacing {
        blank_lines: BlankLines::new(source),
        block_depth: 0,
        options,
    };

    spacing.visit_file(parsed);

    spacing.blank_lines.issues
}

pub(crate) fn apply(source: &str, issues: &Issues) -> Result<String, Box<dyn Error>> {
    let modified = blank_lines::edit(source, issues)?;

    let before = syn::parse_file(&source.replace("\r\n", "\n"))?;
    let after = syn::parse_file(&modified.replace("\r\n", "\n"))?;

    if !same_tokens(before.to_token_stream(), after.to_token_stream()) {
        return Err("changing blank lines would change Rust tokens; file left untouched".into());
    }

    Ok(modified)
}

fn same_tokens(before: TokenStream, after: TokenStream) -> bool {
    let mut before = before.into_iter();
    let mut after = after.into_iter();

    loop {
        let equal = match (before.next(), after.next()) {
            (None, None) => return true,

            (Some(TokenTree::Group(a)), Some(TokenTree::Group(b))) => {
                a.delimiter() == b.delimiter() && same_tokens(a.stream(), b.stream())
            }

            (Some(TokenTree::Ident(a)), Some(TokenTree::Ident(b))) => a == b,

            (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b))) => {
                a.as_char() == b.as_char() && a.spacing() == b.spacing()
            }

            (Some(TokenTree::Literal(a)), Some(TokenTree::Literal(b))) => {
                a.to_string() == b.to_string()
            }

            _ => false,
        };

        if !equal {
            return false;
        }
    }
}
