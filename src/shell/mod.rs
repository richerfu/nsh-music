//! Adaptive application shells across Desktop, Pad, and Phone form factors.

pub mod desktop;
pub mod device;
pub mod pad;
pub mod phone;

pub use device::device_shell;

use crate::{
    state::{ActiveModal, AppStore, Route},
    ui::{
        Icon,
        controls::source_pill,
        theme::{self, DeviceForm, layout},
    },
};
use nsh_base::ButtonElement;
use nsh_core::prelude::*;
use nsh_music_core::model::NavItem;

/// Transparent window-drag band covering the reserved desktop hidden-titlebar
/// region (`y = 0..title_bar().top`, inset horizontally past native traffic
/// lights / caption buttons) when a Desktop window is resized to compact Pad or
/// Phone form factor.
pub(crate) fn desktop_title_bar_drag_strip() -> impl IntoElement {
    desktop_title_bar_drag_strip_with_id("compact-window-drag-strip")
}

pub(crate) fn desktop_title_bar_drag_strip_with_id(test_id: &'static str) -> impl IntoElement {
    when(
        move || os().is_desktop() && nsh_core::element::desktop::title_bar().top.0 > 0.0,
        move || {
            view()
                .test_id(test_id)
                .absolute()
                .top_0()
                .left(move || px(nsh_core::element::desktop::title_bar().left.0))
                .right(move || px(nsh_core::element::desktop::title_bar().right.0))
                .h(move || px(nsh_core::element::desktop::title_bar().top.0))
                .window_drag(true)
        },
    )
}

fn can_pin_sidebar() -> bool {
    let insets = theme::chrome_safe_area();
    window().width.0 - insets.left - insets.right >= layout::PAD_SIDEBAR + layout::MIN_PAD_WIDTH
}

fn pad_sidebar_expanded(store: AppStore) -> bool {
    can_pin_sidebar() && store.pad_sidebar_expanded.get()
}

/// Both the grid and track columns use the width that remains after navigation.
pub(crate) fn workspace_width(store: AppStore, form: DeviceForm) -> f32 {
    let insets = theme::chrome_safe_area();
    let width = window().width.0;
    if form.is_desktop() {
        return width
            - if store.sidebar_collapsed.get() {
                layout::DESKTOP_RAIL
            } else {
                layout::DESKTOP_SIDEBAR
            };
    }
    let nav = match form {
        DeviceForm::Pad { landscape: true } if pad_sidebar_expanded(store) => layout::PAD_SIDEBAR,
        DeviceForm::Pad { landscape: true } => layout::PAD_RAIL,
        _ => 0.0,
    };
    width - insets.left - insets.right - nav
}

fn source_switcher(store: AppStore) -> ButtonElement {
    source_pill(
        move || store.active_source_name(),
        move || {
            store
                .active_modal
                .with(|m| matches!(m, ActiveModal::SourceSwitcher))
        },
        move || {
            if store.mobile_drawer_open.get_untracked() {
                store.set_mobile_drawer_open(false);
            }
            store.open_modal(ActiveModal::SourceSwitcher);
        },
    )
    .accessibility_label(move || {
        Some(SharedString::from(format!(
            "{} · {}",
            store.t("dialog.source_switcher.title"),
            store.active_source_name()
        )))
    })
}

fn nav_icon(store: AppStore, label: &str, fallback: Icon) -> Icon {
    store
        .nav_item(label)
        .map_or(fallback, |item| Icon::from_nav(&item.icon, fallback))
}

pub(crate) fn active_custom_nav(store: AppStore) -> Vec<NavItem> {
    let mut seen = std::collections::HashSet::new();
    store
        .active_source_entry()
        .filter(|entry| entry.capabilities.contains("browse"))
        .map(|entry| {
            entry
                .info
                .navigation
                .into_iter()
                .filter(|item| {
                    item.builtin.is_empty()
                        && !item.page.trim().is_empty()
                        && !item.title.trim().is_empty()
                        && seen.insert(item.page.clone())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn route_matches(current: &Route, target: &Route, custom_nav: &[NavItem]) -> bool {
    match (current, target) {
        (Route::Browse { page: a, .. }, Route::Browse { page: b, .. }) => {
            if b.is_empty() {
                a.is_empty() || !custom_nav.iter().any(|item| item.page == *a)
            } else {
                a == b
            }
        }
        (
            Route::Settings | Route::SettingsDetail(_) | Route::PluginDetail { .. },
            Route::Settings,
        ) => true,
        _ => current == target,
    }
}

fn playback_button(store: AppStore, diameter: f32) -> ButtonElement {
    let loading = computed(move || {
        store
            .playback_status
            .with(nsh_music_audio::PlaybackStatus::is_loading)
    });
    crate::ui::controls::play_pause_button_buffering(
        store.is_playing,
        loading,
        diameter,
        move || {
            if loading.get() {
                store.t("player.buffering")
            } else if store.is_playing.get() {
                store.t("player.pause")
            } else {
                store.t("player.play")
            }
        },
        move || store.toggle_play(),
    )
    .disabled(move || store.current_track.with(Option::is_none) && store.queue.with(Vec::is_empty))
}
