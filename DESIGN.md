# nsh-music Design System & Motion Inventory

## Supported Platforms & Targets

- **Tier-1 Mobile**: HarmonyOS / OpenHarmony (`nsh-platform-harmonyos`, `OH_AudioRenderer`, ArkUI C-API), iOS / iPadOS (UIKit + CoreAudio), Android (Android Views + AAudio/Oboe).
- **Tier-1 Desktop**: macOS (AppKit + CoreAudio), Windows (Win32/Direct2D + WASAPI), Linux (GTK 4 + ALSA/Pulse).

## Adaptive Form Factors (`DeviceForm`)

1. **PC (`Desktop`, `desktop_idiom && w >= 900pt`)**: Custom 44pt hidden title bar (`TitleBarStyle::Hidden`, `.window_drag(true)`), collapsible `232pt / 68pt` sidebar, `84pt` bottom Player Bar with comet scrubber, compact `32pt` controls and `52pt` list rows.
2. **Pad** uses a 72pt landscape navigation rail, expandable to 220pt when at least 600pt remains for content. Smaller windows and portrait use a left drawer. The grid adapts to the remaining width. The floating player is 72pt high.
3. **Phone** keeps its safe-area header in landscape. The four root tabs are 发现, 浏览, 资料库 and 设置. Search opens from the header. Secondary pages use Back. The floating mini-player and track rows are 58pt high.

Touch targets are at least 44pt. Navigation uses one rounded selection fill with a stronger label. The source control shows its active treatment only while the chooser is open. Empty players keep their layout and disable actions that require a track or queue.

## Motion Inventory (Required by NSH Design Guides)

| Screen / Element                                               | State Change                            | Tool & Tokens                                                                                             | Reduced Motion (`reduce_motion()`)    |
| -------------------------------------------------------------- | --------------------------------------- | --------------------------------------------------------------------------------------------------------- | ------------------------------------- |
| Controls & Buttons (`src/ui/controls.rs`)                      | Hover wash & press scale                | `transition_bg` (`120ms`), `transition_transform` (`180ms`, soft settle) + `.active(\|s\| s.scale(0.97))` | Instant background, scale `1.0`       |
| Play / Pause Icon (`PlayPauseButton`)                          | Play <-> Pause glyph morph              | `AnimatedValue::spring` (`SETTLE`) driving cross-scale & opacity                                          | Instant icon swap                     |
| Like Heart (`HeartButton`)                                     | Toggle liked state                      | `AnimatedValue::spring` (`POP`, stiffness `220`, damping `11`)                                            | Instant color change                  |
| Sidebar and tabs | Selection and source chooser state | Theme color transition, 140–160ms. Phone tab icons settle with the snappy spring. | Immediate selection |
| Desktop sidebar and Pad rail | User expands or collapses | 240ms transition. Window breakpoints apply immediately. | Immediate resize |
| Player controls | Queue becomes available or empties | Change disabled styling in place. Keep the cover and transport slots stable. | Immediate change |
| Empty library | No media loaded | Static record artwork and actions. No animation while idle. | Static |
| Menus & Popovers (`src/ui/overlays.rs`)                        | Open / close anchored menu              | `popup_style` with opacity & scale (`180ms` out / `240ms` in)                                             | Instant show/hide                     |
| Now Playing Overlay (`now_playing/mod.rs`)                     | Open / dismiss                          | `AnimatedValue::spring` (`SETTLE`) vertical slide / bottom sheet                                          | Instant / short opacity fade          |
| Now Playing Ambient Backdrop (`backdrop.rs`)                   | Playback running / track tint change    | GPU `Shader` (or gradient fallback), `paused` when not playing                                            | Static radial gradient                |
| Retro Vinyl / Cassette (`retro.rs`)                            | Spinning platter & tonearm / tape reels | Canvas driven by playback position & `AnimatedValue` tonearm swing                                        | Static platter / engaged tonearm      |
| Track Row Equalizer & Scrubber (`track_row.rs`, `scrubber.rs`) | Active audio playback                   | Canvas 16-band FFT bar levels & comet glow head                                                           | Static play mark / solid progress bar |
| Lyrics Stage (`stage.rs`)                                      | Active line & word progression          | `AnimatedValue` word sweep & focus scale, `virtual_list.scroll_to_index`                                  | Highlight color & bold text only      |
