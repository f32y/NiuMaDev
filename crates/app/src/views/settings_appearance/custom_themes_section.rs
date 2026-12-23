//! Custom JSON theme import, template copy, and theme directory management section.

use std::fs;

use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, FileDialogFilter, FontWeight,
    IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Window, div, px,
};
use nmd_i18n::tr;
use nmd_ui::{ActiveTheme, Button, IconButton, IconName, SettingGroup, TextAreaView, UiSize};

use super::super::ShellOverlayState;
use super::super::settings_dialog::SettingsSection;
use super::super::settings_helpers::{
    OverlayToastExt, observe_section_theme_and_locale, pick_single_path,
};
use crate::app_state::AppState;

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
    _subscriptions: Vec<Subscription>,
}

impl CustomThemesSection {
    pub(super) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme_json_input = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(6)
                .max_lines(12)
                .placeholder(tr!(cx, "settings.custom_theme_json_placeholder"))
        });

        let mut last_data_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            if !this.overlays.read(cx).is_settings_section_active(
                super::super::settings_dialog::SettingsSection::Appearance,
            ) {
                return;
            }

            let data_rev = store.read(cx).settings_revision();

            if data_rev == last_data_revision {
                return;
            }

            last_data_revision = data_rev;

            cx.notify();
        });

        let [theme_sub, locale_sub] =
            observe_section_theme_and_locale(&overlays, SettingsSection::Appearance, cx);

        Self {
            store,
            overlays,
            theme_json_open: false,
            theme_json_input,
            theme_json_error: None,
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    pub(super) fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        if self.theme_json_open {
            self.theme_json_open = false;
            self.theme_json_error = None;

            cx.notify();
        }
    }

    pub(super) fn has_active_submodal(&self) -> bool {
        self.theme_json_open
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
                let import_task = cx.background_executor().spawn(async move {
                    let raw = fs::read_to_string(&path).map_err(|err| err.to_string())?;

                    bridge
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

        let bridge = self.store.read(cx).runtime().clone();

        let import_task = cx
            .background_executor()
            .spawn(async move { bridge.import_custom_theme(&raw).map_err(|e| e.to_string()) });

        cx.spawn(async move |weak, cx| {
            let result = import_task.await;

            let _ = weak.update(cx, |this, cx| match result {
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
            });
        })
        .detach();
    }

    fn render_custom_themes_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let custom_themes = store.custom_themes().to_vec();
        let themes_dir = store.runtime().themes_dir();

        let actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(8.0))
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
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        CUSTOM_THEME_TEMPLATE.to_string(),
                    ));

                    let title = tr!(cx, "settings.custom_theme_template_copied");

                    this.overlays.toast_ok(title, None, cx);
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

                    let create_task = cx.background_executor().spawn(async move {
                        let _ = fs::create_dir_all(&dir);

                        dir
                    });

                    cx.spawn(async move |cx| {
                        let dir = create_task.await;

                        cx.update(|cx| {
                            cx.reveal_path(&dir);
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
                            .background_executor()
                            .spawn(async move { bridge.list_custom_themes() });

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

        let mut body = div().flex().flex_col().gap(px(10.0)).child(actions);

        if self.theme_json_open {
            let mut drawer = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(10.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.bg_frame)
                .child(self.theme_json_input.clone());

            if let Some(error) = &self.theme_json_error {
                drawer = drawer.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.danger)
                        .child(error.clone()),
                );
            }

            drawer = drawer.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        Button::new("settings-cancel-theme-json", tr!(cx, "common.cancel"))
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.theme_json_open = false;
                                this.theme_json_error = None;

                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("settings-submit-theme-json", tr!(cx, "common.import"))
                            .size(UiSize::Xs)
                            .primary()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.import_theme_from_json(cx);
                            })),
                    ),
            );

            body = body.child(drawer);
        }

        if custom_themes.is_empty() {
            body = body.child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "settings.custom_themes_empty")),
            );
        } else {
            let mut chips = div().flex().items_center().flex_wrap().gap(px(8.0));

            for (index, custom) in custom_themes.into_iter().enumerate() {
                let theme_id = custom.id.clone();
                let theme_name = custom.name.clone();

                chips = chips.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .pl(px(10.0))
                        .pr(px(4.0))
                        .py(px(4.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_control)
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(custom.name),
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

                                    let delete_task = cx.background_executor().spawn({
                                        let delete_id = delete_id.clone();

                                        async move {
                                            bridge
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
            .row(div().px(px(16.0)).py(px(12.0)).child(body))
            .into_any_element()
    }
}

impl Render for CustomThemesSection {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_custom_themes_section(cx)
    }
}
