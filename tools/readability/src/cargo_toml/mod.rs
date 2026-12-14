#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use proc_macro2::LineColumn;
use toml_edit::{Document, InlineTable, Item, Key, Table, Value};

use crate::blank_lines::Issues;
use crate::{Category, Finding, Inspection};

/// Self-maintained fork dependencies that may enable features in member
/// manifests while still inheriting their source from the workspace.
const FEATURE_EXEMPT_DEPENDENCIES: &[&str] = &["gpui"];

const DEPENDENCY_SECTIONS: &[&str] = &["dependencies", "dev-dependencies", "build-dependencies"];

pub(crate) type StagedLoader<'a> = &'a dyn Fn(&str) -> Result<Option<String>, Box<dyn Error>>;

#[derive(Default)]
pub(crate) struct WorkspaceContext {
    members: BTreeSet<String>,
    workspace_dep_packages: BTreeMap<String, String>,
}

#[derive(Default)]
pub(crate) struct WorkspaceCache {
    by_root: BTreeMap<PathBuf, WorkspaceContext>,
}

impl WorkspaceCache {
    pub(crate) fn context_for(
        &mut self,
        manifest_path: &Path,
        staged_root: Option<&Path>,
        load_staged: StagedLoader<'_>,
    ) -> Result<&WorkspaceContext, Box<dyn Error>> {
        let Some(root) = find_workspace_root(manifest_path, staged_root, load_staged)? else {
            return Ok(self.by_root.entry(PathBuf::new()).or_default());
        };

        if !self.by_root.contains_key(&root) {
            let context = load_workspace_context(&root, staged_root, load_staged)?;

            self.by_root.insert(root.clone(), context);
        }

        Ok(&self.by_root[&root])
    }
}

pub(crate) fn inspect(
    path: &Path,
    source: &str,
    workspace: &WorkspaceContext,
) -> Result<Inspection, Box<dyn Error>> {
    let document = parse_toml(path, source)?;
    let root = document.as_table();

    if !root.contains_key("package") {
        return Ok(Inspection {
            spacing: Issues::new(),
            findings: Vec::new(),
            unrecognized: None,
        });
    }

    let own_package = root
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|package| package.get("name"))
        .and_then(Item::as_str);

    let mut findings = Vec::new();

    for section in DEPENDENCY_SECTIONS {
        if let Some(table) = root.get(section).and_then(Item::as_table) {
            inspect_dependency_table(source, table, workspace, own_package, &mut findings);
        }
    }

    if let Some(targets) = root.get("target").and_then(Item::as_table) {
        for (_, target_item) in targets.iter() {
            let Some(target_table) = target_item.as_table() else {
                continue;
            };

            for section in DEPENDENCY_SECTIONS {
                if let Some(table) = target_table.get(section).and_then(Item::as_table) {
                    inspect_dependency_table(source, table, workspace, own_package, &mut findings);
                }
            }
        }
    }

    findings.sort_by_key(|finding| (finding.start.line, finding.start.column));

    Ok(Inspection {
        spacing: Issues::new(),
        findings,
        unrecognized: None,
    })
}

fn inspect_dependency_table(
    source: &str,
    table: &Table,
    workspace: &WorkspaceContext,
    own_package: Option<&str>,
    findings: &mut Vec<Finding>,
) {
    for (dep_key, _) in table.iter() {
        let Some((key, item)) = table.get_key_value(dep_key) else {
            continue;
        };

        inspect_dependency(source, key, item, workspace, own_package, findings);
    }
}

#[derive(Clone, Copy)]
enum DepFields<'a> {
    Table(&'a Table),
    Inline(&'a InlineTable),
}

impl<'a> DepFields<'a> {
    fn from_item(item: &'a Item) -> Option<Self> {
        match item {
            Item::Table(table) => Some(Self::Table(table)),
            Item::Value(Value::InlineTable(table)) => Some(Self::Inline(table)),
            _ => None,
        }
    }

    fn get_key_value(&self, key: &str) -> Option<(&'a Key, &'a Item)> {
        match self {
            Self::Table(table) => table.get_key_value(key),
            Self::Inline(table) => table.get_key_value(key),
        }
    }

    fn keys(&self) -> Vec<&'a str> {
        match self {
            Self::Table(table) => table.iter().map(|(key, _)| key).collect(),
            Self::Inline(table) => table.iter().map(|(key, _)| key).collect(),
        }
    }

    fn is_dotted_table(&self) -> bool {
        matches!(self, Self::Table(table) if table.is_dotted())
    }
}

fn inspect_dependency(
    source: &str,
    key: &Key,
    item: &Item,
    workspace: &WorkspaceContext,
    own_package: Option<&str>,
    findings: &mut Vec<Finding>,
) {
    let dep_name = key.get();
    let fields = DepFields::from_item(item);
    let package_name = resolved_package_name(dep_name, fields, workspace);

    if workspace.members.contains(package_name) || own_package == Some(package_name) {
        return;
    }

    let entry_span = dependency_span(source, key, item);

    let Some(fields) = fields else {
        push_finding(
            source,
            &entry_span,
            &entry_span,
            "workspace-inheritance",
            "inherit this dependency from the workspace instead of declaring it directly",
            findings,
        );

        return;
    };

    let has_workspace_true = fields
        .get_key_value("workspace")
        .and_then(|(_, value)| value.as_bool())
        == Some(true);

    let is_feature_exempt = FEATURE_EXEMPT_DEPENDENCIES.contains(&package_name);
    let mut had_error = false;

    if !has_workspace_true {
        let span = fields
            .get_key_value("workspace")
            .map(|(field_key, field_item)| field_span(source, field_key, field_item))
            .unwrap_or_else(|| entry_span.clone());

        push_finding(
            source,
            &span,
            &entry_span,
            "workspace-inheritance",
            "inherit this dependency from the workspace instead of declaring it directly",
            findings,
        );

        had_error = true;
    }

    if !is_feature_exempt && let Some((field_key, field_item)) = fields.get_key_value("features") {
        let span = field_span(source, field_key, field_item);

        push_finding(
            source,
            &span,
            &span,
            "member-features",
            "specify dependency features in the workspace Cargo.toml instead of member manifests",
            findings,
        );

        had_error = true;
    }

    if let Some((field_key, field_item)) = fields.get_key_value("default-features") {
        let span = field_span(source, field_key, field_item);

        push_finding(
            source,
            &span,
            &span,
            "member-default-features",
            "specify default-features in the workspace Cargo.toml instead of member manifests",
            findings,
        );

        had_error = true;
    }

    if !has_workspace_true {
        return;
    }

    let keys = fields.keys();

    for field_name in &keys {
        if *field_name == "workspace"
            || *field_name == "features"
            || *field_name == "default-features"
        {
            continue;
        }

        let Some((field_key, field_item)) = fields.get_key_value(field_name) else {
            continue;
        };

        if *field_name == "optional" && field_item.as_bool() == Some(true) {
            continue;
        }

        let span = field_span(source, field_key, field_item);

        push_finding(
            source,
            &span,
            &span,
            "member-field",
            "only workspace = true and optional = true are allowed on member dependencies",
            findings,
        );

        had_error = true;
    }

    if !had_error && keys.len() == 1 && !fields.is_dotted_table() {
        push_finding(
            source,
            &entry_span,
            &entry_span,
            "dotted-workspace",
            "use `<dep>.workspace = true` shorthand instead of a table",
            findings,
        );
    }
}

fn resolved_package_name<'a>(
    dep_name: &'a str,
    fields: Option<DepFields<'a>>,
    workspace: &'a WorkspaceContext,
) -> &'a str {
    if let Some(package) = fields
        .and_then(|fields| fields.get_key_value("package"))
        .and_then(|(_, item)| item.as_str())
    {
        return package;
    }

    let inherits_workspace = fields
        .and_then(|fields| fields.get_key_value("workspace"))
        .and_then(|(_, item)| item.as_bool())
        == Some(true);

    if inherits_workspace && let Some(package) = workspace.workspace_dep_packages.get(dep_name) {
        return package.as_str();
    }

    dep_name
}

fn push_finding(
    source: &str,
    start_span: &Range<usize>,
    lines_span: &Range<usize>,
    rule: &'static str,
    message: &'static str,
    findings: &mut Vec<Finding>,
) {
    let start_trimmed = trim_span(source, start_span.clone());
    let lines_trimmed = trim_span(source, lines_span.clone());
    let start = byte_to_line_column(source, start_trimmed.start);
    let range_start = byte_to_line_column(source, lines_trimmed.start).line;
    let range_end_offset = lines_trimmed.end.saturating_sub(1).max(lines_trimmed.start);
    let range_end = byte_to_line_column(source, range_end_offset).line;

    findings.push(Finding {
        category: Category::Dependencies,
        rule,
        message,
        start,
        lines: vec![(range_start, range_end)],
    });
}

fn dependency_span(source: &str, key: &Key, item: &Item) -> Range<usize> {
    let mut range = merge_spans(key.span(), item.span());

    if let Some(fields) = DepFields::from_item(item) {
        for field_name in fields.keys() {
            if let Some((field_key, field_item)) = fields.get_key_value(field_name) {
                range = merge_spans(range, field_key.span());
                range = merge_spans(range, field_item.span());
            }
        }
    }

    trim_span(source, range.unwrap_or(0..0))
}

fn field_span(source: &str, key: &Key, item: &Item) -> Range<usize> {
    let range = merge_spans(key.span(), item.span()).unwrap_or(0..0);

    trim_span(source, range)
}

fn merge_spans(left: Option<Range<usize>>, right: Option<Range<usize>>) -> Option<Range<usize>> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.start.min(b.start)..a.end.max(b.end)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn trim_span(source: &str, range: Range<usize>) -> Range<usize> {
    let start = range.start.min(source.len());
    let end = range.end.min(source.len()).max(start);
    let slice = &source[start..end];
    let leading = slice.len() - slice.trim_start().len();
    let trimmed = slice[leading..].trim_end();

    (start + leading)..(start + leading + trimmed.len())
}

fn byte_to_line_column(source: &str, byte_offset: usize) -> LineColumn {
    let clamped = byte_offset.min(source.len());
    let prefix = &source[..clamped];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
    let column = prefix[line_start..].chars().count();

    LineColumn { line, column }
}

fn parse_toml<'a>(path: &Path, source: &'a str) -> Result<Document<&'a str>, Box<dyn Error>> {
    Document::parse(source).map_err(|error| {
        let location = error
            .span()
            .map(|span| byte_to_line_column(source, span.start))
            .unwrap_or(LineColumn { line: 1, column: 0 });

        format!(
            "{}:{}:{}: syntax: {}",
            path.display(),
            location.line,
            location.column + 1,
            error.message()
        )
        .into()
    })
}

fn find_workspace_root(
    manifest_path: &Path,
    staged_root: Option<&Path>,
    load_staged: StagedLoader<'_>,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    if let Some(root) = staged_root {
        if let Some(content) = read_manifest(root, Path::new("Cargo.toml"), true, load_staged)?
            && is_workspace_manifest(&content)
        {
            return Ok(Some(root.to_path_buf()));
        }

        return Ok(None);
    }

    let absolute = if manifest_path.is_absolute() {
        manifest_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(manifest_path)
    };

    let mut current = absolute.parent();

    while let Some(directory) = current {
        let candidate = directory.join("Cargo.toml");

        if candidate.is_file() {
            let content = fs::read_to_string(&candidate)?;

            if is_workspace_manifest(&content) {
                return Ok(Some(directory.to_path_buf()));
            }
        }

        current = directory.parent();
    }

    Ok(None)
}

fn is_workspace_manifest(source: &str) -> bool {
    Document::parse(source).is_ok_and(|document| document.as_table().contains_key("workspace"))
}

fn load_workspace_context(
    root: &Path,
    staged_root: Option<&Path>,
    load_staged: StagedLoader<'_>,
) -> Result<WorkspaceContext, Box<dyn Error>> {
    let staged = staged_root.is_some();
    let Some(root_source) = read_manifest(root, Path::new("Cargo.toml"), staged, load_staged)?
    else {
        return Ok(WorkspaceContext::default());
    };

    let document = parse_toml(&root.join("Cargo.toml"), &root_source)?;
    let root_table = document.as_table();

    let mut context = WorkspaceContext::default();

    if let Some(name) = root_table
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|package| package.get("name"))
        .and_then(Item::as_str)
    {
        context.members.insert(name.to_owned());
    }

    let Some(workspace_table) = root_table.get("workspace").and_then(Item::as_table) else {
        return Ok(context);
    };

    let excludes = string_array(workspace_table.get("exclude"));
    let member_patterns = string_array(workspace_table.get("members"));

    for pattern in &member_patterns {
        for member_dir in expand_member_pattern(root, pattern)? {
            if excludes
                .iter()
                .any(|exclude| glob_matches(exclude, &member_dir))
            {
                continue;
            }

            let manifest_rel = Path::new(&member_dir).join("Cargo.toml");

            if let Some(member_source) = read_manifest(root, &manifest_rel, staged, load_staged)?
                && let Ok(member_doc) = Document::parse(member_source.as_str())
                && let Some(name) = member_doc
                    .as_table()
                    .get("package")
                    .and_then(Item::as_table_like)
                    .and_then(|package| package.get("name"))
                    .and_then(Item::as_str)
            {
                context.members.insert(name.to_owned());
            }
        }
    }

    if let Some(deps) = workspace_table.get("dependencies").and_then(Item::as_table) {
        for (dep_key, item) in deps.iter() {
            let Some(table) = item.as_table_like() else {
                continue;
            };

            if let Some(package) = table.get("package").and_then(Item::as_str) {
                context
                    .workspace_dep_packages
                    .insert(dep_key.to_owned(), package.to_owned());
            } else if let Some(path) = table.get("path").and_then(Item::as_str) {
                let manifest_rel = Path::new(path).join("Cargo.toml");

                if let Some(dep_source) = read_manifest(root, &manifest_rel, staged, load_staged)?
                    && let Ok(dep_doc) = Document::parse(dep_source.as_str())
                    && let Some(name) = dep_doc
                        .as_table()
                        .get("package")
                        .and_then(Item::as_table_like)
                        .and_then(|package| package.get("name"))
                        .and_then(Item::as_str)
                {
                    context
                        .workspace_dep_packages
                        .insert(dep_key.to_owned(), name.to_owned());
                }
            }
        }
    }

    Ok(context)
}

fn read_manifest(
    root: &Path,
    relative: &Path,
    staged: bool,
    load_staged: StagedLoader<'_>,
) -> Result<Option<String>, Box<dyn Error>> {
    if staged {
        let git_path = relative.to_string_lossy().replace('\\', "/");

        if let Some(content) = load_staged(&git_path)? {
            return Ok(Some(content));
        }
    }

    let path = root.join(relative);

    if path.is_file() {
        Ok(Some(fs::read_to_string(path)?))
    } else {
        Ok(None)
    }
}

fn string_array(item: Option<&Item>) -> Vec<String> {
    let Some(array) = item.and_then(Item::as_array) else {
        return Vec::new();
    };

    array
        .iter()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect()
}

fn expand_member_pattern(root: &Path, pattern: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let normalized = pattern.replace('\\', "/");

    if !normalized.contains(['*', '?']) {
        return Ok(vec![normalized]);
    }

    let mut matches = Vec::new();

    collect_matching_dirs(root, Path::new(""), &normalized, &mut matches)?;

    Ok(matches)
}

fn collect_matching_dirs(
    root: &Path,
    relative: &Path,
    pattern: &str,
    matches: &mut Vec<String>,
) -> Result<(), Box<dyn Error>> {
    let current = root.join(relative);

    if !current.is_dir() {
        return Ok(());
    }

    for entry in fs::read_dir(&current)? {
        let entry = entry?;
        let name = entry.file_name();

        if name == "target" || name == ".git" || !entry.file_type()?.is_dir() {
            continue;
        }

        let next = if relative.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            relative.join(&name)
        };

        let next_str = next.to_string_lossy().replace('\\', "/");

        if glob_matches(pattern, &next_str) {
            matches.push(next_str);
        } else if next.components().count() < pattern.split('/').count() {
            collect_matching_dirs(root, &next, pattern, matches)?;
        }
    }

    Ok(())
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern_segments: Vec<&str> = pattern.split('/').collect();
    let text_segments: Vec<&str> = text.split('/').collect();

    if pattern_segments.len() != text_segments.len() {
        return false;
    }

    pattern_segments
        .iter()
        .zip(text_segments.iter())
        .all(|(pat, seg)| wildcard_match(pat, seg))
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star = None;
    let mut match_idx = 0;

    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(star_idx) = star {
            pi = star_idx + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }

    pi == pat.len()
}
