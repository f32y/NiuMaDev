//! `WorkspaceTrust` repository-script review and approval modal.

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use nmd_base::format::format_byte_size;
use nmd_i18n::tr;
use nmd_protocol::trust::{InspectedRepoScriptFile, RepoScriptApprovalMode, RepoScriptFileStatus};
use nmd_ui::{
    ActiveTheme, Badge, Button, HorizontalScrollArea, IconName, ModalDialog,
    OVERLAY_PRIORITY_DIALOG, ScrollArea, UiSize, UiTone, tooltip_text,
};

use super::{CopyCommandFn, TrustApproveFn, TrustSelectFileFn, WindowActionFn};

pub struct TrustModalHandlers {
    pub on_select_file: TrustSelectFileFn,
    pub on_copy_file: CopyCommandFn,
    pub on_approve: TrustApproveFn,
    pub on_continue_without: WindowActionFn,
    pub on_cancel: WindowActionFn,
}

/// Display data required to render the `WorkspaceTrust` repository-script approval modal.
#[derive(Clone, Copy)]
pub struct WorkspaceTrustModalData<'a> {
    pub workspace_name: &'a str,
    pub provider_name: &'a str,
    pub bundle_hash: &'a str,
    pub previously_approved: bool,
    pub files: &'a [InspectedRepoScriptFile],
}

/// Renders the `WorkspaceTrust` modal dialog when a workspace contains unapproved repo scripts.
pub fn render_workspace_trust_modal(
    pending: WorkspaceTrustModalData<'_>,
    selected_file_index: usize,
    open: bool,
    handlers: TrustModalHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let subtitle = if pending.previously_approved {
        tr!(
            cx,
            "prompt.trust_changed_subtitle",
            workspace = pending.workspace_name
        )
    } else {
        tr!(
            cx,
            "prompt.trust_subtitle",
            workspace = pending.workspace_name,
            provider = pending.provider_name
        )
    };

    let active_index = if pending.files.is_empty() {
        0
    } else {
        selected_file_index.min(pending.files.len() - 1)
    };

    let mut tab_strip = div().flex().items_center().gap(px(6.0)).pb(px(4.0));

    for (idx, file) in pending.files.iter().enumerate() {
        let is_selected = idx == active_index;
        let on_select = Rc::clone(&handlers.on_select_file);

        let tab_bg = if is_selected {
            theme.accent_soft
        } else {
            theme.bg_control
        };

        let tab_border = if is_selected {
            theme.accent_border
        } else {
            theme.border_subtle
        };

        let tab_fg = if is_selected {
            theme.fg_primary
        } else {
            theme.fg_secondary
        };

        let hover_bg = theme.bg_control_hover;

        let dot_color = match file.status {
            RepoScriptFileStatus::New => theme.warn,
            RepoScriptFileStatus::Modified => theme.danger,
            RepoScriptFileStatus::Unchanged => theme.fg_muted,
        };

        let short_name = file
            .display_path
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(file.display_path.as_str())
            .to_string();

        tab_strip = tab_strip.child(
            div()
                .id(SharedString::from(format!("trust-file-tab-{idx}")))
                .debug_selector(move || format!("trust-file-tab:{idx}"))
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(tab_border)
                .bg(tab_bg)
                .text_size(px(12.0))
                .font_weight(if is_selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(tab_fg)
                .cursor_pointer()
                .hover(move |style| {
                    if is_selected {
                        style
                    } else {
                        style.bg(hover_bg)
                    }
                })
                .tooltip(tooltip_text(file.display_path.clone()))
                .on_click(move |_event, window, cx| {
                    on_select(idx, window, cx);
                })
                .child(div().size(px(6.0)).rounded_full().bg(dot_color))
                .child(short_name),
        );
    }

    let mut body = div().flex().flex_col().gap(px(10.0));

    if !pending.files.is_empty() {
        body = body.child(HorizontalScrollArea::new("workspace-trust-tabs").child(tab_strip));
    }

    if let Some(file) = pending.files.get(active_index) {
        let (status_label, tone) = match file.status {
            RepoScriptFileStatus::New => (tr!(cx, "prompt.trust_status_new"), UiTone::Warn),
            RepoScriptFileStatus::Modified => {
                (tr!(cx, "prompt.trust_status_modified"), UiTone::Danger)
            }
            RepoScriptFileStatus::Unchanged => {
                (tr!(cx, "prompt.trust_status_unchanged"), UiTone::Neutral)
            }
        };

        let short_sha = short_digest(&file.sha256);
        let full_sha = file.sha256.clone();
        let copy_content = file.content.clone();
        let on_copy = Rc::clone(&handlers.on_copy_file);

        let meta_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .debug_selector(|| "trust-file-path".to_string())
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(file.display_path.clone()),
                    )
                    .child(Badge::new(status_label).tone(tone)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("trust-file-sha256")
                            .debug_selector(|| "trust-file-sha256".to_string())
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(theme.bg_control)
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .tooltip(tooltip_text(full_sha))
                            .child(tr!(cx, "prompt.trust_sha256_label", hash = short_sha)),
                    )
                    .child(
                        div()
                            .debug_selector(|| "trust-copy-file-btn".to_string())
                            .child(
                                Button::new("trust-copy-file", tr!(cx, "common.copy"))
                                    .size(UiSize::Xs)
                                    .ghost()
                                    .icon(IconName::Copy)
                                    .tooltip(tooltip_text(tr!(cx, "prompt.trust_copy_file")))
                                    .on_click(move |_event, window, cx| {
                                        on_copy(copy_content.clone(), window, cx);
                                    }),
                            ),
                    ),
            );

        let preview_text: SharedString = if file.content.is_empty() {
            tr!(cx, "prompt.trust_empty_file")
        } else {
            SharedString::from(file.content.clone())
        };

        let mut preview_box = div()
            .flex()
            .flex_col()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_code)
            .overflow_hidden()
            .child(
                ScrollArea::keyed("workspace-trust-preview")
                    .debug_selector(|| "trust-file-preview".to_string())
                    .max_h(px(280.0))
                    .px(px(12.0))
                    .py(px(10.0))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.5))
                            .line_height(px(16.5))
                            .text_color(if file.content.is_empty() {
                                theme.fg_muted
                            } else {
                                theme.fg_secondary
                            })
                            .child(preview_text),
                    ),
            );

        if file.truncated {
            let size_label = format_byte_size(file.byte_size);

            preview_box = preview_box.child(
                div()
                    .debug_selector(|| "trust-file-truncated".to_string())
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(
                        cx,
                        "prompt.trust_truncated_notice",
                        size = size_label.as_str()
                    )),
            );
        }

        body = body.child(meta_row).child(preview_box);
    }

    if !pending.bundle_hash.is_empty() {
        let short_bundle = short_digest(pending.bundle_hash);
        let full_bundle = pending.bundle_hash.to_string();

        body = body.child(
            div()
                .id("trust-bundle-hash")
                .debug_selector(|| "trust-bundle-hash".to_string())
                .flex()
                .items_center()
                .gap(px(6.0))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .tooltip(tooltip_text(full_bundle))
                .child(tr!(
                    cx,
                    "prompt.trust_bundle_hash_label",
                    hash = short_bundle,
                    count = pending.files.len()
                )),
        );
    }

    let cancel_close = Rc::clone(&handlers.on_cancel);
    let cancel_btn = Rc::clone(&handlers.on_cancel);
    let continue_btn = Rc::clone(&handlers.on_continue_without);
    let approve_hash = Rc::clone(&handlers.on_approve);
    let approve_always = Rc::clone(&handlers.on_approve);

    let footer = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .child(
            Button::new("trust-cancel", tr!(cx, "common.cancel"))
                .debug_selector(|| "trust-cancel-btn".to_string())
                .size(UiSize::Sm)
                .ghost()
                .on_click(move |_event, window, cx| cancel_btn(window, cx)),
        )
        .child(
            Button::new("trust-without", tr!(cx, "prompt.trust_continue_without"))
                .debug_selector(|| "trust-without-btn".to_string())
                .size(UiSize::Sm)
                .secondary()
                .on_click(move |_event, window, cx| continue_btn(window, cx)),
        )
        .child(
            Button::new("trust-always", tr!(cx, "prompt.trust_always"))
                .debug_selector(|| "trust-always-btn".to_string())
                .size(UiSize::Sm)
                .secondary()
                .on_click(move |_event, window, cx| {
                    approve_always(RepoScriptApprovalMode::Always, window, cx);
                }),
        )
        .child(
            Button::new("trust-approve", tr!(cx, "prompt.trust_approve_hash"))
                .debug_selector(|| "trust-approve-btn".to_string())
                .size(UiSize::Sm)
                .primary()
                .on_click(move |_event, window, cx| {
                    approve_hash(RepoScriptApprovalMode::Hash, window, cx);
                }),
        );

    ModalDialog::new("workspace-trust-modal")
        .title(tr!(cx, "prompt.trust_title"))
        .subtitle(subtitle)
        .width(px(640.0))
        .priority(OVERLAY_PRIORITY_DIALOG)
        .open(open)
        .body(body)
        .footer(footer)
        .on_close(move |window, cx| {
            cancel_close(window, cx);
        })
        .into_any_element()
}

fn short_digest(hex: &str) -> &str {
    let end = hex.len().min(12);

    &hex[..end]
}
