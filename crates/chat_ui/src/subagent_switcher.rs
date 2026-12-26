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
    SubagentSummary, UrlPrompt, collect_attention_subagent_ids, is_client_mcp_approval_option_id,
};
use nmd_ui::{
    ActiveTheme, Disableable, Divider, Icon, IconName, ScrollArea, StyledExt, Theme, UiSize,
    UiTone, h_between, h_stack, text_el, trunc_text, v_stack,
};

use crate::prompt_cards::PermissionRespondFn;
use crate::subagent_card::subagent_status_icon_for;
use crate::subagent_header::{SubagentActionFn, SubagentSelectFn, display_subagent_label};
use crate::utils::{section_count_header, stop_prop_button};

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

    let attention_ids = collect_attention_subagent_ids(
        props.pending_permissions,
        props.pending_questions,
        props.pending_url_elicitations,
    );
    let grouped_sections =
        group_subagent_tree(props.all_subagents, |id| attention_ids.contains(id));

    let on_select_main = handlers.on_select_main;

    let mut menu = ScrollArea::keyed("subagent-sheet-switcher-scroll")
        .max_h(px(420.0))
        .p(px(6.0))
        .child(
            h_stack(7.0)
                .id("subagent-switcher-main")
                .debug_selector(|| "subagent-switcher-main".to_string())
                .w_full()
                .pad_xy(8.0, 6.0)
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .on_click(move |_ev: &ClickEvent, window, cx| on_select_main(window, cx))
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
            .child(Divider::horizontal().margin_y(px(4.0)))
            .child(section_count_header(
                section_label,
                entries.len(),
                section_tone,
                8.0,
                3.0,
                theme,
            ));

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
            let on_select = Rc::clone(&handlers.on_select_subagent);

            let mut row = h_between()
                .id(SharedString::from(format!(
                    "subagent-switcher-item-{}",
                    item.subagent_id.as_str()
                )))
                .debug_selector(move || format!("subagent-switcher-item:{}", selector_id.as_str()))
                .gap(px(6.0))
                .w_full()
                .pad_xy(8.0, 6.0)
                .rounded(px(6.0))
                .cursor_pointer()
                .bg(if is_current {
                    theme.accent_soft
                } else if needs_attention {
                    theme.warn_soft.opacity(0.40)
                } else {
                    gpui::transparent_black()
                })
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    on_select(target_id.clone(), window, cx);
                })
                .child(
                    h_stack(6.0)
                        .flex_min_w_0()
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
                            trunc_text(12.5, theme.fg_primary, display_subagent_label(item, cx))
                                .font_weight(if is_current {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                }),
                        ),
                );

            if is_current {
                row = row.child(
                    Icon::new(IconName::Check)
                        .size(px(12.5))
                        .color(theme.accent),
                );
            }

            let mut node_block = v_stack(3.0).w_full().child(row);

            if let Some(perm) = props
                .pending_permissions
                .iter()
                .find(|p| p.subagent_id.as_ref() == Some(&item.subagent_id))
            {
                node_block = node_block.child(render_inline_permission_card(
                    &item.subagent_id,
                    perm,
                    props
                        .submitting_permissions
                        .contains(&perm.permission_request_id),
                    &handlers.on_permission_decision,
                    theme,
                    cx,
                ));
            }

            let wrapped: AnyElement = if *depth > 0 {
                div()
                    .pl(px((*depth as f32) * 14.0))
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
                text_el(
                    11.5,
                    theme.accent,
                    tr!(cx, "subagent.tree_show_more", count = remaining),
                )
                .id(SharedString::from(format!("tree-show-more-{group_kind:?}")))
                .pad_xy(8.0, 5.0)
                .rounded(px(6.0))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_ev: &ClickEvent, window, cx| on_expand(group_kind, window, cx)),
            );
        }
    }

    let menu_card = div()
        .debug_selector(|| "subagent-sheet-switcher-menu".to_string())
        .occlude()
        .w(px(340.0))
        .surface(12.0, theme.border_strong, theme.bg_popover)
        .shadow(theme.shadow_glass.clone())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(menu);

    div()
        .absolute()
        .top(px(46.0))
        .left(px(14.0))
        .child(menu_card)
        .into_any_element()
}

fn render_inline_permission_card(
    subagent_id: &SubagentId,
    perm: &PermissionPrompt,
    submitting: bool,
    on_permission_decision: &PermissionRespondFn,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let find_opt = |pred: fn(PermissionOptionType) -> bool, exclude_mcp: bool| {
        perm.options
            .iter()
            .find(|o| {
                pred(o.option_type)
                    && (!exclude_mcp || !is_client_mcp_approval_option_id(&o.option_id))
            })
            .map(|o| o.option_id.clone())
    };
    let approve_option = find_opt(|t| t == PermissionOptionType::AllowOnce, true)
        .or_else(|| find_opt(|t| t == PermissionOptionType::AllowAlways, true));

    let deny_option = find_opt(
        |t| {
            matches!(
                t,
                PermissionOptionType::RejectOnce | PermissionOptionType::RejectAlways
            )
        },
        false,
    );

    let mut actions = h_stack(6.0);

    if let Some(opt_id) = approve_option {
        let req_id = perm.permission_request_id.clone();
        let sub_id = subagent_id.clone();
        let on_decision = Rc::clone(on_permission_decision);

        actions = actions.child(
            stop_prop_button(
                SharedString::from(format!("tree-approve-{}", perm.permission_request_id)),
                tr!(cx, "subagent.tree_approve"),
                move |w, cx| {
                    on_decision(
                        req_id.clone(),
                        PermissionDecision::Selected {
                            option_id: opt_id.clone(),
                        },
                        w,
                        cx,
                    );
                },
            )
            .debug_selector(move || format!("subagent-tree-approve:{}", sub_id.as_str()))
            .primary()
            .size(UiSize::Xs)
            .disabled(submitting),
        );
    }

    let req_id_deny = perm.permission_request_id.clone();
    let deny_sub_id = subagent_id.clone();
    let on_deny = Rc::clone(on_permission_decision);

    actions = actions.child(
        stop_prop_button(
            SharedString::from(format!("tree-deny-{}", perm.permission_request_id)),
            tr!(cx, "subagent.tree_deny"),
            move |w, cx| {
                let decision = deny_option
                    .as_ref()
                    .map_or(PermissionDecision::Cancelled, |id| {
                        PermissionDecision::Selected {
                            option_id: id.clone(),
                        }
                    });

                on_deny(req_id_deny.clone(), decision, w, cx);
            },
        )
        .debug_selector(move || format!("subagent-tree-deny:{}", deny_sub_id.as_str()))
        .danger()
        .size(UiSize::Xs)
        .disabled(submitting),
    );

    v_stack(5.0)
        .mx(px(4.0))
        .mb(px(3.0))
        .pad_xy(8.0, 6.0)
        .surface(8.0, theme.warn.opacity(0.42), theme.warn_soft)
        .child(
            trunc_text(11.5, theme.fg_primary, perm.title.clone()).font_weight(FontWeight::MEDIUM),
        )
        .child(actions)
        .into_any_element()
}

/// Groups a flattened subagent tree into ordered status buckets:
/// `NeedsAttention -> Working -> Completed -> Cancelled`.
pub fn group_subagent_tree(
    all_subagents: &[SubagentSummary],
    has_attention: impl Fn(&SubagentId) -> bool,
) -> Vec<(SubagentTreeGroup, Vec<(&SubagentSummary, usize)>)> {
    let mut buckets = [
        (SubagentTreeGroup::NeedsAttention, Vec::new()),
        (SubagentTreeGroup::Working, Vec::new()),
        (SubagentTreeGroup::Completed, Vec::new()),
        (SubagentTreeGroup::Cancelled, Vec::new()),
    ];

    for (summary, depth) in flatten_subagent_tree(all_subagents) {
        let idx = if has_attention(&summary.subagent_id) {
            0
        } else if summary.status.is_active() {
            1
        } else if matches!(
            summary.status,
            SubagentStatus::Stopped | SubagentStatus::Failed
        ) {
            3
        } else {
            2
        };

        buckets[idx].1.push((summary, depth));
    }

    buckets.into()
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
    use crate::utils::test_subagent_summary;

    #[test]
    fn flatten_subagent_tree_orders_nested_hierarchy_and_guards_cycles() {
        let items = vec![
            test_subagent_summary("root-1", None, "Root 1", SubagentStatus::Unknown),
            test_subagent_summary(
                "child-1",
                Some("root-1"),
                "Child 1",
                SubagentStatus::Unknown,
            ),
            test_subagent_summary(
                "grand-1",
                Some("child-1"),
                "Grand 1",
                SubagentStatus::Unknown,
            ),
            test_subagent_summary("root-2", None, "Root 2", SubagentStatus::Unknown),
            test_subagent_summary("cyc-a", Some("cyc-b"), "Cycle A", SubagentStatus::Unknown),
            test_subagent_summary("cyc-b", Some("cyc-a"), "Cycle B", SubagentStatus::Unknown),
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
        let items = vec![
            test_subagent_summary("sa-done", None, "Completed", SubagentStatus::Completed),
            test_subagent_summary("sa-stop", None, "Stopped", SubagentStatus::Stopped),
            test_subagent_summary("sa-work", None, "Working", SubagentStatus::Running),
            test_subagent_summary("sa-att", None, "Needs approval", SubagentStatus::Running),
        ];

        let att_id = SubagentId::from("sa-att");
        let grouped = group_subagent_tree(&items, |id| id == &att_id);

        assert_eq!(grouped.len(), 4);

        for (idx, (kind, expected_id)) in [
            (SubagentTreeGroup::NeedsAttention, "sa-att"),
            (SubagentTreeGroup::Working, "sa-work"),
            (SubagentTreeGroup::Completed, "sa-done"),
            (SubagentTreeGroup::Cancelled, "sa-stop"),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(grouped[idx].0, kind);
            assert_eq!(grouped[idx].1.len(), 1);
            assert_eq!(grouped[idx].1[0].0.subagent_id.as_str(), expected_id);
        }
    }

    #[test]
    fn group_subagent_tree_uses_shared_attention_sources_including_url_elicitations() {
        use nmd_protocol::chat::{QuestionPromptDeliveryMode, QuestionPromptSource};
        use nmd_protocol::fixtures::question_prompt;

        let items = vec![
            test_subagent_summary("sa-url", None, "Auth Worker", SubagentStatus::Running),
            test_subagent_summary("sa-async", None, "Async Worker", SubagentStatus::Running),
        ];

        let async_q = QuestionPrompt {
            delivery_mode: QuestionPromptDeliveryMode::Async,
            source_message_id: Some("msg-1".into()),
            subagent_id: Some(SubagentId::from("sa-async")),
            ..question_prompt("q-async", QuestionPromptSource::AsyncMessage, Vec::new())
        };

        let url_prompt = UrlPrompt {
            elicitation_request_id: "req-url-1".to_string(),
            elicitation_id: "url-1".to_string(),
            tool_call_id: None,
            message: "Sign in".to_string(),
            url: "https://example.com/login".to_string(),
            display_host: "example.com".to_string(),
            subagent_id: Some(SubagentId::from("sa-url")),
            subagent_label: Some("Auth Worker".to_string()),
        };

        let attention_ids = collect_attention_subagent_ids(&[], &[async_q], &[url_prompt]);
        let grouped = group_subagent_tree(&items, |id| attention_ids.contains(id));

        assert_eq!(grouped[0].0, SubagentTreeGroup::NeedsAttention);
        assert_eq!(grouped[0].1.len(), 1);
        assert_eq!(grouped[0].1[0].0.subagent_id.as_str(), "sa-url");
        assert_eq!(grouped[1].0, SubagentTreeGroup::Working);
        assert_eq!(grouped[1].1.len(), 1);
        assert_eq!(grouped[1].1[0].0.subagent_id.as_str(), "sa-async");
    }
}
