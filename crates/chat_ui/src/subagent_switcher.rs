//! Hierarchical subagent tree grouping/flattening algorithms and the interactive tree switcher
//! dropdown menu with inline permission approvals.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_base::id::SubagentId;
use nmd_i18n::tr;
use nmd_protocol::chat::{
    PermissionDecision, PermissionOptionType, PermissionPrompt, QuestionPrompt, SubagentStatus,
    SubagentSummary, UrlPrompt, is_client_mcp_approval_option_id,
};
use nmd_ui::{ActiveTheme, Badge, Button, Disableable, Icon, IconName, ScrollArea, UiSize, UiTone};

use crate::prompt_cards::PermissionRespondFn;
use crate::subagent_card::subagent_status_icon_for;
use crate::subagent_header::{SubagentActionFn, SubagentSelectFn, display_subagent_label};

const MAX_SWITCHER_DEPTH: usize = 8;
const TREE_SECTION_VISIBLE_LIMIT: usize = 8;

pub type SubagentGroupExpandFn = Rc<dyn Fn(SubagentTreeGroup, &mut Window, &mut App)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentTreeGroup {
    NeedsAttention,
    Working,
    Completed,
    Cancelled,
}

impl SubagentTreeGroup {
    const fn bit(self) -> u8 {
        match self {
            Self::NeedsAttention => 1 << 0,
            Self::Working => 1 << 1,
            Self::Completed => 1 << 2,
            Self::Cancelled => 1 << 3,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubagentTreeGroupSet(u8);

impl SubagentTreeGroupSet {
    pub const fn contains(self, group: SubagentTreeGroup) -> bool {
        (self.0 & group.bit()) != 0
    }

    pub fn insert(&mut self, group: SubagentTreeGroup) {
        self.0 |= group.bit();
    }
}

pub struct SubagentSwitcherProps<'a> {
    pub active_subagent_id: &'a SubagentId,
    pub all_subagents: &'a [SubagentSummary],
    pub pending_permissions: &'a [PermissionPrompt],
    pub pending_questions: &'a [QuestionPrompt],
    pub pending_url_elicitations: &'a [UrlPrompt],
    pub submitting_permissions: &'a HashSet<String>,
    pub expanded_tree_sections: SubagentTreeGroupSet,
}

pub struct SubagentSwitcherHandlers {
    pub on_select_main: SubagentActionFn,
    pub on_select_subagent: SubagentSelectFn,
    pub on_permission_decision: PermissionRespondFn,
    pub on_expand_section: SubagentGroupExpandFn,
}

pub fn render_subagent_tree_switcher(
    props: &SubagentSwitcherProps<'_>,
    handlers: SubagentSwitcherHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let hover_bg = theme.bg_control_hover;

    let grouped_sections = group_subagent_tree(props.all_subagents, |id| {
        props
            .pending_permissions
            .iter()
            .any(|p| p.subagent_id.as_ref() == Some(id))
            || props
                .pending_questions
                .iter()
                .filter(|q| q.blocks_turn())
                .any(|q| q.subagent_id.as_ref() == Some(id))
            || props
                .pending_url_elicitations
                .iter()
                .any(|u| u.subagent_id.as_ref() == Some(id))
    });

    let on_select_main = handlers.on_select_main;

    let mut menu = ScrollArea::keyed("subagent-sheet-switcher-scroll")
        .max_h(px(420.0))
        .p(px(6.0))
        .child(
            div()
                .id("subagent-switcher-main")
                .debug_selector(|| "subagent-switcher-main".to_string())
                .flex()
                .items_center()
                .gap(px(7.0))
                .w_full()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    on_select_main(window, cx);
                })
                .child(
                    Icon::new(IconName::Bot)
                        .size(px(13.0))
                        .color(theme.fg_secondary),
                )
                .child(tr!(cx, "subagent.main_agent")),
        );

    for (group_kind, entries) in grouped_sections {
        if entries.is_empty() {
            continue;
        }

        let (section_label, section_tone) = match group_kind {
            SubagentTreeGroup::NeedsAttention => {
                (tr!(cx, "subagent.tree_needs_attention"), UiTone::Warn)
            }
            SubagentTreeGroup::Working => (tr!(cx, "subagent.tree_working"), UiTone::Accent),
            SubagentTreeGroup::Completed => (tr!(cx, "subagent.tree_completed"), UiTone::Ok),
            SubagentTreeGroup::Cancelled => (tr!(cx, "subagent.tree_cancelled"), UiTone::Neutral),
        };

        menu = menu
            .child(
                div()
                    .w_full()
                    .h(px(1.0))
                    .my(px(4.0))
                    .bg(theme.border_subtle),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(8.0))
                    .py(px(3.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_muted)
                            .child(section_label),
                    )
                    .child(Badge::new(entries.len().to_string()).tone(section_tone)),
            );

        let expanded = props.expanded_tree_sections.contains(group_kind);

        let visible_count = if expanded {
            entries.len()
        } else {
            entries.len().min(TREE_SECTION_VISIBLE_LIMIT)
        };

        for (item, depth) in entries.iter().take(visible_count) {
            let target_id = item.subagent_id.clone();
            let selector_id = item.subagent_id.clone();
            let is_current = &item.subagent_id == props.active_subagent_id;
            let needs_attention = group_kind == SubagentTreeGroup::NeedsAttention;
            let row_hover_bg = theme.bg_control_hover;
            let on_select = Rc::clone(&handlers.on_select_subagent);

            let mut row = div()
                .id(SharedString::from(format!(
                    "subagent-switcher-item-{}",
                    item.subagent_id.as_str()
                )))
                .debug_selector(move || format!("subagent-switcher-item:{}", selector_id.as_str()))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .w_full()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .bg(if is_current {
                    theme.accent_soft
                } else if needs_attention {
                    theme.warn_soft.opacity(0.40)
                } else {
                    gpui::transparent_black()
                })
                .hover(move |s| s.bg(row_hover_bg))
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    on_select(target_id.clone(), window, cx);
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .flex_1()
                        .child(subagent_status_icon_for(
                            SharedString::from(format!(
                                "subagent-tree-icon-{}",
                                item.subagent_id.as_str()
                            )),
                            item.status,
                            needs_attention,
                            false,
                            px(12.0),
                            theme,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.5))
                                .font_weight(if is_current {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(theme.fg_primary)
                                .child(display_subagent_label(item, cx)),
                        ),
                );

            if is_current {
                row = row.child(
                    Icon::new(IconName::Check)
                        .size(px(12.5))
                        .color(theme.accent),
                );
            }

            let mut node_block = div().flex().flex_col().gap(px(3.0)).w_full().child(row);

            if let Some(perm) = props
                .pending_permissions
                .iter()
                .find(|p| p.subagent_id.as_ref() == Some(&item.subagent_id))
            {
                let req_id_approve = perm.permission_request_id.clone();
                let req_id_deny = perm.permission_request_id.clone();

                let submitting = props
                    .submitting_permissions
                    .contains(&perm.permission_request_id);

                let approve_option = perm
                    .options
                    .iter()
                    .find(|o| {
                        o.option_type == PermissionOptionType::AllowOnce
                            && !is_client_mcp_approval_option_id(&o.option_id)
                    })
                    .or_else(|| {
                        perm.options.iter().find(|o| {
                            o.option_type == PermissionOptionType::AllowAlways
                                && !is_client_mcp_approval_option_id(&o.option_id)
                        })
                    })
                    .map(|o| o.option_id.clone());

                let deny_option = perm
                    .options
                    .iter()
                    .find(|o| {
                        matches!(
                            o.option_type,
                            PermissionOptionType::RejectOnce | PermissionOptionType::RejectAlways
                        )
                    })
                    .map(|o| o.option_id.clone());

                let mut actions = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

                if let Some(opt_id) = approve_option {
                    let req_id = req_id_approve.clone();
                    let sub_id = item.subagent_id.clone();
                    let on_decision = Rc::clone(&handlers.on_permission_decision);

                    actions = actions.child(
                        Button::new(
                            SharedString::from(format!(
                                "tree-approve-{}",
                                perm.permission_request_id
                            )),
                            tr!(cx, "subagent.tree_approve"),
                        )
                        .debug_selector(move || {
                            format!("subagent-tree-approve:{}", sub_id.as_str())
                        })
                        .primary()
                        .size(UiSize::Xs)
                        .disabled(submitting)
                        .on_click(move |_ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();

                            on_decision(
                                req_id.clone(),
                                PermissionDecision::Selected {
                                    option_id: opt_id.clone(),
                                },
                                window,
                                cx,
                            );
                        }),
                    );
                }

                let deny_sub_id = item.subagent_id.clone();
                let on_deny = Rc::clone(&handlers.on_permission_decision);

                actions = actions.child(
                    Button::new(
                        SharedString::from(format!("tree-deny-{}", perm.permission_request_id)),
                        tr!(cx, "subagent.tree_deny"),
                    )
                    .debug_selector(move || format!("subagent-tree-deny:{}", deny_sub_id.as_str()))
                    .danger()
                    .size(UiSize::Xs)
                    .disabled(submitting)
                    .on_click(move |_ev: &ClickEvent, window, cx| {
                        cx.stop_propagation();

                        let decision = match &deny_option {
                            Some(opt_id) => PermissionDecision::Selected {
                                option_id: opt_id.clone(),
                            },
                            None => PermissionDecision::Cancelled,
                        };

                        on_deny(req_id_deny.clone(), decision, window, cx);
                    }),
                );

                node_block = node_block.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .mx(px(4.0))
                        .mb(px(3.0))
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.warn.opacity(0.42))
                        .bg(theme.warn_soft)
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(perm.title.clone()),
                        )
                        .child(actions),
                );
            }

            let wrapped: AnyElement = if *depth > 0 {
                let indent_px = (*depth as f32) * 14.0;

                div()
                    .pl(px(indent_px))
                    .w_full()
                    .child(
                        div()
                            .pl(px(8.0))
                            .border_l_1()
                            .border_color(theme.border_subtle)
                            .w_full()
                            .child(node_block),
                    )
                    .into_any_element()
            } else {
                node_block.into_any_element()
            };

            menu = menu.child(wrapped);
        }

        if !expanded && entries.len() > TREE_SECTION_VISIBLE_LIMIT {
            let remaining = entries.len() - TREE_SECTION_VISIBLE_LIMIT;
            let on_expand = Rc::clone(&handlers.on_expand_section);

            menu = menu.child(
                div()
                    .id(SharedString::from(format!("tree-show-more-{group_kind:?}")))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.accent)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(move |_ev: &ClickEvent, window, cx| {
                        on_expand(group_kind, window, cx);
                    })
                    .child(tr!(cx, "subagent.tree_show_more", count = remaining)),
            );
        }
    }

    let menu_card = div()
        .debug_selector(|| "subagent-sheet-switcher-menu".to_string())
        .occlude()
        .w(px(340.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.bg_popover)
        .shadow(theme.shadow_glass.clone())
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(menu);

    div()
        .absolute()
        .top(px(46.0))
        .left(px(14.0))
        .child(menu_card)
        .into_any_element()
}

/// Groups a flattened subagent tree into ordered status buckets:
/// `NeedsAttention -> Working -> Completed -> Cancelled`.
pub fn group_subagent_tree(
    all_subagents: &[SubagentSummary],
    has_attention: impl Fn(&SubagentId) -> bool,
) -> Vec<(SubagentTreeGroup, Vec<(&SubagentSummary, usize)>)> {
    let flat = flatten_subagent_tree(all_subagents);

    let mut needs_attention = Vec::new();
    let mut working = Vec::new();
    let mut completed = Vec::new();
    let mut cancelled = Vec::new();

    for (summary, depth) in flat {
        let bucket = if has_attention(&summary.subagent_id) {
            SubagentTreeGroup::NeedsAttention
        } else if summary.status.is_active() {
            SubagentTreeGroup::Working
        } else if matches!(
            summary.status,
            SubagentStatus::Stopped | SubagentStatus::Failed
        ) {
            SubagentTreeGroup::Cancelled
        } else {
            SubagentTreeGroup::Completed
        };

        match bucket {
            SubagentTreeGroup::NeedsAttention => needs_attention.push((summary, depth)),
            SubagentTreeGroup::Working => working.push((summary, depth)),
            SubagentTreeGroup::Completed => completed.push((summary, depth)),
            SubagentTreeGroup::Cancelled => cancelled.push((summary, depth)),
        }
    }

    vec![
        (SubagentTreeGroup::NeedsAttention, needs_attention),
        (SubagentTreeGroup::Working, working),
        (SubagentTreeGroup::Completed, completed),
        (SubagentTreeGroup::Cancelled, cancelled),
    ]
}

/// Flattens a flat list of `SubagentSummary` into depth-indented preorder tree entries,
/// guarding against cycles and capping depth at `MAX_SWITCHER_DEPTH`.
pub fn flatten_subagent_tree(all_subagents: &[SubagentSummary]) -> Vec<(&SubagentSummary, usize)> {
    let known_ids: HashSet<&SubagentId> = all_subagents.iter().map(|s| &s.subagent_id).collect();

    let mut children_by_parent: HashMap<&SubagentId, Vec<&SubagentSummary>> = HashMap::new();
    let mut roots = Vec::new();

    for summary in all_subagents {
        match summary.parent_subagent_id.as_ref() {
            Some(parent_id)
                if known_ids.contains(parent_id) && parent_id != &summary.subagent_id =>
            {
                children_by_parent
                    .entry(parent_id)
                    .or_default()
                    .push(summary);
            }
            _ => roots.push(summary),
        }
    }

    let mut out = Vec::with_capacity(all_subagents.len());
    let mut visited = HashSet::with_capacity(all_subagents.len());

    for root in roots {
        visit_subagent_tree(root, 0, &children_by_parent, &mut visited, &mut out);
    }

    // Include any disconnected cycle entries so no subagent is hidden from the switcher.
    for summary in all_subagents {
        if !visited.contains(&summary.subagent_id) {
            visit_subagent_tree(summary, 0, &children_by_parent, &mut visited, &mut out);
        }
    }

    out
}

fn visit_subagent_tree<'a>(
    node: &'a SubagentSummary,
    depth: usize,
    children_by_parent: &HashMap<&'a SubagentId, Vec<&'a SubagentSummary>>,
    visited: &mut HashSet<&'a SubagentId>,
    out: &mut Vec<(&'a SubagentSummary, usize)>,
) {
    if !visited.insert(&node.subagent_id) {
        return;
    }

    out.push((node, depth.min(MAX_SWITCHER_DEPTH)));

    if depth >= MAX_SWITCHER_DEPTH {
        return;
    }

    if let Some(children) = children_by_parent.get(&node.subagent_id) {
        for child in children {
            visit_subagent_tree(child, depth + 1, children_by_parent, visited, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_summary(id: &str, parent: Option<&str>, label: &str) -> SubagentSummary {
        SubagentSummary {
            subagent_id: SubagentId::from(id),
            parent_subagent_id: parent.map(SubagentId::from),
            turn: 0,
            label: label.to_string(),
            agent_type: None,
            model: None,
            effort: None,
            status: SubagentStatus::Unknown,
            started_at_ms: 0,
            settled_at_ms: None,
            tokens: None,
            tool_count: None,
            current_operation: None,
            last_message: None,
            error: None,
            is_background: false,
            can_stop: false,
            has_transcript: true,
        }
    }

    #[test]
    fn flatten_subagent_tree_orders_nested_hierarchy_and_guards_cycles() {
        let items = vec![
            mk_summary("root-1", None, "Root 1"),
            mk_summary("child-1", Some("root-1"), "Child 1"),
            mk_summary("grand-1", Some("child-1"), "Grand 1"),
            mk_summary("root-2", None, "Root 2"),
            mk_summary("cyc-a", Some("cyc-b"), "Cycle A"),
            mk_summary("cyc-b", Some("cyc-a"), "Cycle B"),
        ];

        let flat: Vec<(&str, usize)> = flatten_subagent_tree(&items)
            .into_iter()
            .map(|(s, depth)| (s.subagent_id.as_str(), depth))
            .collect();

        assert_eq!(
            flat,
            vec![
                ("root-1", 0),
                ("child-1", 1),
                ("grand-1", 2),
                ("root-2", 0),
                ("cyc-a", 0),
                ("cyc-b", 1),
            ]
        );
    }

    #[test]
    fn group_subagent_tree_partitions_attention_working_completed_and_cancelled() {
        let mut att = mk_summary("sa-att", None, "Needs approval");

        att.status = SubagentStatus::Running;

        let mut work = mk_summary("sa-work", None, "Working");

        work.status = SubagentStatus::Running;

        let mut done = mk_summary("sa-done", None, "Completed");

        done.status = SubagentStatus::Completed;

        let mut stopped = mk_summary("sa-stop", None, "Stopped");

        stopped.status = SubagentStatus::Stopped;

        let items = vec![done, stopped, work, att];
        let att_id = SubagentId::from("sa-att");

        let grouped = group_subagent_tree(&items, |id| id == &att_id);

        assert_eq!(grouped.len(), 4);
        assert_eq!(grouped[0].0, SubagentTreeGroup::NeedsAttention);
        assert_eq!(grouped[0].1.len(), 1);
        assert_eq!(grouped[0].1[0].0.subagent_id.as_str(), "sa-att");

        assert_eq!(grouped[1].0, SubagentTreeGroup::Working);
        assert_eq!(grouped[1].1.len(), 1);
        assert_eq!(grouped[1].1[0].0.subagent_id.as_str(), "sa-work");

        assert_eq!(grouped[2].0, SubagentTreeGroup::Completed);
        assert_eq!(grouped[2].1.len(), 1);
        assert_eq!(grouped[2].1[0].0.subagent_id.as_str(), "sa-done");

        assert_eq!(grouped[3].0, SubagentTreeGroup::Cancelled);
        assert_eq!(grouped[3].1.len(), 1);
        assert_eq!(grouped[3].1[0].0.subagent_id.as_str(), "sa-stop");
    }
}
