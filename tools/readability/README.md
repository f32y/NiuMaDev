# Rust, Swift, and Cargo manifest readability checks

Run these commands from the repository root:

```sh
cargo readability --check
cargo readability --check crates/terminal/src
cargo readability --check crates/chat/Cargo.toml
cargo readability --fix crates/terminal/src/presentation/mod.rs
cargo readability --check mobile/ios
cargo readability --staged
```

`--check` reports missing or unexpected blank lines, declaration organization issues,
forbidden expression patterns, and Cargo member dependency violations.
`--fix` adds or removes blank lines in working files without staging anything. Declaration
position, order, visibility, attribute, expression, and dependency issues remain errors until
corrected manually.
Explicit paths may name files or directories. Without paths, both modes inspect
tracked and unignored Rust sources and `Cargo.toml` manifests under `crates/` and Swift
sources under `mobile/ios/`. Swift rules are described in [Swift](#swift) and Cargo manifest
rules in [Cargo.toml dependencies](#cargotoml-dependencies).

The pre-commit hook runs `--staged`. It reads index blobs, so unstaged fixes cannot
hide staged problems and unstaged mistakes cannot fail this check. Only boundaries
next to added or changed lines, or joined by a deletion, can block the commit.
Existing issues elsewhere in the same file are left for an explicit full check.
Declaration issues are checked when the declaration or the earlier item that
causes the violation intersects a changed boundary. Changes inside a function
body do not expose an old declaration below that function.
Expression issues are checked when the offending expression intersects a changed
boundary, including edits inside an immediately called closure's body.
Added files and renamed destinations are checked in full. Deleted files and
sources outside `crates/` and `mobile/ios/` are excluded. The hook never rewrites or stages files.
The existing rustfmt and Clippy checks retain their working-tree behavior.

Output includes the path, line, column, and rule:

```text
crates/demo/src/lib.rs:5:1: spacing/control-flow: missing blank line
```

For example, this input:

```rust
let bytes = read()?;
if bytes.is_empty() {
    return Ok(());
}
send(bytes);
Ok(())
```

becomes:

```rust
let bytes = read()?;

if bytes.is_empty() {
    return Ok(());
}

send(bytes);
Ok(())
```

## Rules

The parser checks structural boundaries (top-level items, `impl`/`trait`/`extern` members,
declaration and import groups, module docs, `select!` arms, and local item declarations)
plus an adaptive intra-block spacing model designed to break up dense "wall of text" code
(such as unspaced agent output) without shattering compact logical units. Short blocks
(total statement lines ≤ 6) stay exempt from coarse intra-block rules unless they contain
local items or heavy control-flow blocks (`match`, `if ... else`, or blocks ≥ 5 lines).

These compaction rules are enabled by default in all modes, including the pre-commit check:

- `spacing/match-arm-blank-lines` forbids blank lines between adjacent single-line
  match arms (multiline arms may keep or omit blank lines).
- `spacing/enum-variant-blank-lines` forbids blank lines between adjacent enum variants.
- `spacing/import-blank-lines` forbids blank lines between adjacent imports in the
  same visibility and source group.
- `spacing/module-blank-lines` forbids blank lines between adjacent module
  declarations in the same declaration group.

`spacing/enum-variant-blank-lines`, `spacing/import-blank-lines`, and
`spacing/module-blank-lines` apply to single-line and multiline entries, including
documented or attributed entries. `spacing/match-arm-blank-lines` applies only when both
adjacent arms are single-line. Each unwanted blank line produces an `unexpected blank line`
diagnostic. `--fix` removes these lines, including whitespace-only lines and blank
lines around intervening comments. Comment text, blank lines inside block comments,
and literal contents are preserved. Checks inside arm bodies and variant fields
still apply. These rules only inspect gaps between entries; they do not remove
blank lines before the first entry or after the last entry.

The optional `spacing/match-arms`, `spacing/enum-variants`, and
`spacing/documented-fields` rules remain disabled by default. Enabling
`spacing/match-arms` or `spacing/enum-variants` via `--enable` replaces the
corresponding default rule for that invocation, so adding and removing blank
lines never compete at the same position. Repeat `--enable` to select multiple
optional rules:

```sh
cargo readability --check --enable spacing/match-arms crates/terminal/src
cargo readability --fix --enable spacing/match-arms --enable spacing/enum-variants
```

When enabled, `spacing/match-arms` separates adjacent arms if either spans multiple
lines. `spacing/enum-variants` separates adjacent variants if either has documentation,
an `#[error(...)]` attribute, or fields spanning multiple lines.
`spacing/documented-fields` separates adjacent named struct fields (and Swift stored
or protocol properties) when either is documented. These options also work with
`--staged`.

Module declarations and imports must stay compact within their groups. Consecutive
single-line mapping arms and enum variants must also stay compact, while multiline
match arms may keep or omit blank lines. Other spacing rules accept existing blank
lines so authors can separate logical sections freely.
Comments remain attached to the following statement; boundaries inside trailing
block comments are skipped.
Function, method, module, and other item bodies marked `#[rustfmt::skip]` are
excluded, allowing compact code to retain its layout.

### Statement boundaries

Inside blocks, spacing combines coarse structural rules with a Def-Use density planner:

- `spacing/local-items` separates local `fn`, `struct`, `enum`, `impl`, `trait`,
  and multiline `const` items from neighboring statements.
- `spacing/comment-section` requires a blank line before a standalone `//` section
  comment in longer blocks (> 6 statement lines), except for compact inline notes
  between consecutive assertions, consecutive single-line bindings, or consecutive
  single-line calls on the same subject.
- `spacing/control-flow` separates multiline control-flow blocks (`if`, `match`,
  `for`, `while`, `loop`, block/unsafe expressions, and multiline `let ... else` or
  control-flow-initialized `let` bindings) from neighboring statements when the
  enclosing block exceeds 6 statement lines or the control-flow statement itself is
  heavy (`match`, `if ... else`, or ≥ 5 lines). Single-line expressions such as
  `let x = if cond { a } else { b };` stay exempt, and consecutive early-exit guard
  clauses or consecutive short else-less `if` blocks (≤ 4 lines each) may stay
  compact together.
- `spacing/heavy-statement` separates visually heavy non-control-flow statements
  (≥ 5 lines, such as multiline builders or closures) in longer blocks, while keeping
  direct Def-Use short consumers (e.g. a 1–2 line statement immediately using the
  binding just defined) and consecutive assertions intact.
- `spacing/result` separates `return`, `break`, `continue`, or a trailing implicit
  return expression from the preceding statement in longer blocks (> 6 statement
  lines), unless the preceding 1–2 line statement directly defines the returned value.
- `spacing/dense-block` prevents unbroken "walls of text": any heterogeneous
  paragraph exceeding 12 consecutive code lines (with ≥ 4 statements) is split at
  the highest-scoring semantic boundary using a deterministic Def-Use affinity
  scorer (strongly protecting `def -> immediate use`, same-subject updates, and
  assertion/guard pairs; preferring section comments, topic/dataflow cuts, and
  post-assertion boundaries). Homogeneous tables (all assertions, all local items,
  all single-line bindings, all plain assignments, or repeated single-line calls to
  the same subject or method) are left intact.

### Immediately called closures

`expressions/immediate-closure-call` forbids declaring an anonymous closure and
calling it directly in the same expression:

```rust
let result = (|| -> Result<(), String> {
    write_records()?;

    publish_file()
})();
```

The rule covers closures with parameters, `move` and `async` closures, and extra
parentheses around the callee. Regular callbacks, stored closures, and named
function calls remain allowed. Macro input is not expanded or inspected.
The check applies in all modes, including inside items marked `#[rustfmt::skip]`.

Extract the work into a named function. `--fix` reports this error without rewriting
the closure because changing its scope can change `?`, `return`, and capture behavior.
Expression issues still produce exit status `1` after spacing has been fixed.

### Fixed Option returns

`expressions/fixed-option-return` is disabled by default in every mode, including
the pre-commit check. Enable it with
`--enable expressions/fixed-option-return`. Trait implementations and platform
stubs can require an `Option` signature even when their return variant is fixed.

When enabled, the rule rejects functions and methods whose bodies end
directly in `Some(...)` or `None` and whose visible return paths only produce that
same variant. Explicit final `return` statements are also checked. The return
type must be spelled `Option<T>`, `std::option::Option<T>`, or
`core::option::Option<T>`; type aliases and custom qualified types are not resolved.

The rule checks early `return` statements and `?` in the function's own scope.
For example, `Some(home_dir()?.join("projects"))` remains allowed because `?` can
return `None`. A function ending in `None` with only other `None` returns, including
`?` propagation, still has a fixed return variant. Nested closures, async blocks,
and functions have separate return scopes. A `try` block captures `?` but does not
capture an explicit `return` from the enclosing function.

This is a conservative syntax check. Unknown return expressions, macro expansion,
and bodies ending in branching expressions are left alone. It does not prove
arbitrary control flow or resolve names and types. Explicit enablement works in
all modes, including inside `#[rustfmt::skip]` items. `--fix` reports the error without
changing the function signature, body, or callers.

### Module documentation

A module's `//!` documentation must be separated from the following code or
attributes by a blank line. This applies at the beginning of a file and inside
inline modules. Consecutive documentation lines stay together, and modules
containing only documentation need no trailing blank line.

The diagnostic is `spacing/module-docs`. `--fix` inserts the missing blank line
without changing documentation text or the attributes on the following item.
Outer item documentation (`///`) remains attached to its item.

### Module and import declarations

Every file and inline module must place its module-level `mod` and `use`
declarations before other items, except for private inline modules and inline
test modules described below, in this order:

```rust
pub use crate::api::Public;

pub(crate) use crate::api::Internal;

pub(super) use crate::api::Parent;

pub mod api;

pub(crate) mod shared;

pub(super) mod sibling;

mod private;

#[cfg(test)]
mod tests;

use std::fmt;

use serde::Serialize;

use crate::api::Internal;

mod implementation {
    // Private inline modules can also appear between other body items.
}
```

Each change of declaration group requires a blank line. Groups may be omitted;
module names within a group do not need sorting. Blank lines within a module
declaration group are forbidden; extra blank lines between groups are accepted.
Attributes and documentation stay attached to their declarations. File-level
documentation and inner attributes may precede the header. Non-private inline
modules whose names do not contain `test` count as `mod` declarations at their
enclosing level. Every inline module has its own declaration header.

Private inline modules (`mod name { ... }`) are body items. They must follow
all private `use` imports, but may appear between functions, types, or other body
items. Bodyless private modules (`mod name;`) keep their place in the header
before private imports. An import after a private inline module produces
`declarations/header`.

Within each import visibility group, declarations must appear in this order,
with a blank line between source categories:

1. Standard library: paths starting with `std`, `core`, or `alloc`.
2. Third-party crates: paths starting with other crate names, including other
   workspace crates.
3. Current crate: paths starting with `crate` (`self` also belongs to this
   category; `super` is permitted only in test code).

Source order restarts for each visibility group, so a `pub use crate::...` may
precede a private `use std::...`. Imports within each source category must also
be alphabetically ordered by path, with no blank lines between declarations in the
same visibility and source group. Attributes, aliases, leading `::`,
and braces do not change a path's category. A single declaration such as
`use {std::fmt, crate::api::Public};` must be split because it mixes categories.

Alphabetical checks also cover every nested braced import list. Ordering follows
Rust 2024 identifier sorting: underscores come first, uppercase letters precede
lowercase letters, and digit runs compare numerically (`item2` before `item10`).
Equal numeric values use their spelling to break ties (`item02` before `item2`).
Original paths determine order; aliases, leading `::`, and raw identifier prefixes
do not affect it. At the same path depth, `self`, `super`, and `crate` precede
plain names, named entries precede globs and braced lists, and shorter paths
precede their children. Identical paths may repeat under different attributes or
aliases. Comments and attributes stay attached to their declarations.

The diagnostics are `declarations/import-order`, `declarations/mixed-imports`,
`declarations/import-alphabetical`, `spacing/import-groups`,
`spacing/import-blank-lines`, and `spacing/module-blank-lines`.
Different categories on one line produce
`declarations/group-spacing`. `--fix` inserts missing blank lines between
groups and removes blank lines within groups; reordering or splitting imports
requires manual edits. Comment text, attributes, and blank lines inside block
comments or literals are preserved. These group spacing rules apply to module-level
declarations, including headers inside inline modules; declarations in local blocks
are excluded. Bodies marked `#[rustfmt::skip]` retain their spacing exemption.

Bodyless module declarations whose names contain the lowercase substring `test`,
such as `mod tests;`, `mod parser_tests;`, and `mod test_support;`, form one group
regardless of visibility.
Place this group after every other `mod` group and before plain `use` imports,
with blank lines at the group boundaries. Each matching module must directly
carry `#[cfg(test)]`, including declarations nested in a test module. An
inherited condition, `cfg_attr`, or a compound condition such as
`#[cfg(all(test, windows))]` does not replace that explicit attribute; other
conditions can be added as separate attributes.

The exact module name `test_support` is exempt from the `#[cfg(test)]`
requirement so shared helpers can remain available through a feature flag.
It still belongs to the final module group and follows the same spacing rules.

Inline modules with `test` in their names, such as `mod tests { ... }`, are
treated as body items. They are exempt from the enclosing header order, test
group spacing, and explicit `#[cfg(test)]` requirement, so they can remain at
the end of the file. Their visibility and the declarations inside them are
still checked. This allows Clippy's `items_after_test_module` lint to remain
enabled.

`pub(super) use` and `pub(super) mod` each form a separate group immediately after
the corresponding `pub(crate)` group. Header position, order, grouping, and test
module requirements apply to module-level `mod` and `use` declarations. Function,
method, closure, and other block-local declarations are exempt from those rules,
including modules nested inside those blocks.

`pub(in ...)` and `pub(self)` are forbidden on every parsed declaration with
visibility, including functions, methods, types, traits, fields, constants,
statics, associated items, foreign items, modules, and imports. These checks also
apply inside local blocks and items marked `#[rustfmt::skip]`. The
`declarations/visibility` diagnostic suggests `pub(crate)` for `pub(in ...)` and
omitting visibility for `pub(self)`. Private declarations, `pub(super)`,
`pub(crate)`, and `pub` remain allowed. Macro input is not expanded or inspected
for visibility.

`super::` imports (`use super::...`) and inline `super::...` paths (such as
`super::foo()` or `super::Type`) are forbidden in non-test code and report
`declarations/super-path`. Use `crate::` paths instead. Visibility declarations
using `pub(super)` remain allowed. Test files (`tests/`, `benches/`, `tests.rs`,
`*_test.rs`, `*_tests.rs`, `test_support.rs`), items gated by test-only
`#[cfg(...)]` attributes (`#[cfg(test)]`, `#[cfg(all(test, ...))]`,
`#[cfg(any(test, feature = "test-support"))]`), and test functions (`#[test]`,
`#[tokio::test]`, etc.) are exempt.

Module file overrides using `#[path = ...]` are allowed only on modules that
directly carry `#[cfg(test)]`. This exception also permits paths inside
`cfg_attr` on the same module. An inherited test condition, `cfg_attr` adding
`cfg(test)`, or a compound condition such as `#[cfg(all(test, unix))]` does not
grant the exception. Nested modules need their own direct `#[cfg(test)]`.
Visibility and other declaration rules still apply to these test modules.

Other declarations must use the standard module file layout. The
`declarations/path-attribute` diagnostic covers paths inside nested `cfg_attr`
conditions, function-local modules, and items marked `#[rustfmt::skip]`.
Removing a module's test condition is checked by `--staged` even when other
attributes separate it from the path attribute. `--fix` reports forbidden
attributes without removing them or moving files.

The diagnostic rules are `declarations/header`, `declarations/order`,
`declarations/visibility`, `declarations/super-path`,
`declarations/test-module-cfg`, `declarations/path-attribute`, and
`spacing/declaration-groups`. Different groups placed on the same line produce
`declarations/group-spacing` and must be split
manually. `--fix` only changes blank lines: moving declarations can affect macro
scope, broadening visibility changes which callers can access an item, and
adding `#[cfg(test)]` excludes that module from normal builds.
After fixing spacing, remaining declaration issues still produce exit status `1`.
`#[rustfmt::skip]` retains its spacing exemption inside item bodies; module-level
declaration position, order, and test-module attributes are still checked, as are
visibility and module file overrides on all parsed declarations.

The tool parses source without expanding macros or evaluating configuration, so
platform-specific Rust is covered. It recognizes braced `select!` handlers and
`bitflags!` constants; other macro input is left alone. Strings, comments, and
code placed on a single line are not reformatted. Use rustfmt for conventional
Rust layout. The tool does not enforce function length or nesting depth.

Fixes add or remove blank lines while preserving other bytes and newline style. Before
replacing a file, the tool reparses it and compares token kinds, groups,
punctuation, and literal values. A syntax error or token change stops that file
from being written. Replacement uses a temporary file in the same directory.

Exit status is `0` when clean or successfully fixed, `1` for remaining readability
issues, and `2` for invalid arguments, syntax errors, or tool failures. The first invocation
builds the `nmd-readability` workspace member; subsequent runs reuse it.

## Swift

Swift files are parsed with tree-sitter-swift, so the checks run on every
platform without a Swift toolchain. Diagnostics, `--fix`, `--staged`, and
`--enable` work as for Rust, and `--fix` compares the token list before and
after the edit in the same way.

### Statements

Statements in function, accessor, closure, and case bodies mirror the Rust
adaptive statement rules under the same names:

- `local-items` separates local functions and types.
- `comment-section` separates standalone `//` section comments in longer blocks
  (> 6 statement lines), exempting inline notes inside assertion, single-line
  binding, or same-subject single-line call runs.
- `control-flow` separates multiline `if`, `guard`, `switch`, `for`, `while`,
  `repeat`, `do`, and `defer` statements (and multiline `if`/`switch`-initialized
  bindings) in longer blocks or when heavy (`switch`, `if ... else`, or ≥ 5 lines).
  Single-line control flow is exempt, and consecutive guards or short else-less
  `if` blocks (≤ 4 lines) may stay compact together.
- `heavy-statement` separates ≥ 5-line non-control-flow statements in longer blocks
  while protecting short direct Def-Use consumers and assertion groups.
- `result` separates `return`, `break`, `continue`, and `throw` in longer blocks
  (> 6 statement lines) unless the preceding short statement directly defines the
  returned value.
- `dense-block` splits heterogeneous runs exceeding 12 consecutive code lines using
  the same Def-Use affinity breakpoint scorer as Rust.

Swift has no implicit return for the last statement of a longer body, so a
final expression gets no `result` boundary.

### Declarations

Adjacent declarations at file level (`spacing/items`) and in type, extension,
and protocol bodies (`spacing/members`) need a blank line between them. Two
single-line stored or protocol properties may stay together; when
`spacing/documented-fields` is enabled, commenting either property requires a
blank line (`spacing/documented-properties`):

```swift
struct Row {
    let id: Int
    var title = ""

    /// Rows above this one.
    var depth: Int

    var body: some View {
        Text(title)
    }
}
```

`switch` cases follow `spacing/match-arm-blank-lines` and enum cases follow
`spacing/enum-variant-blank-lines`. Enabling `spacing/match-arms` or
`spacing/enum-variants` selects the optional rules for both languages. For
Swift, `spacing/enum-variants` separates enum cases that are preceded by a
comment or span several lines.

### Imports

Imports must come before other file-level declarations (`declarations/header`)
in two groups, separated by a blank line:

1. Frameworks and packages, such as `Foundation`, `SwiftUI`, and `os`.
2. Project modules, whose names start with `NiuMaDev`.

An import names only a module, so Apple frameworks and third-party packages
cannot be told apart and share the first group. Within a group, imports are
sorted by module path in byte order, which places `os` after `UIKit` as
swift-format's `OrderedImports` rule does. Attributes and declaration kinds,
as in `@preconcurrency import struct Foundation.Date`, do not change the
order. Each `#if` block is sorted on its own.

The diagnostics are `declarations/header`, `declarations/import-order`,
`declarations/import-alphabetical`, `spacing/import-groups`, and
`spacing/import-blank-lines`. `--fix` corrects the blank lines only.

### Visibility

`declarations/visibility` rejects `fileprivate`, including
`fileprivate(set)`, and `open`. A `private` member is visible to extensions of
its type in the same file, and the app exposes no framework API for other
modules to subclass. Use `private`, `public`, or no modifier.

### Fixed optional returns

With `--enable expressions/fixed-option-return`, a function returning an
optional type is reported when its body ends in `return nil`, or is the
single expression `nil`, and every `return` in its own scope returns `nil`.
Closures, nested functions, and local types have their own scopes. Swift
promotes non-optional values implicitly, so a function that always returns a
value cannot be recognized without type information and is not reported.

### Exemptions and limits

A declaration preceded by `// swift-format-ignore` or
`// swift-format-ignore: Rule` keeps its inner spacing, like
`#[rustfmt::skip]` in Rust. Comments stay attached to the following
declaration or statement. Entries on opposite sides of a `#if`, `#else`, or
`#endif` directive are not compared, because they can belong to different
builds.

The grammar lags behind the compiler for some syntax, for example
`if try await !value` and `x as? T ?? fallback`. Such a file is still
checked, and the tool prints the first unrecognized position to stderr.
Nodes the parser could not recognize, and boundaries next to them, are
skipped, so valid code cannot fail the check. Syntax errors in Swift never
produce exit status `2`.

There is no Swift rule for immediately called closures, because
`let value: T = { ... }()` is the usual way to initialize a stored property.

## Cargo.toml dependencies

Member manifests under `crates/**/Cargo.toml` must declare third-party dependencies by
inheriting them from the workspace root `Cargo.toml` without enabling or overriding
features locally. This covers `[dependencies]`, `[dev-dependencies]`,
`[build-dependencies]`, and `[target.<cfg>.*]` sections.

Allowed forms for third-party dependencies:

```toml
anyhow.workspace = true
reqwest = { workspace = true, optional = true }
```

The diagnostic rules are:

- `dependencies/workspace-inheritance` requires `workspace = true` instead of declaring
  `version`, `path`, `git`, or string requirements in member manifests.
- `dependencies/member-features` forbids specifying `features` in member manifests.
  Define features in the root `[workspace.dependencies]` table instead.
- `dependencies/member-default-features` forbids specifying `default-features` in member
  manifests.
- `dependencies/member-field` forbids any dependency fields beyond `workspace = true`
  and `optional = true`.
- `dependencies/dotted-workspace` requires `<dep>.workspace = true` shorthand when no
  other fields are present, rejecting `{ workspace = true }` inline tables and
  `[dependencies.<dep>]` subtables.

Exemptions:

- **Workspace members** (resolved from the root `[workspace].members`) and self
  dependencies are skipped so internal crates can expose role-specific or
  `test-support` features.
- **`gpui`** (a self-maintained fork) may specify `features` in member manifests, such as
  `test-support` under `[dev-dependencies]`, while still requiring `workspace = true` and
  forbidding `default-features`.
- The root workspace `Cargo.toml`, `tools/`, and `third_party/` are excluded from default
  scans; virtual workspace manifests without `[package]` are skipped even when passed as
  a path.

`--fix` reports dependency issues without editing `Cargo.toml`.

## Validation

```sh
cargo test --locked -p nmd-readability
cargo fmt -p nmd-readability -- --check
cargo clippy --locked -p nmd-readability --all-targets -- -D warnings
sh .githooks/pre-commit-tests.sh
```

The integration tests use temporary repositories to exercise partial staging,
deleted blank lines, old issues outside changed boundaries, filenames with spaces,
renames, new repositories, and the separation between fixes and the index.
