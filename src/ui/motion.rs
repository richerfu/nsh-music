//! Motion presets and reduced-motion-safe animation helpers matching the
//! Motion Inventory in `DESIGN.md`.

use nsh_core::{
    Haptic, HapticImpact, HapticNotification,
    animation::{Curve, EaseMode},
    prelude::*,
};

/// Crisp near-critically-damped spring for page push/pop, bottom sheets, and
/// interactive snaps (`stiffness: 900, damping: 57`, `settle_ms ≈ 242ms`).
pub const SPRING_SNAPPY: Spring = Spring {
    stiffness: 900.0,
    damping: 57.0,
    mass: 1.0,
    velocity: None,
    frame_rate: None,
};

/// Smooth high-response spring for full-screen Now Playing overlay slides and
/// large panel settles (`stiffness: 700, damping: 50`, `settle_ms ≈ 276ms`).
pub const SPRING_GENTLE: Spring = Spring {
    stiffness: 700.0,
    damping: 50.0,
    mass: 1.0,
    velocity: None,
    frame_rate: None,
};

/// Playful bounce spring for the Like Heart toggle (`stiffness: 320, damping: 14`).
pub const SPRING_POP: Spring = Spring {
    stiffness: 320.0,
    damping: 14.0,
    mass: 1.0,
    velocity: None,
    frame_rate: None,
};

/// Near-critically-damped spring for indicator slides and Play/Pause glyph
/// morphs (`stiffness: 780, damping: 52`, `settle_ms ≈ 266ms`).
pub const SPRING_SETTLE: Spring = Spring {
    stiffness: 780.0,
    damping: 52.0,
    mass: 1.0,
    velocity: None,
    frame_rate: None,
};

/// Fast hover/color/tab response (`110ms`, Cubic Out).
pub const TIMING_INSTANT: Timing = Timing::new(110.0, Easing::Curve(Curve::Cubic, EaseMode::Out));

/// Crisp UI state / sheet / overlay fade transition (`150ms`, Cubic Out).
pub const TIMING_FAST: Timing = Timing::new(150.0, Easing::Curve(Curve::Cubic, EaseMode::Out));

/// Standard navigation / sidebar / popup transition (`200ms`, Cubic Out).
pub const TIMING_BASE: Timing = Timing::new(200.0, Easing::Curve(Curve::Cubic, EaseMode::Out));

/// Slow ambient mood crossfade for artwork tint & backdrop transitions (`420ms`).
pub const TIMING_AMBIENT: Timing = Timing::new(420.0, Easing::Curve(Curve::Cubic, EaseMode::Out));

/// Snappy spring preset, returning `None` when the user enabled Reduce Motion.
pub fn spring_snappy() -> Option<Spring> {
    if reduce_motion() {
        None
    } else {
        Some(SPRING_SNAPPY)
    }
}

/// Gentle spring preset, returning `None` when Reduce Motion is active.
pub fn spring_gentle() -> Option<Spring> {
    if reduce_motion() {
        None
    } else {
        Some(SPRING_GENTLE)
    }
}

/// Pop spring preset (e.g. Like Heart), returning `None` when Reduce Motion is active.
pub fn spring_pop() -> Option<Spring> {
    if reduce_motion() {
        None
    } else {
        Some(SPRING_POP)
    }
}

/// Settle spring preset (Play/Pause morph, Now Playing overlay), returning
/// `None` when Reduce Motion is active.
pub fn spring_settle() -> Option<Spring> {
    if reduce_motion() {
        None
    } else {
        Some(SPRING_SETTLE)
    }
}

/// Fast timing preset (`180ms`, collapsed to `0ms` under Reduce Motion).
pub fn timing_fast() -> Timing {
    if reduce_motion() {
        Timing::new(0.0, Easing::Linear)
    } else {
        TIMING_FAST
    }
}

/// Instant hover/feedback timing preset (`120ms`, collapsed to `0ms` under Reduce Motion).
pub fn timing_instant() -> Timing {
    if reduce_motion() {
        Timing::new(0.0, Easing::Linear)
    } else {
        TIMING_INSTANT
    }
}

/// Base navigation timing preset (`240ms`, collapsed to `0ms` under Reduce Motion).
pub fn timing_base() -> Timing {
    if reduce_motion() {
        Timing::new(0.0, Easing::Linear)
    } else {
        TIMING_BASE
    }
}

/// Ambient backdrop/mood timing preset (`480ms`, collapsed to `0ms` under Reduce Motion).
pub fn timing_ambient() -> Timing {
    if reduce_motion() {
        Timing::new(0.0, Easing::Linear)
    } else {
        TIMING_AMBIENT
    }
}

/// Returns `ms` normally, or `0.0` when Reduce Motion is enabled.
pub fn transition_ms(ms: f32) -> f32 {
    if reduce_motion() { 0.0 } else { ms }
}

/// Active press scale (`0.97` normally, `1.0` under Reduce Motion).
pub fn press_scale() -> f32 {
    if reduce_motion() { 1.0 } else { 0.97 }
}

/// Animates `value` to `target` with `spring`, snapping instantaneously when
/// `reduce_motion()` is active or `spring` is `None`.
pub fn animate_spring(value: &AnimatedValue, target: f32, spring: Option<Spring>) {
    match spring {
        Some(s) if !reduce_motion() => {
            let _ = value.spring(target, s);
        }
        _ => value.set(target),
    }
}

/// Animates `value` to `target` with `timing`, snapping instantaneously when
/// `reduce_motion()` is active or `timing.duration_ms <= 0.0`.
pub fn animate_timing(value: &AnimatedValue, target: f32, timing: Timing) {
    if reduce_motion() || timing.duration_ms <= 0.0 {
        value.set(target);
    } else {
        let _ = value.timing_with(target, timing);
    }
}

/// Triggers the heart-like pop impulse (`1.0 -> 1.26 -> 1.0`) unless Reduce Motion
/// is enabled.
pub fn pulse_pop(scale: &AnimatedValue) {
    if reduce_motion() {
        scale.set(1.0);
        return;
    }
    scale.set(1.26);
    let _ = scale.spring(1.0, SPRING_POP);
}

/// Tactile selection feedback on mobile platforms (iOS, Android, HarmonyOS);
/// no-op on desktop.
pub fn haptic_selection() {
    if !os().is_desktop() {
        haptic(Haptic::Selection);
    }
}

/// Subtle light-impact tactile feedback for mobile playback controls and pills.
pub fn haptic_light() {
    if !os().is_desktop() {
        haptic(Haptic::Impact(HapticImpact::Light));
    }
}

/// Soft-impact tactile feedback for sheet/modal snap and swipe-dismiss transitions.
pub fn haptic_soft() {
    if !os().is_desktop() {
        haptic(Haptic::Impact(HapticImpact::Soft));
    }
}

/// Success notification haptic for completed mobile actions (refresh/save/download).
pub fn haptic_success() {
    if !os().is_desktop() {
        haptic(Haptic::Notification(HapticNotification::Success));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_springs_settle_promptly_without_sluggish_tail() {
        let snappy_ms = SPRING_SNAPPY.settle_ms();
        let gentle_ms = SPRING_GENTLE.settle_ms();
        let settle_ms = SPRING_SETTLE.settle_ms();
        assert!(
            snappy_ms < 260.0,
            "SPRING_SNAPPY settle_ms={snappy_ms}ms should stay snappy (< 260ms)"
        );
        assert!(
            gentle_ms < 290.0,
            "SPRING_GENTLE settle_ms={gentle_ms}ms should stay responsive (< 290ms)"
        );
        assert!(
            settle_ms < 280.0,
            "SPRING_SETTLE settle_ms={settle_ms}ms should stay responsive (< 280ms)"
        );
    }
}
