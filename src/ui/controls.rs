//! Styled reusable UI controls wrapping `nsh_base` primitives with
//! `nsh-music` semantic tokens, adaptive touch targets (`>= 44pt` on
//! Pad/Phone), and reduced-motion-safe feedback.

use std::{
    f32::consts::{PI, TAU},
    rc::Rc,
};

use nsh_base::{
    ButtonElement, Input, SelectEntry, SelectItem, SelectValue, SheetEvent, SliderElement,
    SliderValue, SwitchElement, button, input, select, sheet, slider, switch,
};
use nsh_core::{
    animation::{Curve, EaseMode},
    canvas::{CanvasGradient, LineCap},
    geometry::{percentage, point},
    prelude::*,
};
use nsh_music_core::source::PluginCompatLevel;

use super::{
    icons::{Icon, icon, icon_reactive},
    motion,
    theme::{self, DeviceForm, Elevated, Elevation, colors, font_size, radius},
};

/// Icon-only button with adaptive sizing (`32pt` Desktop, `>= 44pt` touch on
/// Pad/Phone), hover wash, reduced-motion press scale, and accessibility label.
pub fn icon_button(
    kind: impl IntoReactive<Icon>,
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    icon_button_tinted(kind, theme::fg, label, on_press)
}

/// Icon-only button with an explicit reactive [`AdaptiveColor`] tint.
pub fn icon_button_tinted(
    kind: impl IntoReactive<Icon>,
    tint: impl IntoReactive<AdaptiveColor>,
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let label_rx = label.into_reactive();
    let touch_target = move || {
        let form = theme::detect_device_form();
        px(form.min_touch_target())
    };
    button()
        .on_press(on_press)
        .accessibility_label(move || Some(label_rx.get()))
        .min_w(touch_target)
        .min_h(touch_target)
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(colors::TRANSPARENT)
        .transition_all()
        .duration(move || motion::transition_ms(140.0))
        .hover(|s| s.bg(theme::hover))
        .active(|s| s.bg(theme::press).scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .disabled_style(|s| s.opacity(0.42))
        .child(icon_reactive(kind, 18.0, tint))
}

/// Icon-only button with explicit visual box size and icon glyph size.
/// Automatically expands `hit_slop` on touch devices so the tap target stays
/// `>= 44pt`.
pub fn icon_button_sized(
    kind: impl IntoReactive<Icon>,
    box_size: f32,
    glyph_size: f32,
    tint: impl IntoReactive<AdaptiveColor>,
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let label_rx = label.into_reactive();
    button()
        .on_press(on_press)
        .accessibility_label(move || Some(label_rx.get()))
        .hit_slop(move || {
            let min = theme::detect_device_form().min_touch_target();
            let extra = ((min - box_size) * 0.5).max(0.0);
            EdgeInsets::all(px(extra))
        })
        .size(px(box_size))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(colors::TRANSPARENT)
        .transition_all()
        .duration(move || motion::transition_ms(140.0))
        .hover(|s| s.bg(theme::hover))
        .active(|s| s.bg(theme::press).scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .disabled_style(|s| s.opacity(0.42))
        .child(icon_reactive(kind, glyph_size, tint))
}

/// Play / Pause circular primary button with spring settle glyph transition per
/// `DESIGN.md` Motion Inventory.
pub fn play_pause_button(
    playing: impl IntoReactive<bool>,
    diameter: f32,
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let playing_rx = playing.into_reactive();
    let label_rx = label.into_reactive();
    let initial = untracked(|| playing_rx.get());
    let morph = animated_value(if initial { 1.0 } else { 0.0 });
    let prev = stored(initial);

    {
        let playing_rx = playing_rx.clone();
        effect(move || {
            let now = playing_rx.get();
            if prev.replace(now) != now {
                motion::animate_spring(
                    &morph,
                    if now { 1.0 } else { 0.0 },
                    motion::spring_settle(),
                );
            }
        });
    }

    let glyph = (diameter * 0.44).clamp(14.0, 28.0);
    let hit = move || {
        let min = theme::detect_device_form().min_touch_target();
        let extra = ((min - diameter) * 0.5).max(0.0);
        EdgeInsets::all(px(extra))
    };

    button()
        .on_press(on_press)
        .accessibility_label(move || Some(label_rx.get()))
        .hit_slop(hit)
        .size(px(diameter))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(theme::primary)
        .elevation(Elevation::Subtle)
        .transition_all()
        .duration(move || motion::transition_ms(160.0))
        .hover(|s| s.bg(theme::primary_hover))
        .active(|s| s.scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .child(
            view()
                .size(px(glyph))
                .items_center()
                .justify_center()
                .pointer_events(PointerEvents::None)
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .bind_opacity(&morph.interpolate(&[0.0, 1.0], &[1.0, 0.0]))
                        .bind_scale(&morph.interpolate(&[0.0, 1.0], &[1.0, 0.72]))
                        .child(icon(Icon::Play, glyph, colors::PRIMARY_FOREGROUND)),
                )
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .bind_opacity(&morph.interpolate(&[0.0, 1.0], &[0.0, 1.0]))
                        .bind_scale(&morph.interpolate(&[0.0, 1.0], &[0.72, 1.0]))
                        .child(icon(Icon::Pause, glyph, colors::PRIMARY_FOREGROUND)),
                ),
        )
}

/// Play / Pause circular primary button that displays [`loading_spinner`] while
/// `buffering` is true and smoothly spring-morphs between Play and Pause otherwise.
pub fn play_pause_button_buffering(
    playing: impl IntoReactive<bool>,
    buffering: impl IntoReactive<bool>,
    diameter: f32,
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let playing_rx = playing.into_reactive();
    let buffering_rx = buffering.into_reactive();
    let label_rx = label.into_reactive();
    let initial = untracked(|| playing_rx.get());
    let morph = animated_value(if initial { 1.0 } else { 0.0 });
    let prev = stored(initial);

    {
        let playing_rx = playing_rx.clone();
        effect(move || {
            let now = playing_rx.get();
            if prev.replace(now) != now {
                motion::animate_spring(
                    &morph,
                    if now { 1.0 } else { 0.0 },
                    motion::spring_settle(),
                );
            }
        });
    }

    let glyph = (diameter * 0.44).clamp(14.0, 28.0);
    let hit = move || {
        let min = theme::detect_device_form().min_touch_target();
        let extra = ((min - diameter) * 0.5).max(0.0);
        EdgeInsets::all(px(extra))
    };

    button()
        .on_press(on_press)
        .accessibility_label(move || Some(label_rx.get()))
        .hit_slop(hit)
        .size(px(diameter))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(theme::primary)
        .elevation(Elevation::Subtle)
        .transition_all()
        .duration(move || motion::transition_ms(160.0))
        .hover(|s| s.bg(theme::primary_hover))
        .active(|s| s.scale(motion::press_scale))
        .disabled_style(|s| s.opacity(0.38))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .child(
            when(
                move || buffering_rx.get(),
                move || loading_spinner(glyph, colors::PRIMARY_FOREGROUND),
            )
            .otherwise(move || {
                view()
                    .size(px(glyph))
                    .items_center()
                    .justify_center()
                    .pointer_events(PointerEvents::None)
                    .child(
                        view()
                            .absolute()
                            .inset_0()
                            .items_center()
                            .justify_center()
                            .bind_opacity(&morph.interpolate(&[0.0, 1.0], &[1.0, 0.0]))
                            .bind_scale(&morph.interpolate(&[0.0, 1.0], &[1.0, 0.72]))
                            .child(icon(Icon::Play, glyph, colors::PRIMARY_FOREGROUND)),
                    )
                    .child(
                        view()
                            .absolute()
                            .inset_0()
                            .items_center()
                            .justify_center()
                            .bind_opacity(&morph.interpolate(&[0.0, 1.0], &[0.0, 1.0]))
                            .bind_scale(&morph.interpolate(&[0.0, 1.0], &[0.72, 1.0]))
                            .child(icon(Icon::Pause, glyph, colors::PRIMARY_FOREGROUND)),
                    )
            }),
        )
}

/// Animated Like Heart toggle button (`SPRING_POP` bounce when liked).
pub fn heart_button(
    liked: impl IntoReactive<bool>,
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let liked_rx = liked.into_reactive();
    let label_rx = label.into_reactive();
    let scale = animated_value(1.0);
    let was_liked = stored(untracked(|| liked_rx.get()));

    {
        let liked_rx = liked_rx.clone();
        effect(move || {
            let now = liked_rx.get();
            if was_liked.replace(now) != now && now {
                motion::pulse_pop(&scale);
            }
        });
    }

    let liked_for_icon = liked_rx.clone();
    let liked_for_tint = liked_rx.clone();
    let liked_for_sel = liked_rx;

    button()
        .selected(move || liked_for_sel.get())
        .on_press(move || {
            motion::haptic_light();
            on_press();
        })
        .accessibility_label(move || Some(label_rx.get()))
        .min_w(move || px(theme::detect_device_form().min_touch_target()))
        .min_h(move || px(theme::detect_device_form().min_touch_target()))
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(colors::TRANSPARENT)
        .hover(|s| s.bg(theme::hover))
        .active(|s| s.bg(theme::press))
        .disabled_style(|s| s.opacity(0.38))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .child(
            view()
                .pointer_events(PointerEvents::None)
                .bind_scale(&scale)
                .child(icon_reactive(
                    move || {
                        if liked_for_icon.get() {
                            Icon::HeartFilled
                        } else {
                            Icon::Heart
                        }
                    },
                    18.0,
                    move || {
                        if liked_for_tint.get() {
                            theme::primary()
                        } else {
                            theme::muted_fg()
                        }
                    },
                )),
        )
}

/// Capsule pill filter / navigation button with active highlight state.
/// On touch devices, wraps a sleek `32pt` visible capsule inside a `>= 44pt`
/// transparent touch target.
pub fn pill_button(
    label: impl IntoReactive<SharedString>,
    active: impl IntoReactive<bool>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let active_rx = active.into_reactive();
    let active_bg = active_rx.clone();
    let active_fg = active_rx.clone();
    let active_border = active_rx.clone();

    button()
        .group()
        .selected(move || active_rx.get())
        .on_press(move || {
            motion::haptic_selection();
            on_press();
        })
        .min_h(move || {
            if theme::detect_device_form().is_touch() {
                px(44.0)
            } else {
                px(30.0)
            }
        })
        .min_w(move || {
            if theme::detect_device_form().is_touch() {
                px(44.0)
            } else {
                px(0.0)
            }
        })
        .justify_center()
        .rounded_full()
        .bg(colors::TRANSPARENT)
        .transition_transform()
        .duration(move || motion::transition_ms(140.0))
        .active(|s| s.scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .disabled_style(|s| s.opacity(0.45))
        .child(
            view()
                .h(move || match theme::detect_device_form() {
                    DeviceForm::Phone => px(29.0),
                    DeviceForm::Pad { .. } => px(32.0),
                    DeviceForm::Desktop => px(30.0),
                })
                .px(move || match theme::detect_device_form() {
                    DeviceForm::Phone => px(11.0),
                    DeviceForm::Pad { .. } => px(13.0),
                    DeviceForm::Desktop => px(12.0),
                })
                .flex_row()
                .items_center()
                .justify_center()
                .gap_1p5()
                .rounded_full()
                .border_1()
                .border_color(move || {
                    if active_border.get() {
                        theme::primary().opacity(0.38)
                    } else {
                        theme::border()
                    }
                })
                .bg(move || {
                    if active_bg.get() {
                        theme::primary_soft()
                    } else {
                        theme::secondary()
                    }
                })
                .transition_colors()
                .duration(move || motion::transition_ms(150.0))
                .group_hover(|s| s.bg(theme::accent))
                .child(
                    text(label)
                        .number_of_lines(1)
                        .text_size(move || {
                            if theme::detect_device_form().is_phone() {
                                px(12.5)
                            } else {
                                px(font_size::SUBTITLE)
                            }
                        })
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            if active_fg.get() {
                                theme::primary()
                            } else {
                                theme::fg()
                            }
                        }),
                ),
        )
}

/// Primary Coral Rose action button.
/// Uses the unified [`radius::CONTROL`] (`10pt`) corner radius across Desktop,
/// Pad, and Phone; on touch devices wraps a sleek `36pt` visual surface inside
/// a transparent `>= 44pt` touch hit-box.
pub fn primary_button(
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let min_h = move || match theme::detect_device_form() {
        DeviceForm::Desktop => px(34.0),
        DeviceForm::Pad { .. } | DeviceForm::Phone => px(44.0),
    };
    let min_w = move || match theme::detect_device_form() {
        DeviceForm::Phone => px(64.0),
        DeviceForm::Pad { .. } | DeviceForm::Desktop => px(88.0),
    };
    button()
        .group()
        .on_press(move || {
            motion::haptic_light();
            on_press();
        })
        .min_w(min_w)
        .min_h(min_h)
        .justify_center()
        .rounded(px(radius::CONTROL))
        .bg(colors::TRANSPARENT)
        .transition_transform()
        .duration(move || motion::transition_ms(140.0))
        .active(|s| s.opacity(0.92).scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .disabled_style(|s| s.opacity(0.45))
        .child(
            Elevated::elevation(
                view()
                    .h(move || match theme::detect_device_form() {
                        DeviceForm::Phone | DeviceForm::Pad { .. } => px(36.0),
                        DeviceForm::Desktop => px(34.0),
                    })
                    .px(move || match theme::detect_device_form() {
                        DeviceForm::Phone => px(14.0),
                        DeviceForm::Pad { .. } | DeviceForm::Desktop => px(16.0),
                    })
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .rounded(px(radius::CONTROL))
                    .bg(theme::primary),
                Elevation::Subtle,
            )
            .transition_colors()
            .duration(move || motion::transition_ms(140.0))
            .group_hover(|s| s.bg(theme::primary_hover))
            .child(
                text(label)
                    .number_of_lines(1)
                    .text_size(move || {
                        if theme::detect_device_form().is_phone() {
                            px(13.5)
                        } else {
                            px(font_size::BODY)
                        }
                    })
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::primary_fg),
            ),
        )
}

/// Secondary action button matching [`primary_button`]'s exact `10pt`
/// (`radius::CONTROL`) geometry and height across Desktop, Pad, and Phone.
pub fn ghost_button(
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let min_h = move || match theme::detect_device_form() {
        DeviceForm::Desktop => px(34.0),
        DeviceForm::Pad { .. } | DeviceForm::Phone => px(44.0),
    };
    let min_w = move || match theme::detect_device_form() {
        DeviceForm::Phone => px(64.0),
        DeviceForm::Pad { .. } | DeviceForm::Desktop => px(88.0),
    };
    button()
        .group()
        .on_press(move || {
            motion::haptic_selection();
            on_press();
        })
        .min_w(min_w)
        .min_h(min_h)
        .justify_center()
        .rounded(px(radius::CONTROL))
        .bg(colors::TRANSPARENT)
        .transition_transform()
        .duration(move || motion::transition_ms(140.0))
        .active(|s| s.opacity(0.84).scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .disabled_style(|s| s.opacity(0.45))
        .child(
            view()
                .h(move || match theme::detect_device_form() {
                    DeviceForm::Phone | DeviceForm::Pad { .. } => px(36.0),
                    DeviceForm::Desktop => px(34.0),
                })
                .px(move || match theme::detect_device_form() {
                    DeviceForm::Phone => px(14.0),
                    DeviceForm::Pad { .. } | DeviceForm::Desktop => px(14.0),
                })
                .flex_row()
                .items_center()
                .justify_center()
                .gap_1p5()
                .rounded(px(radius::CONTROL))
                .bg(theme::secondary)
                .border_1()
                .border_color(theme::border)
                .transition_colors()
                .duration(move || motion::transition_ms(140.0))
                .group_hover(|s| s.bg(theme::accent))
                .child(
                    text(label)
                        .number_of_lines(1)
                        .text_size(move || {
                            if theme::detect_device_form().is_phone() {
                                px(13.5)
                            } else {
                                px(font_size::BODY)
                            }
                        })
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::fg),
                ),
        )
}

/// Soft destructive action button with optional leading glyph, matching the
/// exact [`radius::CONTROL`] (`10pt`) geometry and height of [`primary_button`]
/// and [`ghost_button`].
pub fn danger_button(
    glyph: Option<Icon>,
    label: impl IntoReactive<SharedString>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let min_h = move || match theme::detect_device_form() {
        DeviceForm::Desktop => px(34.0),
        DeviceForm::Pad { .. } | DeviceForm::Phone => px(44.0),
    };
    button()
        .group()
        .on_press(move || {
            motion::haptic_light();
            on_press();
        })
        .min_h(min_h)
        .justify_center()
        .rounded(px(radius::CONTROL))
        .bg(colors::TRANSPARENT)
        .transition_transform()
        .duration(move || motion::transition_ms(140.0))
        .active(|s| s.opacity(0.86).scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .disabled_style(|s| s.opacity(0.45))
        .child(
            view()
                .h(move || match theme::detect_device_form() {
                    DeviceForm::Phone | DeviceForm::Pad { .. } => px(36.0),
                    DeviceForm::Desktop => px(34.0),
                })
                .px(px(14.0))
                .flex_row()
                .items_center()
                .justify_center()
                .gap_1p5()
                .rounded(px(radius::CONTROL))
                .bg(theme::danger_soft)
                .border_1()
                .border_color(move || theme::danger().opacity(0.18))
                .transition_colors()
                .duration(move || motion::transition_ms(140.0))
                .group_hover(|s| s.opacity(0.88))
                .children(glyph.map(|g| icon(g, 14.0, colors::DANGER)))
                .child(
                    text(label)
                        .number_of_lines(1)
                        .text_size(move || {
                            if theme::detect_device_form().is_phone() {
                                px(13.5)
                            } else {
                                px(font_size::BODY)
                            }
                        })
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::danger),
                ),
        )
}

/// Controlled text input styled with semantic tokens and resolved `Hsla`
/// placeholder/caret/selection colors.
pub fn styled_input(value: Signal<String>, placeholder: impl IntoReactive<SharedString>) -> Input {
    let ph_rx = placeholder.into_reactive();
    let field_h = move || px(theme::detect_device_form().min_touch_target().max(36.0));
    input()
        .value(move || value.get())
        .on_change(move |next: &str| value.set(next.to_owned()))
        .placeholder(move || ph_rx.get().to_string())
        .placeholder_color(|| color(theme::muted_fg()))
        .caret_color(|| color(theme::primary()))
        .selection_color(|| color(theme::primary_soft()))
        .h(field_h)
        .min_h(field_h)
        .px_3()
        .text_size(px(font_size::BODY))
        .text_color(theme::fg)
        .rounded(px(radius::CONTROL))
        .bg(theme::card)
        .border_1()
        .border_color(theme::input_border)
        .focus(|s| s.border_color(theme::ring))
}

/// Controlled multiline text input (auto-growing up to a scrollable ceiling)
/// for multi-URL lists, pasted scripts, or `textarea` plugin settings.
pub fn styled_multiline_input(
    value: Signal<String>,
    placeholder: impl IntoReactive<SharedString>,
) -> Input {
    let ph_rx = placeholder.into_reactive();
    let min_field_h = move || match theme::detect_device_form() {
        DeviceForm::Desktop => px(88.0),
        DeviceForm::Pad { .. } | DeviceForm::Phone => px(96.0),
    };
    input()
        .multiline(true)
        .value(move || value.get())
        .on_change(move |next: &str| value.set(next.to_owned()))
        .placeholder(move || ph_rx.get().to_string())
        .placeholder_color(|| color(theme::muted_fg()))
        .caret_color(|| color(theme::primary()))
        .selection_color(|| color(theme::primary_soft()))
        .min_h(min_field_h)
        .max_h(px(220.0))
        .px_3()
        .py_2()
        .text_size(px(font_size::BODY))
        .text_color(theme::fg)
        .rounded(px(radius::CONTROL))
        .bg(theme::card)
        .border_1()
        .border_color(theme::input_border)
        .focus(|s| s.border_color(theme::ring))
}

/// Controlled toggle switch wrapping `nsh_base::switch` with fully styled
/// `track_style` and `thumb_style`.
pub fn styled_switch(
    checked: impl IntoReactive<bool>,
    label: impl IntoReactive<SharedString>,
    on_change: impl Fn(bool) + 'static,
) -> SwitchElement {
    let checked_rx = checked.into_reactive();
    let label_rx = label.into_reactive();
    let label_a11y = label_rx.clone();
    let label_for_gap = label_rx.clone();
    let label_for_show = label_rx.clone();
    switch()
        .checked(move || checked_rx.get())
        .accessibility_label(move || {
            let l = label_a11y.get();
            (!l.is_empty()).then_some(l)
        })
        .on_change(move |next: &bool| {
            motion::haptic_selection();
            on_change(*next);
        })
        .hit_slop(move || {
            if theme::detect_device_form().is_touch() {
                EdgeInsets::all(px(10.0))
            } else {
                EdgeInsets::all(px(4.0))
            }
        })
        .flex_row()
        .items_center()
        .gap(move || {
            if label_for_gap.get().is_empty() {
                px(0.0)
            } else if theme::detect_device_form().is_phone() {
                px(8.0)
            } else {
                px(12.0)
            }
        })
        .disabled_style(|s| s.opacity(0.45))
        .track_style(|s| {
            s.w(move || {
                if theme::detect_device_form().is_phone() {
                    px(40.0)
                } else {
                    px(44.0)
                }
            })
            .h(move || {
                if theme::detect_device_form().is_phone() {
                    px(24.0)
                } else {
                    px(26.0)
                }
            })
            .p(move || {
                if theme::detect_device_form().is_phone() {
                    px(2.5)
                } else {
                    px(3.0)
                }
            })
            .rounded_full()
            .bg(theme::muted)
            .border_1()
            .border_color(theme::border)
            .transition_colors()
            .duration(move || motion::transition_ms(160.0))
            .checked(|s| s.bg(theme::primary).border_color(theme::primary))
        })
        .thumb_style(|s| {
            s.size(move || {
                if theme::detect_device_form().is_phone() {
                    px(17.0)
                } else {
                    px(18.0)
                }
            })
            .rounded_full()
            .bg(colors::SWITCH_THUMB)
            .shadow_sm()
            .transition_transform()
            .duration(move || motion::transition_ms(180.0))
            .checked(|s| {
                s.translate_x(move || {
                    if theme::detect_device_form().is_phone() {
                        px(16.0)
                    } else {
                        px(18.0)
                    }
                })
            })
        })
        .child(when(
            move || !label_for_show.get().is_empty(),
            move || {
                let label_text = label_rx.clone();
                text(move || label_text.get())
                    .text_size(move || {
                        if theme::detect_device_form().is_phone() {
                            px(font_size::CAPTION)
                        } else {
                            px(font_size::BODY)
                        }
                    })
                    .text_color(move || {
                        if theme::detect_device_form().is_phone() {
                            theme::muted_fg()
                        } else {
                            theme::fg()
                        }
                    })
            },
        ))
}

/// Controlled horizontal slider wrapping `nsh_base::slider` with styled
/// track, indicator rail, active range fill, and thumb.
pub fn styled_slider(
    value: impl IntoReactive<f64>,
    min: f64,
    max: f64,
    step: f64,
    label: impl IntoReactive<SharedString>,
    on_change: impl Fn(f64) + 'static,
) -> SliderElement {
    let value_rx = value.into_reactive();
    let label_rx = label.into_reactive();
    slider()
        .value(move || Some(SliderValue::Single(value_rx.get())))
        .min(min)
        .max(max)
        .step(step)
        .accessibility_label(move || Some(label_rx.get()))
        .on_change(move |v: &SliderValue| on_change(v.start()))
        .track_style(|s| {
            s.h(move || {
                let form = theme::detect_device_form();
                if form.is_touch() {
                    px(form.min_touch_target())
                } else {
                    px(22.0)
                }
            })
            .w_full()
            .justify_center()
        })
        .indicator_style(|s| {
            s.h(move || {
                if theme::detect_device_form().is_phone() {
                    px(3.5)
                } else {
                    px(4.0)
                }
            })
            .w_full()
            .rounded_full()
            .bg(theme::track_rail)
        })
        .range_style(|s| s.rounded_full().bg(theme::primary))
        .thumb_class(
            "hover:scale-115 active:scale-125 focus-visible:outline-2 focus-visible:outline-ring",
        )
        .thumb_style(|s| {
            s.size(move || {
                if theme::detect_device_form().is_phone() {
                    px(16.0)
                } else {
                    px(14.0)
                }
            })
            .rounded_full()
            .bg(colors::SWITCH_THUMB)
            .border_2()
            .border_color(theme::primary)
            .shadow_sm()
            .transition_transform()
            .duration(move || motion::transition_ms(140.0))
        })
}

/// Controlled dropdown / bottom-sheet select following the active [`DeviceForm`]
/// (bottom picker sheet on Phone across all OSes, anchored dropdown on Desktop/Pad).
pub fn styled_select(
    items: Vec<SelectItem>,
    value: impl IntoReactive<Option<SharedString>>,
    placeholder: impl IntoReactive<SharedString>,
    label: impl IntoReactive<SharedString>,
    on_change: impl Fn(Option<SharedString>) + 'static,
) -> AnyElement {
    let value_rx = value.into_reactive();
    let ph_rx = placeholder.into_reactive();
    let label_rx = label.into_reactive();
    let lookup_items = Rc::new(items.clone());

    if theme::detect_device_form().uses_bottom_sheet_popups() {
        let open = signal(false);
        let on_change_rc: Rc<dyn Fn(Option<SharedString>)> = Rc::new(on_change);
        let value_for_trigger = value_rx.clone();
        let value_for_sheet = value_rx;
        let label_for_trigger = label_rx.clone();
        let label_for_sheet = label_rx;
        let lookup_for_trigger = Rc::clone(&lookup_items);
        let items_for_sheet = Rc::new(items);

        return view()
            .w_full()
            .child(
                button()
                    .accessibility_label(move || Some(label_for_trigger.get()))
                    .on_press(move || {
                        dismiss_keyboard();
                        motion::haptic_selection();
                        open.set(true);
                    })
                    .w_full()
                    .min_h(move || px(theme::detect_device_form().min_touch_target()))
                    .px_3()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .rounded(px(radius::CONTROL))
                    .bg(theme::card)
                    .border_1()
                    .border_color(theme::input_border)
                    .hover(|s| s.bg(theme::accent))
                    .active(|s| s.bg(theme::press).scale(motion::press_scale))
                    .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                    .child(
                        text(move || {
                            let chosen = value_for_trigger.get();
                            chosen
                                .as_ref()
                                .and_then(|v| {
                                    lookup_for_trigger
                                        .iter()
                                        .find(|it| &it.value == v)
                                        .map(|it| it.title.clone())
                                })
                                .or(chosen)
                                .unwrap_or_else(|| ph_rx.get())
                        })
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(13.5))
                        .text_color(theme::fg),
                    )
                    .child(icon(Icon::ChevronDown, 14.0, colors::MUTED_FOREGROUND)),
            )
            .child(
                sheet()
                    .open(move || Some(open.get()))
                    .side(Placement::Bottom)
                    .close_on_escape(true)
                    .close_on_backdrop_press(true)
                    .close_on_swipe(true)
                    .grabber(true)
                    .grabber_style(|s| {
                        s.w(px(36.0))
                            .h(px(4.0))
                            .rounded_full()
                            .bg(theme::border_strong)
                            .self_center()
                            .mt_2()
                            .mb_1p5()
                    })
                    .backdrop_style(|s| s.bg(theme::scrim))
                    .popup_style(|s| {
                        s.w_full()
                            .rounded_t(px(radius::SHEET))
                            .bg(theme::card_elevated)
                            .border_t_1()
                            .border_color(theme::border)
                            .pl(move || px(theme::chrome_safe_area().left + 12.0))
                            .pr(move || px(theme::chrome_safe_area().right + 12.0))
                            .pb(move || {
                                let kb = keyboard_height().0;
                                let raw_bottom = safe_area().bottom.0;
                                if kb > raw_bottom + 0.5 {
                                    // `nsh-base` lifts bottom sheets by `(kb - safe_area.bottom).max(0)`,
                                    // so keep `safe_area.bottom` in padding to clear the IME completely.
                                    px(raw_bottom + 12.0)
                                } else {
                                    let extra = if theme::is_harmony_mobile() {
                                        8.0
                                    } else {
                                        14.0
                                    };
                                    px(theme::bottom_chrome_inset() + extra)
                                }
                            })
                            .elevation(Elevation::Modal)
                    })
                    .on_open_change(move |e: &SheetEvent| {
                        if let SheetEvent::OpenChange(next, _) = e {
                            open.set(*next);
                        }
                    })
                    .child(
                        view()
                            .w_full()
                            .gap_1p5()
                            .child(
                                text(move || label_for_sheet.get())
                                    .w_full()
                                    .text_center()
                                    .pb_1()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::fg),
                            )
                            .child(view().w_full().h(px(1.0)).bg(theme::border))
                            .child(
                                scroll()
                                    .w_full()
                                    .max_h(move || {
                                        let win_h = window().height.0;
                                        let kb = keyboard_height().0;
                                        let avail =
                                            (win_h - theme::top_chrome_inset() - kb - 120.0)
                                                .max(80.0);
                                        px((win_h * 0.55).min(avail))
                                    })
                                    .child(dynamic(move || {
                                        if !open.get() {
                                            return view().into_element();
                                        }
                                        let current = value_for_sheet.get();
                                        let opts = Rc::clone(&items_for_sheet);
                                        let cb = Rc::clone(&on_change_rc);
                                        untracked(move || {
                                            let mut list = view().w_full().gap_0p5();
                                            for opt in opts.iter() {
                                                let selected = current
                                                    .as_ref()
                                                    .is_some_and(|v| v == &opt.value);
                                                let next_val = opt.value.clone();
                                                let cb_item = Rc::clone(&cb);
                                                list = list.child(
                                                    button()
                                                        .selected(selected)
                                                        .disabled(opt.disabled)
                                                        .accessibility_label(Some(
                                                            opt.title.clone(),
                                                        ))
                                                        .on_press(move || {
                                                            motion::haptic_selection();
                                                            open.set(false);
                                                            cb_item(Some(next_val.clone()));
                                                        })
                                                        .w_full()
                                                        .min_w(px(0.0))
                                                        .min_h(px(44.0))
                                                        .px_3()
                                                        .py_2()
                                                        .flex_row()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .rounded(px(radius::CONTROL))
                                                        .bg(if selected {
                                                            theme::selected()
                                                        } else {
                                                            colors::TRANSPARENT
                                                        })
                                                        .hover(|s| s.bg(theme::hover))
                                                        .active(|s| s.bg(theme::press))
                                                        .disabled_style(|s| s.opacity(0.45))
                                                        .child(
                                                            text(opt.title.clone())
                                                                .flex_1()
                                                                .min_w(px(0.0))
                                                                .number_of_lines(1)
                                                                .text_size(px(14.0))
                                                                .font_weight(if selected {
                                                                    FontWeight::SEMIBOLD
                                                                } else {
                                                                    FontWeight::MEDIUM
                                                                })
                                                                .text_color(if selected {
                                                                    theme::primary()
                                                                } else {
                                                                    theme::fg()
                                                                }),
                                                        )
                                                        .children(selected.then(|| {
                                                            icon(Icon::Check, 16.0, colors::PRIMARY)
                                                        })),
                                                );
                                            }
                                            list.into_element()
                                        })
                                    })),
                            ),
                    ),
            )
            .into_element();
    }

    let value_for_select = value_rx.clone();
    let value_for_trigger = value_rx;

    let min_h = move || px(theme::detect_device_form().min_touch_target().max(36.0));

    select()
        .items(items)
        .value(move || SelectValue::from(value_for_select.get()))
        .on_change(move |next: &Option<SharedString>| {
            motion::haptic_selection();
            on_change(next.clone());
        })
        .accessibility_label(move || Some(label_rx.get()))
        .offset(px(6.0))
        .margin(px(8.0))
        .backdrop_style(|s| s.bg(theme::scrim))
        .popup_style(|s| {
            if os().is_desktop() {
                s.max_w(move || px((window().width.0 - 24.0).clamp(200.0, 340.0)))
                    .p_1p5()
                    .rounded(px(radius::CARD))
                    .border_1()
                    .border_color(theme::border)
                    .bg(theme::popover)
                    .elevation(Elevation::Popover)
            } else {
                s.rounded_t(px(radius::SHEET))
                    .bg(theme::card_elevated)
                    .border_t_1()
                    .border_color(theme::border)
                    .pt_3()
                    .pl(move || px(theme::chrome_safe_area().left + 12.0))
                    .pr(move || px(theme::chrome_safe_area().right + 12.0))
                    .pb(move || {
                        let kb = keyboard_height().0;
                        let raw_bottom = safe_area().bottom.0;
                        if kb > raw_bottom + 0.5 {
                            px(raw_bottom + 12.0)
                        } else {
                            let extra = if theme::is_harmony_mobile() {
                                8.0
                            } else {
                                14.0
                            };
                            px(theme::bottom_chrome_inset() + extra)
                        }
                    })
                    .elevation(Elevation::Popover)
            }
        })
        .item_class("rounded-lg focus:bg-accent selected:font-semibold disabled:opacity-45")
        .render_item(|item: &SelectEntry| {
            let touch = theme::detect_device_form().is_touch();
            view()
                .w_full()
                .min_w(px(0.0))
                .min_h(px(theme::detect_device_form().min_touch_target()))
                .px_3()
                .py(px(if touch { 10.0 } else { 8.0 }))
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text(item.title.clone())
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(font_size::BODY))
                        .text_color(theme::popover_fg),
                )
        })
        .trigger(
            view()
                .min_h(min_h)
                .px_3()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .rounded(px(radius::CONTROL))
                .bg(theme::card)
                .border_1()
                .border_color(theme::input_border)
                .hover(|s| s.bg(theme::accent))
                .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                .child(
                    text(move || {
                        let chosen = value_for_trigger.get();
                        chosen
                            .as_ref()
                            .and_then(|v| {
                                lookup_items
                                    .iter()
                                    .find(|it| &it.value == v)
                                    .map(|it| it.title.clone())
                            })
                            .or(chosen)
                            .unwrap_or_else(|| ph_rx.get())
                    })
                    .flex_1()
                    .min_w(px(0.0))
                    .number_of_lines(1)
                    .text_size(px(font_size::BODY))
                    .text_color(theme::fg),
                )
                .child(icon(Icon::ChevronDown, 14.0, colors::MUTED_FOREGROUND)),
        )
        .into_element()
}

/// Shared selection feedback for navigation rows. A pointer hovering the
/// current destination must not erase the selection.
pub(crate) fn navigation_button(active: Memo<bool>) -> ButtonElement {
    button()
        .selected(active)
        .w_full()
        .items_center()
        .rounded(px(radius::CONTROL))
        .bg(move || {
            if active.get() {
                theme::selected()
            } else {
                colors::TRANSPARENT
            }
        })
        .transition_colors()
        .duration(move || motion::transition_ms(140.0))
        .hover(move |s| {
            s.bg(move || {
                if active.get() {
                    theme::selected()
                } else {
                    theme::hover()
                }
            })
        })
        .active(|s| s.bg(theme::press).scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
}

pub(crate) fn idle_artwork() -> View {
    view()
        .size_full()
        .items_center()
        .justify_center()
        .bg(theme::muted)
        .child(icon(Icon::Disc, 20.0, colors::FAINT_FOREGROUND))
}

/// A compact source selector with a full touch target. Its highlight indicates
/// an open chooser. The current source is marked inside the chooser.
pub fn source_pill(
    name: impl IntoReactive<SharedString>,
    open: impl IntoReactive<bool>,
    on_press: impl Fn() + 'static,
) -> ButtonElement {
    let open = open.into_reactive();
    let expanded = open.clone();
    let border = open.clone();
    button()
        .group()
        .selected(move || expanded.get())
        .on_press(move || {
            motion::haptic_selection();
            on_press();
        })
        .min_h(move || px(theme::detect_device_form().min_touch_target()))
        .min_w(px(44.0))
        .flex_shrink(1.0)
        .justify_center()
        .rounded_full()
        .bg(colors::TRANSPARENT)
        .transition_transform()
        .duration(move || motion::transition_ms(140.0))
        .active(|s| s.scale(motion::press_scale))
        .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
        .child(
            view()
                .min_h(px(32.0))
                .px_2p5()
                .flex_row()
                .items_center()
                .gap_1p5()
                .rounded_full()
                .border_1()
                .border_color(move || {
                    if border.get() {
                        theme::ring()
                    } else {
                        theme::border()
                    }
                })
                .bg(move || {
                    if open.get() {
                        theme::selected()
                    } else {
                        theme::card()
                    }
                })
                .transition_colors()
                .duration(move || motion::transition_ms(140.0))
                .group_hover(|s| s.bg(theme::accent))
                .child(icon(Icon::Music, 16.0, colors::PRIMARY))
                .child(
                    text(name)
                        .min_w(px(0.0))
                        .flex_shrink(1.0)
                        .flex_grow(1.0)
                        .number_of_lines(1)
                        .text_size(px(font_size::SUBTITLE))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::fg),
                )
                .child(icon(Icon::ChevronDown, 12.0, colors::MUTED_FOREGROUND)),
        )
}

/// Semantic compatibility badge showing how a plugin executes across
/// desktop, iOS, Android, and HarmonyOS.
pub fn compat_badge(level: PluginCompatLevel) -> View {
    let (label, fg_col, bg_col) = match level {
        PluginCompatLevel::FullNative => ("All Platforms", theme::ok(), theme::ok_soft()),
        PluginCompatLevel::VirtualFfmpeg => ("Embedded FFmpeg", theme::warn(), theme::warn_soft()),
        PluginCompatLevel::DesktopProcessLimited => {
            ("Desktop Binary", theme::danger(), theme::danger_soft())
        }
    };
    compat_badge_labeled(level, label, fg_col, bg_col)
}

/// Compatibility badge with custom localized text.
pub fn compat_badge_text(level: PluginCompatLevel, label: impl IntoReactive<SharedString>) -> View {
    let (fg_col, bg_col) = match level {
        PluginCompatLevel::FullNative => (theme::ok(), theme::ok_soft()),
        PluginCompatLevel::VirtualFfmpeg => (theme::warn(), theme::warn_soft()),
        PluginCompatLevel::DesktopProcessLimited => (theme::danger(), theme::danger_soft()),
    };
    compat_badge_labeled(level, label, fg_col, bg_col)
}

fn compat_badge_labeled(
    _level: PluginCompatLevel,
    label: impl IntoReactive<SharedString>,
    fg_col: AdaptiveColor,
    bg_col: AdaptiveColor,
) -> View {
    view()
        .flex_row()
        .items_center()
        .gap_1p5()
        .px_2p5()
        .py_1()
        .rounded_full()
        .bg(bg_col)
        .child(view().size(px(6.0)).rounded_full().bg(fg_col))
        .child(
            text(label)
                .number_of_lines(1)
                .text_size(px(font_size::MICRO))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg_col),
        )
}

/// The local library's empty artwork echoes the record behind Daily Mix.
/// It is decorative and has no playback or frame subscriptions.
pub(crate) fn record_sleeve() -> View {
    view()
        .w(px(120.0))
        .h(px(88.0))
        .pointer_events(PointerEvents::None)
        .justify_center()
        .child(
            canvas(|| {
                let vinyl = color(theme::np_bg());
                let paper = color(theme::np_fg());
                let sheen =
                    CanvasGradient::linear(point(px(52.0), px(6.0)), point(px(100.0), px(82.0)))
                        .add_color_stop(percentage(0.0), vinyl)
                        .add_color_stop(percentage(0.4), vinyl.lighten(0.20))
                        .add_color_stop(percentage(0.7), vinyl.lighten(0.04))
                        .add_color_stop(percentage(1.0), vinyl.lighten(0.13));
                let mut p = Painter::new()
                    .fill_style(sheen)
                    .begin_path()
                    .arc(76.0, 44.0, 38.0, 0.0, TAU)
                    .fill()
                    .stroke_color(paper.alpha(0.15))
                    .line_width(0.8);
                for r in [18.0, 21.0, 23.0, 27.0, 29.0, 32.0, 36.0, 38.0] {
                    p = p.begin_path().arc(76.0, 44.0, r, 0.0, TAU).stroke();
                }
                p.fill_color(color(theme::primary()))
                    .begin_path()
                    .arc(76.0, 44.0, 13.0, 0.0, TAU)
                    .fill()
            })
            .absolute()
            .inset_0(),
        )
        .child(
            view()
                .ml_1p5()
                .size(px(76.0))
                .rounded(px(radius::CONTROL))
                .bg(theme::primary)
                .items_center()
                .justify_center()
                .child(
                    view()
                        .size(px(56.0))
                        .rounded_full()
                        .border_1()
                        .border_color(move || theme::primary_fg().opacity(0.35))
                        .bg(move || theme::primary_fg().opacity(0.12))
                        .items_center()
                        .justify_center()
                        .child(icon(Icon::Music, 32.0, colors::PRIMARY_FOREGROUND)),
                ),
        )
}

/// Centered empty-state panel with icon badge, heading, supporting copy, and optional CTA buttons.
pub fn empty_state(
    kind: Icon,
    title: impl IntoReactive<SharedString>,
    subtitle: impl IntoReactive<SharedString>,
) -> View {
    empty_state_inner(kind, title, subtitle, None)
}

/// Centered empty-state panel with trailing action row (primary/secondary buttons).
pub fn empty_state_with_actions(
    kind: Icon,
    title: impl IntoReactive<SharedString>,
    subtitle: impl IntoReactive<SharedString>,
    actions: View,
) -> View {
    empty_state_inner(kind, title, subtitle, Some(actions))
}

fn empty_state_inner(
    kind: Icon,
    title: impl IntoReactive<SharedString>,
    subtitle: impl IntoReactive<SharedString>,
    actions: Option<View>,
) -> View {
    view()
        .w_full()
        .py(move || {
            if theme::detect_device_form().is_phone() {
                px(28.0)
            } else {
                px(48.0)
            }
        })
        .px(move || {
            if theme::detect_device_form().is_phone() {
                px(16.0)
            } else {
                px(24.0)
            }
        })
        .items_center()
        .justify_center()
        .gap(move || {
            if theme::detect_device_form().is_phone() {
                px(8.0)
            } else {
                px(12.0)
            }
        })
        .child(
            view()
                .size(move || {
                    if theme::detect_device_form().is_phone() {
                        px(48.0)
                    } else {
                        px(60.0)
                    }
                })
                .rounded_full()
                .bg(theme::muted)
                .border_1()
                .border_color(move || theme::border().opacity(0.75))
                .items_center()
                .justify_center()
                .child(icon(
                    kind,
                    if untracked(theme::detect_device_form).is_phone() {
                        22.0
                    } else {
                        26.0
                    },
                    colors::MUTED_FOREGROUND,
                )),
        )
        .child(
            text(title)
                .role(AccessibilityRole::Header)
                .text_center()
                .text_size(px(font_size::HEADING))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::fg),
        )
        .child(
            text(subtitle)
                .max_w(px(340.0))
                .text_center()
                .text_size(px(font_size::BODY))
                .text_color(theme::muted_fg),
        )
        .children(actions.map(|a| a.pt_1()))
}

/// Section header with accessible `Header` role, optional subtitle, and
/// optional trailing action button.
pub fn section_header(
    title: impl IntoReactive<SharedString>,
    subtitle: Option<SharedString>,
    action_label: Option<SharedString>,
    on_action: Option<Rc<dyn Fn()>>,
) -> View {
    view()
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .gap_0p5()
                .child(
                    text(title)
                        .role(AccessibilityRole::Header)
                        .number_of_lines(1)
                        .text_size(move || {
                            if theme::detect_device_form().is_phone() {
                                px(font_size::HEADING)
                            } else {
                                px(font_size::TITLE)
                            }
                        })
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::fg),
                )
                .children(subtitle.map(|sub| {
                    text(sub)
                        .number_of_lines(1)
                        .text_size(px(font_size::CAPTION))
                        .text_color(theme::muted_fg)
                })),
        )
        .children(match (action_label, on_action) {
            (Some(label), Some(cb)) => Some(
                button()
                    .on_press(move || cb())
                    .min_h(move || {
                        if theme::detect_device_form().is_touch() {
                            px(44.0)
                        } else {
                            px(28.0)
                        }
                    })
                    .px(move || {
                        if theme::detect_device_form().is_phone() {
                            px(8.0)
                        } else {
                            px(10.0)
                        }
                    })
                    .py_1()
                    .flex_shrink_0()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .rounded(px(radius::SM))
                    .hover(|s| s.bg(theme::hover))
                    .active(|s| s.opacity(0.7))
                    .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                    .child(
                        text(label)
                            .text_size(move || {
                                if theme::detect_device_form().is_phone() {
                                    px(12.5)
                                } else {
                                    px(font_size::SUBTITLE)
                                }
                            })
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::primary),
                    )
                    .child(icon(Icon::ChevronRight, 13.0, colors::PRIMARY)),
            ),
            _ => None,
        })
}

/// Crisp 270° rounded-cap loading spinner rotated continuously on the native
/// UI animation thread (`900ms` linear loop; static under `reduce_motion()`,
/// automatically stopped on unmount with zero Rust polling timers).
pub fn loading_spinner(size_pt: f32, tint: impl IntoReactive<AdaptiveColor>) -> View {
    let tint_rx = tint.into_reactive();
    let angle = animated_value(0.0);
    let spin = Animation::timing(&angle, 360.0, Timing::new(900.0, Easing::Linear)).looped(None);
    let running = spin.clone();

    effect(move || {
        if reduce_motion() {
            running.stop();
            angle.set(0.0);
        } else {
            angle.set(0.0);
            let _ = running.start();
        }
    });
    cleanup(move || spin.stop());

    let stroke = (size_pt * 0.12).clamp(1.6, 3.2);
    let radius = ((size_pt - stroke) * 0.5).max(2.0);
    let center = size_pt * 0.5;

    view()
        .size(px(size_pt))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .pointer_events(PointerEvents::None)
        .bind_rotate(&angle)
        .child(
            canvas(move || {
                let resolved = color(tint_rx.get());
                Painter::new()
                    .line_width(stroke)
                    .line_cap(LineCap::Round)
                    .stroke_color(resolved.opacity(0.18))
                    .begin_path()
                    .arc(center, center, radius, 0.0, TAU)
                    .stroke()
                    .stroke_color(resolved)
                    .begin_path()
                    .arc(center, center, radius, -PI * 0.5, PI)
                    .stroke()
            })
            .size_full(),
        )
}

fn shimmer_block_styled(corner_radius: f32, base: AdaptiveColor, sheen: AdaptiveColor) -> View {
    const BAND_W: f32 = 220.0;
    let sweep = animated_value(0.0);
    // Match `mygo-music` skeleton cadence: 1100ms sweep + 500ms rest = 1600ms period.
    let anim = Animation::sequence([
        Animation::timing(
            &sweep,
            1.0,
            Timing::new(1100.0, Easing::Curve(Curve::Sin, EaseMode::InOut)),
        ),
        Animation::delay(500.0),
    ])
    .looped(None);
    let running = anim.clone();

    effect(move || {
        if reduce_motion() {
            running.stop();
            sweep.set(0.0);
        } else {
            sweep.set(0.0);
            let _ = running.start();
        }
    });
    cleanup(move || anim.stop());

    let translate_x = sweep.interpolate(&[0.0, 1.0], &[-BAND_W, 560.0]);

    view()
        .size_full()
        .rounded(px(corner_radius))
        .overflow_hidden()
        .bg(base)
        .child(when(
            move || !reduce_motion(),
            move || {
                view()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(px(BAND_W))
                    .pointer_events(PointerEvents::None)
                    .bind_translate_x(&translate_x)
                    .child(
                        canvas(move || {
                            let tint = color(sheen);
                            let grad = CanvasGradient::linear(
                                point(px(0.0), px(0.0)),
                                point(px(BAND_W), px(18.0)),
                            )
                            .add_color_stop(percentage(0.0), tint.alpha(0.0))
                            .add_color_stop(percentage(0.5), tint)
                            .add_color_stop(percentage(1.0), tint.alpha(0.0));
                            Painter::new()
                                .fill_style(grad)
                                .fill_rect(0.0, 0.0, BAND_W, 1024.0)
                        })
                        .size_full(),
                    )
            },
        ))
}

/// Loading placeholder block with smooth UI-thread animated sheen sweep
/// (static under `reduce_motion()`, zero Rust interval timers).
pub fn shimmer_block(corner_radius: f32) -> View {
    shimmer_block_styled(corner_radius, colors::SKELETON, colors::SKELETON_SHEEN)
}

/// Translucent white loading placeholder block for dark Now Playing stage
/// skeletons (lyrics, stage words, comments), matching `mygo-music` `npShimmer`.
pub fn shimmer_block_on_dark(corner_radius: f32) -> View {
    shimmer_block_styled(
        corner_radius,
        colors::NP_SKELETON_BASE,
        colors::NP_SKELETON_SHEEN,
    )
}

/// Loading placeholder skeleton card matching `MediaCard` proportions with shimmer sweep.
pub fn skeleton_card(circular: bool) -> View {
    let cover_radius = if circular { radius::PILL } else { radius::CARD };
    view()
        .w_full()
        .gap_2()
        .child(
            view()
                .w_full()
                .aspect_square()
                .child(shimmer_block(cover_radius)),
        )
        .child(
            view()
                .h(px(14.0))
                .w(relative(0.78))
                .child(shimmer_block(radius::SM)),
        )
        .child(
            view()
                .h(px(11.0))
                .w(relative(0.52))
                .child(shimmer_block(radius::SM)),
        )
}

/// Square (or circular) artwork container showing a remote/file image when
/// present with soft fade-in, or a warm deterministic gradient fallback with disc watermark.
pub fn artwork_box(
    uri: impl IntoReactive<SharedString>,
    seed: SharedString,
    size_pt: f32,
    corner_radius: f32,
) -> View {
    let uri_rx = uri.into_reactive();
    let (grad_a, grad_b) = theme::fallback_cover_gradient(&seed);
    let glyph = (size_pt * 0.42).clamp(16.0, 56.0);
    let effective_radius = corner_radius.min(size_pt * 0.5);
    let fallback_inset_radius = (effective_radius - 1.0).max(0.0);

    let effective_uri = {
        let uri_rx = uri_rx.clone();
        let seed_for_fx = seed;
        let maybe_store = use_context::<crate::state::AppStore>();
        if let Some(store) = maybe_store {
            let proxied_uri = signal(SharedString::default());
            let req_gen = stored(0u64);
            let target_px = (size_pt.round().max(64.0) as u32).min(600);
            effect(move || {
                let raw = uri_rx.get();
                let my_gen = req_gen.with(|g| {
                    *g = g.wrapping_add(1);
                    *g
                });
                let proxy = store.active_plugin_proxy();
                if !proxy.is_system() && (raw.starts_with("http://") || raw.starts_with("https://"))
                {
                    proxied_uri.set(SharedString::default());
                    store.resolve_proxied_image_uri(
                        &raw,
                        &seed_for_fx,
                        target_px,
                        move |resolved| {
                            if req_gen.with(|g| *g == my_gen) {
                                proxied_uri.set(resolved);
                            }
                        },
                    );
                } else {
                    proxied_uri.set(raw);
                }
            });
            computed(move || proxied_uri.get())
        } else {
            computed(move || uri_rx.get())
        }
    };

    let has_img = computed(move || !effective_uri.get().is_empty());

    view()
        .size(px(size_pt))
        .flex_shrink_0()
        .rounded(px(effective_radius))
        .overflow_hidden()
        .child(
            view()
                .absolute()
                .top(move || px(if has_img.get() { 1.0 } else { 0.0 }))
                .right(move || px(if has_img.get() { 1.0 } else { 0.0 }))
                .bottom(move || px(if has_img.get() { 1.0 } else { 0.0 }))
                .left(move || px(if has_img.get() { 1.0 } else { 0.0 }))
                .rounded(move || {
                    px(if has_img.get() {
                        fallback_inset_radius
                    } else {
                        effective_radius
                    })
                })
                .bg_linear_to_br()
                .gradient_from(AdaptiveColor::new(grad_a, grad_a))
                .gradient_to(AdaptiveColor::new(grad_b, grad_b))
                .items_center()
                .justify_center()
                .pointer_events(PointerEvents::None)
                .child(icon(Icon::Disc, glyph, colors::NP_MUTED).opacity(0.65)),
        )
        .child(when(
            move || has_img.get(),
            move || {
                image(move || effective_uri.get())
                    .object_fit(ResizeMode::Cover)
                    .absolute()
                    .inset_0()
                    .size_full()
                    .rounded(px(effective_radius))
                    .transition_opacity()
                    .duration(move || motion::transition_ms(200.0))
            },
        ))
        .child(
            view()
                .absolute()
                .inset_0()
                .size_full()
                .rounded(px(effective_radius))
                .border_1()
                .border_color(theme::border)
                .pointer_events(PointerEvents::None),
        )
}
