//! End-to-end headless UI verification for `nsh-music` across Desktop
//! (`1280x800`), Pad Landscape (`1024x768`), Pad Portrait (`768x1024`), and
//! Phone (`390x844`) viewports.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nsh_core::geometry::{Edges, Points, Size};
use nsh_core::platform::{Idiom, Os};
use nsh_core::storage::{StorageBackend, StorageChange};
use nsh_engine::{EngineConfig, Environment, Root};
use nsh_music_core::session::PlaybackSession;
use nsh_music_core::settings::AppSettings;
use nsh_testing::Headless;

struct EphemeralStorage;

impl StorageBackend for EphemeralStorage {
    fn load(&self) -> Result<BTreeMap<String, String>, String> {
        Ok(BTreeMap::new())
    }

    fn write(&self, _change: StorageChange) -> Result<(), String> {
        Ok(())
    }
}

const GONE_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_TOUCH_TARGET_PT: f32 = 44.0;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Serializes headless UI tests (which may toggle process-scoped env vars) and
/// isolates every test inside a fresh temporary storage root under
/// `std::env::temp_dir()`.
///
/// Host user directories (`~/Library/Application Support/nsh-music`,
/// `~/.config/nsh-music`, `~/Library/Caches/nsh-music`, etc.) are never read,
/// written, renamed, or deleted — even if a test process is abruptly killed.
static TEST_STATE_LOCK: Mutex<()> = Mutex::new(());

struct IsolatedStateGuard {
    _lock: MutexGuard<'static, ()>,
    storage_root: PathBuf,
    temp_dirs: Vec<PathBuf>,
}

impl IsolatedStateGuard {
    fn acquire() -> Self {
        let lock = TEST_STATE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let storage_root = std::env::temp_dir().join(format!(
            "nsh-music-app-flow-state-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&storage_root);
        fs::create_dir_all(&storage_root).expect("create isolated test storage root");

        Self {
            _lock: lock,
            storage_root,
            temp_dirs: Vec::new(),
        }
    }

    fn settings_path(&self) -> PathBuf {
        self.storage_root.join("settings.json")
    }

    fn session_path(&self) -> PathBuf {
        self.storage_root.join("session.json")
    }

    fn plugins_dir(&self) -> PathBuf {
        self.storage_root.join("plugins")
    }

    fn make_temp_dir(&mut self, label: &str) -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nsh-music-app-flow-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        self.temp_dirs.push(dir.clone());
        dir
    }

    fn start_viewport(&self, width: f32, height: f32, os: Os, idiom: Idiom) -> Headless {
        self.start_viewport_with_env(
            width,
            height,
            os,
            idiom,
            Edges::default(),
            Points(0.0),
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_viewport_with_env(
        &self,
        width: f32,
        height: f32,
        os: Os,
        idiom: Idiom,
        safe_area: Edges<Points>,
        keyboard_height: Points,
        reduce_motion: bool,
    ) -> Headless {
        let viewport = Size::new(Points(width), Points(height));
        let root = Root::of::<nsh_app_music::App>()
            .tokens(nsh_app_music::app_tokens())
            .app_id("com.richerfu.nshmusic.test")
            .url_schemes(["nsh-music", "mygo-music"]);
        let env = Environment {
            window: viewport,
            os,
            idiom,
            safe_area,
            keyboard_height,
            reduce_motion,
            ..Environment::default()
        };

        let mut config = EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = env;
        config.data_dir = Some(self.storage_root.clone());
        config.storage = Some(Arc::new(EphemeralStorage));
        config.context = config
            .context
            .with(nsh_app_music::state::StorageRootOverride(
                self.storage_root.clone(),
            ));

        let mut app = Headless::start(config).expect("headless nsh-music engine starts");
        app.wait_for_within("id:nsh-music-root", Duration::from_secs(15))
            .expect("root container mounts");
        app
    }
}

impl Drop for IsolatedStateGuard {
    fn drop(&mut self) {
        for dir in &self.temp_dirs {
            let _ = fs::remove_dir_all(dir);
        }
        let _ = fs::remove_dir_all(&self.storage_root);
    }
}

fn write_minimal_wav(path: &Path) {
    let sample_rate: u32 = 8_000;
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    // 15 seconds so the real audio engine does not finish and auto-advance
    // before headless assertions inspect active track state and sidecar lyrics.
    let num_samples: u32 = sample_rate * 15;
    let data_size = num_samples * u32::from(channels) * u32::from(bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
    let block_align = channels * (bits_per_sample / 8);
    let riff_chunk_size = 36 + data_size;

    let mut buf = Vec::with_capacity((44 + data_size) as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_chunk_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());
    buf.resize(buf.len() + data_size as usize, 0);

    fs::write(path, buf).expect("write minimal wav");
}

fn write_fixture_local_wavs(dir: &Path) {
    write_minimal_wav(&dir.join("Acoustic Sunrise.wav"));
    write_minimal_wav(&dir.join("Evening Breeze.wav"));
    fs::write(
        dir.join("Acoustic Sunrise.lrc"),
        "[00:00.10]Sunlight over warm strings\n[00:02.00]Calm morning resonance\n",
    )
    .expect("write sidecar lrc");
}

fn write_fixture_js_plugin(dir: &Path) {
    fs::write(
        dir.join("plugin.json"),
        r#"{
            "id": "fixture-wave",
            "name": "Fixture Wave Music",
            "version": "1.2.0",
            "author": "Verifier Suite",
            "description": "Local JS fixture plugin for headless integration tests",
            "main": "index.js",
            "navigation": [
                { "title": "Favorites", "page": "favlist", "icon": "heart" }
            ],
            "permissions": {
                "network": ["api.fixture.invalid"]
            }
        }"#,
    )
    .expect("write fixture plugin.json");

    fs::write(
        dir.join("index.js"),
        r#"
const SAMPLE_TRACK = {
    id: "fw-1",
    name: "Signal Drift",
    artists: [{ id: "ar-1", name: "Wave Runner" }],
    album: { id: "al-1", name: "Test Signals" },
    duration: 180000
};

export async function getHome() {
    return {
        title: "Fixture Home",
        sections: [
            {
                title: "Fixture Picks",
                tracks: [SAMPLE_TRACK]
            }
        ]
    };
}

export async function browse(arg) {
    const page = typeof arg === "string" ? arg : (arg && arg.page) || "";
    if (page === "favlist") {
        return {
            title: "Favorites",
            sections: [
                {
                    title: "Favorite Waves",
                    tracks: [SAMPLE_TRACK]
                }
            ]
        };
    }
    return {
        title: "Fixture Browse",
        sections: [
            {
                title: "Browse All",
                tracks: [SAMPLE_TRACK]
            }
        ]
    };
}

export async function getBrowse(page) {
    return browse(page);
}

export async function suggest(arg) {
    const q = typeof arg === "string" ? arg : (arg && arg.query) || "";
    if (!q.trim()) {
        return [];
    }
    return ["Signal Drift", "Signal Wave", "Signal Acoustic"];
}

export async function searchSuggestions(query) {
    return suggest(query);
}

export async function search(query) {
    return {
        tracks: [SAMPLE_TRACK],
        more: false
    };
}

export async function getComments() {
    return {
        comments: [
            {
                id: "c-1",
                author: "Listener",
                text: "Crisp acoustic mix!",
                likes: 42,
                time: 1730000000
            }
        ],
        total: 1,
        more: false
    };
}
"#,
    )
    .expect("write fixture index.js");
}

fn write_fixture_phone_auth_plugin(dir: &Path) {
    fs::write(
        dir.join("plugin.json"),
        r#"{
            "id": "fixture-phone-auth",
            "name": "Fixture Phone Auth",
            "version": "1.0.0",
            "author": "Verifier Suite",
            "description": "Phone single-header and WebSignIn fixture plugin",
            "main": "index.js",
            "navigation": [
                { "title": "Favorites", "page": "favlist", "icon": "heart" }
            ],
            "permissions": {
                "network": ["music.youtube.com"]
            }
        }"#,
    )
    .expect("write fixture phone auth plugin.json");

    fs::write(
        dir.join("index.js"),
        r#"
const TRACK = {
    id: "pa-1",
    name: "Harbor Echo",
    artists: [{ id: "ar-pa", name: "Port Synth" }],
    album: { id: "al-pa", name: "Night Dock" },
    duration: 185000
};

let signedIn = false;

export async function home() {
    return {
        title: "Fixture Home",
        sections: [
            {
                title: "Featured Dock",
                tracks: [TRACK]
            }
        ]
    };
}

export async function browse(arg) {
    const page = typeof arg === "string" ? arg : (arg && arg.page) || "";
    if (page === "favlist") {
        return {
            title: "Favorites",
            sections: [
                {
                    title: "Favorite Waves",
                    tracks: [TRACK]
                }
            ]
        };
    }
    return {
        title: "Fixture Browse",
        sections: [
            {
                title: "Browse All",
                tracks: [TRACK]
            }
        ]
    };
}

export async function stations() {
    return [{ id: "st-1", name: "Synth FM" }];
}

export async function shows() {
    return [{ id: "sh-1", name: "Sound Lab", publisher: "Studio" }];
}

export async function signIn() {
    const res = await host.webSignIn({
        url: "https://music.youtube.com/",
        title: "Fixture Web Sign In",
        cookiesOf: "https://music.youtube.com",
        until: ["SAPISID", "__Secure-3PSID"],
        allowManualCookie: true
    });
    if (!res || res.cancelled || !res.cookie) {
        throw new Error("sign-in cancelled");
    }
    const hasSapisid = (res.cookies && res.cookies.SAPISID) || res.cookie.includes("SAPISID=");
    const hasPsid = (res.cookies && res.cookies["__Secure-3PSID"]) || res.cookie.includes("__Secure-3PSID=");
    if (!hasSapisid || !hasPsid) {
        throw new Error("missing required cookies");
    }
    signedIn = true;
    return { id: "u-99", name: "Verified Listener" };
}

export async function account() {
    if (!signedIn) {
        return null;
    }
    // Simulate transient network failure so store.refresh_sources() must preserve cached account.
    throw new Error("transient account probe error");
}
"#,
    )
    .expect("write fixture phone auth index.js");
}

fn node_bounds(app: &Headless, test_id: &str) -> Result<(f32, f32, f32, f32), String> {
    let nodes = app.screen().layout_nodes();
    let Some(node) = nodes
        .iter()
        .find(|n| !n.hidden && n.test_id.as_deref() == Some(test_id))
    else {
        return Err(format!("missing visible LayoutNode `{test_id}`"));
    };
    Ok((
        node.bounds.origin.x.0,
        node.bounds.origin.y.0,
        node.bounds.size.width.0,
        node.bounds.size.height.0,
    ))
}

fn check_min_bounds(app: &Headless, test_id: &str, min_w: f32, min_h: f32) -> Result<(), String> {
    let nodes = app.screen().layout_nodes();
    let Some(node) = nodes
        .iter()
        .find(|n| !n.hidden && n.test_id.as_deref() == Some(test_id))
    else {
        return Err(format!("missing visible LayoutNode `{test_id}`"));
    };
    let w = node.bounds.size.width.0;
    let h = node.bounds.size.height.0;
    if w < min_w - 0.5 || h < min_h - 0.5 {
        return Err(format!(
            "`{test_id}` is {w:.1}x{h:.1}pt (expected >= {min_w:.0}x{min_h:.0}pt)"
        ));
    }
    Ok(())
}

fn node_origin_y(app: &Headless, test_id: &str) -> Result<f32, String> {
    let nodes = app.screen().layout_nodes();
    let Some(node) = nodes
        .iter()
        .find(|n| !n.hidden && n.test_id.as_deref() == Some(test_id))
    else {
        return Err(format!("missing visible LayoutNode `{test_id}`"));
    };
    Ok(node.bounds.origin.y.0)
}

fn check_min_touch_targets(app: &Headless, test_ids: &[&str]) -> Vec<String> {
    test_ids
        .iter()
        .filter_map(|&id| check_min_bounds(app, id, MIN_TOUCH_TARGET_PT, MIN_TOUCH_TARGET_PT).err())
        .collect()
}

#[test]
fn desktop_zero_mock_empty_boot_settings_and_locale() {
    let guard = IsolatedStateGuard::acquire();
    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);

    // 1. Desktop shell mounts cleanly with zero fake/mock tracks and actionable CTAs.
    app.wait_for("id:desktop-shell").unwrap();
    app.wait_for("id:desktop-sidebar").unwrap();
    app.wait_for("id:player-bar").unwrap();
    app.wait_for("还没有音乐").unwrap();
    app.wait_for("添加音乐文件夹").unwrap();
    app.wait_for("安装插件").unwrap();
    app.wait_for("id:player-bar >> text:未在播放").unwrap();
    assert!(!app.screen().enabled("id:desktop-play-pause-btn").unwrap());
    assert!(
        !app.screen()
            .enabled("id:desktop-now-playing-trigger")
            .unwrap()
    );

    // Standalone `nav-plugins` has been unified into the Desktop Settings window.
    assert!(
        !app.screen().matches("id:nav-plugins").unwrap(),
        "standalone `nav-plugins` must be absent from desktop sidebar"
    );

    // Confirm zero leftover mock/demo strings are displayed on boot.
    for forbidden in [
        "Harbor Lights",
        "Local & Demo",
        "午夜霓虹漫游",
        "霓虹港湾",
        "内置试听",
        "早上好",
        "MyGo Music",
    ] {
        assert!(
            !app.screen().shows(forbidden),
            "unexpected mock/demo text `{forbidden}` visible on clean boot"
        );
    }

    // 2. Clicking `nav-settings` opens the native Desktop Settings child window.
    assert!(
        app.window_state("settings").unwrap().is_none(),
        "settings window should start closed"
    );
    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-sidebar").unwrap();
    app.wait_for("id:settings-search-input").unwrap();
    app.wait_for("id:settings-detail-pane").unwrap();
    assert!(
        app.window_state("settings").unwrap().is_some(),
        "clicking nav-settings must open the native `settings` child window"
    );

    // Verify all 6 unified Settings sections exist inside the Settings sidebar.
    for section_id in [
        "id:settings-nav-general",
        "id:settings-nav-plugins",
        "id:settings-nav-playback",
        "id:settings-nav-cache",
        "id:settings-nav-experiments",
        "id:settings-nav-about",
    ] {
        app.wait_for(section_id).unwrap();
    }

    // Theme toggles in General: Light -> Dark -> System.
    app.press("role:button[浅色]").unwrap();
    assert!(app.screen().selected("role:button[浅色]").unwrap());
    app.press("role:button[深色]").unwrap();
    assert!(app.screen().selected("role:button[深色]").unwrap());
    app.press("role:button[跟随系统]").unwrap();
    assert!(app.screen().selected("role:button[跟随系统]").unwrap());

    // Live locale switch: zh-CN -> en -> verify About brand is strictly `NSH Music`.
    app.press("role:button[English]").unwrap();
    app.wait_for("id:settings-nav-general >> text:General")
        .unwrap();
    app.wait_for("id:settings-nav-plugins >> text:Plugins")
        .unwrap();
    app.wait_for("id:nav-home >> text:Discover").unwrap();

    // Filter Settings via live search input inside the Settings child window.
    app.type_text("id:settings-search-input", "Fog").unwrap();
    app.wait_for("Ambient Fog Backdrop").unwrap();
    app.clear("id:settings-search-input").unwrap();

    // Verify About section strictly displays `NSH Music`.
    app.press("id:settings-nav-about").unwrap();
    app.wait_for("id:settings-detail-pane >> text:NSH Music")
        .unwrap();
    assert!(
        !app.screen().shows("MyGo Music"),
        "About pane must never show `MyGo Music`"
    );

    // Switch back to General & zh-CN.
    app.press("id:settings-nav-general").unwrap();
    app.press("role:button[简体中文]").unwrap();
    app.wait_for("id:nav-home >> text:发现").unwrap();

    // Close the Settings child window and confirm `mod+,` re-opens it cleanly.
    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();
    assert!(app.window_state("settings").unwrap().is_none());

    app.press_key("mod+,").unwrap();
    app.wait_for("id:settings-sidebar").unwrap();
    assert!(
        app.window_state("settings").unwrap().is_some(),
        "`mod+,` shortcut must open the Desktop Settings child window"
    );
    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();
}

#[test]
fn desktop_local_wav_scan_playback_and_capability_gated_now_playing() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("wav-scan");
    write_fixture_local_wavs(&music_dir);

    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-shell").unwrap();
    app.wait_for("还没有音乐").unwrap();

    // 1. Pick local music folder via Home CTA -> lofty scans real WAVs + sidecar LRC.
    app.on_open_dialog(vec![music_dir]).unwrap();
    app.press("role:button[添加音乐文件夹]").unwrap();

    app.wait_for("id:desktop-main-viewport >> text:Acoustic Sunrise")
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Evening Breeze")
        .unwrap();

    // 2. Play real scanned WAV track -> player-bar updates.
    app.press("id:desktop-main-viewport >> text:Acoustic Sunrise >> nth=0")
        .unwrap();
    app.wait_for("id:player-bar >> text:Acoustic Sunrise")
        .unwrap();

    // Next track advances to second local WAV.
    app.press("id:desktop-next-btn").unwrap();
    app.wait_for("id:player-bar >> text:Evening Breeze")
        .unwrap();

    // Prev track returns to first local WAV (which has sidecar LRC lyrics).
    app.press("id:desktop-prev-btn").unwrap();
    app.wait_for("id:player-bar >> text:Acoustic Sunrise")
        .unwrap();

    // 3. Open Now Playing overlay -> verify capability-gated tabs on Local source.
    app.press("id:desktop-now-playing-trigger").unwrap();
    app.wait_for("id:now-playing-host").unwrap();
    app.wait_for("id:now-playing-overlay").unwrap();
    app.wait_for("id:now-playing-overlay >> text:Acoustic Sunrise")
        .unwrap();

    // Local source does NOT support `comments` or podcast episodes: those tabs must be hidden!
    assert!(
        !app.screen()
            .matches("id:now-playing-overlay >> label:评论")
            .unwrap(),
        "Comments tab must be hidden on Local source"
    );
    assert!(
        !app.screen()
            .matches("id:now-playing-overlay >> label:节目详情")
            .unwrap(),
        "Podcast tab must be hidden for non-episode local track"
    );

    // Lyrics & Queue tabs remain available and switch cleanly.
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> label:歌词")
            .unwrap()
    );
    app.wait_for("id:now-playing-overlay >> text:Sunlight over warm strings")
        .unwrap();

    app.press("id:now-playing-overlay >> label:队列").unwrap();
    app.wait_for("id:now-playing-overlay >> text:/即将播放/")
        .unwrap();

    app.press("id:now-playing-overlay >> label:歌词").unwrap();
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> label:歌词")
            .unwrap()
    );

    // Switch Now Playing modes cleanly: Cover -> Vinyl -> Cassette -> Cover.
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> label:封面")
            .unwrap()
    );
    app.press("id:now-playing-overlay >> label:黑胶唱机")
        .unwrap();
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> label:黑胶唱机")
            .unwrap()
    );
    app.press("id:now-playing-overlay >> label:磁带机").unwrap();
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> label:磁带机")
            .unwrap()
    );
    app.press("id:now-playing-overlay >> label:封面").unwrap();
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> label:封面")
            .unwrap()
    );

    // Dismiss Now Playing via Escape and confirm unmount.
    app.press_key("escape").unwrap();
    app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
        .unwrap();
}

#[test]
fn desktop_modal_layout_regression_and_staged_plugin_install() {
    let mut guard = IsolatedStateGuard::acquire();
    let plugin_dir = guard.make_temp_dir("fixture-plugin");
    write_fixture_js_plugin(&plugin_dir);

    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-shell").unwrap();
    assert!(!app.screen().matches("id:nav-plugins").unwrap());

    // 1. Open Desktop Settings window -> Plugins section and verify import toolbar buttons.
    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-nav-plugins").unwrap();
    app.press("id:settings-nav-plugins").unwrap();
    app.wait_for("id:plugins-btn-github").unwrap();
    app.wait_for("id:plugins-btn-folder").unwrap();
    app.wait_for("id:plugins-btn-zip").unwrap();
    app.wait_for("id:plugins-btn-open-dir").unwrap();

    // 2. Open ActiveModal::InstallPlugin inside Settings window and assert non-0px bounds.
    app.press("id:plugins-btn-github").unwrap();
    app.wait_for("id:install-plugin-input").unwrap();
    app.wait_for("id:install-plugin-submit").unwrap();
    app.wait_for("id:install-plugin-pick-folder").unwrap();
    app.wait_for("id:install-plugin-pick-zip").unwrap();

    for id in [
        "install-plugin-input",
        "install-plugin-submit",
        "install-plugin-pick-folder",
        "install-plugin-pick-zip",
    ] {
        check_min_bounds(&app, id, 80.0, 28.0).unwrap_or_else(|e| {
            panic!("InstallPlugin modal layout regression: {e}");
        });
    }

    // 3. Stage the temporary local JS plugin directory -> ConfirmPluginInstall modal opens.
    app.type_text("id:install-plugin-input", &plugin_dir.to_string_lossy())
        .unwrap();
    app.press("id:install-plugin-submit").unwrap();
    app.wait_for("id:confirm-plugin-install-btn").unwrap();
    app.wait_for("Fixture Wave Music").unwrap();
    app.wait_for("api.fixture.invalid").unwrap();

    // Assert ConfirmPluginInstall primary CTA has healthy non-0px bounds.
    check_min_bounds(&app, "confirm-plugin-install-btn", 80.0, 28.0).unwrap_or_else(|e| {
        panic!("ConfirmPluginInstall modal layout regression: {e}");
    });

    // 4. Confirm installation -> plugin appears in Settings Plugins list, then close Settings.
    app.press("id:confirm-plugin-install-btn").unwrap();
    app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:settings-detail-pane >> text:Fixture Wave Music")
        .unwrap();
    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();

    // Switch active source to the newly installed plugin and verify its home feed & custom nav load.
    app.press("id:desktop-source-switcher").unwrap();
    app.wait_for("切换音乐源").unwrap();
    app.wait_for("Fixture Wave Music").unwrap();
    app.press("role:button[/Fixture Wave Music/]").unwrap();
    app.wait_for("Signal Drift").unwrap();
    app.wait_for("id:desktop-sidebar >> role:button[Favorites]")
        .unwrap();

    // 5. Regression (#116): Back/Forward across Browse + custom plugin nav highlights <= 1 item.
    let assert_single_selection = |app: &Headless,
                                   expected_browse: bool,
                                   expected_fav: bool,
                                   expected_home: bool,
                                   step: &str| {
        let browse_sel = app.screen().selected("id:nav-browse").unwrap();
        let fav_sel = app
            .screen()
            .selected("id:desktop-sidebar >> role:button[Favorites]")
            .unwrap();
        let home_sel = app.screen().selected("id:nav-home").unwrap();
        let total = usize::from(browse_sel) + usize::from(fav_sel) + usize::from(home_sel);
        assert!(
            total <= 1,
            "[{step}] multiple nav items highlighted simultaneously (browse={browse_sel}, fav={fav_sel}, home={home_sel})"
        );
        assert_eq!(
            browse_sel, expected_browse,
            "[{step}] nav-browse active mismatch"
        );
        assert_eq!(fav_sel, expected_fav, "[{step}] Favorites active mismatch");
        assert_eq!(home_sel, expected_home, "[{step}] nav-home active mismatch");
    };

    app.press("id:nav-browse").unwrap();
    assert_single_selection(&app, true, false, false, "click Browse");

    app.press("id:desktop-sidebar >> role:button[Favorites]")
        .unwrap();
    assert_single_selection(&app, false, true, false, "click custom Favorites");

    app.press("id:nav-home").unwrap();
    assert_single_selection(&app, false, false, true, "click Home");

    // Back -> Favorites (nav-browse MUST NOT be selected!).
    app.press("id:desktop-back-btn").unwrap();
    assert_single_selection(&app, false, true, false, "Back -> Favorites");

    // Back -> Browse (nav-browse IS selected, Favorites is NOT!).
    app.press("id:desktop-back-btn").unwrap();
    assert_single_selection(&app, true, false, false, "Back -> Browse");

    // Forward -> Favorites (still strictly single selection).
    app.press("id:desktop-forward-btn").unwrap();
    assert_single_selection(&app, false, true, false, "Forward -> Favorites");

    // 6. Regression (#116 + #115): Floating search suggestions cause 0px shift on sidebar nav,
    // and Search page renders results cleanly without an inline suggestion pill wall.
    let nav_home_y_before = node_origin_y(&app, "nav-home").unwrap();
    let nav_browse_y_before = node_origin_y(&app, "nav-browse").unwrap();

    app.type_text("id:desktop-search-input", "Signal").unwrap();
    app.wait_for("id:desktop-search-suggestions").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();

    let nav_home_y_after = node_origin_y(&app, "nav-home").unwrap();
    let nav_browse_y_after = node_origin_y(&app, "nav-browse").unwrap();
    assert!(
        (nav_home_y_after - nav_home_y_before).abs() < 0.5,
        "sidebar `nav-home` shifted vertically when suggestions opened ({nav_home_y_before} -> {nav_home_y_after})"
    );
    assert!(
        (nav_browse_y_after - nav_browse_y_before).abs() < 0.5,
        "sidebar `nav-browse` shifted vertically when suggestions opened ({nav_browse_y_before} -> {nav_browse_y_after})"
    );

    // Selecting a suggestion closes the floating popover and opens clean Desktop Search results.
    app.press("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:search-page-input").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Signal Drift")
        .unwrap();
    assert!(
        !app.screen()
            .matches("id:desktop-main-viewport >> text:搜索建议")
            .unwrap(),
        "Desktop Search page should not render an inline suggestion pill wall above results"
    );
}

#[test]
fn pad_pins_navigation_only_when_the_content_still_fits() {
    let guard = IsolatedStateGuard::acquire();
    let mut app = guard.start_viewport_with_env(
        1024.0,
        768.0,
        Os::Android,
        Idiom::Pad,
        Edges::default(),
        Points(0.0),
        true,
    );
    app.wait_for("id:pad-icon-rail").unwrap();
    assert_eq!(node_bounds(&app, "pad-navigation").unwrap().2, 72.0);
    for id in ["id:pad-search-btn", "id:pad-settings-btn"] {
        assert!(
            !app.screen().matches(id).unwrap(),
            "duplicate shortcut {id}"
        );
    }
    assert!(!app.screen().enabled("id:pad-play-pause-btn").unwrap());
    app.press("id:pad-rail-drawer-btn").unwrap();
    app.wait_for("id:pad-sidebar").unwrap();
    assert_eq!(node_bounds(&app, "pad-navigation").unwrap().2, 220.0);
    app.press("id:pad-sidebar >> text:资料库").unwrap();
    app.wait_for("还没有歌单").unwrap();
    assert!(app.screen().matches("id:pad-sidebar").unwrap());

    // Keep the tablet layout even in a short split window, but use an overlay.
    app.set_viewport(Size::new(Points(760.0), Points(540.0)))
        .unwrap();
    app.wait_for("id:pad-icon-rail").unwrap();
    app.press("id:pad-rail-drawer-btn").unwrap();
    app.wait_for("id:pad-drawer").unwrap();
    app.back().unwrap();
    app.wait_for_gone("id:pad-drawer", GONE_TIMEOUT).unwrap();
    app.set_viewport(Size::new(Points(1024.0), Points(768.0)))
        .unwrap();
    app.wait_for("id:pad-sidebar").unwrap();
    app.press("id:pad-close-navigation").unwrap();
    app.wait_for("id:pad-icon-rail").unwrap();
}

#[test]
fn desktop_search_shortcut_survives_sidebar_and_layout_changes() {
    let guard = IsolatedStateGuard::acquire();
    let mut app = guard.start_viewport_with_env(
        1120.0,
        760.0,
        Os::Linux,
        Idiom::Desktop,
        Edges::default(),
        Points(0.0),
        true,
    );
    app.wait_for("id:desktop-sidebar-toggle").unwrap();
    app.press("id:desktop-sidebar-toggle").unwrap();
    app.press_key("mod+k").unwrap();
    app.wait_for("id:search-page-input").unwrap();
    app.wait_for("在「本地音乐」中搜索").unwrap();
    app.press_key("mod+[").unwrap();
    app.wait_for("还没有音乐").unwrap();

    for (width, shell) in [(800.0, "id:pad-icon-rail"), (390.0, "id:shell-phone")] {
        app.set_viewport(Size::new(Points(width), Points(700.0)))
            .unwrap();
        app.wait_for(shell).unwrap();
        app.press_key("mod+f").unwrap();
        app.wait_for("id:search-page-input").unwrap();
        check_min_bounds(&app, "search-page-input", 44.0, 44.0).unwrap();
        app.type_text("id:search-page-input", "abc").unwrap();
        app.wait_for("id:search-page-clear").unwrap();
        check_min_bounds(&app, "search-page-clear", 44.0, 44.0).unwrap();
        app.press("id:search-page-clear").unwrap();
        app.press_key("mod+[").unwrap();
        app.wait_for("还没有音乐").unwrap();
    }
}

#[test]
fn pad_landscape_and_portrait_adaptive_flows() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("pad-wav");
    write_fixture_local_wavs(&music_dir);

    let mut app = guard.start_viewport(1024.0, 768.0, Os::Ios, Idiom::Pad);

    // 1. Pad Landscape (1024x768): left icon rail + floating player dock + zero-mock boot.
    app.wait_for("id:shell-pad-landscape").unwrap();
    app.wait_for("id:pad-icon-rail").unwrap();
    app.wait_for("id:pad-player-dock").unwrap();
    app.wait_for("还没有音乐").unwrap();

    // Standalone `pad-nav-plugins` is removed (unified inside Settings split view).
    assert!(
        !app.screen().matches("id:pad-nav-plugins").unwrap(),
        "standalone `pad-nav-plugins` must be absent on Pad"
    );

    // Capability-gated nav items: Local supports Browse (albums/local), but NOT Radio/Podcasts.
    app.wait_for("id:pad-nav-browse").unwrap();
    for hidden_id in ["id:pad-nav-radio", "id:pad-nav-podcasts"] {
        assert!(
            !app.screen().matches(hidden_id).unwrap(),
            "{hidden_id} should be hidden when active source is Local"
        );
    }

    // Touch target sanity (>= 44pt) across all visible Pad Landscape shell controls.
    let mut touch_violations = check_min_touch_targets(
        &app,
        &[
            "pad-rail-drawer-btn",
            "pad-nav-home",
            "pad-nav-browse",
            "pad-nav-library",
            "pad-nav-search",
            "pad-nav-settings",
            "pad-source-switcher",
            "pad-play-pause-btn",
            "pad-now-playing-trigger",
            "pad-prev-btn",
            "pad-next-btn",
            "pad-queue-btn",
        ],
    );

    // Scan local WAVs via Home CTA, play a track, and inspect Now Playing on Pad Landscape.
    app.on_open_dialog(vec![music_dir]).unwrap();
    app.press("role:button[添加音乐文件夹]").unwrap();
    app.wait_for("id:pad-main-viewport >> text:Acoustic Sunrise")
        .unwrap();
    app.press("id:pad-main-viewport >> text:Acoustic Sunrise >> nth=0")
        .unwrap();
    app.wait_for("id:pad-player-dock >> text:Acoustic Sunrise")
        .unwrap();

    // Navigate Pad destinations & verify iPadOS 2-column split Settings with unified Plugins.
    app.press("id:pad-nav-library").unwrap();
    app.wait_for("新建歌单").unwrap();
    app.press("id:pad-nav-settings").unwrap();
    app.wait_for("id:pad-settings-split").unwrap();
    for section_id in [
        "settings-nav-general",
        "settings-nav-plugins",
        "settings-nav-playback",
        "settings-nav-cache",
        "settings-nav-experiments",
        "settings-nav-about",
    ] {
        app.wait_for(&format!("id:{section_id}")).unwrap();
    }
    touch_violations.extend(check_min_touch_targets(
        &app,
        &[
            "settings-nav-general",
            "settings-nav-plugins",
            "settings-nav-playback",
            "settings-nav-cache",
            "settings-nav-experiments",
            "settings-nav-about",
        ],
    ));

    app.press("id:settings-nav-plugins").unwrap();
    app.wait_for("id:plugins-btn-github").unwrap();

    app.press("id:pad-back-btn").unwrap();
    app.wait_for("新建歌单").unwrap();
    app.press("id:pad-forward-btn").unwrap();
    app.wait_for("id:pad-settings-split").unwrap();
    assert!(
        !app.screen().matches("id:pad-player-dock").unwrap(),
        "`pad-player-dock` must hide on Settings routes"
    );

    // Return to Library music route -> floating player dock reappears cleanly.
    app.press("id:pad-nav-library").unwrap();
    app.wait_for("id:pad-player-dock").unwrap();

    // Open & close Now Playing overlay on Pad Landscape.
    app.press("id:pad-now-playing-trigger").unwrap();
    app.wait_for("id:now-playing-overlay").unwrap();
    app.press("id:now-playing-overlay >> label:黑胶唱机")
        .unwrap();
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> label:黑胶唱机")
            .unwrap()
    );
    app.press("id:now-playing-overlay >> label:收起播放页")
        .unwrap();
    app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
        .unwrap();

    // 2. Rotate to Pad Portrait (768x1024): switches to portrait shell + drawer button.
    app.set_viewport(Size::new(Points(768.0), Points(1024.0)))
        .unwrap();
    app.wait_for("id:shell-pad-portrait").unwrap();
    app.wait_for("id:pad-portrait-drawer-btn").unwrap();
    touch_violations.extend(check_min_touch_targets(
        &app,
        &[
            "pad-portrait-drawer-btn",
            "pad-source-switcher",
            "pad-search-btn",
            "pad-settings-btn",
            "pad-now-playing-trigger",
        ],
    ));

    assert!(
        touch_violations.is_empty(),
        "Pad touch target violations:\n{}",
        touch_violations.join("\n")
    );
}

#[test]
fn phone_flows_back_press_sheet_dismiss_and_touch_targets() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("phone-wav");
    write_fixture_local_wavs(&music_dir);

    let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);

    // 1. Phone shell boots cleanly in zero-mock empty state without duplicate top gear, header, or back arrow.
    app.wait_for("id:shell-phone").unwrap();
    app.wait_for("id:phone-header").unwrap();
    app.wait_for("id:phone-refresh-btn").unwrap();
    app.wait_for("id:phone-tab-bar").unwrap();
    app.wait_for("还没有音乐").unwrap();
    assert!(
        !app.screen().matches("id:phone-settings-btn").unwrap(),
        "duplicate top settings gear `phone-settings-btn` must be absent on Phone"
    );
    assert!(
        !app.screen().matches("id:phone-back-btn").unwrap(),
        "`phone-back-btn` must stay hidden on Phone root tabs"
    );
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> text:发现")
            .unwrap(),
        0,
        "Phone Home body must not render a duplicate `发现` heading"
    );
    assert_eq!(
        app.screen().count("text:本地音乐").unwrap(),
        1,
        "Phone Home must render strictly one `本地音乐` source switcher"
    );

    // >= 44pt touch target sanity across always-visible Phone shell controls.
    let mut touch_violations = check_min_touch_targets(
        &app,
        &[
            "phone-source-switcher",
            "phone-refresh-btn",
            "phone-search-btn",
            "tab-home",
            "tab-browse",
            "tab-library",
            "tab-settings",
        ],
    );

    // 2. Root tab switching uses `switch_tab`: NEVER shows `phone-back-btn` and keeps `phone-tab-bar`.
    for tab in [
        "id:tab-browse",
        "id:tab-library",
        "id:tab-settings",
        "id:tab-home",
    ] {
        app.press(tab).unwrap();
        app.wait_for("id:phone-tab-bar").unwrap();
        assert!(
            !app.screen().matches("id:phone-back-btn").unwrap(),
            "root tab {tab} must not display `phone-back-btn`"
        );
    }

    // 3. Phone Settings 2-level native hierarchy: Level-1 grouped list -> Level-2 detail page.
    app.press("id:tab-settings").unwrap();
    app.wait_for("id:phone-settings-list").unwrap();
    let phone_settings_rows = [
        "phone-settings-plugins",
        "phone-settings-general",
        "phone-settings-playback",
        "phone-settings-cache",
        "phone-settings-experiments",
        "phone-settings-about",
    ];
    for row_id in phone_settings_rows {
        app.wait_for(&format!("id:{row_id}")).unwrap();
    }
    touch_violations.extend(check_min_touch_targets(&app, &phone_settings_rows));

    // Drill down into Plugins (`Route::SettingsDetail(SettingsSection::Plugins)`).
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:phone-settings-detail").unwrap();
    app.wait_for("id:phone-back-btn").unwrap();
    app.wait_for("id:phone-plugins-install-btn").unwrap();
    assert!(
        !app.screen().matches("id:phone-tab-bar").unwrap(),
        "`phone-tab-bar` must be hidden on Level-2 pushed routes"
    );
    assert!(
        !app.screen().matches("id:plugins-btn-open-dir").unwrap(),
        "desktop-only `Open Plugins Folder` button must be hidden on Phone"
    );
    touch_violations.extend(check_min_touch_targets(
        &app,
        &["phone-back-btn", "phone-plugins-install-btn"],
    ));

    // Tap `<` Back -> returns cleanly to Level-1 `phone-settings-list` with `phone-tab-bar` restored.
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:phone-settings-list").unwrap();
    app.wait_for("id:phone-tab-bar").unwrap();
    assert!(
        !app.screen().matches("id:phone-back-btn").unwrap(),
        "`phone-back-btn` must hide again on Level-1 `phone-settings-list`"
    );

    // Return to Home tab for Source Switcher, WAV scan, and Now Playing verification.
    app.press("id:tab-home").unwrap();
    app.wait_for("id:phone-source-switcher").unwrap();

    // 4. Open Source Switcher bottom sheet and dismiss cleanly via Phone back-press.
    app.press("id:phone-source-switcher").unwrap();
    app.wait_for("切换音乐源").unwrap();
    app.back().unwrap();
    app.wait_for_gone("切换音乐源", GONE_TIMEOUT).unwrap();

    // 5. Scan local WAV folder, play a track -> floating mini-player dock appears.
    app.on_open_dialog(vec![music_dir]).unwrap();
    app.press("role:button[添加音乐文件夹]").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Acoustic Sunrise")
        .unwrap();
    app.press("id:phone-main-viewport >> text:Acoustic Sunrise >> nth=0")
        .unwrap();
    app.wait_for("id:phone-mini-player-dock").unwrap();
    app.wait_for("id:phone-mini-player >> text:Acoustic Sunrise")
        .unwrap();

    assert_eq!(node_bounds(&app, "phone-mini-player-dock").unwrap().3, 58.0);
    let (like_x, _, like_w, like_h) = node_bounds(&app, "track-row-like").unwrap();
    let (more_x, _, more_w, more_h) = node_bounds(&app, "track-more-btn").unwrap();
    assert!(like_w >= 44.0 && like_h >= 44.0 && more_w >= 44.0 && more_h >= 44.0);
    assert!(like_x + like_w <= more_x, "row actions must not overlap");
    assert_eq!(node_bounds(&app, "track-row").unwrap().3, 58.0);

    // Check >= 44pt touch targets on mini-player controls too.
    touch_violations.extend(check_min_touch_targets(
        &app,
        &["phone-mini-player", "phone-next-btn"],
    ));

    // 6. Verify mobile mini-player hides on Settings / Plugins routes and returns on music tabs.
    app.press("id:tab-settings").unwrap();
    app.wait_for("id:phone-settings-list").unwrap();
    app.wait_for_gone("id:phone-mini-player-dock", GONE_TIMEOUT)
        .unwrap();
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:phone-settings-detail").unwrap();
    assert!(
        !app.screen().matches("id:phone-mini-player-dock").unwrap(),
        "`phone-mini-player-dock` must remain hidden on SettingsDetail(Plugins)"
    );
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:phone-settings-list").unwrap();
    app.press("id:tab-home").unwrap();
    app.wait_for("id:phone-mini-player-dock").unwrap();

    // 7. Open Now Playing sheet from mini-player, verify capability gating & modes, dismiss via back().
    app.press("id:phone-mini-player").unwrap();
    app.wait_for("id:now-playing-overlay").unwrap();
    assert!(
        !app.screen()
            .matches("id:now-playing-overlay >> label:评论")
            .unwrap(),
        "Comments must be hidden on Local source in Phone Now Playing"
    );

    app.press("id:now-playing-overlay >> label:黑胶唱机")
        .unwrap();
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> label:黑胶唱机")
            .unwrap()
    );
    app.press("id:now-playing-overlay >> label:磁带机").unwrap();
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> label:磁带机")
            .unwrap()
    );
    app.press("id:now-playing-overlay >> label:歌词").unwrap();
    app.wait_for("id:now-playing-overlay >> text:Sunlight over warm strings")
        .unwrap();

    app.back().unwrap();
    app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
        .unwrap();

    // 7. System `back()` pops pushed Level-2 screen (Search -> Home).
    app.press("id:phone-search-btn").unwrap();
    app.wait_for("id:phone-back-btn").unwrap();
    assert!(!app.screen().matches("id:phone-tab-bar").unwrap());
    app.back().unwrap();
    app.wait_for("id:phone-tab-bar").unwrap();
    assert!(!app.screen().matches("id:phone-back-btn").unwrap());

    assert!(
        touch_violations.is_empty(),
        "Phone touch target violations:\n{}",
        touch_violations.join("\n")
    );
}

#[test]
fn phone_single_header_and_web_sign_in_refresh() {
    let mut guard = IsolatedStateGuard::acquire();
    let plugin_dir = guard.make_temp_dir("phone-auth-plugin");
    write_fixture_phone_auth_plugin(&plugin_dir);

    let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
    app.wait_for("id:shell-phone").unwrap();
    app.wait_for("id:phone-header").unwrap();
    app.wait_for("id:phone-source-switcher").unwrap();
    app.wait_for("id:phone-refresh-btn").unwrap();
    app.wait_for("id:phone-search-btn").unwrap();

    // 1. Phone Home single header & single source switcher (zero duplicates).
    assert_eq!(
        app.screen().count("id:phone-header >> text:发现").unwrap(),
        1
    );
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> text:发现")
            .unwrap(),
        0,
        "Phone Home must not duplicate `发现` heading inside the scrollable body"
    );
    assert_eq!(
        app.screen().count("text:本地音乐").unwrap(),
        1,
        "Phone Home must render strictly one `本地音乐` source switcher"
    );

    let mut touch_violations = check_min_touch_targets(
        &app,
        &[
            "phone-source-switcher",
            "phone-refresh-btn",
            "phone-search-btn",
        ],
    );

    // 2. Phone Browse root tab: `phone-refresh-btn` >= 44pt and zero duplicate `浏览` body heading.
    app.press("id:tab-browse").unwrap();
    app.wait_for("id:phone-refresh-btn").unwrap();
    assert_eq!(
        app.screen().count("id:phone-header >> text:浏览").unwrap(),
        1
    );
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> text:浏览")
            .unwrap(),
        0,
        "Phone Browse must not duplicate `浏览` heading inside the page body"
    );
    touch_violations.extend(check_min_touch_targets(&app, &["phone-refresh-btn"]));

    // 3. Install fixture plugin with custom navigation, stations, shows, and WebSignIn auth.
    app.press("id:tab-settings").unwrap();
    app.wait_for("id:phone-settings-plugins").unwrap();
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:phone-plugins-install-btn").unwrap();
    app.press("id:phone-plugins-install-btn").unwrap();
    app.wait_for("id:install-plugin-pick-folder").unwrap();

    app.on_open_dialog(vec![plugin_dir]).unwrap();
    app.press("id:install-plugin-pick-folder").unwrap();
    app.wait_for("确认安装插件").unwrap();
    app.press("role:button[确认]").unwrap();
    app.wait_for_gone("确认安装插件", GONE_TIMEOUT).unwrap();
    app.wait_for("Fixture Phone Auth").unwrap();

    // 4. End-to-end WebSignIn auto-close + immediate account update + refresh_sources error preservation.
    // Allow the Phone bottom sheet close animation to finish before tapping the plugin card underneath.
    std::thread::sleep(Duration::from_millis(350));
    app.press("role:button[登录]").unwrap();
    app.wait_for("id:web-sign-in-cookie-input").unwrap();
    app.wait_for("id:web-sign-in-submit-btn").unwrap();
    app.wait_for("SAPISID").unwrap();
    app.wait_for("__Secure-3PSID").unwrap();

    app.type_text(
        "id:web-sign-in-cookie-input",
        "SAPISID=aaa; __Secure-3PSID=bbb",
    )
    .unwrap();
    app.press("id:web-sign-in-submit-btn").unwrap();
    app.wait_for_gone("id:web-sign-in-submit-btn", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("已登录：Verified Listener").unwrap();

    // Re-enter Plugins (triggers `store.refresh_sources()` whose plugin `account()` throws):
    // cached signed-in account must remain intact and never regress to unsigned state.
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:phone-settings-plugins").unwrap();
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:phone-settings-detail").unwrap();
    std::thread::sleep(Duration::from_millis(250));
    app.wait_for("已登录：Verified Listener").unwrap();

    // 5. Switch Phone active source to `Fixture Phone Auth` and verify single nav strip on Browse.
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:tab-home").unwrap();
    app.press("id:tab-home").unwrap();
    app.wait_for("id:phone-source-switcher").unwrap();
    app.press("id:phone-source-switcher").unwrap();
    app.wait_for("切换音乐源").unwrap();
    app.press("Fixture Phone Auth").unwrap();
    app.wait_for_gone("切换音乐源", GONE_TIMEOUT).unwrap();
    app.wait_for("id:phone-main-viewport >> text:Harbor Echo")
        .unwrap();

    // On Phone Home: strictly 1 source switcher, zero duplicate heading, zero shell nav strip.
    assert_eq!(
        app.screen().count("text:Fixture Phone Auth").unwrap(),
        1,
        "Phone Home must show strictly one `Fixture Phone Auth` source switcher"
    );
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> text:发现")
            .unwrap(),
        0
    );
    assert_eq!(
        app.screen().count("text:Favorites").unwrap(),
        0,
        "Removed `phone_source_nav_strip` must not render `Favorites` on Phone Home"
    );

    // On Phone Browse: strictly a single horizontal pill bar (Radio, Podcasts, Favorites) with zero duplicates.
    app.press("id:tab-browse").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Favorites")
        .unwrap();
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> text:浏览")
            .unwrap(),
        0
    );
    assert_eq!(
        app.screen().count("text:Favorites").unwrap(),
        1,
        "Phone Browse must show strictly one `Favorites` pill (no duplicate shell strip + page pills)"
    );
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> text:电台")
            .unwrap(),
        1,
        "Phone Browse should prepend capability-gated `电台` pill once"
    );
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> text:播客")
            .unwrap(),
        1,
        "Phone Browse should prepend capability-gated `播客` pill once"
    );
    touch_violations.extend(check_min_touch_targets(&app, &["phone-refresh-btn"]));

    // Level-2 Favorites / Radio / Podcasts routes show single header + refresh button >= 44pt.
    app.press("id:phone-main-viewport >> text:Favorites")
        .unwrap();
    app.wait_for("id:phone-back-btn").unwrap();
    app.wait_for("id:phone-refresh-btn").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Favorite Waves")
        .unwrap();
    touch_violations.extend(check_min_touch_targets(
        &app,
        &["phone-back-btn", "phone-refresh-btn"],
    ));
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:phone-main-viewport >> text:电台").unwrap();

    app.press("id:phone-main-viewport >> text:电台").unwrap();
    app.wait_for("id:phone-header >> text:电台").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Synth FM")
        .unwrap();
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> role:header[电台]")
            .unwrap(),
        0,
        "Phone Radio page must not duplicate `电台` H1 heading in body"
    );
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> role:button[刷新]")
            .unwrap(),
        0,
        "Phone Radio page must not render a duplicate body Refresh button"
    );
    touch_violations.extend(check_min_touch_targets(&app, &["phone-refresh-btn"]));
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:phone-main-viewport >> text:播客").unwrap();

    app.press("id:phone-main-viewport >> text:播客").unwrap();
    app.wait_for("id:phone-header >> text:播客").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Sound Lab")
        .unwrap();
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> role:header[播客]")
            .unwrap(),
        0,
        "Phone Podcasts page must not duplicate `播客` H1 heading in body"
    );
    assert_eq!(
        app.screen()
            .count("id:phone-main-viewport >> role:button[刷新]")
            .unwrap(),
        0,
        "Phone Podcasts page must not render a duplicate body Refresh button"
    );
    touch_violations.extend(check_min_touch_targets(&app, &["phone-refresh-btn"]));

    assert!(
        touch_violations.is_empty(),
        "Phone single-header touch target violations:\n{}",
        touch_violations.join("\n")
    );
}

#[test]
fn phone_browse_tab_cache_and_idempotent_switch() {
    let mut guard = IsolatedStateGuard::acquire();
    let plugin_dir = guard.make_temp_dir("phone-browse-cache-plugin");
    write_fixture_phone_auth_plugin(&plugin_dir);

    let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
    app.wait_for("id:shell-phone").unwrap();
    app.wait_for("id:phone-tab-bar").unwrap();

    // 1. Empty local library: Home -> Browse -> repeated Browse -> Library -> Browse hits cache
    //    so `phone-refresh-btn` remains enabled (`browse_loading == false`) without skeleton flicker.
    app.press("id:tab-browse").unwrap();
    app.wait_for("id:phone-refresh-btn").unwrap();
    assert!(
        app.screen().enabled("id:phone-refresh-btn").unwrap(),
        "Home -> Browse must hit hydrated cache with browse_loading == false"
    );

    // Repeated switch_tab onto active Browse must be a no-op with browse_loading == false.
    app.press("id:tab-browse").unwrap();
    app.press("id:tab-browse").unwrap();
    assert!(
        app.screen().enabled("id:phone-refresh-btn").unwrap(),
        "repeated tap on active Browse tab must keep browse_loading == false"
    );

    // Home -> Browse -> Library -> Browse cache hit.
    app.press("id:tab-library").unwrap();
    app.wait_for("新建歌单").unwrap();
    app.press("id:tab-browse").unwrap();
    app.wait_for("id:phone-refresh-btn").unwrap();
    assert!(
        app.screen().enabled("id:phone-refresh-btn").unwrap(),
        "Browse -> Library -> Browse must hit cache with browse_loading == false"
    );

    // 2. Populated plugin source: install fixture plugin, switch source, and verify cached
    //    Home -> Browse -> Library -> Browse and repeated sub-pill navigation stay instant.
    app.press("id:tab-settings").unwrap();
    app.wait_for("id:phone-settings-plugins").unwrap();
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:phone-plugins-install-btn").unwrap();
    app.press("id:phone-plugins-install-btn").unwrap();
    app.wait_for("id:install-plugin-pick-folder").unwrap();

    app.on_open_dialog(vec![plugin_dir]).unwrap();
    app.press("id:install-plugin-pick-folder").unwrap();
    app.wait_for("确认安装插件").unwrap();
    app.press("role:button[确认]").unwrap();
    app.wait_for_gone("确认安装插件", GONE_TIMEOUT).unwrap();
    app.wait_for("Fixture Phone Auth").unwrap();

    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:tab-home").unwrap();
    app.press("id:tab-home").unwrap();
    app.wait_for("id:phone-source-switcher").unwrap();
    app.press("id:phone-source-switcher").unwrap();
    app.wait_for("切换音乐源").unwrap();
    app.press("Fixture Phone Auth").unwrap();
    app.wait_for_gone("切换音乐源", GONE_TIMEOUT).unwrap();
    app.wait_for("id:phone-main-viewport >> text:Harbor Echo")
        .unwrap();

    // Home -> Browse uses cached root browse data immediately (`Harbor Echo` visible, not loading).
    app.press("id:tab-browse").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Harbor Echo")
        .unwrap();
    assert!(
        app.screen().enabled("id:phone-refresh-btn").unwrap(),
        "plugin Home -> Browse must hit browse_cache with browse_loading == false"
    );

    // Repeated tap on Browse tab keeps content intact and browse_loading == false.
    app.press("id:tab-browse").unwrap();
    assert!(
        app.screen().enabled("id:phone-refresh-btn").unwrap(),
        "repeated Browse tap on plugin source must keep browse_loading == false"
    );
    assert!(
        app.screen()
            .matches("id:phone-main-viewport >> text:Harbor Echo")
            .unwrap()
    );

    // Browse -> Library -> Browse hits cache immediately.
    app.press("id:tab-library").unwrap();
    app.wait_for("id:phone-header >> text:资料库").unwrap();
    app.press("id:tab-browse").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Harbor Echo")
        .unwrap();
    assert!(
        app.screen().enabled("id:phone-refresh-btn").unwrap(),
        "plugin Browse -> Library -> Browse must hit browse_cache with browse_loading == false"
    );
}

#[test]
fn desktop_linux_closing_settings_keeps_main_alive_and_closing_main_quits() {
    let guard = IsolatedStateGuard::acquire();
    let mut app = guard.start_viewport(1280.0, 800.0, Os::Linux, Idiom::Desktop);

    app.wait_for("id:desktop-shell").unwrap();
    assert!(
        app.window_state("main").unwrap().is_some(),
        "primary desktop window `main` must open on launch"
    );
    assert!(!app.quit(), "app must not quit on launch");

    // Opening and closing the Settings child window must leave `main` open and running.
    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-sidebar").unwrap();
    assert!(
        app.window_state("settings").unwrap().is_some(),
        "settings window should open"
    );

    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();
    assert!(
        !app.quit(),
        "closing settings child window must not quit the app"
    );
    assert!(
        app.window_state("main").unwrap().is_some(),
        "primary desktop window `main` must remain open after closing settings"
    );
    assert!(
        app.window_state("settings").unwrap().is_none(),
        "settings window state must be None after closing"
    );
    assert!(
        app.screen().matches("id:desktop-shell").unwrap(),
        "desktop shell must stay rendered after closing settings"
    );

    // Re-opening settings after close must continue working cleanly.
    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-sidebar").unwrap();

    // Closing `main` quits the app (including any open child window) under Linux/OHOS QuitMode::Platform.
    app.press_window_close("main").unwrap();
    assert!(
        app.quit(),
        "closing primary `main` window must quit under Linux QuitMode::Platform"
    );
}

fn write_fixture_virtual_cli_plugin(dir: &Path) {
    fs::write(
        dir.join("plugin.json"),
        r#"{
            "id": "fixture-virtual-cli",
            "name": "Fixture Virtual CLI",
            "version": "1.0.0",
            "author": "Verifier Suite",
            "description": "Fixture plugin exercising mobile virtualization switch and PATH fallback",
            "main": "index.js",
            "permissions": {
                "process": ["yt-dlp"]
            }
        }"#,
    )
    .expect("write fixture virtual cli plugin.json");

    fs::write(
        dir.join("index.js"),
        r#"
const TRACK = {
    id: "vc-1",
    name: "Virtual Shim Song",
    artists: [{ id: "ar-vc", name: "Shim Runner" }],
    album: { id: "al-vc", name: "Virtual Tests" },
    duration: 180000
};

export async function home() {
    const proc = host.spawn("yt-dlp", ["--version"], {
        env: { PATH: "/nonexistent-nsh-test-path" }
    });
    const code = await proc.wait();
    if (code !== 0) {
        throw new Error(`yt-dlp exited with ${code}`);
    }
    return {
        title: "Virtual CLI Home",
        sections: [
            {
                title: "Virtual Picks",
                tracks: [TRACK]
            }
        ]
    };
}
"#,
    )
    .expect("write fixture virtual cli index.js");
}

#[test]
fn phone_source_switcher_and_reactive_plugin_card_status() {
    let mut guard = IsolatedStateGuard::acquire();
    let plugin_dir = guard.make_temp_dir("phone-source-switcher-plugin");
    write_fixture_phone_auth_plugin(&plugin_dir);

    let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
    app.wait_for("id:shell-phone").unwrap();
    app.wait_for("id:phone-source-switcher").unwrap();

    // 1. Open Phone source switcher on clean boot -> press `source-switcher-item-local`.
    app.press("id:phone-source-switcher").unwrap();
    app.wait_for("id:source-switcher-item-local").unwrap();
    check_min_bounds(
        &app,
        "source-switcher-item-local",
        200.0,
        MIN_TOUCH_TARGET_PT,
    )
    .expect("source-switcher-item-local touch bounds");
    app.press("id:source-switcher-item-local").unwrap();
    app.wait_for_gone("id:source-switcher-item-local", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:phone-source-switcher >> text:本地音乐")
        .unwrap();
    app.wait_for("还没有音乐").unwrap();

    // 2. Install fixture plugin via Settings -> Plugins.
    app.press("id:tab-settings").unwrap();
    app.wait_for("id:phone-settings-plugins").unwrap();
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:phone-plugins-install-btn").unwrap();
    app.press("id:phone-plugins-install-btn").unwrap();
    app.wait_for("id:install-plugin-pick-folder").unwrap();

    app.on_open_dialog(vec![plugin_dir]).unwrap();
    app.press("id:install-plugin-pick-folder").unwrap();
    app.wait_for("id:confirm-plugin-install-btn").unwrap();
    app.press("id:confirm-plugin-install-btn").unwrap();
    app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("Fixture Phone Auth").unwrap();

    // Allow the Phone bottom sheet close transition to settle before tapping the plugin card.
    std::thread::sleep(Duration::from_millis(300));

    // 3. Regression (#305): tapping `切换音乐源` on plugin_card immediately reacts to active source change.
    app.wait_for("id:phone-settings-detail >> role:button[切换音乐源]")
        .unwrap();
    app.press("id:phone-settings-detail >> role:button[切换音乐源]")
        .unwrap();
    app.wait_for_gone(
        "id:phone-settings-detail >> role:button[切换音乐源]",
        GONE_TIMEOUT,
    )
    .unwrap();
    app.wait_for("id:phone-settings-detail >> text:已启用")
        .unwrap();

    // 4. Return to Home -> switch back to `local` via `source-switcher-item-local`, then back to plugin.
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:tab-home").unwrap();
    app.press("id:tab-home").unwrap();
    app.wait_for("id:phone-source-switcher >> text:Fixture Phone Auth")
        .unwrap();
    app.wait_for("id:phone-main-viewport >> text:Harbor Echo")
        .unwrap();

    app.press("id:phone-source-switcher").unwrap();
    app.wait_for("id:source-switcher-item-local").unwrap();
    app.wait_for("id:source-switcher-item-fixture-phone-auth")
        .unwrap();
    app.press("id:source-switcher-item-local").unwrap();
    app.wait_for_gone("id:source-switcher-item-local", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:phone-source-switcher >> text:本地音乐")
        .unwrap();
    app.wait_for("还没有音乐").unwrap();

    // Re-open switcher and select the installed plugin by its stable test_id.
    std::thread::sleep(Duration::from_millis(300));
    app.press("id:phone-source-switcher").unwrap();
    app.wait_for("id:source-switcher-item-fixture-phone-auth")
        .unwrap();
    app.press("id:source-switcher-item-fixture-phone-auth")
        .unwrap();
    app.wait_for_gone("id:source-switcher-item-fixture-phone-auth", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:phone-source-switcher >> text:Fixture Phone Auth")
        .unwrap();
    app.wait_for("id:phone-main-viewport >> text:Harbor Echo")
        .unwrap();
}

#[test]
fn phone_mobile_virtual_compat_toggle_and_plugin_runtime_error_banner() {
    let mut guard = IsolatedStateGuard::acquire();
    let plugin_dir = guard.make_temp_dir("phone-virtual-cli-plugin");
    write_fixture_virtual_cli_plugin(&plugin_dir);

    let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
    app.wait_for("id:shell-phone").unwrap();

    // 1. Navigate to Settings -> Plugins and verify the Mobile Virtualization Compatibility switch defaults ON.
    app.press("id:tab-settings").unwrap();
    app.wait_for("id:phone-settings-plugins").unwrap();
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:plugins-mobile-virtual-compat-switch")
        .unwrap();
    app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
        .unwrap();
    check_min_bounds(
        &app,
        "plugins-mobile-virtual-compat-switch",
        44.0,
        MIN_TOUCH_TARGET_PT,
    )
    .expect("mobile virtual compat switch touch bounds");

    // 2. Install the yt-dlp fixture plugin; with virtualization ON it displays `移动端虚拟化兼容`.
    app.press("id:phone-plugins-install-btn").unwrap();
    app.wait_for("id:install-plugin-pick-folder").unwrap();
    app.on_open_dialog(vec![plugin_dir]).unwrap();
    app.press("id:install-plugin-pick-folder").unwrap();
    app.wait_for("id:confirm-plugin-install-btn").unwrap();
    app.wait_for("移动端虚拟化兼容").unwrap();
    app.press("id:confirm-plugin-install-btn").unwrap();
    app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("Fixture Virtual CLI").unwrap();
    app.wait_for("id:phone-settings-detail >> text:移动端虚拟化兼容")
        .unwrap();
    assert!(
        !app.screen()
            .matches("id:plugin-runtime-error-fixture-virtual-cli")
            .unwrap(),
        "no runtime error banner should be shown while mobile virtualization is enabled"
    );

    // Activate plugin from Settings -> Plugins while virtualization is ON -> virtual shim succeeds on Home.
    std::thread::sleep(Duration::from_millis(300));
    app.press("id:phone-settings-detail >> role:button[切换音乐源]")
        .unwrap();
    app.wait_for_gone(
        "id:phone-settings-detail >> role:button[切换音乐源]",
        GONE_TIMEOUT,
    )
    .unwrap();
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:tab-home").unwrap();
    app.press("id:tab-home").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Virtual Shim Song")
        .unwrap();

    // 3. Return to Plugins, toggle Mobile Virtualization Compatibility OFF -> persists to settings.json
    //    and updates compatibility badge to `需要桌面外部程序`.
    app.press("id:tab-settings").unwrap();
    app.wait_for("id:phone-settings-plugins").unwrap();
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
        .unwrap();
    app.press("id:plugins-mobile-virtual-compat-switch")
        .unwrap();
    app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已停用")
        .unwrap();
    app.wait_for("id:phone-settings-detail >> text:需要桌面外部程序")
        .unwrap();

    let raw_settings = fs::read_to_string(guard.settings_path())
        .expect("settings.json should be persisted after toggling mobile_virtual_compat");
    assert!(
        raw_settings.contains("\"mobileVirtualCompat\": false"),
        "persisted settings.json must contain mobileVirtualCompat=false, got:\n{raw_settings}"
    );
    assert!(
        !AppSettings::load_from(guard.settings_path())
            .expect("reload settings.json")
            .mobile_virtual_compat,
        "reloaded AppSettings.mobile_virtual_compat must be false"
    );

    // 4. Refresh Home while virtualization is OFF -> plugin invokes real PATH spawn (missing yt-dlp in
    //    `/nonexistent-nsh-test-path`), fails, and surfaces `plugin-runtime-error-fixture-virtual-cli`.
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:tab-home").unwrap();
    app.press("id:tab-home").unwrap();
    app.wait_for("id:phone-refresh-btn").unwrap();
    app.press("id:phone-refresh-btn").unwrap();
    std::thread::sleep(Duration::from_millis(500));

    app.press("id:tab-settings").unwrap();
    app.wait_for("id:phone-settings-plugins").unwrap();
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:plugin-runtime-error-fixture-virtual-cli")
        .unwrap();
    app.wait_for("id:plugin-runtime-error-fixture-virtual-cli >> text:命令调用失败")
        .unwrap();

    // 5. Toggle Mobile Virtualization Compatibility back ON -> error banner clears & settings persist true.
    app.press("id:plugins-mobile-virtual-compat-switch")
        .unwrap();
    app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
        .unwrap();
    app.wait_for_gone("id:plugin-runtime-error-fixture-virtual-cli", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:phone-settings-detail >> text:移动端虚拟化兼容")
        .unwrap();
    assert!(
        AppSettings::load_from(guard.settings_path())
            .expect("reload settings.json")
            .mobile_virtual_compat,
        "reloaded AppSettings.mobile_virtual_compat must be true after re-enabling"
    );
}

#[test]
fn phone_now_playing_more_tab_and_song_more_sheet() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("phone-np-more-wav");
    write_fixture_local_wavs(&music_dir);

    let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
    app.wait_for("id:shell-phone").unwrap();
    app.wait_for("还没有音乐").unwrap();

    // 1. Scan local WAV folder and start playback so multiple tracks are in the queue.
    app.on_open_dialog(vec![music_dir]).unwrap();
    app.press("role:button[添加音乐文件夹]").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Acoustic Sunrise")
        .unwrap();
    app.press("id:phone-main-viewport >> text:Acoustic Sunrise >> nth=0")
        .unwrap();
    app.wait_for("id:phone-mini-player-dock").unwrap();
    app.wait_for("id:phone-mini-player >> text:Acoustic Sunrise")
        .unwrap();

    // 2. Open Now Playing overlay on Phone.
    app.press("id:phone-mini-player").unwrap();
    app.wait_for("id:now-playing-overlay").unwrap();
    app.wait_for("id:np-phone-tab-cover").unwrap();
    app.wait_for("id:np-phone-tab-more").unwrap();

    // 3. Switch to `更多` (`np-phone-tab-more`) -> Queue & Wall subtabs + queue tracks render cleanly.
    app.press("id:np-phone-tab-more").unwrap();
    app.wait_for("id:np-more-tab-queue").unwrap();
    app.wait_for("id:np-more-tab-wall").unwrap();
    app.wait_for("id:now-playing-overlay >> text:Evening Breeze")
        .unwrap();

    // 4. Switch to virtualized Cover Wall (`np-more-tab-wall`) -> queue cover tiles render cleanly.
    app.press("id:np-more-tab-wall").unwrap();
    app.wait_for("id:now-playing-overlay >> role:button[Evening Breeze]")
        .unwrap();
    app.wait_for("id:now-playing-overlay >> role:button[Acoustic Sunrise] >> nth=1")
        .unwrap();
    assert!(
        app.screen()
            .selected("id:now-playing-overlay >> role:button[Acoustic Sunrise] >> nth=1")
            .unwrap(),
        "currently playing track tile must be selected in Cover Wall"
    );

    // 5. Return to Cover (`np-phone-tab-cover`) and tap lazy `···` (`np-song-more-btn`) ->
    //    bottom sheet song menu opens cleanly with expected actions.
    app.press("id:np-phone-tab-cover").unwrap();
    app.wait_for("id:np-song-more-btn").unwrap();
    check_min_bounds(
        &app,
        "np-song-more-btn",
        MIN_TOUCH_TARGET_PT,
        MIN_TOUCH_TARGET_PT,
    )
    .expect("np-song-more-btn touch bounds");
    app.press("id:np-song-more-btn").unwrap();
    app.wait_for("下一首播放").unwrap();
    app.wait_for("添加到队列").unwrap();
    app.wait_for("复制歌名").unwrap();
}

fn write_fixture_paged_lyrics_plugin(dir: &Path, wav_path: &Path) {
    fs::write(
        dir.join("plugin.json"),
        r#"{
            "id": "fixture-paged",
            "name": "Fixture Paged Music",
            "version": "1.0.0",
            "author": "Verifier Suite",
            "description": "Local JS fixture plugin for pagination and structured lyrics tests",
            "main": "index.js",
            "permissions": {}
        }"#,
    )
    .expect("write fixture paged plugin.json");

    let wav_escaped = wav_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let js = format!(
        r#"
const WAV_PATH = "{wav_escaped}";

const TRACK_A = {{
    id: "pg-1",
    name: "Paged Alpha",
    artists: [{{ id: "ar-1", name: "Synth Unit" }}],
    album: {{ id: "al-1", name: "Alpha Disc" }},
    duration: 15000
}};

const TRACK_B = {{
    id: "pg-2",
    name: "Silent Beta",
    artists: [{{ id: "ar-1", name: "Synth Unit" }}],
    album: {{ id: "al-1", name: "Alpha Disc" }},
    duration: 15000
}};

const SEARCH_T1 = {{
    id: "sr-1",
    name: "Search Page One Track",
    artists: [{{ id: "ar-s", name: "Query Band" }}],
    album: {{ id: "al-s", name: "Query Vol 1" }},
    duration: 15000
}};

const SEARCH_T2 = {{
    id: "sr-2",
    name: "Search Page Two Track",
    artists: [{{ id: "ar-s", name: "Query Band" }}],
    album: {{ id: "al-s", name: "Query Vol 2" }},
    duration: 15000
}};

const LIKED_T1 = {{
    id: "lk-1",
    name: "Liked Page One Track",
    artists: [{{ id: "ar-l", name: "Heart Band" }}],
    album: {{ id: "al-l", name: "Heart Vol 1" }},
    duration: 15000
}};

const LIKED_T2 = {{
    id: "lk-2",
    name: "Liked Page Two Track",
    artists: [{{ id: "ar-l", name: "Heart Band" }}],
    album: {{ id: "al-l", name: "Heart Vol 2" }},
    duration: 15000
}};

export async function home() {{
    return {{
        title: "Paged Home",
        sections: [
            {{
                title: "Featured Tracks",
                tracks: [TRACK_A, TRACK_B]
            }}
        ]
    }};
}}

export async function search(arg) {{
    const offset = (arg && arg.offset) || 0;
    if (offset === 0) {{
        return {{ tracks: [SEARCH_T1], more: true }};
    }}
    return {{ tracks: [SEARCH_T1, SEARCH_T2], more: false }};
}}

export async function liked(arg) {{
    const offset = (arg && arg.offset) || 0;
    if (offset === 0) {{
        return {{ tracks: [LIKED_T1], more: true }};
    }}
    return {{ tracks: [LIKED_T1, LIKED_T2], more: false }};
}}

export async function savedAlbums(arg) {{
    const offset = (arg && arg.offset) || 0;
    if (offset === 0) {{
        return {{
            albums: [
                {{ id: "sa-1", name: "Saved Album One", artists: [{{ id: "ar-a", name: "Disc Artist" }}] }}
            ],
            more: true
        }};
    }}
    return {{
        albums: [
            {{ id: "sa-1", name: "Saved Album One", artists: [{{ id: "ar-a", name: "Disc Artist" }}] }},
            {{ id: "sa-2", name: "Saved Album Two", artists: [{{ id: "ar-a", name: "Disc Artist" }}] }}
        ],
        more: false
    }};
}}

export async function shows() {{
    return [
        {{ id: "sh-pg", name: "Paged Podcast Show", publisher: "Audio Lab", episodeCount: 2 }}
    ];
}}

export async function show(arg) {{
    const offset = (arg && arg.offset) || 0;
    const baseShow = {{ id: "sh-pg", name: "Paged Podcast Show", publisher: "Audio Lab", episodeCount: 2 }};
    const ep1 = {{
        id: "ep-1",
        name: "Episode Page One",
        duration: 15000,
        episode: {{ showId: "sh-pg", showName: "Paged Podcast Show" }}
    }};
    const ep2 = {{
        id: "ep-2",
        name: "Episode Page Two",
        duration: 15000,
        episode: {{ showId: "sh-pg", showName: "Paged Podcast Show" }}
    }};
    if (offset === 0) {{
        return {{ show: baseShow, episodes: [ep1], more: true }};
    }}
    return {{ show: baseShow, episodes: [ep1, ep2], more: false }};
}}

export async function comments(arg) {{
    const trackId = (arg && arg.trackId) || "";
    const offset = (arg && arg.offset) || 0;
    if (trackId !== "pg-1") {{
        return {{ comments: [], total: 0, more: false }};
    }}
    const c1 = {{
        id: "cm-1",
        author: "Alice",
        text: "First Page Comment",
        likes: 12,
        time: 1730000000
    }};
    const c2 = {{
        id: "cm-2",
        author: "Bob",
        text: "Second Page Comment",
        likes: 7,
        time: 1730000100
    }};
    if (offset === 0) {{
        return {{ comments: [c1], total: 2, more: true }};
    }}
    return {{ comments: [c1, c2], total: 2, more: false }};
}}

export async function lyrics(arg) {{
    const id = (arg && arg.id) || "";
    if (id === "pg-1") {{
        return {{
            lrc: "",
            lines: [
                {{
                    start: 0,
                    end: 4000,
                    text: "Structured First Line",
                    translation: "结构化第一行",
                    words: [
                        {{ start: 0, end: 1500, text: "Structured " }},
                        {{ start: 1500, end: 2800, text: "First " }},
                        {{ start: 2800, end: 4000, text: "Line" }}
                    ]
                }},
                {{
                    start: 4500,
                    end: 9000,
                    text: "Structured Second Line",
                    translation: "结构化第二行",
                    words: []
                }}
            ]
        }};
    }}
    return {{ lrc: "", lines: [] }};
}}

export async function stream() {{
    return {{ url: WAV_PATH, type: "audio/wav" }};
}}
"#
    );
    fs::write(dir.join("index.js"), js).expect("write fixture paged index.js");
}

fn install_and_select_paged_plugin_on_pad(app: &mut Headless, plugin_dir: &Path) {
    app.wait_for("id:shell-pad-landscape").unwrap();
    app.press("id:pad-nav-settings").unwrap();
    app.wait_for("id:settings-nav-plugins").unwrap();
    app.press("id:settings-nav-plugins").unwrap();
    app.wait_for("id:plugins-btn-github").unwrap();
    app.press("id:plugins-btn-github").unwrap();
    app.wait_for("id:install-plugin-input").unwrap();
    app.type_text("id:install-plugin-input", &plugin_dir.to_string_lossy())
        .unwrap();
    app.press("id:install-plugin-submit").unwrap();
    app.wait_for("id:confirm-plugin-install-btn").unwrap();
    app.press("id:confirm-plugin-install-btn").unwrap();
    app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
        .unwrap();

    app.press("id:pad-source-switcher").unwrap();
    app.wait_for("id:source-switcher-item-fixture-paged")
        .unwrap();
    app.press("id:source-switcher-item-fixture-paged").unwrap();
    app.wait_for_gone("id:source-switcher-item-fixture-paged", GONE_TIMEOUT)
        .unwrap();
    app.press("id:pad-nav-home").unwrap();
    app.wait_for("id:pad-main-viewport >> text:Paged Alpha")
        .unwrap();
}

#[test]
fn pad_pagination_load_more_dedup_and_stop() {
    let mut guard = IsolatedStateGuard::acquire();
    let media_dir = guard.make_temp_dir("pad-paged-media");
    let wav_path = media_dir.join("fixture.wav");
    write_minimal_wav(&wav_path);
    let plugin_dir = guard.make_temp_dir("pad-paged-plugin");
    write_fixture_paged_lyrics_plugin(&plugin_dir, &wav_path);

    let mut app = guard.start_viewport(1024.0, 768.0, Os::Ios, Idiom::Pad);
    install_and_select_paged_plugin_on_pad(&mut app, &plugin_dir);

    // 1. Search pagination (`load_more_search`): auto-loads deduplicated page 2 and stops.
    app.press("id:pad-nav-search").unwrap();
    app.wait_for("id:search-page-input").unwrap();
    app.type_text("id:search-page-input", "query").unwrap();
    app.wait_for("id:pad-main-viewport >> text:Search Page One Track")
        .unwrap();
    app.wait_for("id:pad-main-viewport >> text:Search Page Two Track")
        .unwrap();
    app.wait_for_gone("id:search-load-more-btn", GONE_TIMEOUT)
        .unwrap();
    assert_eq!(
        app.screen()
            .count("id:pad-main-viewport >> text:Search Page One Track")
            .unwrap(),
        1,
        "overlapping search page-1 track ID must be deduplicated"
    );

    // 2. Saved Albums pagination (`load_more_saved_albums`).
    app.press("id:pad-nav-library").unwrap();
    app.wait_for("id:pad-main-viewport >> text:Saved Album One")
        .unwrap();
    app.wait_for("id:saved-albums-load-more-btn").unwrap();
    check_min_bounds(
        &app,
        "saved-albums-load-more-btn",
        MIN_TOUCH_TARGET_PT,
        MIN_TOUCH_TARGET_PT,
    )
    .expect("saved-albums-load-more-btn touch bounds");
    app.press("id:saved-albums-load-more-btn").unwrap();
    app.wait_for("id:pad-main-viewport >> text:Saved Album Two")
        .unwrap();
    app.wait_for_gone("id:saved-albums-load-more-btn", GONE_TIMEOUT)
        .unwrap();
    assert_eq!(
        app.screen()
            .count("id:pad-main-viewport >> text:Saved Album One")
            .unwrap(),
        1,
        "overlapping saved album ID must be deduplicated"
    );

    // 3. Liked tracks pagination (`load_more_liked`): auto-loads page 2 when near end.
    app.press("id:pad-main-viewport >> role:button[/我喜欢的音乐/]")
        .unwrap();
    app.wait_for("id:pad-main-viewport >> text:Liked Page One Track")
        .unwrap();
    app.wait_for("id:pad-main-viewport >> text:Liked Page Two Track")
        .unwrap();
    app.wait_for_gone("id:liked-load-more-btn", GONE_TIMEOUT)
        .unwrap();
    assert_eq!(
        app.screen()
            .count("id:pad-main-viewport >> text:Liked Page One Track")
            .unwrap(),
        1,
        "overlapping liked track ID must be deduplicated"
    );

    // 4. Podcast Show episodes pagination (`load_more_show_episodes`): auto-loads page 2.
    app.press("id:pad-nav-podcasts").unwrap();
    app.wait_for("id:pad-main-viewport >> text:Paged Podcast Show")
        .unwrap();
    app.press("id:pad-main-viewport >> text:Paged Podcast Show")
        .unwrap();
    app.wait_for("id:pad-main-viewport >> text:Episode Page One")
        .unwrap();
    app.wait_for("id:pad-main-viewport >> text:Episode Page Two")
        .unwrap();
    app.wait_for_gone("id:show-load-more-btn", GONE_TIMEOUT)
        .unwrap();
    assert_eq!(
        app.screen()
            .count("id:pad-main-viewport >> text:Episode Page One")
            .unwrap(),
        1,
        "overlapping episode ID must be deduplicated"
    );

    // 5. Now Playing comments pagination (`load_more_comments`): auto-loads page 2.
    app.press("id:pad-nav-home").unwrap();
    app.wait_for("id:pad-main-viewport >> text:Paged Alpha")
        .unwrap();
    app.press("id:pad-main-viewport >> text:Paged Alpha >> nth=0")
        .unwrap();
    app.wait_for("id:pad-player-dock >> text:Paged Alpha")
        .unwrap();
    app.press("id:pad-now-playing-trigger").unwrap();
    app.wait_for("id:now-playing-overlay").unwrap();
    app.press("id:now-playing-overlay >> label:评论").unwrap();
    app.wait_for("id:now-playing-overlay >> text:First Page Comment")
        .unwrap();
    app.wait_for("id:now-playing-overlay >> text:Second Page Comment")
        .unwrap();
    app.wait_for_gone("id:comments-load-more-btn", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:now-playing-overlay >> text:已加载全部评论")
        .unwrap();
    assert_eq!(
        app.screen()
            .count("id:now-playing-overlay >> text:First Page Comment")
            .unwrap(),
        1,
        "overlapping comment ID must be deduplicated"
    );
}

#[test]
fn pad_structured_lyrics_render_and_stale_clear_on_track_change() {
    let mut guard = IsolatedStateGuard::acquire();
    let media_dir = guard.make_temp_dir("pad-lyrics-media");
    let wav_path = media_dir.join("fixture.wav");
    write_minimal_wav(&wav_path);
    let plugin_dir = guard.make_temp_dir("pad-lyrics-plugin");
    write_fixture_paged_lyrics_plugin(&plugin_dir, &wav_path);

    let mut app = guard.start_viewport(1024.0, 768.0, Os::Ios, Idiom::Pad);
    install_and_select_paged_plugin_on_pad(&mut app, &plugin_dir);

    // 1. Play Track A (`pg-1`), which returns structured `Lyrics { lines, lrc: "" }`.
    app.press("id:pad-main-viewport >> text:Paged Alpha >> nth=0")
        .unwrap();
    app.wait_for("id:pad-player-dock >> text:Paged Alpha")
        .unwrap();
    app.press("id:pad-now-playing-trigger").unwrap();
    app.wait_for("id:now-playing-overlay").unwrap();
    app.press("id:now-playing-overlay >> label:歌词").unwrap();

    // Structured lines (with word timings and no raw LRC text) parse & render cleanly.
    app.wait_for("id:now-playing-overlay >> role:button[Structured First Line]")
        .unwrap();
    app.wait_for("id:now-playing-overlay >> text:Structured Second Line")
        .unwrap();

    // 2. Advance to Track B (`pg-2`, no lyrics) -> stale Track A lyrics clear immediately.
    app.press("id:now-playing-overlay >> label:下一曲").unwrap();
    app.wait_for("id:now-playing-overlay >> text:Silent Beta")
        .unwrap();
    app.wait_for_gone(
        "id:now-playing-overlay >> role:button[Structured First Line]",
        GONE_TIMEOUT,
    )
    .unwrap();
    app.wait_for_gone(
        "id:now-playing-overlay >> text:Structured Second Line",
        GONE_TIMEOUT,
    )
    .unwrap();
    app.wait_for("id:now-playing-overlay >> text:暂无歌词，静心聆听。")
        .unwrap();
}

#[test]
fn form_factor_parity_source_switcher_virtual_compat_and_now_playing() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("parity-wav");
    write_fixture_local_wavs(&music_dir);

    // 1. Desktop (1280x800): source switcher, Settings -> Plugins virtual compat switch,
    //    Now Playing open/tab switch/lazy song menu/close.
    {
        let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
        app.wait_for("id:desktop-shell").unwrap();

        app.press("id:desktop-source-switcher").unwrap();
        app.wait_for("id:source-switcher-item-local").unwrap();
        app.press("id:source-switcher-item-local").unwrap();
        app.wait_for_gone("id:source-switcher-item-local", GONE_TIMEOUT)
            .unwrap();

        app.press("id:nav-settings").unwrap();
        app.wait_for("id:settings-nav-plugins").unwrap();
        app.press("id:settings-nav-plugins").unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
            .unwrap();
        app.press("id:plugins-mobile-virtual-compat-switch")
            .unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已停用")
            .unwrap();
        app.press("id:plugins-mobile-virtual-compat-switch")
            .unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
            .unwrap();
        app.press_window_close("settings").unwrap();
        app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
            .unwrap();

        app.on_open_dialog(vec![music_dir.clone()]).unwrap();
        app.press("role:button[添加音乐文件夹]").unwrap();
        app.wait_for("id:desktop-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:desktop-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:player-bar >> text:Acoustic Sunrise")
            .unwrap();

        app.press("id:desktop-now-playing-trigger").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();
        app.wait_for("id:np-tab-lyrics").unwrap();
        app.wait_for("id:np-tab-queue").unwrap();
        app.press("id:np-tab-queue").unwrap();
        app.wait_for("id:now-playing-overlay >> text:Evening Breeze")
            .unwrap();
        app.press("id:np-tab-lyrics").unwrap();
        app.wait_for("id:now-playing-overlay >> text:Sunlight over warm strings")
            .unwrap();

        app.wait_for("id:np-song-more-btn").unwrap();
        app.press("id:np-song-more-btn").unwrap();
        app.wait_for("下一首播放").unwrap();
        app.press("复制歌名").unwrap();
        app.wait_for_gone("下一首播放", GONE_TIMEOUT).unwrap();

        app.press("id:np-dismiss-btn").unwrap();
        app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
            .unwrap();
    }

    // 2. Pad Landscape (1024x768) & Pad Portrait (768x1024): source switcher, Settings -> Plugins
    //    virtual compat switch, Now Playing open/close, lazy song menu, and >= 44pt touch bounds.
    {
        let mut app = guard.start_viewport(1024.0, 768.0, Os::Ios, Idiom::Pad);
        app.wait_for("id:shell-pad-landscape").unwrap();
        let mut touch_violations = Vec::new();

        app.press("id:pad-source-switcher").unwrap();
        app.wait_for("id:source-switcher-item-local").unwrap();
        touch_violations.extend(check_min_touch_targets(
            &app,
            &["source-switcher-item-local"],
        ));
        app.press("id:source-switcher-item-local").unwrap();
        app.wait_for_gone("id:source-switcher-item-local", GONE_TIMEOUT)
            .unwrap();

        app.press("id:pad-nav-settings").unwrap();
        app.wait_for("id:settings-nav-plugins").unwrap();
        app.press("id:settings-nav-plugins").unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
            .unwrap();
        touch_violations.extend(check_min_touch_targets(
            &app,
            &["plugins-mobile-virtual-compat-switch"],
        ));
        app.press("id:plugins-mobile-virtual-compat-switch")
            .unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已停用")
            .unwrap();
        app.press("id:plugins-mobile-virtual-compat-switch")
            .unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
            .unwrap();

        app.press("id:pad-nav-home").unwrap();
        app.wait_for("id:pad-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:pad-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:pad-player-dock >> text:Acoustic Sunrise")
            .unwrap();

        // Pad Landscape Now Playing + >= 44pt touch controls + lazy song menu.
        app.press("id:pad-now-playing-trigger").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();
        touch_violations.extend(check_min_touch_targets(
            &app,
            &[
                "np-dismiss-btn",
                "np-tab-lyrics",
                "np-tab-stage",
                "np-tab-queue",
                "np-tab-wall",
                "np-mode-cover",
                "np-mode-vinyl",
                "np-mode-cassette",
                "np-like-btn",
                "np-song-more-btn",
                "np-play-pause-btn",
            ],
        ));
        app.press("id:np-tab-queue").unwrap();
        app.wait_for("id:now-playing-overlay >> text:/即将播放/")
            .unwrap();
        app.press("id:np-tab-lyrics").unwrap();
        app.press("id:np-song-more-btn").unwrap();
        app.wait_for("下一首播放").unwrap();
        app.press("复制歌名").unwrap();
        app.wait_for_gone("下一首播放", GONE_TIMEOUT).unwrap();
        app.press("id:np-dismiss-btn").unwrap();
        app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
            .unwrap();

        // Rotate to Pad Portrait (768x1024).
        app.set_viewport(Size::new(Points(768.0), Points(1024.0)))
            .unwrap();
        app.wait_for("id:shell-pad-portrait").unwrap();

        app.press("id:pad-source-switcher").unwrap();
        app.wait_for("id:source-switcher-item-local").unwrap();
        app.press("id:source-switcher-item-local").unwrap();
        app.wait_for_gone("id:source-switcher-item-local", GONE_TIMEOUT)
            .unwrap();

        app.press("id:pad-settings-btn").unwrap();
        app.wait_for("id:settings-nav-plugins").unwrap();
        app.press("id:settings-nav-plugins").unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
            .unwrap();
        touch_violations.extend(check_min_touch_targets(
            &app,
            &["plugins-mobile-virtual-compat-switch"],
        ));
        assert!(
            !app.screen().matches("id:pad-player-dock").unwrap(),
            "`pad-player-dock` must hide on Pad Portrait Settings routes"
        );

        app.press("id:pad-back-btn").unwrap();
        app.wait_for("id:pad-now-playing-trigger").unwrap();
        app.press("id:pad-now-playing-trigger").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();
        touch_violations.extend(check_min_touch_targets(
            &app,
            &[
                "np-dismiss-btn",
                "np-tab-lyrics",
                "np-tab-queue",
                "np-mode-cover",
                "np-like-btn",
                "np-song-more-btn",
                "np-play-pause-btn",
            ],
        ));
        app.press("id:np-song-more-btn").unwrap();
        app.wait_for("下一首播放").unwrap();
        app.press("复制歌名").unwrap();
        app.wait_for_gone("下一首播放", GONE_TIMEOUT).unwrap();
        app.press("id:np-dismiss-btn").unwrap();
        app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
            .unwrap();

        assert!(
            touch_violations.is_empty(),
            "Pad parity touch target violations:\n{}",
            touch_violations.join("\n")
        );
    }

    // 3. Phone (390x844): source switcher, Settings -> Plugins virtual compat switch,
    //    and Now Playing open/lazy song menu/close.
    {
        let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
        app.wait_for("id:shell-phone").unwrap();
        let mut touch_violations = Vec::new();

        app.press("id:phone-source-switcher").unwrap();
        app.wait_for("id:source-switcher-item-local").unwrap();
        touch_violations.extend(check_min_touch_targets(
            &app,
            &["source-switcher-item-local"],
        ));
        app.press("id:source-switcher-item-local").unwrap();
        app.wait_for_gone("id:source-switcher-item-local", GONE_TIMEOUT)
            .unwrap();

        app.press("id:tab-settings").unwrap();
        app.wait_for("id:phone-settings-plugins").unwrap();
        app.press("id:phone-settings-plugins").unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
            .unwrap();
        touch_violations.extend(check_min_touch_targets(
            &app,
            &["plugins-mobile-virtual-compat-switch"],
        ));
        app.press("id:plugins-mobile-virtual-compat-switch")
            .unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已停用")
            .unwrap();
        app.press("id:plugins-mobile-virtual-compat-switch")
            .unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch >> text:已启用")
            .unwrap();

        app.press("id:phone-back-btn").unwrap();
        app.wait_for("id:tab-home").unwrap();
        app.press("id:tab-home").unwrap();
        app.wait_for("id:phone-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:phone-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:phone-mini-player-dock").unwrap();
        app.press("id:phone-mini-player").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();
        touch_violations.extend(check_min_touch_targets(
            &app,
            &["np-dismiss-btn", "np-like-btn", "np-song-more-btn"],
        ));
        app.press("id:np-song-more-btn").unwrap();
        app.wait_for("下一首播放").unwrap();
        app.press("复制歌名").unwrap();
        app.wait_for_gone("下一首播放", GONE_TIMEOUT).unwrap();
        app.press("id:np-dismiss-btn").unwrap();
        app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
            .unwrap();

        assert!(
            touch_violations.is_empty(),
            "Phone parity touch target violations:\n{}",
            touch_violations.join("\n")
        );
    }
}

fn encode_query_param(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'%' | b' ' | b'#' | b'&' | b'+' | b'?' | b'=' => {
                out.push_str(&format!("%{byte:02X}"));
            }
            _ => out.push(byte as char),
        }
    }
    out
}

#[test]
fn deep_link_install_plugin_closes_now_playing_and_stages_across_form_factors() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("deeplink-wav");
    write_fixture_local_wavs(&music_dir);
    let plugin_dir = guard.make_temp_dir("deeplink-plugin");
    write_fixture_js_plugin(&plugin_dir);

    let encoded_dir = encode_query_param(&plugin_dir.to_string_lossy());
    let hierarchical_url = format!("mygo-music://install-plugin?repo={encoded_dir}");
    let opaque_url = format!("mygo-music:install-plugin?repo={encoded_dir}");

    // 1. Desktop (1280x800): Now Playing open -> hierarchical & opaque deep links close Now Playing,
    //    open/focus Desktop Settings child window on Plugins, and open ConfirmPluginInstall cleanly.
    {
        let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
        app.wait_for("id:desktop-shell").unwrap();

        app.on_open_dialog(vec![music_dir.clone()]).unwrap();
        app.press("role:button[添加音乐文件夹]").unwrap();
        app.wait_for("id:desktop-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:desktop-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:player-bar >> text:Acoustic Sunrise")
            .unwrap();

        // Hierarchical deep link with Settings child window initially closed.
        assert!(
            app.window_state("settings").unwrap().is_none(),
            "Desktop settings window should start closed"
        );
        app.press("id:desktop-now-playing-trigger").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();

        app.open_with_url(&hierarchical_url).unwrap();
        app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
            .unwrap();
        app.wait_for("id:settings-sidebar").unwrap();
        app.wait_for("id:settings-nav-plugins").unwrap();
        assert!(
            app.window_state("settings").unwrap().is_some(),
            "Desktop deep link must open Settings child window"
        );
        app.wait_for("id:plugins-btn-github").unwrap();
        app.wait_for("id:plugins-mobile-virtual-compat-switch")
            .unwrap();
        app.wait_for("id:confirm-plugin-install-btn").unwrap();
        app.wait_for("Fixture Wave Music").unwrap();
        app.wait_for("api.fixture.invalid").unwrap();
        assert_eq!(
            app.screen().count("id:confirm-plugin-install-btn").unwrap(),
            1,
            "ConfirmPluginInstall modal must render once without main/settings duplication"
        );
        app.press("role:button[取消]").unwrap();
        app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
            .unwrap();

        // Opaque deep link while Settings child window is already open on General and Now Playing re-opens.
        app.press("id:settings-nav-general").unwrap();
        app.wait_for_gone("id:plugins-btn-github", GONE_TIMEOUT)
            .unwrap();
        app.press("id:desktop-now-playing-trigger").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();

        app.open_with_url(&opaque_url).unwrap();
        app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
            .unwrap();
        assert!(
            app.window_state("settings").unwrap().is_some(),
            "Desktop Settings child window must stay open on opaque deep link"
        );
        app.wait_for("id:plugins-btn-github").unwrap();
        app.wait_for("id:confirm-plugin-install-btn").unwrap();
        assert_eq!(
            app.screen().count("id:confirm-plugin-install-btn").unwrap(),
            1
        );
        app.press("role:button[取消]").unwrap();
        app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
            .unwrap();
        app.press_window_close("settings").unwrap();
        app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
            .unwrap();
    }

    // 2. Pad (1024x768): Now Playing open -> hierarchical & opaque deep links close Now Playing,
    //    navigate to Route::Settings (Plugins split section), and open ConfirmPluginInstall cleanly.
    {
        let mut app = guard.start_viewport(1024.0, 768.0, Os::Ios, Idiom::Pad);
        app.wait_for("id:shell-pad-landscape").unwrap();
        app.wait_for("id:pad-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:pad-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:pad-player-dock >> text:Acoustic Sunrise")
            .unwrap();

        for deep_link in [&hierarchical_url, &opaque_url] {
            app.press("id:pad-nav-home").unwrap();
            app.press("id:pad-now-playing-trigger").unwrap();
            app.wait_for("id:now-playing-overlay").unwrap();

            app.open_with_url(deep_link).unwrap();
            app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
                .unwrap();
            app.wait_for("id:pad-settings-split").unwrap();
            app.wait_for("id:settings-nav-plugins").unwrap();
            app.wait_for("id:plugins-btn-github").unwrap();
            app.wait_for("id:confirm-plugin-install-btn").unwrap();
            app.wait_for("Fixture Wave Music").unwrap();
            assert_eq!(
                app.screen().count("id:confirm-plugin-install-btn").unwrap(),
                1
            );
            app.press("role:button[取消]").unwrap();
            app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
                .unwrap();
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    // 3. Phone (390x844): Now Playing open -> hierarchical & opaque deep links close Now Playing,
    //    navigate to Route::SettingsDetail(Plugins), and open ConfirmPluginInstall cleanly.
    {
        let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
        app.wait_for("id:shell-phone").unwrap();
        app.wait_for("id:phone-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:phone-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:phone-mini-player-dock").unwrap();

        for deep_link in [&hierarchical_url, &opaque_url] {
            if !app.screen().matches("id:phone-mini-player").unwrap() {
                if app.screen().matches("id:phone-back-btn").unwrap() {
                    app.press("id:phone-back-btn").unwrap();
                    app.wait_for("id:tab-home").unwrap();
                }
                app.press("id:tab-home").unwrap();
                app.wait_for("id:phone-mini-player").unwrap();
            }
            app.press("id:phone-mini-player").unwrap();
            app.wait_for("id:now-playing-overlay").unwrap();

            app.open_with_url(deep_link).unwrap();
            app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
                .unwrap();
            app.wait_for("id:phone-settings-detail").unwrap();
            app.wait_for("id:phone-back-btn").unwrap();
            app.wait_for("id:phone-plugins-install-btn").unwrap();
            assert!(
                !app.screen().matches("id:phone-tab-bar").unwrap(),
                "Phone deep link must navigate to Level-2 SettingsDetail(Plugins) with tab bar hidden"
            );
            assert!(
                !app.screen().matches("id:phone-mini-player-dock").unwrap(),
                "Phone mini-player dock must hide on SettingsDetail(Plugins)"
            );
            app.wait_for("id:confirm-plugin-install-btn").unwrap();
            app.wait_for("Fixture Wave Music").unwrap();
            assert_eq!(
                app.screen().count("id:confirm-plugin-install-btn").unwrap(),
                1
            );
            app.press("role:button[取消]").unwrap();
            app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
                .unwrap();
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

#[test]
fn mobile_ime_and_four_edge_safe_area_avoidance() {
    let guard = IsolatedStateGuard::acquire();

    // (a) & (b) Portrait Phone (390x844, safe_area top=47, bottom=34):
    // Verify 4-edge safe-area clearance, modal IME lift, and Phone shell IME avoidance.
    {
        let portrait_insets = Edges {
            top: Points(47.0),
            right: Points(0.0),
            bottom: Points(34.0),
            left: Points(0.0),
        };
        let mut app = guard.start_viewport_with_env(
            390.0,
            844.0,
            Os::Android,
            Idiom::Phone,
            portrait_insets,
            Points(0.0),
            true,
        );
        app.wait_for("id:shell-phone").unwrap();
        app.wait_for("id:phone-header").unwrap();
        app.wait_for("id:phone-tab-bar").unwrap();

        // Top safe-area clearance: header interactive content starts below 47pt inset.
        let (_, header_y, _, header_h) = node_bounds(&app, "phone-header").unwrap();
        let (_, search_btn_y, _, _) = node_bounds(&app, "phone-search-btn").unwrap();
        assert!(
            header_y <= 0.5 && header_h >= 47.0 + 44.0 - 0.5,
            "phone-header must span top safe area + controls, got y={header_y:.1} h={header_h:.1}"
        );
        assert!(
            search_btn_y >= 47.0 - 0.5,
            "phone-header content must clear safe_area.top (47pt), got y={search_btn_y:.1}"
        );

        // Bottom safe-area clearance: tab bar items sit strictly above 34pt bottom inset.
        let (_, tab_bar_y, _, tab_bar_h) = node_bounds(&app, "phone-tab-bar").unwrap();
        let (_, tab_home_y, _, tab_home_h) = node_bounds(&app, "tab-home").unwrap();
        assert!(
            tab_bar_y + tab_bar_h <= 844.0 + 0.5 && tab_bar_h >= 34.0 + 44.0 - 0.5,
            "phone-tab-bar must include safe_area.bottom (34pt), got y={tab_bar_y:.1} h={tab_bar_h:.1}"
        );
        assert!(
            tab_home_y + tab_home_h <= 844.0 - 34.0 + 0.5,
            "tab-home must sit above safe_area.bottom (810pt), got bottom={:.1}",
            tab_home_y + tab_home_h
        );

        // (a) Modal IME avoidance: InstallPlugin sheet lifts input & submit 100% above 336pt IME.
        app.press("id:tab-settings").unwrap();
        app.wait_for("id:phone-settings-plugins").unwrap();
        app.press("id:phone-settings-plugins").unwrap();
        app.wait_for("id:phone-plugins-install-btn").unwrap();
        app.press("id:phone-plugins-install-btn").unwrap();
        app.wait_for("id:install-plugin-input").unwrap();
        app.wait_for("id:install-plugin-submit").unwrap();

        let (_, submit_y_closed, _, submit_h_closed) =
            node_bounds(&app, "install-plugin-submit").unwrap();
        let submit_bottom_closed = submit_y_closed + submit_h_closed;

        app.set_environment("showSoftKeyboard(336)", |env| {
            env.keyboard_height = Points(336.0);
        })
        .unwrap();

        let (_, input_y, _, input_h) = node_bounds(&app, "install-plugin-input").unwrap();
        let (_, submit_y, _, submit_h) = node_bounds(&app, "install-plugin-submit").unwrap();
        let ime_top = 844.0 - 336.0;
        assert!(
            input_y >= 47.0 - 0.5 && input_y + input_h <= ime_top + 0.5,
            "install-plugin-input must sit between safe_area.top (47pt) and IME top ({ime_top:.1}pt), got [{input_y:.1}, {:.1}]",
            input_y + input_h
        );
        assert!(
            submit_y + submit_h <= ime_top + 0.5,
            "install-plugin-submit must sit 100% above 336pt keyboard ({ime_top:.1}pt), got bottom={:.1}",
            submit_y + submit_h
        );
        assert!(
            submit_y + submit_h < submit_bottom_closed - 200.0,
            "install-plugin-submit should lift significantly above IME (closed={submit_bottom_closed:.1}, open={:.1})",
            submit_y + submit_h
        );

        // Dismiss InstallPlugin modal and hide keyboard.
        app.press("role:button[取消]").unwrap();
        app.wait_for_gone("id:install-plugin-input", GONE_TIMEOUT)
            .unwrap();
        app.set_environment("hideSoftKeyboard()", |env| {
            env.keyboard_height = Points(0.0);
        })
        .unwrap();

        // (b) Phone Shell IME avoidance:
        // Return to Route::Home -> raising IME hides `phone-tab-bar` and shrinks viewport above IME;
        // lowering IME restores `phone-tab-bar`.
        app.press("id:phone-back-btn").unwrap();
        app.wait_for("id:tab-home").unwrap();
        app.press("id:tab-home").unwrap();
        app.wait_for("id:phone-tab-bar").unwrap();

        app.set_environment("showSoftKeyboardOnHome(336)", |env| {
            env.keyboard_height = Points(336.0);
        })
        .unwrap();
        app.wait_for_gone("id:phone-tab-bar", GONE_TIMEOUT).unwrap();
        let (_, vp_y, _, vp_h) = node_bounds(&app, "phone-main-viewport").unwrap();
        assert!(
            vp_y + vp_h <= ime_top + 0.5,
            "phone-main-viewport must end at/above IME top ({ime_top:.1}pt), got bottom={:.1}",
            vp_y + vp_h
        );

        app.set_environment("hideSoftKeyboardOnHome()", |env| {
            env.keyboard_height = Points(0.0);
        })
        .unwrap();
        app.wait_for("id:phone-tab-bar").unwrap();

        // Open Route::Search -> raising IME keeps `phone-tab-bar` hidden and `search-page-input` above 508pt.
        app.press("id:phone-search-btn").unwrap();
        app.wait_for("id:search-page-input").unwrap();
        app.set_environment("showSoftKeyboardOnSearch(336)", |env| {
            env.keyboard_height = Points(336.0);
        })
        .unwrap();
        assert!(
            !app.screen().matches("id:phone-tab-bar").unwrap(),
            "phone-tab-bar must stay hidden while IME is up on Route::Search"
        );
        let (_, search_y, _, search_h) = node_bounds(&app, "search-page-input").unwrap();
        let (_, search_vp_y, _, search_vp_h) = node_bounds(&app, "phone-main-viewport").unwrap();
        assert!(
            search_y + search_h <= ime_top + 0.5,
            "search-page-input must sit above IME top ({ime_top:.1}pt), got bottom={:.1}",
            search_y + search_h
        );
        assert!(
            search_vp_y + search_vp_h <= ime_top + 0.5,
            "Route::Search phone-main-viewport must end above IME top ({ime_top:.1}pt), got bottom={:.1}",
            search_vp_y + search_vp_h
        );

        // Return to Route::Home and dismiss keyboard -> `phone-tab-bar` restores cleanly.
        app.press("id:phone-back-btn").unwrap();
        app.set_environment("hideSoftKeyboardAfterSearch()", |env| {
            env.keyboard_height = Points(0.0);
        })
        .unwrap();
        app.wait_for("id:phone-tab-bar").unwrap();
    }

    // (c) Landscape Mobile Phone (932x430 >= 900pt width on iOS & 853x393 on Android):
    // Must stay in `shell-phone` (NEVER `desktop-shell` or `shell-pad-*`) and respect left/right/bottom safe areas.
    for (os, width, height, left, right, bottom) in [
        (Os::Ios, 932.0_f32, 430.0_f32, 59.0_f32, 59.0_f32, 21.0_f32),
        (
            Os::Android,
            853.0_f32,
            393.0_f32,
            44.0_f32,
            44.0_f32,
            24.0_f32,
        ),
    ] {
        let landscape_insets = Edges {
            top: Points(0.0),
            right: Points(right),
            bottom: Points(bottom),
            left: Points(left),
        };
        let mut app = guard.start_viewport_with_env(
            width,
            height,
            os,
            Idiom::Phone,
            landscape_insets,
            Points(0.0),
            true,
        );
        app.wait_for("id:shell-phone").unwrap();
        assert!(
            !app.screen().matches("id:desktop-shell").unwrap(),
            "{os:?} landscape phone ({width}x{height}) must NOT mount desktop-shell"
        );
        assert!(
            !app.screen().matches("id:shell-pad-landscape").unwrap(),
            "{os:?} landscape phone ({width}x{height}) must NOT mount shell-pad-landscape"
        );

        // Header controls & bottom tab items must clear horizontal & bottom safe areas.
        let (search_btn_x, _, search_btn_w, _) = node_bounds(&app, "phone-search-btn").unwrap();
        assert!(
            search_btn_x + search_btn_w <= width - right + 0.5,
            "{os:?} landscape phone-search-btn must clear safe_area.right ({right}pt), got right={:.1}",
            search_btn_x + search_btn_w
        );
        let (tab_home_x, tab_home_y, _, tab_home_h) = node_bounds(&app, "tab-home").unwrap();
        let (tab_settings_x, _, tab_settings_w, _) = node_bounds(&app, "tab-settings").unwrap();
        assert!(
            tab_home_x >= left - 0.5,
            "{os:?} landscape tab-home must clear safe_area.left ({left}pt), got x={tab_home_x:.1}"
        );
        assert!(
            tab_settings_x + tab_settings_w <= width - right + 0.5,
            "{os:?} landscape tab-settings must clear safe_area.right ({right}pt), got right={:.1}",
            tab_settings_x + tab_settings_w
        );
        assert!(
            tab_home_y + tab_home_h <= height - bottom + 0.5,
            "{os:?} landscape tab-home must clear safe_area.bottom ({bottom}pt), got bottom={:.1}",
            tab_home_y + tab_home_h
        );

        // Secondary route (`Search`) header back button and `page_scroll` input must clear left/right safe areas.
        app.press("id:phone-search-btn").unwrap();
        app.wait_for("id:phone-back-btn").unwrap();
        app.wait_for("id:search-page-input").unwrap();

        let (back_x, _, _, _) = node_bounds(&app, "phone-back-btn").unwrap();
        let (search_x, _, search_w, _) = node_bounds(&app, "search-page-input").unwrap();
        assert!(
            back_x >= left - 0.5,
            "{os:?} landscape phone-back-btn must clear safe_area.left ({left}pt), got x={back_x:.1}"
        );
        assert!(
            search_x >= left - 0.5 && search_x + search_w <= width - right + 0.5,
            "{os:?} landscape search-page-input must clear safe_area left/right ({left}/{right}pt), got [{search_x:.1}, {:.1}]",
            search_x + search_w
        );
    }
}

#[test]
fn mobile_bottom_sheet_keyboard_avoidance_across_orientations_and_platforms() {
    let guard = IsolatedStateGuard::acquire();

    // 1. Compact hardware-keyboard accessory bar (kb=50pt while safe_area.bottom=34pt)
    //    must still trigger Phone sheet lift & avoidance above ime_top.
    {
        let insets = Edges {
            top: Points(47.0),
            right: Points(0.0),
            bottom: Points(34.0),
            left: Points(0.0),
        };
        let mut app = guard.start_viewport_with_env(
            390.0,
            844.0,
            Os::Ios,
            Idiom::Phone,
            insets,
            Points(0.0),
            true,
        );
        app.wait_for("id:tab-settings").unwrap();
        app.press("id:tab-settings").unwrap();
        app.wait_for("id:phone-settings-plugins").unwrap();
        app.press("id:phone-settings-plugins").unwrap();
        app.wait_for("id:phone-plugins-install-btn").unwrap();
        app.press("id:phone-plugins-install-btn").unwrap();
        app.wait_for("id:adaptive-modal-sheet").unwrap();
        app.wait_for("id:install-plugin-submit").unwrap();

        app.set_environment("compactAccessoryBar(50)", |env| {
            env.keyboard_height = Points(50.0);
        })
        .unwrap();

        let ime_top = 844.0 - 50.0;
        let (_, sheet_y, _, sheet_h) = node_bounds(&app, "adaptive-modal-sheet").unwrap();
        let (_, hdr_y, _, _) = node_bounds(&app, "adaptive-modal-header").unwrap();
        let (_, submit_y, _, submit_h) = node_bounds(&app, "install-plugin-submit").unwrap();
        assert!(
            hdr_y >= 47.0 - 0.5 && sheet_y + sheet_h <= ime_top + 0.5,
            "compact bar: sheet/header must sit within [47.0, {ime_top:.1}], got sheet=[{sheet_y:.1}, {:.1}], hdr_y={hdr_y:.1}",
            sheet_y + sheet_h
        );
        assert!(
            submit_y + submit_h <= ime_top + 0.5,
            "compact bar: submit must clear {ime_top:.1}pt, got {:.1}",
            submit_y + submit_h
        );
    }

    // 2. Landscape Phone (Android 853x393 & iOS 932x430) with full soft IME must
    //    cap sheet height to remaining viewport instead of pushing header off top (`y < 0`).
    for (os, width, height, left, right, bottom, kb) in [
        (Os::Android, 853.0_f32, 393.0_f32, 44.0, 44.0, 24.0, 225.0),
        (Os::Ios, 932.0_f32, 430.0_f32, 59.0, 59.0, 21.0, 232.0),
    ] {
        let insets = Edges {
            top: Points(0.0),
            right: Points(right),
            bottom: Points(bottom),
            left: Points(left),
        };
        let mut app = guard.start_viewport_with_env(
            width,
            height,
            os,
            Idiom::Phone,
            insets,
            Points(0.0),
            true,
        );
        app.wait_for("id:tab-settings").unwrap();
        app.press("id:tab-settings").unwrap();
        app.wait_for("id:phone-settings-plugins").unwrap();
        app.press("id:phone-settings-plugins").unwrap();
        app.wait_for("id:phone-plugins-install-btn").unwrap();
        app.press("id:phone-plugins-install-btn").unwrap();
        app.wait_for("id:adaptive-modal-sheet").unwrap();

        app.set_environment("landscapePhoneIme", |env| {
            env.keyboard_height = Points(kb);
        })
        .unwrap();

        let ime_top = height - kb;
        let (_, sheet_y, _, sheet_h) = node_bounds(&app, "adaptive-modal-sheet").unwrap();
        let (_, hdr_y, _, hdr_h) = node_bounds(&app, "adaptive-modal-header").unwrap();
        assert!(
            sheet_y >= -0.5 && sheet_y + sheet_h <= ime_top + 0.5,
            "{os:?} landscape ({width}x{height}) sheet must stay in [0.0, {ime_top:.1}], got [{sheet_y:.1}, {:.1}]",
            sheet_y + sheet_h
        );
        assert!(
            hdr_y >= -0.5 && hdr_y + hdr_h <= ime_top + 0.5,
            "{os:?} landscape ({width}x{height}) header must stay visible in [0.0, {ime_top:.1}], got [{hdr_y:.1}, {:.1}]",
            hdr_y + hdr_h
        );
    }

    // 3. HarmonyOS-profile Phone Portrait (412x888, top=38, bottom=28, kb=336pt)
    {
        let insets = Edges {
            top: Points(38.0),
            right: Points(0.0),
            bottom: Points(28.0),
            left: Points(0.0),
        };
        let mut app = guard.start_viewport_with_env(
            412.0,
            888.0,
            Os::Android,
            Idiom::Phone,
            insets,
            Points(0.0),
            true,
        );
        app.wait_for("id:tab-settings").unwrap();
        app.press("id:tab-settings").unwrap();
        app.wait_for("id:phone-settings-plugins").unwrap();
        app.press("id:phone-settings-plugins").unwrap();
        app.wait_for("id:phone-plugins-install-btn").unwrap();
        app.press("id:phone-plugins-install-btn").unwrap();
        app.wait_for("id:adaptive-modal-sheet").unwrap();

        app.set_environment("harmonyProfileIme(336)", |env| {
            env.keyboard_height = Points(336.0);
        })
        .unwrap();

        let ime_top = 888.0 - 336.0;
        let (_, sheet_y, _, sheet_h) = node_bounds(&app, "adaptive-modal-sheet").unwrap();
        let (_, input_y, _, input_h) = node_bounds(&app, "install-plugin-input").unwrap();
        let (_, submit_y, _, submit_h) = node_bounds(&app, "install-plugin-submit").unwrap();
        assert!(
            sheet_y >= 38.0 - 0.5 && sheet_y + sheet_h <= ime_top + 0.5,
            "412x888 sheet must sit in [38.0, {ime_top:.1}], got [{sheet_y:.1}, {:.1}]",
            sheet_y + sheet_h
        );
        assert!(
            input_y >= 38.0 - 0.5 && input_y + input_h <= ime_top + 0.5,
            "412x888 input must sit in [38.0, {ime_top:.1}], got [{input_y:.1}, {:.1}]",
            input_y + input_h
        );
        assert!(
            submit_y >= 38.0 - 0.5 && submit_y + submit_h <= ime_top + 0.5,
            "412x888 submit must sit in [38.0, {ime_top:.1}], got [{submit_y:.1}, {:.1}]",
            submit_y + submit_h
        );
    }

    // 4. Short Pad Landscape split-screen (700x520, top=24, bottom=20, kb=320pt)
    {
        let insets = Edges {
            top: Points(24.0),
            right: Points(0.0),
            bottom: Points(20.0),
            left: Points(0.0),
        };
        let mut app = guard.start_viewport_with_env(
            700.0,
            520.0,
            Os::Ios,
            Idiom::Pad,
            insets,
            Points(0.0),
            true,
        );
        app.wait_for("id:pad-nav-settings").unwrap();
        app.press("id:pad-nav-settings").unwrap();
        app.wait_for("id:settings-nav-plugins").unwrap();
        app.press("id:settings-nav-plugins").unwrap();
        app.wait_for("id:plugins-btn-github").unwrap();
        app.press("id:plugins-btn-github").unwrap();
        app.wait_for("id:adaptive-modal-card").unwrap();

        app.set_environment("padSplitIme(320)", |env| {
            env.keyboard_height = Points(320.0);
        })
        .unwrap();

        let ime_top = 520.0 - 320.0;
        let (_, card_y, _, card_h) = node_bounds(&app, "adaptive-modal-card").unwrap();
        let (_, hdr_y, _, hdr_h) = node_bounds(&app, "adaptive-modal-header").unwrap();
        assert!(
            card_y >= 24.0 - 0.5 && card_y + card_h <= ime_top + 0.5,
            "short Pad (700x520) card must sit in [24.0, {ime_top:.1}], got [{card_y:.1}, {:.1}]",
            card_y + card_h
        );
        assert!(
            hdr_y >= 24.0 - 0.5 && hdr_y + hdr_h <= ime_top + 0.5,
            "short Pad (700x520) header must sit in [24.0, {ime_top:.1}], got [{hdr_y:.1}, {:.1}]",
            hdr_y + hdr_h
        );
    }
}

#[test]
fn desktop_and_pad_landscape_now_playing_no_tab_bar_overlap_or_bottom_clip() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("np-layout-overlap");
    write_fixture_local_wavs(&music_dir);

    let assert_desktop_clearance = |app: &Headless, label: &str, win_h: f32| -> (f32, f32, f32) {
        let (_, tab_y, _, tab_h) = node_bounds(app, "np-desktop-tab-bar").unwrap();
        let (_, cp_y, cp_w, cp_h) = node_bounds(app, "np-centerpiece").unwrap();
        let (_, vol_y, _, vol_h) = node_bounds(app, "np-volume-bar").unwrap();
        let tab_bottom = tab_y + tab_h;
        let vol_bottom = vol_y + vol_h;
        let clearance = cp_y - tab_bottom;
        println!(
            "[np-layout] {label}: tab_bottom={tab_bottom:.1} cp_top={cp_y:.1} cp={cp_w:.1}x{cp_h:.1} clearance={clearance:.1} vol_bottom={vol_bottom:.1}/{win_h:.1}"
        );
        assert!(
            clearance >= 10.0,
            "{label}: centerpiece top ({cp_y:.1}) must sit cleanly below tab bar bottom ({tab_bottom:.1}) with >=10pt clearance (got {clearance:.1}pt)"
        );
        assert!(
            cp_w >= 160.0 - 0.5 && cp_h >= 160.0 - 0.5,
            "{label}: centerpiece must stay >= 160x160pt, got {cp_w:.1}x{cp_h:.1}pt"
        );
        assert!(
            vol_bottom <= win_h + 0.5,
            "{label}: volume bar bottom ({vol_bottom:.1}) must stay inside window height ({win_h:.1}pt)"
        );
        (cp_h, clearance, win_h - vol_bottom)
    };

    // 1. Open on spacious Desktop (1440x900), verify Cover/Vinyl/Cassette, then dynamically
    //    resize down to compact heights (1100x660, 1100x680, 1024x620, 960x560) while open.
    {
        let mut app = guard.start_viewport_with_env(
            1440.0,
            900.0,
            Os::MacOs,
            Idiom::Desktop,
            Edges::default(),
            Points(0.0),
            true,
        );
        app.wait_for("id:desktop-shell").unwrap();
        app.on_open_dialog(vec![music_dir.clone()]).unwrap();
        app.press("role:button[添加音乐文件夹]").unwrap();
        app.wait_for("id:desktop-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:desktop-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:player-bar >> text:Acoustic Sunrise")
            .unwrap();

        app.press("id:desktop-now-playing-trigger").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();
        app.wait_for("id:np-desktop-tab-bar").unwrap();
        app.wait_for("id:np-centerpiece").unwrap();
        app.wait_for("id:np-volume-bar").unwrap();

        let (cover_900, _, _) = assert_desktop_clearance(&app, "Desktop 1440x900 Cover", 900.0);

        // Resize dynamically from 1440x900 -> 1100x660 (previously triggered non-reactive overlap!).
        app.set_viewport(Size::new(Points(1100.0), Points(660.0)))
            .unwrap();
        let (cover_660, _, _) =
            assert_desktop_clearance(&app, "Desktop 1440x900->1100x660 Cover", 660.0);
        assert!(
            cover_660 < cover_900 - 100.0,
            "centerpiece must reactively shrink on resize (900pt->{cover_900:.1}, 660pt->{cover_660:.1})"
        );

        // Verify Vinyl & Cassette modes also resize reactively with positive clearance at 1100x660.
        app.press("id:np-mode-vinyl").unwrap();
        let (vinyl_660, _, _) = assert_desktop_clearance(&app, "Desktop 1100x660 Vinyl", 660.0);
        assert!((vinyl_660 - cover_660).abs() <= 1.0);

        app.press("id:np-mode-cassette").unwrap();
        let (cassette_660, _, _) =
            assert_desktop_clearance(&app, "Desktop 1100x660 Cassette", 660.0);
        assert!((cassette_660 - cover_660).abs() <= 1.0);

        // Resize to compact 1024x620 and extreme short 960x560 while Cassette/Cover active.
        app.set_viewport(Size::new(Points(1024.0), Points(620.0)))
            .unwrap();
        assert_desktop_clearance(&app, "Desktop resize->1024x620 Cassette", 620.0);

        app.press("id:np-mode-cover").unwrap();
        assert_desktop_clearance(&app, "Desktop resize->1024x620 Cover", 620.0);

        app.set_viewport(Size::new(Points(960.0), Points(560.0)))
            .unwrap();
        assert_desktop_clearance(&app, "Desktop resize->960x560 Cover", 560.0);

        // Extreme crushed height (960x460): scroll fallback activates and top NEVER bleeds onto tab bar.
        app.set_viewport(Size::new(Points(960.0), Points(460.0)))
            .unwrap();
        let (_, tab_y, _, tab_h) = node_bounds(&app, "np-desktop-tab-bar").unwrap();
        let (_, cp_y, _, _) = node_bounds(&app, "np-centerpiece").unwrap();
        assert!(
            cp_y >= tab_y + tab_h + 10.0,
            "Desktop 960x460 fallback must keep centerpiece ({cp_y:.1}) below tab bar ({:.1})",
            tab_y + tab_h
        );
    }

    // 2. Fresh start directly on compact Desktop viewports (1100x680 and 1024x620).
    for (w, h) in [(1100.0_f32, 680.0_f32), (1024.0_f32, 620.0_f32)] {
        let mut app = guard.start_viewport_with_env(
            w,
            h,
            Os::MacOs,
            Idiom::Desktop,
            Edges::default(),
            Points(0.0),
            true,
        );
        app.wait_for("id:desktop-shell").unwrap();
        app.wait_for("id:desktop-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:desktop-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:player-bar >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:desktop-now-playing-trigger").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();
        app.wait_for("id:np-desktop-tab-bar").unwrap();
        app.wait_for("id:np-centerpiece").unwrap();
        app.wait_for("id:np-volume-bar").unwrap();

        assert_desktop_clearance(&app, &format!("Desktop fresh {w:.0}x{h:.0}"), h);
    }

    // 3. Pad Landscape (1024x768 -> resized to compact 860x600): verify zero top-bar collision,
    //    bottom volume clearance, and >= 44pt touch targets preserved.
    {
        let mut app = guard.start_viewport_with_env(
            1024.0,
            768.0,
            Os::Ios,
            Idiom::Pad,
            Edges::default(),
            Points(0.0),
            true,
        );
        app.wait_for("id:shell-pad-landscape").unwrap();
        app.wait_for("id:pad-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:pad-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:pad-player-dock >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:pad-now-playing-trigger").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();
        app.wait_for("id:np-pad-top-bar").unwrap();
        app.wait_for("id:np-centerpiece").unwrap();
        app.wait_for("id:np-volume-bar").unwrap();

        for (label, w, h) in [
            ("Pad Landscape 1024x768", 1024.0_f32, 768.0_f32),
            ("Pad Landscape 860x600", 860.0_f32, 600.0_f32),
        ] {
            if (w - 1024.0).abs() > 1.0 {
                app.set_viewport(Size::new(Points(w), Points(h))).unwrap();
            }
            let (_, top_y, _, top_h) = node_bounds(&app, "np-pad-top-bar").unwrap();
            let (_, cp_y, _, cp_h) = node_bounds(&app, "np-centerpiece").unwrap();
            let (_, vol_y, _, vol_h) = node_bounds(&app, "np-volume-bar").unwrap();
            println!(
                "[np-layout] {label}: top_bottom={:.1} cp_top={cp_y:.1} cp_h={cp_h:.1} clearance={:.1} vol_bottom={:.1}/{h:.1}",
                top_y + top_h,
                cp_y - (top_y + top_h),
                vol_y + vol_h
            );
            assert!(
                cp_y >= top_y + top_h + 4.0,
                "{label}: centerpiece top ({cp_y:.1}) must clear np-pad-top-bar bottom ({:.1})",
                top_y + top_h
            );
            assert!(
                vol_y + vol_h <= h + 0.5,
                "{label}: volume bar bottom ({:.1}) must fit inside viewport height ({h:.1})",
                vol_y + vol_h
            );
            assert!(
                cp_h >= 132.0 - 0.5,
                "{label}: cover height {cp_h:.1} too small"
            );
            let touch_issues = check_min_touch_targets(
                &app,
                &[
                    "np-dismiss-btn",
                    "np-tab-lyrics",
                    "np-mode-cover",
                    "np-like-btn",
                    "np-play-pause-btn",
                ],
            );
            assert!(
                touch_issues.is_empty(),
                "{label}: touch target regressions: {}",
                touch_issues.join(", ")
            );
        }
    }
}

#[test]
fn search_bar_clear_icons_clear_focused_inputs_suggestions_and_results() {
    let mut guard = IsolatedStateGuard::acquire();
    let plugin_dir = guard.make_temp_dir("search-clear-plugin");
    write_fixture_js_plugin(&plugin_dir);

    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-shell").unwrap();

    // Install & select the JS plugin (supports `suggest` + `search`) so the
    // floating suggestions popover opens while typing in the sidebar search bar.
    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-nav-plugins").unwrap();
    app.press("id:settings-nav-plugins").unwrap();
    app.wait_for("id:plugins-btn-github").unwrap();
    app.press("id:plugins-btn-github").unwrap();
    app.wait_for("id:install-plugin-input").unwrap();
    app.type_text("id:install-plugin-input", &plugin_dir.to_string_lossy())
        .unwrap();
    app.press("id:install-plugin-submit").unwrap();
    app.wait_for("id:confirm-plugin-install-btn").unwrap();
    app.press("id:confirm-plugin-install-btn").unwrap();
    app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
        .unwrap();

    // 1. Settings search bar clear icon clears focused `settings-search-input`.
    app.wait_for("id:settings-search-input").unwrap();
    app.type_text("id:settings-search-input", "cache").unwrap();
    app.wait_for("id:settings-search-clear").unwrap();
    assert_eq!(
        app.screen().input_text("id:settings-search-input").unwrap(),
        Some("cache")
    );
    app.press("id:settings-search-clear").unwrap();
    app.wait_for_gone("id:settings-search-clear", GONE_TIMEOUT)
        .unwrap();
    assert_eq!(
        app.screen().input_text("id:settings-search-input").unwrap(),
        Some("")
    );

    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();

    // Switch active source to Fixture Wave Music.
    app.press("id:desktop-source-switcher").unwrap();
    app.wait_for("Fixture Wave Music").unwrap();
    app.press("role:button[/Fixture Wave Music/]").unwrap();
    app.wait_for("Signal Drift").unwrap();

    // 2. Desktop sidebar search bar: type while focused -> suggestions popover opens ->
    // clicking `desktop-search-clear` MUST NOT be swallowed by the suggestions overlay
    // and must clear the input, hide the clear icon, and dismiss suggestions.
    app.type_text("id:desktop-search-input", "Signal").unwrap();
    app.wait_for("id:desktop-search-suggestions").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();
    app.wait_for("id:desktop-search-clear").unwrap();
    assert_eq!(
        app.screen().input_text("id:desktop-search-input").unwrap(),
        Some("Signal")
    );
    let (_, clear_y, clear_w, clear_h) = node_bounds(&app, "desktop-search-clear").unwrap();
    let (_, pop_y, _, _) = node_bounds(&app, "desktop-search-suggestions").unwrap();
    assert!(
        clear_w >= 18.0 && clear_h >= 18.0 && clear_y + clear_h <= pop_y,
        "desktop-search-clear ({clear_w:.1}x{clear_h:.1}, bottom={:.1}) must sit cleanly above suggestions ({pop_y:.1})",
        clear_y + clear_h
    );

    app.press("id:desktop-search-clear").unwrap();
    app.wait_for_gone("id:desktop-search-clear", GONE_TIMEOUT)
        .unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();
    assert_eq!(
        app.screen().input_text("id:desktop-search-input").unwrap(),
        Some("")
    );

    // 3. Sidebar clear icon also clears active Search page results & synced `search-page-input`.
    app.type_text("id:desktop-search-input", "Signal").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();
    app.press("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:search-page-input").unwrap();
    app.wait_for("id:search-page-clear").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:“Signal Drift”")
        .unwrap();
    assert_eq!(
        app.screen().input_text("id:search-page-input").unwrap(),
        Some("Signal Drift")
    );

    app.press("id:desktop-search-clear").unwrap();
    app.wait_for_gone("id:desktop-search-clear", GONE_TIMEOUT)
        .unwrap();
    app.wait_for_gone("id:search-page-clear", GONE_TIMEOUT)
        .unwrap();
    app.wait_for_gone(
        "id:desktop-main-viewport >> text:“Signal Drift”",
        GONE_TIMEOUT,
    )
    .unwrap();
    assert_eq!(
        app.screen().input_text("id:desktop-search-input").unwrap(),
        Some("")
    );
    app.wait_for_gone("id:search-page-input", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Fixture Picks")
        .unwrap();
    app.press("id:nav-search").unwrap();
    app.wait_for("id:search-page-input").unwrap();
    app.press("id:desktop-search-suggestions-scrim").unwrap();
    assert_eq!(
        app.screen().input_text("id:search-page-input").unwrap(),
        Some("")
    );

    // 4. Desktop Search page input: typing in `search-page-input` must NOT pop open the
    // sidebar suggestions overlay/scrim over the Search page, and clicking `search-page-clear`
    // while focused must clear both inputs and results cleanly.
    app.type_text("id:search-page-input", "Signal").unwrap();
    app.wait_for("id:search-page-clear").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:“Signal”")
        .unwrap();
    assert!(
        !app.screen()
            .matches("id:desktop-search-suggestions")
            .unwrap(),
        "typing in Desktop search-page-input must not mount blocking sidebar suggestions scrim"
    );
    assert_eq!(
        app.screen().input_text("id:search-page-input").unwrap(),
        Some("Signal")
    );

    app.press("id:search-page-clear").unwrap();
    app.wait_for_gone("id:search-page-clear", GONE_TIMEOUT)
        .unwrap();
    app.wait_for_gone("id:desktop-search-clear", GONE_TIMEOUT)
        .unwrap();
    app.wait_for_gone("id:desktop-main-viewport >> text:“Signal”", GONE_TIMEOUT)
        .unwrap();
    assert_eq!(
        app.screen().input_text("id:search-page-input").unwrap(),
        Some("")
    );
    assert_eq!(
        app.screen().input_text("id:desktop-search-input").unwrap(),
        Some("")
    );

    // 5. Phone Search page clear icon clears focused `search-page-input`.
    drop(app);
    let mut phone = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
    phone.wait_for("id:phone-search-btn").unwrap();
    phone.press("id:phone-search-btn").unwrap();
    phone.wait_for("id:search-page-input").unwrap();
    phone.type_text("id:search-page-input", "Signal").unwrap();
    phone.wait_for("id:search-page-clear").unwrap();
    assert_eq!(
        phone.screen().input_text("id:search-page-input").unwrap(),
        Some("Signal")
    );
    phone.press("id:search-page-clear").unwrap();
    phone
        .wait_for_gone("id:search-page-clear", GONE_TIMEOUT)
        .unwrap();
    assert_eq!(
        phone.screen().input_text("id:search-page-input").unwrap(),
        Some("")
    );
}

fn write_fixture_switch_plugin(
    dir: &Path,
    wav_path: &Path,
    id: &str,
    name: &str,
    home_track: &str,
    chart_track: &str,
    lyric_line: &str,
) {
    fs::write(
        dir.join("plugin.json"),
        format!(
            r#"{{
                "id": "{id}",
                "name": "{name}",
                "version": "1.0.0",
                "author": "Verifier Suite",
                "description": "Source-switch reset fixture plugin",
                "main": "index.js",
                "navigation": [
                    {{ "title": "Top Charts", "page": "charts", "icon": "compass" }}
                ],
                "permissions": {{}}
            }}"#
        ),
    )
    .expect("write fixture switch plugin.json");

    let wav_escaped = wav_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let js = format!(
        r#"
const WAV_PATH = "{wav_escaped}";

const HOME_TRACK = {{
    id: "{id}-home-1",
    name: "{home_track}",
    artists: [{{ id: "{id}-ar-1", name: "{name} Artist" }}],
    album: {{ id: "{id}-al-1", name: "{name} Album" }},
    duration: 15000
}};

const CHART_TRACK = {{
    id: "{id}-chart-1",
    name: "{chart_track}",
    artists: [{{ id: "{id}-ar-2", name: "{name} Charts" }}],
    album: {{ id: "{id}-al-2", name: "{name} Top" }},
    duration: 15000
}};

export async function home() {{
    return {{
        title: "{name} Home",
        sections: [
            {{
                title: "Featured",
                tracks: [HOME_TRACK]
            }}
        ]
    }};
}}

export async function browse(arg) {{
    const page = typeof arg === "string" ? arg : (arg && arg.page) || "";
    if (page === "charts") {{
        return {{
            title: "Top Charts",
            sections: [
                {{
                    title: "Chart Hits",
                    tracks: [CHART_TRACK]
                }}
            ]
        }};
    }}
    return home();
}}

export async function suggest(arg) {{
    const q = typeof arg === "string" ? arg : (arg && arg.query) || "";
    if (!q.trim()) {{
        return [];
    }}
    return ["{home_track}", "{chart_track}"];
}}

export async function search() {{
    return {{
        tracks: [HOME_TRACK, CHART_TRACK],
        more: false
    }};
}}

export async function lyrics() {{
    return {{
        lrc: "[00:00.10]{lyric_line}\n"
    }};
}}

export async function comments() {{
    return {{
        comments: [
            {{
                id: "{id}-c1",
                author: "Listener",
                text: "{name} comment",
                likes: 5,
                time: 1730000000
            }}
        ],
        total: 1,
        more: false
    }};
}}

export async function stream() {{
    return {{ url: WAV_PATH, type: "audio/wav" }};
}}
"#
    );
    fs::write(dir.join("index.js"), js).expect("write fixture switch index.js");
}

#[test]
fn switching_music_source_clears_browsing_category_search_playback_and_now_playing() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("src-switch-local-wav");
    write_fixture_local_wavs(&music_dir);
    let media_dir = guard.make_temp_dir("src-switch-media");
    let wav_path = media_dir.join("fixture.wav");
    write_minimal_wav(&wav_path);

    let plugin_a_dir = guard.make_temp_dir("src-switch-plugin-a");
    write_fixture_switch_plugin(
        &plugin_a_dir,
        &wav_path,
        "fixture-switch-a",
        "Fixture Switch A",
        "Alpha Home Track",
        "Alpha Chart Hit",
        "Alpha synced lyric",
    );
    let plugin_b_dir = guard.make_temp_dir("src-switch-plugin-b");
    write_fixture_switch_plugin(
        &plugin_b_dir,
        &wav_path,
        "fixture-switch-b",
        "Fixture Switch B",
        "Beta Home Track",
        "Beta Chart Hit",
        "Beta synced lyric",
    );

    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-shell").unwrap();

    // Seed Local Music so same-route Home -> Home switch later has observable local tracks.
    app.on_open_dialog(vec![music_dir]).unwrap();
    app.press("role:button[添加音乐文件夹]").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Acoustic Sunrise")
        .unwrap();

    // Install both fixture plugins via Settings -> Plugins.
    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-nav-plugins").unwrap();
    app.press("id:settings-nav-plugins").unwrap();
    for dir in [&plugin_a_dir, &plugin_b_dir] {
        app.wait_for("id:plugins-btn-github").unwrap();
        app.press("id:plugins-btn-github").unwrap();
        app.wait_for("id:install-plugin-input").unwrap();
        app.type_text("id:install-plugin-input", &dir.to_string_lossy())
            .unwrap();
        app.press("id:install-plugin-submit").unwrap();
        app.wait_for_within("id:confirm-plugin-install-btn", Duration::from_secs(15))
            .unwrap();
        app.press("id:confirm-plugin-install-btn").unwrap();
        app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
            .unwrap();
    }
    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();

    // 1. Switch to Source A (`fixture-switch-a`), drill into Browse category (`Top Charts`),
    //    start playback, and populate sidebar search query + suggestions.
    app.press("id:desktop-source-switcher").unwrap();
    app.wait_for("id:source-switcher-item-fixture-switch-a")
        .unwrap();
    app.press("id:source-switcher-item-fixture-switch-a")
        .unwrap();
    app.wait_for_gone("id:source-switcher-item-fixture-switch-a", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Alpha Home Track")
        .unwrap();

    app.wait_for("id:desktop-sidebar >> role:button[Top Charts]")
        .unwrap();
    app.press("id:desktop-sidebar >> role:button[Top Charts]")
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Alpha Chart Hit")
        .unwrap();
    assert!(
        app.screen().enabled("id:desktop-back-btn").unwrap(),
        "navigating into Browse category must record history (`nav_history.len() > 1`)"
    );

    app.press("id:desktop-main-viewport >> text:Alpha Chart Hit >> nth=0")
        .unwrap();
    app.wait_for("id:player-bar >> text:Alpha Chart Hit")
        .unwrap();

    app.type_text("id:desktop-search-input", "Alpha").unwrap();
    app.wait_for("id:desktop-search-clear").unwrap();
    app.wait_for("id:desktop-search-suggestions").unwrap();
    // Closing suggestions keeps the unsubmitted sidebar draft "Alpha".
    app.press("id:desktop-search-suggestions >> label:关闭")
        .unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();

    // 2. Re-selecting Source A (already active) MUST be a strict no-op.
    app.press("id:desktop-source-switcher").unwrap();
    app.wait_for("id:source-switcher-item-fixture-switch-a")
        .unwrap();
    app.press("id:source-switcher-item-fixture-switch-a")
        .unwrap();
    app.wait_for_gone("id:source-switcher-item-fixture-switch-a", GONE_TIMEOUT)
        .unwrap();
    assert!(
        app.screen()
            .matches("id:desktop-main-viewport >> text:Alpha Chart Hit")
            .unwrap(),
        "re-selecting the same source must NOT reset the active Browse category"
    );
    assert!(
        app.screen().enabled("id:desktop-back-btn").unwrap(),
        "re-selecting the same source must preserve navigation history"
    );
    assert!(
        app.screen()
            .matches("id:player-bar >> text:Alpha Chart Hit")
            .unwrap(),
        "re-selecting the same source must NOT stop active playback"
    );
    assert_eq!(
        app.screen().input_text("id:desktop-search-input").unwrap(),
        Some("Alpha"),
        "re-selecting the same source must preserve search query"
    );

    // 3. Open Now Playing overlay on Source A (with synced lyrics rendered) AND switch to Source B
    //    via the Desktop Settings window -> verifies full reset of route, history, playback,
    //    Now Playing overlay, lyrics, and search state.
    if app
        .screen()
        .matches("id:desktop-search-suggestions")
        .unwrap()
    {
        app.press("id:desktop-search-suggestions >> label:关闭")
            .unwrap();
        app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
            .unwrap();
    }
    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-nav-plugins").unwrap();
    app.press("id:settings-nav-plugins").unwrap();
    app.wait_for("id:settings-detail-pane >> role:button[切换音乐源]")
        .unwrap();

    app.press("id:desktop-now-playing-trigger").unwrap();
    app.wait_for("id:now-playing-overlay >> text:Alpha Chart Hit")
        .unwrap();
    app.wait_for("id:now-playing-overlay >> text:Alpha synced lyric")
        .unwrap();

    // Switch to Source B (`fixture-switch-b` is the only non-active plugin card with `切换音乐源`).
    app.press("id:settings-detail-pane >> role:button[切换音乐源]")
        .unwrap();

    // Now Playing overlay must close immediately on source switch.
    app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
        .unwrap();
    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();

    // Main window must reset to Source B's Home (NOT stuck on Source A's `Top Charts` category).
    app.wait_for("id:desktop-main-viewport >> text:Beta Home Track")
        .unwrap();
    assert!(
        !app.screen()
            .matches("id:desktop-main-viewport >> text:Alpha Chart Hit")
            .unwrap(),
        "Source A category track must be cleared after switching to Source B"
    );
    assert!(
        !app.screen().enabled("id:desktop-back-btn").unwrap(),
        "navigation back history must be cleared on source switch"
    );
    assert!(
        !app.screen().enabled("id:desktop-forward-btn").unwrap(),
        "navigation forward history must be cleared on source switch"
    );

    // Playback & player bar must be cleared to idle (`未在播放`).
    app.wait_for("id:player-bar >> text:未在播放").unwrap();
    assert!(
        !app.screen()
            .matches("id:player-bar >> text:Alpha Chart Hit")
            .unwrap(),
        "previous source track must be cleared from player bar"
    );

    // Search query, clear button, and suggestions must be cleared.
    assert_eq!(
        app.screen().input_text("id:desktop-search-input").unwrap(),
        Some(""),
        "search query must be cleared on source switch"
    );
    assert!(
        !app.screen().matches("id:desktop-search-clear").unwrap(),
        "search clear button must hide once query is cleared"
    );
    assert!(
        !app.screen()
            .matches("id:desktop-search-suggestions")
            .unwrap(),
        "search suggestions popover must stay closed after source switch"
    );

    // 4. Same-route `Home -> Home` switch (`fixture-switch-b` -> `local`):
    //    active playback stops/clears, open search suggestions close, and Home remounts cleanly.
    app.press("id:desktop-main-viewport >> role:button[播放全部] >> nth=0")
        .unwrap();
    app.wait_for("id:player-bar >> text:Beta Home Track")
        .unwrap();
    app.type_text("id:desktop-search-input", "Beta").unwrap();
    app.wait_for("id:desktop-search-suggestions").unwrap();

    app.press("id:desktop-source-switcher").unwrap();
    app.wait_for("id:source-switcher-item-local").unwrap();
    app.press("id:source-switcher-item-local").unwrap();
    app.wait_for_gone("id:source-switcher-item-local", GONE_TIMEOUT)
        .unwrap();

    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();
    assert_eq!(
        app.screen().input_text("id:desktop-search-input").unwrap(),
        Some(""),
        "switching source while suggestions popover is open must clear query"
    );
    app.wait_for("id:player-bar >> text:未在播放").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Acoustic Sunrise")
        .unwrap();
    assert!(
        !app.screen()
            .matches("id:desktop-main-viewport >> text:Beta Home Track")
            .unwrap(),
        "same-route Home -> Home switch must cleanly remount with new source data"
    );

    // 5. Pending search debounce timer (< 260ms) from previous source must NOT fire after switching.
    app.press("id:nav-search").unwrap();
    app.wait_for("id:search-page-input").unwrap();
    app.type_text("id:search-page-input", "Beta").unwrap();
    app.press("id:desktop-source-switcher").unwrap();
    app.wait_for("id:source-switcher-item-fixture-switch-b")
        .unwrap();
    app.press("id:source-switcher-item-fixture-switch-b")
        .unwrap();
    app.wait_for_gone("id:source-switcher-item-fixture-switch-b", GONE_TIMEOUT)
        .unwrap();
    std::thread::sleep(Duration::from_millis(350));
    app.wait_for("id:desktop-main-viewport >> text:Beta Home Track")
        .unwrap();
    assert_eq!(
        app.screen().input_text("id:desktop-search-input").unwrap(),
        Some(""),
        "stale search debounce timer must not repopulate query or navigate after source switch"
    );
}

#[test]
fn track_table_lossless_badge_and_header_alignment() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("track-table-layout-wav");
    write_minimal_wav(&music_dir.join("Acoustic Sunrise.wav"));
    write_minimal_wav(
        &music_dir.join(
            "An Extraordinarily Long Lossless Symphony Movement Title That Must Truncate Cleanly Before Badge.wav",
        ),
    );

    let mut app = guard.start_viewport(1000.0, 720.0, Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-shell").unwrap();
    app.on_open_dialog(vec![music_dir]).unwrap();
    app.press("role:button[添加音乐文件夹]").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Acoustic Sunrise")
        .unwrap();
    app.wait_for("id:track-header-duration").unwrap();
    app.wait_for("id:track-row-lossless").unwrap();

    let all_bounds = |id: &str| -> Vec<(f32, f32, f32, f32)> {
        let mut out: Vec<(f32, f32, f32, f32)> = app
            .screen()
            .layout_nodes()
            .into_iter()
            .filter(|n| !n.hidden && n.test_id.as_deref() == Some(id))
            .map(|n| {
                (
                    n.bounds.origin.x.0,
                    n.bounds.origin.y.0,
                    n.bounds.size.width.0,
                    n.bounds.size.height.0,
                )
            })
            .collect();
        out.sort_by(|a, b| a.1.total_cmp(&b.1));
        out
    };

    let titles = all_bounds("track-row-title");
    let badges = all_bounds("track-row-lossless");
    let albums = all_bounds("track-row-album");
    let row_indices = all_bounds("track-row-index");
    let row_durations = all_bounds("track-row-duration");
    assert!(
        titles.len() >= 2 && badges.len() >= 2 && albums.len() >= 2,
        "expected at least 2 lossless rows (short + long), got titles={} badges={} albums={}",
        titles.len(),
        badges.len(),
        albums.len()
    );

    // Every lossless badge must sit directly next to its title (gap ~6pt, never pushed far right
    // against the album column), vertically centered on the title line, and strictly before album.
    for i in 0..2 {
        let (tx, ty, tw, th) = titles[i];
        let (bx, by, bw, bh) = badges[i];
        let (ax, _, _, _) = albums[i];
        let gap = bx - (tx + tw);
        assert!(
            (3.0..=10.0).contains(&gap),
            "row {i}: lossless badge must sit right next to title (expected 3..=10pt gap, got {gap:.1}pt; title=({tx:.1},{tw:.1}), badge=({bx:.1},{bw:.1}), album_x={ax:.1})"
        );
        assert!(
            bw >= 20.0 && bh >= 12.0,
            "row {i}: lossless badge must remain intact with non-zero bounds (got {bw:.1}x{bh:.1})"
        );
        assert!(
            bx + bw <= ax - 8.0,
            "row {i}: lossless badge (right={:.1}) must stay cleanly left of album column (x={ax:.1})",
            bx + bw
        );
        let title_cy = ty + th * 0.5;
        let badge_cy = by + bh * 0.5;
        assert!(
            (title_cy - badge_cy).abs() <= 2.5,
            "row {i}: lossless badge center y={badge_cy:.1} must align with title center y={title_cy:.1}"
        );
    }

    // Short title ("Acoustic Sunrise") must NOT stretch across the whole title column.
    let (short_tx, _, short_tw, _) = titles[0];
    let (short_bx, _, short_bw, _) = badges[0];
    let (short_ax, _, _, _) = albums[0];
    assert!(
        short_ax - (short_bx + short_bw) > 20.0,
        "short title badge should sit close to text with trailing whitespace before album (title_x={short_tx:.1}, title_w={short_tw:.1}, badge_right={:.1}, album_x={short_ax:.1})",
        short_bx + short_bw
    );

    // Table header `#` and `时长` columns must align horizontally with row index and duration.
    let (hx_idx, _, hw_idx, _) = node_bounds(&app, "track-header-index").unwrap();
    let (rx_idx, _, rw_idx, _) = row_indices[0];
    assert!(
        (hx_idx - rx_idx).abs() <= 1.5 && (hw_idx - rw_idx).abs() <= 1.5,
        "index header ({hx_idx:.1}, w={hw_idx:.1}) must align with row index ({rx_idx:.1}, w={rw_idx:.1})"
    );

    let (hx_dur, _, hw_dur, _) = node_bounds(&app, "track-header-duration").unwrap();
    let (rx_dur, _, rw_dur, _) = row_durations[0];
    assert!(
        (hx_dur - rx_dur).abs() <= 1.5 && (hw_dur - rw_dur).abs() <= 1.5,
        "duration header ({hx_dur:.1}, w={hw_dur:.1}) must align with row duration ({rx_dur:.1}, w={rw_dur:.1})"
    );

    // Cross-platform parity: verify the same shared table & badge layout on Windows Desktop
    // and iPadOS Pad Landscape (`44pt` touch targets in header & trailing row controls).
    drop(app);
    for (label, w, h, os, idiom) in [
        (
            "windows-desktop",
            1000.0,
            720.0,
            Os::Windows,
            Idiom::Desktop,
        ),
        ("ios-pad-landscape", 1024.0, 768.0, Os::Ios, Idiom::Pad),
    ] {
        let mut target = guard.start_viewport(w, h, os, idiom);
        target.wait_for("text:Acoustic Sunrise").unwrap();
        target.wait_for("id:track-header-duration").unwrap();
        target.wait_for("id:track-row-lossless").unwrap();

        let collect = |id: &str| -> Vec<(f32, f32, f32, f32)> {
            let mut out: Vec<(f32, f32, f32, f32)> = target
                .screen()
                .layout_nodes()
                .into_iter()
                .filter(|n| !n.hidden && n.test_id.as_deref() == Some(id))
                .map(|n| {
                    (
                        n.bounds.origin.x.0,
                        n.bounds.origin.y.0,
                        n.bounds.size.width.0,
                        n.bounds.size.height.0,
                    )
                })
                .collect();
            out.sort_by(|a, b| a.1.total_cmp(&b.1));
            out
        };

        let t = collect("track-row-title");
        let b = collect("track-row-lossless");
        let a = collect("track-row-album");
        let idx = collect("track-row-index");
        let dur = collect("track-row-duration");
        assert!(
            t.len() >= 2 && b.len() >= 2 && a.len() >= 2,
            "{label}: expected >=2 rows"
        );

        for i in 0..2 {
            let gap = b[i].0 - (t[i].0 + t[i].2);
            assert!(
                (3.0..=10.0).contains(&gap),
                "{label} row {i}: expected 3..=10pt title-to-badge gap, got {gap:.1}pt"
            );
            assert!(
                b[i].0 + b[i].2 <= a[i].0 - 8.0,
                "{label} row {i}: lossless badge must stay cleanly left of album column"
            );
        }

        let (hx_i, _, hw_i, _) = node_bounds(&target, "track-header-index").unwrap();
        assert!(
            (hx_i - idx[0].0).abs() <= 1.5 && (hw_i - idx[0].2).abs() <= 1.5,
            "{label}: index header ({hx_i:.1}, w={hw_i:.1}) must align with row ({:.1}, w={:.1})",
            idx[0].0,
            idx[0].2
        );
        let (hx_d, _, hw_d, _) = node_bounds(&target, "track-header-duration").unwrap();
        assert!(
            (hx_d - dur[0].0).abs() <= 1.5 && (hw_d - dur[0].2).abs() <= 1.5,
            "{label}: duration header ({hx_d:.1}, w={hw_d:.1}) must align with row ({:.1}, w={:.1})",
            dur[0].0,
            dur[0].2
        );
    }

    // Android Phone (`390x844`): short title badge stays adjacent to title, and long title
    // truncates cleanly so the lossless badge remains intact inside the narrow mobile viewport.
    let mut phone = guard.start_viewport(390.0, 844.0, Os::Android, Idiom::Phone);
    phone.wait_for("text:Acoustic Sunrise").unwrap();
    phone.wait_for("id:track-row-lossless").unwrap();
    let collect_phone = |id: &str| -> Vec<(f32, f32, f32, f32)> {
        let mut out: Vec<(f32, f32, f32, f32)> = phone
            .screen()
            .layout_nodes()
            .into_iter()
            .filter(|n| !n.hidden && n.test_id.as_deref() == Some(id))
            .map(|n| {
                (
                    n.bounds.origin.x.0,
                    n.bounds.origin.y.0,
                    n.bounds.size.width.0,
                    n.bounds.size.height.0,
                )
            })
            .collect();
        out.sort_by(|a, b| a.1.total_cmp(&b.1));
        out
    };
    let pt = collect_phone("track-row-title");
    let pb = collect_phone("track-row-lossless");
    assert!(
        pt.len() >= 2 && pb.len() >= 2,
        "android-phone: expected >=2 rows"
    );
    for i in 0..2 {
        let gap = pb[i].0 - (pt[i].0 + pt[i].2);
        assert!(
            (3.0..=10.0).contains(&gap),
            "android-phone row {i}: expected 3..=10pt title-to-badge gap, got {gap:.1}pt"
        );
        assert!(
            pb[i].2 >= 20.0 && pb[i].3 >= 12.0 && pb[i].0 + pb[i].2 <= 390.0,
            "android-phone row {i}: lossless badge must remain intact within viewport (got {:?})",
            pb[i]
        );
    }
}

fn seed_capability_source(guard: &IsolatedStateGuard, code: &str) {
    let dir = guard.plugins_dir().join("test-capabilities");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.json"),
        r#"{
        "id":"test-capabilities", "name":"Test capabilities", "version":"1.0.0",
        "main":"index.js", "permissions":{},
        "navigation":[{"builtin":"home"},{"builtin":"liked","title":"My favorites"},
                      {"page":"featured","title":"Custom page","icon":"chart"}]
    }"#,
    )
    .unwrap();
    fs::write(dir.join("index.js"), code).unwrap();
    PlaybackSession {
        active_source_id: "test-capabilities".into(),
        recent_searches: vec!["one".into()],
        ..Default::default()
    }
    .save_to(guard.session_path())
    .unwrap();
}

#[test]
fn shared_plugin_source_help_requires_user_choice_and_keeps_failed_like_unset() {
    let guard = IsolatedStateGuard::acquire();
    seed_capability_source(
        &guard,
        r#"
        let attempt=0;
        export function search(){return {tracks:[{id:"one",name:"Track One"}]}}
        export function like(){
            if (++attempt===1) throw {code:"signIn",message:"Connect the source"};
            throw {code:"setup",message:"Configure the source"};
        }
        export function signIn(){ throw new Error("unexpected sign in"); }
    "#,
    );
    for (w, h, os, idiom, entry) in [
        (
            1280.,
            800.,
            Os::MacOs,
            Idiom::Desktop,
            "desktop-search-input",
        ),
        (1024., 768., Os::Ios, Idiom::Pad, "pad-nav-search"),
        (390., 844., Os::Android, Idiom::Phone, "phone-search-btn"),
    ] {
        let mut app = guard.start_viewport(w, h, os, idiom);
        app.press(&format!("id:{entry}")).unwrap();
        app.press("text:one").unwrap();
        app.wait_for("id:track-row-like").unwrap();
        app.press("id:track-row-like").unwrap();
        app.wait_for("id:source-help-cancel").unwrap();
        app.wait_for("text:Connect the source").unwrap();
        assert!(!app.screen().matches("text:/unexpected sign in/").unwrap());
        app.press("id:source-help-cancel").unwrap();
        app.wait_for_gone("id:source-help-cancel", GONE_TIMEOUT)
            .unwrap();
        assert!(!app.screen().selected("id:track-row-like").unwrap());
        app.press("id:track-row-like").unwrap();
        app.wait_for("text:Configure the source").unwrap();
        app.wait_for("id:source-open-config").unwrap();
    }
}

#[test]
fn shared_plugin_remote_manifest_routes_queue_to_the_source_and_follows_track_changes() {
    let guard = IsolatedStateGuard::acquire();
    let dir = guard.plugins_dir().join("test-remote");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("plugin.json"),r#"{"id":"test-remote","name":"Speaker","main":"index.js","version":"1.0.0","playback":"remote","permissions":{}}"#).unwrap();
    fs::write(dir.join("index.js"),r#"
        let started=false;
        export function search(){return {tracks:[{id:"a",name:"Remote A",duration:150000},{id:"b",name:"Remote B",duration:120000}]}}
        export function stream(){throw new Error("called stream");}
        export function remotePlay({ids,start,position}){
            if(ids.join("|")!=="a|b"||start!==0||position!==0)throw new Error("bad arguments");
            started=true;
        }
        export function remoteState(){return {playing:true,trackId:started?"b":"a",position:5000,duration:120000};}
        export function remotePause(){}
        export function remoteResume(){}
    "#).unwrap();
    PlaybackSession {
        active_source_id: "test-remote".into(),
        recent_searches: vec!["one".into()],
        ..Default::default()
    }
    .save_to(guard.session_path())
    .unwrap();
    let mut app = guard.start_viewport(390., 844., Os::Android, Idiom::Phone);
    app.press("id:phone-search-btn").unwrap();
    app.press("text:one").unwrap();
    app.wait_for("text:Remote A").unwrap();
    app.press("text:Remote A").unwrap();
    app.wait_for("id:phone-mini-player >> text:Remote A")
        .unwrap();
    app.wait_until("followed device", Duration::from_secs(8), |s| {
        s.matches("id:phone-mini-player >> text:Remote B")
            .unwrap_or(false)
    })
    .unwrap();
}

#[test]
fn shared_plugin_qr_only_source_signs_in_after_polling_without_a_direct_export() {
    let guard = IsolatedStateGuard::acquire();
    seed_capability_source(
        &guard,
        r#"
        let user = null;
        export function account(){return user;}
        export function getQrSignIn(){return {token:"session-one",qrUrl:"https://example.org",message:"Scan to continue",expiresIn:20};}
        export function pollQrSignIn(token){
            if (token !== "session-one") throw new Error("wrong token");
            user={id:"u",name:"Verified user"};
            return {status:"confirmed",account:user};
        }
    "#,
    );
    let mut app = guard.start_viewport(1280., 800., Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-account-row").unwrap();
    app.press("id:desktop-account-row").unwrap();
    app.wait_for("text:Scan to continue").unwrap();
    app.wait_for("id:desktop-account-row >> text:Verified user")
        .unwrap();
    app.wait_for_gone("text:Scan to continue", GONE_TIMEOUT)
        .unwrap();
}

#[test]
fn shared_plugin_search_capability_gates_every_entry_point() {
    let guard = IsolatedStateGuard::acquire();
    seed_capability_source(
        &guard,
        r#"export function home(){return {title:"Welcome"}}"#,
    );
    for (w, h, os, idiom, button) in [
        (
            1280.,
            800.,
            Os::MacOs,
            Idiom::Desktop,
            "desktop-search-input",
        ),
        (
            1280.,
            800.,
            Os::Windows,
            Idiom::Desktop,
            "desktop-search-input",
        ),
        (
            1280.,
            800.,
            Os::Linux,
            Idiom::Desktop,
            "desktop-search-input",
        ),
        (1024., 768., Os::Ios, Idiom::Pad, "pad-nav-search"),
        (768., 1024., Os::Android, Idiom::Pad, "pad-search-btn"),
        (390., 844., Os::Ios, Idiom::Phone, "phone-search-btn"),
        (390., 844., Os::Android, Idiom::Phone, "phone-search-btn"),
    ] {
        let mut app = guard.start_viewport(w, h, os, idiom);
        app.wait_for("text:Test capabilities").unwrap();
        assert!(
            !app.screen().matches(&format!("id:{button}")).unwrap(),
            "{os:?} {idiom:?}"
        );
        assert!(!app.screen().matches("text:Custom page").unwrap());
        if os.is_desktop() {
            app.press_key("mod+f").unwrap();
            assert!(!app.screen().matches("id:search-page-input").unwrap());
        }
    }
}

#[test]
fn shared_plugin_likes_use_visible_ids_and_rollback_failed_writes() {
    let guard = IsolatedStateGuard::acquire();
    // The visible track belongs to a later page. The source is the only
    // authority for its initial state, and rejects the subsequent unlike.
    seed_capability_source(
        &guard,
        r#"
        export function account(){return {id:"user",name:"User"}}
        export function liked(){return {tracks:[{id:"different",name:"Other"}],more:true}}
        export function search(){return {tracks:[{id:"known:2",name:"Found"}]}}
        export function isLiked({ids}){return Object.fromEntries(ids.map(id=>[id,id==="known:2"]))}
        export function like({id,on}){if(id==="known:2"&&!on) throw new Error("favorite write refused");}
    "#,
    );
    for (w, h, os, idiom, entry) in [
        (
            1280.,
            800.,
            Os::MacOs,
            Idiom::Desktop,
            "desktop-search-input",
        ),
        (1024., 768., Os::Ios, Idiom::Pad, "pad-nav-search"),
        (390., 844., Os::Android, Idiom::Phone, "phone-search-btn"),
    ] {
        let mut app = guard.start_viewport(w, h, os, idiom);
        if os.is_desktop() {
            app.wait_for("id:nav-liked >> text:My favorites").unwrap();
        }
        app.press(&format!("id:{entry}")).unwrap();
        app.press("text:one").unwrap();
        app.wait_until("loaded favorite", GONE_TIMEOUT, |s| {
            s.selected("id:track-row-like").unwrap_or(false)
        })
        .unwrap();
        app.press("id:track-row-like").unwrap();
        app.wait_for("text:/favorite write refused/").unwrap();
        assert!(app.screen().selected("id:track-row-like").unwrap());
    }
}

#[test]
fn shared_plugin_legacy_exports_and_history_stay_scoped_to_the_source() {
    let guard = IsolatedStateGuard::acquire();
    seed_capability_source(
        &guard,
        r#"
        export function getSavedAlbums() {return [{id:"first",name:"Record"}]}
        export function getAlbum() {return {album:{id:"first",name:"Record"},tracks:[]}}
        export function search() {return {tracks:[{id:"x",name:"Legacy result"}]}}
        export function toggleLike(id,on) {
            if (id !== "x" || !on) throw new Error("wrong parameters");
            throw new Error("legacy rejection");
        }
        "#,
    );
    let mut app = guard.start_viewport(1280., 800., Os::MacOs, Idiom::Desktop);
    app.press("id:nav-saved-albums").unwrap();
    app.wait_for("text:Record").unwrap();
    app.press("id:desktop-search-input").unwrap();
    app.press("text:one").unwrap();
    app.wait_for("text:Legacy result").unwrap();
    app.press("id:track-row-like").unwrap();
    app.wait_for("text:/legacy rejection/").unwrap();
    assert!(!app.screen().selected("id:track-row-like").unwrap());
    app.press("id:nav-saved-albums").unwrap();
    app.press("id:nav-search-results").unwrap();
    app.wait_for("text:Legacy result").unwrap();
    app.press("id:desktop-back-btn").unwrap();
    app.wait_for("text:Record").unwrap();
    app.press("id:desktop-forward-btn").unwrap();
    app.wait_for("text:Legacy result").unwrap();
    app.press("id:desktop-source-switcher").unwrap();
    app.press("id:source-switcher-item-local").unwrap();
    app.wait_for("id:desktop-source-switcher >> text:本地音乐")
        .unwrap();
    assert!(!app.screen().matches("id:nav-search-results").unwrap());
    assert!(!app.screen().matches("text:Legacy result").unwrap());
}

#[test]
fn shared_plugin_episode_actions_are_independent_of_song_likes() {
    let guard = IsolatedStateGuard::acquire();
    seed_capability_source(
        &guard,
        r#"
        let attempts = 0;
        const podcast = {id:"channel",name:"Channel"};
        export function search({kind}) {
            if (kind === "shows") return {shows:[podcast]};
            return {tracks:[{id:"song",name:"Song"},{id:"ep",name:"Episode",showId:"channel"}]};
        }
        export function likeEpisode({id,on}) {
            if (id !== "ep" || !on) throw new Error("wrong episode");
        }
        export function show() {return {show:podcast,episodes:[]}}
        export function subscribeShow({id,on}) {
            if (id !== "channel" || !on) throw new Error("wrong subscription");
            if (++attempts === 1) throw new Error("subscription rejected");
            podcast.subscribed = on;
        }
        "#,
    );
    let mut app = guard.start_viewport(1280., 800., Os::Windows, Idiom::Desktop);
    app.press("id:desktop-search-input").unwrap();
    app.press("text:one").unwrap();
    app.wait_for("text:Episode").unwrap();
    assert_eq!(app.screen().count("id:track-row-like").unwrap(), 1);
    app.press("id:track-row-like").unwrap();
    app.wait_until("episode persisted", GONE_TIMEOUT, |_| {
        PlaybackSession::load_from(guard.session_path())
            .is_ok_and(|s| s.liked_tracks.iter().any(|t| t.id == "ep"))
    })
    .unwrap();
    app.press("id:desktop-main-viewport >> text:播客").unwrap();
    app.wait_for("text:Channel").unwrap();
    app.press("text:Channel").unwrap();
    let subscribe = "id:desktop-main-viewport >> text:订阅播客";
    app.wait_for(subscribe).unwrap();
    app.press(subscribe).unwrap();
    app.wait_for("text:/subscription rejected/").unwrap();
    assert!(app.screen().matches(subscribe).unwrap());
    app.press(subscribe).unwrap();
    app.wait_for("id:desktop-main-viewport >> text:已订阅")
        .unwrap();
}

#[test]
fn shared_plugin_playlist_rejection_leaves_the_previous_state_and_allows_retry() {
    let guard = IsolatedStateGuard::acquire();
    seed_capability_source(
        &guard,
        r#"
        let attempts = 0;
        export function search({kind}) {
            return kind === "playlists" ? {playlists:[{id:"p",name:"Collection"}]} : {tracks:[]};
        }
        export function playlist() { return {id:"p",name:"Collection",mine:false,saved:false}; }
        export function savePlaylist({id, on}) {
            if (id !== "p" || !on) throw new Error("unexpected write");
            if (++attempts === 1) throw new Error("save was rejected");
        }
    "#,
    );
    let mut app = guard.start_viewport(1280., 800., Os::MacOs, Idiom::Desktop);
    app.press("id:desktop-search-input").unwrap();
    app.press("text:one").unwrap();
    app.press("id:desktop-main-viewport >> text:歌单").unwrap();
    app.wait_for("text:Collection").unwrap();
    app.press("text:Collection").unwrap();
    let save = "id:desktop-main-viewport >> text:收藏歌单";
    app.wait_for(save).unwrap();
    app.press(save).unwrap();
    app.wait_for("text:/save was rejected/").unwrap();
    assert!(app.screen().matches(save).unwrap());
    app.press(save).unwrap();
    app.wait_for("id:desktop-main-viewport >> text:已收藏歌单")
        .unwrap();
}

#[test]
fn shared_plugin_empty_tab_can_retry_and_uses_only_visible_items_for_paging() {
    let guard = IsolatedStateGuard::acquire();
    seed_capability_source(
        &guard,
        r#"
        let attempts = 0;
        export function album(){return {}}
        export function search({kind,offset}) {
            const albums = [{id:"a",name:"Related"}];
            if (kind === "albums") return {albums};
            if (++attempts <= 2) return {tracks:[],albums,more:true};
            if (offset !== attempts-3) throw new Error("wrong offset");
            return {tracks:[{id:String(offset),name:"Song "+offset}],albums,more:offset===0};
        }
        "#,
    );
    let mut app = guard.start_viewport(390., 844., Os::Android, Idiom::Phone);
    app.press("id:phone-search-btn").unwrap();
    app.press("text:one").unwrap();
    app.wait_for("未找到匹配结果").unwrap();
    assert!(!app.screen().matches("搜索失败").unwrap());
    app.press("text:专辑").unwrap();
    app.wait_for("text:Related").unwrap();
    app.press("text:单曲").unwrap();
    app.wait_for("未找到匹配结果").unwrap();
    app.press("role:button[重试]").unwrap();
    app.wait_for("text:Song 0").unwrap();
    app.wait_for("text:Song 1").unwrap();
    assert_eq!(app.screen().count("id:track-row").unwrap(), 2);
}

#[test]
fn shared_plugin_history_restores_terms_and_pages_without_duplicate_calls() {
    let guard = IsolatedStateGuard::acquire();
    seed_capability_source(
        &guard,
        r#"
        let calls=0;
        export function playlist(){return {}}
        export function search({query,kind,offset}){
            if(kind==="playlists") return {playlists:[{id:"p",name:"A collection"}]};
            return {tracks:[{id:String(offset),name:query+" call "+(++calls)}],more:offset===0};
        }
    "#,
    );
    let mut app = guard.start_viewport(1280., 800., Os::Linux, Idiom::Desktop);
    app.press("id:desktop-search-input").unwrap();
    app.press("text:one").unwrap();
    app.wait_for("id:track-row >> text:one call 1").unwrap();
    assert!(!app.screen().matches("id:track-row-like").unwrap());
    app.wait_for("id:track-row >> text:one call 2").unwrap();
    app.press("id:desktop-main-viewport >> text:歌单").unwrap();
    app.wait_for("text:A collection").unwrap();
    app.press("id:desktop-main-viewport >> text:单曲").unwrap();
    app.wait_for("text:one call 2").unwrap();
    app.type_text("id:desktop-search-input", "x").unwrap();
    app.submit("id:desktop-search-input").unwrap();
    app.wait_for("text:onex call 3").unwrap();
    app.wait_for("text:onex call 4").unwrap();
    app.press("id:desktop-back-btn").unwrap();
    app.wait_for("text:one call 2").unwrap();
    assert_eq!(app.screen().count("id:track-row").unwrap(), 2);
    app.press("id:desktop-forward-btn").unwrap();
    app.wait_for("text:onex call 4").unwrap();
    assert_eq!(app.screen().count("id:track-row").unwrap(), 2);
    app.submit("id:search-page-input").unwrap();
    app.wait_for("text:onex call 5").unwrap();
    app.wait_for("text:onex call 6").unwrap();
}

fn seed_plugin_search_history(guard: &IsolatedStateGuard) {
    let dir = guard.plugins_dir().join("history-search");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.json"),
        r#"{
        "id": "history-search", "name": "History Search", "version": "1.0.0",
        "main": "index.js", "permissions": {}
    }"#,
    )
    .unwrap();
    fs::write(
        dir.join("index.js"),
        r#"
let failed = false;
let pageFailed = false;
let requests = 0;
export function playlist() { return {}; }
export function suggest({ query }) { return [query, query + " 推荐", query + " 推荐"]; }
export async function search({ query, kind, offset }) {
    if (query === "slow") {
        await host.sleep(450);
        return { tracks: [{ id: "late", name: "Old result" }], more: true };
    }
    // Like Bilibili, playlist search can be empty even for a known video.
    if (kind === "playlists" && query.endsWith("歌单")) {
        return { playlists: [{ id: "pl", name: "Matched playlist" }] };
    }
    if (kind !== "tracks") return { [kind]: [], more: false };
    if (query === "pages") {
        if (offset === 0) return { tracks: [{ id: "1", name: "First " + (++requests) }], more: true };
        if (offset !== 1) throw new Error("unexpected offset");
        if (!pageFailed) {
            pageFailed = true;
            throw new Error("temporary next page failure");
        }
        return { tracks: [{ id: "1", name: "Duplicate" }, { id: "2", name: "Second" }] };
    }
    if (query === "retry" && !failed) {
        failed = true;
        throw new Error("temporary plugin failure");
    }
    return { tracks: [{ id: "result", name: "Found " + query, duration: 60000 }] };
}
"#,
    )
    .unwrap();
    PlaybackSession {
        active_source_id: "history-search".into(),
        recent_searches: vec!["晴天".into(), "雨天".into(), "retry".into()],
        ..Default::default()
    }
    .save_to(guard.session_path())
    .unwrap();
}

#[test]
fn plugin_history_search_starts_with_tracks_from_both_desktop_entries() {
    let guard = IsolatedStateGuard::acquire();
    seed_plugin_search_history(&guard);
    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.press("id:nav-search").unwrap();
    app.press("id:desktop-search-suggestions >> text:晴天")
        .unwrap();
    app.wait_for("id:track-row >> text:Found 晴天").unwrap();

    for sidebar in [false, true] {
        app.press("id:desktop-main-viewport >> text:歌单").unwrap();
        app.wait_for("未找到匹配结果").unwrap();
        if sidebar {
            app.press("id:desktop-search-clear").unwrap();
            app.press("id:desktop-search-input").unwrap();
            app.press("id:desktop-search-suggestions >> text:晴天")
                .unwrap();
        } else {
            app.clear("id:search-page-input").unwrap();
            app.wait_for("id:desktop-main-viewport >> text:最近搜索")
                .unwrap();
            app.press("id:desktop-main-viewport >> text:晴天").unwrap();
        }
        app.wait_for("id:track-row >> text:Found 晴天").unwrap();
    }
}

#[test]
fn plugin_history_search_ignores_the_previous_request_after_clearing() {
    let guard = IsolatedStateGuard::acquire();
    seed_plugin_search_history(&guard);
    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.type_text("id:desktop-search-input", "slow").unwrap();
    app.submit("id:desktop-search-input").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:“slow”")
        .unwrap();
    app.press("id:search-page-clear").unwrap();
    app.press("id:desktop-main-viewport >> text:晴天").unwrap();
    app.wait_for("id:track-row >> text:Found 晴天").unwrap();
    app.wait(Duration::from_millis(500)).unwrap();
    assert_eq!(app.screen().count("id:track-row").unwrap(), 1);
    assert!(!app.screen().matches("text:Old result").unwrap());
    assert!(!app.screen().matches("id:search-load-more-btn").unwrap());
}

#[test]
fn plugin_history_search_distinguishes_failure_from_empty_results() {
    let guard = IsolatedStateGuard::acquire();
    seed_plugin_search_history(&guard);
    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.press("id:desktop-search-input").unwrap();
    app.press("id:desktop-search-suggestions >> text:retry")
        .unwrap();
    app.wait_for("搜索失败").unwrap();
    assert!(!app.screen().matches("未找到匹配结果").unwrap());
    app.press("role:button[重试]").unwrap();
    app.wait_for("id:track-row >> text:Found retry").unwrap();
    assert!(!app.screen().matches("搜索失败").unwrap());
}

#[test]
fn plugin_history_search_keyboard_selection_and_sidebar_draft() {
    let guard = IsolatedStateGuard::acquire();
    seed_plugin_search_history(&guard);
    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.press("id:desktop-search-input").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:晴天")
        .unwrap();
    app.press_key("down").unwrap();
    app.press_key("down").unwrap();
    app.press_key("enter").unwrap();
    app.wait_for("id:track-row >> text:Found 雨天").unwrap();
    assert_eq!(
        app.screen().input_text("id:desktop-search-input").unwrap(),
        Some("雨天")
    );

    app.type_text("id:desktop-search-input", "新").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:搜索“雨天新”")
        .unwrap();
    assert!(
        app.screen()
            .matches("id:desktop-main-viewport >> text:“雨天”")
            .unwrap()
    );
    assert!(
        !app.screen()
            .matches("id:desktop-search-suggestions >> text:最近搜索")
            .unwrap()
    );
    app.press("id:desktop-search-suggestions >> text:搜索“雨天新”")
        .unwrap();
    app.wait_for("id:track-row >> text:Found 雨天新").unwrap();
    app.press("id:desktop-main-viewport >> text:歌单").unwrap();
    app.wait_for("未找到匹配结果").unwrap();
    app.type_text("id:desktop-search-input", "歌单").unwrap();
    app.submit("id:desktop-search-input").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Matched playlist")
        .unwrap();
}

#[test]
fn plugin_history_search_ime_and_dismissal_keep_suggestions_in_the_sidebar() {
    let guard = IsolatedStateGuard::acquire();
    seed_plugin_search_history(&guard);
    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.press("id:nav-search").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:最近搜索")
        .unwrap();
    app.press_key("down").unwrap();
    app.compose("id:desktop-search-input", "qing").unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();
    app.type_text("id:desktop-search-input", "晴").unwrap();
    let item = "id:desktop-search-suggestions >> text:晴 推荐";
    app.wait_for(item).unwrap();
    assert_eq!(app.screen().count(item).unwrap(), 1);
    assert!(
        !app.screen()
            .matches("id:desktop-main-viewport >> text:搜索建议")
            .unwrap()
    );
    app.type_text("id:desktop-search-input", "天").unwrap();
    app.press_key("escape").unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();
    app.wait(Duration::from_millis(350)).unwrap();
    assert!(
        !app.screen()
            .matches("id:desktop-search-suggestions")
            .unwrap()
    );
    assert!(!app.screen().matches("text:晴天 推荐").unwrap());
}

#[test]
fn plugin_history_search_submit_cancels_debounce_and_page_retry_preserves_tracks() {
    let guard = IsolatedStateGuard::acquire();
    seed_plugin_search_history(&guard);
    let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
    app.press("id:phone-search-btn").unwrap();
    app.type_text("id:search-page-input", "pages").unwrap();
    app.submit("id:search-page-input").unwrap();
    app.wait_for("id:track-row >> text:First 1").unwrap();
    // Auto-load near end attempts page 2, surfaces failure + Retry while preserving First 1,
    // and stops auto-retrying until the user presses Retry.
    app.wait_for("role:button[重试]").unwrap();
    app.wait(Duration::from_millis(350)).unwrap();
    assert!(
        app.screen()
            .matches("id:track-row >> text:First 1")
            .unwrap()
    );
    app.press("role:button[重试]").unwrap();
    app.wait_for("id:track-row >> text:Second").unwrap();
    assert_eq!(app.screen().count("id:track-row").unwrap(), 2);
    app.wait_for_gone("id:search-load-more-btn", GONE_TIMEOUT)
        .unwrap();
    app.press("id:search-page-clear").unwrap();
    app.press("text:pages").unwrap();
    app.wait_for("id:track-row >> text:First 2").unwrap();
    app.wait_for("id:track-row >> text:Second").unwrap();
}

#[test]
fn desktop_sidebar_search_focus_shows_recent_history() {
    let mut guard = IsolatedStateGuard::acquire();
    let plugin_dir = guard.make_temp_dir("sidebar-search-history-plugin");
    write_fixture_js_plugin(&plugin_dir);

    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-shell").unwrap();

    // Install & switch to fixture plugin supporting `suggest` + `search`.
    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-nav-plugins").unwrap();
    app.press("id:settings-nav-plugins").unwrap();
    app.wait_for("id:plugins-btn-github").unwrap();
    app.press("id:plugins-btn-github").unwrap();
    app.wait_for("id:install-plugin-input").unwrap();
    app.type_text("id:install-plugin-input", &plugin_dir.to_string_lossy())
        .unwrap();
    app.press("id:install-plugin-submit").unwrap();
    app.wait_for("id:confirm-plugin-install-btn").unwrap();
    app.press("id:confirm-plugin-install-btn").unwrap();
    app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
        .unwrap();
    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();

    app.press("id:desktop-source-switcher").unwrap();
    app.wait_for("Fixture Wave Music").unwrap();
    app.press("role:button[/Fixture Wave Music/]").unwrap();
    app.wait_for("Signal Drift").unwrap();

    // 1. Run a search so `recent_searches` contains "Signal Drift".
    app.type_text("id:desktop-search-input", "Signal").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();
    app.press("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:“Signal Drift”")
        .unwrap();

    // 2. Clear via `desktop-search-clear`, then click `desktop-search-input` ->
    //    floating popover must appear with recent search history ("最近搜索" + "Signal Drift").
    app.press("id:desktop-search-clear").unwrap();
    app.wait_for_gone("id:desktop-search-clear", GONE_TIMEOUT)
        .unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();

    app.press("id:desktop-search-input").unwrap();
    app.wait_for("id:desktop-search-suggestions").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:最近搜索")
        .unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();

    // 3. Dismiss via click-outside scrim, then click `desktop-search-input` again ->
    //    recent search history must reliably reopen.
    app.press("id:desktop-search-suggestions-scrim").unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();

    app.press("id:desktop-search-input").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:最近搜索")
        .unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();

    // 4. Typing shows live suggestions; backspacing/clearing back to empty while focused
    //    must smoothly fall back to recent search history instead of hiding the popover.
    app.type_text("id:desktop-search-input", "Signal").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:搜索建议")
        .unwrap();
    app.clear("id:desktop-search-input").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:最近搜索")
        .unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();

    // 5. Clicking a recent history item executes the search and dismisses the popover.
    app.press("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();
    app.wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:“Signal Drift”")
        .unwrap();

    // 6. Clearing then clicking the sidebar magnifying glass (`nav-search`) also opens history.
    app.press("id:desktop-search-clear").unwrap();
    app.wait_for_gone("id:desktop-search-clear", GONE_TIMEOUT)
        .unwrap();
    app.press("id:nav-search").unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:最近搜索")
        .unwrap();
    app.wait_for("id:desktop-search-suggestions >> text:Signal Drift")
        .unwrap();

    // 7. Cross-platform parity: verify the same shared sidebar search history flow on
    //    Windows & Linux desktop shells (reusing persisted `recent_searches` in session).
    drop(app);
    for os in [Os::Windows, Os::Linux] {
        let mut desktop = guard.start_viewport(1280.0, 800.0, os, Idiom::Desktop);
        desktop.wait_for("id:desktop-shell").unwrap();
        desktop.press("id:desktop-search-input").unwrap();
        desktop
            .wait_for("id:desktop-search-suggestions >> text:最近搜索")
            .unwrap();
        desktop
            .wait_for("id:desktop-search-suggestions >> text:Signal Drift")
            .unwrap();
        desktop
            .press("id:desktop-search-suggestions-scrim")
            .unwrap();
        desktop
            .wait_for_gone("id:desktop-search-suggestions", GONE_TIMEOUT)
            .unwrap();
        desktop.press("id:desktop-search-input").unwrap();
        desktop
            .wait_for("id:desktop-search-suggestions >> text:Signal Drift")
            .unwrap();
    }

    // 8. Mobile/tablet parity (Android Phone & iPad): inline `最近搜索` history is always
    //    restored on the shared Search page after clearing or backspacing to empty.
    for (w, h, os, idiom, search_btn) in [
        (
            390.0,
            844.0,
            Os::Android,
            Idiom::Phone,
            "id:phone-search-btn",
        ),
        (1024.0, 768.0, Os::Ios, Idiom::Pad, "id:pad-nav-search"),
    ] {
        let mut mobile = guard.start_viewport(w, h, os, idiom);
        mobile.wait_for(search_btn).unwrap();
        mobile.press(search_btn).unwrap();
        mobile.wait_for("id:search-page-input").unwrap();
        mobile.wait_for("text:最近搜索").unwrap();
        assert!(
            !mobile
                .screen()
                .matches("text:最近搜索的关键词会显示在这里。")
                .unwrap()
        );
        mobile.wait_for("text:Signal Drift").unwrap();
        mobile.type_text("id:search-page-input", "Signal").unwrap();
        mobile.wait_for("id:search-page-clear").unwrap();
        mobile.press("id:search-page-clear").unwrap();
        mobile
            .wait_for_gone("id:search-page-clear", GONE_TIMEOUT)
            .unwrap();
        mobile.wait_for("text:最近搜索").unwrap();
        mobile.wait_for("text:Signal Drift").unwrap();
    }
}

#[cfg(feature = "update")]
struct UpdateApiEnvGuard {
    prev: Option<std::ffi::OsString>,
}

#[cfg(feature = "update")]
impl UpdateApiEnvGuard {
    fn set(url: &str) -> Self {
        let key = nsh_app_music::state::updater::RELEASE_API_ENV;
        let prev = std::env::var_os(key);
        // SAFETY: Serialized by `IsolatedStateGuard` (`TEST_STATE_LOCK`) across all tests in this binary.
        unsafe {
            std::env::set_var(key, url);
        }
        Self { prev }
    }
}

#[cfg(feature = "update")]
impl Drop for UpdateApiEnvGuard {
    fn drop(&mut self) {
        let key = nsh_app_music::state::updater::RELEASE_API_ENV;
        // SAFETY: Serialized by `IsolatedStateGuard` (`TEST_STATE_LOCK`).
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[cfg(feature = "update")]
fn spawn_mock_release_server(
    tag: &str,
    notes: &str,
    expected_requests: usize,
) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock release server");
    let addr = listener.local_addr().expect("mock server addr");
    let base_url = format!("http://{addr}");
    let ver = tag.trim_start_matches('v');
    let body = serde_json::json!({
        "tag_name": tag,
        "name": format!("NSH Music {tag}"),
        "body": notes,
        "html_url": format!("{base_url}/releases/tag/{tag}"),
        "draft": false,
        "prerelease": false,
        "assets": [
            {
                "name": format!("NSH-Music-v{ver}-macos-arm64.app.tar.gz"),
                "browser_download_url": format!("{base_url}/download/macos.app.tar.gz"),
                "size": 24_000_000
            },
            {
                "name": format!("NSH-Music-v{ver}-macos-arm64.dmg"),
                "browser_download_url": format!("{base_url}/download/macos.dmg"),
                "size": 25_000_000
            },
            {
                "name": format!("NSH-Music-v{ver}-windows-x86_64-setup.exe"),
                "browser_download_url": format!("{base_url}/download/win-setup.exe"),
                "size": 16_000_000
            },
            {
                "name": format!("NSH-Music-v{ver}-linux-x86_64.AppImage"),
                "browser_download_url": format!("{base_url}/download/linux.AppImage"),
                "size": 23_000_000
            },
            {
                "name": format!("NSH-Music-v{ver}-android-arm64-v8a.apk"),
                "browser_download_url": format!("{base_url}/download/android.apk"),
                "size": 67_000_000
            },
            {
                "name": "SHA256SUMS.txt",
                "browser_download_url": format!("{base_url}/download/SHA256SUMS.txt"),
                "size": 512
            }
        ]
    })
    .to_string();

    let handle = std::thread::spawn(move || {
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    (format!("{base_url}/releases/latest"), handle)
}

#[cfg(feature = "update")]
fn spawn_mock_rate_limited_release_server(
    expected_requests: usize,
) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock 403 server");
    let addr = listener.local_addr().expect("mock 403 server addr");
    let base_url = format!("http://{addr}");
    let body = r#"{"message":"API rate limit exceeded"}"#;

    let handle = std::thread::spawn(move || {
        for _ in 0..expected_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    (format!("{base_url}/releases/latest"), handle)
}

#[cfg(feature = "update")]
#[test]
fn app_update_check_flows_across_desktop_pad_and_phone() {
    let guard = IsolatedStateGuard::acquire();

    // 1. Update-available flow across Desktop, Pad, and Phone (3 checks total).
    let (api_url, server) =
        spawn_mock_release_server("v99.0.0", "Added direct desktop self-update.", 3);
    let _env_guard = UpdateApiEnvGuard::set(&api_url);

    // 1a. Desktop Settings child window -> About -> Check for Updates -> Software Update modal.
    {
        let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
        app.wait_for("id:desktop-shell").unwrap();
        app.press("id:nav-settings").unwrap();
        app.wait_for("id:settings-nav-about").unwrap();
        app.press("id:settings-nav-about").unwrap();
        app.wait_for("id:about-check-update-btn").unwrap();

        app.press("id:about-check-update-btn").unwrap();
        app.wait_for("id:app-update-modal").unwrap();
        assert_eq!(
            app.screen().count("id:app-update-modal").unwrap(),
            1,
            "AppUpdate modal must render only in the originating Settings window"
        );
        app.wait_for("id:app-update-version-badge >> text:/99\\.0\\.0/")
            .unwrap();
        app.wait_for("id:app-update-modal >> text:Added direct desktop self-update.")
            .unwrap();
        app.wait_for("id:app-update-primary-btn").unwrap();

        // Dismiss modal -> About button keeps the discovered update badge and reopens immediately.
        app.press("id:app-update-later-btn").unwrap();
        app.wait_for_gone("id:app-update-modal", GONE_TIMEOUT)
            .unwrap();
        app.wait_for("id:about-check-update-btn >> text:/99\\.0\\.0/")
            .unwrap();
        app.press("id:about-check-update-btn").unwrap();
        app.wait_for("id:app-update-modal").unwrap();
        assert_eq!(
            app.screen().count("id:app-update-modal").unwrap(),
            1,
            "AppUpdate modal must render only in the originating Settings window"
        );
    }

    // 1b. Pad (1024x768) Settings -> About -> touch-sized check button & modal.
    {
        let mut pad = guard.start_viewport(1024.0, 768.0, Os::Ios, Idiom::Pad);
        pad.wait_for("id:pad-nav-settings").unwrap();
        pad.press("id:pad-nav-settings").unwrap();
        pad.wait_for("id:settings-nav-about").unwrap();
        pad.press("id:settings-nav-about").unwrap();
        pad.wait_for("id:about-check-update-btn").unwrap();
        assert!(
            check_min_touch_targets(&pad, &["about-check-update-btn"]).is_empty(),
            "Pad about-check-update-btn must meet >= 44pt touch target"
        );
        pad.press("id:about-check-update-btn").unwrap();
        pad.wait_for("id:app-update-modal").unwrap();
        pad.wait_for("id:app-update-version-badge >> text:/99\\.0\\.0/")
            .unwrap();
    }

    // 1c. Phone (390x844, Android) Settings -> About -> bottom sheet modal & Level-1 badge.
    {
        let mut phone = guard.start_viewport(390.0, 844.0, Os::Android, Idiom::Phone);
        phone.wait_for("id:tab-settings").unwrap();
        phone.press("id:tab-settings").unwrap();
        phone.wait_for("id:phone-settings-about").unwrap();
        phone.press("id:phone-settings-about").unwrap();
        phone.wait_for("id:about-check-update-btn").unwrap();
        assert!(
            check_min_touch_targets(&phone, &["about-check-update-btn"]).is_empty(),
            "Phone about-check-update-btn must meet >= 44pt touch target"
        );
        phone.press("id:about-check-update-btn").unwrap();
        phone.wait_for("id:app-update-modal").unwrap();
        phone.wait_for("id:app-update-primary-btn").unwrap();
        assert!(
            check_min_touch_targets(&phone, &["app-update-primary-btn", "app-update-later-btn"])
                .is_empty(),
            "Phone update modal buttons must meet >= 44pt touch targets"
        );
        phone.press("id:app-update-later-btn").unwrap();
        phone
            .wait_for_gone("id:app-update-modal", GONE_TIMEOUT)
            .unwrap();
        phone.press("id:phone-back-btn").unwrap();
        phone
            .wait_for("id:phone-settings-about >> text:/99\\.0\\.0/")
            .unwrap();
    }

    drop(_env_guard);
    let _ = server.join();

    // 2. Up-to-date flow: current version reported -> toast shown, modal stays closed.
    let current_tag = format!("v{}", env!("CARGO_PKG_VERSION"));
    let (up_to_date_url, up_to_date_server) =
        spawn_mock_release_server(&current_tag, "Current release", 1);
    let _env_guard_2 = UpdateApiEnvGuard::set(&up_to_date_url);
    {
        let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
        app.wait_for("id:desktop-shell").unwrap();
        app.press("id:nav-settings").unwrap();
        app.wait_for("id:settings-nav-about").unwrap();
        app.press("id:settings-nav-about").unwrap();
        app.wait_for("id:about-check-update-btn").unwrap();
        app.press("id:about-check-update-btn").unwrap();
        app.wait_for("id:toast-overlay-settings >> text:/当前已是最新版本/")
            .unwrap();
        assert!(
            !app.screen()
                .matches("id:toast-overlay-main >> text:/当前已是最新版本/")
                .unwrap(),
            "up-to-date toast triggered in Settings must not appear in Main window"
        );
        assert_eq!(
            app.screen().count("text:/当前已是最新版本/").unwrap(),
            1,
            "up-to-date toast must render once in Settings without duplicating into Main"
        );
        assert!(
            !app.screen().matches("id:app-update-modal").unwrap(),
            "up-to-date check must not open the update modal"
        );
    }
    drop(_env_guard_2);
    let _ = up_to_date_server.join();
}

#[cfg(not(feature = "update"))]
#[test]
fn app_update_ui_removed_when_update_feature_disabled() {
    let guard = IsolatedStateGuard::acquire();

    // Desktop Settings -> About renders version without the check-for-updates button.
    {
        let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
        app.wait_for("id:desktop-shell").unwrap();
        app.press("id:nav-settings").unwrap();
        app.wait_for("id:settings-nav-about").unwrap();
        app.press("id:settings-nav-about").unwrap();
        app.wait_for(&format!(
            "id:settings-detail-pane >> text:v{}",
            env!("CARGO_PKG_VERSION")
        ))
        .unwrap();
        assert!(
            !app.screen().matches("id:about-check-update-btn").unwrap(),
            "about-check-update-btn must not render when `update` feature is disabled"
        );
    }

    // Phone Settings -> About list row and detail page render version without update controls.
    {
        let mut phone = guard.start_viewport(390.0, 844.0, Os::Android, Idiom::Phone);
        phone.wait_for("id:tab-settings").unwrap();
        phone.press("id:tab-settings").unwrap();
        phone
            .wait_for(&format!(
                "id:phone-settings-about >> text:v{}",
                env!("CARGO_PKG_VERSION")
            ))
            .unwrap();
        phone.press("id:phone-settings-about").unwrap();
        phone.wait_for("id:phone-settings-detail").unwrap();
        assert!(
            !phone.screen().matches("id:about-check-update-btn").unwrap(),
            "Phone about-check-update-btn must not render when `update` feature is disabled"
        );
    }
}

#[test]
fn desktop_macos_lx_style_multiline_plugin_settings_and_save() {
    let mut guard = IsolatedStateGuard::acquire();
    let plugin_dir = guard.make_temp_dir("lx-style-multiline");
    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
            "id": "lx-fixture",
            "name": "LX Fixture",
            "version": "0.1.0",
            "main": "index.js",
            "playback": "stream",
            "permissions": { "network": ["*"] },
            "settings": [
                {
                    "key": "scriptUrls",
                    "label": "Source script URLs",
                    "help": "One or more LX Music custom source .js links, separated by new lines."
                },
                {
                    "key": "script",
                    "label": "Source script (pasted)",
                    "help": "Optional. Paste a script here."
                },
                {
                    "key": "platform",
                    "label": "Catalog",
                    "help": "wy, tx, or empty for both."
                }
            ]
        }"#,
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("index.js"),
        r#"
        export async function setSetting({ key, value }) {
            host.storage.set(`saved:${key}`, String(value || ""));
        }
        export async function home() {
            const urls = host.setting("scriptUrls") || host.storage.get("saved:scriptUrls") || "";
            return {
                title: "LX Fixture",
                sections: [
                    {
                        title: urls ? `Loaded: ${urls}` : "No source yet",
                        tracks: [
                            {
                                id: "lx-1",
                                name: "Mac Verify Song",
                                artists: [{ id: "a1", name: "Tester" }],
                                duration: 180000
                            }
                        ]
                    }
                ]
            };
        }
        export async function stream({ id, quality }) {
            return { url: "https://example.invalid/" + id + ".flac", type: "flac", quality };
        }
        "#,
    )
    .unwrap();

    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-shell").unwrap();

    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-nav-plugins").unwrap();
    app.press("id:settings-nav-plugins").unwrap();
    app.wait_for("id:plugins-btn-github").unwrap();

    app.press("id:plugins-btn-github").unwrap();
    app.wait_for("id:install-plugin-input").unwrap();
    app.type_text("id:install-plugin-input", &plugin_dir.to_string_lossy())
        .unwrap();
    app.press("id:install-plugin-submit").unwrap();
    app.wait_for("id:confirm-plugin-install-btn").unwrap();
    app.press("id:confirm-plugin-install-btn").unwrap();
    app.wait_for_gone("id:confirm-plugin-install-btn", GONE_TIMEOUT)
        .unwrap();

    // Plugins list shows standardized card info and keeps custom plugin settings off the list.
    app.wait_for("id:plugin-card-lx-fixture").unwrap();
    app.wait_for("id:plugin-card-detail-lx-fixture").unwrap();
    assert!(
        !app.screen()
            .matches("id:plugin-setting-lx-fixture-scriptUrls")
            .unwrap(),
        "custom plugin settings should live in the deeper plugin detail page, not inline on the list"
    );

    // Drill into the deeper Plugin Detail page and verify multiline/single-line custom settings.
    app.press("id:plugin-card-detail-lx-fixture").unwrap();
    app.wait_for("id:plugin-detail-back-btn").unwrap();
    app.wait_for("id:plugin-setting-lx-fixture-scriptUrls")
        .unwrap();
    app.wait_for("id:plugin-setting-lx-fixture-script").unwrap();
    app.wait_for("id:plugin-setting-lx-fixture-platform")
        .unwrap();

    let (_, _, urls_w, urls_h) = node_bounds(&app, "plugin-setting-lx-fixture-scriptUrls").unwrap();
    let (_, _, script_w, script_h) = node_bounds(&app, "plugin-setting-lx-fixture-script").unwrap();
    let (_, _, plat_w, plat_h) = node_bounds(&app, "plugin-setting-lx-fixture-platform").unwrap();
    assert!(
        urls_w >= 160.0 && urls_h >= 84.0,
        "scriptUrls should render as a multiline input on macOS, got {urls_w}x{urls_h}"
    );
    assert!(
        script_w >= 160.0 && script_h >= 84.0,
        "script should render as a multiline input on macOS, got {script_w}x{script_h}"
    );
    assert!(
        plat_w >= 160.0 && plat_h <= 44.0,
        "platform should stay single-line on macOS, got {plat_w}x{plat_h}"
    );

    // Back button exits cleanly to the Plugins list.
    app.press("id:plugin-detail-back-btn").unwrap();
    app.wait_for_gone("id:plugin-detail-back-btn", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:plugin-card-lx-fixture").unwrap();

    // Switch to LX Fixture BEFORE configuring scriptUrls so Home caches `"No source yet"`.
    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();
    app.press("id:desktop-source-switcher").unwrap();
    app.wait_for("LX Fixture").unwrap();
    app.press("role:button[/LX Fixture/]").unwrap();
    app.wait_for("No source yet").unwrap();

    // Re-open Settings -> Plugins -> LX Fixture detail while LX Fixture is active, enter scriptUrls,
    // save, and verify the already-active Home view refreshes automatically without switching sources.
    app.press("id:nav-settings").unwrap();
    app.wait_for("id:settings-nav-plugins").unwrap();
    app.press("id:settings-nav-plugins").unwrap();
    app.wait_for("id:plugin-card-detail-lx-fixture").unwrap();
    app.press("id:plugin-card-detail-lx-fixture").unwrap();
    app.wait_for("id:plugin-setting-lx-fixture-scriptUrls")
        .unwrap();
    app.type_text(
        "id:plugin-setting-lx-fixture-scriptUrls",
        "https://cdn.example/lx-source.js",
    )
    .unwrap();
    app.wait_for("id:plugin-settings-save-lx-fixture").unwrap();
    app.press("id:plugin-settings-save-lx-fixture").unwrap();
    app.wait_for_gone("id:plugin-settings-save-lx-fixture", GONE_TIMEOUT)
        .unwrap();

    app.press_window_close("settings").unwrap();
    app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
        .unwrap();

    app.wait_for("Loaded: https://cdn.example/lx-source.js")
        .unwrap();
    app.wait_for("Mac Verify Song").unwrap();
    drop(app);

    // Phone viewport: verify Level-2 Plugins list shows only standard card content and tapping
    // `设置 ›` pushes Level-3 `Route::PluginDetail` with `<` back navigation.
    let mut phone = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
    phone.wait_for("id:shell-phone").unwrap();
    phone.press("id:tab-settings").unwrap();
    phone.wait_for("id:phone-settings-plugins").unwrap();
    phone.press("id:phone-settings-plugins").unwrap();
    phone.wait_for("id:phone-settings-detail").unwrap();
    phone.wait_for("id:plugin-card-lx-fixture").unwrap();
    phone.wait_for("id:plugin-card-detail-lx-fixture").unwrap();
    assert!(
        !phone
            .screen()
            .matches("id:plugin-setting-lx-fixture-scriptUrls")
            .unwrap(),
        "Phone Plugins list must hide inline custom settings"
    );

    phone.press("id:plugin-card-detail-lx-fixture").unwrap();
    phone.wait_for("id:plugin-detail-page").unwrap();
    phone
        .wait_for("id:phone-header >> text:LX Fixture")
        .unwrap();
    phone
        .wait_for("id:plugin-setting-lx-fixture-scriptUrls")
        .unwrap();

    phone.press("id:phone-back-btn").unwrap();
    phone
        .wait_for_gone("id:plugin-detail-page", GONE_TIMEOUT)
        .unwrap();
    phone.wait_for("id:phone-settings-detail").unwrap();
    phone.wait_for("id:plugin-card-lx-fixture").unwrap();
}

#[test]
fn desktop_popups_scoped_to_originating_window_without_duplication() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("popup-window-wav");
    write_fixture_local_wavs(&music_dir);

    #[cfg(feature = "update")]
    let (rate_limit_url, server) = spawn_mock_rate_limited_release_server(1);
    #[cfg(feature = "update")]
    let _env_guard = UpdateApiEnvGuard::set(&rate_limit_url);

    // 1. Desktop (1280x800, macOS) with BOTH Main and Settings windows open:
    //    - Update failure (403 Forbidden) triggered in Settings -> toast ONLY in Settings (when `update` enabled).
    //    - Local scan triggered in Main while Settings stays open -> toast ONLY in Main.
    //    - Modal opened in Settings -> closing Settings dismisses it without leaking into Main.
    //    - Modal opened in Main while Settings is open -> closing Settings keeps Main's modal open.
    {
        let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
        app.wait_for("id:desktop-shell").unwrap();
        app.press("id:nav-settings").unwrap();
        app.wait_for("id:settings-nav-about").unwrap();
        app.press("id:settings-nav-about").unwrap();

        // 1a. Settings window toast (exact 403 rate limit reproduction): ONLY in Settings.
        #[cfg(feature = "update")]
        {
            app.wait_for("id:about-check-update-btn").unwrap();
            app.press("id:about-check-update-btn").unwrap();
            app.wait_for("id:toast-overlay-settings >> text:/检查更新失败/")
                .unwrap();
            assert!(
                !app.screen()
                    .matches("id:toast-overlay-main >> text:/检查更新失败/")
                    .unwrap(),
                "Settings update-error toast must never render in Main window"
            );
            assert_eq!(
                app.screen().count("text:/检查更新失败/").unwrap(),
                1,
                "Settings update-error toast must appear only once across all windows"
            );
        }

        // 1b. Main window toast while Settings is ALSO open: ONLY in Main.
        app.on_open_dialog(vec![music_dir.clone()]).unwrap();
        app.press("id:desktop-main-viewport >> role:button[添加音乐文件夹]")
            .unwrap();
        app.wait_for("id:toast-overlay-main >> text:/扫描完成/")
            .unwrap();
        assert!(
            !app.screen()
                .matches("id:toast-overlay-settings >> text:/扫描完成/")
                .unwrap(),
            "Main local-scan toast must never render in Settings window"
        );
        assert_eq!(
            app.screen().count("text:/扫描完成/").unwrap(),
            1,
            "Main local-scan toast must appear only once across all windows"
        );

        // 1c. Modal opened inside Settings stays strictly in Settings and never leaks to Main on close.
        app.press("id:settings-nav-plugins").unwrap();
        app.wait_for("id:plugins-btn-github").unwrap();
        app.press("id:plugins-btn-github").unwrap();
        app.wait_for("id:install-plugin-input").unwrap();
        assert_eq!(
            app.screen().count("id:install-plugin-input").unwrap(),
            1,
            "InstallPlugin modal opened from Settings must render once"
        );
        app.press_window_close("settings").unwrap();
        app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
            .unwrap();
        app.wait_for_gone("id:install-plugin-input", GONE_TIMEOUT)
            .unwrap();

        // 1d. Modal opened from Main while Settings is open belongs to Main and survives Settings close.
        app.press("id:nav-settings").unwrap();
        app.wait_for("id:settings-sidebar").unwrap();
        app.press("id:desktop-source-switcher").unwrap();
        app.wait_for("role:button[安装插件]").unwrap();
        app.press("role:button[安装插件]").unwrap();
        app.wait_for("id:install-plugin-input").unwrap();
        assert_eq!(
            app.screen().count("id:install-plugin-input").unwrap(),
            1,
            "InstallPlugin modal opened from Main SourceSwitcher must render once"
        );
        app.press_window_close("settings").unwrap();
        app.wait_for_gone("id:settings-sidebar", GONE_TIMEOUT)
            .unwrap();
        assert!(
            app.screen().matches("id:install-plugin-input").unwrap(),
            "Main-owned InstallPlugin modal must stay open after closing Settings window"
        );
        app.press("role:button[取消]").unwrap();
        app.wait_for_gone("id:install-plugin-input", GONE_TIMEOUT)
            .unwrap();
    }

    #[cfg(feature = "update")]
    {
        drop(_env_guard);
        let _ = server.join();
    }

    // 2. Narrow desktop viewport (< 900pt where detect_device_form() returns Pad) on macOS:
    //    Settings child window + InstallPlugin modal must still render ONCE without duplication.
    {
        let mut app = guard.start_viewport(800.0, 700.0, Os::MacOs, Idiom::Desktop);
        app.wait_for("id:pad-nav-settings").unwrap();
        app.press("id:pad-nav-settings").unwrap();
        app.wait_for("id:settings-nav-plugins").unwrap();
        app.press("id:settings-nav-plugins").unwrap();
        app.wait_for("id:plugins-btn-github").unwrap();
        app.press("id:plugins-btn-github").unwrap();
        app.wait_for("id:install-plugin-input").unwrap();
        assert_eq!(
            app.screen().count("id:install-plugin-input").unwrap(),
            1,
            "InstallPlugin modal must render once even on a narrow desktop window"
        );
    }
}

#[test]
fn desktop_player_bar_responsive_and_phone_secondary_header_dedup() {
    let guard = IsolatedStateGuard::acquire();

    // 1. Desktop player bar stays completely unclipped across narrow/short/wide viewports
    //    both with the sidebar expanded and collapsed.
    for (w, h) in [
        (900.0_f32, 600.0_f32),
        (1040.0, 700.0),
        (1120.0, 760.0),
        (1280.0, 800.0),
    ] {
        let mut app = guard.start_viewport(w, h, Os::MacOs, Idiom::Desktop);
        app.wait_for("id:player-bar").unwrap();
        app.wait_for("id:desktop-expand-btn").unwrap();

        for collapsed in [false, true] {
            if collapsed {
                app.press("id:desktop-sidebar-toggle").unwrap();
                std::thread::sleep(Duration::from_millis(80));
            }
            let (bar_x, bar_y, bar_w, bar_h) = node_bounds(&app, "player-bar").unwrap();
            assert!(
                bar_x + bar_w <= w + 0.5 && bar_y + bar_h <= h + 0.5,
                "player-bar overflow at {w}x{h} (collapsed={collapsed}): bar=({bar_x:.1},{bar_y:.1},{bar_w:.1}x{bar_h:.1})"
            );
            for tid in [
                "desktop-now-playing-trigger",
                "desktop-shuffle-btn",
                "desktop-prev-btn",
                "desktop-next-btn",
                "desktop-repeat-btn",
                "desktop-lyrics-btn",
                "desktop-queue-btn",
                "desktop-mute-btn",
                "desktop-expand-btn",
            ] {
                let (x, y, cw, ch) = node_bounds(&app, tid).unwrap_or_else(|e| {
                    panic!("missing {tid} at {w}x{h} (collapsed={collapsed}): {e}")
                });
                assert!(
                    x >= bar_x - 0.5
                        && x + cw <= bar_x + bar_w + 0.5
                        && y >= bar_y - 0.5
                        && y + ch <= bar_y + bar_h + 0.5,
                    "{tid} clipped at {w}x{h} (collapsed={collapsed}): item=({x:.1},{y:.1},{cw:.1}x{ch:.1}) bar=({bar_x:.1},{bar_y:.1},{bar_w:.1}x{bar_h:.1})"
                );
            }
            let (rep_x, _, rep_w, _) = node_bounds(&app, "desktop-repeat-btn").unwrap();
            let (lyr_x, _, _, _) = node_bounds(&app, "desktop-lyrics-btn").unwrap();
            assert!(
                rep_x + rep_w <= lyr_x + 0.5,
                "transport collides with right utilities at {w}x{h} (collapsed={collapsed}): repeat_right={:.1} lyrics_left={:.1}",
                rep_x + rep_w,
                lyr_x
            );
        }
    }

    // 2. Phone secondary pages must never duplicate the top navigation bar title inside the body,
    //    and mobile toasts must render centered at the top of the screen.
    #[cfg(feature = "update")]
    let current_tag = format!("v{}", env!("CARGO_PKG_VERSION"));
    #[cfg(feature = "update")]
    let (up_to_date_url, server) = spawn_mock_release_server(&current_tag, "Up to date", 1);
    #[cfg(feature = "update")]
    let _env_guard = UpdateApiEnvGuard::set(&up_to_date_url);
    {
        let mut app = guard.start_viewport(390.0, 844.0, Os::Ios, Idiom::Phone);
        app.wait_for("id:shell-phone").unwrap();
        app.press("id:tab-settings").unwrap();
        app.wait_for("id:phone-settings-list").unwrap();

        for (row_id, title) in [
            ("phone-settings-about", "关于"),
            ("phone-settings-general", "通用"),
            ("phone-settings-playback", "播放"),
            ("phone-settings-cache", "缓存"),
            ("phone-settings-experiments", "实验性功能"),
            ("phone-settings-plugins", "插件"),
        ] {
            app.press(&format!("id:{row_id}")).unwrap();
            app.wait_for("id:phone-settings-detail").unwrap();
            app.wait_for(&format!("id:phone-header >> text:{title}"))
                .unwrap();
            assert_eq!(
                app.screen()
                    .count(&format!("id:phone-main-viewport >> text:{title}"))
                    .unwrap(),
                0,
                "Phone settings detail `{row_id}` must not duplicate `{title}` inside body"
            );

            // Verify top-center mobile toast from About -> Check for Updates.
            #[cfg(feature = "update")]
            if row_id == "phone-settings-about" {
                app.press("id:about-check-update-btn").unwrap();
                app.wait_for("id:toast-overlay-main >> text:/当前已是最新版本/")
                    .unwrap();
                let (tx, ty, tw, _th) = node_bounds(&app, "toast-item").unwrap();
                let toast_cx = tx + tw * 0.5;
                assert!(
                    ty < 120.0,
                    "Mobile toast must appear near top of screen, got y={ty:.1}"
                );
                assert!(
                    (toast_cx - 195.0).abs() < 28.0,
                    "Mobile toast must be horizontally centered on 390pt viewport, got cx={toast_cx:.1}"
                );
            }

            app.press("id:phone-back-btn").unwrap();
            app.wait_for("id:phone-settings-list").unwrap();
        }

        // Library -> Liked Songs must not duplicate `我喜欢的音乐` inside body.
        app.press("id:tab-library").unwrap();
        app.wait_for("id:phone-main-viewport >> text:我喜欢的音乐")
            .unwrap();
        app.press("id:phone-main-viewport >> text:我喜欢的音乐")
            .unwrap();
        app.wait_for("id:phone-header >> text:我喜欢的音乐")
            .unwrap();
        assert_eq!(
            app.screen()
                .count("id:phone-main-viewport >> text:我喜欢的音乐")
                .unwrap(),
            0,
            "Phone Liked Songs page must not duplicate `我喜欢的音乐` inside body"
        );
    }

    #[cfg(feature = "update")]
    {
        drop(_env_guard);
        let _ = server.join();
    }
}

fn seed_long_paged_plugin(guard: &mut IsolatedStateGuard, wav_path: &Path) {
    let plugin_dir = guard.plugins_dir().join("long-paged");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
            "id": "long-paged",
            "name": "Long Paged Music",
            "version": "1.0.0",
            "main": "index.js",
            "permissions": {}
        }"#,
    )
    .unwrap();
    let wav_escaped = wav_path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let js = format!(
        r#"
const WAV_PATH = "{wav_escaped}";
function makeTracks(prefix, start, count, extra) {{
    const out = [];
    for (let i = 0; i < count; i++) {{
        const n = start + i;
        out.push(Object.assign({{
            id: prefix + "-" + n,
            name: prefix + " Track " + n,
            artists: [{{ id: "ar-1", name: "Band " + prefix }}],
            album: {{ id: "al-1", name: "Album " + prefix }},
            duration: 12000
        }}, extra || {{}}));
    }}
    return out;
}}
export async function home() {{
    return {{ title: "Long Home", sections: [] }};
}}
export async function liked({{ offset }}) {{
    if ((offset || 0) === 0) {{
        return {{ tracks: makeTracks("Liked", 1, 28), more: true }};
    }}
    return {{ tracks: makeTracks("Liked", 29, 4), more: false }};
}}
export async function search({{ query, kind, offset }}) {{
    if (kind !== "tracks") return {{ [kind]: [], more: false }};
    if ((offset || 0) === 0) {{
        return {{ tracks: makeTracks("Search", 1, 28), more: true }};
    }}
    return {{ tracks: makeTracks("Search", 29, 4), more: false }};
}}
export async function savedAlbums({{ offset }}) {{
    const mk = (start, count) => Array.from({{ length: count }}, (_, i) => ({{
        id: "alb-" + (start + i),
        name: "Saved Disc " + (start + i),
        artists: [{{ id: "ar-1", name: "Disc Artist" }}]
    }}));
    if ((offset || 0) === 0) {{
        return {{ albums: mk(1, 24), more: true }};
    }}
    return {{ albums: mk(25, 4), more: false }};
}}
export async function shows() {{
    return [{{ id: "sh-long", name: "Long Podcast", publisher: "Radio Lab", episodeCount: 32 }}];
}}
export async function show({{ id, offset }}) {{
    const base = {{ id: "sh-long", name: "Long Podcast", publisher: "Radio Lab", episodeCount: 32 }};
    if ((offset || 0) === 0) {{
        return {{ show: base, episodes: makeTracks("Ep", 1, 28, {{ showId: "sh-long" }}), more: true }};
    }}
    return {{ show: base, episodes: makeTracks("Ep", 29, 4, {{ showId: "sh-long" }}), more: false }};
}}
export async function stream() {{
    return {{ url: "file://" + WAV_PATH, type: "wav" }};
}}
"#
    );
    fs::write(plugin_dir.join("index.js"), js).unwrap();
    PlaybackSession {
        active_source_id: "long-paged".into(),
        ..Default::default()
    }
    .save_to(guard.session_path())
    .unwrap();
}

#[test]
fn desktop_scroll_to_bottom_auto_loads_long_paginated_lists() {
    use nsh_core::prelude::px;
    let mut guard = IsolatedStateGuard::acquire();
    let media_dir = guard.make_temp_dir("scroll-paged-media");
    let wav_path = media_dir.join("fixture.wav");
    write_minimal_wav(&wav_path);
    seed_long_paged_plugin(&mut guard, &wav_path);

    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-shell").unwrap();

    // 1. Liked Songs: page 1 (28 tracks) overflows viewport -> page 2 does NOT load at y=0,
    //    then scrolling near bottom auto-loads tracks 29..32 without clicking Load More.
    app.press("id:nav-liked").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Liked Track 1")
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:28 首歌曲")
        .unwrap();
    app.wait(Duration::from_millis(250)).unwrap();
    assert!(
        app.screen()
            .matches("id:desktop-main-viewport >> text:28 首歌曲")
            .unwrap(),
        "page 2 must not pre-fire while scrolled at top of a long 28-track Liked list"
    );

    app.scroll("id:desktop-main-viewport", px(1600.0)).unwrap();
    app.wait_for("id:desktop-main-viewport >> text:32 首歌曲")
        .unwrap();
    app.scroll("id:desktop-main-viewport", px(800.0)).unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Liked Track 32")
        .unwrap();
    app.wait_for_gone("id:liked-load-more-btn", GONE_TIMEOUT)
        .unwrap();

    // 2. Search Tracks: page 1 (28 tracks) -> scroll down auto-loads page 2 (32 tracks total).
    app.type_text("id:desktop-search-input", "long").unwrap();
    app.submit("id:desktop-search-input").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Search Track 1")
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:/28 首歌曲/")
        .unwrap();
    app.wait(Duration::from_millis(250)).unwrap();
    assert!(
        app.screen()
            .matches("id:desktop-main-viewport >> text:/28 首歌曲/")
            .unwrap(),
        "search page 2 must not load before scrolling near the bottom"
    );

    app.scroll("id:desktop-main-viewport", px(1600.0)).unwrap();
    app.wait_for("id:desktop-main-viewport >> text:/32 首歌曲/")
        .unwrap();
    app.wait_for_gone("id:search-load-more-btn", GONE_TIMEOUT)
        .unwrap();

    // 3. Saved Albums grid page (`page_scroll_paginated`): scroll near bottom auto-loads page 2.
    app.press("id:nav-saved-albums").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Saved Disc 1")
        .unwrap();
    app.wait(Duration::from_millis(250)).unwrap();
    assert!(
        !app.screen()
            .matches("id:desktop-main-viewport >> text:Saved Disc 28")
            .unwrap(),
        "saved albums page 2 must not load before scrolling down"
    );
    app.scroll("id:desktop-main-viewport", px(1600.0)).unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Saved Disc 28")
        .unwrap();
    app.wait_for_gone("id:saved-albums-load-more-btn", GONE_TIMEOUT)
        .unwrap();
}

#[test]
fn desktop_paginated_list_playback_continues_into_next_page() {
    use nsh_core::prelude::px;
    let mut guard = IsolatedStateGuard::acquire();
    let media_dir = guard.make_temp_dir("play-paged-media");
    let wav_path = media_dir.join("fixture.wav");
    write_minimal_wav(&wav_path);
    seed_long_paged_plugin(&mut guard, &wav_path);

    let mut app = guard.start_viewport(1280.0, 800.0, Os::MacOs, Idiom::Desktop);
    app.wait_for("id:desktop-shell").unwrap();

    // 1. Liked Songs: play from page 1 (28 tracks, page 2 NOT loaded yet), jump to track 28
    //    in the Queue panel (`play_from_queue`), verify AudioEngine proactively loads page 2
    //    (32 tracks in queue + synced to Liked page) and pressing Next plays `Liked Track 29`!
    app.press("id:nav-liked").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Liked Track 1")
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:28 首歌曲")
        .unwrap();
    app.press("id:desktop-main-viewport >> text:Liked Track 1")
        .unwrap();
    app.wait_for("id:player-bar >> text:Liked Track 1").unwrap();

    // Open Now Playing -> Queue panel, scroll queue to track 28 and jump to it.
    app.press("id:desktop-queue-btn").unwrap();
    app.wait_for("id:now-playing-overlay").unwrap();
    app.wait_for("id:now-playing-overlay >> text:/· 28/")
        .unwrap();
    app.scroll("id:now-playing-overlay", px(2000.0)).unwrap();
    app.wait_for("id:now-playing-overlay >> text:Liked Track 28")
        .unwrap();
    app.press("id:now-playing-overlay >> text:Liked Track 28")
        .unwrap();
    // Jumping to track 28 must keep continuation alive and auto-load page 2 (total 32)!
    app.wait_for("id:now-playing-overlay >> text:/· 32/")
        .unwrap();

    // Pressing Next at the end of page 1 must play `Liked Track 29` instead of stopping/wrapping.
    app.press("id:now-playing-overlay >> label:下一曲").unwrap();
    app.wait_for("id:player-bar >> text:Liked Track 29")
        .unwrap();

    // Close Now Playing and verify the Liked page UI was synced with page 2 (32 songs)!
    app.press_key("escape").unwrap();
    app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:32 首歌曲")
        .unwrap();

    // 2. Search Tracks: start playing page 1 (28 tracks), jump to track 28, press Next -> Search Track 29!
    app.type_text("id:desktop-search-input", "continue")
        .unwrap();
    app.submit("id:desktop-search-input").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Search Track 1")
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:/28 首歌曲/")
        .unwrap();
    app.press("id:desktop-main-viewport >> text:Search Track 1")
        .unwrap();
    app.wait_for("id:player-bar >> text:Search Track 1")
        .unwrap();

    app.press("id:desktop-queue-btn").unwrap();
    app.wait_for("id:now-playing-overlay").unwrap();
    app.wait_for("id:now-playing-overlay >> text:/· 28/")
        .unwrap();
    app.scroll("id:now-playing-overlay", px(2000.0)).unwrap();
    app.wait_for("id:now-playing-overlay >> text:Search Track 28")
        .unwrap();
    app.press("id:now-playing-overlay >> text:Search Track 28")
        .unwrap();
    app.wait_for("id:now-playing-overlay >> text:/· 32/")
        .unwrap();
    app.press("id:now-playing-overlay >> label:下一曲").unwrap();
    app.wait_for("id:player-bar >> text:Search Track 29")
        .unwrap();

    // 3. Podcast Show: play from show detail (28 episodes on page 1), jump to episode 28, press Next -> Ep Track 29!
    app.press_key("escape").unwrap();
    app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
        .unwrap();
    app.press("id:nav-podcasts").unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Long Podcast")
        .unwrap();
    app.press("id:desktop-main-viewport >> text:Long Podcast")
        .unwrap();
    app.wait_for("id:desktop-main-viewport >> text:Ep Track 1")
        .unwrap();
    app.press("id:desktop-main-viewport >> role:button[播放全部]")
        .unwrap();
    app.wait_for("id:player-bar >> text:Ep Track 1").unwrap();

    app.press("id:desktop-queue-btn").unwrap();
    app.wait_for("id:now-playing-overlay").unwrap();
    app.wait_for("id:now-playing-overlay >> text:/· 28/")
        .unwrap();
    app.scroll("id:now-playing-overlay", px(2000.0)).unwrap();
    app.wait_for("id:now-playing-overlay >> text:Ep Track 28")
        .unwrap();
    app.press("id:now-playing-overlay >> text:Ep Track 28")
        .unwrap();
    app.wait_for("id:now-playing-overlay >> text:/· 32/")
        .unwrap();
    app.press("id:now-playing-overlay >> label:下一曲").unwrap();
    app.wait_for("id:player-bar >> text:Ep Track 29").unwrap();
}

#[test]
fn cross_platform_title_bar_drag_pad_now_playing_and_settings_safe_area() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("cross-platform-safe-area");
    write_fixture_local_wavs(&music_dir);

    // 1. Desktop (macOS & Windows) resized to compact Pad (`760x720`) and Phone (`480x720`)
    // with hidden titlebar (`title_bar.top > 0`, `safe_area = 0`):
    // - Compact window drag strip covers `[title_bar.left .. width - title_bar.right] x [0 .. title_bar.top]`.
    // - Pad & Phone header controls sit strictly below `title_bar.top` (never blocked by drag strip).
    // - Now Playing Pad layout clears `title_bar.top` and mounts its own drag strip.
    for (label, desktop_os, tb_top, tb_left, tb_right) in [
        ("macOS", Os::MacOs, 44.0_f32, 76.0_f32, 0.0_f32),
        ("Windows", Os::Windows, 40.0_f32, 0.0_f32, 138.0_f32),
        (
            "Linux/HarmonyOS-PC",
            Os::Linux,
            44.0_f32,
            0.0_f32,
            136.0_f32,
        ),
    ] {
        let mut app = guard.start_viewport_with_env(
            760.0,
            720.0,
            desktop_os,
            Idiom::Desktop,
            Edges::default(),
            Points(0.0),
            true,
        );
        app.wait_for("id:shell-pad-landscape").unwrap();
        let main_win_root = app
            .screen()
            .commands()
            .iter()
            .find_map(|(id, cmd)| match cmd {
                nsh_core::Command::Desktop(box_cmd) => match box_cmd.as_ref() {
                    nsh_core::desktop::DesktopCommand::OpenWindow(open)
                        if open.options.id == "main" =>
                    {
                        Some(*id)
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("main desktop window root");
        app.engine().control().dispatch_event(
            main_win_root,
            nsh_core::EventKind::Window,
            nsh_core::EventPayload::Window(Box::new(nsh_core::desktop::WindowEvent::TitleBar(
                Edges {
                    top: Points(tb_top),
                    right: Points(tb_right),
                    bottom: Points(0.0),
                    left: Points(tb_left),
                },
            ))),
        );
        app.wait_for("id:compact-window-drag-strip").unwrap();

        let (drag_x, drag_y, drag_w, drag_h) =
            node_bounds(&app, "compact-window-drag-strip").unwrap();
        assert!(
            (drag_x - tb_left).abs() <= 1.0
                && drag_y.abs() <= 1.0
                && (drag_w - (760.0 - tb_left - tb_right)).abs() <= 1.0
                && (drag_h - tb_top).abs() <= 1.0,
            "{label} Pad compact drag strip mismatch: got ({drag_x:.1}, {drag_y:.1}, {drag_w:.1}x{drag_h:.1})"
        );

        let (_, src_y, _, _) = node_bounds(&app, "pad-source-switcher").unwrap();
        assert!(
            src_y >= tb_top - 0.5,
            "{label} pad-source-switcher must clear title_bar.top ({tb_top}pt), got y={src_y:.1}"
        );

        // Import & play a local track, then open Now Playing in Pad layout.
        if label == "macOS" {
            app.on_open_dialog(vec![music_dir.clone()]).unwrap();
            app.press("role:button[添加音乐文件夹]").unwrap();
        }
        app.wait_for("id:pad-main-viewport >> text:Acoustic Sunrise")
            .unwrap();
        app.press("id:pad-main-viewport >> text:Acoustic Sunrise >> nth=0")
            .unwrap();
        app.wait_for("id:pad-player-dock >> text:Acoustic Sunrise")
            .unwrap();

        app.press("id:pad-now-playing-trigger").unwrap();
        app.wait_for("id:now-playing-overlay").unwrap();
        app.wait_for("id:np-pad-top-bar").unwrap();
        app.wait_for("id:np-compact-window-drag-strip").unwrap();

        let (_, np_top_y, _, _) = node_bounds(&app, "np-pad-top-bar").unwrap();
        assert!(
            np_top_y >= tb_top + 8.0 - 0.5,
            "{label} Now Playing Pad top bar must clear title_bar.top ({tb_top}pt), got y={np_top_y:.1}"
        );
        let (np_drag_x, np_drag_y, np_drag_w, np_drag_h) =
            node_bounds(&app, "np-compact-window-drag-strip").unwrap();
        assert!(
            (np_drag_x - tb_left).abs() <= 1.0
                && np_drag_y.abs() <= 1.0
                && (np_drag_w - (760.0 - tb_left - tb_right)).abs() <= 1.0
                && (np_drag_h - tb_top).abs() <= 1.0,
            "{label} Now Playing Pad drag strip mismatch: got ({np_drag_x:.1}, {np_drag_y:.1}, {np_drag_w:.1}x{np_drag_h:.1})"
        );

        app.press("label:收起播放页").unwrap();
        app.wait_for_gone("id:now-playing-overlay", GONE_TIMEOUT)
            .unwrap();

        // Resize same desktop window down to Phone width (480x720):
        // compact drag strip must adapt cleanly and phone header buttons must clear title_bar.top.
        app.set_viewport(Size::new(Points(480.0), Points(720.0)))
            .unwrap();
        app.wait_for("id:shell-phone").unwrap();
        app.wait_for("id:compact-window-drag-strip").unwrap();

        let (p_drag_x, p_drag_y, p_drag_w, p_drag_h) =
            node_bounds(&app, "compact-window-drag-strip").unwrap();
        assert!(
            (p_drag_x - tb_left).abs() <= 1.0
                && p_drag_y.abs() <= 1.0
                && (p_drag_w - (480.0 - tb_left - tb_right)).abs() <= 1.0
                && (p_drag_h - tb_top).abs() <= 1.0,
            "{label} Phone compact drag strip mismatch: got ({p_drag_x:.1}, {p_drag_y:.1}, {p_drag_w:.1}x{p_drag_h:.1})"
        );
        let (_, phone_search_y, _, _) = node_bounds(&app, "phone-search-btn").unwrap();
        assert!(
            phone_search_y >= tb_top - 0.5,
            "{label} phone-search-btn must clear title_bar.top ({tb_top}pt), got y={phone_search_y:.1}"
        );
        // Header buttons below the drag strip remain directly interactive.
        app.press("id:phone-search-btn").unwrap();
        app.wait_for("id:search-page-input").unwrap();
    }

    // 2. Landscape Pad (`1024x768`, iOS & Android) with non-zero safe_area.left & safe_area.bottom
    // on Route::Settings:
    // - `pad-navigation` owns `safe_area.left` (`44 + 72 = 116pt`), and `settings-sidebar` does NOT
    //   double-count `safe_area.left` (`w == 220pt`, NOT `264pt`).
    // - `settings-detail-content` includes `safe_area.bottom` in its bottom scroll padding.
    // - Rotating to Portrait Pad (`768x1024`, no left rail) restores `safe_area.left` on `settings-sidebar`.
    for pad_os in [Os::Ios, Os::Android] {
        let pad_insets = Edges {
            top: Points(24.0),
            right: Points(44.0),
            bottom: Points(24.0),
            left: Points(44.0),
        };
        let mut app = guard.start_viewport_with_env(
            1024.0,
            768.0,
            pad_os,
            Idiom::Pad,
            pad_insets,
            Points(0.0),
            true,
        );
        app.wait_for("id:shell-pad-landscape").unwrap();
        app.press("id:pad-nav-settings").unwrap();
        app.wait_for("id:settings-sidebar").unwrap();
        app.wait_for("id:settings-detail-content").unwrap();

        let (_, _, nav_w, _) = node_bounds(&app, "pad-navigation").unwrap();
        let (sb_x, _, sb_w, _) = node_bounds(&app, "settings-sidebar").unwrap();
        assert!(
            (nav_w - (44.0 + 72.0)).abs() <= 1.0,
            "{pad_os:?} landscape pad-navigation width must equal left_safe(44) + rail(72), got {nav_w:.1}"
        );
        assert!(
            (sb_x - nav_w).abs() <= 1.0 && (sb_w - 220.0).abs() <= 1.0,
            "{pad_os:?} landscape settings-sidebar must NOT double-count safe_area.left (expected x={nav_w:.1} w=220.0, got x={sb_x:.1} w={sb_w:.1})"
        );

        let (_, _, _, detail_h_with_bottom) = node_bounds(&app, "settings-detail-content").unwrap();
        app.set_environment("clearPadBottomSafeArea", |env| {
            env.safe_area.bottom = Points(0.0);
        })
        .unwrap();
        let (_, _, _, detail_h_no_bottom) = node_bounds(&app, "settings-detail-content").unwrap();
        assert!(
            detail_h_with_bottom >= detail_h_no_bottom + 23.0,
            "{pad_os:?} Pad settings detail must include safe_area.bottom (24pt) padding (with={detail_h_with_bottom:.1}, without={detail_h_no_bottom:.1})"
        );

        // Rotate to Portrait Pad (no left rail): `settings-sidebar` owns `safe_area.left` (`220 + 20 = 240pt`).
        app.set_environment("rotatePortraitPad", |env| {
            env.window = Size::new(Points(768.0), Points(1024.0));
            env.safe_area = Edges {
                top: Points(24.0),
                right: Points(20.0),
                bottom: Points(24.0),
                left: Points(20.0),
            };
        })
        .unwrap();
        app.wait_for("id:shell-pad-portrait").unwrap();
        app.wait_for("id:settings-sidebar").unwrap();
        let (psb_x, _, psb_w, _) = node_bounds(&app, "settings-sidebar").unwrap();
        assert!(
            psb_x.abs() <= 1.0 && (psb_w - 240.0).abs() <= 1.0,
            "{pad_os:?} portrait settings-sidebar must include safe_area.left (expected x=0 w=240.0, got x={psb_x:.1} w={psb_w:.1})"
        );
    }

    // 3. Phone Level-2 secondary route without mini-player scrolls edge-to-edge behind
    // the home/gesture indicator (no opaque bottom spacer clipping `phone-main-viewport`).
    {
        let mut app = guard.start_viewport_with_env(
            390.0,
            844.0,
            Os::Ios,
            Idiom::Phone,
            Edges {
                top: Points(47.0),
                right: Points(0.0),
                bottom: Points(34.0),
                left: Points(0.0),
            },
            Points(0.0),
            true,
        );
        app.wait_for("id:shell-phone").unwrap();
        app.press("id:tab-settings").unwrap();
        app.wait_for("id:phone-settings-general").unwrap();
        app.press("id:phone-settings-general").unwrap();
        app.wait_for("id:phone-settings-detail").unwrap();

        let (_, vp_y, _, vp_h) = node_bounds(&app, "phone-main-viewport").unwrap();
        assert!(
            (vp_y + vp_h - 844.0).abs() <= 1.0,
            "Phone L2 phone-main-viewport must extend edge-to-edge to 844pt (got bottom={:.1})",
            vp_y + vp_h
        );
    }
}

#[test]
fn route_local_refreshes_reactively_while_another_plugin_source_is_active() {
    let mut guard = IsolatedStateGuard::acquire();
    let music_dir = guard.make_temp_dir("local-reactive-rescan");
    write_fixture_local_wavs(&music_dir);
    let plugin_dir = guard.make_temp_dir("local-reactive-plugin");
    write_fixture_js_plugin(&plugin_dir);

    let mut app = guard.start_viewport_with_env(
        390.0,
        844.0,
        Os::Ios,
        Idiom::Phone,
        Edges {
            top: Points(47.0),
            right: Points(0.0),
            bottom: Points(34.0),
            left: Points(0.0),
        },
        Points(0.0),
        true,
    );
    app.wait_for("id:shell-phone").unwrap();

    // 1. Add initial local music folder so `local_folders` already contains `music_dir`.
    app.on_open_dialog(vec![music_dir.clone()]).unwrap();
    app.press("role:button[添加音乐文件夹]").unwrap();
    app.wait_for("id:phone-main-viewport >> text:Acoustic Sunrise")
        .unwrap();

    // 2. Install and switch active source to the JS plugin (non-local source).
    app.press("id:tab-settings").unwrap();
    app.wait_for("id:phone-settings-plugins").unwrap();
    app.press("id:phone-settings-plugins").unwrap();
    app.wait_for("id:phone-plugins-install-btn").unwrap();
    app.press("id:phone-plugins-install-btn").unwrap();
    app.wait_for("id:install-plugin-pick-folder").unwrap();
    app.on_open_dialog(vec![plugin_dir]).unwrap();
    app.press("id:install-plugin-pick-folder").unwrap();
    app.wait_for("role:button[确认]").unwrap();
    app.press("role:button[确认]").unwrap();
    app.wait_for("id:phone-settings-detail >> role:button[切换音乐源]")
        .unwrap();
    app.press("id:phone-settings-detail >> role:button[切换音乐源]")
        .unwrap();
    app.press("id:phone-back-btn").unwrap();
    app.wait_for("id:tab-library").unwrap();

    // 3. Open Library -> Local Files while the plugin source remains active.
    app.press("id:tab-library").unwrap();
    app.wait_for("id:phone-main-viewport >> text:本地音乐")
        .unwrap();
    app.wait_for_gone("id:toast-item", Duration::from_secs(6))
        .unwrap();
    app.press("id:phone-main-viewport >> text:本地音乐")
        .unwrap();
    app.wait_for("id:phone-main-viewport >> text:Acoustic Sunrise")
        .unwrap();
    app.wait_for("id:phone-main-viewport >> text:2 首歌曲")
        .unwrap();

    // 4. Drop a new track into the ALREADY-REGISTERED folder (so `local_folders` does NOT change)
    //    and press Rescan: `local_scan_gen` must reactively update both the track list and count!
    write_minimal_wav(&music_dir.join("Fresh Rescan Arrival.wav"));
    app.press("id:phone-main-viewport >> role:button[重新扫描]")
        .unwrap();
    app.wait_for("id:phone-main-viewport >> text:Fresh Rescan Arrival")
        .unwrap();
    app.wait_for("id:phone-main-viewport >> text:3 首歌曲")
        .unwrap();
}
