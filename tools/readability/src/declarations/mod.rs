pub(crate) mod imports;

#[cfg(test)]
mod tests;

use std::path::Path;

use proc_macro2::Span;
use quote::ToTokens;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Arm, AttrStyle, Attribute, Expr, Field, File, ImplItem, Item, ItemMod, ItemUse, Lit, Local,
    Meta, Path as SynPath, Token, TraitItem, UseTree, Variant, Visibility,
};

const SUPER_PATH_MESSAGE: &str = "use crate:: paths instead of super:: in non-test code";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    PublicUse,
    CrateUse,
    SuperUse,
    PublicMod,
    CrateMod,
    SuperMod,
    PrivateMod,
    TestMod,
    PrivateUse,
}

pub(crate) struct Issue {
    pub(crate) span: Span,
    pub(crate) related: Span,
    pub(crate) rule: &'static str,
    pub(crate) message: &'static str,
}

pub(crate) fn group(item: &Item) -> Option<Group> {
    let (is_use, visibility) = match item {
        Item::Use(item) => (true, &item.vis),

        Item::Mod(item) if item.ident.to_string().contains("test") => {
            return item.content.is_none().then_some(Group::TestMod);
        }

        Item::Mod(item) if item.content.is_some() && matches!(item.vis, Visibility::Inherited) => {
            return None;
        }

        Item::Mod(item) => (false, &item.vis),
        _ => return None,
    };

    Some(match (is_use, visibility) {
        (true, Visibility::Public(_)) => Group::PublicUse,
        (false, Visibility::Public(_)) => Group::PublicMod,

        (true, Visibility::Restricted(visibility))
            if visibility.in_token.is_none() && visibility.path.is_ident("super") =>
        {
            Group::SuperUse
        }

        (false, Visibility::Restricted(visibility))
            if visibility.in_token.is_none() && visibility.path.is_ident("super") =>
        {
            Group::SuperMod
        }

        (true, Visibility::Restricted(_)) => Group::CrateUse,
        (false, Visibility::Restricted(_)) => Group::CrateMod,
        (true, Visibility::Inherited) => Group::PrivateUse,
        (false, Visibility::Inherited) => Group::PrivateMod,
    })
}

pub(crate) fn inspect(path: &Path, file: &File) -> Vec<Issue> {
    let mut issues = inspect_module(&file.items);

    let mut restrictions = Restrictions {
        issues: &mut issues,
        in_test: is_test_file(path) || has_test_cfg_attrs(&file.attrs),
    };

    for item in &file.items {
        restrictions.visit_item(item);
    }

    issues
}

struct Restrictions<'a> {
    issues: &'a mut Vec<Issue>,
    in_test: bool,
}

impl<'ast> Visit<'ast> for Restrictions<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        let was_in_test = self.in_test;
        self.in_test |= item_enters_test_context(item);

        visit::visit_item(self, item);

        self.in_test = was_in_test;
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        let was_in_test = self.in_test;
        self.in_test |= impl_item_enters_test_context(item);

        visit::visit_impl_item(self, item);

        self.in_test = was_in_test;
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        let was_in_test = self.in_test;
        self.in_test |= trait_item_enters_test_context(item);

        visit::visit_trait_item(self, item);

        self.in_test = was_in_test;
    }

    fn visit_local(&mut self, local: &'ast Local) {
        let was_in_test = self.in_test;
        self.in_test |= has_test_cfg_attrs(&local.attrs);

        visit::visit_local(self, local);

        self.in_test = was_in_test;
    }

    fn visit_arm(&mut self, arm: &'ast Arm) {
        let was_in_test = self.in_test;
        self.in_test |= has_test_cfg_attrs(&arm.attrs);

        visit::visit_arm(self, arm);

        self.in_test = was_in_test;
    }

    fn visit_field(&mut self, field: &'ast Field) {
        let was_in_test = self.in_test;
        self.in_test |= has_test_cfg_attrs(&field.attrs);

        visit::visit_field(self, field);

        self.in_test = was_in_test;
    }

    fn visit_variant(&mut self, variant: &'ast Variant) {
        let was_in_test = self.in_test;
        self.in_test |= has_test_cfg_attrs(&variant.attrs);

        visit::visit_variant(self, variant);

        self.in_test = was_in_test;
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        let was_in_test = self.in_test;
        self.in_test |= expr_attrs(expr).is_some_and(has_test_cfg_attrs);

        visit::visit_expr(self, expr);

        self.in_test = was_in_test;
    }

    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        let test_cfg = has_test_cfg(module);

        for attribute in &module.attrs {
            if matches!(attribute.style, AttrStyle::Outer) {
                if !test_cfg {
                    let start = self.issues.len();

                    self.visit_attribute(attribute);

                    for issue in &mut self.issues[start..] {
                        issue.related = module_header(module);
                    }
                }
            } else {
                self.visit_attribute(attribute);
            }
        }

        self.visit_visibility(&module.vis);

        if let Some((_, items)) = &module.content {
            for item in items {
                self.visit_item(item);
            }
        }
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        if !self.in_test && item.leading_colon.is_none() {
            let mut spans = Vec::new();

            collect_super_use_spans(&item.tree, &mut spans);

            for span in spans {
                self.issues.push(Issue {
                    span,
                    related: span,
                    rule: "super-path",
                    message: SUPER_PATH_MESSAGE,
                });
            }
        }

        visit::visit_item_use(self, item);
    }

    fn visit_path(&mut self, path: &'ast SynPath) {
        if !self.in_test
            && path.leading_colon.is_none()
            && path.segments.len() >= 2
            && path.segments[0].ident == "super"
        {
            self.issues.push(Issue {
                span: path.span(),
                related: path.span(),
                rule: "super-path",
                message: SUPER_PATH_MESSAGE,
            });
        }

        visit::visit_path(self, path);
    }

    fn visit_visibility(&mut self, visibility: &'ast Visibility) {
        let Visibility::Restricted(visibility) = visibility else {
            return;
        };

        let message = if visibility.in_token.is_some() {
            Some("replace pub(in ...) with pub(crate)")
        } else if visibility.path.is_ident("self") {
            Some("remove pub(self) from this declaration")
        } else {
            None
        };

        if let Some(message) = message {
            self.issues.push(Issue {
                span: visibility.span(),
                related: visibility.span(),
                rule: "visibility",
                message,
            });
        }
    }

    fn visit_meta(&mut self, meta: &'ast Meta) {
        if meta.path().is_ident("path") {
            self.issues.push(Issue {
                span: meta.span(),
                related: meta.span(),
                rule: "path-attribute",
                message: "use the standard module file layout; #[path = ...] is only allowed on modules with #[cfg(test)]",
            });
        } else if let Meta::List(list) = meta
            && list.path.is_ident("cfg_attr")
            && let Ok(arguments) =
                list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        {
            for attribute in arguments.iter().skip(1) {
                self.visit_meta(attribute);
            }
        }
    }
}

fn collect_super_use_spans(tree: &UseTree, spans: &mut Vec<Span>) {
    match tree {
        UseTree::Path(path) if path.ident == "super" => spans.push(path.span()),
        UseTree::Name(name) if name.ident == "super" => spans.push(name.span()),
        UseTree::Rename(rename) if rename.ident == "super" => spans.push(rename.span()),

        UseTree::Group(group) => {
            for item in &group.items {
                collect_super_use_spans(item, spans);
            }
        }

        _ => {}
    }
}

fn is_test_file(path: &Path) -> bool {
    if path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| matches!(name, "tests" | "benches"))
    }) {
        return true;
    }

    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            matches!(stem, "tests" | "test_support")
                || stem.ends_with("_test")
                || stem.ends_with("_tests")
                || stem.ends_with("_test_support")
        })
}

fn item_enters_test_context(item: &Item) -> bool {
    match item {
        Item::Const(item) => has_test_cfg_attrs(&item.attrs),
        Item::Enum(item) => has_test_cfg_attrs(&item.attrs),
        Item::ExternCrate(item) => has_test_cfg_attrs(&item.attrs),
        Item::Fn(item) => has_test_cfg_attrs(&item.attrs) || has_test_fn_attr(&item.attrs),
        Item::ForeignMod(item) => has_test_cfg_attrs(&item.attrs),
        Item::Impl(item) => has_test_cfg_attrs(&item.attrs),
        Item::Macro(item) => has_test_cfg_attrs(&item.attrs),
        Item::Mod(item) => has_test_cfg_attrs(&item.attrs),
        Item::Static(item) => has_test_cfg_attrs(&item.attrs),
        Item::Struct(item) => has_test_cfg_attrs(&item.attrs),
        Item::Trait(item) => has_test_cfg_attrs(&item.attrs),
        Item::TraitAlias(item) => has_test_cfg_attrs(&item.attrs),
        Item::Type(item) => has_test_cfg_attrs(&item.attrs),
        Item::Union(item) => has_test_cfg_attrs(&item.attrs),
        Item::Use(item) => has_test_cfg_attrs(&item.attrs),
        _ => false,
    }
}

fn impl_item_enters_test_context(item: &ImplItem) -> bool {
    match item {
        ImplItem::Const(item) => has_test_cfg_attrs(&item.attrs),
        ImplItem::Fn(item) => has_test_cfg_attrs(&item.attrs) || has_test_fn_attr(&item.attrs),
        ImplItem::Type(item) => has_test_cfg_attrs(&item.attrs),
        ImplItem::Macro(item) => has_test_cfg_attrs(&item.attrs),
        _ => false,
    }
}

fn trait_item_enters_test_context(item: &TraitItem) -> bool {
    match item {
        TraitItem::Const(item) => has_test_cfg_attrs(&item.attrs),
        TraitItem::Fn(item) => has_test_cfg_attrs(&item.attrs) || has_test_fn_attr(&item.attrs),
        TraitItem::Type(item) => has_test_cfg_attrs(&item.attrs),
        TraitItem::Macro(item) => has_test_cfg_attrs(&item.attrs),
        _ => false,
    }
}

fn expr_attrs(expr: &Expr) -> Option<&[Attribute]> {
    match expr {
        Expr::Array(expr) => Some(&expr.attrs),
        Expr::Assign(expr) => Some(&expr.attrs),
        Expr::Async(expr) => Some(&expr.attrs),
        Expr::Await(expr) => Some(&expr.attrs),
        Expr::Binary(expr) => Some(&expr.attrs),
        Expr::Block(expr) => Some(&expr.attrs),
        Expr::Break(expr) => Some(&expr.attrs),
        Expr::Call(expr) => Some(&expr.attrs),
        Expr::Cast(expr) => Some(&expr.attrs),
        Expr::Closure(expr) => Some(&expr.attrs),
        Expr::Const(expr) => Some(&expr.attrs),
        Expr::Continue(expr) => Some(&expr.attrs),
        Expr::Field(expr) => Some(&expr.attrs),
        Expr::ForLoop(expr) => Some(&expr.attrs),
        Expr::Group(expr) => Some(&expr.attrs),
        Expr::If(expr) => Some(&expr.attrs),
        Expr::Index(expr) => Some(&expr.attrs),
        Expr::Let(expr) => Some(&expr.attrs),
        Expr::Lit(expr) => Some(&expr.attrs),
        Expr::Loop(expr) => Some(&expr.attrs),
        Expr::Macro(expr) => Some(&expr.attrs),
        Expr::Match(expr) => Some(&expr.attrs),
        Expr::MethodCall(expr) => Some(&expr.attrs),
        Expr::Paren(expr) => Some(&expr.attrs),
        Expr::Path(expr) => Some(&expr.attrs),
        Expr::Range(expr) => Some(&expr.attrs),
        Expr::RawAddr(expr) => Some(&expr.attrs),
        Expr::Reference(expr) => Some(&expr.attrs),
        Expr::Repeat(expr) => Some(&expr.attrs),
        Expr::Return(expr) => Some(&expr.attrs),
        Expr::Struct(expr) => Some(&expr.attrs),
        Expr::Try(expr) => Some(&expr.attrs),
        Expr::TryBlock(expr) => Some(&expr.attrs),
        Expr::Tuple(expr) => Some(&expr.attrs),
        Expr::Unary(expr) => Some(&expr.attrs),
        Expr::Unsafe(expr) => Some(&expr.attrs),
        Expr::While(expr) => Some(&expr.attrs),
        Expr::Yield(expr) => Some(&expr.attrs),
        _ => None,
    }
}

fn has_test_cfg_attrs(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attribute| {
        attribute.path().is_ident("cfg")
            && attribute
                .parse_args::<Meta>()
                .is_ok_and(|meta| cfg_meta_is_test_only(&meta))
    })
}

fn cfg_meta_is_test_only(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),

        Meta::NameValue(name_value) if name_value.path.is_ident("feature") => {
            matches!(
                &name_value.value,
                Expr::Lit(expr_lit)
                    if matches!(
                        &expr_lit.lit,
                        Lit::Str(lit) if matches!(lit.value().as_str(), "test-support" | "test_support")
                    )
            )
        }

        Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|predicates| predicates.iter().any(cfg_meta_is_test_only)),

        Meta::List(list) if list.path.is_ident("any") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|predicates| {
                !predicates.is_empty() && predicates.iter().all(cfg_meta_is_test_only)
            }),

        _ => false,
    }
}

fn has_test_fn_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attribute| {
        if !matches!(attribute.style, AttrStyle::Outer) {
            return false;
        }

        if path_is_test_attr(attribute.path()) {
            return true;
        }

        if let Meta::List(list) = &attribute.meta
            && list.path.is_ident("cfg_attr")
            && let Ok(arguments) =
                list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        {
            return arguments
                .iter()
                .skip(1)
                .any(|meta| path_is_test_attr(meta.path()));
        }

        false
    })
}

fn path_is_test_attr(path: &SynPath) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| matches!(segment.ident.to_string().as_str(), "test" | "rstest"))
}

fn has_test_cfg(module: &ItemMod) -> bool {
    module.attrs.iter().any(|attribute| {
        matches!(attribute.style, AttrStyle::Outer)
            && attribute.path().is_ident("cfg")
            && attribute
                .parse_args::<SynPath>()
                .is_ok_and(|path| path.is_ident("test"))
    })
}

fn module_header(module: &ItemMod) -> Span {
    let start = module
        .attrs
        .iter()
        .find(|attribute| matches!(attribute.style, AttrStyle::Outer))
        .map_or_else(
            || match &module.vis {
                Visibility::Inherited => module.mod_token.span,
                visibility => visibility.span(),
            },
            Spanned::span,
        );

    start.join(module.ident.span()).unwrap_or(start)
}

fn inspect_module(items: &[Item]) -> Vec<Issue> {
    let mut issues = imports::inspect(items);
    let mut body = None;
    let mut highest: Option<(Group, Span)> = None;

    for pair in items.windows(2) {
        if let (Some(previous), Some(next)) = (group(&pair[0]), group(&pair[1]))
            && previous != next
            && pair[0].span().end().line == pair[1].span().start().line
        {
            issues.push(Issue {
                span: pair[1].span(),
                related: pair[0].span(),
                rule: "group-spacing",
                message: "put different declaration groups on separate lines with a blank line between them",
            });
        }
    }

    for item in items {
        if let Item::Mod(module) = item
            && let Some((_, nested)) = &module.content
        {
            issues.extend(inspect_module(nested));
        }

        let Some(current) = group(item) else {
            // Body edits must not expose unrelated old header issues. Module
            // declarations include attributes because a bodyless module can
            // become inline without changing its leading attribute.
            body.get_or_insert_with(|| {
                if let Item::Mod(module) = item {
                    module_header(module)
                } else {
                    item.to_token_stream()
                        .into_iter()
                        .next()
                        .map_or(item.span(), |token| token.span())
                }
            });

            continue;
        };

        let span = match item {
            // An inline module's body can change without changing its header.
            // Limit staged order checks to the declaration itself.
            Item::Mod(module) => module_header(module),
            _ => item.span(),
        };

        if let Some(related) = body {
            issues.push(Issue {
                span,
                related,
                rule: "header",
                message: "move module-level mod and use declarations before other items",
            });
        } else if let Some((previous, related)) = highest
            && current < previous
        {
            issues.push(Issue {
                span,
                related,
                rule: "order",
                message: "expected pub use -> pub(crate) use -> pub(super) use -> pub mod -> pub(crate) mod -> pub(super) mod -> mod -> test modules -> use",
            });
        }

        if highest.is_none_or(|(previous, _)| current >= previous) {
            highest = Some((current, span));
        }

        if let Item::Mod(module) = item
            && current == Group::TestMod
            && module.ident.to_string().trim_start_matches("r#") != "test_support"
            && !has_test_cfg(module)
        {
            issues.push(Issue {
                span,
                related: span,
                rule: "test-module-cfg",
                message: "add #[cfg(test)] to bodyless modules whose names contain test",
            });
        }
    }

    issues
}
