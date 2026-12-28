//! Custom JSON theme import, template copy, and theme directory management section.

use std::fs;

use gpui::{
    AnyElement, AppContext, Context, Entity, FileDialogFilter, FontWeight, IntoElement,
    ParentElement, Render, SharedString, Styled, Subscription, Window, div, px,
};
use nmd_i18n::tr;
use nmd_ui::{
    ActiveTheme, Button, IconButton, IconName, InlineImportDrawer, SeqGuard, SettingGroup,
    StyledExt, TextAreaView, UiSize, h_stack, h_wrap, text_el, v_stack,
};

use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::app_actions::open_target;
use crate::views::settings_dialog::SettingsSection;
use crate::views::settings_helpers::observe_settings_section;
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::{copy_to_clipboard_toast, pick_single_path};

const CUSTOM_THEME_TEMPLATE: &str = r##"{
  "version": 1,
  "id": "my-custom-theme",
  "name": "My Custom Theme",
  "author": "You",
  "variants": {
    "light": {
      "colors": {
        "bgApp": "#F7F8FA",
        "bgSidebar": "#F0F2F5",
        "bgPanel": "#FFFFFF",
        "fgPrimary": "#111318",
        "accent": "#2F75C3"
      }
    },
    "dark": {
      "colors": {
        "bgApp": "#111318",
        "bgSidebar": "#0B0D11",
        "bgPanel": "#181B22",
        "fgPrimary": "#F3F4F6",
        "accent": "#4F8EF7"
      }
    }
  }
}
"##;

pub(super) struct CustomThemesSection {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    theme_json_open: bool,
    theme_json_input: Entity<TextAreaView>,
    theme_json_error: Option<SharedString>,
    import_seq: SeqGuard,
    _subscriptions: Vec<Subscription>,
}

impl CustomThemesSection {
    pub(super) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme_json_input = cx.new(|cx| {
            TextAreaView::with_lines(6, 12, tr!(cx, "settings.custom_theme_json_placeholder"), cx)
        });

        let subscriptions = observe_settings_section(
            &store,
            &overlays,
            SettingsSection::Appearance,
            cx,
            |_, _, _| {},
        );

        Self {
            store,
            overlays,
            theme_json_open: false,
            theme_json_input,
            theme_json_error: None,
            import_seq: SeqGuard::default(),
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        if self.theme_json_open {
            self.theme_json_open = false;
            self.theme_json_error = None;
            cx.notify();
        }
    }

    pub(super) fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.theme_json_open {
            self.theme_json_open = false;
            self.theme_json_error = None;
            cx.notify();
            return true;
        }

        false
    }

    fn import_theme_from_file(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let bridge = self.store.read(cx).runtime().clone();
        let overlays = self.overlays.clone();

        pick_single_path(
            true,
            false,
            tr!(cx, "settings.custom_theme_pick_file"),
            vec![FileDialogFilter {
                name: SharedString::new_static("Theme JSON"),
                extensions: vec![SharedString::new_static("json")],
            }],
            cx,
            move |_this, path, cx| {
                let import_task = cx.background_spawn(async move {
                    let raw = fs::read_to_string(&path).map_err(|err| err.to_string())?;
                    bridge
                        .themes()
                        .import_custom_theme(&raw)
                        .map_err(|err| err.to_string())
                });

                cx.spawn(async move |cx| {
                    let result = import_task.await;

                    cx.update(|cx| match result {
                        Ok(imported) => {
                            let theme = store.update(cx, |store, cx| {
                                store.apply_custom_theme_import(imported, cx)
                            });

                            let title = tr!(
                                cx,
                                "settings.custom_theme_imported",
                                name = theme.name.as_str()
                            );
                            overlays.toast_ok(title, None, cx);
                        }
                        Err(err) => {
                            let title = tr!(cx, "settings.custom_theme_import_failed");
                            overlays.toast_err(title, Some(SharedString::from(err)), cx);
                        }
                    });
                })
                .detach();
            },
        );
    }

    fn import_theme_from_json(&mut self, cx: &mut Context<Self>) {
        let raw = self.theme_json_input.read(cx).text().to_string();

        if raw.trim().is_empty() {
            self.theme_json_error = Some(tr!(cx, "settings.custom_theme_json_empty"));
            cx.notify();
            return;
        }

        let seq = self.import_seq.advance();
        let bridge = self.store.read(cx).runtime().clone();

        let import_task = cx.background_spawn(async move {
            bridge
                .themes()
                .import_custom_theme(&raw)
                .map_err(|e| e.to_string())
        });

        cx.spawn(async move |weak, cx| {
            let result = import_task.await;

            let _ = weak.update(cx, |this, cx| {
                if !this.import_seq.is_current(seq) {
                    return;
                }

                match result {
                    Ok(imported) => {
                        let theme = this.store.update(cx, |store, cx| {
                            store.apply_custom_theme_import(imported, cx)
                        });
                        this.theme_json_open = false;
                        this.theme_json_error = None;
                        this.theme_json_input.update(cx, |input, cx| {
                            input.set_text_and_emit("", None, cx);
                        });

                        let title = tr!(
                            cx,
                            "settings.custom_theme_imported",
                            name = theme.name.as_str()
                        );
                        this.overlays.toast_ok(title, None, cx);
                        cx.notify();
                    }
                    Err(err) => {
                        this.theme_json_error = Some(SharedString::from(err));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn render_custom_themes_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let custom_themes = store.custom_themes().to_vec();
        let themes_dir = store.runtime().themes().themes_dir().to_path_buf();

        let actions = h_wrap(8.0)
            .child(
                Button::new(
                    "settings-import-theme-file",
                    tr!(cx, "settings.custom_theme_import_file"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Plus)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.import_theme_from_file(cx);
                })),
            )
            .child(
                Button::new(
                    "settings-paste-theme-json",
                    tr!(cx, "settings.custom_theme_paste_json"),
                )
                .size(UiSize::Xs)
                .secondary()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.theme_json_open = !this.theme_json_open;
                    this.theme_json_error = None;
                    cx.notify();
                })),
            )
            .child(
                Button::new(
                    "settings-copy-theme-template",
                    tr!(cx, "settings.custom_theme_copy_template"),
                )
                .size(UiSize::Xs)
                .ghost()
                .icon(IconName::Copy)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    let title = tr!(cx, "settings.custom_theme_template_copied");
                    copy_to_clipboard_toast(&this.overlays, CUSTOM_THEME_TEMPLATE, title, cx);
                })),
            )
            .child(
                Button::new(
                    "settings-open-themes-folder",
                    tr!(cx, "settings.custom_theme_open_folder"),
                )
                .size(UiSize::Xs)
                .ghost()
                .icon(IconName::FolderOpen)
                .on_click(move |_event, _window, cx| {
                    let dir = themes_dir.clone();
                    let create_task = cx.background_spawn(async move {
                        let _ = fs::create_dir_all(&dir);
                        dir
                    });

                    cx.spawn(async move |cx| {
                        let dir = create_task.await;
                        let dir_str = dir.to_string_lossy().into_owned();
                        cx.update(|cx| {
                            open_target(&dir_str, true, None, None, cx);
                        });
                    })
                    .detach();
                }),
            )
            .child(
                IconButton::new("settings-refresh-themes", IconName::RefreshCw)
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        let bridge = this.store.read(cx).runtime().clone();
                        let store = this.store.clone();
                        let list_task = cx
                            .background_spawn(async move { bridge.themes().list_custom_themes() });

                        cx.spawn(async move |_weak, cx| {
                            let themes = list_task.await;
                            cx.update(|cx| {
                                store.update(cx, |store, cx| {
                                    store.set_custom_themes(themes, cx);
                                });
                            });
                        })
                        .detach();
                    })),
            );
        let mut body = v_stack(10.0).child(actions);

        if self.theme_json_open {
            body = body.child(
                InlineImportDrawer::new(self.theme_json_input.clone())
                    .strong_border(true)
                    .error(self.theme_json_error.clone())
                    .cancel_button(
                        "settings-cancel-theme-json",
                        tr!(cx, "common.cancel"),
                        cx.listener(|this, _event, _window, cx| {
                            this.theme_json_open = false;
                            this.theme_json_error = None;
                            cx.notify();
                        }),
                    )
                    .submit_button(
                        "settings-submit-theme-json",
                        tr!(cx, "common.import"),
                        false,
                        cx.listener(|this, _event, _window, cx| {
                            this.import_theme_from_json(cx);
                        }),
                    ),
            );
        }

        if custom_themes.is_empty() {
            body = body.child(text_el(
                12.5,
                theme.fg_muted,
                tr!(cx, "settings.custom_themes_empty"),
            ));
        } else {
            let mut chips = h_wrap(8.0);

            for (index, custom) in custom_themes.into_iter().enumerate() {
                let theme_id = custom.id.clone();
                let theme_name = custom.name.clone();

                chips = chips.child(
                    h_stack(6.0)
                        .pl(px(10.0))
                        .pr(px(4.0))
                        .py(px(4.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_control)
                        .child(
                            text_el(12.5, theme.fg_primary, custom.name)
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .child(
                            IconButton::new(("settings-delete-custom-theme", index), IconName::X)
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    let bridge = this.store.read(cx).runtime().clone();
                                    let store = this.store.clone();
                                    let overlays = this.overlays.clone();
                                    let delete_id = theme_id.clone();
                                    let deleted_name = theme_name.clone();

                                    let delete_task = cx.background_spawn({
                                        let delete_id = delete_id.clone();

                                        async move {
                                            bridge
                                                .themes()
                                                .delete_custom_theme(&delete_id)
                                                .map_err(|err| err.to_string())
                                        }
                                    });

                                    cx.spawn(async move |_weak, cx| {
                                        let res = delete_task.await;

                                        cx.update(|cx| match res {
                                            Ok(outcome) => {
                                                store.update(cx, |store, cx| {
                                                    store.apply_custom_theme_delete(
                                                        &delete_id, outcome, cx,
                                                    );
                                                });

                                                let title = tr!(
                                                    cx,
                                                    "settings.custom_theme_deleted",
                                                    name = deleted_name.as_str()
                                                );
                                                overlays.toast_info(title, None, cx);
                                            }
                                            Err(err) => {
                                                let title =
                                                    tr!(cx, "settings.custom_theme_delete_failed");

                                                overlays.toast_err(
                                                    title,
                                                    Some(SharedString::from(err)),
                                                    cx,
                                                );
                                            }
                                        });
                                    })
                                    .detach();
                                })),
                        ),
                );
            }

            body = body.child(chips);
        }

        SettingGroup::new()
            .title(tr!(cx, "settings.custom_themes"))
            .row(div().pad_xy(16.0, 12.0).child(body))
            .into_any_element()
    }
}

impl Render for CustomThemesSection {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_custom_themes_section(cx)
    }
}
