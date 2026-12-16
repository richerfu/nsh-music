//! Adaptive modals (centered `dialog` on Desktop, in-surface modal sheet on
//! mobile Pad & Phone so Android/iOS soft keyboards stay attached to the main
//! surface and report live `keyboard_height()`), global toast overlay, and
//! styled menus / context menus.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use nsh_base::{
    Anchor, ContextMenuElement, MenuElement, SheetEvent, SwipeDirection, ToastManager, ToastMotion,
    ToastOptions, ToastTransitionStatus, alert_dialog, button, context_menu, dialog, menu,
    menu_item, menu_separator, sheet, toast, toast_stack,
};
use nsh_core::{
    TouchEvent, TouchPhase,
    element::{
        StyleRefinement,
        desktop::{WindowRef, current_window},
    },
    prelude::*,
    time::now,
};

use super::{
    controls::icon_button_tinted,
    icons::{Icon, icon},
    motion,
    theme::{self, DeviceForm, Elevated, Elevation, colors, font_size, radius},
};

/// Adaptive modal presentation:
/// - **Desktop**: Centered elevated `dialog` with scrim backdrop (`max_w = 500pt`).
/// - **Pad**: In-surface centered modal on mobile OSes (live IME avoidance), or `dialog` on desktop.
/// - **Phone**: In-surface bottom sheet on `NshView` lifting cleanly above `keyboard_height()`.
pub fn adaptive_modal<F, E>(
    open: impl IntoReactive<bool>,
    title: impl IntoReactive<SharedString>,
    on_close: impl Fn() + 'static,
    build_content: F,
) -> View
where
    F: Fn() -> E + 'static,
    E: IntoElement,
{
    let open_rx = open.into_reactive();
    let title_rx = title.into_reactive();
    let on_close: Rc<dyn Fn()> = Rc::new(on_close);
    let content_fn: Rc<dyn Fn() -> AnyElement> = Rc::new(move || build_content().into_element());

    let form = computed(theme::detect_device_form);

    // Persistent mount + smooth 150ms exit animation for Phone bottom sheets and Pad modals.
    let mounted = signal(untracked(|| open_rx.get()));
    let card_y = animated_value(0.0);
    let card_scale = animated_value(1.0);
    let fade = animated_value(if untracked(|| open_rx.get()) {
        1.0
    } else {
        0.0
    });
    let close_gen = stored(0_u64);

    {
        let open_rx = open_rx.clone();
        effect(move || {
            let is_open = open_rx.get();
            let token = close_gen.with(|g| {
                *g += 1;
                *g
            });
            let cur_form = untracked(|| form.get());
            if is_open {
                untracked(|| {
                    mounted.set(true);
                    if reduce_motion() {
                        card_y.set(0.0);
                        card_scale.set(1.0);
                        fade.set(1.0);
                    } else {
                        match cur_form {
                            DeviceForm::Phone => {
                                motion::haptic_soft();
                                card_y.set(44.0);
                                card_scale.set(1.0);
                                fade.set(0.0);
                                motion::animate_spring(&card_y, 0.0, motion::spring_snappy());
                                motion::animate_timing(&fade, 1.0, motion::timing_fast());
                            }
                            DeviceForm::Pad { .. } | DeviceForm::Desktop => {
                                card_y.set(8.0);
                                card_scale.set(0.96);
                                fade.set(0.0);
                                motion::animate_spring(&card_y, 0.0, motion::spring_snappy());
                                motion::animate_spring(&card_scale, 1.0, motion::spring_snappy());
                                motion::animate_timing(&fade, 1.0, motion::timing_fast());
                            }
                        }
                    }
                });
            } else if mounted.get_untracked() {
                untracked(|| {
                    dismiss_keyboard();
                    if reduce_motion() || cur_form.is_desktop() {
                        mounted.set(false);
                        card_y.set(0.0);
                        card_scale.set(1.0);
                        fade.set(0.0);
                    } else {
                        match cur_form {
                            DeviceForm::Phone => {
                                motion::animate_timing(&card_y, 44.0, motion::timing_fast());
                                motion::animate_timing(&fade, 0.0, motion::timing_fast());
                            }
                            DeviceForm::Pad { .. } => {
                                motion::animate_timing(&card_y, 8.0, motion::timing_fast());
                                motion::animate_timing(&card_scale, 0.96, motion::timing_fast());
                                motion::animate_timing(&fade, 0.0, motion::timing_fast());
                            }
                            DeviceForm::Desktop => {}
                        }
                        let open_check = open_rx.clone();
                        spawn(async move {
                            timer(Duration::from_millis(160)).await;
                            if close_gen.with(|g| *g == token) && !untracked(|| open_check.get()) {
                                mounted.set(false);
                                card_y.set(0.0);
                                card_scale.set(1.0);
                                fade.set(0.0);
                            }
                        });
                    }
                });
            }
        });
        effect(move || {
            if keyboard_height().0 > 0.5 && untracked(|| mounted.get()) {
                card_y.set(0.0);
                card_scale.set(1.0);
            }
        });
    }

    let open_rx_pe = open_rx.clone();

    view()
        .absolute()
        .inset_0()
        .pointer_events(move || {
            if open_rx_pe.get() {
                PointerEvents::BoxNone
            } else {
                PointerEvents::None
            }
        })
        .child(dynamic(move || {
            let current_form = form.get();
            let open_rx = open_rx.clone();
            let title_rx = title_rx.clone();
            let close = on_close.clone();
            let make_content = content_fn.clone();

            match current_form {
                DeviceForm::Phone => when(
                    move || mounted.get(),
                    move || {
                        let close_bg = close.clone();
                        let close_btn = close.clone();
                        let close_drag = close.clone();
                        let title_hdr = title_rx.clone();
                        let title_a11y = title_rx.clone();
                        let body = make_content();

                        let sheet_metrics = || {
                            let win_h = window().height.0;
                            let insets = theme::chrome_safe_area();
                            let top_inset = insets.top;
                            let kb = keyboard_height().0;
                            if kb > 0.5 {
                                let lift = kb.max(insets.bottom);
                                let avail = (win_h - top_inset - lift - 8.0).max(0.0);
                                let pb = if avail < 180.0 { 8.0_f32 } else { 12.0_f32 };
                                let chrome_h = 86.0 + pb;
                                let hard_cap = (win_h - top_inset - lift).max(0.0);
                                let sheet_max_h = avail.max(chrome_h + 44.0).min(hard_cap);
                                let scroll_max_h = (sheet_max_h - chrome_h).max(0.0);
                                (sheet_max_h, pb, scroll_max_h, lift)
                            } else {
                                let extra = if theme::is_harmony_mobile() {
                                    10.0
                                } else {
                                    16.0
                                };
                                let pb = insets.bottom + extra;
                                let chrome_h = 86.0 + pb;
                                let max_avail = (win_h - top_inset - 12.0).max(0.0);
                                let sheet_max_h = (win_h * 0.86).min(max_avail);
                                let scroll_max_h = (sheet_max_h - chrome_h).max(0.0);
                                (sheet_max_h, pb, scroll_max_h, 0.0_f32)
                            }
                        };

                        let grabber_and_header = view()
                            .w_full()
                            .flex_shrink_0()
                            .gap_1p5()
                            .claim_touches(TouchClaim::on_pan(PanActivation::vertical(
                                px(8.0),
                                px(10.0),
                            )))
                            .on_responder_move(move |ev: &ResponderEvent| {
                                let dy = ev.gesture.delta.y.0;
                                let shift = if dy >= 0.0 {
                                    dy
                                } else {
                                    -((-dy) * 0.18).min(20.0)
                                };
                                card_y.set(shift);
                                let pulled = (shift.max(0.0) / 280.0).clamp(0.0, 0.55);
                                fade.set((1.0 - pulled).clamp(0.45, 1.0));
                            })
                            .on_responder_release(move |ev: &ResponderEvent| {
                                let dy = ev.gesture.delta.y.0.max(0.0);
                                if dy > 80.0 || (dy > 20.0 && ev.gesture.vy > 600.0) {
                                    dismiss_keyboard();
                                    motion::haptic_soft();
                                    close_drag();
                                } else {
                                    motion::animate_spring(&card_y, 0.0, motion::spring_snappy());
                                    motion::animate_timing(&fade, 1.0, motion::timing_fast());
                                }
                            })
                            .on_responder_terminate(move |_: &ResponderEvent| {
                                motion::animate_spring(&card_y, 0.0, motion::spring_snappy());
                                motion::animate_timing(&fade, 1.0, motion::timing_fast());
                            })
                            .child(
                                view().w_full().items_center().pt_0p5().pb_0p5().child(
                                    view()
                                        .w(px(36.0))
                                        .h(px(4.0))
                                        .rounded_full()
                                        .bg(theme::border_strong),
                                ),
                            )
                            .child(modal_header(title_hdr, close_btn));

                        view()
                            .absolute()
                            .inset_0()
                            .label(move || title_a11y.get())
                            .bind_opacity(&fade)
                            .child(
                                view()
                                    .absolute()
                                    .inset_0()
                                    .bg(theme::scrim)
                                    .focusable(false)
                                    .on_press(move || {
                                        dismiss_keyboard();
                                        motion::haptic_soft();
                                        close_bg();
                                    }),
                            )
                            .child(
                                Elevated::elevation(
                                    view()
                                        .test_id("adaptive-modal-sheet")
                                        .absolute()
                                        .left_0()
                                        .right_0()
                                        .bottom(move || px(sheet_metrics().3))
                                        .max_h(move || px(sheet_metrics().0))
                                        .pl(move || px(theme::chrome_safe_area().left + 16.0))
                                        .pr(move || px(theme::chrome_safe_area().right + 16.0))
                                        .pt_2()
                                        .pb(move || px(sheet_metrics().1))
                                        .gap_2p5()
                                        .rounded_t(px(radius::SHEET))
                                        .bg(theme::card_elevated)
                                        .border_t_1()
                                        .border_color(theme::border)
                                        .bind_translate_y(&card_y),
                                    Elevation::Modal,
                                )
                                .child(grabber_and_header)
                                .child(
                                    scroll()
                                        .w_full()
                                        .keyboard_taps(KeyboardTaps::Handled)
                                        .keyboard_dismiss_mode(KeyboardDismissMode::OnDrag)
                                        .max_h(move || px(sheet_metrics().2))
                                        .child(body),
                                ),
                            )
                    },
                )
                .into_element(),
                DeviceForm::Pad { .. } => when(
                    move || mounted.get(),
                    move || {
                        let close_bg = close.clone();
                        let close_btn = close.clone();
                        let title_hdr = title_rx.clone();
                        let title_a11y = title_rx.clone();
                        let body = make_content();

                        let pad_modal_extra = if theme::is_harmony_mobile() {
                            10.0
                        } else {
                            16.0
                        };
                        let pad_card_max_h = move || {
                            let bottom = keyboard_height().0.max(theme::bottom_chrome_inset());
                            (window().height.0
                                - theme::top_chrome_inset()
                                - bottom
                                - pad_modal_extra * 2.0)
                                .max(0.0)
                        };

                        view()
                            .absolute()
                            .inset_0()
                            .label(move || title_a11y.get())
                            .items_center()
                            .justify_center()
                            .pt(move || px(theme::top_chrome_inset() + pad_modal_extra))
                            .pb(move || {
                                px(keyboard_height().0.max(theme::bottom_chrome_inset())
                                    + pad_modal_extra)
                            })
                            .px_6()
                            .bind_opacity(&fade)
                            .child(
                                view()
                                    .absolute()
                                    .inset_0()
                                    .bg(theme::scrim)
                                    .focusable(false)
                                    .on_press(move || {
                                        dismiss_keyboard();
                                        close_bg();
                                    }),
                            )
                            .child(
                                Elevated::elevation(
                                    view()
                                        .test_id("adaptive-modal-card")
                                        .w_full()
                                        .max_w(px(540.0))
                                        .max_h(move || px(pad_card_max_h()))
                                        .p_5()
                                        .gap_4()
                                        .rounded(px(radius::SHEET))
                                        .bg(theme::card_elevated)
                                        .border_1()
                                        .border_color(theme::border)
                                        .bind_scale(&card_scale)
                                        .bind_translate_y(&card_y),
                                    Elevation::Modal,
                                )
                                .child(modal_header(title_hdr, close_btn))
                                .child(
                                    view().w_full().overflow_hidden().child(
                                        scroll()
                                            .w_full()
                                            .keyboard_taps(KeyboardTaps::Handled)
                                            .keyboard_dismiss_mode(KeyboardDismissMode::OnDrag)
                                            .max_h(move || px((pad_card_max_h() - 116.0).max(0.0)))
                                            .child(body),
                                    ),
                                ),
                            )
                    },
                )
                .into_element(),
                DeviceForm::Desktop => {
                    let max_w = if current_form.is_desktop() {
                        500.0
                    } else {
                        540.0
                    };
                    when(
                        move || open_rx.get(),
                        move || {
                            let close_cancel = close.clone();
                            let close_bg = close.clone();
                            let close_btn = close.clone();
                            let title_hdr = title_rx.clone();
                            let title_a11y = title_rx.clone();
                            let body = make_content();
                            dialog()
                                .animation(if reduce_motion() {
                                    ModalAnimation::None
                                } else {
                                    ModalAnimation::Fade
                                })
                                .label(move || title_a11y.get())
                                .on_cancel(move || {
                                    dismiss_keyboard();
                                    close_cancel();
                                })
                                .child(
                                    view()
                                        .flex_1()
                                        .w_full()
                                        .h_full()
                                        .items_center()
                                        .justify_center()
                                        .p_6()
                                        .child(
                                            view()
                                                .absolute()
                                                .inset_0()
                                                .bg(theme::scrim)
                                                .focusable(false)
                                                .on_press(move || {
                                                    dismiss_keyboard();
                                                    close_bg();
                                                }),
                                        )
                                        .child(
                                            Elevated::elevation(
                                                view()
                                                    .w_full()
                                                    .max_w(px(max_w))
                                                    .max_h(move || {
                                                        px((window().height.0 * 0.84).max(320.0))
                                                    })
                                                    .p_5()
                                                    .gap_4()
                                                    .rounded(px(radius::SHEET))
                                                    .bg(theme::card_elevated)
                                                    .border_1()
                                                    .border_color(theme::border)
                                                    .bind_scale(&card_scale)
                                                    .bind_translate_y(&card_y),
                                                Elevation::Modal,
                                            )
                                            .child(modal_header(title_hdr, close_btn))
                                            .child(
                                                view().w_full().overflow_hidden().child(
                                                    scroll()
                                                        .w_full()
                                                        .max_h(move || {
                                                            px((window().height.0 * 0.68)
                                                                .max(220.0))
                                                        })
                                                        .child(body),
                                                ),
                                            ),
                                        ),
                                )
                        },
                    )
                    .into_element()
                }
            }
        }))
}

/// Shows a native confirmation alert dialog for destructive actions (Delete Playlist, Remove Plugin).
pub fn confirm_destructive(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    cancel_label: impl Into<SharedString>,
    confirm_label: impl Into<SharedString>,
    on_confirm: impl Fn() + 'static,
) {
    let mut dlg = alert_dialog()
        .title(title)
        .description(description)
        .cancel("cancel", cancel_label)
        .destructive("confirm", confirm_label)
        .close_on_escape(true);
    if theme::detect_device_form().uses_bottom_sheet_popups() {
        dlg = dlg.action_sheet();
    }
    let answer = dlg.show();
    spawn(async move {
        if answer
            .await
            .is_ok_and(|res| res.action.as_deref() == Some("confirm"))
        {
            on_confirm();
        }
    });
}

fn modal_header(title: Reactive<SharedString>, on_close: Rc<dyn Fn()>) -> View {
    let is_phone = untracked(theme::detect_device_form).is_phone();
    view()
        .test_id("adaptive-modal-header")
        .w_full()
        .flex_shrink_0()
        .pb(px(if is_phone { 8.0 } else { 12.0 }))
        .border_b_1()
        .border_color(move || theme::border().opacity(0.6))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            text(move || title.get())
                .role(AccessibilityRole::Header)
                .flex_1()
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_size(move || {
                    if theme::detect_device_form().is_phone() {
                        px(16.0)
                    } else {
                        px(font_size::TITLE)
                    }
                })
                .font_weight(FontWeight::BOLD)
                .text_color(theme::fg),
        )
        .child(if is_phone {
            nsh_base::button()
                .accessibility_label("Close")
                .on_press(move || {
                    dismiss_keyboard();
                    motion::haptic_soft();
                    on_close();
                })
                .min_w(px(44.0))
                .min_h(px(44.0))
                .items_center()
                .justify_center()
                .bg(colors::TRANSPARENT)
                .active(|s| s.scale(motion::press_scale))
                .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                .child(
                    view()
                        .size(px(28.0))
                        .rounded_full()
                        .bg(theme::secondary)
                        .items_center()
                        .justify_center()
                        .child(icon(Icon::Close, 14.0, colors::MUTED_FOREGROUND)),
                )
        } else {
            icon_button_tinted(Icon::Close, theme::muted_fg, "Close", move || {
                dismiss_keyboard();
                on_close();
            })
        })
}

/// Default window id for the primary application surface (`"main"`).
pub const MAIN_WINDOW_ID: &str = "main";

/// Window id for the Desktop Settings child window (`"settings"`).
pub const SETTINGS_WINDOW_ID: &str = "settings";

thread_local! {
    // Already uses `const { ... }`; allow avoids a clippy false positive on targets
    // without native `target_thread_local` (such as `aarch64-unknown-linux-ohos`).
    #[allow(clippy::missing_const_for_thread_local)]
    static ACTIVE_WINDOW_SCOPE: RefCell<Option<SharedString>> = const { RefCell::new(None) };
}

struct WindowScopeGuard {
    prev: Option<SharedString>,
}

impl Drop for WindowScopeGuard {
    fn drop(&mut self) {
        ACTIVE_WINDOW_SCOPE.with(|slot| {
            *slot.borrow_mut() = self.prev.take();
        });
    }
}

/// Temporarily binds `window_id` as the ambient popup window scope on the
/// current thread, restoring the previous scope when `f` returns or unwinds.
/// Used to preserve the originating window across root-owned async tasks.
pub fn with_window_scope<R>(window_id: Option<SharedString>, f: impl FnOnce() -> R) -> R {
    let prev =
        ACTIVE_WINDOW_SCOPE.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), window_id));
    let _guard = WindowScopeGuard { prev };
    f()
}

/// Resolves the originating popup window id from either an explicit ambient
/// [`with_window_scope`] binding or the enclosing desktop [`WindowRef`] context.
/// Returns `None` outside any window (e.g. app menu, tray, deep links, or
/// background startup work).
pub fn current_popup_window_id() -> Option<SharedString> {
    if let Some(id) = ACTIVE_WINDOW_SCOPE.with(|slot| slot.borrow().clone()) {
        return Some(id);
    }
    use_context::<WindowRef>().map(|w| SharedString::from(w.id().to_owned()))
}

/// Visual tone for a transient toast notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToastKind {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

/// Payload stored inside [`ToastManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastPayload {
    pub message: SharedString,
    pub kind: ToastKind,
}

#[derive(Clone, Copy)]
struct WindowToastChannel {
    manager: Stored<ToastManager<u64, ToastPayload>>,
    shown: Signal<Vec<(u64, ToastPayload, ToastTransitionStatus)>>,
    expanded: Signal<bool>,
    ticking: Stored<bool>,
    owner: Owner,
}

impl WindowToastChannel {
    fn new(owner: Owner) -> Self {
        owner.run(|| Self {
            manager: stored(ToastManager::new(ToastMotion::sonner())),
            shown: signal(Vec::new()),
            expanded: signal(false),
            ticking: stored(false),
            owner,
        })
    }

    fn ensure_ticking(&self) {
        if !self.owner.is_live() {
            return;
        }
        let already = self.ticking.with(|running| {
            if *running {
                true
            } else {
                *running = true;
                false
            }
        });
        if already {
            return;
        }
        let channel = *self;
        self.owner.run(move || {
            spawn(async move {
                loop {
                    timer(Duration::from_millis(50)).await;
                    if !channel.owner.is_live() {
                        break;
                    }
                    channel.tick();
                    if channel.manager.with(|m| m.is_empty()) {
                        channel.ticking.with(|running| *running = false);
                        if !channel.manager.with(|m| m.is_empty()) {
                            channel.ensure_ticking();
                        }
                        break;
                    }
                }
            });
        });
    }

    fn push(&self, id: u64, payload: ToastPayload, timeout: Duration) {
        if !self.owner.is_live() {
            return;
        }
        self.manager.with(|m| {
            m.push(id, payload, ToastOptions::timeout(Some(timeout)), now());
        });
        self.sync();
        self.ensure_ticking();
    }

    fn dismiss(&self, id: u64) -> bool {
        if !self.owner.is_live() {
            return false;
        }
        let dismissed = self.manager.with(|m| m.dismiss(&id, now()));
        if dismissed {
            self.sync();
            if !self.manager.with(|m| m.is_empty()) {
                self.ensure_ticking();
            }
        }
        dismissed
    }

    fn dismiss_newest(&self) {
        if !self.owner.is_live() {
            return;
        }
        let newest = self.shown.with_untracked(|list| {
            list.iter()
                .rev()
                .find(|(_, _, st)| *st != ToastTransitionStatus::Ending)
                .map(|(id, _, _)| *id)
        });
        if let Some(id) = newest {
            self.dismiss(id);
        }
    }

    fn clear(&self) {
        if !self.owner.is_live() {
            return;
        }
        self.manager.with(|m| {
            *m = ToastManager::new(ToastMotion::sonner());
        });
        self.expanded.try_set(false);
        self.shown.try_set(Vec::new());
    }

    fn tick(&self) {
        let changed = self
            .manager
            .with(|m| m.advance(now(), self.expanded.get_untracked()).changed);
        if changed {
            self.sync();
        }
    }

    fn sync(&self) {
        let items = self.manager.with(|m| {
            m.visible(3)
                .map(|(id, payload, status)| (*id, payload.clone(), status))
                .collect::<Vec<_>>()
        });
        self.shown.try_set(items);
    }
}

type WindowResolver = Rc<dyn Fn(Option<&str>) -> SharedString>;

/// Copyable handle owning per-window [`ToastManager`] channels so every toast
/// renders strictly in its target window without duplicating across windows.
#[derive(Clone, Copy)]
pub struct ToastController {
    channels: Stored<Vec<(SharedString, WindowToastChannel)>>,
    next_id: Stored<u64>,
    owner: Owner,
    resolve_window: Stored<Option<WindowResolver>>,
}

impl Default for ToastController {
    fn default() -> Self {
        Self::new()
    }
}

impl ToastController {
    /// Creates a new [`ToastController`] with independent on-demand 50ms
    /// lifecycle loops per window that sleep completely whenever idle.
    pub fn new() -> Self {
        Self {
            channels: stored(Vec::new()),
            next_id: stored(1),
            owner: Owner::current(),
            resolve_window: stored(None),
        }
    }

    /// Creates a [`ToastController`] with a custom window resolver that maps a
    /// requested window id (or `None` outside a window context) to the concrete
    /// open window id that should display the toast.
    pub fn with_window_resolver(resolver: impl Fn(Option<&str>) -> SharedString + 'static) -> Self {
        Self {
            channels: stored(Vec::new()),
            next_id: stored(1),
            owner: Owner::current(),
            resolve_window: stored(Some(Rc::new(resolver))),
        }
    }

    fn resolve_target(&self, requested: Option<&str>) -> SharedString {
        if !self.owner.is_live() {
            return requested
                .map(|id| SharedString::from(id.to_owned()))
                .unwrap_or_else(|| SharedString::from(MAIN_WINDOW_ID));
        }
        let resolver = self.resolve_window.with(|r| r.clone());
        if let Some(resolver) = resolver {
            resolver(requested)
        } else {
            requested
                .map(|id| SharedString::from(id.to_owned()))
                .unwrap_or_else(|| SharedString::from(MAIN_WINDOW_ID))
        }
    }

    fn channel(&self, window_id: &str) -> WindowToastChannel {
        if let Some(existing) = self.channels.with(|list| {
            list.iter()
                .find(|(id, _)| id.as_ref() == window_id)
                .map(|(_, ch)| *ch)
        }) {
            return existing;
        }
        let created = WindowToastChannel::new(self.owner);
        self.channels
            .with(|list| list.push((SharedString::from(window_id.to_owned()), created)));
        created
    }

    /// Pushes a toast with default 3.5-second timeout into the active/originating window.
    pub fn push(&self, message: impl Into<SharedString>, kind: ToastKind) -> u64 {
        self.push_with_timeout(message, kind, Duration::from_millis(3500))
    }

    /// Pushes a toast with default 3.5-second timeout into `window_id` (subject to window fallback).
    pub fn push_in(
        &self,
        window_id: &str,
        message: impl Into<SharedString>,
        kind: ToastKind,
    ) -> u64 {
        self.push_in_with_timeout(window_id, message, kind, Duration::from_millis(3500))
    }

    /// Pushes a toast with an explicit timeout duration into the active/originating window.
    pub fn push_with_timeout(
        &self,
        message: impl Into<SharedString>,
        kind: ToastKind,
        timeout: Duration,
    ) -> u64 {
        let origin = current_popup_window_id();
        let target = self.resolve_target(origin.as_deref());
        self.push_resolved(&target, message, kind, timeout)
    }

    /// Pushes a toast with an explicit timeout duration into `window_id`.
    pub fn push_in_with_timeout(
        &self,
        window_id: &str,
        message: impl Into<SharedString>,
        kind: ToastKind,
        timeout: Duration,
    ) -> u64 {
        let target = self.resolve_target(Some(window_id));
        self.push_resolved(&target, message, kind, timeout)
    }

    fn push_resolved(
        &self,
        window_id: &str,
        message: impl Into<SharedString>,
        kind: ToastKind,
        timeout: Duration,
    ) -> u64 {
        if !self.owner.is_live() {
            return 0;
        }
        let id = self.next_id.with(|n| {
            let cur = *n;
            *n += 1;
            cur
        });
        let payload = ToastPayload {
            message: message.into(),
            kind,
        };
        let channel = self.channel(window_id);
        channel.push(id, payload, timeout);
        id
    }

    pub fn info(&self, message: impl Into<SharedString>) {
        self.push(message, ToastKind::Info);
    }

    pub fn success(&self, message: impl Into<SharedString>) {
        self.push(message, ToastKind::Success);
    }

    pub fn warn(&self, message: impl Into<SharedString>) {
        self.push(message, ToastKind::Warning);
    }

    pub fn error(&self, message: impl Into<SharedString>) {
        self.push(message, ToastKind::Error);
    }

    pub fn info_in(&self, window_id: &str, message: impl Into<SharedString>) {
        self.push_in(window_id, message, ToastKind::Info);
    }

    pub fn success_in(&self, window_id: &str, message: impl Into<SharedString>) {
        self.push_in(window_id, message, ToastKind::Success);
    }

    pub fn warn_in(&self, window_id: &str, message: impl Into<SharedString>) {
        self.push_in(window_id, message, ToastKind::Warning);
    }

    pub fn error_in(&self, window_id: &str, message: impl Into<SharedString>) {
        self.push_in(window_id, message, ToastKind::Error);
    }

    pub fn dismiss(&self, id: u64) {
        if !self.owner.is_live() {
            return;
        }
        let channels: Vec<WindowToastChannel> = self
            .channels
            .with(|list| list.iter().map(|(_, ch)| *ch).collect());
        for ch in channels {
            if ch.dismiss(id) {
                break;
            }
        }
    }

    pub fn dismiss_newest(&self) {
        let origin = current_popup_window_id();
        let target = self.resolve_target(origin.as_deref());
        self.dismiss_newest_in(&target);
    }

    pub fn dismiss_newest_in(&self, window_id: &str) {
        if !self.owner.is_live() {
            return;
        }
        let existing = self.channels.with(|list| {
            list.iter()
                .find(|(id, _)| id.as_ref() == window_id)
                .map(|(_, ch)| *ch)
        });
        if let Some(ch) = existing {
            ch.dismiss_newest();
        }
    }

    /// Immediately clears all active toasts for `window_id` (e.g. when a secondary window closes).
    pub fn clear_window(&self, window_id: &str) {
        if !self.owner.is_live() {
            return;
        }
        let existing = self.channels.with(|list| {
            list.iter()
                .find(|(id, _)| id.as_ref() == window_id)
                .map(|(_, ch)| *ch)
        });
        if let Some(ch) = existing {
            ch.clear();
        }
    }

    /// Returns the currently visible toast payloads belonging to `window_id` (untracked).
    pub fn visible_in(&self, window_id: &str) -> Vec<ToastPayload> {
        if !self.owner.is_live() {
            return Vec::new();
        }
        let existing = self.channels.with(|list| {
            list.iter()
                .find(|(id, _)| id.as_ref() == window_id)
                .map(|(_, ch)| *ch)
        });
        existing
            .map(|ch| {
                ch.shown.with_untracked(|list| {
                    list.iter()
                        .filter(|(_, _, st)| *st != ToastTransitionStatus::Ending)
                        .map(|(_, p, _)| p.clone())
                        .collect()
                })
            })
            .unwrap_or_default()
    }
}

/// Mounts the toast stack overlay bound to the enclosing window (`current_window().id()`),
/// positioned in the bottom-right on Desktop or top-center on mobile (Phone/Pad).
pub fn toast_overlay(controller: ToastController) -> impl IntoElement {
    let window_id = SharedString::from(current_window().id().to_owned());
    toast_overlay_for_window(controller, window_id)
}

/// Mounts the toast stack overlay for a specific `window_id` channel.
pub fn toast_overlay_for_window(
    controller: ToastController,
    window_id: impl Into<SharedString>,
) -> impl IntoElement {
    let window_id = window_id.into();
    let is_main = window_id.as_ref() == MAIN_WINDOW_ID;
    let channel = controller.channel(window_id.as_ref());
    let cleanup_id = window_id.clone();
    cleanup(move || {
        controller.clear_window(cleanup_id.as_ref());
    });

    let placement = move || {
        if theme::detect_device_form().is_touch() {
            Anchor::TopCenter
        } else {
            Anchor::BottomRight
        }
    };

    overlay()
        .test_id(&format!("toast-overlay-{window_id}"))
        .inset_0()
        .pointer_events(PointerEvents::BoxNone)
        .pt(move || {
            let form = theme::detect_device_form();
            let top = theme::top_chrome_inset();
            // Clear the Phone/Pad top header so a top-center toast never
            // covers the back button or header actions (nsh 0.9 routes a
            // press under an interactive toast to the toast).
            let header = match form {
                DeviceForm::Phone => 52.0,
                DeviceForm::Pad { .. } => 62.0,
                DeviceForm::Desktop => 0.0,
            };
            let extra = if form.is_touch() { 10.0 } else { 12.0 };
            px(top + header + extra)
        })
        .pl(move || px(theme::chrome_safe_area().left + 16.0))
        .pr(move || px(theme::chrome_safe_area().right + 16.0))
        .pb(move || {
            let bottom = theme::bottom_chrome_inset();
            let kb = keyboard_height().0;
            if kb > safe_area().bottom.0 + 20.0 {
                px(kb + 16.0)
            } else if !is_main {
                px(bottom + 20.0)
            } else {
                px(bottom + 96.0)
            }
        })
        .style_when(
            move || theme::detect_device_form().is_touch(),
            |s| s.items_center().justify_start(),
        )
        .style_when(
            move || theme::detect_device_form().is_desktop(),
            |s| s.items_end().justify_end(),
        )
        .child(
            toast_stack()
                .placement(placement)
                .on_expanded_change(move |expanded: &bool| {
                    if channel.owner.is_live() {
                        channel.expanded.try_set(*expanded);
                    }
                })
                .on_cancel(move || channel.dismiss_newest())
                .w(move || {
                    let w = window().width.0;
                    if theme::detect_device_form().is_touch() {
                        px((w - 40.0).clamp(220.0, 340.0))
                    } else {
                        px((w - 32.0).clamp(240.0, 360.0))
                    }
                })
                .child(each(
                    channel.shown,
                    |(id, _, _)| *id,
                    move |item, _| {
                        let kind = move || item.with(|(_, p, _)| p.kind);
                        let (glyph, tint) = match item.with_untracked(|(_, p, _)| p.kind) {
                            ToastKind::Info => (Icon::Sparkles, colors::PRIMARY),
                            ToastKind::Success => (Icon::Check, colors::OK),
                            ToastKind::Warning => (Icon::Sparkles, colors::WARN),
                            ToastKind::Error => (Icon::Close, colors::DANGER),
                        };
                        toast()
                            .test_id("toast-item")
                            .transition_status(move || item.with(|(_, _, s)| *s))
                            .swipe_direction(move || {
                                Some(if theme::detect_device_form().is_touch() {
                                    SwipeDirection::Up
                                } else {
                                    SwipeDirection::Right
                                })
                            })
                            .accessibility_label(move || {
                                Some(item.with(|(_, p, _)| p.message.clone()))
                            })
                            .on_dismiss_request(move || {
                                let id = item.with_untracked(|(id, _, _)| *id);
                                channel.dismiss(id);
                            })
                            .style_when(
                                move || theme::detect_device_form().is_touch(),
                                |s| s.self_center().max_w(relative(1.0)),
                            )
                            .style_when(
                                move || theme::detect_device_form().is_desktop(),
                                |s| s.w_full(),
                            )
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px_3p5()
                            .py(move || {
                                if theme::detect_device_form().is_touch() {
                                    px(8.5)
                                } else {
                                    px(12.0)
                                }
                            })
                            .rounded(move || {
                                if theme::detect_device_form().is_touch() {
                                    px(radius::PILL)
                                } else {
                                    px(radius::LG)
                                }
                            })
                            .bg(move || {
                                if theme::detect_device_form().is_touch() {
                                    theme::glass()
                                } else {
                                    theme::popover()
                                }
                            })
                            .style_when(
                                move || theme::detect_device_form().is_touch(),
                                |s| s.backdrop_blur(px(18.0)),
                            )
                            .border_1()
                            .border_color(move || match kind() {
                                ToastKind::Error => theme::danger(),
                                ToastKind::Warning => theme::warn(),
                                _ => theme::border(),
                            })
                            .elevation(Elevation::Popover)
                            .transition_all()
                            .duration(move || motion::transition_ms(200.0))
                            .starting_class(move || {
                                Some(SharedString::from(
                                    if theme::detect_device_form().is_touch() {
                                        "opacity-0 -translate-y-3"
                                    } else {
                                        "opacity-0 translate-y-3"
                                    },
                                ))
                            })
                            .ending_class(move || {
                                Some(SharedString::from(
                                    if theme::detect_device_form().is_touch() {
                                        "opacity-0 -translate-y-2 scale-95"
                                    } else {
                                        "opacity-0 scale-95"
                                    },
                                ))
                            })
                            .child(icon(glyph, 15.0, tint))
                            .child(
                                text(move || item.with(|(_, p, _)| p.message.clone()))
                                    .min_w(px(0.0))
                                    .style_when(
                                        move || theme::detect_device_form().is_desktop(),
                                        |s| s.flex_1(),
                                    )
                                    .number_of_lines(2)
                                    .text_size(move || {
                                        if theme::detect_device_form().is_touch() {
                                            px(12.5)
                                        } else {
                                            px(font_size::SUBTITLE)
                                        }
                                    })
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::popover_fg),
                            )
                    },
                )),
        )
}

/// Action descriptor for [`styled_context_menu`] and [`styled_menu`].
pub struct ContextMenuAction {
    pub label: SharedString,
    pub icon: Option<Icon>,
    pub destructive: bool,
    pub disabled: bool,
    pub separator_before: bool,
    pub on_select: Rc<dyn Fn()>,
}

impl ContextMenuAction {
    pub fn new(label: impl Into<SharedString>, on_select: impl Fn() + 'static) -> Self {
        Self {
            label: label.into(),
            icon: None,
            destructive: false,
            disabled: false,
            separator_before: false,
            on_select: Rc::new(on_select),
        }
    }

    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn destructive(mut self, destructive: bool) -> Self {
        self.destructive = destructive;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn separator_before(mut self) -> Self {
        self.separator_before = true;
        self
    }
}

fn render_menu_actions(actions: Vec<ContextMenuAction>) -> Vec<AnyElement> {
    let is_touch = theme::detect_device_form().is_touch();
    let is_mobile_sheet = !os().is_desktop() && is_touch;
    let mut nodes = Vec::with_capacity(actions.len() + 3);
    if is_mobile_sheet {
        nodes.push(
            view()
                .w_full()
                .items_center()
                .pt_0p5()
                .pb_2()
                .child(
                    view()
                        .w(px(36.0))
                        .h(px(4.0))
                        .rounded_full()
                        .bg(theme::border_strong),
                )
                .into_element(),
        );
    }
    for act in actions {
        if act.separator_before {
            nodes.push(
                menu_separator()
                    .h(px(1.0))
                    .my_1()
                    .bg(theme::border)
                    .into_element(),
            );
        }
        let cb = act.on_select;
        let tint = if act.destructive {
            colors::DANGER
        } else {
            colors::POPOVER_FOREGROUND
        };
        let label_tint = if act.destructive {
            colors::DANGER
        } else {
            colors::POPOVER_FOREGROUND
        };
        nodes.push(
            menu_item()
                .disabled(act.disabled)
                .on_select(move || {
                    motion::haptic_selection();
                    cb();
                })
                .w_full()
                .min_w(px(0.0))
                .min_h(move || {
                    if theme::detect_device_form().is_touch() {
                        px(42.0)
                    } else {
                        px(32.0)
                    }
                })
                .px_3()
                .py_1p5()
                .flex_row()
                .items_center()
                .gap_2p5()
                .rounded(px(if is_touch {
                    radius::CONTROL
                } else {
                    radius::SM
                }))
                .hover(|s| s.bg(theme::accent))
                .active(|s| s.bg(theme::press))
                .focus(|s| s.bg(theme::accent))
                .disabled_style(|s| s.opacity(0.45))
                .children(act.icon.map(|ic| icon(ic, 15.0, tint)))
                .child(
                    text(act.label)
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(if is_touch { 13.5 } else { font_size::SUBTITLE }))
                        .text_color(label_tint),
                )
                .into_element(),
        );
    }
    nodes
}

/// Renders menu actions inside a full-width column view for lazy/dynamic menus.
pub fn render_menu_actions_view(actions: Vec<ContextMenuAction>) -> AnyElement {
    view()
        .w_full()
        .min_w(px(0.0))
        .children(render_menu_actions(actions))
        .into_element()
}

fn render_phone_sheet_actions(actions: Vec<ContextMenuAction>, open: Signal<bool>) -> View {
    let mut col = view().w_full().min_w(px(0.0)).gap_0p5();
    for act in actions {
        if act.separator_before {
            col = col.child(view().w_full().h(px(1.0)).my_1().bg(theme::border));
        }
        let cb = act.on_select;
        let tint = if act.destructive {
            colors::DANGER
        } else {
            colors::POPOVER_FOREGROUND
        };
        let label_tint = if act.destructive {
            colors::DANGER
        } else {
            colors::POPOVER_FOREGROUND
        };
        let label_a11y = act.label.clone();
        col = col.child(
            button()
                .disabled(act.disabled)
                .accessibility_label(Some(label_a11y))
                .on_press(move || {
                    open.set(false);
                    motion::haptic_selection();
                    cb();
                })
                .w_full()
                .min_w(px(0.0))
                .min_h(px(44.0))
                .px_3()
                .py_2()
                .flex_row()
                .items_center()
                .gap_3()
                .rounded(px(radius::CONTROL))
                .bg(colors::TRANSPARENT)
                .hover(|s| s.bg(theme::hover))
                .active(|s| s.bg(theme::press))
                .focus_visible(|s| s.outline(px(2.0)).outline_color(theme::ring))
                .disabled_style(|s| s.opacity(0.45))
                .children(act.icon.map(|ic| icon(ic, 16.0, tint)))
                .child(
                    text(act.label)
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(14.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(label_tint),
                ),
        );
    }
    col
}

fn phone_action_sheet(
    open: Signal<bool>,
    build_actions: Rc<dyn Fn() -> Vec<ContextMenuAction>>,
) -> impl IntoElement {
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
                .pl(move || px(theme::chrome_safe_area().left + 10.0))
                .pr(move || px(theme::chrome_safe_area().right + 10.0))
                .pb(move || {
                    let kb = keyboard_height().0;
                    let raw_bottom = safe_area().bottom.0;
                    if kb > raw_bottom + 0.5 {
                        // `nsh-base` lifts bottom sheets by `(kb - safe_area.bottom).max(0)`,
                        // so retain `safe_area.bottom` to keep the last action above the IME.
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
            scroll()
                .w_full()
                .max_h(move || {
                    let win_h = window().height.0;
                    let kb = keyboard_height().0;
                    let max_by_chrome = (win_h - theme::top_chrome_inset() - kb - 88.0).max(80.0);
                    px((win_h * 0.68).min(max_by_chrome))
                })
                .child(dynamic(move || {
                    if !open.get() {
                        return view().into_element();
                    }
                    let build = Rc::clone(&build_actions);
                    untracked(move || render_phone_sheet_actions(build(), open).into_element())
                })),
        )
}

fn attach_phone_context_gestures(target: View, open: Signal<bool>) -> View {
    let hold_gen = stored(0_u64);
    let hold_start = stored(None::<Point<Points>>);
    let owner = Owner::current();

    target
        .on_context_menu(move |_: &ContextMenuEvent| {
            motion::haptic_light();
            open.set(true);
        })
        .on_touch(move |ev: &TouchEvent| {
            let is_touch_pt = ev
                .points
                .first()
                .is_some_and(|p| p.pointer_type != PointerType::Mouse);
            if !is_touch_pt {
                return;
            }
            match ev.phase {
                TouchPhase::Start if ev.points.len() == 1 => {
                    let at = ev.points[0].page;
                    hold_start.replace(Some(at));
                    let token = hold_gen.with(|g| {
                        *g = g.wrapping_add(1);
                        *g
                    });
                    owner.run(|| {
                        spawn(async move {
                            timer(Duration::from_millis(480)).await;
                            if hold_gen.with(|g| *g) == token {
                                motion::haptic_light();
                                open.set(true);
                            }
                        });
                    });
                }
                TouchPhase::Move => {
                    if let (Some(start), Some(pt)) = (hold_start.get(), ev.points.first()) {
                        let dx = pt.page.x.0 - start.x.0;
                        let dy = pt.page.y.0 - start.y.0;
                        if dx * dx + dy * dy > 100.0 {
                            hold_gen.with(|g| *g = g.wrapping_add(1));
                        }
                    }
                }
                TouchPhase::End | TouchPhase::Cancel => {
                    hold_start.replace(None);
                    hold_gen.with(|g| *g = g.wrapping_add(1));
                }
                _ => {
                    hold_gen.with(|g| *g = g.wrapping_add(1));
                }
            }
        })
}

fn menu_popup_style(s: StyleRefinement, desktop_min_w: f32) -> StyleRefinement {
    if os().is_desktop() {
        s.min_w(px(desktop_min_w))
            .max_w(move || px((window().width.0 - 24.0).clamp(200.0, 320.0)))
            .p_1p5()
            .rounded(px(radius::CARD))
            .bg(theme::popover)
            .border_1()
            .border_color(theme::border)
            .elevation(Elevation::Popover)
            .transition_all()
            .duration(move || motion::transition_ms(150.0))
    } else {
        s.rounded_t(px(radius::SHEET))
            .bg(theme::card_elevated)
            .border_t_1()
            .border_color(theme::border)
            .pt_2()
            .pl(move || px(theme::chrome_safe_area().left + 10.0))
            .pr(move || px(theme::chrome_safe_area().right + 10.0))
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
}

fn configure_context_menu(trigger: impl IntoElement, desktop_min_w: f32) -> ContextMenuElement {
    let base = context_menu()
        .offset(px(4.0))
        .margin(px(8.0))
        .backdrop_style(|s| s.bg(theme::scrim))
        .popup_style(move |s| menu_popup_style(s, desktop_min_w))
        .trigger(trigger);
    if os().is_desktop() {
        base.popup_starting_class("opacity-0 scale-95")
            .popup_ending_class("opacity-0 scale-95")
    } else {
        base
    }
}

fn configure_menu(trigger: impl IntoElement, desktop_min_w: f32) -> MenuElement {
    let base = menu()
        .offset(px(6.0))
        .margin(px(8.0))
        .backdrop_style(|s| s.bg(theme::scrim))
        .popup_style(move |s| menu_popup_style(s, desktop_min_w))
        .trigger(trigger);
    if os().is_desktop() {
        base.popup_starting_class("opacity-0 scale-95")
            .popup_ending_class("opacity-0 scale-95")
    } else {
        base
    }
}

/// Styled right-click / long-press context menu following active `DeviceForm`
/// (bottom action sheet on Phone & portrait Pad across all OSes, anchored popover elsewhere).
pub fn styled_context_menu(
    trigger: impl IntoElement,
    actions: Vec<ContextMenuAction>,
) -> AnyElement {
    if theme::detect_device_form().uses_bottom_sheet_popups() {
        let open = signal(false);
        let actions_cell = Rc::new(RefCell::new(actions));
        let builder: Rc<dyn Fn() -> Vec<ContextMenuAction>> = Rc::new(move || {
            actions_cell
                .borrow()
                .iter()
                .map(|a| ContextMenuAction {
                    label: a.label.clone(),
                    icon: a.icon,
                    destructive: a.destructive,
                    disabled: a.disabled,
                    separator_before: a.separator_before,
                    on_select: Rc::clone(&a.on_select),
                })
                .collect()
        });
        return view()
            .child(attach_phone_context_gestures(view().child(trigger), open))
            .child(phone_action_sheet(open, builder))
            .into_element();
    }
    configure_context_menu(trigger, 196.0)
        .children(render_menu_actions(actions))
        .into_element()
}

/// Styled trigger-opened dropdown/sheet menu following active `DeviceForm`
/// (bottom action sheet on Phone & portrait Pad across all OSes, anchored popover elsewhere).
pub fn styled_menu(trigger: impl IntoElement, actions: Vec<ContextMenuAction>) -> AnyElement {
    if theme::detect_device_form().uses_bottom_sheet_popups() {
        let open = signal(false);
        let actions_cell = Rc::new(RefCell::new(actions));
        let builder: Rc<dyn Fn() -> Vec<ContextMenuAction>> = Rc::new(move || {
            actions_cell
                .borrow()
                .iter()
                .map(|a| ContextMenuAction {
                    label: a.label.clone(),
                    icon: a.icon,
                    destructive: a.destructive,
                    disabled: a.disabled,
                    separator_before: a.separator_before,
                    on_select: Rc::clone(&a.on_select),
                })
                .collect()
        });
        return view()
            .child(
                view()
                    .on_press(move || {
                        motion::haptic_selection();
                        open.set(true);
                    })
                    .child(trigger),
            )
            .child(phone_action_sheet(open, builder))
            .into_element();
    }
    configure_menu(trigger, 196.0)
        .children(render_menu_actions(actions))
        .into_element()
}

/// Lazily-built styled context menu whose actions are only materialized when rendered.
pub fn styled_lazy_context_menu<F>(trigger: View, build_actions: F) -> AnyElement
where
    F: Fn() -> Vec<ContextMenuAction> + 'static,
{
    if theme::detect_device_form().uses_bottom_sheet_popups() {
        let open = signal(false);
        let builder: Rc<dyn Fn() -> Vec<ContextMenuAction>> = Rc::new(build_actions);
        return view()
            .w_full()
            .child(attach_phone_context_gestures(trigger, open))
            .child(phone_action_sheet(open, builder))
            .into_element();
    }
    configure_context_menu(trigger, 210.0)
        .child(dynamic(move || render_menu_actions_view(build_actions())))
        .into_element()
}

/// Lazily-built styled dropdown/sheet menu whose actions are only materialized when rendered.
pub fn styled_lazy_menu<F>(trigger: View, build_actions: F) -> AnyElement
where
    F: Fn() -> Vec<ContextMenuAction> + 'static,
{
    if theme::detect_device_form().uses_bottom_sheet_popups() {
        let open = signal(false);
        let builder: Rc<dyn Fn() -> Vec<ContextMenuAction>> = Rc::new(build_actions);
        return view()
            .child(trigger.on_press(move || {
                motion::haptic_selection();
                open.set(true);
            }))
            .child(phone_action_sheet(open, builder))
            .into_element();
    }
    configure_menu(trigger, 210.0)
        .child(dynamic(move || render_menu_actions_view(build_actions())))
        .into_element()
}
