//! Provider model catalog curation, favorites, drag-and-drop ordering, and default model selector.

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, App, AppContext, Context, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Point, Render, SharedString, StatefulInteractiveElement, Styled, Window,
    div, px,
};
use nmd_base::id::ProviderId;
use nmd_i18n::{ActiveLocale, ResolvedLocale, tr};
use nmd_protocol::provider::ModelOptionDescriptor;
use nmd_storage::provider::{
    ModelThoughtLevelsPolicy, ProviderModelSettings, ThoughtLevelOption, format_thought_level_label,
};
use nmd_ui::{
    ActiveTheme, Banner, Button, Disableable, IconName, Select, SelectAlign, SelectOption, UiSize,
    UiTone,
};

use super::helpers::{collect_provider_effort_choices, compact_row_icon_button};
use super::{ActiveSelectMenu, PROVIDERS_SELECT_PRIORITY, ProviderDraft, ProvidersSettingsPanel};
use crate::app_state::ProviderModelNotice;

pub(super) struct ResolvedModelRow {
    pub(super) slug: String,
    pub(super) name: String,
    pub(super) is_discovered: bool,
    pub(super) is_favorite: bool,
    pub(super) is_hidden: bool,
    pub(super) options: Option<Vec<ModelOptionDescriptor>>,
}

pub(super) struct IndexedModelRow {
    pub(super) row: ResolvedModelRow,
    slug_lower: String,
    name_lower: String,
}

pub(super) struct ModelsSectionCache {
    provider_id: ProviderId,
    providers_revision: u64,
    draft_models_rev: u64,
    locale: ResolvedLocale,
    pub(super) rows: Vec<IndexedModelRow>,
    model_select_options: Vec<SelectOption>,
    model_slugs: Vec<Option<String>>,
    selected_model_index: usize,
    effort_values: Vec<Option<String>>,
    effort_options: Vec<SelectOption>,
    selected_effort_index: usize,
    filter_query_lower: String,
    pub(super) fav_indices: Vec<usize>,
    pub(super) other_indices: Vec<usize>,
}

pub(super) fn eq_trimmed_ascii_lower(raw: &str, cached_lower: &str) -> bool {
    let trimmed = raw.trim();

    trimmed.len() == cached_lower.len()
        && trimmed
            .bytes()
            .zip(cached_lower.bytes())
            .all(|(lhs, rhs)| lhs.to_ascii_lowercase() == rhs)
}

fn partition_filtered_model_indices(
    rows: &[IndexedModelRow],
    query_lower: &str,
    fav_indices: &mut Vec<usize>,
    other_indices: &mut Vec<usize>,
) {
    fav_indices.clear();
    other_indices.clear();

    for (idx, indexed) in rows.iter().enumerate() {
        let matches = query_lower.is_empty()
            || indexed.slug_lower.contains(query_lower)
            || indexed.name_lower.contains(query_lower);

        if !matches {
            continue;
        }

        if indexed.row.is_favorite {
            fav_indices.push(idx);
        } else {
            other_indices.push(idx);
        }
    }
}

#[derive(Clone, Debug)]
struct DraggedModelItem {
    pub(super) slug: String,
    pub(super) name: String,
    pub(super) is_favorite: bool,
    group_index: usize,
}

struct DraggedModelPreview {
    pub(super) name: String,
    pub(super) slug: String,
    cursor_offset: Point<Pixels>,
}

impl Render for DraggedModelPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let show_slug = !self.name.eq_ignore_ascii_case(&self.slug);

        let mut pill = div()
            .flex()
            .items_baseline()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.accent_border)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(self.name.clone()),
            );

        if show_slug {
            pill = pill.child(
                div()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(10.5))
                    .text_color(theme.fg_muted)
                    .child(self.slug.clone()),
            );
        }

        // Offset by the grab point so the floating pill follows directly next to the pointer
        // regardless of where horizontally along the row the drag began.
        div()
            .pl(self.cursor_offset.x + px(12.0))
            .pt(self.cursor_offset.y + px(8.0))
            .child(pill)
    }
}

impl ProvidersSettingsPanel {
    pub(super) fn select_model_default(
        &mut self,
        chosen: &Option<String>,
        field: fn(&mut ProviderModelSettings) -> &mut Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = &mut self.provider_draft
            && (draft.base.models.is_some() || chosen.is_some())
        {
            let current = field(draft.base.models.get_or_insert_default());

            if current != chosen {
                current.clone_from(chosen);

                draft.models_rev = draft.models_rev.wrapping_add(1);

                self.active_select = None;

                self.save_discrete_provider_change(cx);

                return;
            }
        }

        self.set_active_select(None, cx);
    }

    pub(super) fn mutate_model_settings(
        &mut self,
        cx: &mut Context<Self>,
        mutator: impl FnOnce(&mut ProviderModelSettings),
    ) {
        if let Some(draft) = &mut self.provider_draft {
            let settings = draft
                .base
                .models
                .get_or_insert_with(ProviderModelSettings::default);

            mutator(settings);

            draft.models_rev = draft.models_rev.wrapping_add(1);

            self.save_discrete_provider_change(cx);
        }
    }

    pub(super) fn reorder_model_to_target(
        &mut self,
        source_slug: &str,
        target_slug: &str,
        cx: &mut Context<Self>,
    ) {
        if source_slug == target_slug {
            return;
        }

        self.ensure_models_section_cache(cx);

        let mut all_slugs: Vec<String> = self
            .models_cache
            .as_ref()
            .map(|cache| {
                cache
                    .rows
                    .iter()
                    .map(|indexed| indexed.row.slug.clone())
                    .collect()
            })
            .unwrap_or_default();

        let Some(src_idx) = all_slugs.iter().position(|item| item == source_slug) else {
            return;
        };

        let Some(dst_idx) = all_slugs.iter().position(|item| item == target_slug) else {
            return;
        };

        let moved = all_slugs.remove(src_idx);

        all_slugs.insert(dst_idx, moved);

        self.mutate_model_settings(cx, |settings| {
            settings.model_order = all_slugs;
        });
    }

    pub(super) fn resolved_models(&self, cx: &App) -> Vec<ResolvedModelRow> {
        let Some(draft) = &self.provider_draft else {
            return Vec::new();
        };

        let discovered = self.store.read(cx).provider_models(&draft.base.id);
        let settings = draft.base.models.as_ref();

        let favorites: HashSet<&str> = settings
            .map(|s| s.favorite_models.iter().map(String::as_str).collect())
            .unwrap_or_default();

        let hidden: HashSet<&str> = settings
            .map(|s| s.hidden_models.iter().map(String::as_str).collect())
            .unwrap_or_default();

        let mut by_slug: HashMap<String, ResolvedModelRow> = HashMap::new();
        let mut natural_order: Vec<String> = Vec::new();

        for item in discovered {
            natural_order.push(item.slug.clone());

            by_slug.insert(
                item.slug.clone(),
                ResolvedModelRow {
                    slug: item.slug.clone(),
                    name: item.name.clone(),
                    is_discovered: true,
                    is_favorite: favorites.contains(item.slug.as_str()),
                    is_hidden: hidden.contains(item.slug.as_str()),
                    options: item.options.clone(),
                },
            );
        }

        if let Some(s) = settings {
            for custom in &s.custom_models {
                let existed_as_discovered = by_slug
                    .get(&custom.slug)
                    .is_some_and(|existing| existing.is_discovered);

                let inherited_options = custom.options.clone().or_else(|| {
                    by_slug
                        .get(&custom.slug)
                        .and_then(|existing| existing.options.clone())
                });

                if !by_slug.contains_key(&custom.slug) {
                    natural_order.push(custom.slug.clone());
                }

                by_slug.insert(
                    custom.slug.clone(),
                    ResolvedModelRow {
                        slug: custom.slug.clone(),
                        name: custom.name.clone().unwrap_or_else(|| custom.slug.clone()),
                        is_discovered: existed_as_discovered,
                        is_favorite: favorites.contains(custom.slug.as_str()),
                        is_hidden: hidden.contains(custom.slug.as_str()),
                        options: inherited_options,
                    },
                );
            }
        }

        let mut ordered = Vec::with_capacity(by_slug.len());
        let mut emitted = HashSet::new();

        if let Some(s) = settings {
            for slug in &s.model_order {
                if let Some(row) = by_slug.remove(slug) {
                    emitted.insert(slug.clone());
                    ordered.push(row);
                }
            }
        }

        for slug in natural_order {
            if !emitted.contains(&slug)
                && let Some(row) = by_slug.remove(&slug)
            {
                ordered.push(row);
            }
        }

        ordered
    }

    pub(super) fn ensure_models_section_cache(&mut self, cx: &App) {
        let Some(draft) = &self.provider_draft else {
            self.models_cache = None;

            return;
        };

        let providers_revision = self.store.read(cx).providers_revision();
        let locale = cx.ui_locale();
        let raw_query = draft.model_search_input.read(cx).text();

        if let Some(cache) = &mut self.models_cache
            && cache.provider_id == draft.base.id
            && cache.providers_revision == providers_revision
            && cache.draft_models_rev == draft.models_rev
            && cache.locale == locale
        {
            if !eq_trimmed_ascii_lower(raw_query, &cache.filter_query_lower) {
                cache.filter_query_lower = raw_query.trim().to_ascii_lowercase();

                partition_filtered_model_indices(
                    &cache.rows,
                    &cache.filter_query_lower,
                    &mut cache.fav_indices,
                    &mut cache.other_indices,
                );
            }

            return;
        }

        let all_models = self.resolved_models(cx);
        let settings = draft.base.models.as_ref();

        let default_model_slug = settings.and_then(|s| s.default_model.as_deref());
        let default_effort = settings.and_then(|s| s.default_thought_level.as_deref());

        let mut model_select_options = Vec::with_capacity(all_models.len() + 1);

        model_select_options.push(SelectOption::new(tr!(cx, "providers_page.model_auto")));

        let mut model_slugs: Vec<Option<String>> = Vec::with_capacity(all_models.len() + 1);

        model_slugs.push(None);

        for row in &all_models {
            if !row.is_hidden {
                model_select_options.push(SelectOption::new(row.name.clone()));

                model_slugs.push(Some(row.slug.clone()));
            }
        }

        let selected_model_index = default_model_slug
            .and_then(|target| {
                model_slugs
                    .iter()
                    .position(|slug| slug.as_deref() == Some(target))
            })
            .unwrap_or(0);

        let (effort_values, effort_options) = collect_provider_effort_choices(
            &all_models,
            settings,
            tr!(cx, "providers_page.effort_auto"),
        );

        let selected_effort_index = default_effort
            .and_then(|target| {
                effort_values
                    .iter()
                    .position(|val| val.as_deref() == Some(target))
            })
            .unwrap_or(0);

        let rows: Vec<IndexedModelRow> = all_models
            .into_iter()
            .map(|row| {
                let slug_lower = row.slug.to_ascii_lowercase();
                let name_lower = row.name.to_ascii_lowercase();

                IndexedModelRow {
                    row,
                    slug_lower,
                    name_lower,
                }
            })
            .collect();

        let filter_query_lower = raw_query.trim().to_ascii_lowercase();

        let mut fav_indices = Vec::new();
        let mut other_indices = Vec::new();

        partition_filtered_model_indices(
            &rows,
            &filter_query_lower,
            &mut fav_indices,
            &mut other_indices,
        );

        self.models_cache = Some(ModelsSectionCache {
            provider_id: draft.base.id.clone(),
            providers_revision,
            draft_models_rev: draft.models_rev,
            locale,
            rows,
            model_select_options,
            model_slugs,
            selected_model_index,
            effort_values,
            effort_options,
            selected_effort_index,
            filter_query_lower,
            fav_indices,
            other_indices,
        });
    }

    pub(super) fn render_models_section(
        &self,
        draft: &ProviderDraft,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let Some(cache) = &self.models_cache else {
            return div().into_any_element();
        };

        let model_select_open = self.active_select == Some(ActiveSelectMenu::Model);
        let effort_select_open = self.active_select == Some(ActiveSelectMenu::Effort);

        let defaults_row = div()
            .debug_selector(|| "provider-model-defaults-row".to_string())
            .flex()
            .items_center()
            .gap(px(14.0))
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "providers_page.default_model")),
                    )
                    .child(
                        Select::new(
                            "provider-default-model",
                            cache.model_select_options.clone(),
                            cache.selected_model_index,
                            model_select_open,
                        )
                        .align(SelectAlign::Left)
                        .min_width(px(200.0))
                        .priority(PROVIDERS_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.set_active_select(open.then_some(ActiveSelectMenu::Model), cx);
                        }))
                        .on_select(cx.listener(
                            |this, &index: &usize, _window, cx| {
                                if let Some(chosen) = this
                                    .models_cache
                                    .as_ref()
                                    .and_then(|cache| cache.model_slugs.get(index))
                                    .cloned()
                                {
                                    this.select_model_default(
                                        &chosen,
                                        |settings| &mut settings.default_model,
                                        cx,
                                    );
                                }
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "providers_page.default_effort")),
                    )
                    .child(
                        Select::new(
                            "provider-default-effort",
                            cache.effort_options.clone(),
                            cache.selected_effort_index,
                            effort_select_open,
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(164.0))
                        .priority(PROVIDERS_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.set_active_select(open.then_some(ActiveSelectMenu::Effort), cx);
                        }))
                        .on_select(cx.listener(
                            |this, &index: &usize, _window, cx| {
                                if let Some(chosen) = this
                                    .models_cache
                                    .as_ref()
                                    .and_then(|cache| cache.effort_values.get(index))
                                    .cloned()
                                {
                                    this.select_model_default(
                                        &chosen,
                                        |settings| &mut settings.default_thought_level,
                                        cx,
                                    );
                                }
                            },
                        )),
                    ),
            );

        let mut content = div().flex().flex_col().gap(px(8.0)).w_full();

        if let Some(notice) = self.store.read(cx).provider_model_notice(&draft.base.id) {
            match notice {
                ProviderModelNotice::FallbackWarning(warning_detail) => {
                    content = content.child(
                        div()
                            .debug_selector(|| "provider-models-fallback-warning".to_string())
                            .w_full()
                            .child(
                                Banner::new(
                                    UiTone::Warn,
                                    tr!(
                                        cx,
                                        "providers_page.models_endpoint_fallback_desc",
                                        detail = warning_detail
                                    ),
                                )
                                .title(tr!(cx, "providers_page.models_endpoint_fallback_title")),
                            ),
                    );
                }
                ProviderModelNotice::FetchError(error_detail) => {
                    content = content.child(
                        div()
                            .debug_selector(|| "provider-models-fetch-error".to_string())
                            .w_full()
                            .child(
                                Banner::new(
                                    UiTone::Danger,
                                    SharedString::from(error_detail.clone()),
                                )
                                .title(tr!(cx, "providers_page.models_fetch_error_title")),
                            ),
                    );
                }
            }
        }

        content = content.child(defaults_row);

        if cache.rows.len() > 6 {
            content = content.child(draft.model_search_input.clone());
        }

        if cache.rows.is_empty() {
            content = content.child(
                div()
                    .w_full()
                    .px(px(14.0))
                    .py(px(14.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_canvas)
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "providers_page.models_empty")),
            );
        } else {
            if !cache.fav_indices.is_empty() {
                content = content.child(self.render_model_group(
                    Some(tr!(cx, "providers_page.models_favorites")),
                    &cache.rows,
                    &cache.fav_indices,
                    cx,
                ));
            }

            if !cache.other_indices.is_empty() {
                content = content.child(self.render_model_group(
                    None,
                    &cache.rows,
                    &cache.other_indices,
                    cx,
                ));
            }
        }

        let mut header_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(tr!(cx, "providers_page.section_models")),
            );

        let mut right_actions = div().flex().items_center().gap(px(6.0));

        right_actions = right_actions
            .child(
                Button::new(
                    "provider-refresh-models",
                    if draft.refreshing_models {
                        tr!(cx, "providers_page.refreshing_models")
                    } else {
                        tr!(cx, "providers_page.refresh_models")
                    },
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::RefreshCw)
                .disabled(draft.refreshing_models)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.refresh_current_provider_models(cx);
                })),
            )
            .child(
                Button::new(
                    "provider-add-custom-model",
                    tr!(cx, "providers_page.add_custom_model"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Plus)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.open_model_edit_modal(None, cx);
                })),
            );

        header_bar = header_bar.child(right_actions);

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .child(header_bar)
            .child(content)
            .into_any_element()
    }

    pub(super) fn render_model_group(
        &self,
        title: Option<SharedString>,
        all_rows: &[IndexedModelRow],
        indices: &[usize],
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let mut group_card = div()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .overflow_hidden();

        let row_hover_bg = theme.bg_canvas;
        let drop_bg = theme.accent_soft;
        let drop_border = theme.accent;

        for (index, &row_idx) in indices.iter().enumerate() {
            let row = &all_rows[row_idx].row;
            let slug_fav = row.slug.clone();
            let slug_hide = row.slug.clone();
            let slug_edit = row.slug.clone();
            let slug_delete = row.slug.clone();
            let slug_drag = row.slug.clone();
            let slug_can_drop = row.slug.clone();
            let slug_drag_over = row.slug.clone();
            let slug_on_drop = row.slug.clone();
            let row_is_favorite = row.is_favorite;
            let show_slug_tag = !row.name.eq_ignore_ascii_case(&row.slug);

            let mut name_and_id = div()
                .flex()
                .items_baseline()
                .gap(px(6.0))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if row.is_hidden {
                            theme.fg_muted
                        } else {
                            theme.fg_primary
                        })
                        .child(row.name.clone()),
                );

            if show_slug_tag {
                name_and_id = name_and_id.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.5))
                        .text_color(theme.fg_muted)
                        .child(row.slug.clone()),
                );
            }

            let mini_pill = |bg: gpui::Hsla, fg: gpui::Hsla, label: SharedString| {
                div()
                    .flex_shrink_0()
                    .px(px(5.0))
                    .py(px(0.5))
                    .rounded(px(4.0))
                    .bg(bg)
                    .text_size(px(9.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg)
                    .child(label)
            };

            if !row.is_discovered {
                let (bg, fg) = if row.is_hidden {
                    (theme.bg_control, theme.fg_muted)
                } else {
                    (theme.accent_soft, theme.accent)
                };

                name_and_id =
                    name_and_id.child(mini_pill(bg, fg, tr!(cx, "providers_page.custom_badge")));
            }

            if let Some(spec) = self
                .provider_draft
                .as_ref()
                .and_then(|draft| draft.base.models.as_ref())
                .and_then(|settings| settings.thought_level_spec(&row.slug))
            {
                match &spec.supported {
                    ModelThoughtLevelsPolicy::Disabled => {
                        name_and_id = name_and_id.child(mini_pill(
                            theme.bg_control,
                            theme.fg_muted,
                            tr!(cx, "providers_page.efforts_off_badge"),
                        ));
                    }
                    ModelThoughtLevelsPolicy::Custom { levels } => {
                        name_and_id = name_and_id.child(mini_pill(
                            theme.bg_control,
                            theme.fg_secondary,
                            tr!(
                                cx,
                                "providers_page.efforts_custom_badge",
                                count = levels.len()
                            ),
                        ));
                    }
                    ModelThoughtLevelsPolicy::Inherit => {}
                }

                if spec.supported != ModelThoughtLevelsPolicy::Disabled
                    && let Some(default_lvl) = spec
                        .default_level
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                {
                    let display = match &spec.supported {
                        ModelThoughtLevelsPolicy::Custom { levels } => levels
                            .iter()
                            .find(|item| item.value == default_lvl)
                            .map(ThoughtLevelOption::display_label)
                            .unwrap_or_else(|| format_thought_level_label(default_lvl)),
                        _ => format_thought_level_label(default_lvl),
                    };

                    name_and_id = name_and_id.child(mini_pill(
                        theme.bg_control,
                        theme.fg_secondary,
                        tr!(cx, "providers_page.effort_default_badge", level = display),
                    ));
                }
            }

            let mut left = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .child(compact_row_icon_button(
                            SharedString::from(format!("model-star-{}", row.slug)),
                            IconName::Star,
                            row.is_favorite && !row.is_hidden,
                            theme,
                            cx.listener(move |this, _event, _window, cx| {
                                this.mutate_model_settings(cx, |settings| {
                                    if let Some(pos) = settings
                                        .favorite_models
                                        .iter()
                                        .position(|item| item == &slug_fav)
                                    {
                                        settings.favorite_models.remove(pos);
                                    } else {
                                        settings.favorite_models.push(slug_fav.clone());
                                    }
                                });
                            }),
                        )),
                )
                .child(name_and_id);

            if row.is_hidden {
                left = left.opacity(0.48);
            }

            let mut actions = div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .flex_shrink_0()
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .child(compact_row_icon_button(
                    SharedString::from(format!("model-edit-{}", row.slug)),
                    IconName::Pencil,
                    false,
                    theme,
                    cx.listener(move |this, _event, _window, cx| {
                        let target = this
                            .resolved_models(cx)
                            .into_iter()
                            .find(|item| item.slug == slug_edit);

                        if let Some(model_row) = target {
                            this.open_model_edit_modal(Some(&model_row), cx);
                        }
                    }),
                ));

            if !row.is_discovered {
                actions = actions.child(compact_row_icon_button(
                    SharedString::from(format!("model-delete-{}", row.slug)),
                    IconName::Trash,
                    false,
                    theme,
                    cx.listener(move |this, _event, _window, cx| {
                        this.mutate_model_settings(cx, |settings| {
                            settings
                                .custom_models
                                .retain(|item| item.slug != slug_delete);

                            settings.favorite_models.retain(|item| item != &slug_delete);
                            settings.hidden_models.retain(|item| item != &slug_delete);
                            settings.model_order.retain(|item| item != &slug_delete);
                            settings.model_thought_specs.remove(&slug_delete);

                            if settings.default_model.as_deref() == Some(slug_delete.as_str()) {
                                settings.default_model = None;
                            }
                        });
                    }),
                ));
            }

            actions = actions.child(compact_row_icon_button(
                SharedString::from(format!("model-hide-{}", row.slug)),
                if row.is_hidden {
                    IconName::Eye
                } else {
                    IconName::EyeOff
                },
                false,
                theme,
                cx.listener(move |this, _event, _window, cx| {
                    this.mutate_model_settings(cx, |settings| {
                        if let Some(pos) = settings
                            .hidden_models
                            .iter()
                            .position(|item| item == &slug_hide)
                        {
                            settings.hidden_models.remove(pos);
                        } else {
                            settings.hidden_models.push(slug_hide.clone());
                        }
                    });
                }),
            ));

            let drag_payload = DraggedModelItem {
                slug: slug_drag,
                name: row.name.clone(),
                is_favorite: row_is_favorite,
                group_index: index,
            };

            let row_debug_slug = row.slug.clone();

            let mut item_row = div()
                .id(SharedString::from(format!("model-row-{}", row.slug)))
                .debug_selector(move || format!("provider-model-row:{row_debug_slug}"))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .h(px(28.0))
                .px(px(8.0))
                .cursor_grab()
                .hover(move |style| style.bg(row_hover_bg))
                .on_drag(drag_payload, |dragged, offset, _window, cx| {
                    cx.new(|_| DraggedModelPreview {
                        name: dragged.name.clone(),
                        slug: dragged.slug.clone(),
                        cursor_offset: offset,
                    })
                })
                .can_drop(move |value, _window, _cx| {
                    value
                        .downcast_ref::<DraggedModelItem>()
                        .is_some_and(|item| {
                            item.slug != slug_can_drop && item.is_favorite == row_is_favorite
                        })
                })
                .drag_over::<DraggedModelItem>(move |style, dragged, _window, _cx| {
                    if dragged.slug == slug_drag_over || dragged.is_favorite != row_is_favorite {
                        return style;
                    }

                    let highlighted = style.bg(drop_bg);

                    if dragged.group_index < index {
                        highlighted.border_b_2().border_color(drop_border)
                    } else {
                        highlighted.border_t_2().border_color(drop_border)
                    }
                })
                .on_drop(
                    cx.listener(move |this, dragged: &DraggedModelItem, _window, cx| {
                        if dragged.slug != slug_on_drop && dragged.is_favorite == row_is_favorite {
                            this.reorder_model_to_target(&dragged.slug, &slug_on_drop, cx);
                        }
                    }),
                )
                .child(left)
                .child(actions);

            if index > 0 {
                item_row = item_row.border_t_1().border_color(theme.border_subtle);
            }

            group_card = group_card.child(item_row);
        }

        let Some(label) = title else {
            return group_card.into_any_element();
        };

        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .w_full()
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_muted)
                    .child(label),
            )
            .child(group_card)
            .into_any_element()
    }
}
