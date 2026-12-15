use super::*;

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
            let query_key = store.community.with(|c| c.query.clone());
            let has_entries = store.community.with(|c| !c.entries.is_empty());
            untracked(move || {
                let entries_view = if has_entries {
                    virtual_list(
                        move || store.community.with(|c| c.entries.len()),
                        move |at: Position| {
                            let entry_memo = computed(move || {
                                store.community.with(|c| c.entries.get(at.index()).cloned())
                            });
                            let is_present = computed(move || {
                                let repo = entry_memo.with(|e| {
                                    e.as_ref()
                                        .map(|r| r.full_name.to_ascii_lowercase())
                                        .unwrap_or_default()
                                });
                                !repo.is_empty()
                                    && store.plugins.with(|list| {
                                        list.iter().any(|p| {
                                            p.github_origin_repo()
                                                .is_some_and(|r| r.eq_ignore_ascii_case(&repo))
                                        })
                                    })
                            });
                            view()
                                .w_full()
                                .gap_1()
                                .rounded(px(radius::CONTROL))
                                .p_3()
                                .bg(theme::muted)
                                .child(
                                    text(move || {
                                        entry_memo.with(|e| {
                                            e.as_ref()
                                                .map(|r| SharedString::from(r.full_name.clone()))
                                                .unwrap_or_default()
                                        })
                                    })
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .number_of_lines(2),
                                )
                                .child(when(
                                    move || {
                                        entry_memo.with(|e| {
                                            e.as_ref().is_some_and(|r| {
                                                r.description
                                                    .as_ref()
                                                    .is_some_and(|s| !s.trim().is_empty())
                                            })
                                        })
                                    },
                                    move || {
                                        text(move || {
                                            entry_memo.with(|e| {
                                                e.as_ref()
                                                    .and_then(|r| r.description.clone())
                                                    .map(SharedString::from)
                                                    .unwrap_or_default()
                                            })
                                        })
                                        .number_of_lines(3)
                                        .text_size(px(font_size::CAPTION))
                                        .text_color(theme::muted_fg)
                                    },
                                ))
                                .child(
                                    view()
                                        .w_full()
                                        .flex_row()
                                        .justify_between()
                                        .items_center()
                                        .child(
                                            text(move || {
                                                let stars = entry_memo.with(|e| {
                                                    e.as_ref().map_or(0, |r| r.stargazers_count)
                                                });
                                                SharedString::from(format!("★ {stars}"))
                                            })
                                            .text_color(theme::muted_fg),
                                        )
                                        .child(
                                            ghost_button(
                                                move || {
                                                    store.t(if is_present.get() {
                                                        "plugins.installed"
                                                    } else {
                                                        "plugins.install"
                                                    })
                                                },
                                                move || {
                                                    if let Some(repo) =
                                                        entry_memo.with_untracked(|e| {
                                                            e.as_ref().map(|r| r.full_name.clone())
                                                        })
                                                    {
                                                        store.stage_repository(repo);
                                                    }
                                                },
                                            )
                                            .min_h(min_h)
                                            .disabled(
                                                move || is_present.get() || store.plugin_busy.get(),
                                            ),
                                        ),
                                )
                        },
                    )
                    .key(format!("community-list:{query_key}"))
                    .viewport(ListViewport::Parent)
                    .keys(move || {
                        store.community.with(|c| {
                            c.entries
                                .iter()
                                .map(|r| r.full_name.clone())
                                .collect::<Vec<_>>()
                        })
                    })
                    .on_load_more(move || store.load_more_community_auto())
                    .load_more_threshold(0.8)
                    .estimated_item_size(px(116.0))
                    .row_gap(px(12.0))
                    .w_full()
                    .into_element()
                } else {
                    view()
                        .w_full()
                        .child(when(
                            move || {
                                store
                                    .community
                                    .with(|c| !c.busy && c.error.is_none() && c.entries.is_empty())
                            },
                            move || text(store.t("search.no_results")).text_color(theme::muted_fg),
                        ))
                        .into_element()
                };

                let footer = view().w_full().child(dynamic(move || {
                    let busy = store.community.with(|c| c.busy);
                    let error = store.community.with(|c| c.error.clone());
                    let more = store.community.with(|c| c.more);
                    let q = store.community.with(|c| c.query.clone());
                    untracked(move || {
                        if busy {
                            view()
                                .w_full()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .child(crate::ui::loading_spinner(14.0, colors::PRIMARY))
                                .child(text(store.t("common.loading")).text_color(theme::muted_fg))
                                .into_element()
                        } else if let Some(error) = error {
                            view()
                                .w_full()
                                .gap_2()
                                .child(text(error).number_of_lines(3))
                                .child(
                                    ghost_button(
                                        move || store.t("common.retry"),
                                        move || store.search_community(q.clone(), more),
                                    )
                                    .min_h(min_h),
                                )
                                .into_element()
                        } else if more {
                            ghost_button(
                                move || store.t("common.load_more"),
                                move || store.search_community(q.clone(), true),
                            )
                            .test_id("community-next-page")
                            .min_h(min_h)
                            .into_element()
                        } else {
                            view().into_element()
                        }
                    })
                }));

                view()
                    .w_full()
                    .gap_3()
                    .child(entries_view)
                    .child(footer)
                    .into_element()
            })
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
