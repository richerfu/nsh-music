//! Home / Discover page aligned with `mygo-music`: clean empty onboarding state,
//! shimmer loading skeletons, animated refresh spinner, Daily Mix stacked
//! 3-cover hover fan-out card with peeking vinyl, and responsive section shelves.

use std::rc::Rc;

use nsh_base::button;
use nsh_core::prelude::*;
use nsh_music_core::model::{Section, Track};

use crate::pages::{
    ARTWORK_SIZE_CARD, hero_play_shuffle_buttons, page_scroll_refreshable, render_browse_sections,
    shimmer_card_grid, shimmer_track_list, shuffle_and_play, sized_track_cover,
};
use crate::state::{AppStore, ArtworkLoader, Route};
use crate::ui::theme::{colors, font_size, radius};
use crate::ui::{
    DeviceForm, Elevated, Elevation, Icon, artwork_box, empty_state_with_actions, ghost_button,
    icon, loading_spinner, motion, primary_button, theme,
};

pub fn home_page(store: AppStore, form: DeviceForm) -> View {
    let viewport_height = signal(0.0_f32);
    let show_skeleton = computed(move || {
        store.browse_loading.get() && store.home_data.with(|h| h.sections.is_empty())
    });

    let body = view()
        .w_full()
        .gap(px(if form.is_phone() { 16.0 } else { 24.0 }))
        .children((!form.is_phone()).then(|| top_header(store, form)))
        .child(dynamic(move || {
            let loading = show_skeleton.get();
            let home = store.home_data.get();
            let active_entry = store.active_source_entry();

            untracked(move || {
                if loading && home.sections.is_empty() {
                    return view()
                        .w_full()
                        .gap_6()
                        .child(shimmer_card_grid(store, form, 6, false))
                        .child(shimmer_track_list(6))
                        .into_element();
                }

                if home.sections.is_empty() {
                    let min_h = px(form.min_touch_target());
                    if let Some(plugin_entry) = active_entry.as_ref().filter(|e| !e.is_local) {
                        let plugin_name = plugin_entry.info.name.clone();
                        let supports_sign_in = plugin_entry.capabilities.contains("signIn")
                            || plugin_entry.capabilities.contains("qrSignIn");
                        let needs_sign_in = plugin_entry.account.is_none() && supports_sign_in;

                        if needs_sign_in {
                            let sid = plugin_entry.info.id.clone();
                            let actions = view()
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .flex_wrap()
                                .gap_3()
                                .child(
                                    primary_button(
                                        move || store.t("nav.sign_in"),
                                        move || store.sign_in_source(&sid),
                                    )
                                    .min_h(min_h),
                                )
                                .child(
                                    ghost_button(
                                        move || store.t("common.refresh"),
                                        move || store.refresh_home(),
                                    )
                                    .min_h(min_h),
                                );

                            return empty_state_with_actions(
                                Icon::Globe,
                                move || store.t("dialog.sign_in_required.title"),
                                move || {
                                    SharedString::from(format!(
                                        "{plugin_name} · {}",
                                        store.t("plugins.not_signed_in")
                                    ))
                                },
                                actions,
                            )
                            .into_element();
                        }

                        let actions = view()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .flex_wrap()
                            .gap_3()
                            .child(
                                primary_button(
                                    move || store.t("common.refresh"),
                                    move || store.refresh_home(),
                                )
                                .min_h(min_h),
                            )
                            .child(
                                ghost_button(
                                    move || store.t("nav.plugins"),
                                    move || store.navigate(Route::Plugins),
                                )
                                .min_h(min_h),
                            );

                        return empty_state_with_actions(
                            Icon::Globe,
                            move || store.t("browse.empty"),
                            move || {
                                SharedString::from(format!(
                                    "{plugin_name} · {}",
                                    store.t("nav.discover")
                                ))
                            },
                            actions,
                        )
                        .into_element();
                    }

                    let actions = view()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .flex_wrap()
                        .gap_3()
                        .child(
                            primary_button(
                                move || store.t("home.add_folder"),
                                move || store.pick_local_music_folders(),
                            )
                            .min_h(min_h),
                        )
                        .child(
                            ghost_button(
                                move || store.t("home.install_plugin"),
                                move || store.navigate(Route::Plugins),
                            )
                            .min_h(min_h),
                        );

                    return view()
                        .test_id("empty-library")
                        .w_full()
                        .min_h(move || {
                            px(viewport_height.get() * if form.is_phone() { 0.82 } else { 0.66 })
                        })
                        .items_center()
                        .justify_center()
                        .py_4()
                        .gap_3()
                        .child(crate::ui::controls::record_sleeve())
                        .child(
                            text(move || store.t("home.empty_title"))
                                .role(AccessibilityRole::Header)
                                .text_center()
                                .text_size(px(font_size::TITLE))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::fg),
                        )
                        .child(
                            text(move || store.t("home.empty_subtitle"))
                                .max_w(px(340.0))
                                .text_center()
                                .text_size(px(font_size::BODY))
                                .text_color(theme::muted_fg),
                        )
                        .child(actions.w_full().pt_2())
                        .into_element();
                }

                let mut stack = view()
                    .w_full()
                    .gap(px(if form.is_phone() { 16.0 } else { 24.0 }));

                // Highlight a Daily Mix / Featured stacked 3-cover hover fan-out card when
                // a track-bearing featured/daily section exists.
                if let Some((spotlight_title, spotlight_tracks)) =
                    find_daily_mix_spotlight(&home.sections)
                {
                    stack = stack.child(daily_mix_spotlight_card(
                        store,
                        form,
                        spotlight_title,
                        spotlight_tracks,
                    ));
                }

                stack = stack.child(render_browse_sections(store, form, home.sections));
                stack.into_element()
            })
        }));

    page_scroll_refreshable(form, body, store.browse_loading, move || {
        store.refresh_home();
    })
    .on_layout(move |bounds: &Bounds<Points>| {
        let height = bounds.size.height.0;
        if viewport_height.get_untracked() != height {
            viewport_height.set(height);
        }
    })
}

fn top_header(store: AppStore, form: DeviceForm) -> View {
    let heading = computed(move || {
        store.home_data.with(|h| {
            if !h.title.is_empty() {
                SharedString::from(h.title.clone())
            } else {
                store.nav_label("nav.home")
            }
        })
    });
    let btn_size = if form.is_touch() { 44.0 } else { 34.0 };

    view()
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_wrap()
        .gap_3()
        .child(
            text(heading)
                .role(AccessibilityRole::Header)
                .number_of_lines(1)
                .text_size(px(if form.is_phone() {
                    font_size::TITLE_LG
                } else {
                    font_size::DISPLAY
                }))
                .font_weight(FontWeight::BOLD)
                .text_color(theme::fg),
        )
        .child(
            button()
                .on_press(move || store.refresh_home())
                .disabled(move || store.browse_loading.get())
                .accessibility_label(move || Some(store.t("common.refresh")))
                .size(px(btn_size))
                .rounded_full()
                .items_center()
                .justify_center()
                .bg(colors::TRANSPARENT)
                .transition_colors()
                .duration(move || motion::transition_ms(140.0))
                .hover(|s| s.bg(theme::hover))
                .active(|s| s.scale(motion::press_scale))
                .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                .child(
                    when(
                        move || store.browse_loading.get(),
                        || loading_spinner(16.0, colors::PRIMARY),
                    )
                    .otherwise(|| icon(Icon::Refresh, 16.0, colors::MUTED_FOREGROUND)),
                ),
        )
}

fn find_daily_mix_spotlight(sections: &[Section]) -> Option<(String, Vec<Track>)> {
    // Prefer an explicitly daily/featured/recommended track section; fall back to the first
    // track section with at least 3 tracks so local and plugin libraries both get the card.
    if let Some(sec) = sections.iter().find(|s| {
        if s.tracks.is_empty() {
            return false;
        }
        let lower = s.title.to_ascii_lowercase();
        lower.contains("daily")
            || lower.contains("featured")
            || lower.contains("mix")
            || s.title.contains("每日")
            || s.title.contains("推荐")
    }) {
        return Some((sec.title.clone(), sec.tracks.clone()));
    }

    sections
        .iter()
        .find(|s| s.tracks.len() >= 3)
        .map(|s| (s.title.clone(), s.tracks.clone()))
}

fn daily_mix_spotlight_card(
    store: AppStore,
    form: DeviceForm,
    title: String,
    tracks: Vec<Track>,
) -> View {
    let cover_for = |idx: usize| -> (SharedString, SharedString) {
        if let Some(tr) = tracks.get(idx) {
            let uri = sized_track_cover(tr, ARTWORK_SIZE_CARD);
            let seed: SharedString = if !tr.album.id.is_empty() {
                tr.album.id.clone().into()
            } else {
                tr.id.clone().into()
            };
            (uri, seed)
        } else {
            (
                SharedString::default(),
                SharedString::from(format!("mix-{idx}")),
            )
        }
    };

    let (uri0, seed0) = cover_for(0);
    let (uri1, seed1) = cover_for(1);
    let (uri2, seed2) = cover_for(2);
    let accent = ArtworkLoader::accent_for_seed(&seed0);

    let count_str = tracks.len().to_string();
    let count_label = store.t_fmt("track.count_fmt", &[("count", &count_str)]);
    let preview_line: SharedString = tracks
        .iter()
        .take(3)
        .map(|t| t.name.as_str())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
        .into();

    let tracks_cover = tracks.clone();
    let tracks_play = tracks.clone();
    let tracks_shuffle = tracks;

    let is_phone = form.is_phone();
    let cover_size = if is_phone { 68.0 } else { 104.0 };
    let vinyl_size = cover_size * 0.90;
    let stage_w = if is_phone { 108.0 } else { 186.0 };
    let stage_h = cover_size + if is_phone { 14.0 } else { 22.0 };

    // Stacked 3-cover fan-out + peeking vinyl behind right edge (clean non-nested button).
    let cover_stack = button()
        .on_press(move || {
            motion::haptic_light();
            store.play_list(tracks_cover.clone(), 0);
        })
        .accessibility_label(move || Some(store.t("player.play_all")))
        .w(px(stage_w))
        .h(px(stage_h))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .bg(colors::TRANSPARENT)
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .child(
            // Peeking vinyl disc sliding out on hover
            view()
                .absolute()
                .size(px(vinyl_size))
                .rounded_full()
                .bg(colors::NP_BG)
                .border_1()
                .border_color(colors::NP_BORDER)
                .translate_x(px(if is_phone { 18.0 } else { 32.0 }))
                .transition_transform()
                .duration(move || motion::transition_ms(260.0))
                .group_hover(|s| {
                    if reduce_motion() {
                        s
                    } else {
                        s.translate_x(px(46.0)).rotate(deg(22.0))
                    }
                })
                .items_center()
                .justify_center()
                .child(
                    view()
                        .size(px(vinyl_size * 0.68))
                        .rounded_full()
                        .border_1()
                        .border_color(colors::NP_BORDER)
                        .items_center()
                        .justify_center()
                        .child(
                            view()
                                .size(px(vinyl_size * 0.30))
                                .rounded_full()
                                .bg(theme::primary)
                                .items_center()
                                .justify_center()
                                .child(view().size(px(5.0)).rounded_full().bg(colors::NP_BG)),
                        ),
                ),
        )
        .child(
            // Back-left cover fanning left on hover
            view()
                .absolute()
                .translate_x(px(if is_phone { -10.0 } else { -14.0 }))
                .translate_y(px(2.0))
                .rotate(if reduce_motion() { deg(0.0) } else { deg(-8.0) })
                .transition_transform()
                .duration(move || motion::transition_ms(240.0))
                .group_hover(|s| {
                    if reduce_motion() {
                        s
                    } else {
                        s.translate_x(px(-26.0))
                            .translate_y(px(-3.0))
                            .rotate(deg(-14.0))
                    }
                })
                .child(artwork_box(
                    uri2,
                    seed2,
                    cover_size * 0.88,
                    if is_phone { 8.0 } else { radius::CONTROL },
                )),
        )
        .child(
            // Back-right cover fanning right on hover
            view()
                .absolute()
                .translate_x(px(if is_phone { 8.0 } else { 12.0 }))
                .translate_y(px(2.0))
                .rotate(if reduce_motion() { deg(0.0) } else { deg(7.0) })
                .transition_transform()
                .duration(move || motion::transition_ms(240.0))
                .group_hover(|s| {
                    if reduce_motion() {
                        s
                    } else {
                        s.translate_x(px(22.0))
                            .translate_y(px(-2.0))
                            .rotate(deg(12.0))
                    }
                })
                .child(artwork_box(
                    uri1,
                    seed1,
                    cover_size * 0.90,
                    if is_phone { 8.0 } else { radius::CONTROL },
                )),
        )
        .child(
            // Front lead cover
            Elevated::elevation(
                artwork_box(
                    uri0,
                    seed0,
                    cover_size,
                    if is_phone { 10.0 } else { radius::CARD },
                )
                .transition_transform()
                .duration(move || motion::transition_ms(220.0))
                .group_hover(|s| if reduce_motion() { s } else { s.scale(1.04) }),
                if is_phone {
                    Elevation::Subtle
                } else {
                    Elevation::Card
                },
            ),
        );

    let title_text = if title.is_empty() {
        store.t("browse.featured")
    } else {
        SharedString::from(title)
    };

    let phone_compact_actions = is_phone.then(|| {
        let play_t = tracks_play.clone();
        let shuf_t = tracks_shuffle.clone();
        view()
            .w_full()
            .flex_row()
            .items_center()
            .gap_2()
            .pt_1()
            .child(
                button()
                    .on_press(move || {
                        motion::haptic_light();
                        store.play_list(play_t.clone(), 0);
                    })
                    .hit_slop(theme::hit_slop_y(6.0))
                    .h(px(32.0))
                    .px_3()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .rounded(px(radius::CONTROL))
                    .bg(theme::primary)
                    .active(|s| s.scale(motion::press_scale))
                    .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                    .child(icon(Icon::Play, 12.0, colors::PRIMARY_FOREGROUND))
                    .child(
                        text(move || store.t("player.play_all"))
                            .number_of_lines(1)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::primary_fg),
                    ),
            )
            .child(
                button()
                    .on_press(move || {
                        motion::haptic_light();
                        shuffle_and_play(store, shuf_t.clone());
                    })
                    .hit_slop(EdgeInsets::all(px(6.0)))
                    .size(px(32.0))
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .rounded(px(radius::CONTROL))
                    .bg(theme::secondary)
                    .border_1()
                    .border_color(theme::border)
                    .active(|s| s.scale(motion::press_scale))
                    .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                    .accessibility_label(move || Some(store.t("player.shuffle_all")))
                    .child(icon(Icon::Shuffle, 13.5, colors::FOREGROUND)),
            )
    });

    let info_col = view()
        .flex_1()
        .min_w(px(0.0))
        .gap(px(if is_phone { 4.0 } else { 6.0 }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    view()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(theme::primary_soft)
                        .child(
                            text(move || store.t("browse.featured"))
                                .text_size(px(if is_phone { 10.0 } else { font_size::MICRO }))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::primary),
                        ),
                )
                .child(
                    text(count_label)
                        .text_size(px(if is_phone { 11.0 } else { font_size::CAPTION }))
                        .text_color(theme::muted_fg),
                ),
        )
        .child(
            text(title_text)
                .number_of_lines(1)
                .text_size(px(if is_phone { 16.0 } else { font_size::TITLE_LG }))
                .font_weight(FontWeight::BOLD)
                .text_color(theme::fg),
        )
        .children((!preview_line.is_empty()).then(|| {
            text(preview_line)
                .number_of_lines(1)
                .text_size(px(if is_phone { 12.0 } else { font_size::SUBTITLE }))
                .text_color(theme::muted_fg)
        }))
        .child(if let Some(compact) = phone_compact_actions {
            compact
        } else {
            view().w_full().pt_2().child(hero_play_shuffle_buttons(
                store,
                form,
                false,
                move || store.play_list(tracks_play.clone(), 0),
                Some(Rc::new(move || {
                    shuffle_and_play(store, tracks_shuffle.clone());
                })),
            ))
        });

    let layout = view()
        .w_full()
        .flex_row()
        .items_center()
        .gap(px(if is_phone { 14.0 } else { 24.0 }))
        .child(cover_stack)
        .child(info_col);

    Elevated::elevation(
        view()
            .group()
            .w_full()
            .p(px(if is_phone { 12.0 } else { 22.0 }))
            .rounded(px(radius::CARD))
            .bg_linear_to_br()
            .gradient_from(theme::artwork_tint(accent))
            .gradient_to(theme::card())
            .border_1()
            .border_color(theme::artwork_wash(accent, 0.25))
            .transition_colors()
            .duration(move || motion::transition_ms(180.0))
            .hover(|s| s.border_color(theme::primary)),
        if is_phone {
            Elevation::Subtle
        } else {
            Elevation::Card
        },
    )
    .child(layout)
}
