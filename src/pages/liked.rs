//! Library Hub, Liked Songs, User Playlists management, and Recently Played pages
//! aligned with `mygo-music`: zero mock strings, virtualized track lists
//! (`ListViewport::Parent`), `240px` expanded card artwork, reactive capability
//! gating, and shimmer loading skeletons.

use std::rc::Rc;

use nsh_base::button;
use nsh_core::prelude::*;
use nsh_music_core::model::Playlist;

use crate::pages::{
    ARTWORK_SIZE_CARD, PagesOwner, ReactiveTrackListSource, card_grid, page_scroll,
    page_scroll_paginated, pagination_footer, reactive_virtual_track_list, shimmer_card_grid,
    shimmer_track_list, shuffle_and_play, sized_artwork_url, virtual_track_list,
};
use crate::state::{ActiveModal, AppStore, Route};
use crate::ui::theme::{colors, font_size, radius};
use crate::ui::{
    DeviceForm, Elevated, Elevation, Icon, empty_state, empty_state_with_actions, ghost_button,
    icon, media_card, motion, primary_button, section_header, theme,
};

/// Unified Library hub (`Route::Library`):
/// - **Phone**: native grouped inset rows (`>= 54pt`, tinted icon badge, title,
///   count, `ChevronRight`) for Liked, Playlists, Recent, Local, Saved Albums.
/// - **Desktop / Pad**: responsive quick stat tiles + Playlists + Saved Albums
///   + Liked Songs preview.
pub fn library_page(store: AppStore, form: DeviceForm) -> View {
    if form.is_phone() {
        return phone_library_page(store, form);
    }

    let quick_cols = match form {
        DeviceForm::Desktop => 4u16,
        DeviceForm::Pad { .. } => 2u16,
        DeviceForm::Phone => 2u16,
    };

    let quick_tiles = view()
        .w_full()
        .grid()
        .grid_cols(quick_cols)
        .gap_3()
        .child(when(
            move || store.active_can("liked"),
            move || {
                library_stat_tile(
                    Icon::HeartFilled,
                    colors::PRIMARY,
                    move || store.nav_label("nav.liked"),
                    move || {
                        let n = store.liked_tracks.with(Vec::len).to_string();
                        store.t_fmt("track.count_fmt", &[("count", &n)])
                    },
                    move || store.navigate(Route::Liked),
                )
            },
        ))
        .child(when(
            move || store.has_playlists(),
            move || {
                library_stat_tile(
                    Icon::Library,
                    colors::AMBER,
                    move || store.t("nav.playlists"),
                    move || SharedString::from(store.playlists.with(Vec::len).to_string()),
                    move || store.navigate(Route::Playlists),
                )
            },
        ))
        .child(when(
            move || store.active_can("recent"),
            move || {
                library_stat_tile(
                    Icon::Disc,
                    colors::OK,
                    move || store.t("nav.recent"),
                    move || {
                        let n = store.recent_tracks.with(Vec::len).to_string();
                        store.t_fmt("track.count_fmt", &[("count", &n)])
                    },
                    move || store.navigate(Route::Recent),
                )
            },
        ))
        .child(library_stat_tile(
            Icon::Folder,
            colors::PRIMARY,
            move || store.t("nav.local"),
            move || {
                let _ = store.home_data.get();
                let n = store.local_source().local_track_count().to_string();
                store.t_fmt("track.count_fmt", &[("count", &n)])
            },
            move || store.navigate(Route::Local),
        ));

    let body = view()
        .w_full()
        .gap_6()
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap_3()
                .child(
                    text(move || store.t("nav.library"))
                        .role(AccessibilityRole::Header)
                        .text_size(px(if form.is_phone() {
                            font_size::TITLE_LG
                        } else {
                            font_size::DISPLAY
                        }))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::fg),
                )
                .child(when(
                    move || store.active_can("createPlaylist"),
                    move || {
                        primary_button(
                            move || store.t("library.create_playlist"),
                            move || {
                                store.open_modal(ActiveModal::CreatePlaylist {
                                    initial_track_id: None,
                                });
                            },
                        )
                    },
                )),
        )
        .child(quick_tiles)
        .child(when(
            move || store.has_playlists(),
            move || playlists_section(store, form),
        ))
        .child(saved_albums_block(store, form, false))
        .child(when(
            move || store.active_can("liked"),
            move || liked_tracks_block(store, form, true),
        ));

    page_scroll(form, body)
}

pub fn saved_albums_page(store: AppStore, form: DeviceForm) -> View {
    page_scroll_paginated(form, saved_albums_block(store, form, true), move || {
        store.load_more_saved_albums_auto();
    })
}

fn saved_albums_block(store: AppStore, form: DeviceForm, standalone: bool) -> View {
    let tasks = PagesOwner::capture();
    view().w_full().child(dynamic(move || {
        let albums = store.saved_albums.get();
        untracked(move || {
            if albums.is_empty() {
                if standalone {
                    return empty_state(
                        Icon::Disc,
                        store.nav_label("nav.saved_albums"),
                        store.t("common.empty"),
                    )
                    .into_element();
                }
                return view().into_element();
            }
            let cards: Vec<AnyElement> = albums
                .iter()
                .map(|alb| {
                    let aid = alb.id.clone();
                    let aid_play = alb.id.clone();
                    let artists: String = alb
                        .artists
                        .iter()
                        .map(|a| a.name.as_str())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sub = if artists.is_empty() {
                        store.t("track.unknown_artist").to_string()
                    } else {
                        artists
                    };
                    media_card(alb.name.clone(), sub)
                        .image_url(sized_artwork_url(&alb.image_url, ARTWORK_SIZE_CARD))
                        .seed(alb.id.clone())
                        .on_press(move || {
                            store.navigate(Route::AlbumDetail { id: aid.clone() });
                        })
                        .on_play(move || {
                            let src = store.active_source();
                            let id = aid_play.clone();
                            tasks.spawn(async move {
                                if let Ok(Ok(page)) = blocking(move || src.album(&id)).await
                                    && !page.tracks.is_empty()
                                {
                                    store.play_list(page.tracks, 0);
                                }
                            });
                        })
                        .into_element()
                })
                .collect();

            view()
                .w_full()
                .gap_3()
                .child(section_header(
                    move || store.nav_label("nav.saved_albums"),
                    None,
                    None,
                    None,
                ))
                .child(card_grid(store, form, cards))
                .child(pagination_footer(
                    store,
                    form,
                    "saved-albums-load-more-btn",
                    move || store.saved_albums_more.get(),
                    move || store.saved_albums_loading_more.get(),
                    move || store.saved_albums_error.get(),
                    move || store.load_more_saved_albums(),
                ))
                .into_element()
        })
    }))
}

/// Liked Songs & User Playlists page (`Route::Liked`).
pub fn liked_page(store: AppStore, form: DeviceForm) -> View {
    let play_all = move || {
        store.play_liked(0);
    };
    let shuffle_all = move || {
        store.shuffle_play_liked();
    };

    let is_phone = form.is_phone();
    let hero = Elevated::elevation(
        view()
            .w_full()
            .p(px(if is_phone { 14.0 } else { 24.0 }))
            .gap(px(if is_phone { 12.0 } else { 16.0 }))
            .rounded(px(radius::CARD))
            .bg_linear_to_br()
            .gradient_from(theme::primary_soft())
            .gradient_to(theme::card())
            .border_1()
            .border_color(theme::border),
        if is_phone {
            Elevation::Subtle
        } else {
            Elevation::Card
        },
    )
    .child(
        view()
            .w_full()
            .flex_row()
            .items_center()
            .gap_3()
            .child(
                Elevated::elevation(
                    view()
                        .size(px(if is_phone { 38.0 } else { 88.0 }))
                        .flex_shrink_0()
                        .rounded(px(if is_phone {
                            radius::CONTROL
                        } else {
                            radius::LG
                        }))
                        .bg(theme::primary),
                    if is_phone {
                        Elevation::Subtle
                    } else {
                        Elevation::Card
                    },
                )
                .items_center()
                .justify_center()
                .child(icon(
                    Icon::HeartFilled,
                    if is_phone { 18.0 } else { 38.0 },
                    colors::PRIMARY_FOREGROUND,
                )),
            )
            .child(
                view()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap_0p5()
                    .children((!is_phone).then(|| {
                        text(move || store.nav_label("nav.liked"))
                            .role(AccessibilityRole::Header)
                            .number_of_lines(1)
                            .text_size(px(font_size::DISPLAY))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme::fg)
                    }))
                    .child(
                        text(move || {
                            let count = store.liked_tracks.with(Vec::len).to_string();
                            store.t_fmt("track.count_fmt", &[("count", &count)])
                        })
                        .text_size(px(if is_phone {
                            font_size::BODY
                        } else {
                            font_size::SUBTITLE
                        }))
                        .font_weight(if is_phone {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_phone {
                            theme::fg()
                        } else {
                            theme::muted_fg()
                        }),
                    ),
            ),
    )
    .child(if is_phone {
        view()
            .w_full()
            .gap_1p5()
            .child(
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        button()
                            .on_press(move || {
                                motion::haptic_light();
                                play_all();
                            })
                            .disabled(move || store.liked_tracks.with(Vec::is_empty))
                            .hit_slop(theme::hit_slop_y(4.0))
                            .flex_1()
                            .h(px(36.0))
                            .px_3p5()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap_1p5()
                            .rounded(px(radius::CONTROL))
                            .bg(theme::primary)
                            .hover(|s| s.bg(theme::primary_hover))
                            .active(|s| s.scale(motion::press_scale))
                            .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                            .disabled_style(|s| s.opacity(0.45))
                            .child(icon(Icon::Play, 14.0, colors::PRIMARY_FOREGROUND))
                            .child(
                                text(move || store.t("player.play_all"))
                                    .number_of_lines(1)
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::primary_fg),
                            ),
                    )
                    .child(
                        button()
                            .on_press(move || {
                                motion::haptic_light();
                                shuffle_all();
                            })
                            .disabled(move || store.liked_tracks.with(Vec::is_empty))
                            .hit_slop(theme::hit_slop_y(4.0))
                            .flex_1()
                            .h(px(36.0))
                            .px_3p5()
                            .flex_row()
                            .items_center()
                            .justify_center()
                            .gap_1p5()
                            .rounded(px(radius::CONTROL))
                            .bg(theme::secondary)
                            .border_1()
                            .border_color(theme::border)
                            .hover(|s| s.bg(theme::accent))
                            .active(|s| s.scale(motion::press_scale))
                            .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                            .disabled_style(|s| s.opacity(0.45))
                            .child(icon(Icon::Shuffle, 14.0, colors::FOREGROUND))
                            .child(
                                text(move || store.t("player.shuffle_all"))
                                    .number_of_lines(1)
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::fg),
                            ),
                    ),
            )
            .child(when(
                move || store.active_can("createPlaylist"),
                move || {
                    view().w_full().flex_row().justify_center().child(
                        ghost_button(
                            move || store.t("library.create_playlist"),
                            move || {
                                store.open_modal(ActiveModal::CreatePlaylist {
                                    initial_track_id: None,
                                });
                            },
                        )
                        .min_h(px(44.0)),
                    )
                },
            ))
    } else {
        view()
            .w_full()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap_2p5()
            .child(
                primary_button(move || store.t("player.play_all"), play_all)
                    .disabled(move || store.liked_tracks.with(Vec::is_empty)),
            )
            .child(
                ghost_button(move || store.t("player.shuffle_all"), shuffle_all)
                    .disabled(move || store.liked_tracks.with(Vec::is_empty)),
            )
            .child(when(
                move || store.active_can("createPlaylist"),
                move || {
                    ghost_button(
                        move || store.t("library.create_playlist"),
                        move || {
                            store.open_modal(ActiveModal::CreatePlaylist {
                                initial_track_id: None,
                            });
                        },
                    )
                },
            ))
    });

    let body = view()
        .w_full()
        .gap_6()
        .child(hero)
        .child(liked_tracks_block(store, form, false))
        .child(when(
            move || store.has_playlists(),
            move || playlists_section(store, form),
        ));

    page_scroll_paginated(form, body, move || {
        store.load_more_liked_auto();
    })
}

/// Playlists management directory (`Route::Playlists`).
pub fn playlists_page(store: AppStore, form: DeviceForm) -> View {
    let create_btn = move || {
        primary_button(
            move || store.t("library.create_playlist"),
            move || {
                store.open_modal(ActiveModal::CreatePlaylist {
                    initial_track_id: None,
                });
            },
        )
        .min_h(px(form.min_touch_target()))
    };

    let body = if form.is_phone() {
        view()
            .w_full()
            .child(when(
                move || store.active_can("createPlaylist"),
                move || {
                    view()
                        .w_full()
                        .pb_4()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .child(create_btn())
                },
            ))
            .child(playlists_grid_dynamic(store, form))
    } else {
        let top_row = view()
            .w_full()
            .flex_row()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_3()
            .child(
                text(move || store.t("nav.playlists"))
                    .role(AccessibilityRole::Header)
                    .text_size(px(font_size::DISPLAY))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme::fg),
            )
            .child(when(move || store.active_can("createPlaylist"), create_btn));

        view()
            .w_full()
            .gap_5()
            .child(top_row)
            .child(playlists_grid_dynamic(store, form))
    };

    page_scroll(form, body)
}

/// Recently Played tracks page (`Route::Recent`) with virtualized track table.
pub fn recent_page(store: AppStore, form: DeviceForm) -> View {
    let top_row = if form.is_phone() {
        view()
            .w_full()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                button()
                    .on_press(move || {
                        motion::haptic_light();
                        let tracks = store.recent_tracks.get_untracked();
                        if !tracks.is_empty() {
                            store.play_list(tracks, 0);
                        }
                    })
                    .disabled(move || store.recent_tracks.with(Vec::is_empty))
                    .hit_slop(theme::hit_slop_y(4.0))
                    .flex_1()
                    .h(px(36.0))
                    .px_3p5()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .rounded(px(radius::CONTROL))
                    .bg(theme::primary)
                    .hover(|s| s.bg(theme::primary_hover))
                    .active(|s| s.scale(motion::press_scale))
                    .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                    .disabled_style(|s| s.opacity(0.45))
                    .child(icon(Icon::Play, 14.0, colors::PRIMARY_FOREGROUND))
                    .child(
                        text(move || store.t("player.play_all"))
                            .number_of_lines(1)
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::primary_fg),
                    ),
            )
            .child(
                button()
                    .on_press(move || {
                        motion::haptic_light();
                        let tracks = store.recent_tracks.get_untracked();
                        shuffle_and_play(store, tracks);
                    })
                    .disabled(move || store.recent_tracks.with(Vec::is_empty))
                    .hit_slop(theme::hit_slop_y(4.0))
                    .flex_1()
                    .h(px(36.0))
                    .px_3p5()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .rounded(px(radius::CONTROL))
                    .bg(theme::secondary)
                    .border_1()
                    .border_color(theme::border)
                    .hover(|s| s.bg(theme::accent))
                    .active(|s| s.scale(motion::press_scale))
                    .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                    .disabled_style(|s| s.opacity(0.45))
                    .child(icon(Icon::Shuffle, 14.0, colors::FOREGROUND))
                    .child(
                        text(move || store.t("player.shuffle_all"))
                            .number_of_lines(1)
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::fg),
                    ),
            )
    } else {
        let action_btns = view()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                primary_button(
                    move || store.t("player.play_all"),
                    move || {
                        let tracks = store.recent_tracks.get_untracked();
                        if !tracks.is_empty() {
                            store.play_list(tracks, 0);
                        }
                    },
                )
                .disabled(move || store.recent_tracks.with(Vec::is_empty)),
            )
            .child(
                ghost_button(
                    move || store.t("player.shuffle_all"),
                    move || {
                        let tracks = store.recent_tracks.get_untracked();
                        shuffle_and_play(store, tracks);
                    },
                )
                .disabled(move || store.recent_tracks.with(Vec::is_empty)),
            );

        view()
            .w_full()
            .flex_row()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_3()
            .child(
                text(move || store.t("nav.recent"))
                    .role(AccessibilityRole::Header)
                    .text_size(px(font_size::DISPLAY))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme::fg),
            )
            .child(action_btns)
    };

    let body = view()
        .w_full()
        .gap_5()
        .child(top_row)
        .child(dynamic(move || {
            let loading = store.browse_loading.get();
            let tracks = store.recent_tracks.get();
            untracked(move || {
                if loading && tracks.is_empty() {
                    return shimmer_track_list(6).into_element();
                }
                if tracks.is_empty() {
                    return empty_state(Icon::Disc, store.t("common.empty"), store.t("nav.recent"))
                        .into_element();
                }
                let queue = Rc::new(tracks);
                virtual_track_list(store, form, queue, true, true, None, None).into_element()
            })
        }));

    page_scroll(form, body)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LikedViewMode {
    Loading,
    Empty,
    Items,
}

fn liked_tracks_block(store: AppStore, form: DeviceForm, preview_only: bool) -> View {
    let mode = computed(move || {
        let empty = store.liked_tracks.with(Vec::is_empty);
        let source_id = store.active_source_id.get();
        let state = if empty {
            if store.browse_loading.get() {
                LikedViewMode::Loading
            } else {
                LikedViewMode::Empty
            }
        } else {
            LikedViewMode::Items
        };
        (source_id, state)
    });

    view()
        .w_full()
        .gap_3()
        .children(preview_only.then(|| {
            section_header(
                move || store.nav_label("nav.liked"),
                None,
                Some(store.t("common.see_all")),
                Some(Rc::new(move || store.navigate(Route::Liked))),
            )
        }))
        .child(dynamic(move || {
            let (source_id, state) = mode.get();
            untracked(move || match state {
                LikedViewMode::Loading => shimmer_track_list(6).into_element(),
                LikedViewMode::Empty => {
                    empty_state(Icon::Heart, store.t("common.empty"), store.t("player.like"))
                        .into_element()
                }
                LikedViewMode::Items => {
                    let list = reactive_virtual_track_list(
                        store,
                        form,
                        ReactiveTrackListSource {
                            count: Rc::new(move || {
                                if preview_only {
                                    store.liked_tracks.with(|t| t.len().min(8))
                                } else {
                                    store.liked_tracks.with(Vec::len)
                                }
                            }),
                            track_at: Rc::new(move |idx| {
                                store.liked_tracks.with(|t| t.get(idx).cloned())
                            }),
                            keys: Rc::new(move || {
                                store.liked_tracks.with(|t| {
                                    let limit = if preview_only { 8 } else { t.len() };
                                    t.iter()
                                        .take(limit)
                                        .enumerate()
                                        .map(|(i, tr)| format!("{i}:{}", tr.id))
                                        .collect()
                                })
                            }),
                            on_play: Rc::new(move |idx| store.play_liked(idx)),
                            on_load_more: (!preview_only).then(|| {
                                Rc::new(move || store.load_more_liked_auto()) as Rc<dyn Fn()>
                            }),
                        },
                        true,
                        true,
                        None,
                        None,
                    )
                    .key(format!("liked-tracks:{source_id}:{preview_only}"));
                    if preview_only {
                        list.into_element()
                    } else {
                        view()
                            .w_full()
                            .gap_3()
                            .child(list)
                            .child(pagination_footer(
                                store,
                                form,
                                "liked-load-more-btn",
                                move || store.liked_more.get(),
                                move || store.liked_loading_more.get(),
                                move || store.liked_error.get(),
                                move || store.load_more_liked(),
                            ))
                            .into_element()
                    }
                }
            })
        }))
}

fn playlists_section(store: AppStore, form: DeviceForm) -> View {
    let header = view()
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(view().flex_1().min_w(px(0.0)).child(section_header(
            move || store.t("nav.playlists"),
            None,
            None,
            None,
        )))
        .child(when(
            move || store.active_can("createPlaylist") && store.playlists.with(|p| !p.is_empty()),
            move || {
                ghost_button(
                    move || store.t("library.create_playlist"),
                    move || {
                        store.open_modal(ActiveModal::CreatePlaylist {
                            initial_track_id: None,
                        });
                    },
                )
                .min_h(px(form.min_touch_target()))
            },
        ));

    view()
        .w_full()
        .gap_3()
        .child(header)
        .child(playlists_grid_dynamic(store, form))
}

fn playlists_grid_dynamic(store: AppStore, form: DeviceForm) -> View {
    let tasks = PagesOwner::capture();

    view().w_full().child(dynamic(move || {
        let loading = store.browse_loading.get();
        let playlists = store.playlists.get();
        let can_create = store.active_can("createPlaylist");

        untracked(move || {
            if loading && playlists.is_empty() {
                return shimmer_card_grid(store, form, 4, false).into_element();
            }

            if playlists.is_empty() {
                if can_create {
                    return empty_state_with_actions(
                        Icon::Library,
                        move || store.t("library.empty_playlists"),
                        move || store.t("library.empty_playlists_hint"),
                        view().child(primary_button(
                            move || store.t("library.create_playlist"),
                            move || {
                                store.open_modal(ActiveModal::CreatePlaylist {
                                    initial_track_id: None,
                                });
                            },
                        )),
                    )
                    .into_element();
                }
                return empty_state(
                    Icon::Library,
                    store.t("common.empty"),
                    store.t("nav.playlists"),
                )
                .into_element();
            }

            let cards: Vec<AnyElement> = playlists
                .iter()
                .map(|pl| playlist_card(store, tasks, pl))
                .collect();
            card_grid(store, form, cards).into_element()
        })
    }))
}

fn playlist_card(store: AppStore, tasks: PagesOwner, pl: &Playlist) -> AnyElement {
    let pid = pl.id.clone();
    let pid_play = pl.id.clone();
    let tracks = pl.tracks.clone();
    let count = if pl.tracks.is_empty() {
        pl.track_count
    } else {
        pl.tracks.len()
    };
    let count_str = count.to_string();
    let sub = if !pl.description.is_empty() {
        pl.description.clone()
    } else {
        store
            .t_fmt("track.count_fmt", &[("count", &count_str)])
            .to_string()
    };

    media_card(pl.name.clone(), sub)
        .image_url(sized_artwork_url(&pl.image_url, ARTWORK_SIZE_CARD))
        .seed(pl.id.clone())
        .badge(store.t_fmt("track.count_fmt", &[("count", &count_str)]))
        .on_press(move || {
            store.navigate(Route::PlaylistDetail { id: pid.clone() });
        })
        .on_play(move || {
            if !tracks.is_empty() {
                store.play_list(tracks.clone(), 0);
            } else {
                let src = store.active_source();
                let id = pid_play.clone();
                tasks.spawn(async move {
                    if let Ok(Ok(full)) = blocking(move || src.playlist(&id)).await
                        && !full.tracks.is_empty()
                    {
                        store.play_list(full.tracks, 0);
                    }
                });
            }
        })
        .into_element()
}

fn phone_library_page(store: AppStore, form: DeviceForm) -> View {
    let hairline = || {
        view()
            .w_full()
            .h(px(1.0))
            .pl(px(52.0))
            .child(view().w_full().h_full().bg(theme::border))
    };

    let primary_group = Elevated::elevation(
        view()
            .w_full()
            .rounded(px(radius::LG))
            .overflow_hidden()
            .bg(theme::card)
            .border_1()
            .border_color(theme::border)
            .child(when(
                move || store.active_can("liked"),
                move || {
                    view()
                        .w_full()
                        .child(phone_library_row(
                            Icon::HeartFilled,
                            colors::PRIMARY,
                            theme::primary_soft,
                            move || store.nav_label("nav.liked"),
                            move || {
                                let n = store.liked_tracks.with(Vec::len).to_string();
                                store.t_fmt("track.count_fmt", &[("count", &n)])
                            },
                            move || store.navigate(Route::Liked),
                        ))
                        .child(hairline())
                },
            ))
            .child(when(
                move || store.has_playlists(),
                move || {
                    view()
                        .w_full()
                        .child(phone_library_row(
                            Icon::Library,
                            colors::AMBER,
                            theme::amber_soft,
                            move || store.t("nav.playlists"),
                            move || SharedString::from(store.playlists.with(Vec::len).to_string()),
                            move || store.navigate(Route::Playlists),
                        ))
                        .child(hairline())
                },
            ))
            .child(when(
                move || store.active_can("recent"),
                move || {
                    view()
                        .w_full()
                        .child(phone_library_row(
                            Icon::Disc,
                            colors::OK,
                            theme::ok_soft,
                            move || store.t("nav.recent"),
                            move || {
                                let n = store.recent_tracks.with(Vec::len).to_string();
                                store.t_fmt("track.count_fmt", &[("count", &n)])
                            },
                            move || store.navigate(Route::Recent),
                        ))
                        .child(hairline())
                },
            ))
            .child(phone_library_row(
                Icon::Folder,
                colors::PRIMARY,
                theme::primary_soft,
                move || store.t("nav.local"),
                move || {
                    let _ = store.home_data.get();
                    let n = store.local_source().local_track_count().to_string();
                    store.t_fmt("track.count_fmt", &[("count", &n)])
                },
                move || store.navigate(Route::Local),
            )),
        Elevation::Subtle,
    );

    let body = view()
        .w_full()
        .gap_5()
        .child(primary_group)
        .child(when(
            move || store.has_playlists(),
            move || playlists_section(store, form),
        ))
        .child(saved_albums_block(store, form, false));

    page_scroll(form, body)
}

fn phone_library_row(
    glyph: Icon,
    tint: AdaptiveColor,
    badge_bg: impl IntoReactive<AdaptiveColor>,
    title: impl IntoReactive<SharedString>,
    trailing_value: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    button()
        .on_press(move || {
            motion::haptic_selection();
            on_press();
        })
        .w_full()
        .min_h(px(48.0))
        .px_3p5()
        .py_1p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2p5()
        .bg(colors::TRANSPARENT)
        .transition_colors()
        .duration(move || motion::transition_ms(120.0))
        .hover(|s| s.bg(theme::hover))
        .active(|s| s.bg(theme::press))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .flex_row()
                .items_center()
                .gap_2p5()
                .child(
                    view()
                        .size(px(28.0))
                        .flex_shrink_0()
                        .rounded(px(radius::SM))
                        .bg(badge_bg)
                        .items_center()
                        .justify_center()
                        .child(icon(glyph, 15.0, tint)),
                )
                .child(
                    text(title)
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(font_size::BODY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::fg),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(
                    text(trailing_value)
                        .number_of_lines(1)
                        .text_size(px(font_size::CAPTION))
                        .text_color(theme::muted_fg),
                )
                .child(icon(Icon::ChevronRight, 14.0, colors::MUTED_FOREGROUND)),
        )
}

fn library_stat_tile(
    glyph: Icon,
    tint: AdaptiveColor,
    title: impl IntoReactive<SharedString>,
    subtitle: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    button()
        .on_press(on_press)
        .w_full()
        .min_h(px(74.0))
        .p_3p5()
        .flex_row()
        .items_center()
        .gap_3()
        .rounded(px(radius::CARD))
        .bg(theme::card)
        .border_1()
        .border_color(theme::border)
        .elevation(Elevation::Subtle)
        .transition_all()
        .duration(move || motion::transition_ms(140.0))
        .hover(|s| s.bg(theme::accent))
        .active(|s| s.scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .child(
            view()
                .size(px(40.0))
                .flex_shrink_0()
                .rounded(px(radius::CONTROL))
                .bg(theme::secondary)
                .items_center()
                .justify_center()
                .child(icon(glyph, 20.0, tint)),
        )
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .gap_0p5()
                .child(
                    text(title)
                        .number_of_lines(1)
                        .text_size(px(font_size::BODY))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::fg),
                )
                .child(
                    text(subtitle)
                        .number_of_lines(1)
                        .text_size(px(font_size::CAPTION))
                        .text_color(theme::muted_fg),
                ),
        )
}
