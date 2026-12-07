//! Responsive `MediaCard` for albums, playlists, artists, podcasts, and radio
//! stations across Desktop, Pad, and Phone form factors.

use std::rc::Rc;

use nsh_base::button;
use nsh_core::prelude::*;

use super::{
    icons::{Icon, icon},
    motion,
    theme::{self, Elevated, Elevation, colors, font_size, radius},
};

/// Builder for a responsive square or circular media card.
pub struct MediaCard {
    title: SharedString,
    subtitle: SharedString,
    image_url: SharedString,
    seed: SharedString,
    badge: Option<SharedString>,
    circular: bool,
    on_press: Option<Rc<dyn Fn()>>,
    on_play: Option<Rc<dyn Fn()>>,
}

/// Convenience constructor for [`MediaCard`].
pub fn media_card(title: impl Into<SharedString>, subtitle: impl Into<SharedString>) -> MediaCard {
    MediaCard::new(title, subtitle)
}

fn sanitize_subtitle(raw: &str) -> SharedString {
    if raw.is_empty() {
        return SharedString::default();
    }
    let mut out = String::with_capacity(raw.len());
    for part in raw.replace(['\r', '\n'], " ").split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out.into()
}

impl MediaCard {
    pub fn new(title: impl Into<SharedString>, subtitle: impl Into<SharedString>) -> Self {
        let title = title.into();
        let seed = title.clone();
        let raw_subtitle: SharedString = subtitle.into();
        Self {
            title,
            subtitle: sanitize_subtitle(&raw_subtitle),
            image_url: SharedString::default(),
            seed,
            badge: None,
            circular: false,
            on_press: None,
            on_play: None,
        }
    }

    pub fn image_url(mut self, url: impl Into<SharedString>) -> Self {
        self.image_url = url.into();
        self
    }

    pub fn seed(mut self, seed: impl Into<SharedString>) -> Self {
        self.seed = seed.into();
        self
    }

    pub fn badge(mut self, badge: impl Into<SharedString>) -> Self {
        let b = badge.into();
        if !b.is_empty() {
            self.badge = Some(b);
        }
        self
    }

    pub fn circular(mut self, circular: bool) -> Self {
        self.circular = circular;
        self
    }

    pub fn on_press(mut self, f: impl Fn() + 'static) -> Self {
        self.on_press = Some(Rc::new(f));
        self
    }

    pub fn on_play(mut self, f: impl Fn() + 'static) -> Self {
        self.on_play = Some(Rc::new(f));
        self
    }
}

impl IntoElement for MediaCard {
    fn into_element(self) -> AnyElement {
        let MediaCard {
            title,
            subtitle,
            image_url,
            seed,
            badge,
            circular,
            on_press,
            on_play,
        } = self;

        let (grad_a, grad_b) = theme::fallback_cover_gradient(&seed);
        let is_phone = untracked(theme::detect_device_form).is_phone();
        let card_r = if is_phone {
            radius::CONTROL
        } else {
            radius::CARD
        };
        let cover_radius = if circular {
            px(radius::PILL)
        } else {
            px(card_r)
        };
        let fallback_radius = if circular {
            px(radius::PILL)
        } else {
            px((card_r - 1.0).max(0.0))
        };
        let has_img = !image_url.is_empty();
        let a11y_label: SharedString = if subtitle.is_empty() {
            title.clone()
        } else {
            format!("{title} · {subtitle}").into()
        };

        let fallback = if has_img {
            view()
                .absolute()
                .top(px(1.0))
                .right(px(1.0))
                .bottom(px(1.0))
                .left(px(1.0))
                .rounded(fallback_radius)
        } else {
            view()
                .absolute()
                .inset_0()
                .size_full()
                .rounded(cover_radius)
        }
        .bg_linear_to_br()
        .gradient_from(AdaptiveColor::new(grad_a, grad_a))
        .gradient_to(AdaptiveColor::new(grad_b, grad_b))
        .items_center()
        .justify_center()
        .pointer_events(PointerEvents::None)
        .child(icon(Icon::Disc, 36.0, colors::NP_MUTED).opacity(0.55));

        let resolved_img_sig: Option<Signal<SharedString>> = if has_img
            && (image_url.starts_with("http://") || image_url.starts_with("https://"))
            && let Some(store) = use_context::<crate::state::AppStore>()
            && !store.active_plugin_proxy().is_system()
        {
            let sig = signal(SharedString::default());
            store.resolve_proxied_image_uri(&image_url, &seed, 240, move |uri| {
                sig.set(uri);
            });
            Some(sig)
        } else {
            None
        };

        let clip_frame = view()
            .absolute()
            .inset_0()
            .size_full()
            .rounded(cover_radius)
            .overflow_hidden()
            .child(fallback)
            .children(has_img.then(|| {
                let direct_url = image_url;
                view()
                    .absolute()
                    .inset_0()
                    .size_full()
                    .transition_transform()
                    .duration(move || motion::transition_ms(220.0))
                    .group_hover(|s| if reduce_motion() { s } else { s.scale(1.04) })
                    .child(if let Some(sig) = resolved_img_sig {
                        when(
                            move || sig.with(|u| !u.is_empty()),
                            move || {
                                image(move || sig.get())
                                    .object_fit(ResizeMode::Cover)
                                    .size_full()
                                    .rounded(cover_radius)
                                    .transition_opacity()
                                    .duration(move || motion::transition_ms(200.0))
                            },
                        )
                        .into_element()
                    } else {
                        image(direct_url)
                            .object_fit(ResizeMode::Cover)
                            .size_full()
                            .rounded(cover_radius)
                            .transition_opacity()
                            .duration(move || motion::transition_ms(200.0))
                            .into_element()
                    })
            }))
            .child(
                view()
                    .absolute()
                    .inset_0()
                    .size_full()
                    .rounded(cover_radius)
                    .border_1()
                    .border_color(move || theme::border().opacity(0.7))
                    .pointer_events(PointerEvents::None),
            )
            .children(badge.map(|label| {
                view()
                    .absolute()
                    .top(px(if is_phone { 6.0 } else { 8.0 }))
                    .left(px(if is_phone { 6.0 } else { 8.0 }))
                    .px(px(if is_phone { 6.0 } else { 8.0 }))
                    .py_0p5()
                    .rounded_full()
                    .bg(colors::MEDIA_BADGE_BG)
                    .pointer_events(PointerEvents::None)
                    .child(
                        text(label)
                            .number_of_lines(1)
                            .text_size(px(if is_phone { 9.5 } else { font_size::MICRO }))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors::MEDIA_BADGE_FG),
                    )
            }));

        let cover = Elevated::elevation(
            view().w_full().aspect_square().rounded(cover_radius),
            if is_phone {
                Elevation::Subtle
            } else {
                Elevation::Card
            },
        )
        .child(clip_frame)
        .children(on_play.map(|play_cb| {
            // Desktop reveals play FAB on hover (and keeps keyboard focusability);
            // Pad/Phone renders a sleek frosted corner play pill with generous hit_slop.
            let title_play: SharedString = format!("Play {title}").into();
            view()
                .absolute()
                .right(px(if is_phone { 6.0 } else { 8.0 }))
                .bottom(px(if is_phone { 6.0 } else { 8.0 }))
                .opacity(move || {
                    if theme::detect_device_form().is_desktop() {
                        0.0_f32
                    } else {
                        0.92_f32
                    }
                })
                .translate_y(move || {
                    if theme::detect_device_form().is_desktop() && !reduce_motion() {
                        px(6.0)
                    } else {
                        px(0.0)
                    }
                })
                .transition_all()
                .duration(move || motion::transition_ms(180.0))
                .group_hover(|s| s.opacity(1.0).translate_y(px(0.0)))
                .child(
                    button()
                        .on_press(move || {
                            motion::haptic_light();
                            play_cb();
                        })
                        .accessibility_label(title_play)
                        .hit_slop(move || {
                            if theme::detect_device_form().is_phone() {
                                EdgeInsets::all(px(8.0))
                            } else if theme::detect_device_form().is_touch() {
                                EdgeInsets::all(px(6.0))
                            } else {
                                EdgeInsets::default()
                            }
                        })
                        .size(move || {
                            let form = theme::detect_device_form();
                            if form.is_phone() {
                                px(28.0)
                            } else if form.is_touch() {
                                px(32.0)
                            } else {
                                px(36.0)
                            }
                        })
                        .rounded_full()
                        .bg(move || {
                            if theme::detect_device_form().is_phone() {
                                colors::MEDIA_BADGE_BG
                            } else {
                                theme::primary()
                            }
                        })
                        .border_1()
                        .border_color(move || {
                            if theme::detect_device_form().is_phone() {
                                colors::NP_BORDER
                            } else {
                                colors::TRANSPARENT
                            }
                        })
                        .elevation(if is_phone {
                            Elevation::Subtle
                        } else {
                            Elevation::Floating
                        })
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(theme::primary_hover).scale(1.06))
                        .active(|s| s.scale(motion::press_scale))
                        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                        .child(view().pl(px(1.0)).child(icon(
                            Icon::Play,
                            if is_phone { 11.5 } else { 14.0 },
                            colors::PRIMARY_FOREGROUND,
                        ))),
                )
        }));

        let caption = view()
            .w_full()
            .px_0p5()
            .gap(px(if is_phone { 1.5 } else { 2.0 }))
            .when(circular, |v| v.items_center())
            .child(
                text(title)
                    .number_of_lines(1)
                    .text_size(px(if is_phone { 13.0 } else { font_size::BODY }))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::fg),
            )
            .children((!subtitle.is_empty()).then(|| {
                text(subtitle)
                    .number_of_lines(1)
                    .text_size(px(if is_phone { 11.5 } else { font_size::CAPTION }))
                    .text_color(theme::muted_fg)
            }));

        let card_pad = move || {
            let form = theme::detect_device_form();
            if form.is_desktop() {
                px(8.0)
            } else if form.is_phone() {
                px(0.0)
            } else {
                px(4.0)
            }
        };

        button()
            .group()
            .accessibility_label(a11y_label)
            .on_press(move || {
                motion::haptic_selection();
                if let Some(cb) = &on_press {
                    cb();
                }
            })
            .w_full()
            .p(card_pad)
            .gap(move || {
                if theme::detect_device_form().is_phone() {
                    px(5.0)
                } else {
                    px(8.0)
                }
            })
            .rounded(px(if is_phone { radius::CARD } else { radius::LG }))
            .bg(colors::TRANSPARENT)
            .transition_all()
            .duration(move || motion::transition_ms(160.0))
            .hover(|s| s.bg(theme::hover))
            .active(|s| s.bg(theme::press).scale(motion::press_scale))
            .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
            .child(cover)
            .child(caption)
            .into_element()
    }
}
