use super::*;
use std::collections::HashSet;

pub(super) fn modal(store: AppStore) -> View {
    let form = theme::detect_device_form();
    let min_h = px(form.min_touch_target());
    let query = signal(store.community.with_untracked(|c| c.query.clone()));
    view()
        .w_full()
        .gap_3()
        .child(
            view()
                .w_full()
                .flex_row()
                .gap_2()
                .items_center()
                .child(
                    styled_input(query, move || store.t("plugins.community_search"))
                        .test_id("community-query")
                        .flex_1()
                        .min_w(px(0.))
                        .min_h(min_h)
                        .return_key_type(ReturnKeyType::Search)
                        .on_submit(move |value: &str| {
                            dismiss_keyboard();
                            store.search_community(value.to_owned(), false);
                        }),
                )
                .child(
                    ghost_button(
                        move || store.t("nav.search"),
                        move || {
                            dismiss_keyboard();
                            store.search_community(query.get_untracked(), false);
                        },
                    )
                    .min_h(min_h)
                    .test_id("community-submit"),
                ),
        )
        .child(dynamic(move || {
            let catalog = store.community.get();
            let installed = store.plugins.with(|list| {
                list.iter()
                    .filter_map(|p| p.github_origin_repo())
                    .map(|r| r.to_ascii_lowercase())
                    .collect::<HashSet<_>>()
            });
            let mut body = view().w_full().gap_3();
            if !catalog.busy && catalog.error.is_none() && catalog.entries.is_empty() {
                body = body.child(text(store.t("search.no_results")).text_color(theme::muted_fg));
            }
            for entry in catalog.entries {
                let repo = entry.full_name;
                let present = installed.contains(&repo.to_ascii_lowercase());
                let mut row = view()
                    .w_full()
                    .gap_1()
                    .rounded(px(radius::CONTROL))
                    .p_3()
                    .bg(theme::muted)
                    .child(
                        text(repo.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .number_of_lines(2),
                    );
                if let Some(description) = entry.description.filter(|s| !s.trim().is_empty()) {
                    row = row.child(
                        text(description)
                            .number_of_lines(3)
                            .text_size(px(font_size::CAPTION))
                            .text_color(theme::muted_fg),
                    );
                }
                body = body.child(
                    row.child(
                        view()
                            .w_full()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .child(
                                text(format!("★ {}", entry.stargazers_count))
                                    .text_color(theme::muted_fg),
                            )
                            .child(
                                ghost_button(
                                    move || {
                                        store.t(if present {
                                            "plugins.installed"
                                        } else {
                                            "plugins.install"
                                        })
                                    },
                                    move || store.stage_repository(repo.clone()),
                                )
                                .min_h(min_h)
                                .disabled(move || present || store.plugin_busy.get()),
                            ),
                    ),
                );
            }
            if catalog.busy {
                body = body.child(text(store.t("common.loading")).text_color(theme::muted_fg));
            } else if let Some(error) = catalog.error {
                body = body.child(text(error).number_of_lines(3)).child(
                    ghost_button(
                        move || store.t("common.retry"),
                        move || store.search_community(catalog.query.clone(), catalog.more),
                    )
                    .min_h(min_h),
                );
            } else if catalog.more {
                body = body.child(
                    ghost_button(
                        move || store.t("common.load_more"),
                        move || store.search_community(catalog.query.clone(), true),
                    )
                    .test_id("community-next-page")
                    .min_h(min_h),
                );
            }
            body
        }))
        .child(
            ghost_button(
                move || store.t("common.back"),
                move || store.open_modal(ActiveModal::InstallPlugin),
            )
            .min_h(min_h)
            .test_id("community-back"),
        )
}
