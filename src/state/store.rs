//! Reactive `AppStore` (`#[derive(Clone, Copy)]`) holding fine-grained NSH
//! `Signal`s and coordinating `LocalMusicSource`, `PluginManager`,
//! `AudioEngine`, and `ArtworkLoader`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io::{BufReader, BufWriter, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nsh_core::file_dialog::{FileFilter, OpenDialog, SaveDialog};
use nsh_core::picker::{FilePickRequest, PickedFile, PickedStatus};
use nsh_core::prelude::*;
use nsh_music_audio::{
    AudioBackendCapabilities, AudioEngine, AudioEngineConfig, PlaybackSnapshot, PlaybackStatus,
    RemoteCommand, RemoteLoopMode, SPECTRUM_BANDS, audio_backend_capabilities,
};
use nsh_music_core::{
    i18n::{I18n, Locale},
    local::{LocalMusicSource, SUPPORTED_AUDIO_EXTENSIONS},
    lyrics::{ActiveLyric, ParsedLyrics, parse_lyrics},
    model::{
        Account, Album, AlbumPage, Artist, ArtistPage, Browse, Comment, CommentPage, PlayerStyle,
        Playlist, Quality, RemoteDevice, RepeatMode, SearchKind, SearchResult, Show, ShowPage,
        SignInPrompt, SourceError, SourceInfo, StageStyle, Station, Track,
    },
    session::PlaybackSession,
    settings::{AppSettings, PluginProxyConfig, ThemeMode},
    source::{MusicSource, RequestKind, SourceCompat},
};
use nsh_music_plugin::{
    InstallerError, ManifestError, PendingPluginInstall, PluginError, PluginManager, PluginRelease,
    PluginSummary,
    host::{WebSignInRequest, WebSignInResult},
    is_newer_version, permissions_expanded,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::state::artwork::ArtworkLoader;
#[cfg(feature = "update")]
use crate::state::updater::{
    self, AppUpdateState, RelaunchStrategy, UpdateCheckOutcome, UpdateError, UpdateProgress,
};
use crate::ui::{
    overlays::{
        MAIN_WINDOW_ID, SETTINGS_WINDOW_ID, ToastController, current_popup_window_id,
        with_window_scope,
    },
    theme,
};

mod community;
mod likes;
mod queue_feed;
use likes::LikeRequests;
use queue_feed::QueueContinuation;
pub use queue_feed::QueueOrigin;

const LYRICS_MEM_CACHE_MAX: usize = 128;
const COMMENTS_MEM_CACHE_MAX: usize = 64;
const DETAIL_MEM_CACHE_MAX: usize = 32;
const CATALOG_SNAPSHOT_FRESH_TTL: Duration = Duration::from_secs(300);

/// Automatic background plugin update check interval (24 hours), matching `mygo-music`.
pub const PLUGIN_UPDATE_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// Per-plugin manual update check status (mirrors `mygo-music`'s `pluginInstaller.checked`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginUpdateCheckState {
    Checking,
    UpToDate,
    Failed,
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

type CachedLyricsValue = (ParsedLyrics, String);

struct BoundedCache<K, V> {
    max_entries: usize,
    tick: u64,
    map: HashMap<K, (V, u64)>,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> BoundedCache<K, V> {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            tick: 0,
            map: HashMap::new(),
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        self.tick = self.tick.wrapping_add(1);
        let t = self.tick;
        self.map.get_mut(key).map(|(v, last)| {
            *last = t;
            v.clone()
        })
    }

    fn insert(&mut self, key: K, val: V) {
        self.tick = self.tick.wrapping_add(1);
        let t = self.tick;
        self.map.insert(key, (val, t));
        while self.map.len() > self.max_entries {
            if let Some(oldest_key) = self
                .map
                .iter()
                .min_by_key(|(_, (_, last))| *last)
                .map(|(k, _)| k.clone())
            {
                self.map.remove(&oldest_key);
            } else {
                break;
            }
        }
    }

    fn remove(&mut self, key: &K) {
        self.map.remove(key);
    }

    fn retain<F: FnMut(&K, &V) -> bool>(&mut self, mut keep: F) {
        self.map.retain(|k, (v, _)| keep(k, v));
    }

    fn clear(&mut self) {
        self.map.clear();
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct CachedLyricsDiskEntry {
    parsed: ParsedLyrics,
    remote_lrc: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SourceCatalogSnapshot {
    home: Browse,
    playlists: Vec<Playlist>,
    liked_tracks: Vec<Track>,
    liked_more: bool,
    recent_tracks: Vec<Track>,
    saved_albums: Vec<Album>,
    saved_albums_more: bool,
    stations: Vec<Station>,
    podcasts: Vec<Show>,
    #[serde(skip)]
    fetched_at: Option<Instant>,
}

impl SourceCatalogSnapshot {
    fn is_empty(&self) -> bool {
        self.home.sections.is_empty()
            && self.playlists.is_empty()
            && self.liked_tracks.is_empty()
            && self.recent_tracks.is_empty()
            && self.saved_albums.is_empty()
            && self.stations.is_empty()
            && self.podcasts.is_empty()
    }

    fn is_fresh(&self) -> bool {
        self.fetched_at
            .is_some_and(|at| at.elapsed() < CATALOG_SNAPSHOT_FRESH_TTL)
    }
}

const CAPABILITY_KEYS: &[&str] = &[
    "home",
    "browse",
    "search",
    "suggest",
    "playlists",
    "playlist",
    "album",
    "artist",
    "liked",
    "isLiked",
    "like",
    "likeEpisode",
    "recent",
    "played",
    "createPlaylist",
    "renamePlaylist",
    "deletePlaylist",
    "addToPlaylist",
    "removeFromPlaylist",
    "movePlaylistTrack",
    "savePlaylist",
    "followArtist",
    "saveAlbum",
    "savedAlbums",
    "shows",
    "show",
    "subscribeShow",
    "stations",
    "stationNext",
    "comments",
    "likeComment",
    "postComment",
    "lyrics",
    "stream",
    "account",
    "signIn",
    "signOut",
    "qrSignIn",
    "remoteDevices",
    "remoteUse",
    "remotePlay",
    "remotePause",
    "remoteResume",
    "remoteSeek",
    "remoteVolume",
    "remoteState",
];

/// Sections inside the Settings window (Desktop), Settings split view (Pad),
/// and Settings drill-down detail pages (Phone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SettingsSection {
    #[default]
    General,
    Plugins,
    Playback,
    Cache,
    Experiments,
    About,
}

impl SettingsSection {
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::Plugins,
        Self::Playback,
        Self::Cache,
        Self::Experiments,
        Self::About,
    ];

    pub fn key(&self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Plugins => "plugins",
            Self::Playback => "playback",
            Self::Cache => "cache",
            Self::Experiments => "experiments",
            Self::About => "about",
        }
    }

    pub fn title_key(&self) -> &'static str {
        match self {
            Self::General => "settings.section.general",
            Self::Plugins => "settings.section.plugins",
            Self::Playback => "settings.section.playback",
            Self::Cache => "settings.section.cache",
            Self::Experiments => "settings.section.experiments",
            Self::About => "settings.section.about",
        }
    }
}

/// Top-level navigation destinations across PC, Pad, and Phone shells.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum Route {
    #[default]
    Home,
    Browse {
        page: String,
        title: String,
    },
    Search,
    /// A committed search in the navigation stack. The mounted page stays
    /// Search so editing text does not recreate the native input.
    SearchVisit {
        query: String,
        kind: SearchKind,
    },
    Library,
    SavedAlbums,
    Liked,
    Playlists,
    PlaylistDetail {
        id: String,
    },
    AlbumDetail {
        id: String,
    },
    ArtistDetail {
        id: String,
    },
    Radio,
    Podcasts,
    ShowDetail {
        id: String,
    },
    Recent,
    Local,
    Settings,
    SettingsDetail(SettingsSection),
    PluginDetail {
        id: String,
    },
    Plugins,
}

impl Route {
    /// Stable navigation key for NSH navigation stacks.
    pub fn key(&self) -> String {
        match self {
            Self::Home => "home".to_owned(),
            Self::Browse { page, .. } => format!("browse:{page}"),
            Self::Search | Self::SearchVisit { .. } => "search".to_owned(),
            Self::Library => "library".to_owned(),
            Self::SavedAlbums => "saved-albums".to_owned(),
            Self::Liked => "liked".to_owned(),
            Self::Playlists => "playlists".to_owned(),
            Self::PlaylistDetail { id } => format!("playlist:{id}"),
            Self::AlbumDetail { id } => format!("album:{id}"),
            Self::ArtistDetail { id } => format!("artist:{id}"),
            Self::Radio => "radio".to_owned(),
            Self::Podcasts => "podcasts".to_owned(),
            Self::ShowDetail { id } => format!("show:{id}"),
            Self::Recent => "recent".to_owned(),
            Self::Local => "local".to_owned(),
            Self::Settings => "settings".to_owned(),
            Self::SettingsDetail(section) => format!("settings:{}", section.key()),
            Self::PluginDetail { id } => format!("plugin:{id}"),
            Self::Plugins => "plugins".to_owned(),
        }
    }

    /// Default i18n key for this route's page title.
    pub fn title_key(&self) -> &'static str {
        match self {
            Self::Home => "nav.home",
            Self::Browse { .. } => "nav.browse",
            Self::Search | Self::SearchVisit { .. } => "nav.search",
            Self::Library => "nav.library",
            Self::SavedAlbums => "nav.saved_albums",
            Self::Liked => "nav.liked",
            Self::Playlists => "nav.playlists",
            Self::PlaylistDetail { .. } => "nav.playlists",
            Self::AlbumDetail { .. } => "nav.albums",
            Self::ArtistDetail { .. } => "nav.artists",
            Self::Radio => "nav.radio",
            Self::Podcasts => "nav.podcasts",
            Self::ShowDetail { .. } => "nav.podcasts",
            Self::Recent => "nav.recent",
            Self::Local => "nav.local",
            Self::Settings => "nav.settings",
            Self::SettingsDetail(section) => section.title_key(),
            Self::PluginDetail { .. } => "settings.section.plugins",
            Self::Plugins => "nav.plugins",
        }
    }
}

/// Centerpiece visual presentation on the Now Playing stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NowPlayingMode {
    #[default]
    Cover,
    Vinyl,
    Cassette,
}

impl From<PlayerStyle> for NowPlayingMode {
    fn from(style: PlayerStyle) -> Self {
        match style {
            PlayerStyle::Cover => Self::Cover,
            PlayerStyle::Vinyl => Self::Vinyl,
            PlayerStyle::Cassette => Self::Cassette,
        }
    }
}

impl From<NowPlayingMode> for PlayerStyle {
    fn from(mode: NowPlayingMode) -> Self {
        match mode {
            NowPlayingMode::Cover => Self::Cover,
            NowPlayingMode::Vinyl => Self::Vinyl,
            NowPlayingMode::Cassette => Self::Cassette,
        }
    }
}

/// Lyrics visualizer stage styles on the Now Playing screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NowPlayingStageStyle {
    Classic,
    #[default]
    Flow,
    Steps,
    Tilt,
    Wall,
}

impl From<StageStyle> for NowPlayingStageStyle {
    fn from(style: StageStyle) -> Self {
        match style {
            StageStyle::Flow => Self::Flow,
            StageStyle::Steps => Self::Steps,
            StageStyle::Tilt => Self::Tilt,
        }
    }
}

impl NowPlayingStageStyle {
    pub fn to_core(self) -> StageStyle {
        match self {
            Self::Steps => StageStyle::Steps,
            Self::Tilt => StageStyle::Tilt,
            Self::Classic | Self::Flow | Self::Wall => StageStyle::Flow,
        }
    }
}

/// Side / bottom panel selection inside Now Playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NowPlayingPanel {
    #[default]
    Lyrics,
    Stage,
    Queue,
    Wall,
    Comments,
    Podcast,
}

/// Top-level window identity for scoping popups (toasts and modals).
///
/// On non-desktop platforms (iOS, Android, HarmonyOS, Web) the app runs inside
/// a single root surface ([`AppWindow::Main`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AppWindow {
    #[default]
    Main,
    Settings,
}

impl AppWindow {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Main => MAIN_WINDOW_ID,
            Self::Settings => SETTINGS_WINDOW_ID,
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            SETTINGS_WINDOW_ID => Self::Settings,
            _ => Self::Main,
        }
    }
}

struct ScopedWindowFuture<F> {
    window_id: Option<SharedString>,
    inner: Pin<Box<F>>,
}

impl<F: Future> Future for ScopedWindowFuture<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let scope = self.window_id.clone();
        with_window_scope(scope, || self.inner.as_mut().poll(cx))
    }
}

fn resolve_popup_window_id(
    requested: Option<&str>,
    settings_window_open: Signal<bool>,
    focused_window: Signal<AppWindow>,
) -> SharedString {
    if !os().is_desktop() {
        return SharedString::from(MAIN_WINDOW_ID);
    }
    let settings_open = settings_window_open.get_untracked();
    match requested {
        Some(SETTINGS_WINDOW_ID) => {
            if settings_open {
                SharedString::from(SETTINGS_WINDOW_ID)
            } else {
                SharedString::from(MAIN_WINDOW_ID)
            }
        }
        Some(MAIN_WINDOW_ID) => SharedString::from(MAIN_WINDOW_ID),
        Some(other) => SharedString::from(other.to_owned()),
        None => {
            if settings_open && focused_window.get_untracked() == AppWindow::Settings {
                SharedString::from(SETTINGS_WINDOW_ID)
            } else {
                SharedString::from(MAIN_WINDOW_ID)
            }
        }
    }
}

/// Active app-level modal dialog or mobile sheet.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ActiveModal {
    #[default]
    None,
    InstallPlugin,
    Community,
    PlaybackDevices,
    ConfirmPluginInstall {
        pending: PendingPluginInstall,
    },
    SourceHelp {
        source_id: String,
        sign_in: bool,
        reason: String,
    },
    PluginConfig {
        plugin_id: String,
    },
    QrSignIn {
        source_id: String,
        prompt: SignInPrompt,
    },
    WebSignIn {
        source_id: String,
        url: String,
        title: String,
        cookies_of: Option<String>,
        until: Vec<String>,
        user_agent: Option<String>,
        allow_manual_cookie: bool,
    },
    CreatePlaylist {
        initial_track_id: Option<String>,
    },
    RenamePlaylist {
        id: String,
        current_name: String,
    },
    SourceSwitcher,
    #[cfg(feature = "update")]
    AppUpdate,
}

/// Source entry exposed in source switchers, sidebars, and plugin management.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEntry {
    pub info: SourceInfo,
    pub compat: SourceCompat,
    pub is_local: bool,
    pub account: Option<Account>,
    pub capabilities: HashSet<String>,
}

type PendingSignInSlot = Arc<Mutex<Option<(String, SignInPrompt)>>>;
type WebSignInResponder = std::sync::mpsc::SyncSender<Result<WebSignInResult, String>>;
type PendingWebSignInSlot = Arc<Mutex<Option<(WebSignInRequest, WebSignInResponder)>>>;
type ActiveWebSignInSlot = Arc<Mutex<Option<WebSignInResponder>>>;
type PendingOpenUrlsSlot = Arc<Mutex<Vec<String>>>;

/// Copyable reactive application store owning all fine-grained UI signals and
/// coordinating backend services (`LocalMusicSource`, `PluginManager`,
/// `AudioEngine`, `ArtworkLoader`).
#[derive(Clone, Copy)]
pub struct AppStore {
    // Navigation & shell
    pub route: Signal<Route>,
    pub nav_history: Signal<Vec<Route>>,
    pub nav_forward: Signal<Vec<Route>>,
    pub page_scrolled: Signal<bool>,
    pub sidebar_collapsed: Signal<bool>,
    pub pad_sidebar_expanded: Signal<bool>,
    pub mobile_drawer_open: Signal<bool>,

    // Sources & plugins
    pub active_source_id: Signal<String>,
    pub source_gen: Signal<u64>,
    pub sources: Signal<Vec<SourceEntry>>,
    pub plugins: Signal<Vec<PluginSummary>>,
    pub community: Signal<community::Catalog>,
    pub plugin_busy: Signal<bool>,
    pub plugin_error: Signal<Option<String>>,
    pub plugin_updates: Signal<BTreeMap<String, String>>,
    pub plugin_check_states: Signal<BTreeMap<String, PluginUpdateCheckState>>,
    pub plugin_updating: Signal<HashSet<String>>,
    pub plugin_update_errors: Signal<BTreeMap<String, String>>,
    qr_generation: Stored<u64>,
    pub signing_in_source: Signal<Option<String>>,
    pub backend_caps: Signal<AudioBackendCapabilities>,

    // Playback & audio
    pub playback_status: Signal<PlaybackStatus>,
    pub is_playing: Signal<bool>,
    pub current_track: Signal<Option<Track>>,
    pub queue: Signal<Vec<Track>>,
    pub current_index: Signal<Option<usize>>,
    pub position_ms: Signal<u64>,
    pub scrubber_preview_ms: Signal<Option<u64>>,
    pub duration_ms: Signal<u64>,
    pub buffered_ms: Signal<u64>,
    pub volume: Signal<f32>,
    pub muted: Signal<bool>,
    pub shuffle: Signal<bool>,
    pub repeat: Signal<RepeatMode>,
    pub spectrum: Signal<[f32; SPECTRUM_BANDS]>,
    pub current_is_lossless: Signal<bool>,
    pub current_artwork_uri: Signal<SharedString>,
    pub current_accent: Signal<Hsla>,
    pub remote_devices: Signal<Vec<RemoteDevice>>,
    pub active_remote_device: Signal<Option<String>>,
    pub cache_used_bytes: Signal<u64>,

    // Lyrics & comments
    pub lyrics: Signal<ParsedLyrics>,
    pub lyrics_loading: Signal<bool>,
    pub active_lyric: Signal<Option<ActiveLyric>>,
    pub show_translation: Signal<bool>,
    pub show_romaji: Signal<bool>,
    pub comments: Signal<Vec<Comment>>,
    pub comments_total: Signal<usize>,
    pub comments_loading: Signal<bool>,
    pub comments_more: Signal<bool>,
    pub comments_loading_more: Signal<bool>,
    pub comments_error: Signal<Option<String>>,

    // Now Playing overlay
    pub now_playing_open: Signal<bool>,
    pub now_playing_mode: Signal<NowPlayingMode>,
    pub stage_style: Signal<NowPlayingStageStyle>,
    pub now_playing_panel: Signal<NowPlayingPanel>,
    pub stage_fullscreen: Signal<bool>,

    // Search
    pub search_query: Signal<String>,
    pub search_tab: Signal<SearchKind>,
    pub search_results: Signal<SearchResult>,
    pub search_loading: Signal<bool>,
    pub search_error: Signal<Option<String>>,
    pub sidebar_query: Signal<String>,
    pub search_loading_more: Signal<bool>,
    pub recent_searches: Signal<Vec<String>>,
    pub search_suggestions: Signal<Vec<String>>,
    pub search_suggest_open: Signal<bool>,

    // Page catalogs & details
    pub home_data: Signal<Browse>,
    pub browse_data: Signal<Browse>,
    pub browse_loading: Signal<bool>,
    pub playlists: Signal<Vec<Playlist>>,
    pub active_playlist: Signal<Option<Playlist>>,
    pub active_album: Signal<Option<AlbumPage>>,
    pub active_artist: Signal<Option<ArtistPage>>,
    pub liked_tracks: Signal<Vec<Track>>,
    pub liked_ids: Signal<HashSet<String>>,
    like_requests: Stored<LikeRequests>,
    like_revision: Signal<u64>,
    pub liked_more: Signal<bool>,
    pub liked_loading_more: Signal<bool>,
    pub liked_error: Signal<Option<String>>,
    pub recent_tracks: Signal<Vec<Track>>,
    pub saved_albums: Signal<Vec<Album>>,
    pub saved_albums_more: Signal<bool>,
    pub saved_albums_loading_more: Signal<bool>,
    pub saved_albums_error: Signal<Option<String>>,
    pub stations: Signal<Vec<Station>>,
    pub podcasts: Signal<Vec<Show>>,
    pub active_show: Signal<Option<ShowPage>>,
    pub show_episodes_loading_more: Signal<bool>,
    pub show_episodes_error: Signal<Option<String>>,

    // Settings, locale, theme, modals, toasts
    pub settings: Signal<AppSettings>,
    /// Monotonic generation bumped after every completed local folder scan so
    /// `Route::Local` refreshes reactively even while another music source is active.
    pub local_scan_gen: Signal<u64>,
    pub main_window_open: Signal<bool>,
    pub main_window_focus_seq: Signal<u64>,
    pub settings_window_open: Signal<bool>,
    pub settings_window_focus_seq: Signal<u64>,
    pub focused_window: Signal<AppWindow>,
    pub settings_section: Signal<SettingsSection>,
    pub locale: Signal<Locale>,
    pub theme_override: Signal<ThemeMode>,
    pub active_modal: Signal<ActiveModal>,
    pub active_modal_window: Signal<AppWindow>,
    #[cfg(feature = "update")]
    pub app_update_state: Signal<AppUpdateState>,
    pub toasts: ToastController,

    // Non-reactive backend handles (`Copy` via `Stored`)
    local: Stored<Arc<LocalMusicSource>>,
    plugin_mgr: Stored<Arc<PluginManager>>,
    audio: Stored<AudioEngine>,
    artwork: Stored<ArtworkLoader>,
    session: Stored<PlaybackSession>,
    settings_path: Stored<PathBuf>,
    session_path: Stored<PathBuf>,
    lyrics_cache_dir: Stored<PathBuf>,
    catalog_cache_dir: Stored<PathBuf>,
    downloads_dir: Stored<PathBuf>,
    last_audio_cache_bytes: Stored<u64>,
    last_track_id: Stored<Option<String>>,
    last_played_reported_id: Stored<Option<String>>,
    last_snapshot: Stored<Option<PlaybackSnapshot>>,
    pending_seek: Stored<Option<(u64, Instant)>>,
    pending_play_intent: Stored<Option<(bool, Instant)>>,
    active_station_id: Stored<Option<String>>,
    queue_continuation: Stored<Option<Arc<QueueContinuation>>>,
    pending_sign_in_prompt: Stored<PendingSignInSlot>,
    has_sign_in_prompt: Stored<Arc<AtomicBool>>,
    pending_web_sign_in: Stored<PendingWebSignInSlot>,
    has_web_sign_in_request: Stored<Arc<AtomicBool>>,
    active_web_sign_in: Stored<ActiveWebSignInSlot>,
    pending_open_urls: Stored<PendingOpenUrlsSlot>,
    has_open_url_request: Stored<Arc<AtomicBool>>,
    pending_remote_toggle_favorite: Stored<Arc<AtomicBool>>,
    pending_remote_raise: Stored<Arc<AtomicBool>>,
    pending_remote_quit: Stored<Arc<AtomicBool>>,
    signing_in_source_id: Stored<Option<String>>,
    signing_in_window: Stored<Option<AppWindow>>,
    hydrate_gen: Stored<u64>,
    playback_gen: Stored<u64>,
    search_suggest_gen: Stored<u64>,
    search_gen: Stored<u64>,
    search_pages: Stored<BoundedCache<(String, SearchKind), SearchResult>>,
    browse_cache: Stored<HashMap<(String, String), Browse>>,
    browse_req_gen: Stored<u64>,
    lyrics_cache: Stored<BoundedCache<(String, String), CachedLyricsValue>>,
    comments_cache: Stored<BoundedCache<(String, String), CommentPage>>,
    catalog_snapshots: Stored<HashMap<String, SourceCatalogSnapshot>>,
    playlist_detail_cache: Stored<BoundedCache<(String, String), Playlist>>,
    album_detail_cache: Stored<BoundedCache<(String, String), AlbumPage>>,
    artist_detail_cache: Stored<BoundedCache<(String, String), ArtistPage>>,
    show_detail_cache: Stored<BoundedCache<(String, String), ShowPage>>,
    spectrum_is_zero: Stored<bool>,
    pending_settings_save: Stored<Arc<Mutex<Option<AppSettings>>>>,
    settings_saving: Stored<Arc<AtomicBool>>,
    pending_session_save: Stored<Arc<Mutex<Option<PlaybackSession>>>>,
    session_saving: Stored<Arc<AtomicBool>>,
    #[cfg(feature = "update")]
    app_update_progress: Stored<Option<Arc<UpdateProgress>>>,
    plugin_found_releases: Stored<HashMap<String, PluginRelease>>,
    plugin_auto_check_running: Stored<Arc<AtomicBool>>,
    root_owner: Owner,
}

/// Optional per-engine storage root override injected via `EngineConfig::context`.
///
/// When present, [`AppStore::new`] stores all settings, playback session, local
/// library, plugins, plugin data, downloads, and caches under this directory
/// instead of the host user's default OS directories (used by integration tests
/// so they never touch real user data, even on abrupt process termination).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageRootOverride(pub PathBuf);

/// Provides an [`AppStore`] to the current NSH component subtree.
pub fn provide_store(store: AppStore) {
    provide_context(store);
}

/// Reads the [`AppStore`] provided by the root component.
pub fn use_store() -> AppStore {
    use_context::<AppStore>().expect("root App component must call provide_store(AppStore::new())")
}

impl Default for AppStore {
    fn default() -> Self {
        Self::new()
    }
}

impl AppStore {
    /// Initializes the store, loads persisted settings/session, mounts
    /// `LocalMusicSource`, `PluginManager`, `AudioEngine`, and `ArtworkLoader`,
    /// starts deep-link handling, and runs the audio engine sync ticker.
    pub fn new() -> Self {
        let layout = StorageLayout::resolve();

        let mut settings = load_or_backup_corrupt(&layout.settings_path, AppSettings::load_from);
        let mut session = load_or_backup_corrupt(&layout.session_path, PlaybackSession::load_from);

        if layout.sandboxed
            && layout.downloads_dir.is_dir()
            && std::fs::read_dir(&layout.downloads_dir)
                .ok()
                .is_some_and(|mut it| it.next().is_some())
        {
            settings.add_local_folder(layout.downloads_dir.clone());
        }

        let local = Arc::new(if layout.sandboxed {
            LocalMusicSource::with_storage(
                settings.local_folders.clone(),
                layout.local_covers_dir.clone(),
                Some(layout.local_library_path.clone()),
            )
        } else {
            LocalMusicSource::with_default_storage(settings.local_folders.clone())
        });
        for f in local.folders() {
            settings.add_local_folder(f);
        }

        let plugin_mgr = Arc::new(if layout.sandboxed {
            PluginManager::new(&layout.plugins_dir, &layout.plugin_data_dir)
                .or_else(|_| {
                    let fallback = std::env::temp_dir().join("nsh-music-plugins");
                    PluginManager::new(fallback.join("installed"), fallback.join("data"))
                })
                .expect("initialize plugin manager")
        } else {
            PluginManager::with_default_dirs()
                .or_else(|_| PluginManager::new(&layout.plugins_dir, &layout.plugin_data_dir))
                .or_else(|_| {
                    let fallback = std::env::temp_dir().join("nsh-music-plugins");
                    PluginManager::new(fallback.join("installed"), fallback.join("data"))
                })
                .expect("initialize plugin manager")
        });
        plugin_mgr.set_locale(settings.locale.code());
        let pending_sign_in_prompt: PendingSignInSlot = Arc::new(Mutex::new(None));
        let has_sign_in_prompt = Arc::new(AtomicBool::new(false));
        {
            let slot = Arc::clone(&pending_sign_in_prompt);
            let flag = Arc::clone(&has_sign_in_prompt);
            plugin_mgr.set_sign_in_prompt(Some(Arc::new(move |prompt: SignInPrompt| {
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some((String::new(), prompt));
                    flag.store(true, Ordering::Release);
                }
            })));
        }

        let pending_web_sign_in: PendingWebSignInSlot = Arc::new(Mutex::new(None));
        let has_web_sign_in_request = Arc::new(AtomicBool::new(false));
        let active_web_sign_in: ActiveWebSignInSlot = Arc::new(Mutex::new(None));
        {
            let slot = Arc::clone(&pending_web_sign_in);
            let flag = Arc::clone(&has_web_sign_in_request);
            let active_slot = Arc::clone(&active_web_sign_in);
            plugin_mgr.set_web_sign_in_handler(Some(Arc::new(move |req: WebSignInRequest| {
                // First attempt native isolated popup WebView sign-in (e.g. macOS NSWindow + WKWebView
                // capturing HttpOnly cookies directly from its nonPersistentDataStore).
                let native_opts = nsh_web_signin::WebSignInOptions {
                    url: req.url.clone(),
                    title: req.title.clone(),
                    cookies_of: req.cookies_of.clone(),
                    until: req.until.clone(),
                    match_url: req.match_url.clone(),
                    user_agent: req.user_agent.clone(),
                    incognito: true,
                    timeout_ms: req.timeout_ms,
                    proxy: req.proxy.clone(),
                };
                match nsh_web_signin::open_blocking(native_opts) {
                    Ok(outcome) => {
                        return Ok(WebSignInResult {
                            ok: outcome.ok,
                            url: outcome.url,
                            cookies: outcome.cookies,
                            cookie: outcome.cookie,
                            eval_result: None,
                            cancelled: outcome.cancelled,
                            manual_fallback: false,
                        });
                    }
                    Err(nsh_web_signin::SignInError::Unavailable(_)) => {
                        // Fall through cleanly to the embedded NSH modal sheet (HarmonyOS, headless tests, etc.).
                    }
                    Err(err) => {
                        return Err(err.to_string());
                    }
                }

                let timeout = if req.timeout_ms == 0 {
                    Duration::from_secs(300)
                } else {
                    Duration::from_millis(req.timeout_ms)
                };
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                if let Ok(mut guard) = slot.lock() {
                    if let Some((_, prev_tx)) = guard.replace((req, tx)) {
                        let _ = prev_tx.try_send(Ok(WebSignInResult {
                            cancelled: true,
                            ..WebSignInResult::default()
                        }));
                    }
                    flag.store(true, Ordering::Release);
                }
                match rx.recv_timeout(timeout) {
                    Ok(res) => res,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if let Ok(mut guard) = active_slot.lock() {
                            guard.take();
                        }
                        Err("web sign-in timed out".to_owned())
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(WebSignInResult {
                        cancelled: true,
                        ..WebSignInResult::default()
                    }),
                }
            })));
        }

        let pending_open_urls: PendingOpenUrlsSlot = Arc::new(Mutex::new(Vec::new()));
        let has_open_url_request = Arc::new(AtomicBool::new(false));
        {
            let slot = Arc::clone(&pending_open_urls);
            let flag = Arc::clone(&has_open_url_request);
            plugin_mgr.set_open_url_handler(Some(Arc::new(move |url: &str| {
                if let Ok(mut guard) = slot.lock() {
                    guard.push(url.to_owned());
                    flag.store(true, Ordering::Release);
                    Ok(())
                } else {
                    Err("open URL queue unavailable".to_owned())
                }
            })));
        }
        plugin_mgr.set_mobile_virtual_compat(settings.mobile_virtual_compat);
        plugin_mgr.set_plugin_proxies(&settings.plugin_proxies);
        let _ = plugin_mgr.load_all();

        let prefetch_count = settings.clamped_prefetch_count() as usize;
        let mut audio_cfg = AudioEngineConfig {
            initial_volume: session.volume,
            replay_gain_enabled: settings.replay_gain,
            crossfade_ms: settings.clamped_crossfade_ms(),
            quality: settings.audio_quality,
            prefetch_next: prefetch_count > 0,
            prefetch_count,
            ..AudioEngineConfig::default()
        };
        if layout.sandboxed {
            audio_cfg.cache.cache_dir = layout.audio_cache_dir.clone();
        }
        audio_cfg.cache.max_bytes = settings.cache_max_mb.max(128) * 1024 * 1024;
        let audio = AudioEngine::new(audio_cfg.clone())
            .or_else(|_| {
                let mut retry_cfg = audio_cfg.clone();
                retry_cfg.cache.cache_dir = layout.audio_cache_dir.clone();
                AudioEngine::new(retry_cfg)
            })
            .or_else(|_| {
                let mut retry_cfg = audio_cfg.clone();
                retry_cfg.cache.cache_dir = std::env::temp_dir().join("nsh-music-audio-cache");
                AudioEngine::new(retry_cfg)
            })
            .expect("initialize audio engine");

        {
            let remote_plugins = Arc::clone(&plugin_mgr);
            audio.set_external_resolver(Arc::new(move |id| {
                let src = remote_plugins.get(id)?;
                (src.info().playback == nsh_music_core::PlaybackMode::Remote)
                    .then_some(src as Arc<dyn MusicSource>)
            }));
            let local_ref = Arc::clone(&local);
            let mgr_ref = Arc::clone(&plugin_mgr);
            audio.set_stream_resolver(Some(Arc::new(move |track, quality| {
                if track.source.is_empty() || track.source == LocalMusicSource::SOURCE_ID {
                    local_ref.stream(&track.id, quality)
                } else if let Some(plugin) = mgr_ref.get(&track.source) {
                    plugin.stream(&track.id, quality)
                } else {
                    Err(SourceError::Message(format!(
                        "music source '{}' is not loaded",
                        track.source
                    )))
                }
            })));
        }

        let pending_remote_toggle_favorite = Arc::new(AtomicBool::new(false));
        let pending_remote_raise = Arc::new(AtomicBool::new(false));
        let pending_remote_quit = Arc::new(AtomicBool::new(false));
        {
            let remote = audio.remote_controller();
            crate::platform::install_platform_remote(remote);
            remote.update_loop_mode(RemoteLoopMode::from_repeat_shuffle(
                session.repeat,
                session.shuffle,
            ));
            let fav_flag = Arc::clone(&pending_remote_toggle_favorite);
            let raise_flag = Arc::clone(&pending_remote_raise);
            let quit_flag = Arc::clone(&pending_remote_quit);
            remote.on_command(Arc::new(move |cmd| match cmd {
                RemoteCommand::ToggleFavorite => fav_flag.store(true, Ordering::Release),
                RemoteCommand::RaiseWindow => raise_flag.store(true, Ordering::Release),
                RemoteCommand::QuitApp => quit_flag.store(true, Ordering::Release),
                _ => {}
            }));
        }

        let artwork = if layout.sandboxed {
            ArtworkLoader::new(layout.artwork_cache_dir.clone())
        } else {
            ArtworkLoader::default_location()
        };
        let lyrics_cache_dir = layout.lyrics_cache_dir.clone();
        let catalog_cache_dir = layout.catalog_cache_dir.clone();
        let downloads_dir = layout.downloads_dir.clone();
        let settings_path = layout.settings_path;
        let session_path = layout.session_path;
        let _ = std::fs::create_dir_all(&lyrics_cache_dir);
        let _ = std::fs::create_dir_all(&catalog_cache_dir);
        let initial_cache_bytes = audio.cache_used_bytes();
        let initial_locale = settings.locale;
        let initial_theme = settings.theme_mode;
        let initial_mode = NowPlayingMode::from(settings.default_player_style);
        let initial_stage = NowPlayingStageStyle::from(settings.default_stage_style);
        let initial_panel = if settings.lyrics_stage {
            NowPlayingPanel::Stage
        } else {
            NowPlayingPanel::Lyrics
        };
        let saved_source_id = session.active_source_id.trim().to_owned();
        let saved_source_available = saved_source_id.is_empty()
            || saved_source_id == LocalMusicSource::SOURCE_ID
            || plugin_mgr.get(&saved_source_id).is_some();
        let initial_source_id = if saved_source_id.is_empty() || !saved_source_available {
            LocalMusicSource::SOURCE_ID.to_owned()
        } else {
            saved_source_id
        };
        let queue_matches_initial_source = !session.queue.is_empty()
            && session.queue.iter().all(|t| {
                let ts = if t.source.is_empty() {
                    LocalMusicSource::SOURCE_ID
                } else {
                    t.source.as_str()
                };
                ts == initial_source_id
            });
        if !saved_source_available || !queue_matches_initial_source {
            session.active_source_id = initial_source_id.clone();
            session.queue.clear();
            session.current_index = None;
            session.position_ms = 0;
        }
        let initial_is_local = initial_source_id == LocalMusicSource::SOURCE_ID;

        let settings_window_open = signal(false);
        let focused_window = signal(AppWindow::Main);
        let toasts = ToastController::with_window_resolver(move |requested| {
            resolve_popup_window_id(requested, settings_window_open, focused_window)
        });

        let initial_plugin_updates = settings.plugin_updates.clone();
        let store = Self {
            route: signal(Route::Home),
            nav_history: signal(vec![Route::Home]),
            nav_forward: signal(Vec::new()),
            page_scrolled: signal(false),
            sidebar_collapsed: signal(false),
            pad_sidebar_expanded: signal(false),
            mobile_drawer_open: signal(false),

            active_source_id: signal(initial_source_id.clone()),
            source_gen: signal(0),
            sources: signal(Vec::new()),
            plugins: signal(Vec::new()),
            community: signal(community::Catalog::default()),
            plugin_busy: signal(false),
            plugin_error: signal(None),
            plugin_updates: signal(initial_plugin_updates),
            plugin_check_states: signal(BTreeMap::new()),
            plugin_updating: signal(HashSet::new()),
            plugin_update_errors: signal(BTreeMap::new()),
            qr_generation: stored(0),
            signing_in_source: signal(None),
            backend_caps: signal(audio_backend_capabilities()),

            playback_status: signal(PlaybackStatus::Stopped),
            is_playing: signal(false),
            current_track: signal(session.current_track().cloned()),
            queue: signal(session.queue.clone()),
            current_index: signal(session.current_index),
            position_ms: signal(session.position_ms.max(0) as u64),
            scrubber_preview_ms: signal(None),
            duration_ms: signal(
                session
                    .current_track()
                    .map(|t| t.duration.max(0) as u64)
                    .unwrap_or(0),
            ),
            buffered_ms: signal(0),
            volume: signal(session.volume),
            muted: signal(session.muted),
            shuffle: signal(session.shuffle),
            repeat: signal(session.repeat),
            spectrum: signal([0.0; SPECTRUM_BANDS]),
            current_is_lossless: signal(false),
            current_artwork_uri: signal(SharedString::default()),
            current_accent: signal(theme::default_artwork_accent()),
            remote_devices: signal(Vec::new()),
            active_remote_device: signal(None),
            cache_used_bytes: signal(initial_cache_bytes),

            lyrics: signal(ParsedLyrics::default()),
            lyrics_loading: signal(false),
            active_lyric: signal(None),
            show_translation: signal(true),
            show_romaji: signal(false),
            comments: signal(Vec::new()),
            comments_total: signal(0),
            comments_loading: signal(false),
            comments_more: signal(false),
            comments_loading_more: signal(false),
            comments_error: signal(None),

            now_playing_open: signal(false),
            now_playing_mode: signal(initial_mode),
            stage_style: signal(initial_stage),
            now_playing_panel: signal(initial_panel),
            stage_fullscreen: signal(false),

            search_query: signal(String::new()),
            search_tab: signal(SearchKind::Tracks),
            search_results: signal(SearchResult::default()),
            search_loading: signal(false),
            search_error: signal(None),
            sidebar_query: signal(String::new()),
            search_loading_more: signal(false),
            recent_searches: signal(session.recent_searches.clone()),
            search_suggestions: signal(Vec::new()),
            search_suggest_open: signal(false),

            home_data: signal(Browse::default()),
            browse_data: signal(Browse::default()),
            browse_loading: signal(false),
            playlists: signal(Vec::new()),
            active_playlist: signal(None),
            active_album: signal(None),
            active_artist: signal(None),
            liked_tracks: signal(Vec::new()),
            liked_ids: signal(HashSet::new()),
            like_requests: stored(LikeRequests::default()),
            like_revision: signal(0),
            liked_more: signal(false),
            liked_loading_more: signal(false),
            liked_error: signal(None),
            recent_tracks: signal(Vec::new()),
            saved_albums: signal(Vec::new()),
            saved_albums_more: signal(false),
            saved_albums_loading_more: signal(false),
            saved_albums_error: signal(None),
            stations: signal(Vec::new()),
            podcasts: signal(Vec::new()),
            active_show: signal(None),
            show_episodes_loading_more: signal(false),
            show_episodes_error: signal(None),

            settings: signal(settings),
            local_scan_gen: signal(0),
            main_window_open: signal(true),
            main_window_focus_seq: signal(0),
            settings_window_open,
            settings_window_focus_seq: signal(0),
            focused_window,
            settings_section: signal(SettingsSection::General),
            locale: signal(initial_locale),
            theme_override: signal(initial_theme),
            active_modal: signal(ActiveModal::None),
            active_modal_window: signal(AppWindow::Main),
            #[cfg(feature = "update")]
            app_update_state: signal(AppUpdateState::Idle),
            toasts,

            local: stored(local),
            plugin_mgr: stored(plugin_mgr),
            audio: stored(audio),
            artwork: stored(artwork),
            session: stored(session),
            settings_path: stored(settings_path),
            session_path: stored(session_path),
            lyrics_cache_dir: stored(lyrics_cache_dir),
            catalog_cache_dir: stored(catalog_cache_dir),
            downloads_dir: stored(downloads_dir),
            last_audio_cache_bytes: stored(initial_cache_bytes),
            last_track_id: stored(None),
            last_played_reported_id: stored(None),
            last_snapshot: stored(None),
            pending_seek: stored(None),
            pending_play_intent: stored(None),
            active_station_id: stored(None),
            queue_continuation: stored(None),
            pending_sign_in_prompt: stored(pending_sign_in_prompt),
            has_sign_in_prompt: stored(has_sign_in_prompt),
            pending_web_sign_in: stored(pending_web_sign_in),
            has_web_sign_in_request: stored(has_web_sign_in_request),
            active_web_sign_in: stored(active_web_sign_in),
            pending_open_urls: stored(pending_open_urls),
            has_open_url_request: stored(has_open_url_request),
            pending_remote_toggle_favorite: stored(pending_remote_toggle_favorite),
            pending_remote_raise: stored(pending_remote_raise),
            pending_remote_quit: stored(pending_remote_quit),
            signing_in_source_id: stored(None),
            signing_in_window: stored(None),
            hydrate_gen: stored(0),
            playback_gen: stored(0),
            search_suggest_gen: stored(0),
            search_gen: stored(0),
            search_pages: stored(BoundedCache::new(12)),
            browse_cache: stored(HashMap::new()),
            browse_req_gen: stored(0),
            lyrics_cache: stored(BoundedCache::new(LYRICS_MEM_CACHE_MAX)),
            comments_cache: stored(BoundedCache::new(COMMENTS_MEM_CACHE_MAX)),
            catalog_snapshots: stored(HashMap::new()),
            playlist_detail_cache: stored(BoundedCache::new(DETAIL_MEM_CACHE_MAX)),
            album_detail_cache: stored(BoundedCache::new(DETAIL_MEM_CACHE_MAX)),
            artist_detail_cache: stored(BoundedCache::new(DETAIL_MEM_CACHE_MAX)),
            show_detail_cache: stored(BoundedCache::new(DETAIL_MEM_CACHE_MAX)),
            spectrum_is_zero: stored(true),
            pending_settings_save: stored(Arc::new(Mutex::new(None))),
            settings_saving: stored(Arc::new(AtomicBool::new(false))),
            pending_session_save: stored(Arc::new(Mutex::new(None))),
            session_saving: stored(Arc::new(AtomicBool::new(false))),
            #[cfg(feature = "update")]
            app_update_progress: stored(None),
            plugin_found_releases: stored(HashMap::new()),
            plugin_auto_check_running: stored(Arc::new(AtomicBool::new(false))),
            root_owner: Owner::current(),
        };

        store.apply_theme_mode(initial_theme);
        store.refresh_sources();
        if initial_is_local {
            store.hydrate_active_source_sync();
        } else if let Some(snap) = store.load_catalog_snapshot(&initial_source_id) {
            store.apply_catalog_snapshot(&initial_source_id, &snap);
            store.hydrate_active_source_async_with_mode(false);
        } else {
            store.hydrate_active_source_async_with_mode(true);
        }
        store.refresh_cache_stats();

        if let Some(track) = store.current_track.get_untracked() {
            store.load_track_extras(&track);
        }

        // Remove leftover files from a previous desktop self-update (e.g. old Windows `.exe`).
        #[cfg(feature = "update")]
        std::thread::spawn(updater::cleanup_stale_update_artifacts);

        // Quietly check for a newer app release once on startup in packaged release builds
        // (respecting the persisted 6-hour auto-check cooldown).
        #[cfg(feature = "update")]
        if updater::should_auto_check_on_startup() {
            let stamp_path = store.update_check_stamp_path();
            if updater::is_auto_check_due(&stamp_path, updater::AUTO_CHECK_COOLDOWN) {
                store.spawn_app(async move {
                    timer(Duration::from_secs(4)).await;
                    store.check_app_update(false);
                });
            }
        }

        // Quietly check GitHub-installed plugins for updates on startup (respecting the persisted
        // 24-hour cooldown) and repeat daily while the app stays open, matching `mygo-music`.
        store.spawn_app(async move {
            timer(Duration::from_secs(6)).await;
            store.maybe_check_plugin_updates_auto();
        });
        set_interval(
            Duration::from_secs(PLUGIN_UPDATE_CHECK_INTERVAL_SECS),
            move || {
                store.maybe_check_plugin_updates_auto();
            },
        );

        // Sync playback snapshots & 16-band spectrum from AudioEngine on a 60ms interval.
        set_interval(Duration::from_millis(60), move || {
            store.sync_from_audio_engine();
        });

        // Listen for `mygo-music://install-plugin?repo=...` and `nsh-music://...` links.
        store.spawn_app(async move {
            loop {
                let url = next_url_scheme_open().await;
                if url.is_empty() {
                    break;
                }
                store.handle_deep_link(&url);
            }
        });

        store
    }

    fn spawn_app(&self, future: impl Future<Output = ()> + 'static) {
        let origin = current_popup_window_id();
        self.root_owner.run(move || {
            spawn(ScopedWindowFuture {
                window_id: origin,
                inner: Box::pin(future),
            });
        });
    }

    fn spawn_app_in(&self, target: AppWindow, future: impl Future<Output = ()> + 'static) {
        let window_id = Some(SharedString::from(target.id()));
        self.root_owner.run(move || {
            spawn(ScopedWindowFuture {
                window_id,
                inner: Box::pin(future),
            });
        });
    }

    /// Translates `key` in the current reactive locale.
    pub fn t(&self, key: &str) -> SharedString {
        let loc = self.locale.get();
        SharedString::from(I18n::t(loc, key).to_owned())
    }

    /// Formats a localized string template with `{name}` substitutions.
    pub fn t_fmt(&self, key: &str, args: &[(&str, &str)]) -> SharedString {
        let loc = self.locale.get();
        SharedString::from(I18n::t_fmt(loc, key, args))
    }

    /// Returns the underlying `LocalMusicSource`.
    pub fn local_source(&self) -> Arc<LocalMusicSource> {
        self.local.get()
    }

    /// Returns the underlying `PluginManager`.
    pub fn plugin_manager(&self) -> Arc<PluginManager> {
        self.plugin_mgr.get()
    }

    /// Returns the underlying `AudioEngine`.
    pub fn audio_engine(&self) -> AudioEngine {
        self.audio.get()
    }

    /// Returns the underlying `ArtworkLoader`.
    pub fn artwork_loader(&self) -> ArtworkLoader {
        self.artwork.get()
    }

    /// Returns the localized display name for `entry` (`Local Files` localized via i18n).
    pub fn source_display_name(&self, info: &SourceInfo) -> SharedString {
        if info.id == LocalMusicSource::SOURCE_ID || info.id.is_empty() {
            self.t("source.local")
        } else {
            SharedString::from(info.name.clone())
        }
    }

    /// Localized label for the currently active source.
    pub fn active_source_name(&self) -> SharedString {
        self.active_source_entry()
            .map(|e| self.source_display_name(&e.info))
            .unwrap_or_else(|| self.t("source.local"))
    }

    /// Returns the `SourceEntry` metadata for the currently selected source.
    pub fn active_source_entry(&self) -> Option<SourceEntry> {
        let id = self.active_source_id.get();
        self.sources
            .with(|list| list.iter().find(|s| s.info.id == id).cloned())
    }

    /// Source-defined navigation metadata applies to every shell and page title.
    pub fn nav_item(&self, label: &str) -> Option<nsh_music_core::model::NavItem> {
        let builtin = match label {
            "nav.home" => "home",
            "nav.liked" => "liked",
            "nav.saved_albums" => "savedAlbums",
            "nav.stations" | "nav.radio" => "stations",
            "nav.podcasts" => "shows",
            _ => return None,
        };
        let id = self.active_source_id.get();
        self.sources.with(|list| {
            list.iter()
                .find(|source| source.info.id == id)?
                .info
                .navigation
                .iter()
                .find(|item| item.builtin == builtin)
                .cloned()
        })
    }

    pub fn nav_label(&self, label: &str) -> SharedString {
        self.nav_item(label)
            .filter(|item| !item.title.trim().is_empty())
            .map(|item| SharedString::from(item.title))
            .unwrap_or_else(|| self.t(label))
    }

    pub fn has_playlists(&self) -> bool {
        self.active_can("playlists")
            || self.active_can("createPlaylist")
            || self.active_can("savePlaylist")
    }

    /// Reactively checks whether the active source supports `cap` (e.g. `"stations"`, `"comments"`).
    pub fn active_can(&self, cap: &str) -> bool {
        let id = self.active_source_id.get();
        self.sources.with(|list| {
            list.iter()
                .find(|s| s.info.id == id)
                .is_some_and(|e| e.capabilities.contains(cap))
        })
    }

    /// Resolves the currently active [`MusicSource`].
    pub fn active_source(&self) -> Arc<dyn MusicSource> {
        let id = self.active_source_id.get_untracked();
        self.source_by_id(&id)
    }

    /// Resolves a [`MusicSource`] by ID, falling back to `LocalMusicSource`.
    pub fn source_by_id(&self, source_id: &str) -> Arc<dyn MusicSource> {
        if source_id.is_empty() || source_id == LocalMusicSource::SOURCE_ID {
            return self.local.get() as Arc<dyn MusicSource>;
        }
        if let Some(plugin) = self.plugin_mgr.with(|m| m.get(source_id)) {
            return plugin as Arc<dyn MusicSource>;
        }
        self.local.get() as Arc<dyn MusicSource>
    }

    // -------------------------------------------------------------------------
    // Navigation & Shell
    // -------------------------------------------------------------------------

    /// Navigates to `next`, clearing forward history and loading page data.
    pub fn navigate(&self, next: Route) {
        if next == Route::Search && !untracked(|| self.active_can("search")) {
            return;
        }
        let next = match next {
            Route::Plugins => {
                self.settings_section.set(SettingsSection::Plugins);
                let form = untracked(theme::detect_device_form);
                match form {
                    theme::DeviceForm::Desktop => {
                        if self.mobile_drawer_open.get_untracked() {
                            self.mobile_drawer_open.set(false);
                        }
                        self.open_settings_window(SettingsSection::Plugins);
                        return;
                    }
                    theme::DeviceForm::Pad { .. } => Route::Settings,
                    theme::DeviceForm::Phone => Route::SettingsDetail(SettingsSection::Plugins),
                }
            }
            Route::SettingsDetail(section) => {
                self.settings_section.set(section);
                Route::SettingsDetail(section)
            }
            Route::PluginDetail { id } => {
                self.settings_section.set(SettingsSection::Plugins);
                Route::PluginDetail { id }
            }
            other => other,
        };

        let current = self.route.get_untracked();
        if current != next {
            batch(|| {
                self.route.set(next.clone());
                if self.nav_forward.with_untracked(|f| !f.is_empty()) {
                    self.nav_forward.update(Vec::clear);
                }
                if self.page_scrolled.get_untracked() {
                    self.page_scrolled.set(false);
                }
                if self.search_suggest_open.get_untracked() {
                    self.dismiss_search_suggestions();
                }
                if self.mobile_drawer_open.get_untracked() {
                    self.mobile_drawer_open.set(false);
                }
                let entry = if next == Route::Search
                    && self.search_query.with_untracked(|q| !q.trim().is_empty())
                {
                    Route::SearchVisit {
                        query: self.search_query.get_untracked(),
                        kind: self.search_tab.get_untracked(),
                    }
                } else {
                    next.clone()
                };
                self.nav_history.update(|hist| {
                    if hist.last() != Some(&entry) {
                        hist.push(entry);
                        if hist.len() > 32 {
                            let overflow = hist.len() - 32;
                            hist.drain(..overflow);
                        }
                    }
                });
            });
            self.load_data_for_route(&next);
        } else if self.mobile_drawer_open.get_untracked() {
            self.mobile_drawer_open.set(false);
        }
    }

    /// Switches directly to a Phone/mobile root tab, resetting navigation history
    /// so top-level root tabs never show a back button.
    pub fn switch_tab(&self, root: Route) {
        if self.route.get_untracked() == root {
            batch(|| {
                let history_matches = self
                    .nav_history
                    .with_untracked(|hist| hist.len() == 1 && hist.first() == Some(&root));
                if !history_matches {
                    self.nav_history.set(vec![root.clone()]);
                }
                if self.nav_forward.with_untracked(|f| !f.is_empty()) {
                    self.nav_forward.update(Vec::clear);
                }
                if self.page_scrolled.get_untracked() {
                    self.page_scrolled.set(false);
                }
                if self.search_suggest_open.get_untracked() {
                    self.dismiss_search_suggestions();
                }
                if self.mobile_drawer_open.get_untracked() {
                    self.mobile_drawer_open.set(false);
                }
            });
            return;
        }

        batch(|| {
            self.route.set(root.clone());
            self.nav_history.set(vec![root.clone()]);
            if self.nav_forward.with_untracked(|f| !f.is_empty()) {
                self.nav_forward.update(Vec::clear);
            }
            if self.page_scrolled.get_untracked() {
                self.page_scrolled.set(false);
            }
            if self.search_suggest_open.get_untracked() {
                self.dismiss_search_suggestions();
            }
            if self.mobile_drawer_open.get_untracked() {
                self.mobile_drawer_open.set(false);
            }
        });
        self.load_data_for_route(&root);
    }

    /// Returns whether `route` is a pushed secondary screen on Phone (shows `<` back bar).
    pub fn is_phone_secondary_route(route: &Route) -> bool {
        Self::phone_route_depth(route) > 0
    }

    /// Navigation hierarchy depth for Phone push/pop transitions:
    /// - `0`: root tabs (`Home`, root `Browse`, `Library`, `Settings`)
    /// - `1`: Level-2 pushed screens (`SettingsDetail`, `Search`, detail pages, etc.)
    /// - `2`: Level-3 deep detail screens (`PluginDetail`)
    pub fn phone_route_depth(route: &Route) -> u8 {
        match route {
            Route::Home | Route::Library | Route::Settings => 0,
            Route::Browse { page, .. } => u8::from(!page.is_empty()),
            Route::PluginDetail { .. } => 2,
            _ => 1,
        }
    }

    /// Returns whether `route` is a Settings / Plugin configuration screen.
    pub fn is_settings_route(route: &Route) -> bool {
        matches!(
            route,
            Route::Settings
                | Route::SettingsDetail(_)
                | Route::Plugins
                | Route::PluginDetail { .. }
        )
    }

    /// Returns whether the mobile floating mini-player / player dock should be
    /// visible on `route`: shown on music discovery, browsing, library, search,
    /// and detail screens, and hidden on Settings & Plugin management routes.
    pub fn shows_mobile_mini_player(route: &Route) -> bool {
        !Self::is_settings_route(route)
    }

    /// Returns whether this binary was compiled for a mobile sandbox target (iOS, Android, HarmonyOS).
    pub fn is_mobile_runtime(&self) -> bool {
        cfg!(any(
            target_os = "ios",
            target_os = "android",
            target_env = "ohos"
        ))
    }

    /// Returns the app-private sandbox downloads directory (used for direct
    /// offline music downloads on mobile platforms).
    pub fn downloads_dir(&self) -> PathBuf {
        self.downloads_dir.get()
    }

    /// Records which top-level desktop window currently holds user focus.
    pub fn set_focused_window(&self, window: AppWindow) {
        let clamped = self.clamp_popup_window(window);
        if self.focused_window.get_untracked() != clamped {
            self.focused_window.set(clamped);
        }
    }

    fn clamp_popup_window(&self, window: AppWindow) -> AppWindow {
        if window == AppWindow::Settings
            && os().is_desktop()
            && self.settings_window_open.get_untracked()
        {
            AppWindow::Settings
        } else {
            AppWindow::Main
        }
    }

    /// Resolves which window should host a popup (toast or modal) triggered right now.
    pub fn resolve_popup_window(&self) -> AppWindow {
        let origin = current_popup_window_id();
        let id = resolve_popup_window_id(
            origin.as_deref(),
            self.settings_window_open,
            self.focused_window,
        );
        AppWindow::from_id(id.as_ref())
    }

    /// Returns whether an active modal is currently owned by `window`.
    pub fn modal_belongs_to(&self, window: AppWindow) -> bool {
        if matches!(self.active_modal.get_untracked(), ActiveModal::None) {
            return false;
        }
        let owner = if os().is_desktop() && self.settings_window_open.get_untracked() {
            self.active_modal_window.get_untracked()
        } else {
            AppWindow::Main
        };
        owner == window
    }

    /// Opens the desktop Settings window (or selects `section` inside Settings) and refreshes stats.
    pub fn open_settings_window(&self, section: SettingsSection) {
        batch(|| {
            self.settings_section.set(section);
            self.settings_window_open.set(true);
            if os().is_desktop() {
                self.focused_window.set(AppWindow::Settings);
            }
            self.settings_window_focus_seq
                .update(|seq| *seq = seq.saturating_add(1));
        });
        self.refresh_cache_stats();
        if section == SettingsSection::Plugins {
            self.refresh_sources();
        }
    }

    /// Closes the desktop Settings window, clearing its transient toasts and owned modals.
    pub fn close_settings_window(&self) {
        self.toasts.clear_window(SETTINGS_WINDOW_ID);
        let active_in_settings = !matches!(self.active_modal.get_untracked(), ActiveModal::None)
            && self.active_modal_window.get_untracked() == AppWindow::Settings;
        if active_in_settings {
            #[cfg(feature = "update")]
            if matches!(self.active_modal.get_untracked(), ActiveModal::AppUpdate)
                && self
                    .app_update_state
                    .with_untracked(AppUpdateState::is_installing)
            {
                self.active_modal_window.set(AppWindow::Main);
            } else {
                self.close_modal();
            }
            #[cfg(not(feature = "update"))]
            self.close_modal();
        }
        batch(|| {
            self.settings_window_open.set(false);
            if self.focused_window.get_untracked() == AppWindow::Settings {
                self.focused_window.set(AppWindow::Main);
            }
        });
    }

    /// Opens (or re-opens) the primary desktop window and signals focus.
    pub fn open_main_window(&self) {
        batch(|| {
            self.main_window_open.set(true);
            self.focused_window.set(AppWindow::Main);
            self.main_window_focus_seq
                .update(|seq| *seq = seq.saturating_add(1));
        });
    }

    /// Closes the primary desktop window along with the Settings child window.
    pub fn close_main_window(&self) {
        self.toasts.clear_window(MAIN_WINDOW_ID);
        self.toasts.clear_window(SETTINGS_WINDOW_ID);
        if !matches!(self.active_modal.get_untracked(), ActiveModal::None) {
            #[cfg(feature = "update")]
            if matches!(self.active_modal.get_untracked(), ActiveModal::AppUpdate)
                && self
                    .app_update_state
                    .with_untracked(AppUpdateState::is_installing)
            {
                self.active_modal_window.set(AppWindow::Main);
            } else {
                self.close_modal();
            }
            #[cfg(not(feature = "update"))]
            self.close_modal();
        }
        batch(|| {
            self.main_window_open.set(false);
            self.settings_window_open.set(false);
            self.focused_window.set(AppWindow::Main);
        });
    }

    fn restore_history_entry(&self, entry: &Route) {
        if let Route::SearchVisit { query, kind } = entry {
            self.route.set(Route::Search);
            self.search_tab.set(*kind);
            self.request_search(query, SearchRequest::Restore);
        } else {
            self.route.set(entry.clone());
            if entry == &Route::Search {
                self.clear_search();
            }
        }
    }

    /// Pops one entry from navigation history into the forward stack.
    pub fn go_back(&self) -> bool {
        let current = self
            .nav_history
            .with_untracked(|hist| hist.last().cloned())
            .unwrap_or_default();
        let prev = self.nav_history.with_untracked(|hist| {
            if hist.len() > 1 {
                hist.get(hist.len() - 2).cloned()
            } else {
                None
            }
        });
        if let Some(target) = prev {
            batch(|| {
                self.nav_history.update(|hist| {
                    if hist.len() > 1 {
                        hist.pop();
                    }
                });
                self.nav_forward.update(|fwd| fwd.push(current));
                self.restore_history_entry(&target);
                self.page_scrolled.set(false);
                self.dismiss_search_suggestions();
            });
            self.load_data_for_route(&target);
            true
        } else {
            false
        }
    }

    /// Navigates forward along previously popped routes.
    pub fn go_forward(&self) -> bool {
        let next = self.nav_forward.with_untracked(|fwd| fwd.last().cloned());
        if let Some(target) = next {
            batch(|| {
                self.nav_forward.update(|fwd| {
                    fwd.pop();
                });
                self.nav_history.update(|hist| {
                    if hist.last() != Some(&target) {
                        hist.push(target.clone());
                    }
                });
                self.restore_history_entry(&target);
                self.page_scrolled.set(false);
                self.dismiss_search_suggestions();
            });
            self.load_data_for_route(&target);
            true
        } else {
            false
        }
    }

    pub fn can_go_back(&self) -> bool {
        self.nav_history.with(|h| h.len() > 1)
    }

    pub fn can_go_forward(&self) -> bool {
        self.nav_forward.with(|f| !f.is_empty())
    }

    pub fn toggle_sidebar(&self) {
        self.sidebar_collapsed.update(|c| *c = !*c);
    }

    pub fn set_mobile_drawer_open(&self, open: bool) {
        self.mobile_drawer_open.set(open);
    }

    // -------------------------------------------------------------------------
    // Sources & Plugins
    // -------------------------------------------------------------------------

    /// Rebuilds the `sources` and `plugins` signals and asynchronously refreshes
    /// account status for any loaded plugin supporting `account`.
    pub fn refresh_sources(&self) {
        let existing_accounts: std::collections::HashMap<String, Account> =
            self.sources.with_untracked(|list| {
                list.iter()
                    .filter_map(|e| e.account.clone().map(|a| (e.info.id.clone(), a)))
                    .collect()
            });

        let local = self.local.get();
        let local_entry = SourceEntry {
            info: local.info(),
            compat: local.compatibility_info(),
            is_local: true,
            account: None,
            capabilities: probe_capabilities(local.as_ref()),
        };

        let mut list = vec![local_entry];
        let mut account_probes: Vec<(String, Arc<dyn MusicSource>)> = Vec::new();
        let plugin_sources = self.plugin_mgr.with(|m| m.sources());
        for src in plugin_sources {
            let info = src.info();
            let caps = probe_capabilities(src.as_ref());
            if caps.contains("account") {
                account_probes.push((info.id.clone(), Arc::clone(&src) as Arc<dyn MusicSource>));
            }
            let cached_acc = existing_accounts.get(&info.id).cloned();
            list.push(SourceEntry {
                info,
                compat: src.compatibility_info(),
                is_local: false,
                account: cached_acc,
                capabilities: caps,
            });
        }

        let summaries = self.plugin_mgr.with(|m| m.plugins());

        batch(|| {
            self.sources.set(list);
            self.plugins.set(summaries);
        });

        // Probe plugin accounts in parallel off the UI thread.
        if !account_probes.is_empty() {
            let store = *self;
            self.spawn_app(async move {
                let results = blocking(move || {
                    account_probes
                        .into_iter()
                        .map(|(id, src)| (id, src.account()))
                        .collect::<Vec<_>>()
                })
                .await;
                if let Ok(resolved) = results {
                    let active = store.active_source_id.get_untracked();
                    let changed = store.sources.with_untracked(|entries| {
                        resolved.iter().any(|(id, result)| {
                            *id == active
                                && result.as_ref().is_ok_and(|next| {
                                    entries.iter().any(|e| {
                                        e.info.id == *id
                                            && e.account.as_ref().map(|a| &a.id)
                                                != next.as_ref().map(|a| &a.id)
                                    })
                                })
                        })
                    });
                    if changed {
                        store.reset_like_requests();
                    }
                    store.sources.update(|entries| {
                        for (id, acc_res) in resolved {
                            if let Ok(acc) = acc_res
                                && let Some(entry) = entries.iter_mut().find(|e| e.info.id == id)
                            {
                                entry.account = acc;
                            }
                        }
                    });
                }
            });
        }
    }

    /// Refreshes the `plugins` summary signal (including per-plugin `runtime_error` banners).
    pub fn refresh_plugin_summaries(&self) {
        let summaries = self.plugin_mgr.with(|m| m.plugins());
        self.plugins.set(summaries);
    }

    /// Toggles in-process mobile virtualization compatibility (`ffmpeg`/`yt-dlp` shims vs system `PATH`).
    pub fn set_mobile_virtual_compat(&self, enabled: bool) {
        self.settings.update(|s| {
            s.mobile_virtual_compat = enabled;
        });
        self.persist_settings();
        self.plugin_mgr
            .with(|m| m.set_mobile_virtual_compat(enabled));
        self.invalidate_browse_cache();
        self.refresh_sources();
    }

    fn invalidate_browse_cache(&self) {
        self.browse_cache.with(HashMap::clear);
        self.browse_req_gen.with(|g| *g = g.wrapping_add(1));
    }

    /// Switches the active music source, resetting active playback, browsing
    /// routes/history, search, detail state, and in-flight async requests.
    ///
    /// Re-selecting the already-active source is a safe no-op (closing only
    /// `ActiveModal::SourceSwitcher` if open) so active playback and browsing
    /// are never disrupted.
    pub fn select_source(&self, source_id: &str) {
        let target = if source_id.is_empty() {
            LocalMusicSource::SOURCE_ID.to_owned()
        } else {
            source_id.to_owned()
        };
        let prev_source = self.active_source_id.get_untracked();
        if prev_source == target {
            if matches!(
                self.active_modal.get_untracked(),
                ActiveModal::SourceSwitcher
            ) {
                self.close_modal();
            }
            return;
        }

        let mut prev_snap = self.capture_current_catalog_snapshot();
        if !prev_snap.is_empty() {
            self.catalog_snapshots.with(|map| {
                // Preserve original freshness timestamp so cold-disk snapshots still revalidate.
                prev_snap.fetched_at = map.get(&prev_source).and_then(|s| s.fetched_at);
                map.insert(prev_source, prev_snap);
            });
        }

        // Cancel any active/pending web sign-in responder before closing the modal
        // so the background plugin sign-in worker never hangs.
        if matches!(
            self.active_modal.get_untracked(),
            ActiveModal::WebSignIn { .. }
        ) {
            self.cancel_web_sign_in();
        }

        if self.signing_in_source_id.with(|id| id.is_none()) {
            self.qr_generation.with(|n| *n = n.wrapping_add(1));
            self.signing_in_source.set(None);
        }

        // Invalidate all in-flight source, hydration, browse, and search tasks.
        self.hydrate_gen.with(|g| *g = g.wrapping_add(1));
        self.invalidate_browse_cache();

        // Stop active audio, clear queue/radio refill/OS media controls/Now Playing/lyrics/comments.
        self.reset_playback_state(true);

        let target_snap = if target == LocalMusicSource::SOURCE_ID {
            None
        } else {
            self.load_catalog_snapshot(&target)
        };
        let has_snap = target_snap.is_some();
        let snap_is_fresh = target_snap
            .as_ref()
            .is_some_and(SourceCatalogSnapshot::is_fresh);

        let current_route = self.route.get_untracked();
        let (next_route, next_history) = match current_route {
            Route::SettingsDetail(section) => (
                Route::SettingsDetail(section),
                vec![Route::Settings, Route::SettingsDetail(section)],
            ),
            Route::PluginDetail { id } => (
                Route::PluginDetail { id: id.clone() },
                vec![
                    Route::Settings,
                    Route::SettingsDetail(SettingsSection::Plugins),
                    Route::PluginDetail { id },
                ],
            ),
            Route::Settings => (Route::Settings, vec![Route::Settings]),
            Route::Plugins => (Route::Plugins, vec![Route::Plugins]),
            _ => (Route::Home, vec![Route::Home]),
        };

        let close_source_modal = matches!(
            self.active_modal.get_untracked(),
            ActiveModal::SourceSwitcher
                | ActiveModal::CreatePlaylist { .. }
                | ActiveModal::RenamePlaylist { .. }
                | ActiveModal::QrSignIn { .. }
                | ActiveModal::WebSignIn { .. }
                | ActiveModal::PlaybackDevices
                | ActiveModal::SourceHelp { .. }
                | ActiveModal::PluginConfig { .. }
        );

        batch(|| {
            self.reset_like_requests();
            self.search_pages.with(BoundedCache::clear);
            self.active_source_id.set(target.clone());
            self.source_gen.update(|g| *g = g.wrapping_add(1));

            self.route.set(next_route);
            self.nav_history.set(next_history);
            self.nav_forward.update(Vec::clear);
            self.page_scrolled.set(false);
            self.mobile_drawer_open.set(false);
            self.browse_loading.set(false);

            if close_source_modal {
                self.active_modal.set(ActiveModal::None);
                self.active_modal_window.set(AppWindow::Main);
            }

            if !has_snap {
                self.home_data.set(Browse::default());
                self.browse_data.set(Browse::default());
                self.playlists.set(Vec::new());
                self.liked_tracks.set(Vec::new());
                self.liked_ids.set(HashSet::new());
                self.liked_more.set(false);
                self.liked_loading_more.set(false);
                self.liked_error.set(None);
                self.recent_tracks.set(Vec::new());
                self.saved_albums.set(Vec::new());
                self.saved_albums_more.set(false);
                self.saved_albums_loading_more.set(false);
                self.saved_albums_error.set(None);
                self.stations.set(Vec::new());
                self.podcasts.set(Vec::new());
            }

            self.clear_search();

            self.active_playlist.set(None);
            self.active_album.set(None);
            self.active_artist.set(None);
            self.active_show.set(None);
            self.show_episodes_loading_more.set(false);
            self.show_episodes_error.set(None);
            self.remote_devices.set(Vec::new());
            self.active_remote_device.set(None);

            if matches!(
                self.now_playing_panel.get_untracked(),
                NowPlayingPanel::Comments | NowPlayingPanel::Podcast
            ) {
                self.now_playing_panel.set(self.preferred_lyrics_panel());
            }
        });

        if let Some(ref snap) = target_snap {
            self.apply_catalog_snapshot(&target, snap);
        }
        self.session.with(|s| {
            s.active_source_id = target.clone();
        });
        self.persist_session();

        if target == LocalMusicSource::SOURCE_ID {
            self.hydrate_active_source_sync();
        } else if !snap_is_fresh {
            self.hydrate_active_source_async_with_mode(!has_snap);
        }
    }

    pub fn refresh_home(&self) {
        self.hydrate_active_source_async_with_mode(true);
    }

    fn load_browse_if_needed(&self, page: &str, title: &str) {
        let source_id = self.active_source_id.get_untracked();
        let cached = self
            .browse_cache
            .with(|cache| cache.get(&(source_id, page.to_owned())).cloned());
        if let Some(mut entry) = cached {
            if entry.title.is_empty() && !title.is_empty() {
                entry.title = title.to_owned();
            }
            self.browse_req_gen.with(|g| *g = g.wrapping_add(1));
            batch(|| {
                if self.browse_loading.get_untracked() {
                    self.browse_loading.set(false);
                }
                if self.browse_data.with_untracked(|cur| cur != &entry) {
                    self.browse_data.set(entry);
                }
            });
            return;
        }
        self.fetch_browse(page, title);
    }

    pub fn refresh_browse(&self, page: &str, title: &str) {
        self.fetch_browse(page, title);
    }

    fn fetch_browse(&self, page: &str, title: &str) {
        let src = self.active_source();
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let page_str = page.to_owned();
        let fallback_title = title.to_owned();
        let token = self.browse_req_gen.with(|g| {
            *g = g.wrapping_add(1);
            *g
        });
        if !self.browse_loading.get_untracked() {
            self.browse_loading.set(true);
        }
        let store = *self;
        self.spawn_app_in(AppWindow::Main, async move {
            let page_bg = page_str.clone();
            let res = blocking(move || {
                if page_bg.is_empty() && src.can("home") {
                    src.home()
                } else if !src.can("browse") {
                    Ok(Browse::default())
                } else {
                    src.browse(&page_bg)
                }
            })
            .await;
            let still_current = store.source_gen.get_untracked() == src_gen
                && store.browse_req_gen.with(|g| *g == token)
                && store.active_source_id.get_untracked() == source_id;
            if !still_current {
                return;
            }
            let mut err_msg: Option<String> = None;
            let mut plugin_err = false;
            let mut plugin_ok = false;
            batch(|| {
                if store.browse_loading.get_untracked() {
                    store.browse_loading.set(false);
                }
                match res {
                    Ok(Ok(mut browse)) => {
                        plugin_ok = source_id != LocalMusicSource::SOURCE_ID;
                        if browse.title.is_empty() && !fallback_title.is_empty() {
                            browse.title = fallback_title;
                        }
                        if !browse.sections.is_empty() || source_id == LocalMusicSource::SOURCE_ID {
                            store.browse_cache.with(|cache| {
                                cache.insert((source_id.clone(), page_str), browse.clone())
                            });
                        }
                        if store.browse_data.with_untracked(|cur| cur != &browse) {
                            store.browse_data.set(browse);
                        }
                    }
                    Ok(Err(err)) => {
                        plugin_err = source_id != LocalMusicSource::SOURCE_ID;
                        err_msg = Some(format!("{source_id}: {err}"));
                    }
                    Err(err) => {
                        err_msg = Some(format!("{source_id}: {err}"));
                    }
                }
            });
            if plugin_err
                || (plugin_ok
                    && store.plugins.with_untracked(|list| {
                        list.iter()
                            .any(|p| p.id == source_id && p.runtime_error.is_some())
                    }))
            {
                store.refresh_plugin_summaries();
            }
            if let Some(msg) = err_msg {
                store.toasts.error(msg);
            }
        });
    }

    /// Installs a plugin synchronously (without confirmation UI), returning the display name.
    pub fn install_plugin(&self, spec: &str) -> Result<String, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err("empty plugin source".to_owned());
        }
        let path = Path::new(trimmed);
        let res = self.plugin_mgr.with(|mgr| {
            if path.is_dir() {
                mgr.install_from_dir(path)
            } else if path.is_file() && trimmed.to_ascii_lowercase().ends_with(".zip") {
                mgr.install_from_zip(path)
            } else {
                mgr.install_from_github(trimmed)
            }
        });

        match res {
            Ok(installed) => {
                let name = installed.info().name;
                self.refresh_sources();
                self.toasts
                    .success(self.t_fmt("plugins.installed_fmt", &[("name", &name)]));
                Ok(name)
            }
            Err(err) => {
                let msg = err.to_string();
                self.toasts.error(msg.clone());
                Err(msg)
            }
        }
    }

    fn plugin_picker_stage_root(&self) -> PathBuf {
        self.catalog_cache_dir.get().join("plugin-picker-stage")
    }

    /// Opens the native folder picker to select and stage a local plugin folder for install preview.
    ///
    /// On HarmonyOS phones/tablets (`DocumentSelectMode.FOLDER` is desktop/2-in-1 only),
    /// falls back to `pick_files` (`DocumentSelectMode.FILE`) so users can select either
    /// a plugin `.zip` archive or loose plugin files (`plugin.json` + scripts) directly.
    pub fn pick_and_stage_plugin_folder(&self) {
        let store = *self;
        if uses_harmony_mobile_file_picker() {
            let stage_root = self.plugin_picker_stage_root();
            self.spawn_app(async move {
                let picked = pick_files(harmony_plugin_folder_pick_request()).await;
                if picked.is_empty() {
                    return;
                }
                let res = blocking(move || {
                    prepare_picked_plugin_for_staging_blocking(&picked, &stage_root)
                })
                .await;
                match res {
                    Ok(Ok(StagedPickedPlugin::Zip(zip_path))) => {
                        let cleanup = zip_path.parent().map(Path::to_path_buf);
                        store.stage_zip_plugin_with_cleanup(zip_path, cleanup);
                    }
                    Ok(Ok(StagedPickedPlugin::Dir(dir))) => {
                        let cleanup = Some(dir.clone());
                        store.stage_local_plugin_dir_with_cleanup(dir, cleanup);
                    }
                    Ok(Err(PickedPluginPrepError::TooLarge(name))) => {
                        store
                            .toasts
                            .error(store.t_fmt("import.file_too_large", &[("name", &name)]));
                    }
                    Ok(Err(PickedPluginPrepError::DuplicateFilenames(name))) => {
                        store.toasts.error(
                            store.t_fmt("plugins.import_duplicate_file", &[("name", &name)]),
                        );
                    }
                    Ok(Err(PickedPluginPrepError::NoReadableFiles)) => {
                        store.toasts.error(store.t("plugins.import_no_files"));
                    }
                    Ok(Err(PickedPluginPrepError::Io(err))) => {
                        store
                            .toasts
                            .error(store.t_fmt("import.failed", &[("err", &err)]));
                    }
                    Err(err) => {
                        store.toasts.error(err.to_string());
                    }
                }
            });
            return;
        }

        let title = self.t("plugins.from_folder").to_string();
        let btn = self.t("common.open").to_string();
        self.spawn_app(async move {
            match pick_paths(OpenDialog::folders().title(title).button_label(btn)).await {
                Ok(Some(paths)) => {
                    if let Some(first) = paths.into_iter().next() {
                        store.stage_local_plugin_dir(first);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    store.toasts.error(err);
                }
            }
        });
    }

    /// Opens the native file picker to select and stage a `.zip` plugin archive for install preview.
    ///
    /// On HarmonyOS phones/tablets, uses `pick_files` so the picked URI is opened via
    /// ArkTS `fileIo` while picker permission is active and staged into the app sandbox.
    pub fn pick_and_stage_plugin_zip(&self) {
        let store = *self;
        if uses_harmony_mobile_file_picker() {
            let stage_root = self.plugin_picker_stage_root();
            self.spawn_app(async move {
                let picked = pick_files(harmony_plugin_zip_pick_request()).await;
                if picked.is_empty() {
                    return;
                }
                let res =
                    blocking(move || prepare_picked_plugin_zip_blocking(&picked, &stage_root))
                        .await;
                match res {
                    Ok(Ok(zip_path)) => {
                        let cleanup = zip_path.parent().map(Path::to_path_buf);
                        store.stage_zip_plugin_with_cleanup(zip_path, cleanup);
                    }
                    Ok(Err(PickedPluginPrepError::TooLarge(name))) => {
                        store
                            .toasts
                            .error(store.t_fmt("import.file_too_large", &[("name", &name)]));
                    }
                    Ok(Err(PickedPluginPrepError::DuplicateFilenames(name))) => {
                        store.toasts.error(
                            store.t_fmt("plugins.import_duplicate_file", &[("name", &name)]),
                        );
                    }
                    Ok(Err(PickedPluginPrepError::NoReadableFiles)) => {
                        store.toasts.error(store.t("plugins.import_no_files"));
                    }
                    Ok(Err(PickedPluginPrepError::Io(err))) => {
                        store
                            .toasts
                            .error(store.t_fmt("import.failed", &[("err", &err)]));
                    }
                    Err(err) => {
                        store.toasts.error(err.to_string());
                    }
                }
            });
            return;
        }

        let title = self.t("plugins.from_zip").to_string();
        let btn = self.t("common.open").to_string();
        self.spawn_app(async move {
            match pick_paths(
                OpenDialog::files()
                    .filter(FileFilter::new("ZIP", ["zip"]))
                    .title(title)
                    .button_label(btn),
            )
            .await
            {
                Ok(Some(paths)) => {
                    if let Some(first) = paths.into_iter().next() {
                        store.stage_zip_plugin(first);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    store.toasts.error(err);
                }
            }
        });
    }

    /// Stages a local plugin directory off the UI thread and opens the permission confirmation modal.
    pub fn stage_local_plugin_dir(&self, dir: PathBuf) {
        self.stage_local_plugin_dir_with_cleanup(dir, None);
    }

    fn stage_local_plugin_dir_with_cleanup(&self, dir: PathBuf, cleanup_dir: Option<PathBuf>) {
        if self.plugin_busy.get_untracked() {
            if let Some(temp_dir) = cleanup_dir {
                let _ = std::fs::remove_dir_all(temp_dir);
            }
            return;
        }
        batch(|| {
            self.plugin_busy.set(true);
            self.plugin_error.set(None);
        });
        let mgr = self.plugin_mgr.get();
        let store = *self;
        self.spawn_app(async move {
            let res = blocking(move || {
                let staged = mgr.stage_from_dir(&dir);
                if let Some(temp_dir) = cleanup_dir {
                    let _ = std::fs::remove_dir_all(temp_dir);
                }
                staged
            })
            .await;
            store.plugin_busy.set(false);
            match res {
                Ok(Ok(pending)) => {
                    store.open_modal(ActiveModal::ConfirmPluginInstall { pending });
                }
                Ok(Err(err)) => {
                    let msg = store.format_plugin_error(&err);
                    store.plugin_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
                Err(err) => {
                    let msg = err.to_string();
                    store.plugin_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
            }
        });
    }

    /// Stages a local `.zip` plugin archive off the UI thread and opens the confirmation modal.
    pub fn stage_zip_plugin(&self, zip_path: PathBuf) {
        self.stage_zip_plugin_with_cleanup(zip_path, None);
    }

    fn stage_zip_plugin_with_cleanup(&self, zip_path: PathBuf, cleanup_dir: Option<PathBuf>) {
        if self.plugin_busy.get_untracked() {
            if let Some(temp_dir) = cleanup_dir {
                let _ = std::fs::remove_dir_all(temp_dir);
            }
            return;
        }
        batch(|| {
            self.plugin_busy.set(true);
            self.plugin_error.set(None);
        });
        let mgr = self.plugin_mgr.get();
        let store = *self;
        self.spawn_app(async move {
            let res = blocking(move || {
                let staged = mgr.stage_from_zip(&zip_path);
                if let Some(temp_dir) = cleanup_dir {
                    let _ = std::fs::remove_dir_all(temp_dir);
                }
                staged
            })
            .await;
            store.plugin_busy.set(false);
            match res {
                Ok(Ok(pending)) => {
                    store.open_modal(ActiveModal::ConfirmPluginInstall { pending });
                }
                Ok(Err(err)) => {
                    let msg = store.format_plugin_error(&err);
                    store.plugin_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
                Err(err) => {
                    let msg = err.to_string();
                    store.plugin_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
            }
        });
    }

    /// Downloads and stages a GitHub plugin spec (or detects local path/zip if typed) for confirmation.
    pub fn stage_github_plugin(&self, spec: &str) {
        let trimmed = spec.trim().to_owned();
        if trimmed.is_empty() || self.plugin_busy.get_untracked() {
            return;
        }
        let path = Path::new(&trimmed);
        if path.is_dir() {
            self.stage_local_plugin_dir(path.to_path_buf());
            return;
        }
        if path.is_file() && trimmed.to_ascii_lowercase().ends_with(".zip") {
            self.stage_zip_plugin(path.to_path_buf());
            return;
        }
        self.stage_repository(trimmed);
    }

    // The community directory supplies repository names, never local paths.
    pub fn stage_repository(&self, trimmed: String) {
        if self.plugin_busy.get_untracked() {
            return;
        }
        batch(|| {
            self.plugin_busy.set(true);
            self.plugin_error.set(None);
        });
        let mgr = self.plugin_mgr.get();
        let store = *self;
        self.spawn_app(async move {
            let res = blocking(move || mgr.stage_from_github(&trimmed)).await;
            store.plugin_busy.set(false);
            match res {
                Ok(Ok(pending)) => {
                    store.open_modal(ActiveModal::ConfirmPluginInstall { pending });
                }
                Ok(Err(err)) => {
                    let msg = store.format_plugin_error(&err);
                    store.plugin_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
                Err(err) => {
                    let msg = err.to_string();
                    store.plugin_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
            }
        });
    }

    /// Formats a plugin installer/runtime error into user-facing localized copy.
    fn format_plugin_error(&self, err: &PluginError) -> String {
        match err {
            PluginError::Manifest(ManifestError::NeedsNewerApp {
                plugin, required, ..
            })
            | PluginError::Installer(InstallerError::Manifest(ManifestError::NeedsNewerApp {
                plugin,
                required,
                ..
            })) => self
                .t_fmt(
                    "plugins.needs_newer_app_fmt",
                    &[("plugin", plugin), ("version", required)],
                )
                .to_string(),
            other => other.to_string(),
        }
    }

    /// Returns the number of currently installed plugins that have a newer upstream version
    /// recorded in [`Self::plugin_updates`].
    pub fn available_plugin_update_count(&self) -> usize {
        self.plugins.with(|list| {
            self.plugin_updates.with(|updates| {
                list.iter()
                    .filter(|p| {
                        updates
                            .get(&p.id)
                            .is_some_and(|v| is_newer_version(v, p.installed_origin_version()))
                    })
                    .count()
            })
        })
    }

    /// Returns `true` if at least one installed plugin tracks a GitHub origin.
    pub fn has_github_plugins(&self) -> bool {
        self.plugins
            .with(|list| list.iter().any(|p| p.github_origin_repo().is_some()))
    }

    /// Clears cached update state for `plugin_id` after installation, update, or removal,
    /// persisting `settings.plugin_updates` cleanly.
    fn clear_plugin_update_state(&self, plugin_id: &str) {
        self.plugin_found_releases.with(|map| {
            map.remove(plugin_id);
        });
        let mut settings_changed = false;
        batch(|| {
            self.plugin_updating.update(|set| {
                set.remove(plugin_id);
            });
            self.plugin_check_states.update(|map| {
                map.remove(plugin_id);
            });
            self.plugin_update_errors.update(|map| {
                map.remove(plugin_id);
            });
            self.plugin_updates.update(|map| {
                map.remove(plugin_id);
            });
            self.settings.update(|s| {
                if s.plugin_updates.remove(plugin_id).is_some() {
                    settings_changed = true;
                }
            });
        });
        if settings_changed {
            self.persist_settings();
        }
    }

    /// Completes state cleanup, cache invalidation, hot-reload of active source, and toast
    /// notification after a plugin is installed or updated.
    fn finish_plugin_installed(&self, plugin_id: &str, display_name: &str, is_update: bool) {
        self.clear_plugin_update_state(plugin_id);
        self.refresh_after_plugin_config_change(plugin_id);
        let key = if is_update {
            "plugins.updated_fmt"
        } else {
            "plugins.installed_fmt"
        };
        self.toasts
            .success(self.t_fmt(key, &[("name", display_name)]));
    }

    /// Confirms and activates a staged plugin installation with explicit program grant state.
    pub fn confirm_plugin_install(&self, pending: PendingPluginInstall, granted: bool) {
        if self.plugin_busy.get_untracked() {
            return;
        }
        let is_update = pending.is_update;
        let fallback_name = pending.name.clone();
        batch(|| {
            self.plugin_busy.set(true);
            self.plugin_error.set(None);
        });
        let mgr = self.plugin_mgr.get();
        let store = *self;
        self.spawn_app(async move {
            let res = blocking(move || mgr.apply_staged(&pending, Some(granted))).await;
            store.plugin_busy.set(false);
            match res {
                Ok(Ok(meta)) => {
                    let display_name = store
                        .plugin_mgr
                        .with(|m| m.get(&meta.id).map(|s| s.info().name))
                        .unwrap_or_else(|| {
                            if fallback_name.is_empty() {
                                meta.name.clone()
                            } else {
                                fallback_name
                            }
                        });
                    store.close_modal();
                    store.finish_plugin_installed(&meta.id, &display_name, is_update);
                }
                Ok(Err(err)) => {
                    let msg = store.format_plugin_error(&err);
                    store.plugin_error.set(Some(msg.clone()));
                    store.refresh_sources();
                    store.toasts.error(msg);
                    store.close_modal();
                }
                Err(err) => {
                    let msg = err.to_string();
                    store.plugin_error.set(Some(msg.clone()));
                    store.refresh_sources();
                    store.toasts.error(msg);
                    store.close_modal();
                }
            }
        });
    }

    /// Cancels a staged plugin installation and cleans temporary staging files.
    pub fn cancel_plugin_install(&self, pending: PendingPluginInstall) {
        let mgr = self.plugin_mgr.get();
        self.spawn_app(async move {
            let _ = blocking(move || {
                mgr.cancel_staged(&pending);
            })
            .await;
        });
        self.close_modal();
    }

    pub fn set_plugin_granted(&self, plugin_id: &str, granted: bool) {
        let res = self.plugin_mgr.with(|m| m.set_granted(plugin_id, granted));
        match res {
            Ok(()) => self.refresh_sources(),
            Err(e) => self.toasts.error(e.to_string()),
        }
    }

    /// Returns `true` when the persisted 24-hour automatic plugin update check cooldown has elapsed.
    pub fn is_plugin_auto_check_due(&self, now_secs: u64) -> bool {
        let last = self.settings.with_untracked(|s| s.plugins_checked_at);
        last == 0 || now_secs.saturating_sub(last) >= PLUGIN_UPDATE_CHECK_INTERVAL_SECS
    }

    /// Quietly checks all GitHub-installed plugins for updates at most once every 24 hours,
    /// persisting `plugins_checked_at` and discovered `plugin_updates` (aligned with `mygo-music`'s
    /// `checkPluginUpdates`).
    pub fn maybe_check_plugin_updates_auto(&self) {
        let now = current_unix_secs();
        if !self.is_plugin_auto_check_due(now) {
            return;
        }
        let origins = self.plugin_mgr.with(|m| m.github_plugin_origins());
        if origins.is_empty() {
            return;
        }
        let running = self.plugin_auto_check_running.get();
        if running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        self.settings.update(|s| {
            s.plugins_checked_at = now;
        });
        self.persist_settings();

        let mgr = self.plugin_mgr.get();
        let store = *self;
        self.spawn_app(async move {
            let checked = blocking(move || {
                let mut found: HashMap<String, PluginRelease> = HashMap::new();
                for (id, origin) in origins {
                    match mgr.installer().latest_github_release(&origin.repo) {
                        Ok(rel) => {
                            if is_newer_version(&rel.version, &origin.version) {
                                found.insert(id, rel);
                            }
                        }
                        Err(err) => {
                            log::debug!(
                                target: "nsh_music",
                                "background plugin update check failed for `{id}` ({}): {err}",
                                origin.repo
                            );
                        }
                    }
                }
                found
            })
            .await;

            running.store(false, Ordering::Release);
            let Ok(found) = checked else {
                return;
            };
            store.apply_auto_plugin_update_results(found);
        });
    }

    /// Commits results from a background sweep, filtering against currently installed plugin
    /// versions so updates installed or plugins removed during the sweep are never re-flagged.
    fn apply_auto_plugin_update_results(&self, found: HashMap<String, PluginRelease>) {
        let installed_versions: HashMap<String, String> = self.plugins.with_untracked(|list| {
            list.iter()
                .map(|p| (p.id.clone(), p.installed_origin_version().to_owned()))
                .collect()
        });
        let mut valid_releases = HashMap::new();
        let mut updates_map = BTreeMap::new();
        for (id, rel) in found {
            if let Some(current_ver) = installed_versions.get(&id)
                && is_newer_version(&rel.version, current_ver)
            {
                updates_map.insert(id.clone(), rel.version.clone());
                valid_releases.insert(id, rel);
            }
        }
        self.plugin_found_releases.with(|map| {
            *map = valid_releases;
        });
        batch(|| {
            self.plugin_updates.set(updates_map.clone());
            self.settings.update(|s| {
                s.plugin_updates = updates_map;
            });
        });
        self.persist_settings();
    }

    /// Triggers an immediate manual update check for every GitHub-installed plugin.
    pub fn check_all_plugin_updates_manual(&self) {
        let ids: Vec<String> = self.plugins.with_untracked(|list| {
            list.iter()
                .filter(|p| p.github_origin_repo().is_some())
                .map(|p| p.id.clone())
                .collect()
        });
        for id in ids {
            self.check_plugin_update(&id);
        }
    }

    /// Manually checks a single GitHub-installed plugin for updates (ignoring the 24-hour cooldown)
    /// and updates its inline check status and persisted `plugin_updates` map (aligned with
    /// `mygo-music`'s `checkPluginUpdate`).
    pub fn check_plugin_update(&self, plugin_id: &str) {
        let already_busy = self
            .plugin_check_states
            .with_untracked(|m| matches!(m.get(plugin_id), Some(PluginUpdateCheckState::Checking)))
            || self
                .plugin_updating
                .with_untracked(|set| set.contains(plugin_id));
        if already_busy {
            return;
        }

        let Some((repo, installed_ver)) = self.plugins.with_untracked(|list| {
            list.iter().find(|p| p.id == plugin_id).and_then(|p| {
                Some((
                    p.github_origin_repo()?,
                    p.installed_origin_version().to_owned(),
                ))
            })
        }) else {
            return;
        };

        let pid = plugin_id.to_owned();
        batch(|| {
            self.plugin_check_states.update(|m| {
                m.insert(pid.clone(), PluginUpdateCheckState::Checking);
            });
            self.plugin_update_errors.update(|m| {
                m.remove(&pid);
            });
        });

        let mgr = self.plugin_mgr.get();
        let store = *self;
        let repo_for_log = repo.clone();
        self.spawn_app(async move {
            let res = blocking(move || mgr.installer().latest_github_release(&repo)).await;
            match res {
                Ok(Ok(rel)) => {
                    store.apply_manual_plugin_check_result(&pid, &installed_ver, Ok(rel));
                }
                Ok(Err(err)) => {
                    log::warn!(
                        target: "nsh_music",
                        "manual plugin update check failed for `{pid}` ({repo_for_log}): {err}"
                    );
                    store.apply_manual_plugin_check_result(&pid, &installed_ver, Err(()));
                }
                Err(err) => {
                    log::warn!(
                        target: "nsh_music",
                        "manual plugin update check task failed for `{pid}`: {err}"
                    );
                    store.apply_manual_plugin_check_result(&pid, &installed_ver, Err(()));
                }
            }
        });
    }

    fn apply_manual_plugin_check_result(
        &self,
        plugin_id: &str,
        fallback_installed_ver: &str,
        result: Result<PluginRelease, ()>,
    ) {
        let Ok(rel) = result else {
            self.plugin_check_states.update(|m| {
                m.insert(plugin_id.to_owned(), PluginUpdateCheckState::Failed);
            });
            return;
        };

        let current_ver = self
            .plugins
            .with_untracked(|list| {
                list.iter()
                    .find(|p| p.id == plugin_id)
                    .map(|p| p.installed_origin_version().to_owned())
            })
            .unwrap_or_else(|| fallback_installed_ver.to_owned());

        if is_newer_version(&rel.version, &current_ver) {
            let ver = rel.version.clone();
            self.plugin_found_releases.with(|map| {
                map.insert(plugin_id.to_owned(), rel);
            });
            batch(|| {
                self.plugin_check_states.update(|m| {
                    m.remove(plugin_id);
                });
                self.plugin_updates.update(|m| {
                    m.insert(plugin_id.to_owned(), ver.clone());
                });
                self.settings.update(|s| {
                    s.plugin_updates.insert(plugin_id.to_owned(), ver);
                });
            });
            self.persist_settings();
        } else {
            self.plugin_found_releases.with(|map| {
                map.remove(plugin_id);
            });
            let mut settings_changed = false;
            batch(|| {
                self.plugin_check_states.update(|m| {
                    m.insert(plugin_id.to_owned(), PluginUpdateCheckState::UpToDate);
                });
                self.plugin_updates.update(|m| {
                    m.remove(plugin_id);
                });
                self.settings.update(|s| {
                    if s.plugin_updates.remove(plugin_id).is_some() {
                        settings_changed = true;
                    }
                });
            });
            if settings_changed {
                self.persist_settings();
            }
        }
    }

    /// Downloads and installs the latest release for a GitHub-installed plugin, aligned with
    /// `mygo-music`'s `updatePlugin`:
    ///
    /// - Reuses the cached [`PluginRelease`] from the last check when its version matches.
    /// - Compares incoming declared permissions against installed permissions via
    ///   [`permissions_expanded`]:
    ///   - If new permissions are requested -> opens [`ActiveModal::ConfirmPluginInstall`] so the
    ///     user explicitly reviews and approves them.
    ///   - If permissions did not expand -> installs atomically in-place, preserves plugin data
    ///     and existing grant/enabled state, and hot-reloads the runtime without a modal prompt.
    pub fn update_plugin(&self, plugin_id: &str) {
        if self.plugin_busy.get_untracked()
            || self
                .plugin_updating
                .with_untracked(|set| set.contains(plugin_id))
        {
            return;
        }

        let Some((repo, had_perms, prev_granted)) = self.plugins.with_untracked(|list| {
            list.iter()
                .find(|p| p.id == plugin_id)
                .and_then(|p| Some((p.github_origin_repo()?, p.permissions.clone(), p.granted)))
        }) else {
            return;
        };

        let wanted_ver = self
            .plugin_updates
            .with_untracked(|m| m.get(plugin_id).cloned());
        let cached_release = self.plugin_found_releases.with(|map| {
            map.get(plugin_id)
                .filter(|rel| wanted_ver.as_deref().is_none_or(|v| v == rel.version))
                .cloned()
        });

        let pid = plugin_id.to_owned();
        batch(|| {
            self.plugin_updating.update(|set| {
                set.insert(pid.clone());
            });
            self.plugin_update_errors.update(|m| {
                m.remove(&pid);
            });
            self.plugin_check_states.update(|m| {
                m.remove(&pid);
            });
        });

        let mgr = self.plugin_mgr.get();
        let store = *self;
        self.spawn_app(async move {
            let staged = blocking(move || -> Result<PendingPluginInstall, PluginError> {
                let rel = match cached_release {
                    Some(rel) => rel,
                    None => mgr.installer().latest_github_release(&repo)?,
                };
                mgr.stage_from_release(&rel)
            })
            .await;

            match staged {
                Ok(Ok(pending)) => {
                    store.proceed_with_staged_plugin_update(&pid, had_perms, prev_granted, pending);
                }
                Ok(Err(err)) => {
                    let msg = store.format_plugin_error(&err);
                    batch(|| {
                        store.plugin_updating.update(|set| {
                            set.remove(&pid);
                        });
                        store.plugin_update_errors.update(|m| {
                            m.insert(pid.clone(), msg);
                        });
                    });
                }
                Err(err) => {
                    let msg = err.to_string();
                    batch(|| {
                        store.plugin_updating.update(|set| {
                            set.remove(&pid);
                        });
                        store.plugin_update_errors.update(|m| {
                            m.insert(pid.clone(), msg);
                        });
                    });
                }
            }
        });
    }

    /// Evaluates permission expansion for a staged plugin update and either opens the confirmation
    /// modal (when permissions expanded) or applies the update directly in-place.
    fn proceed_with_staged_plugin_update(
        &self,
        plugin_id: &str,
        had_perms: nsh_music_plugin::PluginPermissions,
        prev_granted: bool,
        pending: PendingPluginInstall,
    ) {
        if permissions_expanded(&had_perms, &pending.permissions) {
            self.plugin_updating.update(|set| {
                set.remove(plugin_id);
            });
            self.open_modal(ActiveModal::ConfirmPluginInstall { pending });
            return;
        }

        let mgr = self.plugin_mgr.get();
        let pid = plugin_id.to_owned();
        let fallback_name = pending.name.clone();
        let store = *self;
        self.spawn_app(async move {
            let res = blocking(move || mgr.apply_staged(&pending, Some(prev_granted))).await;
            match res {
                Ok(Ok(meta)) => {
                    let display_name = store
                        .plugin_mgr
                        .with(|m| m.get(&meta.id).map(|s| s.info().name))
                        .unwrap_or_else(|| {
                            if fallback_name.is_empty() {
                                meta.name.clone()
                            } else {
                                fallback_name
                            }
                        });
                    store.finish_plugin_installed(&meta.id, &display_name, true);
                }
                Ok(Err(err)) => {
                    let msg = store.format_plugin_error(&err);
                    batch(|| {
                        store.plugin_updating.update(|set| {
                            set.remove(&pid);
                        });
                        store.plugin_update_errors.update(|m| {
                            m.insert(pid.clone(), msg);
                        });
                    });
                    store.refresh_sources();
                }
                Err(err) => {
                    let msg = err.to_string();
                    batch(|| {
                        store.plugin_updating.update(|set| {
                            set.remove(&pid);
                        });
                        store.plugin_update_errors.update(|m| {
                            m.insert(pid.clone(), msg);
                        });
                    });
                    store.refresh_sources();
                }
            }
        });
    }

    pub fn open_plugins_folder(&self) {
        let dir = self.plugin_mgr.with(|m| m.plugins_dir().to_path_buf());
        let store = *self;
        self.spawn_app(async move {
            if let Err(err) = open_path(dir).await {
                store.toasts.error(err);
            }
        });
    }

    pub fn reveal_plugin_folder(&self, plugin_id: &str) {
        let dir = self.plugins.with_untracked(|list| {
            list.iter()
                .find(|p| p.id == plugin_id)
                .map(|p| p.dir.clone())
        });
        if let Some(path) = dir {
            let store = *self;
            self.spawn_app(async move {
                if let Err(err) = reveal_path(path).await {
                    store.toasts.error(err);
                }
            });
        }
    }

    pub fn uninstall_plugin(&self, plugin_id: &str) {
        let display_name = self
            .plugins
            .with_untracked(|list| {
                list.iter()
                    .find(|p| p.id == plugin_id)
                    .map(|p| p.name.clone())
            })
            .unwrap_or_else(|| plugin_id.to_owned());

        let res = self.plugin_mgr.with(|m| m.uninstall(plugin_id));
        match res {
            Ok(()) => {
                self.clear_plugin_update_state(plugin_id);
                self.invalidate_browse_cache();
                self.invalidate_source_snapshot(plugin_id);
                if self.active_source_id.get_untracked() == plugin_id {
                    self.select_source(LocalMusicSource::SOURCE_ID);
                }
                self.refresh_sources();
                self.toasts
                    .info(self.t_fmt("plugins.removed_fmt", &[("name", &display_name)]));
            }
            Err(e) => self.toasts.error(e.to_string()),
        }
    }

    pub fn set_plugin_enabled(&self, plugin_id: &str, enabled: bool) {
        let res = self.plugin_mgr.with(|m| m.set_enabled(plugin_id, enabled));
        match res {
            Ok(()) => {
                self.settings.update(|s| {
                    s.set_plugin_enabled(plugin_id, enabled);
                });
                self.persist_settings();
                if !enabled {
                    self.invalidate_browse_cache();
                    if self.active_source_id.get_untracked() == plugin_id {
                        self.select_source(LocalMusicSource::SOURCE_ID);
                    }
                }
                self.refresh_sources();
            }
            Err(e) => self.toasts.error(e.to_string()),
        }
    }

    fn refresh_after_plugin_config_change(&self, plugin_id: &str) {
        self.audio.with(|a| a.clear_resolved_stream_cache());
        self.invalidate_browse_cache();
        self.invalidate_source_snapshot(plugin_id);
        self.refresh_sources();
        if self.active_source_id.get_untracked() == plugin_id {
            // Reloading can change both the source's capabilities and its account.
            self.source_gen.update(|g| *g = g.wrapping_add(1));
            self.reset_account_likes(plugin_id);
            if self.route.get_untracked() == Route::Search
                && !untracked(|| self.active_can("search"))
            {
                self.navigate(Route::Home);
            }
            self.hydrate_active_source_async();
            if let Route::Browse { page, title } = self.route.get_untracked()
                && !page.is_empty()
            {
                self.load_browse_if_needed(&page, &title);
            }
        }
    }

    pub fn reload_plugin(&self, plugin_id: &str) {
        let res = self.plugin_mgr.with(|m| m.reload(plugin_id));
        match res {
            Ok(src) => {
                let name = src.info().name;
                self.refresh_after_plugin_config_change(plugin_id);
                self.toasts
                    .success(self.t_fmt("plugins.reloaded_fmt", &[("name", &name)]));
            }
            Err(e) => self.toasts.error(e.to_string()),
        }
    }

    pub fn plugin_setting(&self, plugin_id: &str, key: &str) -> String {
        self.source_by_id(plugin_id).setting(key)
    }

    pub fn set_plugin_setting(&self, plugin_id: &str, key: &str, value: &str) {
        let src = self.source_by_id(plugin_id);
        let pid_owned = plugin_id.to_owned();
        let key_owned = key.to_owned();
        let val_owned = value.to_owned();
        let store = *self;
        self.spawn_app(async move {
            match blocking(move || src.set_setting(&key_owned, &val_owned)).await {
                Ok(Ok(())) => {
                    store.refresh_after_plugin_config_change(&pid_owned);
                    store.toasts.success(store.t("common.save"));
                }
                Ok(Err(e)) => store.toasts.error(e.to_string()),
                Err(e) => store.toasts.error(e.to_string()),
            }
        });
    }

    /// Returns the configured network proxy for `plugin_id` (defaults to `System`).
    pub fn plugin_proxy(&self, plugin_id: &str) -> nsh_music_core::settings::PluginProxyConfig {
        self.settings.with(|s| s.plugin_proxy(plugin_id))
    }

    /// Returns the configured network proxy for the currently active music source.
    pub fn active_plugin_proxy(&self) -> nsh_music_core::settings::PluginProxyConfig {
        let id = self.active_source_id.get();
        if id.is_empty() || id == LocalMusicSource::SOURCE_ID {
            nsh_music_core::settings::PluginProxyConfig::default()
        } else {
            self.plugin_proxy(&id)
        }
    }

    /// Validates, persists, and applies a per-plugin network proxy live without restarting.
    pub fn set_plugin_proxy(
        &self,
        plugin_id: &str,
        proxy: nsh_music_core::settings::PluginProxyConfig,
    ) -> Result<(), String> {
        proxy.validate()?;
        self.plugin_mgr
            .with(|m| m.set_plugin_proxy(plugin_id, proxy.clone()))?;
        self.settings.update(|s| {
            s.set_plugin_proxy(plugin_id, proxy);
        });
        self.persist_settings();
        self.refresh_after_plugin_config_change(plugin_id);
        Ok(())
    }

    /// Tests connectivity through `proxy` off the UI thread and invokes `on_done` with latency (ms).
    pub fn test_plugin_proxy(
        &self,
        proxy: nsh_music_core::settings::PluginProxyConfig,
        on_done: impl FnOnce(Result<u64, String>) + 'static,
    ) {
        self.spawn_app(async move {
            let res = blocking(move || {
                nsh_music_plugin::test_plugin_proxy(&proxy, "https://www.gstatic.com/generate_204")
            })
            .await;
            let outcome = match res {
                Ok(inner) => inner,
                Err(err) => Err(err.to_string()),
            };
            on_done(outcome);
        });
    }

    /// Resolves a remote UI image URL through the active plugin's configured proxy and caches it
    /// to a local `file://` URI so native `image(...)` widgets never bypass per-plugin proxies.
    pub fn resolve_proxied_image_uri(
        &self,
        raw_url: &str,
        seed: &str,
        size_px: u32,
        on_resolved: impl FnOnce(SharedString) + 'static,
    ) {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
            return;
        }
        let expanded = ArtworkLoader::resolve_template(trimmed, size_px);
        if let Some(hit) = self.artwork.with(|l| l.cached(&expanded, size_px)) {
            on_resolved(hit.uri);
            return;
        }
        let source_id = self.active_source_id.get_untracked();
        let proxy = self.settings.with_untracked(|s| s.plugin_proxy(&source_id));
        let src = self.source_by_id(&source_id);
        let headers = src.request_headers_for(&expanded, RequestKind::Image);
        let loader = self.artwork.get();
        let url_owned = expanded;
        let seed_owned = seed.to_owned();
        self.spawn_app(async move {
            let resolved = background(async move {
                loader
                    .load_with_proxy(&url_owned, size_px, &seed_owned, &headers, Some(&proxy))
                    .await
            })
            .await;
            if let Ok(art) = resolved {
                on_resolved(art.uri);
            }
        });
    }

    /// Immediately applies a freshly authenticated account onto the matching source entry.
    pub fn apply_signed_in_account(&self, source_id: &str, account: Account) {
        self.invalidate_browse_cache();
        self.invalidate_source_snapshot(source_id);
        self.reset_account_likes(source_id);
        self.sources.update(|entries| {
            if let Some(entry) = entries.iter_mut().find(|e| e.info.id == source_id) {
                entry.account = Some(account);
            }
        });
    }

    pub fn sign_in_source(&self, source_id: &str) {
        if self.signing_in_source.with_untracked(Option::is_some) {
            return;
        }
        if let Some(plugin) = self.plugin_manager().get(source_id)
            && plugin.can("qrSignIn")
        {
            let id = source_id.to_owned();
            let origin = self.resolve_popup_window();
            let generation = self.qr_generation.with(|n| {
                *n = n.wrapping_add(1);
                *n
            });
            let store = *self;
            self.signing_in_source.set(Some(id.clone()));
            self.spawn_app_in(origin, store.run_qr_sign_in(id, plugin, origin, generation));
        } else {
            self.sign_in_direct(source_id);
        }
    }

    async fn run_qr_sign_in(
        self,
        id: String,
        plugin: Arc<nsh_music_plugin::PluginSource>,
        origin: AppWindow,
        generation: u64,
    ) {
        let store = self;
        let src = plugin.clone();
        let result = blocking(move || src.get_qr_sign_in()).await;
        if store.qr_generation.get() != generation {
            return;
        }
        store.signing_in_source.set(None);
        if !store
            .plugin_manager()
            .get(&id)
            .is_some_and(|p| Arc::ptr_eq(&p, &plugin))
        {
            return;
        }
        if !matches!(result, Ok(Ok(_))) && plugin.can("signIn") {
            store.sign_in_direct(&id);
            return;
        }
        let Some(session) = store.action_result(&id, result) else {
            return;
        };
        let mut prompt = SignInPrompt {
            qr: session.qr_url,
            text: session.message,
        };
        store.open_modal_in(
            origin,
            ActiveModal::QrSignIn {
                source_id: id.clone(),
                prompt: prompt.clone(),
            },
        );
        if session.token.is_empty() || !plugin.can("pollQrSignIn") {
            return;
        }
        let valid = || {
            store.qr_generation.get() == generation
                && matches!(store.active_modal.get_untracked(),ActiveModal::QrSignIn{source_id,..} if source_id==id)
                && store
                    .plugin_manager()
                    .get(&id)
                    .is_some_and(|p| Arc::ptr_eq(&p, &plugin))
        };
        let start = Instant::now();
        let expiry = Duration::from_secs(if session.expires_in == 0 {
            180
        } else {
            session.expires_in
        });
        loop {
            timer(Duration::from_secs(1)).await;
            if !valid() {
                return;
            }
            if start.elapsed() >= expiry {
                store.toasts.error(store.t("dialog.qr_sign_in.expired"));
                return;
            }
            let src = plugin.clone();
            let token = session.token.clone();
            let reply = blocking(move || {
                let mut reply = src.poll_qr_sign_in(&token)?;
                if reply.status == "confirmed" && reply.account.is_none() && src.can("account") {
                    reply.account = src.account()?;
                }
                Ok(reply)
            })
            .await;
            if !valid() {
                return;
            }
            let Some(status) = store.action_result(&id, reply) else {
                return;
            };
            match status.status.as_str() {
                "pending" | "scanned" => {
                    if !status.message.is_empty() && prompt.text != status.message {
                        prompt.text = status.message;
                        store.open_modal_in(
                            origin,
                            ActiveModal::QrSignIn {
                                source_id: id.clone(),
                                prompt: prompt.clone(),
                            },
                        );
                    }
                }
                "confirmed" => {
                    if let Some(account) = status.account {
                        store.finish_sign_in(&id, account);
                    } else {
                        store.toasts.error(store.t("plugins.not_signed_in"));
                    }
                    return;
                }
                _ => {
                    store.toasts.error(if !status.message.is_empty() {
                        SharedString::from(status.message)
                    } else if status.status == "expired" {
                        store.t("dialog.qr_sign_in.expired")
                    } else {
                        store.t("common.error")
                    });
                    return;
                }
            }
        }
    }

    fn finish_sign_in(&self, id: &str, account: Account) {
        self.apply_signed_in_account(id, account.clone());
        self.refresh_sources();
        if self.active_source_id.get_untracked() == id {
            self.hydrate_active_source_async();
            if let Route::Browse { page, title } = self.route.get_untracked()
                && !page.is_empty()
            {
                self.refresh_browse(&page, &title);
            }
        }
        self.close_modal();
        self.toasts
            .success(self.t_fmt("plugins.signed_in_as", &[("name", &account.name)]));
    }

    fn sign_in_direct(&self, source_id: &str) {
        let src = self.source_by_id(source_id);
        let id = source_id.to_owned();
        let store = *self;
        let origin = self.resolve_popup_window();
        self.signing_in_source.set(Some(id.clone()));
        self.signing_in_source_id.replace(Some(id.clone()));
        self.signing_in_window.replace(Some(origin));
        self.has_sign_in_prompt
            .with(|flag| flag.store(false, Ordering::Release));
        self.pending_sign_in_prompt.with(|m| {
            if let Ok(mut guard) = m.lock() {
                *guard = None;
            }
        });
        self.spawn_app_in(origin, async move {
            let res = blocking(move || src.sign_in()).await;
            store.signing_in_source.set(None);
            store.signing_in_source_id.replace(None);
            store.signing_in_window.replace(None);
            store
                .has_sign_in_prompt
                .with(|flag| flag.store(false, Ordering::Release));
            store.pending_sign_in_prompt.with(|m| {
                if let Ok(mut guard) = m.lock() {
                    *guard = None;
                }
            });
            match res {
                Ok(Ok(account)) => store.finish_sign_in(&id, account),
                Ok(Err(err)) => {
                    if matches!(
                        store.active_modal.get_untracked(),
                        ActiveModal::WebSignIn { .. } | ActiveModal::QrSignIn { .. }
                    ) {
                        store.close_modal();
                    }
                    store.toasts.error(format!("{id}: {err}"));
                }
                Err(err) => {
                    if matches!(
                        store.active_modal.get_untracked(),
                        ActiveModal::WebSignIn { .. } | ActiveModal::QrSignIn { .. }
                    ) {
                        store.close_modal();
                    }
                    store.toasts.error(err.to_string());
                }
            }
        });
    }

    pub fn sign_out_source(&self, source_id: &str) {
        let src = self.source_by_id(source_id);
        let id = source_id.to_owned();
        let store = *self;
        self.spawn_app(async move {
            if store
                .action_result(&id, blocking(move || src.sign_out()).await)
                .is_none()
            {
                return;
            }
            store.reset_account_likes(&id);
            store.invalidate_browse_cache();
            store.invalidate_source_snapshot(&id);
            store.sources.update(|entries| {
                if let Some(entry) = entries.iter_mut().find(|e| e.info.id == id) {
                    entry.account = None;
                }
            });
            store.refresh_sources();
            if store.active_source_id.get_untracked() == id {
                store.hydrate_active_source_async();
                if let Route::Browse { page, title } = store.route.get_untracked()
                    && !page.is_empty()
                {
                    store.refresh_browse(&page, &title);
                }
            }
            store.toasts.info(store.t("plugins.not_signed_in"));
        });
    }

    /// Handles files or directories dragged and dropped onto the application window.
    pub fn handle_dropped_uris(&self, uris: &[String]) {
        for raw in uris {
            let path = url::Url::parse(raw)
                .ok()
                .and_then(|u| u.to_file_path().ok())
                .unwrap_or_else(|| PathBuf::from(raw.strip_prefix("file://").unwrap_or(raw)));
            if path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
            {
                self.stage_zip_plugin(path);
                return;
            }
            if path.is_dir() {
                if looks_like_plugin_dir(&path) {
                    self.stage_local_plugin_dir(path);
                    return;
                }
                self.add_local_folder(path);
                return;
            }
        }
    }

    /// Parses `mygo-music://`, `mygo-music-dev://`, and `nsh-music://` `install-plugin` deep links.
    pub fn handle_deep_link(&self, raw_url: &str) {
        let Some(repo) = parse_install_plugin_deep_link(raw_url) else {
            return;
        };
        if self.now_playing_open.get_untracked() {
            self.close_now_playing();
        }
        if !self.main_window_open.get_untracked() {
            self.open_main_window();
        }
        self.navigate(Route::Plugins);
        let target = if os().is_desktop() && self.settings_window_open.get_untracked() {
            AppWindow::Settings
        } else {
            AppWindow::Main
        };
        with_window_scope(Some(SharedString::from(target.id())), || {
            self.toasts
                .info(self.t_fmt("plugins.staging_repo", &[("repo", &repo)]));
            self.stage_github_plugin(&repo);
        });
    }

    // -------------------------------------------------------------------------
    // Playback & Queue
    // -------------------------------------------------------------------------

    /// Plays a single track immediately (replacing the queue with `[track]`).
    pub fn play_track(&self, track: Track) {
        self.playback_gen.with(|g| *g = g.wrapping_add(1));
        self.active_station_id.replace(None);
        self.queue_continuation.replace(None);
        self.pending_seek.replace(None);
        self.pending_play_intent.replace(None);
        self.audio.with(|a| {
            a.set_queue_refill(None);
            a.play_track(track.clone());
        });
        batch(|| {
            self.queue.set(vec![track.clone()]);
            self.current_index.set(Some(0));
            self.current_track.set(Some(track.clone()));
            self.playback_status.set(PlaybackStatus::Playing);
            self.is_playing.set(true);
            self.scrubber_preview_ms.set(None);
            self.position_ms.set(0);
            self.duration_ms.set(track.duration.max(0) as u64);
        });
        self.on_track_changed(&track);
    }

    /// Plays `tracks` starting from `start_index`.
    pub fn play_list(&self, tracks: Vec<Track>, start_index: usize) {
        self.play_list_with_continuation(tracks, start_index, None);
    }

    /// Tunes into a radio station and installs its auto-refill callback.
    pub fn play_station(&self, station: Station) {
        let src = self.active_source();
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let pb_gen = self.playback_gen.with(|g| {
            *g = g.wrapping_add(1);
            *g
        });
        let station_id = station.id.clone();
        self.active_station_id.replace(Some(station_id.clone()));

        let store = *self;
        self.spawn_app(async move {
            let station_id_bg = station_id.clone();
            let src_bg = Arc::clone(&src);
            let res = blocking(move || src_bg.station_next(&station_id_bg)).await;
            let still_current = store.source_gen.get_untracked() == src_gen
                && store.active_source_id.get_untracked() == source_id
                && store.playback_gen.with(|g| *g == pb_gen);
            if !still_current {
                return;
            }
            if let Ok(Ok(tracks)) = res
                && !tracks.is_empty()
            {
                let offset = tracks.len();
                store.play_list_with_continuation(
                    tracks,
                    0,
                    Some((
                        QueueOrigin::Station {
                            source_id,
                            station_id,
                        },
                        offset,
                        true,
                    )),
                );
            }
        });
    }

    /// Jumps playback to an existing item in the queue without clearing any
    /// active paginated/radio queue continuation.
    pub fn play_from_queue(&self, index: usize) {
        let q = self.queue.get_untracked();
        let Some(selected) = q.get(index).cloned() else {
            return;
        };
        let engine_has_queue = self
            .audio
            .with(|a| !a.snapshot().queue.is_empty() && index < a.snapshot().queue.len());
        if !engine_has_queue {
            self.play_list(q, index);
            return;
        }
        self.playback_gen.with(|g| *g = g.wrapping_add(1));
        self.pending_seek.replace(None);
        self.pending_play_intent.replace(None);
        self.audio.with(|a| a.jump_to_index(index));
        batch(|| {
            self.current_index.set(Some(index));
            self.current_track.set(Some(selected.clone()));
            self.playback_status.set(PlaybackStatus::Playing);
            self.is_playing.set(true);
            self.scrubber_preview_ms.set(None);
            self.position_ms.set(0);
            self.duration_ms.set(selected.duration.max(0) as u64);
        });
        self.on_track_changed(&selected);
    }

    pub fn enqueue(&self, track: Track) {
        self.audio.with(|a| a.enqueue(track.clone()));
        self.queue.update(|q| q.push(track));
        self.toasts.info(self.t("player.add_to_queue"));
    }

    /// Alias for [`Self::enqueue`], matching Now Playing and context menu actions.
    pub fn add_to_queue(&self, track: Track) {
        self.enqueue(track);
    }

    pub fn enqueue_next(&self, track: Track) {
        self.audio.with(|a| a.enqueue_next(track.clone()));
        let insert_at = self
            .current_index
            .get_untracked()
            .map(|i| i + 1)
            .unwrap_or(0);
        self.queue.update(|q| {
            let pos = insert_at.min(q.len());
            q.insert(pos, track);
        });
        self.toasts.info(self.t("player.play_next"));
    }

    /// Alias for [`Self::enqueue_next`], matching Now Playing and context menu actions.
    pub fn play_next(&self, track: Track) {
        self.enqueue_next(track);
    }

    /// Returns a snapshot of the currently loaded track without creating a reactive dependency.
    pub fn current_track_untracked(&self) -> Option<Track> {
        self.current_track.get_untracked()
    }

    /// Navigates to an artist detail page (closing Now Playing if open).
    pub fn go_to_artist(&self, artist_id: &str) {
        let id = artist_id.trim();
        if id.is_empty() {
            return;
        }
        if self.now_playing_open.get_untracked() {
            self.close_now_playing();
        }
        self.navigate(Route::ArtistDetail { id: id.to_owned() });
    }

    /// Navigates to an album detail page (closing Now Playing if open).
    pub fn go_to_album(&self, album_id: &str) {
        let id = album_id.trim();
        if id.is_empty() {
            return;
        }
        if self.now_playing_open.get_untracked() {
            self.close_now_playing();
        }
        self.navigate(Route::AlbumDetail { id: id.to_owned() });
    }

    /// Navigates to a podcast show detail page (closing Now Playing if open).
    pub fn go_to_show(&self, show_id: &str) {
        let id = show_id.trim();
        if id.is_empty() {
            return;
        }
        if self.now_playing_open.get_untracked() {
            self.close_now_playing();
        }
        self.navigate(Route::ShowDetail { id: id.to_owned() });
    }

    /// Navigates to the primary artist of the currently playing track.
    pub fn go_to_current_artist(&self) {
        if let Some(id) = self.current_track.with_untracked(|t| {
            t.as_ref().and_then(|tr| {
                tr.artists
                    .iter()
                    .find(|a| !a.id.is_empty())
                    .map(|a| a.id.clone())
            })
        }) {
            self.go_to_artist(&id);
        }
    }

    /// Navigates to the album of the currently playing track.
    pub fn go_to_current_album(&self) {
        if let Some(id) = self.current_track.with_untracked(|t| {
            t.as_ref()
                .filter(|tr| !tr.album.id.is_empty())
                .map(|tr| tr.album.id.clone())
        }) {
            self.go_to_album(&id);
        }
    }

    /// Navigates to the podcast show of the currently playing episode.
    pub fn go_to_current_show(&self) {
        if let Some(id) = self.current_track.with_untracked(|t| {
            t.as_ref()
                .filter(|tr| !tr.show_id.is_empty())
                .map(|tr| tr.show_id.clone())
        }) {
            self.go_to_show(&id);
        }
    }

    pub fn remove_from_queue(&self, index: usize) {
        self.audio.with(|a| a.remove_from_queue(index));
        self.queue.update(|q| {
            if index < q.len() {
                q.remove(index);
            }
        });
    }

    pub fn clear_queue(&self) {
        self.reset_playback_state(false);
        self.persist_session();
    }

    /// Stops active audio playback, disarms radio auto-refill, clears OS media
    /// controls immediately, invalidates in-flight track/comment/lyrics tasks,
    /// and resets all playback, artwork/accent, spectrum, lyrics, comments, and
    /// persisted queue state.
    pub fn reset_playback_state(&self, close_now_playing: bool) {
        self.playback_gen.with(|g| *g = g.wrapping_add(1));
        self.audio.with(|a| {
            a.set_queue_refill(None);
            a.clear_queue();
            a.remote_controller().clear();
        });
        self.active_station_id.replace(None);
        self.queue_continuation.replace(None);
        self.last_track_id.replace(None);
        self.last_played_reported_id.replace(None);
        self.last_snapshot.replace(None);
        self.pending_seek.replace(None);
        self.pending_play_intent.replace(None);
        self.spectrum_is_zero.replace(true);
        self.pending_remote_toggle_favorite
            .with(|f| f.store(false, Ordering::Release));
        self.session.with(|s| {
            s.queue.clear();
            s.current_index = None;
            s.position_ms = 0;
        });
        batch(|| {
            self.queue.set(Vec::new());
            self.current_index.set(None);
            self.current_track.set(None);
            self.playback_status.set(PlaybackStatus::Stopped);
            self.is_playing.set(false);
            self.current_is_lossless.set(false);
            self.scrubber_preview_ms.set(None);
            self.position_ms.set(0);
            self.duration_ms.set(0);
            self.buffered_ms.set(0);
            self.spectrum.set([0.0; SPECTRUM_BANDS]);
            self.current_artwork_uri.set(SharedString::default());
            self.current_accent.set(theme::default_artwork_accent());
            self.lyrics.set(ParsedLyrics::default());
            self.active_lyric.set(None);
            self.lyrics_loading.set(false);
            self.comments.set(Vec::new());
            self.comments_total.set(0);
            self.comments_more.set(false);
            self.comments_loading_more.set(false);
            self.comments_loading.set(false);
            self.comments_error.set(None);
            if close_now_playing {
                if self.now_playing_open.get_untracked() {
                    self.now_playing_open.set(false);
                }
                if self.stage_fullscreen.get_untracked() {
                    self.stage_fullscreen.set(false);
                }
            }
        });
    }

    pub fn toggle_play(&self) {
        // Keyboard shortcuts and system media commands bypass disabled buttons.
        if self.current_track.with_untracked(Option::is_none)
            && self.queue.with_untracked(Vec::is_empty)
        {
            return;
        }
        let currently_playing = self.is_playing.get_untracked();
        if !currently_playing {
            let status = self.playback_status.get_untracked();
            if matches!(status, PlaybackStatus::Stopped) {
                let q = self.queue.get_untracked();
                let idx = self.current_index.get_untracked().unwrap_or(0);
                if !q.is_empty() {
                    let engine_has_queue = self
                        .audio
                        .with(|a| !a.snapshot().queue.is_empty() && idx < a.snapshot().queue.len());
                    if engine_has_queue {
                        self.play_from_queue(idx);
                    } else {
                        self.play_list(q, idx);
                    }
                    return;
                }
            }
        }
        let next_playing = !currently_playing;
        self.pending_play_intent
            .replace(Some((next_playing, Instant::now())));
        // Send explicit play/pause rather than blind toggle so an asynchronous
        // external interruption arriving before the next 60ms UI poll cannot invert intent.
        self.audio.with(|a| {
            if next_playing {
                a.play();
            } else {
                a.pause();
            }
        });
        batch(|| {
            self.is_playing.set(next_playing);
            self.playback_status.set(if next_playing {
                PlaybackStatus::Playing
            } else {
                PlaybackStatus::Paused
            });
        });
    }

    pub fn play(&self) {
        if !self.is_playing.get_untracked() {
            self.toggle_play();
        }
    }

    pub fn pause(&self) {
        self.pending_play_intent
            .replace(Some((false, Instant::now())));
        self.audio.with(|a| a.pause());
        batch(|| {
            self.is_playing.set(false);
            self.playback_status.set(PlaybackStatus::Paused);
        });
    }

    pub fn next_track(&self) {
        self.playback_gen.with(|g| *g = g.wrapping_add(1));
        self.pending_seek.replace(None);
        self.pending_play_intent.replace(None);
        self.audio.with(|a| a.next_track());
        let q = self.queue.get_untracked();
        if q.is_empty() {
            self.scrubber_preview_ms.set(None);
            return;
        }
        let cur = self.current_index.get_untracked().unwrap_or(0);
        if self.shuffle.get_untracked() {
            self.scrubber_preview_ms.set(None);
            return;
        }
        if cur + 1 < q.len() {
            let next_idx = cur + 1;
            let next_track = q[next_idx].clone();
            batch(|| {
                self.current_index.set(Some(next_idx));
                self.current_track.set(Some(next_track.clone()));
                self.scrubber_preview_ms.set(None);
                self.position_ms.set(0);
                self.duration_ms.set(next_track.duration.max(0) as u64);
                self.is_playing.set(true);
                self.playback_status.set(PlaybackStatus::Playing);
            });
            self.on_track_changed(&next_track);
        } else if self.has_active_queue_continuation() {
            // AudioEngine is awaiting the next paginated/radio batch; show loading
            // instead of optimistically wrapping back to index 0.
            batch(|| {
                self.scrubber_preview_ms.set(None);
                self.playback_status.set(PlaybackStatus::Loading);
            });
        } else if matches!(
            self.repeat.get_untracked(),
            RepeatMode::All | RepeatMode::One
        ) {
            let next_track = q[0].clone();
            batch(|| {
                self.current_index.set(Some(0));
                self.current_track.set(Some(next_track.clone()));
                self.scrubber_preview_ms.set(None);
                self.position_ms.set(0);
                self.duration_ms.set(next_track.duration.max(0) as u64);
                self.is_playing.set(true);
                self.playback_status.set(PlaybackStatus::Playing);
            });
            self.on_track_changed(&next_track);
        } else {
            self.scrubber_preview_ms.set(None);
        }
    }

    pub fn prev_track(&self) {
        self.playback_gen.with(|g| *g = g.wrapping_add(1));
        self.pending_seek.replace(None);
        self.pending_play_intent.replace(None);
        self.audio.with(|a| a.prev_track());
        let q = self.queue.get_untracked();
        if q.is_empty() {
            self.scrubber_preview_ms.set(None);
            return;
        }
        let cur = self.current_index.get_untracked().unwrap_or(0);
        let prev_idx = if cur > 0 { cur - 1 } else { q.len() - 1 };
        let prev_track = q[prev_idx].clone();
        batch(|| {
            self.current_index.set(Some(prev_idx));
            self.current_track.set(Some(prev_track.clone()));
            self.scrubber_preview_ms.set(None);
            self.position_ms.set(0);
            self.duration_ms.set(prev_track.duration.max(0) as u64);
            self.is_playing.set(true);
            self.playback_status.set(PlaybackStatus::Playing);
        });
        self.on_track_changed(&prev_track);
    }

    pub fn seek(&self, position_ms: u64) {
        let dur = self.duration_ms.get_untracked();
        let clamped = if dur > 0 {
            position_ms.min(dur)
        } else {
            position_ms
        };
        self.pending_seek.replace(Some((clamped, Instant::now())));
        log::info!(
            target: "nsh_music_ui",
            "seek requested: {position_ms}ms -> clamped={clamped}ms"
        );
        self.audio.with(|a| a.seek(clamped));
        batch(|| {
            self.scrubber_preview_ms.set(None);
            self.position_ms.set(clamped);
        });
        self.update_active_lyric(clamped);
    }

    pub fn set_volume(&self, volume: f32) {
        let clamped = volume.clamp(0.0, 1.0);
        if (self.volume.get_untracked() - clamped).abs() <= 1e-4 {
            return;
        }
        self.audio.with(|a| a.set_volume(clamped));
        self.volume.set(clamped);
        self.session.with(|s| {
            s.set_volume(clamped);
        });
        self.persist_session();
    }

    pub fn toggle_mute(&self) {
        self.audio.with(|a| a.toggle_mute());
        let next = !self.muted.get_untracked();
        self.muted.set(next);
        self.session.with(|s| {
            s.muted = next;
        });
        self.persist_session();
    }

    pub fn toggle_shuffle(&self) {
        self.audio.with(|a| a.toggle_shuffle());
        let next = !self.shuffle.get_untracked();
        self.shuffle.set(next);
        self.session.with(|s| {
            s.shuffle = next;
        });
        self.persist_session();
    }

    pub fn cycle_repeat(&self) {
        self.audio.with(|a| a.cycle_repeat());
        let next = match self.repeat.get_untracked() {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        };
        self.repeat.set(next);
        self.session.with(|s| {
            s.repeat = next;
        });
        self.persist_session();
    }

    pub fn can_select_device(&self) -> bool {
        self.active_can("remoteDevices") && self.active_can("remoteUse")
    }

    /// Refreshes available remote playback devices from the active source.
    pub fn refresh_remote_devices(&self) {
        self.load_remote_devices(true);
    }

    pub fn load_remote_devices(&self, interactive: bool) {
        if !self.active_can("remoteDevices") {
            return;
        }
        let src = self.active_source();
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let store = *self;
        self.spawn_app(async move {
            let res = blocking(move || src.remote_devices()).await;
            if store.source_gen.get_untracked() != src_gen
                || store.active_source_id.get_untracked() != source_id
            {
                return;
            }
            let devices = if interactive {
                store.action_result(&source_id, res)
            } else {
                res.ok().and_then(Result::ok)
            };
            if let Some(devices) = devices {
                let active_id = devices.iter().find(|d| d.active).map(|d| d.id.clone());
                batch(|| {
                    store.remote_devices.set(devices);
                    store.active_remote_device.set(active_id);
                });
            }
        });
    }

    pub fn select_remote_device(&self, id: String) {
        self.source_action(
            "remoteUse",
            move |src| {
                src.remote_use(&id)?;
                Ok(id)
            },
            move |store, id| {
                store.active_remote_device.set(Some(id));
                if matches!(
                    store.active_modal.get_untracked(),
                    ActiveModal::PlaybackDevices
                ) {
                    store.close_modal();
                }
                store.load_remote_devices(false);
            },
        );
    }

    // -------------------------------------------------------------------------
    // Likes, Playlists, Comments & Local Library
    // -------------------------------------------------------------------------

    // Only explicit user actions may open recovery UI. Background hydration,
    // suggestions and polls must not steal focus from another modal or source.
    fn offer_source_help(&self, source_id: &str, error: &SourceError) -> bool {
        let sign_in = match error {
            SourceError::SignIn(_) => true,
            SourceError::Setup(_) => false,
            _ => return false,
        };
        if self.active_source_id.get_untracked() != source_id
            || source_id == LocalMusicSource::SOURCE_ID
            || self.signing_in_source.with_untracked(Option::is_some)
            || !matches!(self.active_modal.get_untracked(), ActiveModal::None)
            || !self.sources.with_untracked(|sources| {
                sources.iter().any(|entry| {
                    entry.info.id == source_id
                        && (!sign_in
                            || entry.capabilities.contains("signIn")
                            || entry.capabilities.contains("qrSignIn"))
                })
            })
        {
            return false;
        }
        self.open_modal(ActiveModal::SourceHelp {
            source_id: source_id.to_owned(),
            sign_in,
            reason: error.reason().to_owned(),
        });
        true
    }

    /// Surface source rejections and worker failures consistently across shells.
    fn action_result<T>(
        &self,
        source_id: &str,
        result: Result<Result<T, SourceError>, impl std::fmt::Display>,
    ) -> Option<T> {
        let message = match result {
            Ok(Ok(value)) => return Some(value),
            Ok(Err(error)) if self.offer_source_help(source_id, &error) => return None,
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        self.toasts.error(message);
        None
    }

    /// All shells use the same capability, source and account checks for writes.
    /// Apply the result only while the originating library is still active.
    fn source_action<T: Send + 'static>(
        &self,
        capability: &'static str,
        action: impl FnOnce(Arc<dyn MusicSource>) -> Result<T, SourceError> + Send + 'static,
        apply: impl FnOnce(AppStore, T) + 'static,
    ) {
        let src = self.active_source();
        let source_id = self.active_source_id.get_untracked();
        if src.info().id != source_id || !src.can(capability) {
            return;
        }
        let generation = self.source_gen.get_untracked();
        let store = *self;
        let action_source = source_id.clone();
        let listener = move || {
            store.sources.with_untracked(|entries| {
                entries
                    .iter()
                    .find(|e| e.info.id == source_id)
                    .map(|e| e.account.as_ref().map(|a| a.id.clone()))
            })
        };
        let account = listener();
        self.spawn_app(async move {
            let res = blocking(move || action(src)).await;
            if store.source_gen.get_untracked() == generation
                && listener() == account
                && let Some(value) = store.action_result(&action_source, res)
            {
                apply(store, value);
            }
        });
    }

    pub fn set_show_subscription(&self, mut show: Show, subscribed: bool) {
        self.source_action(
            "subscribeShow",
            move |src| {
                src.subscribe_show(&show.id, subscribed)?;
                show.subscribed = subscribed;
                Ok(show)
            },
            move |store, show| {
                let key = (store.active_source_id.get_untracked(), show.id.clone());
                store.show_detail_cache.with(|cache| cache.remove(&key));
                batch(|| {
                    store.active_show.update(|page| {
                        if let Some(page) = page.as_mut().filter(|p| p.show.id == show.id) {
                            page.show.subscribed = subscribed;
                        }
                    });
                    store.podcasts.update(|list| {
                        list.retain(|s| s.id != show.id);
                        if subscribed {
                            list.insert(0, show);
                        }
                    });
                });
            },
        );
    }

    pub fn create_playlist(&self, name: &str) {
        self.create_playlist_and_add(name, None);
    }

    pub fn create_playlist_and_add(&self, name: &str, initial_track_id: Option<String>) {
        let name = name.trim().to_owned();
        if name.is_empty()
            || (initial_track_id.is_some() && !untracked(|| self.active_can("addToPlaylist")))
        {
            return;
        }
        self.source_action(
            "createPlaylist",
            move |src| {
                let mut pl = src.create_playlist(&name)?;
                let mut add_error = None;
                if let Some(tid) = initial_track_id {
                    if let Err(error) = src.add_to_playlist(&pl.id, &[tid]) {
                        add_error = Some(error);
                    } else if src.can("playlist") {
                        pl = src.playlist(&pl.id).unwrap_or(pl);
                    }
                }
                Ok((pl, add_error))
            },
            |store, (pl, add_error)| {
                store.invalidate_playlist_cache(&store.active_source_id.get_untracked(), &pl.id);
                store.playlists.update(|list| {
                    list.retain(|p| p.id != pl.id);
                    list.insert(0, pl.clone());
                });
                store.close_modal();
                if let Some(error) = add_error {
                    store.toasts.error(error.to_string());
                } else {
                    store.toasts.success(pl.name);
                }
            },
        );
    }

    pub fn rename_playlist(&self, id: &str, name: &str) {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return;
        }
        let id = id.to_owned();
        self.source_action(
            "renamePlaylist",
            move |src| {
                src.rename_playlist(&id, &name)?;
                Ok((id, name))
            },
            |store, (id, name)| {
                store.invalidate_playlist_cache(&store.active_source_id.get_untracked(), &id);
                batch(|| {
                    store.playlists.update(|list| {
                        if let Some(p) = list.iter_mut().find(|p| p.id == id) {
                            p.name = name.clone();
                        }
                    });
                    store.active_playlist.update(|ap| {
                        if let Some(p) = ap.as_mut().filter(|p| p.id == id) {
                            p.name = name;
                        }
                    });
                });
                store.close_modal();
            },
        );
    }

    pub fn delete_playlist(&self, id: &str) {
        let id = id.to_owned();
        self.source_action("deletePlaylist", move |src| {
            src.delete_playlist(&id)?;
            Ok(id)
        }, |store, id| {
            store.invalidate_playlist_cache(&store.active_source_id.get_untracked(), &id);
            store.playlists.update(|list| list.retain(|p| p.id != id));
            if matches!(store.route.get_untracked(), Route::PlaylistDetail { id: ref current } if current == &id) {
                store.active_playlist.set(None);
                if !store.go_back() { store.navigate(Route::Library); }
            }
        });
    }

    pub fn save_playlist(&self, mut playlist: Playlist, on: bool) {
        self.source_action(
            "savePlaylist",
            move |src| {
                src.save_playlist(&playlist.id, on)?;
                playlist.saved = on;
                Ok(playlist)
            },
            move |store, pl| {
                store.invalidate_playlist_cache(&store.active_source_id.get_untracked(), &pl.id);
                batch(|| {
                    store.active_playlist.update(|active| {
                        if let Some(current) = active.as_mut().filter(|p| p.id == pl.id) {
                            current.saved = on;
                        }
                    });
                    store.playlists.update(|list| {
                        list.retain(|p| p.id != pl.id);
                        if on {
                            list.push(pl);
                        }
                    });
                });
            },
        );
    }

    fn edit_playlist(
        &self,
        capability: &'static str,
        id: &str,
        edit: impl FnOnce(&dyn MusicSource, &str) -> Result<(), SourceError> + Send + 'static,
    ) {
        let id = id.to_owned();
        self.source_action(
            capability,
            move |src| {
                edit(src.as_ref(), &id)?;
                Ok(id)
            },
            move |store, id| {
                store.invalidate_playlist_cache(&store.active_source_id.get_untracked(), &id);
                if untracked(|| store.active_can("playlist")) {
                    store.reload_playlist(&id);
                }
                if capability == "addToPlaylist" {
                    store.toasts.success(store.t("playlist.add_to"));
                }
            },
        );
    }

    pub fn add_to_playlist(&self, playlist_id: &str, track: Track) {
        self.edit_playlist("addToPlaylist", playlist_id, move |src, id| {
            src.add_to_playlist(id, &[track.id])
        });
    }

    pub fn remove_from_playlist(&self, playlist_id: &str, track_id: &str) {
        let track_id = track_id.to_owned();
        self.edit_playlist("removeFromPlaylist", playlist_id, move |src, id| {
            src.remove_from_playlist(id, &[track_id])
        });
    }

    pub fn move_playlist_track(&self, playlist_id: &str, from: usize, to: usize) {
        self.edit_playlist("movePlaylistTrack", playlist_id, move |src, id| {
            src.move_playlist_track(id, from, to)
        });
    }

    fn reload_playlist(&self, playlist_id: &str) {
        let src = self.active_source();
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let pid = playlist_id.to_owned();
        let store = *self;
        self.spawn_app(async move {
            let pid_bg = pid.clone();
            if let Ok(Ok(pl)) = blocking(move || src.playlist(&pid_bg)).await {
                store
                    .playlist_detail_cache
                    .with(|c| c.insert((source_id.clone(), pid.clone()), pl.clone()));
                if store.source_gen.get_untracked() != src_gen
                    || store.active_source_id.get_untracked() != source_id
                {
                    return;
                }
                batch(|| {
                    store.playlists.update(|list| {
                        if let Some(existing) = list.iter_mut().find(|p| p.id == pid) {
                            *existing = pl.clone();
                        }
                    });
                    if matches!(
                        store.route.get_untracked(),
                        Route::PlaylistDetail { ref id } if id == &pid
                    ) {
                        store.active_playlist.set(Some(pl));
                    }
                });
            }
        });
    }

    pub fn toggle_save_album(&self, album_id: &str, on: bool) {
        let id = album_id.to_owned();
        self.source_action(
            "saveAlbum",
            move |src| {
                src.save_album(&id, on)?;
                Ok(id)
            },
            move |store, id| {
                store
                    .album_detail_cache
                    .with(|c| c.remove(&(store.active_source_id.get_untracked(), id.clone())));
                let album = store.active_album.with_untracked(|ap| {
                    ap.as_ref()
                        .filter(|page| page.album.id == id)
                        .map(|p| p.album.clone())
                });
                store.active_album.update(|ap| {
                    if let Some(page) = ap.as_mut().filter(|p| p.album.id == id) {
                        page.album.saved = on;
                    }
                });
                store.saved_albums.update(|albums| {
                    albums.retain(|a| a.id != id);
                    if on && let Some(mut album) = album {
                        album.saved = true;
                        albums.insert(0, album);
                    }
                });
            },
        );
    }

    pub fn toggle_follow_artist(&self, artist_id: &str, on: bool) {
        let id = artist_id.to_owned();
        self.source_action(
            "followArtist",
            move |src| {
                src.follow_artist(&id, on)?;
                Ok(id)
            },
            move |store, id| {
                store
                    .artist_detail_cache
                    .with(|c| c.remove(&(store.active_source_id.get_untracked(), id.clone())));
                store.active_artist.update(|ap| {
                    if let Some(page) = ap.as_mut().filter(|p| p.artist.id == id) {
                        page.artist.following = on;
                    }
                });
            },
        );
    }

    pub fn post_comment(&self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(track) = self.current_track.get_untracked() else {
            return;
        };
        let pb_gen = self.playback_gen.get();
        let src = self.source_by_id(&track.source);
        let track_id = track.id;
        let track_id_check = track_id.clone();
        let body = trimmed.to_owned();
        let store = *self;
        self.spawn_app(async move {
            let res = blocking(move || src.post_comment(&track_id, &body)).await;
            if store.playback_gen.with(|g| *g != pb_gen)
                || store
                    .last_track_id
                    .with(|id| id.as_deref() != Some(track_id_check.as_str()))
            {
                return;
            }
            if let Some(comment) = store.action_result(&track.source, res) {
                store
                    .comments_cache
                    .with(|c| c.remove(&(track.source, track_id_check)));
                batch(|| {
                    store.comments.update(|list| list.insert(0, comment));
                    store.comments_total.update(|n| *n += 1);
                });
            }
        });
    }

    pub fn toggle_like_comment(&self, comment_id: &str) {
        let Some(track) = self.current_track.get_untracked() else {
            return;
        };
        let Some(on) = self
            .comments
            .with_untracked(|list| list.iter().find(|c| c.id == comment_id).map(|c| !c.liked))
        else {
            return;
        };
        let src = self.source_by_id(&track.source);
        let pb_gen = self.playback_gen.get();
        let tid = track.id;
        let cid = comment_id.to_owned();
        let store = *self;
        self.spawn_app(async move {
            let comment = cid.clone();
            let track_id = tid.clone();
            let result = blocking(move || src.like_comment(&track_id, &comment, on)).await;
            if store.playback_gen.get() != pb_gen
                || store.last_track_id.with(|id| id.as_deref() != Some(&tid))
            {
                return;
            }
            if store.action_result(&track.source, result).is_some() {
                store
                    .comments_cache
                    .with(|c| c.remove(&(track.source, tid)));
                store.comments.update(|list| {
                    if let Some(c) = list.iter_mut().find(|c| c.id == cid && c.liked != on) {
                        c.liked = on;
                        c.likes = if on {
                            c.likes + 1
                        } else {
                            (c.likes - 1).max(0)
                        };
                    }
                });
            }
        });
    }

    /// Opens native folder picker (`multiple = true`) and adds chosen music directories.
    ///
    /// On HarmonyOS phones/tablets (`DocumentSelectMode.FOLDER` requires PC/2-in-1),
    /// falls back to `pick_files` (`DocumentSelectMode.FILE`) and imports picked audio
    /// files, `.lrc` sidecars, and `.zip` music archives into `downloads_dir()/imported`
    /// (isolated from track downloads at depth 0 of `downloads_dir()`) before registering
    /// `downloads_dir()` and rescanning the local library.
    pub fn pick_local_music_folders(&self) {
        let store = *self;
        if uses_harmony_mobile_file_picker() {
            let downloads_dir = self.downloads_dir();
            self.spawn_app(async move {
                let picked = pick_files(harmony_music_pick_request()).await;
                if picked.is_empty() {
                    return;
                }
                let import_dir = downloads_dir.join("imported");
                let res =
                    blocking(move || import_picked_music_files_blocking(&picked, &import_dir))
                        .await;
                match res {
                    Ok(Ok(report)) => {
                        if report.imported_audio == 0 && report.imported_lyrics == 0 {
                            let mut surfaced = false;
                            if report.skipped_too_large.len() == 1 {
                                store.toasts.error(store.t_fmt(
                                    "import.file_too_large",
                                    &[("name", &report.skipped_too_large[0])],
                                ));
                                surfaced = true;
                            } else if !report.skipped_too_large.is_empty() {
                                let count = report.skipped_too_large.len().to_string();
                                store.toasts.error(
                                    store.t_fmt("import.skipped_too_large", &[("count", &count)]),
                                );
                                surfaced = true;
                            }
                            if let Some(err) = report.errors.first() {
                                store
                                    .toasts
                                    .error(store.t_fmt("import.failed", &[("err", err)]));
                                surfaced = true;
                            }
                            if !surfaced {
                                store.toasts.warn(store.t("import.no_audio_found"));
                            }
                            return;
                        }

                        if !report.skipped_too_large.is_empty() {
                            let count = report.skipped_too_large.len().to_string();
                            store.toasts.warn(
                                store.t_fmt("import.skipped_too_large", &[("count", &count)]),
                            );
                        }
                        if let Some(err) = report.errors.first() {
                            store
                                .toasts
                                .warn(store.t_fmt("import.failed", &[("err", err)]));
                        }

                        store.invalidate_browse_cache();
                        store.settings.update(|s| {
                            s.add_local_folder(downloads_dir.clone());
                        });
                        store.persist_settings();
                        store.rescan_local_folders();
                    }
                    Ok(Err(err)) => {
                        store
                            .toasts
                            .error(store.t_fmt("import.failed", &[("err", &err)]));
                    }
                    Err(err) => {
                        store.toasts.error(err.to_string());
                    }
                }
            });
            return;
        }

        let title = self.t("library.add_folder").to_string();
        let btn = self.t("common.add").to_string();
        self.spawn_app(async move {
            match pick_paths(
                OpenDialog::folders()
                    .multiple(true)
                    .title(title)
                    .button_label(btn),
            )
            .await
            {
                Ok(Some(paths)) if !paths.is_empty() => {
                    store.invalidate_browse_cache();
                    store.settings.update(|s| {
                        for p in paths {
                            s.add_local_folder(p);
                        }
                    });
                    store.persist_settings();
                    store.rescan_local_folders();
                }
                Ok(_) => {}
                Err(err) => {
                    store.toasts.error(err);
                }
            }
        });
    }

    pub fn add_local_folder(&self, path: PathBuf) {
        self.settings.update(|s| {
            s.add_local_folder(path);
        });
        self.persist_settings();
        self.rescan_local_folders();
    }

    pub fn remove_local_folder(&self, path: &Path) {
        self.settings.update(|s| {
            s.remove_local_folder(path);
        });
        self.persist_settings();
        self.rescan_local_folders();
    }

    fn finish_local_scan_refresh(&self) {
        self.local_scan_gen.update(|g| *g = g.wrapping_add(1));
        self.lyrics_cache
            .with(|c| c.retain(|(src, _), _| src != LocalMusicSource::SOURCE_ID));
        if let Some(cur) = self.current_track.get_untracked()
            && cur.source == LocalMusicSource::SOURCE_ID
        {
            self.load_track_extras(&cur);
        }
    }

    pub fn rescan_local_folders(&self) {
        self.invalidate_browse_cache();
        let folders = self.settings.with_untracked(|s| s.local_folders.clone());
        let local = self.local.get();
        let store = *self;
        self.spawn_app(async move {
            let report = blocking(move || local.scan_folders(&folders)).await;
            if let Ok(rep) = report {
                store.finish_local_scan_refresh();
                if store.active_source_id.get_untracked() == LocalMusicSource::SOURCE_ID {
                    store.invalidate_browse_cache();
                    store.hydrate_active_source_async();
                }
                let count = rep.added_tracks.to_string();
                store
                    .toasts
                    .success(store.t_fmt("plugins.scan_done_fmt", &[("count", &count)]));
            }
        });
    }

    // -------------------------------------------------------------------------
    // Now Playing Stage
    // -------------------------------------------------------------------------

    /// Returns the listener's last chosen lyrics presentation (`Stage` vs `Lyrics`),
    /// matching `egoist/mygo-music`'s `lyricsPaneChosen`.
    pub fn preferred_lyrics_panel(&self) -> NowPlayingPanel {
        if self.settings.with_untracked(|s| s.lyrics_stage) {
            NowPlayingPanel::Stage
        } else {
            NowPlayingPanel::Lyrics
        }
    }

    pub fn open_now_playing(&self) {
        if !self.now_playing_open.get_untracked() {
            self.now_playing_open.set(true);
        }
    }

    /// Opens Now Playing directly to `panel`.
    pub fn open_now_playing_panel(&self, panel: NowPlayingPanel) {
        self.set_now_playing_panel(panel);
        self.open_now_playing();
    }

    pub fn close_now_playing(&self) {
        batch(|| {
            if self.now_playing_open.get_untracked() {
                self.now_playing_open.set(false);
            }
            if self.stage_fullscreen.get_untracked() {
                self.stage_fullscreen.set(false);
            }
        });
    }

    pub fn set_now_playing_mode(&self, mode: NowPlayingMode) {
        if self.now_playing_mode.get_untracked() == mode {
            return;
        }
        self.now_playing_mode.set(mode);
        self.settings.update(|s| {
            s.default_player_style = PlayerStyle::from(mode);
        });
        self.persist_settings();
    }

    pub fn set_stage_style(&self, style: NowPlayingStageStyle) {
        if self.stage_style.get_untracked() == style {
            return;
        }
        self.stage_style.set(style);
        self.settings.update(|s| {
            s.default_stage_style = style.to_core();
        });
        self.persist_settings();
    }

    pub fn set_now_playing_panel(&self, panel: NowPlayingPanel) {
        if self.now_playing_panel.get_untracked() != panel {
            self.now_playing_panel.set(panel);
        }
        if matches!(panel, NowPlayingPanel::Lyrics | NowPlayingPanel::Stage) {
            let want_stage = panel == NowPlayingPanel::Stage;
            if self.settings.with_untracked(|s| s.lyrics_stage) != want_stage {
                self.settings.update(|s| {
                    s.lyrics_stage = want_stage;
                });
                self.persist_settings();
            }
        }
    }

    pub fn toggle_stage_fullscreen(&self) {
        self.stage_fullscreen.update(|v| *v = !*v);
    }

    pub fn toggle_translation(&self) {
        self.show_translation.update(|v| *v = !*v);
    }

    pub fn toggle_romaji(&self) {
        self.show_romaji.update(|v| *v = !*v);
    }

    // -------------------------------------------------------------------------
    // Search & Debounced Live Suggestions
    // -------------------------------------------------------------------------

    /// The sidebar edits a draft. Only a submission replaces the displayed
    /// query, so a pending suggestion cannot relabel old results or pages.
    pub fn edit_sidebar_search(&self, query: String) {
        if query.trim().is_empty() {
            self.clear_search();
        } else {
            self.sidebar_query.set(query);
        }
        self.request_suggestions();
    }

    pub fn edit_search_page(&self, query: &str, suggest: bool) {
        self.request_search(query, SearchRequest::Typing);
        if suggest && !query.trim().is_empty() && self.active_can("suggest") {
            self.request_suggestions();
        }
    }

    fn invalidate_suggestions(&self) {
        self.search_suggest_gen.with(|g| *g = g.wrapping_add(1));
        self.search_suggestions.set(Vec::new());
    }

    pub fn dismiss_search_suggestions(&self) {
        self.search_suggest_open.set(false);
        self.invalidate_suggestions();
    }

    pub fn request_suggestions(&self) {
        if !untracked(|| self.active_can("search")) {
            self.dismiss_search_suggestions();
            return;
        }
        let query = self.sidebar_query.get_untracked().trim().to_owned();
        self.invalidate_suggestions();
        if query.is_empty() {
            self.search_suggest_open
                .set(!self.recent_searches.with_untracked(Vec::is_empty));
            return;
        }
        // The typed term is itself a selectable option, even without a provider.
        self.search_suggest_open.set(true);
        if !self.active_can("suggest") {
            return;
        }
        let generation = self.search_suggest_gen.get();
        let store = *self;
        self.spawn_app(async move {
            timer(Duration::from_millis(220)).await;
            if store.search_suggest_gen.get() != generation {
                return;
            }
            let src = store.active_source();
            if let Ok(Ok(items)) = blocking(move || src.suggest(&query)).await
                && store.search_suggest_gen.get() == generation
            {
                let mut seen = HashSet::new();
                let suggestions = items
                    .into_iter()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty() && seen.insert(s.clone()))
                    .take(10)
                    .collect();
                store.search_suggestions.set(suggestions);
            }
        });
    }

    /// Forget the previous kind when the field is cleared. While editing a
    /// nonempty search, preserve the user's explicit category.
    pub fn clear_search(&self) {
        if self.route.get_untracked() == Route::Search {
            self.nav_history.update(|hist| {
                if let Some(last @ Route::SearchVisit { .. }) = hist.last_mut() {
                    *last = Route::Search;
                }
            });
        }
        self.search_gen.with(|g| *g = g.wrapping_add(1));
        batch(|| {
            self.dismiss_search_suggestions();
            self.sidebar_query.set(String::new());
            self.search_query.set(String::new());
            self.search_tab.set(SearchKind::Tracks);
            self.search_results.set(SearchResult::default());
            self.search_error.set(None);
            self.search_loading.set(false);
            self.search_loading_more.set(false);
        });
    }

    pub fn search(&self, query: &str) {
        self.request_search(query, SearchRequest::Submit);
    }

    pub fn set_search_tab(&self, kind: SearchKind) {
        if kind == self.search_tab.get_untracked() {
            return;
        }
        batch(|| {
            self.search_tab.set(kind);
            let query = self.search_query.get_untracked();
            if !query.trim().is_empty() {
                self.request_search(&query, SearchRequest::Restore);
            }
        });
    }

    pub fn retry_search(&self) {
        if self.search_results.with_untracked(SearchResult::is_empty) {
            self.request_search(&self.search_query.get_untracked(), SearchRequest::Reload);
        } else {
            self.load_more_search();
        }
    }

    fn remember_search_visit(&self, query: &str, kind: SearchKind, submit: bool) {
        if self.route.get_untracked() != Route::Search {
            return;
        }
        let visit = Route::SearchVisit {
            query: query.to_owned(),
            kind,
        };
        let push = submit && self.nav_history.with_untracked(|hist|
            matches!(hist.last(), Some(Route::SearchVisit { query: old, .. }) if old != query));
        if push {
            self.nav_forward.update(Vec::clear);
        }
        self.nav_history.update(|hist| {
            if push {
                hist.push(visit);
                if hist.len() > 32 {
                    hist.remove(0);
                }
            } else if let Some(last @ (Route::Search | Route::SearchVisit { .. })) = hist.last_mut()
            {
                *last = visit;
            }
        });
    }

    /// Both delayed typing and pagination belong to a single search generation.
    /// Invalidate pending work on edit, before the next debounce timer fires.
    fn request_search(&self, query: &str, request: SearchRequest) {
        if !untracked(|| self.active_can("search")) {
            self.clear_search();
            return;
        }
        let trimmed = query.trim().to_owned();
        if trimmed.is_empty() {
            self.clear_search();
            return;
        }
        let kind = self.search_tab.get_untracked();
        let source_gen = self.source_gen.get_untracked();
        let offset = match request {
            SearchRequest::More(offset) => offset,
            _ => 0,
        };
        let generation = self.search_gen.with(|g| {
            *g = g.wrapping_add(1);
            *g
        });
        let key = (trimmed.clone(), kind);
        let cached = if request == SearchRequest::Restore {
            self.search_pages.with(|cache| cache.get(&key))
        } else {
            None
        };
        let restored = cached.is_some();
        batch(|| {
            if offset == 0 && request != SearchRequest::Typing {
                self.remember_search_visit(&trimmed, kind, request == SearchRequest::Submit);
            }
            self.search_error.set(None);
            self.search_loading.set(offset == 0 && !restored);
            self.search_loading_more.set(offset > 0);
            if offset == 0 {
                self.dismiss_search_suggestions();
                self.search_results.set(cached.unwrap_or_default());
                let field = if request == SearchRequest::Typing {
                    query
                } else {
                    &trimmed
                };
                self.search_query.set(field.to_owned());
                self.sidebar_query.set(field.to_owned());
            }
        });

        if restored {
            return;
        }
        let store = *self;
        self.spawn_app(async move {
            let current = || {
                store.source_gen.get_untracked() == source_gen
                    && store.search_gen.get() == generation
                    && store.search_tab.get_untracked() == kind
            };
            if request == SearchRequest::Typing {
                timer(Duration::from_millis(260)).await;
            }
            if !current() {
                return;
            }
            if request == SearchRequest::Typing {
                store.remember_search_visit(&trimmed, kind, false);
            }
            if offset == 0 {
                store.search_pages.with(|cache| cache.remove(&key));
            }
            if matches!(request, SearchRequest::Typing | SearchRequest::Submit) {
                store.session.with(|s| s.record_search(&trimmed));
                store.persist_session();
                store
                    .recent_searches
                    .set(store.session.with(|s| s.recent_searches.clone()));
            }
            let src = store.active_source();
            let res = blocking(move || src.search(&trimmed, kind, offset)).await;
            if !current() {
                return;
            }
            let source_id = store.active_source_id.get_untracked();
            let result = match res {
                Ok(Ok(page)) => Ok(page),
                Ok(Err(err)) => {
                    if matches!(
                        request,
                        SearchRequest::Submit | SearchRequest::Reload | SearchRequest::More(_)
                    ) && store.route.get_untracked() == Route::Search
                    {
                        store.offer_source_help(&source_id, &err);
                    }
                    Err(err.to_string())
                }
                Err(err) => Err(err.to_string()),
            };
            if source_id != LocalMusicSource::SOURCE_ID
                && (result.is_err()
                    || store.plugins.with_untracked(|list| {
                        list.iter()
                            .any(|p| p.id == source_id && p.runtime_error.is_some())
                    }))
            {
                store.refresh_plugin_summaries();
            }
            let mut sync_search_tracks: Option<(Vec<Track>, usize, bool)> = None;
            batch(|| {
                match result {
                    Ok(page) => {
                        let req_query = key.0.clone();
                        store.search_results.update(|cur| {
                            let before_len = cur.len();
                            let before_tracks = cur.tracks.len();
                            let was_more = cur.more;
                            append_search_page(kind, cur, page);
                            // If a concurrent playback refill already advanced past `offset`,
                            // preserve `more` instead of falsely exhausting pagination.
                            if offset > 0 && before_len > offset && cur.len() == before_len {
                                cur.more = was_more;
                            }
                            if kind == SearchKind::Tracks && offset > 0 {
                                let newly_added = cur.tracks[before_tracks..].to_vec();
                                sync_search_tracks =
                                    Some((newly_added, cur.tracks.len(), cur.more));
                            }
                        });
                        // An empty reply can be transient. Only restore pages
                        // that actually supplied items for this category.
                        if !store.search_results.with_untracked(SearchResult::is_empty) {
                            store.search_pages.with(|cache| {
                                cache.insert(key, store.search_results.get_untracked())
                            });
                        }
                        if let Some((added, new_offset, has_more)) = sync_search_tracks.take() {
                            store.sync_loaded_page_to_active_queue(
                                &QueueOrigin::SearchTracks {
                                    source_id: source_id.clone(),
                                    query: req_query,
                                },
                                &added,
                                new_offset,
                                has_more,
                            );
                        }
                    }
                    Err(message) => store.search_error.set(Some(message)),
                }
                store.search_loading.set(false);
                store.search_loading_more.set(false);
            });
        });
    }

    fn forget_search_pages(&self) {
        self.search_pages.with(BoundedCache::clear);
        self.nav_history
            .update(|h| h.retain(|r| !matches!(r, Route::SearchVisit { .. })));
        self.nav_forward
            .update(|h| h.retain(|r| !matches!(r, Route::SearchVisit { .. })));
    }

    pub fn clear_recent_searches(&self) {
        self.forget_search_pages();
        self.session.with(|s| {
            s.clear_recent_searches();
        });
        self.persist_session();
        self.recent_searches.set(Vec::new());
    }

    // -------------------------------------------------------------------------
    // Pagination (`load_more_*`)
    // -------------------------------------------------------------------------

    /// Auto-loads the next search page on scroll (skips while an error awaits manual retry).
    pub fn load_more_search_auto(&self) {
        if self.search_error.with_untracked(Option::is_some) {
            return;
        }
        self.load_more_search();
    }

    /// Loads the next page of search results for the active query & tab, deduplicating by ID.
    pub fn load_more_search(&self) {
        if self.search_loading.get_untracked() || self.search_loading_more.get_untracked() {
            return;
        }
        let offset = self
            .search_results
            .with_untracked(|r| r.more.then(|| r.len()));
        if let Some(offset) = offset.filter(|n| *n > 0) {
            self.request_search(
                &self.search_query.get_untracked(),
                SearchRequest::More(offset),
            );
        }
    }

    /// Auto-loads the next page of liked tracks on scroll (skips while an error awaits retry).
    pub fn load_more_liked_auto(&self) {
        if self.liked_error.with_untracked(Option::is_some) {
            return;
        }
        self.load_more_liked();
    }

    /// Loads the next page of liked tracks for the active source, deduplicating by ID.
    pub fn load_more_liked(&self) {
        if !self.liked_more.get_untracked() || self.liked_loading_more.get_untracked() {
            return;
        }
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let offset = self.liked_tracks.with_untracked(Vec::len);
        let src = self.active_source();
        batch(|| {
            self.liked_error.set(None);
            self.liked_loading_more.set(true);
        });
        let store = *self;
        self.spawn_app(async move {
            let res = blocking(move || src.liked(offset)).await;
            if store.source_gen.get_untracked() != src_gen
                || store.active_source_id.get_untracked() != source_id
            {
                return;
            }
            store.liked_loading_more.set(false);
            match res {
                Ok(Ok(page)) => {
                    let mut added_ids = Vec::new();
                    let mut added_tracks = Vec::new();
                    let mut before_len = 0usize;
                    let mut after_len = 0usize;
                    store.liked_tracks.update(|list| {
                        before_len = list.len();
                        let mut seen: HashSet<String> = list.iter().map(|t| t.id.clone()).collect();
                        for track in page.tracks {
                            if track.id.is_empty() || seen.insert(track.id.clone()) {
                                if !track.id.is_empty() {
                                    added_ids.push(track.id.clone());
                                }
                                added_tracks.push(track.clone());
                                list.push(track);
                            }
                        }
                        after_len = list.len();
                    });
                    let next_more = if before_len > offset && added_tracks.is_empty() {
                        // A concurrent playback refill already advanced past `offset`.
                        store.liked_more.get_untracked()
                    } else {
                        page.more && !added_tracks.is_empty()
                    };
                    batch(|| {
                        if !added_ids.is_empty() {
                            store.liked_ids.update(|ids| {
                                for id in added_ids {
                                    ids.insert(id);
                                }
                            });
                        }
                        store.liked_more.set(next_more);
                        store.liked_error.set(None);
                    });
                    store.sync_loaded_page_to_active_queue(
                        &QueueOrigin::Liked {
                            source_id: source_id.clone(),
                        },
                        &added_tracks,
                        after_len,
                        next_more,
                    );
                    store.sync_current_favorite();
                }
                Ok(Err(err)) => {
                    let msg = format!("{source_id}: {err}");
                    store.liked_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
                Err(err) => {
                    let msg = format!("{source_id}: {err}");
                    store.liked_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
            }
        });
    }

    /// Auto-loads the next page of saved albums on scroll (skips while an error awaits retry).
    pub fn load_more_saved_albums_auto(&self) {
        if self.saved_albums_error.with_untracked(Option::is_some) {
            return;
        }
        self.load_more_saved_albums();
    }

    /// Loads the next page of saved albums for the active source, deduplicating by ID.
    pub fn load_more_saved_albums(&self) {
        if !self.saved_albums_more.get_untracked() || self.saved_albums_loading_more.get_untracked()
        {
            return;
        }
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let offset = self.saved_albums.with_untracked(Vec::len);
        let src = self.active_source();
        batch(|| {
            self.saved_albums_error.set(None);
            self.saved_albums_loading_more.set(true);
        });
        let store = *self;
        self.spawn_app(async move {
            let res = blocking(move || src.saved_albums(offset)).await;
            if store.source_gen.get_untracked() != src_gen
                || store.active_source_id.get_untracked() != source_id
            {
                return;
            }
            store.saved_albums_loading_more.set(false);
            match res {
                Ok(Ok(page)) => {
                    let mut added = 0usize;
                    store.saved_albums.update(|list| {
                        let mut seen: HashSet<String> = list.iter().map(|a| a.id.clone()).collect();
                        for album in page.albums {
                            if album.id.is_empty() || seen.insert(album.id.clone()) {
                                list.push(album);
                                added += 1;
                            }
                        }
                    });
                    batch(|| {
                        store.saved_albums_more.set(page.more && added > 0);
                        store.saved_albums_error.set(None);
                    });
                }
                Ok(Err(err)) => {
                    let msg = format!("{source_id}: {err}");
                    store.saved_albums_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
                Err(err) => {
                    let msg = format!("{source_id}: {err}");
                    store.saved_albums_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
            }
        });
    }

    /// Auto-loads the next page of podcast episodes on scroll (skips while an error awaits retry).
    pub fn load_more_show_episodes_auto(&self) {
        if self.show_episodes_error.with_untracked(Option::is_some) {
            return;
        }
        self.load_more_show_episodes();
    }

    /// Loads the next page of episodes for the currently open podcast show, deduplicating by ID.
    pub fn load_more_show_episodes(&self) {
        if self.show_episodes_loading_more.get_untracked() {
            return;
        }
        let target = self.active_show.with_untracked(|opt| {
            opt.as_ref()
                .filter(|p| p.more && !p.show.id.is_empty())
                .map(|p| (p.show.id.clone(), p.episodes.len()))
        });
        let Some((show_id, offset)) = target else {
            return;
        };
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let src = self.active_source();
        batch(|| {
            self.show_episodes_error.set(None);
            self.show_episodes_loading_more.set(true);
        });
        let store = *self;
        self.spawn_app(async move {
            let sid_bg = show_id.clone();
            let res = blocking(move || src.show(&sid_bg, offset)).await;
            let still_current = store.source_gen.get_untracked() == src_gen
                && store.active_source_id.get_untracked() == source_id
                && store
                    .active_show
                    .with_untracked(|opt| opt.as_ref().is_some_and(|p| p.show.id == show_id));
            if !still_current {
                return;
            }
            store.show_episodes_loading_more.set(false);
            match res {
                Ok(Ok(page)) => {
                    let mut added_eps = Vec::new();
                    let mut after_len = 0usize;
                    let mut next_more = false;
                    let mut updated_cache: Option<ShowPage> = None;
                    store.active_show.update(|opt| {
                        if let Some(cur) = opt
                            && cur.show.id == show_id
                        {
                            let before_len = cur.episodes.len();
                            let was_more = cur.more;
                            let mut seen: HashSet<String> =
                                cur.episodes.iter().map(|e| e.id.clone()).collect();
                            for ep in page.episodes {
                                if ep.id.is_empty() || seen.insert(ep.id.clone()) {
                                    added_eps.push(ep.clone());
                                    cur.episodes.push(ep);
                                }
                            }
                            after_len = cur.episodes.len();
                            cur.more = if before_len > offset && added_eps.is_empty() {
                                was_more
                            } else {
                                page.more && !added_eps.is_empty()
                            };
                            next_more = cur.more;
                            updated_cache = Some(cur.clone());
                        }
                    });
                    store.show_episodes_error.set(None);
                    if let Some(updated) = updated_cache {
                        store
                            .show_detail_cache
                            .with(|c| c.insert((source_id.clone(), show_id.clone()), updated));
                    }
                    store.sync_loaded_page_to_active_queue(
                        &QueueOrigin::Show {
                            source_id: source_id.clone(),
                            show_id: show_id.clone(),
                        },
                        &added_eps,
                        after_len,
                        next_more,
                    );
                }
                Ok(Err(err)) => {
                    let msg = format!("{source_id}: {err}");
                    store.show_episodes_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
                Err(err) => {
                    let msg = format!("{source_id}: {err}");
                    store.show_episodes_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
            }
        });
    }

    /// Auto-loads the next page of comments on scroll (skips while an error awaits retry).
    pub fn load_more_comments_auto(&self) {
        if self.comments_error.with_untracked(Option::is_some) {
            return;
        }
        self.load_more_comments();
    }

    /// Loads the next page of listener comments for the currently playing track, deduplicating by ID.
    pub fn load_more_comments(&self) {
        if !self.comments_more.get_untracked()
            || self.comments_loading.get_untracked()
            || self.comments_loading_more.get_untracked()
        {
            return;
        }
        let Some(track) = self.current_track.get_untracked() else {
            return;
        };
        let pb_gen = self.playback_gen.get();
        let track_id = track.id.clone();
        let source_id = if track.source.is_empty() {
            self.active_source_id.get_untracked()
        } else {
            track.source.clone()
        };
        let src = self.source_by_id(&source_id);
        let offset = self.comments.with_untracked(Vec::len);
        batch(|| {
            self.comments_error.set(None);
            self.comments_loading_more.set(true);
        });
        let store = *self;
        self.spawn_app(async move {
            let tid_bg = track_id.clone();
            let res = blocking(move || src.comments(&tid_bg, offset)).await;
            let still_current = store.playback_gen.with(|g| *g == pb_gen)
                && store
                    .last_track_id
                    .with(|id| id.as_deref() == Some(track_id.as_str()));
            if !still_current {
                return;
            }
            store.comments_loading_more.set(false);
            match res {
                Ok(Ok(page)) => {
                    let mut added = 0usize;
                    store.comments.update(|list| {
                        let mut seen: HashSet<String> = list.iter().map(|c| c.id.clone()).collect();
                        for c in page.comments {
                            if c.id.is_empty() || seen.insert(c.id.clone()) {
                                list.push(c);
                                added += 1;
                            }
                        }
                    });
                    batch(|| {
                        if page.total > store.comments_total.get_untracked() {
                            store.comments_total.set(page.total);
                        }
                        store.comments_more.set(page.more && added > 0);
                        store.comments_error.set(None);
                    });
                }
                Ok(Err(err)) => {
                    let msg = format!("{source_id}: {err}");
                    store.comments_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
                Err(err) => {
                    let msg = format!("{source_id}: {err}");
                    store.comments_error.set(Some(msg.clone()));
                    store.toasts.error(msg);
                }
            }
        });
    }

    // -------------------------------------------------------------------------
    // Settings, Cache, Experiments, Locale, Theme & Modals
    // -------------------------------------------------------------------------

    pub fn set_locale(&self, locale: Locale) {
        if self.locale.get_untracked() == locale {
            return;
        }
        self.locale.set(locale);
        self.plugin_mgr.with(|m| m.set_locale(locale.code()));
        self.settings.update(|s| {
            s.locale = locale;
        });
        self.persist_settings();
        self.refresh_sources();
    }

    pub fn set_theme(&self, mode: ThemeMode) {
        if self.theme_override.get_untracked() == mode {
            return;
        }
        self.theme_override.set(mode);
        self.apply_theme_mode(mode);
        self.settings.update(|s| {
            s.theme_mode = mode;
        });
        self.persist_settings();
    }

    pub fn set_quality(&self, quality: Quality) {
        self.audio.with(|a| a.set_quality(quality));
        self.settings.update(|s| {
            s.audio_quality = quality;
        });
        self.persist_settings();
    }

    pub fn set_replay_gain(&self, enabled: bool) {
        self.audio.with(|a| a.set_replay_gain_enabled(enabled));
        self.settings.update(|s| {
            s.replay_gain = enabled;
        });
        self.persist_settings();
    }

    pub fn set_crossfade_ms(&self, ms: u32) {
        let clamped = ms.min(nsh_music_core::MAX_CROSSFADE_MS);
        self.audio.with(|a| a.set_crossfade_ms(clamped));
        self.settings.update(|s| {
            s.crossfade_ms = clamped;
        });
        self.persist_settings();
    }

    pub fn set_prefetch_count(&self, count: u32) {
        let clamped = count.min(nsh_music_core::MAX_PREFETCH_COUNT);
        self.audio.with(|a| a.set_prefetch_count(clamped as usize));
        self.settings.update(|s| {
            s.prefetch_count = clamped;
        });
        self.persist_settings();
    }

    pub fn set_cache_max_mb(&self, mb: u64) {
        let clamped = mb.clamp(128, 4096);
        let _ = self
            .audio
            .with(|a| a.set_cache_max_bytes(clamped * 1024 * 1024));
        self.settings.update(|s| {
            s.cache_max_mb = clamped;
        });
        self.persist_settings();
        self.refresh_cache_stats();
    }

    pub fn refresh_cache_stats(&self) {
        let audio_cache = self.audio.with(|a| a.cache().clone());
        let artwork = self.artwork.get();
        let art_dir = artwork.cache_dir().to_path_buf();
        let lyrics_dir = self.lyrics_cache_dir.get();
        let catalog_dir = self.catalog_cache_dir.get();
        let store = *self;
        self.spawn_app(async move {
            let (audio_bytes, extra_bytes) = blocking(move || {
                let audio_bytes = audio_cache.reconcile_disk();
                artwork.prune_missing();
                let extra = dir_file_bytes(&art_dir)
                    .saturating_add(dir_file_bytes(&lyrics_dir))
                    .saturating_add(dir_file_bytes(&catalog_dir));
                (audio_bytes, extra)
            })
            .await
            .unwrap_or((0, 0));
            store.last_audio_cache_bytes.replace(audio_bytes);
            store
                .cache_used_bytes
                .set(audio_bytes.saturating_add(extra_bytes));
        });
    }

    pub fn clear_audio_cache(&self) {
        let _ = self.audio.with(|a| a.clear_cache());
        self.last_audio_cache_bytes.replace(0);
        self.invalidate_browse_cache();
        self.catalog_snapshots.with(HashMap::clear);
        self.lyrics_cache.with(BoundedCache::clear);
        self.search_pages.with(BoundedCache::clear);
        self.comments_cache.with(BoundedCache::clear);
        self.playlist_detail_cache.with(BoundedCache::clear);
        self.album_detail_cache.with(BoundedCache::clear);
        self.artist_detail_cache.with(BoundedCache::clear);
        self.show_detail_cache.with(BoundedCache::clear);

        let artwork = self.artwork.get();
        let lyrics_dir = self.lyrics_cache_dir.get();
        let catalog_dir = self.catalog_cache_dir.get();
        let store = *self;
        self.spawn_app(async move {
            let _ = blocking(move || {
                artwork.clear();
                clear_dir_files(&lyrics_dir);
                clear_dir_files(&catalog_dir);
            })
            .await;
            store.refresh_cache_stats();
            store.toasts.success(store.t("settings.cache.cleared"));
        });
    }

    pub fn set_hot_comments(&self, on: bool) {
        self.settings.update(|s| {
            s.hot_comments = on;
        });
        self.persist_settings();
    }

    pub fn set_stage_sparks(&self, on: bool) {
        self.settings.update(|s| {
            s.stage_sparks = on;
        });
        self.persist_settings();
    }

    pub fn copy_track_title(&self, track: &Track) {
        if !track.name.is_empty() {
            let name = track.name.clone();
            self.spawn_app(async move {
                let _ = set_clipboard_text(name).await;
            });
            self.toasts.info(self.t("common.copied"));
        }
    }

    pub fn copy_track_title_and_artists(&self, track: &Track) {
        let artists = track.artist_names();
        let text = if artists.is_empty() {
            track.name.clone()
        } else {
            format!("{} - {}", track.name, artists)
        };
        if !text.is_empty() {
            self.spawn_app(async move {
                let _ = set_clipboard_text(text).await;
            });
            self.toasts.info(self.t("common.copied"));
        }
    }

    pub fn copy_track_link(&self, track: &Track) {
        if !track.url.is_empty() {
            let url = track.url.clone();
            self.spawn_app(async move {
                let _ = set_clipboard_text(url).await;
            });
            self.toasts.info(self.t("common.copied"));
        }
    }

    pub fn open_external_url(&self, url: &str) {
        let trimmed = url.trim();
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            let target = trimmed.to_owned();
            self.spawn_app(async move {
                let _ = open_url(target).await;
            });
        }
    }

    pub fn can_download_track(&self, track: &Track) -> bool {
        if track.unavailable {
            return false;
        }
        let sid = if track.source.is_empty() {
            self.active_source_id.get()
        } else {
            track.source.clone()
        };
        self.sources.with(|list| {
            list.iter().find(|s| s.info.id == sid).is_some_and(|e| {
                !e.is_local
                    && e.info.playback != nsh_music_core::PlaybackMode::Remote
                    && e.capabilities.contains("stream")
            })
        })
    }

    pub fn download_track(&self, track: Track) {
        if !self.can_download_track(&track) {
            return;
        }
        if self.is_mobile_runtime() {
            self.download_track_to_sandbox(track);
            return;
        }
        let store = *self;
        let source_id = if track.source.is_empty() {
            self.active_source_id.get_untracked()
        } else {
            track.source.clone()
        };
        let src = self.source_by_id(&source_id);
        let quality = self.settings.with_untracked(|s| s.audio_quality);
        let title_label = self.t("track.download").to_string();
        let btn_label = self.t("common.save").to_string();
        let downloading_msg = self.t("track.downloading");

        self.spawn_app(async move {
            // Fast path: if this track is already in the logical track-keyed audio disk cache,
            // open SaveDialog immediately and copy the cached file with zero network wait.
            // If an external cleaner removed the cached file while the dialog was open, fall
            // through seamlessly to downloading from the remote stream into the chosen path.
            let mut chosen_dest: Option<PathBuf> = None;
            let cached_track = store
                .audio
                .with(|a| a.cache().get_cached_track(&source_id, &track.id, quality))
                .filter(|(p, _)| p.is_file());
            if let Some((cached_path, meta)) = cached_track {
                let ext = infer_audio_ext(&meta.media_type, &cached_path.to_string_lossy());
                let dialog = build_download_save_dialog(
                    &track,
                    &ext,
                    title_label.clone(),
                    btn_label.clone(),
                );
                let Ok(Some(dest)) = pick_save_path(dialog).await else {
                    return;
                };
                store.toasts.info(downloading_msg.clone());
                let cached_path_check = cached_path.clone();
                let dest_copy = dest.clone();
                let write_res =
                    blocking(move || copy_file_atomic(&cached_path_check, &dest_copy)).await;
                match write_res {
                    Ok(Ok(())) => {
                        store
                            .toasts
                            .success(store.t_fmt("track.downloaded", &[("name", &track.name)]));
                        return;
                    }
                    _ if !cached_path.is_file() => {
                        if let Some(lk) =
                            nsh_music_audio::cache_key_for_track(&source_id, &track.id, quality)
                        {
                            store.audio.with(|a| a.cache().evict_key(&lk));
                        }
                        chosen_dest = Some(dest);
                    }
                    _ => {
                        store.toasts.error(store.t("track.download_failed"));
                        return;
                    }
                }
            }

            let track_id = track.id.clone();
            let stream_res = blocking(move || src.stream(&track_id, quality)).await;
            let Ok(Ok(stream)) = stream_res else {
                if source_id != LocalMusicSource::SOURCE_ID {
                    store.refresh_plugin_summaries();
                }
                store.toasts.error(store.t("track.download_failed"));
                return;
            };
            if stream.url.trim().is_empty() {
                store.toasts.error(store.t("track.download_failed"));
                return;
            }
            let dest = if let Some(existing_dest) = chosen_dest {
                existing_dest
            } else {
                let ext = infer_audio_ext(&stream.media_type, &stream.url);
                let dialog = build_download_save_dialog(&track, &ext, title_label, btn_label);
                let Ok(Some(dest)) = pick_save_path(dialog).await else {
                    return;
                };
                store.toasts.info(downloading_msg);
                dest
            };
            let src_dl = store.source_by_id(&source_id);
            let stream_proxy = stream.proxy.clone().unwrap_or_else(|| {
                store
                    .settings
                    .with_untracked(|s| s.plugin_proxy(&source_id))
            });
            let cached_url_path = store.audio.with(|a| a.cache().get_cached_path(&stream.url));
            let track_for_dl = track.clone();
            let write_res = blocking(move || {
                download_stream_to_target(
                    &track_for_dl,
                    &stream,
                    src_dl.as_ref(),
                    &stream_proxy,
                    cached_url_path.as_deref(),
                    DownloadDestination::FixedFile(dest),
                )
            })
            .await;

            match write_res {
                Ok(Ok(_)) => {
                    store
                        .toasts
                        .success(store.t_fmt("track.downloaded", &[("name", &track.name)]));
                }
                _ => {
                    store.toasts.error(store.t("track.download_failed"));
                }
            }
        });
    }

    /// Downloads `track` directly into the app's sandbox `downloads/` directory
    /// without prompting for a desktop save dialog, writes a best-effort `.lrc`
    /// lyrics sidecar, and registers/rescans the folder in `LocalMusicSource`.
    pub fn download_track_to_sandbox(&self, track: Track) {
        if !self.can_download_track(&track) {
            return;
        }
        let store = *self;
        let source_id = if track.source.is_empty() {
            self.active_source_id.get_untracked()
        } else {
            track.source.clone()
        };
        let src = self.source_by_id(&source_id);
        let quality = self.settings.with_untracked(|s| s.audio_quality);
        let fallback_proxy = self.settings.with_untracked(|s| s.plugin_proxy(&source_id));
        let downloads_dir = self.downloads_dir();
        let lyrics_dir = self.lyrics_cache_dir.get();
        let cached_lrc = self
            .lyrics_cache
            .with(|c| c.get(&(source_id.clone(), track.id.clone())))
            .map(|(_, lrc)| lrc)
            .filter(|s| !s.trim().is_empty());
        let audio_cache = self.audio.with(|a| a.cache().clone());
        let downloading_msg = self.t("track.downloading");

        self.toasts.info(downloading_msg);
        self.spawn_app(async move {
            let track_for_dl = track.clone();
            let dl_dir_bg = downloads_dir.clone();
            let sid_bg = source_id.clone();
            let write_res = blocking(move || {
                download_track_to_sandbox_blocking(
                    &track_for_dl,
                    &sid_bg,
                    src.as_ref(),
                    quality,
                    &fallback_proxy,
                    &audio_cache,
                    &dl_dir_bg,
                    &lyrics_dir,
                    cached_lrc,
                )
            })
            .await;

            match write_res {
                Ok(Ok(_saved_path)) => {
                    store.register_sandbox_downloads_and_rescan(downloads_dir);
                    store
                        .toasts
                        .success(store.t_fmt("track.downloaded_local", &[("name", &track.name)]));
                }
                _ => {
                    if source_id != LocalMusicSource::SOURCE_ID {
                        store.refresh_plugin_summaries();
                    }
                    store.toasts.error(store.t("track.download_failed"));
                }
            }
        });
    }

    fn register_sandbox_downloads_and_rescan(&self, downloads_dir: PathBuf) {
        let mut added = false;
        self.settings.update(|s| {
            let before = s.local_folders.len();
            s.add_local_folder(downloads_dir.clone());
            added = s.local_folders.len() != before;
        });
        if added {
            self.persist_settings();
        }
        let folders = self.settings.with_untracked(|s| s.local_folders.clone());
        let local = self.local.get();
        let store = *self;
        self.spawn_app(async move {
            if blocking(move || local.scan_folders(&folders)).await.is_ok() {
                store.finish_local_scan_refresh();
                if store.active_source_id.get_untracked() == LocalMusicSource::SOURCE_ID {
                    store.invalidate_browse_cache();
                    store.hydrate_active_source_async();
                }
            }
        });
    }

    pub fn set_fog_backdrop(&self, on: bool) {
        self.settings.update(|s| {
            s.fog_backdrop = on;
        });
        self.persist_settings();
    }

    pub fn set_smoke_progress(&self, on: bool) {
        self.settings.update(|s| {
            s.smoke_progress = on;
        });
        self.persist_settings();
    }

    pub fn set_grow_from_cover(&self, on: bool) {
        self.settings.update(|s| {
            s.grow_from_cover = on;
        });
        self.persist_settings();
    }

    pub fn toggle_sidebar_mine(&self) {
        self.settings.update(|s| {
            s.sidebar_mine_collapsed = !s.sidebar_mine_collapsed;
        });
        self.persist_settings();
    }

    pub fn toggle_sidebar_saved(&self) {
        self.settings.update(|s| {
            s.sidebar_saved_collapsed = !s.sidebar_saved_collapsed;
        });
        self.persist_settings();
    }

    pub fn open_modal(&self, modal: ActiveModal) {
        let target = self.resolve_popup_window();
        self.open_modal_in(target, modal);
    }

    pub fn open_modal_in(&self, target: AppWindow, modal: ActiveModal) {
        let resolved = self.clamp_popup_window(target);
        if matches!(modal, ActiveModal::InstallPlugin) {
            self.plugin_error.set(None);
        }
        batch(|| {
            self.active_modal_window.set(resolved);
            self.active_modal.set(modal);
        });
    }

    /// Resolves an active plugin `host.webSignIn(...)` request with `result` and closes the modal.
    pub fn submit_web_sign_in_result(&self, result: WebSignInResult) {
        let responder = self
            .active_web_sign_in
            .with(|slot| slot.lock().ok().and_then(|mut g| g.take()))
            .or_else(|| {
                self.pending_web_sign_in.with(|slot| {
                    slot.lock()
                        .ok()
                        .and_then(|mut g| g.take().map(|(_, tx)| tx))
                })
            });
        if let Some(tx) = responder {
            let _ = tx.try_send(Ok(result));
        }
        if matches!(
            self.active_modal.get_untracked(),
            ActiveModal::WebSignIn { .. }
        ) {
            batch(|| {
                self.active_modal.set(ActiveModal::None);
                self.active_modal_window.set(AppWindow::Main);
            });
        }
    }

    /// Cancels any active or pending plugin `host.webSignIn(...)` request without hanging the plugin worker.
    pub fn cancel_web_sign_in(&self) {
        let active_tx = self
            .active_web_sign_in
            .with(|slot| slot.lock().ok().and_then(|mut g| g.take()));
        if let Some(tx) = active_tx {
            let _ = tx.try_send(Ok(WebSignInResult {
                cancelled: true,
                ..WebSignInResult::default()
            }));
        }
        let pending_tx = self.pending_web_sign_in.with(|slot| {
            slot.lock()
                .ok()
                .and_then(|mut g| g.take().map(|(_, tx)| tx))
        });
        if let Some(tx) = pending_tx {
            let _ = tx.try_send(Ok(WebSignInResult {
                cancelled: true,
                ..WebSignInResult::default()
            }));
        }
        self.has_web_sign_in_request
            .with(|flag| flag.store(false, Ordering::Release));
    }

    pub fn close_modal(&self) {
        if matches!(
            self.active_modal.get_untracked(),
            ActiveModal::SourceHelp { .. } | ActiveModal::QrSignIn { .. }
        ) {
            self.qr_generation.with(|n| *n = n.wrapping_add(1));
            if self.signing_in_source_id.with(|id| id.is_none()) {
                self.signing_in_source.set(None);
            }
        }
        #[cfg(feature = "update")]
        if matches!(self.active_modal.get_untracked(), ActiveModal::AppUpdate)
            && self
                .app_update_state
                .with_untracked(AppUpdateState::is_installing)
        {
            return;
        }
        if matches!(
            self.active_modal.get_untracked(),
            ActiveModal::WebSignIn { .. }
        ) {
            self.cancel_web_sign_in();
        }
        batch(|| {
            self.active_modal.set(ActiveModal::None);
            self.active_modal_window.set(AppWindow::Main);
        });
    }

    pub fn close_modal_in(&self, window: AppWindow) {
        if self.modal_belongs_to(window) {
            self.close_modal();
        }
    }

    // -------------------------------------------------------------------------
    // Application update checks & desktop self-update orchestration
    // -------------------------------------------------------------------------

    #[cfg(feature = "update")]
    fn update_check_stamp_path(&self) -> PathBuf {
        self.catalog_cache_dir
            .with(|d| {
                d.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| d.clone())
            })
            .join("last-update-check")
    }

    /// Checks GitHub Releases for a newer application version.
    ///
    /// When `interactive` is `true`, opens [`ActiveModal::AppUpdate`] on a new
    /// release or surfaces up-to-date / error feedback via toast. When `false`
    /// (background startup check), network errors are ignored silently and a
    /// discovered update surfaces passively in Settings → About and via a toast.
    #[cfg(feature = "update")]
    pub fn check_app_update(&self, interactive: bool) {
        let target = if interactive {
            self.resolve_popup_window()
        } else {
            AppWindow::Main
        };
        let current_state = self.app_update_state.get_untracked();
        match current_state {
            AppUpdateState::Checking => return,
            AppUpdateState::Downloading { .. }
            | AppUpdateState::Installing { .. }
            | AppUpdateState::ReadyToRestart { .. } => {
                if interactive {
                    self.open_modal_in(target, ActiveModal::AppUpdate);
                }
                return;
            }
            _ => {}
        }

        self.app_update_state.set(AppUpdateState::Checking);
        let store = *self;
        self.spawn_app_in(target, async move {
            let res = blocking(updater::check_for_updates_blocking).await;
            let stamp_path = store.update_check_stamp_path();
            match res {
                Ok(Ok(UpdateCheckOutcome::UpToDate { current_version })) => {
                    updater::record_update_check_time(&stamp_path);
                    store.app_update_state.set(AppUpdateState::UpToDate {
                        current_version: current_version.clone(),
                    });
                    if interactive {
                        store.toasts.info(store.t_fmt(
                            "update.up_to_date",
                            &[("version", current_version.as_str())],
                        ));
                    }
                }
                Ok(Ok(UpdateCheckOutcome::Available(info))) => {
                    updater::record_update_check_time(&stamp_path);
                    let info = *info;
                    let latest = info.latest_version.clone();
                    store.app_update_state.set(AppUpdateState::Available(info));
                    if interactive {
                        store.open_modal(ActiveModal::AppUpdate);
                    } else {
                        store.toasts.info(
                            store.t_fmt("update.available_toast", &[("version", latest.as_str())]),
                        );
                    }
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    if interactive {
                        store.app_update_state.set(AppUpdateState::Failed {
                            info: None,
                            message: msg.clone(),
                        });
                        store
                            .toasts
                            .error(store.t_fmt("update.check_failed", &[("err", msg.as_str())]));
                    } else {
                        store.app_update_state.set(AppUpdateState::Idle);
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    if interactive {
                        store.app_update_state.set(AppUpdateState::Failed {
                            info: None,
                            message: msg.clone(),
                        });
                        store
                            .toasts
                            .error(store.t_fmt("update.check_failed", &[("err", msg.as_str())]));
                    } else {
                        store.app_update_state.set(AppUpdateState::Idle);
                    }
                }
            }
        });
    }

    /// Starts downloading, SHA-256 verifying, and installing a desktop self-update.
    #[cfg(feature = "update")]
    pub fn start_app_self_update(&self) {
        let info = match self.app_update_state.get_untracked() {
            AppUpdateState::Available(info)
            | AppUpdateState::Failed {
                info: Some(info), ..
            } => info,
            _ => return,
        };
        if !info.can_self_update() {
            self.open_app_update_url(info.primary_external_url().to_owned());
            return;
        }

        let progress = Arc::new(UpdateProgress::new(info.asset_size()));
        self.app_update_progress
            .with(|slot| *slot = Some(Arc::clone(&progress)));
        self.app_update_state.set(AppUpdateState::Downloading {
            info: info.clone(),
            downloaded: 0,
            total: info.asset_size(),
        });

        let result_slot: Arc<Mutex<Option<Result<RelaunchStrategy, UpdateError>>>> =
            Arc::new(Mutex::new(None));
        let done_flag = Arc::new(AtomicBool::new(false));

        let worker_info = info.clone();
        let worker_progress = Arc::clone(&progress);
        let worker_result = Arc::clone(&result_slot);
        let worker_done = Arc::clone(&done_flag);

        std::thread::spawn(move || {
            let outcome = updater::download_and_install_update(&worker_info, &worker_progress);
            if let Ok(mut guard) = worker_result.lock() {
                *guard = Some(outcome);
            }
            worker_done.store(true, Ordering::Release);
        });

        let store = *self;
        self.spawn_app(async move {
            let mut last_downloaded = u64::MAX;
            let mut last_total = None;
            let mut last_phase = u8::MAX;

            while !done_flag.load(Ordering::Acquire) {
                let (downloaded, total, phase) = progress.snapshot();
                if downloaded != last_downloaded || total != last_total || phase != last_phase {
                    last_downloaded = downloaded;
                    last_total = total;
                    last_phase = phase;
                    if phase == UpdateProgress::PHASE_INSTALLING {
                        store
                            .app_update_state
                            .set(AppUpdateState::Installing { info: info.clone() });
                    } else {
                        store.app_update_state.set(AppUpdateState::Downloading {
                            info: info.clone(),
                            downloaded,
                            total,
                        });
                    }
                }
                timer(Duration::from_millis(80)).await;
            }

            store.app_update_progress.with(|slot| *slot = None);
            let outcome = result_slot
                .lock()
                .ok()
                .and_then(|mut guard| guard.take())
                .unwrap_or_else(|| {
                    Err(UpdateError::Install(
                        "update worker exited unexpectedly".into(),
                    ))
                });

            match outcome {
                Ok(relaunch) => {
                    store.app_update_state.set(AppUpdateState::ReadyToRestart {
                        info: info.clone(),
                        relaunch: relaunch.clone(),
                    });
                    match relaunch {
                        RelaunchStrategy::WindowsInstallerLaunched => {
                            store.toasts.info(store.t("update.installer_launched"));
                        }
                        RelaunchStrategy::NshRestart | RelaunchStrategy::LinuxAppImage(_) => {
                            if let Err(err) = updater::trigger_relaunch(&relaunch) {
                                let msg = err.to_string();
                                store.toasts.error(
                                    store.t_fmt("update.install_failed", &[("err", msg.as_str())]),
                                );
                            }
                        }
                    }
                }
                Err(UpdateError::Cancelled) => {
                    store.app_update_state.set(AppUpdateState::Available(info));
                    store.toasts.info(store.t("update.cancelled"));
                }
                Err(err) => {
                    let msg = err.to_string();
                    store.app_update_state.set(AppUpdateState::Failed {
                        info: Some(info),
                        message: msg.clone(),
                    });
                    store
                        .toasts
                        .error(store.t_fmt("update.install_failed", &[("err", msg.as_str())]));
                }
            }
        });
    }

    /// Cancels an active in-progress update download (before atomic installation starts).
    #[cfg(feature = "update")]
    pub fn cancel_app_update(&self) {
        self.app_update_progress.with(|slot| {
            if let Some(progress) = slot.as_ref() {
                progress.cancel();
            }
        });
    }

    /// Re-triggers post-update application restart if the user is on the ReadyToRestart step.
    #[cfg(feature = "update")]
    pub fn restart_for_app_update(&self) {
        if let AppUpdateState::ReadyToRestart { relaunch, .. } =
            self.app_update_state.get_untracked()
            && let Err(err) = updater::trigger_relaunch(&relaunch)
        {
            let msg = err.to_string();
            self.toasts
                .error(self.t_fmt("update.install_failed", &[("err", msg.as_str())]));
        }
    }

    /// Opens an update download or GitHub Release URL in the system browser after scheme validation.
    #[cfg(feature = "update")]
    pub fn open_app_update_url(&self, url: String) {
        let (_, allow_local_http) = updater::configured_release_api_url();
        if !updater::is_allowed_update_url(&url, allow_local_http) {
            return;
        }
        self.spawn_app(async move {
            let _ = nsh_core::element::open_url(url).await;
        });
    }

    // -------------------------------------------------------------------------
    // Internal synchronization & data loading helpers
    // -------------------------------------------------------------------------

    fn apply_theme_mode(&self, mode: ThemeMode) {
        let appearance = match mode {
            ThemeMode::System => Appearance::System,
            ThemeMode::Light => Appearance::Light,
            ThemeMode::Dark => Appearance::Dark,
        };
        set_color_scheme(appearance);
    }

    fn hydrate_active_source_sync(&self) {
        let source_id = self.active_source_id.get_untracked();
        let src = self.active_source();
        let home = src.home().unwrap_or_default();
        let playlists = src.playlists().unwrap_or_default();
        let liked_page = src.liked(0).unwrap_or_default();
        let liked = liked_page.tracks;
        let liked_more = liked_page.more;
        let recent = src.recent().unwrap_or_default();
        let albums_page = src.saved_albums(0).unwrap_or_default();
        let albums = albums_page.albums;
        let albums_more = albums_page.more;
        let stations = src.stations().unwrap_or_default();
        let shows = src.shows().unwrap_or_default();

        let liked_set: HashSet<String> = liked.iter().map(|t| t.id.clone()).collect();
        self.browse_cache
            .with(|cache| cache.insert((source_id, String::new()), home.clone()));

        batch(|| {
            self.home_data.set(home.clone());
            self.browse_data.set(home);
            self.playlists.set(playlists);
            self.liked_tracks.set(liked);
            self.liked_ids.set(liked_set);
            self.liked_more.set(liked_more);
            self.liked_loading_more.set(false);
            self.liked_error.set(None);
            self.recent_tracks.set(recent);
            self.saved_albums.set(albums);
            self.saved_albums_more.set(albums_more);
            self.saved_albums_loading_more.set(false);
            self.saved_albums_error.set(None);
            self.stations.set(stations);
            self.podcasts.set(shows);
        });
        self.sync_current_favorite();
    }

    fn capture_current_catalog_snapshot(&self) -> SourceCatalogSnapshot {
        SourceCatalogSnapshot {
            home: self.home_data.get_untracked(),
            playlists: self.playlists.get_untracked(),
            liked_tracks: self.liked_tracks.get_untracked(),
            liked_more: self.liked_more.get_untracked(),
            recent_tracks: self.recent_tracks.get_untracked(),
            saved_albums: self.saved_albums.get_untracked(),
            saved_albums_more: self.saved_albums_more.get_untracked(),
            stations: self.stations.get_untracked(),
            podcasts: self.podcasts.get_untracked(),
            fetched_at: None,
        }
    }

    fn save_catalog_snapshot(
        &self,
        source_id: &str,
        snap: SourceCatalogSnapshot,
        persist_disk: bool,
    ) {
        if snap.is_empty() {
            return;
        }
        self.catalog_snapshots.with(|map| {
            map.insert(source_id.to_owned(), snap.clone());
        });
        if persist_disk && source_id != LocalMusicSource::SOURCE_ID {
            let path = catalog_snapshot_disk_path(&self.catalog_cache_dir.get(), source_id);
            let store = *self;
            self.spawn_app(async move {
                let _ = blocking(move || write_json_atomic(&path, &snap)).await;
                store.refresh_cache_stats();
            });
        }
    }

    fn load_catalog_snapshot(&self, source_id: &str) -> Option<SourceCatalogSnapshot> {
        if let Some(hit) = self
            .catalog_snapshots
            .with(|map| map.get(source_id).cloned())
            .filter(|s| !s.is_empty())
        {
            return Some(hit);
        }
        if source_id == LocalMusicSource::SOURCE_ID {
            return None;
        }
        let path = catalog_snapshot_disk_path(&self.catalog_cache_dir.get(), source_id);
        let bytes = std::fs::read(&path).ok()?;
        let snap: SourceCatalogSnapshot = serde_json::from_slice(&bytes).ok()?;
        if snap.is_empty() {
            return None;
        }
        self.catalog_snapshots.with(|map| {
            map.insert(source_id.to_owned(), snap.clone());
        });
        Some(snap)
    }

    fn apply_catalog_snapshot(&self, source_id: &str, snap: &SourceCatalogSnapshot) {
        let liked_set: HashSet<String> = snap.liked_tracks.iter().map(|t| t.id.clone()).collect();
        if !snap.home.sections.is_empty() {
            self.browse_cache.with(|cache| {
                cache.insert((source_id.to_owned(), String::new()), snap.home.clone())
            });
        }
        let on_browse_subpage = matches!(
            self.route.get_untracked(),
            Route::Browse { ref page, .. } if !page.is_empty()
        );
        batch(|| {
            if self.browse_loading.get_untracked() {
                self.browse_loading.set(false);
            }
            self.home_data.set(snap.home.clone());
            if !on_browse_subpage {
                self.browse_data.set(snap.home.clone());
            }
            self.playlists.set(snap.playlists.clone());
            self.liked_tracks.set(snap.liked_tracks.clone());
            self.liked_ids.set(liked_set);
            self.liked_more.set(snap.liked_more);
            self.liked_loading_more.set(false);
            self.liked_error.set(None);
            self.recent_tracks.set(snap.recent_tracks.clone());
            self.saved_albums.set(snap.saved_albums.clone());
            self.saved_albums_more.set(snap.saved_albums_more);
            self.saved_albums_loading_more.set(false);
            self.saved_albums_error.set(None);
            self.stations.set(snap.stations.clone());
            self.podcasts.set(snap.podcasts.clone());
        });
        self.sync_current_favorite();
    }

    fn invalidate_source_snapshot(&self, source_id: &str) {
        self.catalog_snapshots.with(|map| {
            map.remove(source_id);
        });
        self.playlist_detail_cache
            .with(|c| c.retain(|k, _| k.0 != source_id));
        self.album_detail_cache
            .with(|c| c.retain(|k, _| k.0 != source_id));
        self.artist_detail_cache
            .with(|c| c.retain(|k, _| k.0 != source_id));
        self.show_detail_cache
            .with(|c| c.retain(|k, _| k.0 != source_id));
        let path = catalog_snapshot_disk_path(&self.catalog_cache_dir.get(), source_id);
        let _ = std::fs::remove_file(&path);
    }

    fn invalidate_playlist_cache(&self, source_id: &str, playlist_id: &str) {
        let key = (source_id.to_owned(), playlist_id.to_owned());
        self.playlist_detail_cache.with(|c| c.remove(&key));
    }

    pub fn hydrate_active_source_async(&self) {
        self.hydrate_active_source_async_with_mode(true);
    }

    fn hydrate_active_source_async_with_mode(&self, show_loading: bool) {
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let hyd_gen = self.hydrate_gen.with(|g| {
            *g = g.wrapping_add(1);
            *g
        });
        let src = self.active_source();
        let store = *self;
        if show_loading && !self.browse_loading.get_untracked() {
            self.browse_loading.set(true);
        }
        self.spawn_app_in(AppWindow::Main, async move {
            let is_still_current = || {
                store.source_gen.get_untracked() == src_gen
                    && store.hydrate_gen.with(|g| *g == hyd_gen)
                    && store.active_source_id.get_untracked() == source_id
            };

            // Phase 1: Fetch `home()` first so Home renders promptly without waiting
            // on secondary library calls (which may fail or block when signed out).
            let src_home = Arc::clone(&src);
            let home_res = if src_home.can("home") {
                blocking(move || src_home.home()).await
            } else {
                Ok(Ok(Browse::default()))
            };

            if !is_still_current() {
                return;
            }

            let mut home_err: Option<String> = None;
            let mut plugin_err = false;
            let mut plugin_ok = false;
            let mut home_updated = false;
            batch(|| {
                if store.browse_loading.get_untracked() {
                    store.browse_loading.set(false);
                }
                match home_res {
                    Ok(Ok(home)) => {
                        plugin_ok = source_id != LocalMusicSource::SOURCE_ID;
                        let has_sections = !home.sections.is_empty();
                        if has_sections || source_id == LocalMusicSource::SOURCE_ID {
                            store.browse_cache.with(|cache| {
                                cache.insert((source_id.clone(), String::new()), home.clone());
                            });
                            if store.home_data.with_untracked(|cur| cur != &home) {
                                store.home_data.set(home.clone());
                            }
                            let on_browse_subpage = matches!(
                                store.route.get_untracked(),
                                Route::Browse { ref page, .. } if !page.is_empty()
                            );
                            if !on_browse_subpage
                                && store.browse_data.with_untracked(|cur| cur != &home)
                            {
                                store.browse_data.set(home);
                            }
                            home_updated = has_sections;
                        }
                    }
                    Ok(Err(err)) => {
                        plugin_err = source_id != LocalMusicSource::SOURCE_ID;
                        if show_loading {
                            home_err = Some(format!("{source_id}: {err}"));
                        }
                    }
                    Err(err) => {
                        if show_loading {
                            home_err = Some(format!("{source_id}: {err}"));
                        }
                    }
                }
            });
            if home_updated && source_id != LocalMusicSource::SOURCE_ID {
                let mut snap = store.capture_current_catalog_snapshot();
                snap.fetched_at = Some(Instant::now());
                store.save_catalog_snapshot(&source_id, snap, true);
            }
            if plugin_err
                || (plugin_ok
                    && store.plugins.with_untracked(|list| {
                        list.iter()
                            .any(|p| p.id == source_id && p.runtime_error.is_some())
                    }))
            {
                store.refresh_plugin_summaries();
            }
            if let Some(msg) = home_err {
                store.toasts.error(msg);
            }

            // Phase 2: Hydrate secondary library slices as separate blocking steps so
            // interactive user actions (Play, PlaylistDetail) are never queued behind
            // all 6 background RPCs on a single-worker plugin runtime.
            let mut any_lib_updated = false;

            if src.can("playlists") {
                let src_step = Arc::clone(&src);
                if let Ok(Ok(playlists)) = blocking(move || src_step.playlists()).await {
                    if !is_still_current() {
                        return;
                    }
                    store.playlists.set(playlists);
                    any_lib_updated = true;
                }
            }
            if !is_still_current() {
                return;
            }

            if src.can("liked") {
                let src_step = Arc::clone(&src);
                if let Ok(Ok(liked_page)) = blocking(move || src_step.liked(0)).await {
                    if !is_still_current() {
                        return;
                    }
                    let liked = liked_page.tracks;
                    let liked_more = liked_page.more;
                    let liked_set: HashSet<String> = liked.iter().map(|t| t.id.clone()).collect();
                    batch(|| {
                        store.liked_tracks.set(liked);
                        store.liked_ids.set(liked_set);
                        store.liked_more.set(liked_more);
                        store.liked_loading_more.set(false);
                        store.liked_error.set(None);
                    });
                    store.sync_current_favorite();
                    any_lib_updated = true;
                }
            }
            if !is_still_current() {
                return;
            }

            if src.can("recent") {
                let src_step = Arc::clone(&src);
                if let Ok(Ok(recent)) = blocking(move || src_step.recent()).await {
                    if !is_still_current() {
                        return;
                    }
                    store.recent_tracks.set(recent);
                    any_lib_updated = true;
                }
            }
            if !is_still_current() {
                return;
            }

            if src.can("savedAlbums") {
                let src_step = Arc::clone(&src);
                if let Ok(Ok(albums_page)) = blocking(move || src_step.saved_albums(0)).await {
                    if !is_still_current() {
                        return;
                    }
                    batch(|| {
                        store.saved_albums.set(albums_page.albums);
                        store.saved_albums_more.set(albums_page.more);
                        store.saved_albums_loading_more.set(false);
                        store.saved_albums_error.set(None);
                    });
                    any_lib_updated = true;
                }
            }
            if !is_still_current() {
                return;
            }

            if src.can("stations") {
                let src_step = Arc::clone(&src);
                if let Ok(Ok(stations)) = blocking(move || src_step.stations()).await {
                    if !is_still_current() {
                        return;
                    }
                    store.stations.set(stations);
                    any_lib_updated = true;
                }
            }
            if !is_still_current() {
                return;
            }

            if src.can("shows") {
                let src_step = Arc::clone(&src);
                if let Ok(Ok(shows)) = blocking(move || src_step.shows()).await {
                    if !is_still_current() {
                        return;
                    }
                    store.podcasts.set(shows);
                    any_lib_updated = true;
                }
            }
            if !is_still_current() {
                return;
            }

            if (any_lib_updated || home_updated) && source_id != LocalMusicSource::SOURCE_ID {
                let mut snap = store.capture_current_catalog_snapshot();
                snap.fetched_at = Some(Instant::now());
                store.save_catalog_snapshot(&source_id, snap, true);
            }
        });
    }

    fn load_data_for_route(&self, route: &Route) {
        let src = self.active_source();
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let store = *self;
        match route {
            Route::Home => {
                let cached = self
                    .browse_cache
                    .with(|cache| cache.contains_key(&(source_id, String::new())));
                if !cached && self.home_data.with_untracked(|h| h.sections.is_empty()) {
                    self.hydrate_active_source_async();
                }
            }
            Route::Browse { page, title } => {
                self.load_browse_if_needed(page, title);
            }
            Route::PlaylistDetail { id } => {
                let id = id.clone();
                let key = (source_id.clone(), id.clone());
                let cached = self.playlist_detail_cache.with(|c| c.get(&key));
                let had_cached = cached.is_some();
                if let Some(pl) = cached {
                    self.active_playlist.set(Some(pl));
                } else {
                    self.active_playlist.set(None);
                }
                self.spawn_app_in(AppWindow::Main, async move {
                    let id_bg = id.clone();
                    let res = blocking(move || src.playlist(&id_bg)).await;
                    if store.source_gen.get_untracked() != src_gen
                        || store.active_source_id.get_untracked() != source_id
                    {
                        return;
                    }
                    let still_on_route = matches!(
                        store.route.get_untracked(),
                        Route::PlaylistDetail { id: ref cur } if cur == &id
                    );
                    match res {
                        Ok(Ok(mut pl)) => {
                            if pl.id.is_empty() {
                                pl.id = id.clone();
                            }
                            store
                                .playlist_detail_cache
                                .with(|c| c.insert((source_id.clone(), id.clone()), pl.clone()));
                            if still_on_route {
                                store.active_playlist.set(Some(pl));
                            }
                        }
                        Ok(Err(err)) => {
                            if !had_cached && still_on_route {
                                store.toasts.error(format!("{source_id}: {err}"));
                                store.active_playlist.set(Some(Playlist {
                                    id,
                                    ..Default::default()
                                }));
                            }
                        }
                        Err(err) => {
                            if !had_cached && still_on_route {
                                store.toasts.error(format!("{source_id}: {err}"));
                                store.active_playlist.set(Some(Playlist {
                                    id,
                                    ..Default::default()
                                }));
                            }
                        }
                    }
                });
            }
            Route::AlbumDetail { id } => {
                let id = id.clone();
                let key = (source_id.clone(), id.clone());
                let cached = self.album_detail_cache.with(|c| c.get(&key));
                let had_cached = cached.is_some();
                if let Some(alb) = cached {
                    self.active_album.set(Some(alb));
                } else {
                    self.active_album.set(None);
                }
                self.spawn_app_in(AppWindow::Main, async move {
                    let id_bg = id.clone();
                    let res = blocking(move || src.album(&id_bg)).await;
                    if store.source_gen.get_untracked() != src_gen
                        || store.active_source_id.get_untracked() != source_id
                    {
                        return;
                    }
                    let still_on_route = matches!(
                        store.route.get_untracked(),
                        Route::AlbumDetail { id: ref cur } if cur == &id
                    );
                    match res {
                        Ok(Ok(mut alb)) => {
                            if alb.album.id.is_empty() {
                                alb.album.id = id.clone();
                            }
                            store
                                .album_detail_cache
                                .with(|c| c.insert((source_id.clone(), id.clone()), alb.clone()));
                            if still_on_route {
                                store.active_album.set(Some(alb));
                            }
                        }
                        Ok(Err(err)) => {
                            if !had_cached && still_on_route {
                                store.toasts.error(format!("{source_id}: {err}"));
                                store.active_album.set(Some(AlbumPage {
                                    album: Album {
                                        id,
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                }));
                            }
                        }
                        Err(err) => {
                            if !had_cached && still_on_route {
                                store.toasts.error(format!("{source_id}: {err}"));
                                store.active_album.set(Some(AlbumPage {
                                    album: Album {
                                        id,
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                }));
                            }
                        }
                    }
                });
            }
            Route::ArtistDetail { id } => {
                let id = id.clone();
                let key = (source_id.clone(), id.clone());
                let cached = self.artist_detail_cache.with(|c| c.get(&key));
                let had_cached = cached.is_some();
                if let Some(art) = cached {
                    self.active_artist.set(Some(art));
                } else {
                    self.active_artist.set(None);
                }
                self.spawn_app_in(AppWindow::Main, async move {
                    let id_bg = id.clone();
                    let res = blocking(move || src.artist(&id_bg)).await;
                    if store.source_gen.get_untracked() != src_gen
                        || store.active_source_id.get_untracked() != source_id
                    {
                        return;
                    }
                    let still_on_route = matches!(
                        store.route.get_untracked(),
                        Route::ArtistDetail { id: ref cur } if cur == &id
                    );
                    match res {
                        Ok(Ok(mut art)) => {
                            if art.artist.id.is_empty() {
                                art.artist.id = id.clone();
                            }
                            store
                                .artist_detail_cache
                                .with(|c| c.insert((source_id.clone(), id.clone()), art.clone()));
                            if still_on_route {
                                store.active_artist.set(Some(art));
                            }
                        }
                        Ok(Err(err)) => {
                            if !had_cached && still_on_route {
                                store.toasts.error(format!("{source_id}: {err}"));
                                store.active_artist.set(Some(ArtistPage {
                                    artist: Artist {
                                        id,
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                }));
                            }
                        }
                        Err(err) => {
                            if !had_cached && still_on_route {
                                store.toasts.error(format!("{source_id}: {err}"));
                                store.active_artist.set(Some(ArtistPage {
                                    artist: Artist {
                                        id,
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                }));
                            }
                        }
                    }
                });
            }
            Route::ShowDetail { id } => {
                let id = id.clone();
                let key = (source_id.clone(), id.clone());
                let cached = self.show_detail_cache.with(|c| c.get(&key));
                let had_cached = cached.is_some();
                self.show_episodes_loading_more.set(false);
                self.show_episodes_error.set(None);
                if let Some(show_page) = cached {
                    self.active_show.set(Some(show_page));
                } else {
                    self.active_show.set(None);
                }
                self.spawn_app_in(AppWindow::Main, async move {
                    let id_bg = id.clone();
                    let res = blocking(move || src.show(&id_bg, 0)).await;
                    if store.source_gen.get_untracked() != src_gen
                        || store.active_source_id.get_untracked() != source_id
                    {
                        return;
                    }
                    let still_on_route = matches!(
                        store.route.get_untracked(),
                        Route::ShowDetail { id: ref cur } if cur == &id
                    );
                    match res {
                        Ok(Ok(mut show_page)) => {
                            if show_page.show.id.is_empty() {
                                show_page.show.id = id.clone();
                            }
                            store.show_detail_cache.with(|c| {
                                c.insert((source_id.clone(), id.clone()), show_page.clone())
                            });
                            if still_on_route {
                                store.active_show.set(Some(show_page));
                            }
                        }
                        Ok(Err(err)) => {
                            if !had_cached && still_on_route {
                                store.toasts.error(format!("{source_id}: {err}"));
                                store.active_show.set(Some(ShowPage {
                                    show: Show {
                                        id,
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                }));
                            }
                        }
                        Err(err) => {
                            if !had_cached && still_on_route {
                                store.toasts.error(format!("{source_id}: {err}"));
                                store.active_show.set(Some(ShowPage {
                                    show: Show {
                                        id,
                                        ..Default::default()
                                    },
                                    ..Default::default()
                                }));
                            }
                        }
                    }
                });
            }
            Route::Radio => {
                self.spawn_app(async move {
                    if let Ok(Ok(stations)) = blocking(move || src.stations()).await
                        && store.source_gen.get_untracked() == src_gen
                        && store.active_source_id.get_untracked() == source_id
                    {
                        store.stations.set(stations);
                    }
                });
            }
            Route::Podcasts => {
                self.spawn_app(async move {
                    if let Ok(Ok(shows)) = blocking(move || src.shows()).await
                        && store.source_gen.get_untracked() == src_gen
                        && store.active_source_id.get_untracked() == source_id
                    {
                        store.podcasts.set(shows);
                    }
                });
            }
            Route::Settings => {
                self.refresh_cache_stats();
            }
            Route::SettingsDetail(section) => {
                self.refresh_cache_stats();
                if *section == SettingsSection::Plugins {
                    self.refresh_sources();
                }
            }
            Route::Plugins => {
                self.refresh_sources();
            }
            _ => {}
        }
    }

    fn persist_settings(&self) {
        let snapshot = self.settings.get_untracked();
        let path = self.settings_path.get();
        let slot = self.pending_settings_save.get();
        let saving = self.settings_saving.get();
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(snapshot);
        }
        if !saving.swap(true, Ordering::AcqRel) {
            self.spawn_app(async move {
                let _ = blocking(move || {
                    loop {
                        let next = slot.lock().ok().and_then(|mut g| g.take());
                        match next {
                            Some(cfg) => {
                                let _ = cfg.save_to(&path);
                            }
                            None => {
                                saving.store(false, Ordering::Release);
                                let has_more = slot.lock().ok().is_some_and(|g| g.is_some());
                                if !has_more || saving.swap(true, Ordering::AcqRel) {
                                    break;
                                }
                            }
                        }
                    }
                })
                .await;
            });
        }
    }

    fn persist_session(&self) {
        let snapshot = self.session.with(|s| s.clone());
        let path = self.session_path.get();
        let slot = self.pending_session_save.get();
        let saving = self.session_saving.get();
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(snapshot);
        }
        if !saving.swap(true, Ordering::AcqRel) {
            self.spawn_app(async move {
                let _ = blocking(move || {
                    loop {
                        let next = slot.lock().ok().and_then(|mut g| g.take());
                        match next {
                            Some(sess) => {
                                let _ = sess.save_to(&path);
                            }
                            None => {
                                saving.store(false, Ordering::Release);
                                let has_more = slot.lock().ok().is_some_and(|g| g.is_some());
                                if !has_more || saving.swap(true, Ordering::AcqRel) {
                                    break;
                                }
                            }
                        }
                    }
                })
                .await;
            });
        }
    }

    fn on_track_changed(&self, track: &Track) {
        self.last_played_reported_id.replace(None);
        self.scrubber_preview_ms.set(None);

        self.recent_tracks.update(|list| {
            list.retain(|t| t.id != track.id);
            list.insert(0, track.clone());
            if list.len() > 50 {
                list.truncate(50);
            }
        });
        if track.is_episode() {
            if matches!(
                self.now_playing_panel.get_untracked(),
                NowPlayingPanel::Lyrics | NowPlayingPanel::Stage | NowPlayingPanel::Wall
            ) {
                self.now_playing_panel.set(NowPlayingPanel::Podcast);
            }
        } else if self.now_playing_panel.get_untracked() == NowPlayingPanel::Podcast {
            self.now_playing_panel.set(self.preferred_lyrics_panel());
        }
        self.load_track_extras(track);
    }

    fn load_track_extras(&self, track: &Track) {
        let track_id = track.id.clone();
        self.last_track_id.replace(Some(track_id.clone()));
        let pb_gen = self.playback_gen.get();

        let source_id = if track.source.is_empty() {
            self.active_source_id.get_untracked()
        } else {
            track.source.clone()
        };
        let src_lrc = self.source_by_id(&source_id);
        let can_comments = src_lrc.can("comments");

        let liked = untracked(|| self.track_is_liked(track));
        let extras_key = (source_id.clone(), track_id.clone());
        let mem_lyrics = self.lyrics_cache.with(|c| c.get(&extras_key));
        let mem_comments = if can_comments {
            self.comments_cache.with(|c| c.get(&extras_key))
        } else {
            None
        };
        let need_lyrics = mem_lyrics.is_none();
        let need_comments = can_comments && mem_comments.is_none();

        self.audio.with(|a| {
            let remote = a.remote_controller();
            remote.update_favorite(&track.id, liked);
            if let Some((_, ref remote_lrc)) = mem_lyrics {
                remote.update_lyric(&track_id, remote_lrc);
            } else {
                remote.update_lyric(&track_id, "");
            }
        });

        let cur_pos_ms = self.position_ms.get_untracked() as i64;
        batch(|| {
            if let Some((parsed, _)) = mem_lyrics {
                let active = parsed.active_position(cur_pos_ms);
                self.lyrics.set(parsed);
                self.active_lyric.set(active);
                self.lyrics_loading.set(false);
            } else {
                self.lyrics.set(ParsedLyrics::default());
                self.active_lyric.set(None);
                self.lyrics_loading.set(true);
            }

            if let Some(comment_page) = mem_comments {
                self.comments.set(comment_page.comments);
                self.comments_total.set(comment_page.total);
                self.comments_more.set(comment_page.more);
                self.comments_loading_more.set(false);
                self.comments_loading.set(false);
                self.comments_error.set(None);
            } else {
                self.comments.set(Vec::new());
                self.comments_total.set(0);
                self.comments_more.set(false);
                self.comments_loading_more.set(false);
                self.comments_loading.set(can_comments);
                self.comments_error.set(None);
                if !can_comments
                    && self.now_playing_panel.get_untracked() == NowPlayingPanel::Comments
                {
                    self.now_playing_panel.set(self.preferred_lyrics_panel());
                }
            }
        });

        let seed = if !track.album.id.is_empty() {
            track.album.id.clone()
        } else {
            track.id.clone()
        };
        let raw_cover = if !track.local_cover.is_empty() {
            track.local_cover.clone()
        } else {
            track.album.image_url.clone()
        };

        let trimmed_cover = raw_cover.trim();
        let mut artwork_resolved_sync = false;
        if trimmed_cover.is_empty() {
            // No real cover URL to resolve; apply deterministic fallback accent immediately.
            let fallback = ArtworkLoader::accent_for_seed(&seed);
            if self.current_accent.get_untracked() != fallback {
                self.current_accent.set(fallback);
            }
        } else {
            // Preserve the previous track's accent until the real cover resolves so the
            // Now Playing backdrop never flashes a random seed color (matching mygo-music).
            // If already cached in memory or on disk with an accent sidecar, apply on Frame 0.
            let expanded = ArtworkLoader::resolve_template(trimmed_cover, 600);
            if let Some(hit) = self.artwork.with(|l| l.cached(&expanded, 600)) {
                artwork_resolved_sync = true;
                self.audio.with(|a| {
                    a.remote_controller()
                        .update_artwork(&track_id, hit.uri.as_str());
                });
                batch(|| {
                    if self.current_artwork_uri.get_untracked() != hit.uri {
                        self.current_artwork_uri.set(hit.uri);
                    }
                    if self.current_accent.get_untracked() != hit.accent {
                        self.current_accent.set(hit.accent);
                    }
                });
            }
        }

        if !artwork_resolved_sync {
            let src = self.source_by_id(&track.source);
            let headers = src.request_headers_for(&raw_cover, RequestKind::Image);
            let proxy = self.settings.with_untracked(|s| s.plugin_proxy(&source_id));
            let loader = self.artwork.get();
            let store = *self;

            self.spawn_app(async move {
                let resolved = background(async move {
                    loader
                        .load_with_proxy(&raw_cover, 600, &seed, &headers, Some(&proxy))
                        .await
                })
                .await;
                if let Ok(art) = resolved
                    && store.playback_gen.with(|g| *g == pb_gen)
                    && store
                        .last_track_id
                        .with(|id| id.as_deref() == Some(&track_id))
                {
                    store.audio.with(|a| {
                        a.remote_controller()
                            .update_artwork(&track_id, art.uri.as_str());
                    });
                    batch(|| {
                        if store.current_artwork_uri.get_untracked() != art.uri {
                            store.current_artwork_uri.set(art.uri);
                        }
                        if store.current_accent.get_untracked() != art.accent {
                            store.current_accent.set(art.accent);
                        }
                    });
                }
            });
        }

        if !need_lyrics && !need_comments {
            return;
        }

        let tid_lrc = track.id.clone();
        let tid_check = track.id.clone();
        let source_for_cache = source_id.clone();
        let lyrics_dir = self.lyrics_cache_dir.get();
        let store_lrc = *self;
        self.spawn_app(async move {
            let res = blocking(move || {
                let lyrics_out = if need_lyrics {
                    let is_remote = source_id != LocalMusicSource::SOURCE_ID;
                    let disk_path = lyrics_disk_path(&lyrics_dir, &source_id, &tid_lrc);
                    if is_remote
                        && let Ok(bytes) = std::fs::read(&disk_path)
                        && let Ok(entry) = serde_json::from_slice::<CachedLyricsDiskEntry>(&bytes)
                    {
                        Some((entry.parsed, entry.remote_lrc, true, false))
                    } else {
                        match src_lrc.lyrics(&tid_lrc) {
                            Ok(raw_lyrics) => {
                                let parsed = parse_lyrics(&raw_lyrics);
                                let remote_lrc = if !raw_lyrics.lrc.trim().is_empty() {
                                    raw_lyrics.lrc
                                } else {
                                    parsed.to_lrc_string()
                                };
                                if is_remote {
                                    write_json_atomic(
                                        &disk_path,
                                        &CachedLyricsDiskEntry {
                                            parsed: parsed.clone(),
                                            remote_lrc: remote_lrc.clone(),
                                        },
                                    );
                                }
                                Some((parsed, remote_lrc, true, is_remote))
                            }
                            Err(SourceError::Unsupported) => {
                                if is_remote {
                                    write_json_atomic(
                                        &disk_path,
                                        &CachedLyricsDiskEntry::default(),
                                    );
                                }
                                Some((ParsedLyrics::default(), String::new(), true, is_remote))
                            }
                            Err(err) => {
                                log::warn!(
                                    target: "nsh_music",
                                    "lyrics fetch failed for `{}` on `{}`: {err}",
                                    tid_lrc,
                                    source_id
                                );
                                // Never cache transient errors so retries can succeed later.
                                Some((ParsedLyrics::default(), String::new(), false, false))
                            }
                        }
                    }
                } else {
                    None
                };

                let comments_out = if need_comments {
                    match src_lrc.comments(&tid_lrc, 0) {
                        Ok(page) => Some((page, true)),
                        Err(_) => Some((CommentPage::default(), false)),
                    }
                } else {
                    None
                };
                (lyrics_out, comments_out)
            })
            .await;

            let still_current = store_lrc.playback_gen.with(|g| *g == pb_gen)
                && store_lrc
                    .last_track_id
                    .with(|id| id.as_deref() == Some(tid_check.as_str()));

            match res {
                Ok((lyrics_out, comments_out)) => {
                    let mut wrote_disk = false;
                    if let Some((parsed, remote_lrc, cacheable, did_write)) = &lyrics_out {
                        if *cacheable {
                            let key = (source_for_cache.clone(), tid_check.clone());
                            store_lrc
                                .lyrics_cache
                                .with(|c| c.insert(key, (parsed.clone(), remote_lrc.clone())));
                        }
                        wrote_disk = *did_write;
                    }
                    if let Some((comment_page, cacheable)) = &comments_out
                        && *cacheable
                    {
                        let key = (source_for_cache.clone(), tid_check.clone());
                        store_lrc
                            .comments_cache
                            .with(|c| c.insert(key, comment_page.clone()));
                    }
                    if wrote_disk {
                        store_lrc.refresh_cache_stats();
                    }

                    if still_current {
                        if let Some((parsed, lrc_for_remote, _, _)) = lyrics_out {
                            store_lrc.audio.with(|a| {
                                a.remote_controller()
                                    .update_lyric(&tid_check, &lrc_for_remote);
                            });
                            let pos = store_lrc.position_ms.get_untracked();
                            let active = parsed.active_position(pos as i64);
                            batch(|| {
                                store_lrc.lyrics.set(parsed);
                                store_lrc.active_lyric.set(active);
                                store_lrc.lyrics_loading.set(false);
                            });
                        }
                        if let Some((comment_page, _)) = comments_out {
                            batch(|| {
                                store_lrc.comments.set(comment_page.comments);
                                store_lrc.comments_total.set(comment_page.total);
                                store_lrc.comments_more.set(comment_page.more);
                                store_lrc.comments_loading_more.set(false);
                                store_lrc.comments_loading.set(false);
                            });
                        }
                    }
                }
                Err(_) => {
                    if still_current {
                        batch(|| {
                            if need_lyrics {
                                store_lrc.lyrics_loading.set(false);
                            }
                            if need_comments {
                                store_lrc.comments_loading.set(false);
                                store_lrc.comments_more.set(false);
                                store_lrc.comments_loading_more.set(false);
                            }
                        });
                    }
                }
            }
        });
    }

    fn update_active_lyric(&self, position_ms: u64) {
        let (next, word_synced) = self
            .lyrics
            .with_untracked(|lrc| (lrc.active_position(position_ms as i64), lrc.word_synced));
        let prev = self.active_lyric.get_untracked();
        let should_update = match (prev, next) {
            (None, None) => false,
            (Some(_), None) | (None, Some(_)) => true,
            (Some(p), Some(n)) => {
                if p.line_index != n.line_index || p.word_index != n.word_index {
                    true
                } else {
                    let np_open = self.now_playing_open.get_untracked();
                    let panel = self.now_playing_panel.get_untracked();
                    let wants_progress =
                        np_open && (panel == NowPlayingPanel::Stage || word_synced);
                    wants_progress
                        && ((p.word_progress - n.word_progress).abs() >= 0.015
                            || (p.line_progress - n.line_progress).abs() >= 0.02)
                }
            }
        };
        if should_update {
            self.active_lyric.set(next);
        }
    }

    fn needs_spectrum(&self) -> bool {
        if self.now_playing_open.get_untracked() {
            return true;
        }
        if self.settings.with_untracked(|s| s.smoke_progress) {
            return true;
        }
        !matches!(
            self.route.get_untracked(),
            Route::Settings
                | Route::SettingsDetail(_)
                | Route::PluginDetail { .. }
                | Route::Plugins
                | Route::Radio
                | Route::Podcasts
                | Route::Playlists
        )
    }

    fn sync_from_audio_engine(&self) {
        self.sync_queue_continuation_to_ui();

        if self
            .has_sign_in_prompt
            .with(|flag| flag.swap(false, Ordering::AcqRel))
            && let Some((source_id, prompt)) = self
                .pending_sign_in_prompt
                .with(|m| m.lock().ok().and_then(|mut g| g.take()))
        {
            let sid = if !source_id.is_empty() {
                source_id
            } else {
                self.signing_in_source_id
                    .with(|s| s.clone())
                    .unwrap_or_else(|| self.active_source_id.get_untracked())
            };
            let target = self
                .signing_in_window
                .with(|w| *w)
                .unwrap_or_else(|| self.resolve_popup_window());
            self.open_modal_in(
                target,
                ActiveModal::QrSignIn {
                    source_id: sid,
                    prompt,
                },
            );
        }

        if self
            .has_web_sign_in_request
            .with(|flag| flag.swap(false, Ordering::AcqRel))
            && let Some((req, tx)) = self
                .pending_web_sign_in
                .with(|m| m.lock().ok().and_then(|mut g| g.take()))
        {
            self.active_web_sign_in.with(|slot| {
                if let Ok(mut guard) = slot.lock()
                    && let Some(prev_tx) = guard.replace(tx)
                {
                    let _ = prev_tx.try_send(Ok(WebSignInResult {
                        cancelled: true,
                        ..WebSignInResult::default()
                    }));
                }
            });
            let sid = if !req.plugin_id.is_empty() {
                req.plugin_id
            } else {
                self.signing_in_source_id
                    .with(|s| s.clone())
                    .unwrap_or_else(|| self.active_source_id.get_untracked())
            };
            let target = self
                .signing_in_window
                .with(|w| *w)
                .unwrap_or_else(|| self.resolve_popup_window());
            self.open_modal_in(
                target,
                ActiveModal::WebSignIn {
                    source_id: sid,
                    url: req.url,
                    title: req.title,
                    cookies_of: req.cookies_of,
                    until: req.until,
                    user_agent: req.user_agent,
                    allow_manual_cookie: req.allow_manual_cookie,
                },
            );
        }

        if self
            .has_open_url_request
            .with(|flag| flag.swap(false, Ordering::AcqRel))
        {
            let urls = self.pending_open_urls.with(|m| {
                m.lock()
                    .map(|mut g| std::mem::take(&mut *g))
                    .unwrap_or_default()
            });
            for url in urls {
                self.spawn_app(async move {
                    let _ = nsh_core::element::open_url(url).await;
                });
            }
        }

        if self
            .pending_remote_toggle_favorite
            .with(|f| f.swap(false, Ordering::AcqRel))
        {
            self.toggle_like_current();
        }

        if self
            .pending_remote_raise
            .with(|f| f.swap(false, Ordering::AcqRel))
        {
            self.open_main_window();
        }

        if self
            .pending_remote_quit
            .with(|f| f.swap(false, Ordering::AcqRel))
        {
            #[cfg(any(
                target_os = "macos",
                target_os = "windows",
                all(target_os = "linux", not(target_env = "ohos"))
            ))]
            nsh_core::element::desktop::quit();
        }

        let (snap, current_epoch) = self.audio.with(|a| (a.snapshot(), a.current_epoch()));

        let epoch_fresh = snap.epoch >= current_epoch;
        let snapshot_changed =
            epoch_fresh && self.last_snapshot.with(|prev| prev.as_ref() != Some(&snap));
        let engine_status_changed = snapshot_changed
            && self
                .last_snapshot
                .with(|prev| prev.as_ref().is_none_or(|p| p.status != snap.status));

        let control_error = snapshot_changed
            && !matches!(snap.status, PlaybackStatus::Error(_))
            && snap.source_error.is_some()
            && self.last_snapshot.with(|prev| {
                prev.as_ref()
                    .is_none_or(|p| p.source_error != snap.source_error)
            });
        if control_error {
            self.pending_seek.replace(None);
            self.pending_play_intent.replace(None);
        }

        let suppress_optimistic = if epoch_fresh {
            if let Some((desired_playing, at)) = self.pending_play_intent.with(|p| *p) {
                if snap.status.is_playing() == desired_playing
                    || engine_status_changed
                    || at.elapsed() >= Duration::from_millis(350)
                {
                    self.pending_play_intent.replace(None);
                    false
                } else {
                    true
                }
            } else {
                false
            }
        } else {
            false
        };

        let ui_status_drifted = epoch_fresh
            && !suppress_optimistic
            && (snap.current_track.is_some() || snap.status != PlaybackStatus::Stopped)
            && (self.is_playing.get_untracked() != snap.status.is_playing()
                || self.playback_status.with_untracked(|s| *s != snap.status));

        if snapshot_changed || ui_status_drifted {
            let engine_has_track = snap.current_track.is_some();
            let engine_playing = snap.status.is_playing();
            let status_changed = self.playback_status.with_untracked(|s| *s != snap.status);
            let track_changed = snap.current_track.as_ref().is_some_and(|tr| {
                self.last_track_id
                    .with(|prev| prev.as_deref() != Some(tr.id.as_str()))
            });
            let queue_changed = !snap.queue.is_empty()
                && self
                    .last_snapshot
                    .with(|prev| prev.as_ref().is_none_or(|p| p.queue != snap.queue));
            let track_meta_changed = track_changed
                || self.last_snapshot.with(|prev| {
                    prev.as_ref().and_then(|p| p.current_track.as_ref())
                        != snap.current_track.as_ref()
                });

            self.last_snapshot.replace(Some(snap.clone()));

            let mut pos_updated = false;
            let mut playback_error_toast = if control_error {
                snap.source_error.as_ref().map(ToString::to_string)
            } else {
                None
            };
            let mut loop_mode_changed = false;
            batch(|| {
                if engine_has_track || snap.status != PlaybackStatus::Stopped {
                    if !suppress_optimistic {
                        if status_changed {
                            self.playback_status.set(snap.status.clone());
                            if let PlaybackStatus::Error(ref msg) = snap.status {
                                log::warn!(target: "nsh_music_ui", "playback error: {msg}");
                                playback_error_toast = Some(msg.clone());
                            }
                        }
                        if self.is_playing.get_untracked() != engine_playing {
                            self.is_playing.set(engine_playing);
                        }
                    }

                    let skip_stale_pos = if let Some((target, at)) = self.pending_seek.with(|p| *p)
                    {
                        let settled_or_expired = track_changed
                            || matches!(
                                snap.status,
                                PlaybackStatus::Stopped | PlaybackStatus::Error(_)
                            )
                            || at.elapsed() >= Duration::from_millis(1500)
                            || snap.position_ms.abs_diff(target) <= 2_500;
                        if settled_or_expired {
                            self.pending_seek.replace(None);
                            false
                        } else {
                            true
                        }
                    } else {
                        false
                    };

                    let cur_pos = self.position_ms.get_untracked();
                    if !skip_stale_pos && snap.position_ms != cur_pos {
                        let np_open = self.now_playing_open.get_untracked();
                        let panel = self.now_playing_panel.get_untracked();
                        let fine_pos = np_open
                            && (panel == NowPlayingPanel::Stage
                                || (panel == NowPlayingPanel::Lyrics
                                    && self.lyrics.with_untracked(|l| l.word_synced))
                                || self.settings.with_untracked(|s| s.smoke_progress));
                        let pos_threshold: u64 = if fine_pos { 30 } else { 100 };
                        let boundary_hit = snap.position_ms == 0
                            || (snap.duration_ms > 0 && snap.position_ms >= snap.duration_ms);
                        if status_changed
                            || track_changed
                            || boundary_hit
                            || snap.position_ms < cur_pos
                            || snap.position_ms.abs_diff(cur_pos) >= pos_threshold
                        {
                            self.position_ms.set(snap.position_ms);
                            pos_updated = true;
                        }
                    }

                    if snap.duration_ms > 0 && self.duration_ms.get_untracked() != snap.duration_ms
                    {
                        self.duration_ms.set(snap.duration_ms);
                    }
                    let cur_buf = self.buffered_ms.get_untracked();
                    if snap.buffered_ms != cur_buf
                        && (snap.buffered_ms.abs_diff(cur_buf) >= 250
                            || snap.buffered_ms == snap.duration_ms
                            || snap.buffered_ms == 0)
                    {
                        self.buffered_ms.set(snap.buffered_ms);
                    }
                    if (self.volume.get_untracked() - snap.volume).abs() > 1e-4 {
                        self.volume.set(snap.volume);
                    }
                    if self.muted.get_untracked() != snap.muted {
                        self.muted.set(snap.muted);
                    }
                    if self.shuffle.get_untracked() != snap.shuffle {
                        self.shuffle.set(snap.shuffle);
                        loop_mode_changed = true;
                    }
                    if self.repeat.get_untracked() != snap.repeat {
                        self.repeat.set(snap.repeat);
                        loop_mode_changed = true;
                    }
                    if self.current_is_lossless.get_untracked() != snap.is_lossless {
                        self.current_is_lossless.set(snap.is_lossless);
                    }
                } else if self.current_is_lossless.get_untracked() {
                    self.current_is_lossless.set(false);
                }

                if queue_changed {
                    self.queue.set(snap.queue.clone());
                }
                if !snap.queue.is_empty()
                    && self.current_index.get_untracked() != snap.current_index
                {
                    self.current_index.set(snap.current_index);
                }
                if let Some(ref tr) = snap.current_track {
                    if track_meta_changed {
                        self.current_track.set(Some(tr.clone()));
                    }
                    if track_changed {
                        self.on_track_changed(tr);
                    }
                } else if snap.status == PlaybackStatus::Stopped {
                    if self.lyrics_loading.get_untracked() {
                        self.lyrics_loading.set(false);
                    }
                    if self.comments_loading.get_untracked() {
                        self.comments_loading.set(false);
                    }
                }
            });

            if let Some(msg) = playback_error_toast
                && !snap
                    .source_error
                    .as_ref()
                    .zip(snap.current_track.as_ref())
                    .is_some_and(|(err, track)| self.offer_source_help(&track.source, err))
            {
                self.toasts.error_in(MAIN_WINDOW_ID, msg);
            }
            if status_changed
                && (matches!(snap.status, PlaybackStatus::Error(_))
                    || (snap.status == PlaybackStatus::Playing
                        && self
                            .plugins
                            .with_untracked(|list| list.iter().any(|p| p.runtime_error.is_some()))))
            {
                self.refresh_plugin_summaries();
            }
            if loop_mode_changed {
                self.session.with(|s| {
                    s.shuffle = snap.shuffle;
                    s.repeat = snap.repeat;
                });
                self.persist_session();
            }

            if snap.status == PlaybackStatus::Playing
                && let Some(ref tr) = snap.current_track
                && self
                    .last_played_reported_id
                    .with(|prev| prev.as_deref() != Some(tr.id.as_str()))
            {
                self.last_played_reported_id.replace(Some(tr.id.clone()));
                let src = self.source_by_id(&tr.source);
                let played_track = tr.clone();
                self.spawn_app(async move {
                    let _ = blocking(move || {
                        src.played(&played_track);
                    })
                    .await;
                });
            }

            if engine_has_track && (pos_updated || track_changed || status_changed) {
                self.update_active_lyric(snap.position_ms);
            }
        }

        if self.is_playing.get_untracked() && self.needs_spectrum() {
            let spec = self.audio.with(|a| a.spectrum());
            let changed = self.spectrum.with_untracked(|prev| {
                prev.iter()
                    .zip(spec.iter())
                    .any(|(a, b)| (a - b).abs() >= 0.015)
            });
            if changed {
                self.spectrum.set(spec);
                self.spectrum_is_zero.replace(false);
            }
        } else if !self.spectrum_is_zero.get() {
            self.spectrum.set([0.0; SPECTRUM_BANDS]);
            self.spectrum_is_zero.replace(true);
        }

        // Keep Settings -> Cache size live as background audio downloads finish caching.
        let cur_audio_bytes = self.audio.with(|a| a.cache_used_bytes());
        if self
            .last_audio_cache_bytes
            .with(|prev| *prev != cur_audio_bytes)
        {
            self.last_audio_cache_bytes.replace(cur_audio_bytes);
            self.refresh_cache_stats();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchRequest {
    Typing,
    Submit,
    Restore,
    Reload,
    More(usize),
}

fn append_search_page(kind: SearchKind, cur: &mut SearchResult, page: SearchResult) {
    fn extend<T>(items: &mut Vec<T>, page: Vec<T>, id: impl Fn(&T) -> &str) {
        let mut seen: HashSet<String> = items.iter().map(|item| id(item).to_owned()).collect();
        items.extend(page.into_iter().filter(|item| {
            let key = id(item);
            key.is_empty() || seen.insert(key.to_owned())
        }));
    }
    let before = cur.len();
    // Some sources return related items in other fields. They are not
    // displayed on this tab and must not advance its next page offset.
    match kind {
        SearchKind::Tracks => extend(&mut cur.tracks, page.tracks, |t| &t.id),
        SearchKind::Albums => extend(&mut cur.albums, page.albums, |t| &t.id),
        SearchKind::Artists => extend(&mut cur.artists, page.artists, |t| &t.id),
        SearchKind::Playlists => extend(&mut cur.playlists, page.playlists, |t| &t.id),
        SearchKind::Shows => extend(&mut cur.shows, page.shows, |t| &t.id),
    }
    cur.more = page.more && cur.len() > before;
}

fn probe_capabilities(src: &dyn MusicSource) -> HashSet<String> {
    CAPABILITY_KEYS
        .iter()
        .filter(|&&k| src.can(k))
        .map(|&k| k.to_owned())
        .collect()
}

fn looks_like_plugin_dir(dir: &Path) -> bool {
    if dir.join("plugin.json").is_file() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let subdirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.') && n != "__MACOSX")
        })
        .collect();
    subdirs.len() == 1 && subdirs[0].join("plugin.json").is_file()
}

fn dir_file_bytes_depth(dir: &Path, depth: usize) -> u64 {
    if depth > 8 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            total = total.saturating_add(dir_file_bytes_depth(&entry.path(), depth + 1));
        } else if ft.is_file()
            && let Ok(meta) = entry.metadata()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn dir_file_bytes(dir: &Path) -> u64 {
    dir_file_bytes_depth(dir, 0)
}

fn clear_dir_files(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                let _ = std::fs::remove_dir_all(path);
            } else if ft.is_file() || ft.is_symlink() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(bytes) = serde_json::to_vec(value) else {
        return;
    };
    let tmp = path.with_extension("json.part");
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn lyrics_disk_path(dir: &Path, source_id: &str, track_id: &str) -> PathBuf {
    let hash = sha256_hex(&format!("lyrics:{source_id}:{track_id}"));
    dir.join(format!("{hash}.json"))
}

fn catalog_snapshot_disk_path(dir: &Path, source_id: &str) -> PathBuf {
    let hash = sha256_hex(source_id);
    dir.join(format!("source_{}.json", &hash[..24]))
}

static DOWNLOAD_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

enum DownloadDestination {
    FixedFile(PathBuf),
    SandboxDir(PathBuf),
}

fn build_download_filename(track: &Track, ext: &str) -> String {
    let artists = track.artist_names();
    let raw_stem = if artists.is_empty() {
        track.name.clone()
    } else {
        format!("{} - {}", track.name, artists)
    };
    format!("{}.{}", sanitize_filename(&raw_stem), ext)
}

fn build_download_save_dialog(
    track: &Track,
    ext: &str,
    title_label: String,
    btn_label: String,
) -> SaveDialog {
    let suggested = build_download_filename(track, ext);

    let mut dialog = SaveDialog::new()
        .file_name(suggested)
        .title(title_label)
        .button_label(btn_label)
        .filter(FileFilter::new(ext.to_ascii_uppercase(), [ext]));
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let dl_dir = PathBuf::from(home).join("Downloads");
        if dl_dir.is_dir() {
            dialog = dialog.directory(dl_dir);
        }
    }
    dialog
}

fn make_temp_part_path(parent: &Path, stem_hint: &str) -> PathBuf {
    let seq = DOWNLOAD_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    parent.join(format!(".{stem_hint}.{pid}.{seq}.part"))
}

fn replace_file_atomically(tmp: &Path, dest: &Path) -> Result<(), String> {
    if let Err(err) = std::fs::rename(tmp, dest) {
        if dest.exists() {
            let _ = std::fs::remove_file(dest);
            if let Err(retry_err) = std::fs::rename(tmp, dest) {
                let _ = std::fs::remove_file(tmp);
                return Err(retry_err.to_string());
            }
        } else {
            let _ = std::fs::remove_file(tmp);
            return Err(err.to_string());
        }
    }
    Ok(())
}

fn copy_file_atomic(src: &Path, dest: &Path) -> Result<(), String> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = make_temp_part_path(parent, "nsh-dl");
    if let Err(err) = std::fs::copy(src, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    replace_file_atomically(&tmp, dest)
}

fn write_text_atomic(dest: &Path, content: &str) -> Result<(), String> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = make_temp_part_path(parent, "nsh-lrc");
    if let Err(err) = std::fs::write(&tmp, content.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    replace_file_atomically(&tmp, dest)
}

fn is_loopback_http_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn resolve_download_dest(
    dest_mode: &DownloadDestination,
    track: &Track,
    ext: &str,
) -> Result<PathBuf, String> {
    match dest_mode {
        DownloadDestination::FixedFile(path) => Ok(path.clone()),
        DownloadDestination::SandboxDir(dir) => {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            Ok(dir.join(build_download_filename(track, ext)))
        }
    }
}

fn download_stream_to_target(
    track: &Track,
    stream: &nsh_music_core::model::StreamInfo,
    src_dl: &dyn MusicSource,
    stream_proxy: &PluginProxyConfig,
    cached_url_path: Option<&Path>,
    dest_mode: DownloadDestination,
) -> Result<PathBuf, String> {
    let url = stream.url.trim();
    if url.is_empty() {
        return Err("empty stream URL".to_owned());
    }

    if let Some(cached) = cached_url_path
        && cached.is_file()
    {
        let ext = infer_audio_ext(&stream.media_type, url);
        let dest = resolve_download_dest(&dest_mode, track, &ext)?;
        match copy_file_atomic(cached, &dest) {
            Ok(()) => return Ok(dest),
            Err(_) if !cached.is_file() => {}
            Err(err) => return Err(err),
        }
    }
    if let Some(local_path) = url.strip_prefix("file://") {
        let local_p = url::Url::parse(url)
            .ok()
            .and_then(|u| u.to_file_path().ok())
            .unwrap_or_else(|| PathBuf::from(local_path));
        let ext = infer_audio_ext(&stream.media_type, &local_p.to_string_lossy());
        let dest = resolve_download_dest(&dest_mode, track, &ext)?;
        copy_file_atomic(&local_p, &dest)?;
        return Ok(dest);
    }
    let local_p = Path::new(url);
    if local_p.exists() && local_p.is_file() {
        let ext = infer_audio_ext(&stream.media_type, url);
        let dest = resolve_download_dest(&dest_mode, track, &ext)?;
        copy_file_atomic(local_p, &dest)?;
        return Ok(dest);
    }

    let mut hdrs = src_dl.request_headers_for(url, RequestKind::Audio);
    for (k, v) in &stream.headers {
        if let Some(existing) = hdrs.iter_mut().find(|(ek, _)| ek.eq_ignore_ascii_case(k)) {
            existing.0 = k.clone();
            existing.1 = v.clone();
        } else {
            hdrs.push((k.clone(), v.clone()));
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let client = if is_loopback_http_url(url) {
            nsh_music_audio::cache::build_loopback_no_redirect_client(Duration::from_secs(15))
                .map_err(|e| e.to_string())?
        } else {
            nsh_music_audio::cache::build_no_redirect_client_with_proxy(
                Duration::from_secs(15),
                Some(stream_proxy),
            )
            .map_err(|e| e.to_string())?
        };
        let mut redirected = nsh_music_audio::cache::send_with_preserved_headers(
            &client,
            reqwest::Method::GET,
            url,
            &hdrs,
            None,
            nsh_music_audio::cache::MAX_REDIRECTS,
        )
        .await
        .map_err(|e| e.to_string())?;
        if !redirected.status.is_success() {
            return Err(format!(
                "HTTP {} downloading {}",
                redirected.status, redirected.final_url
            ));
        }

        let ext = infer_audio_ext_opt(&stream.media_type, "")
            .or_else(|| {
                redirected
                    .content_type
                    .as_deref()
                    .and_then(|ct| infer_audio_ext_opt(ct, ""))
            })
            .or_else(|| infer_audio_ext_opt("", redirected.final_url.as_str()))
            .or_else(|| infer_audio_ext_opt("", url))
            .unwrap_or_else(|| "mp3".to_owned());

        let dest = resolve_download_dest(&dest_mode, track, &ext)?;
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let tmp = make_temp_part_path(parent, "nsh-dl");

        let write_res: Result<(), String> = async {
            let mut file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
            while let Some(chunk) = redirected
                .response
                .chunk()
                .await
                .map_err(|e| e.to_string())?
            {
                file.write_all(&chunk).map_err(|e| e.to_string())?;
            }
            file.flush().map_err(|e| e.to_string())?;
            Ok(())
        }
        .await;
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }

        replace_file_atomically(&tmp, &dest)?;
        Ok(dest)
    })
}

fn save_lyrics_sidecar_best_effort(
    dest_audio_path: &Path,
    source_id: &str,
    track_id: &str,
    lyrics_dir: &Path,
    cached_lrc: Option<String>,
    src: &dyn MusicSource,
) {
    let lrc_text = cached_lrc
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let disk_path = lyrics_disk_path(lyrics_dir, source_id, track_id);
            let bytes = std::fs::read(&disk_path).ok()?;
            let entry = serde_json::from_slice::<CachedLyricsDiskEntry>(&bytes).ok()?;
            if !entry.remote_lrc.trim().is_empty() {
                Some(entry.remote_lrc)
            } else {
                let rendered = entry.parsed.to_lrc_string();
                (!rendered.trim().is_empty()).then_some(rendered)
            }
        })
        .or_else(|| {
            if !src.can("lyrics") {
                return None;
            }
            let raw = src.lyrics(track_id).ok()?;
            if !raw.lrc.trim().is_empty() {
                Some(raw.lrc)
            } else {
                let rendered = parse_lyrics(&raw).to_lrc_string();
                (!rendered.trim().is_empty()).then_some(rendered)
            }
        });

    if let Some(lrc) = lrc_text {
        let sidecar = dest_audio_path.with_extension("lrc");
        let _ = write_text_atomic(&sidecar, &lrc);
    }
}

#[allow(clippy::too_many_arguments)]
fn download_track_to_sandbox_blocking(
    track: &Track,
    source_id: &str,
    src: &dyn MusicSource,
    quality: Quality,
    fallback_proxy: &PluginProxyConfig,
    audio_cache: &nsh_music_audio::AudioCache,
    downloads_dir: &Path,
    lyrics_dir: &Path,
    cached_lrc: Option<String>,
) -> Result<PathBuf, String> {
    let cached_dest = if let Some((cached_path, meta)) = audio_cache
        .get_cached_track(source_id, &track.id, quality)
        .filter(|(p, _)| p.is_file())
    {
        let ext = infer_audio_ext(&meta.media_type, &cached_path.to_string_lossy());
        let dest = resolve_download_dest(
            &DownloadDestination::SandboxDir(downloads_dir.to_path_buf()),
            track,
            &ext,
        )?;
        match copy_file_atomic(&cached_path, &dest) {
            Ok(()) => Some(dest),
            Err(_) if !cached_path.is_file() => {
                if let Some(lk) =
                    nsh_music_audio::cache_key_for_track(source_id, &track.id, quality)
                {
                    audio_cache.evict_key(&lk);
                }
                None
            }
            Err(err) => return Err(err),
        }
    } else {
        None
    };

    let dest = if let Some(dest) = cached_dest {
        dest
    } else {
        let stream = src.stream(&track.id, quality).map_err(|e| e.to_string())?;
        let effective_proxy = stream.proxy.as_ref().unwrap_or(fallback_proxy);
        let cached_url = audio_cache.get_cached_path(&stream.url);
        download_stream_to_target(
            track,
            &stream,
            src,
            effective_proxy,
            cached_url.as_deref(),
            DownloadDestination::SandboxDir(downloads_dir.to_path_buf()),
        )?
    };

    save_lyrics_sidecar_best_effort(&dest, source_id, &track.id, lyrics_dir, cached_lrc, src);
    Ok(dest)
}

fn infer_audio_ext_opt(media_type: &str, url: &str) -> Option<String> {
    let base_mt = media_type
        .split(';')
        .next()
        .unwrap_or(media_type)
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if !base_mt.is_empty() {
        let mapped = match base_mt.as_str() {
            "flac" | "audio/flac" | "audio/x-flac" => Some("flac"),
            "m4a" | "mp4" | "audio/mp4" | "audio/x-m4a" | "audio/m4a" | "audio/mp4a-latm" => {
                Some("m4a")
            }
            "mp3" | "mpeg" | "audio/mpeg" | "audio/mp3" | "audio/x-mpeg" => Some("mp3"),
            "ogg" | "oga" | "audio/ogg" | "application/ogg" => Some("ogg"),
            "opus" | "audio/opus" => Some("opus"),
            "wav" | "wave" | "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => {
                Some("wav")
            }
            "aac" | "audio/aac" | "audio/aacp" | "audio/x-aac" => Some("aac"),
            "alac" | "audio/alac" => Some("alac"),
            _ => None,
        };
        if let Some(ext) = mapped {
            return Some(ext.to_owned());
        }
        for ext in ["flac", "m4a", "mp3", "ogg", "opus", "wav", "aac", "alac"] {
            if base_mt.ends_with(&format!("/{ext}")) {
                return Some(ext.to_owned());
            }
        }
    }
    let path_part = url.split(['?', '#']).next().unwrap_or(url);
    if let Some((_, ext)) = path_part.rsplit_once('.') {
        let e = ext.to_ascii_lowercase();
        if matches!(
            e.as_str(),
            "flac" | "m4a" | "mp3" | "ogg" | "opus" | "wav" | "aac" | "alac"
        ) {
            return Some(e);
        }
    }
    None
}

fn infer_audio_ext(media_type: &str, url: &str) -> String {
    infer_audio_ext_opt(media_type, url).unwrap_or_else(|| "mp3".to_owned())
}

fn sanitize_filename(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = clean.trim().trim_matches('.');
    if trimmed.is_empty() {
        "track".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StorageLayout {
    sandboxed: bool,
    settings_path: PathBuf,
    session_path: PathBuf,
    local_covers_dir: PathBuf,
    local_library_path: PathBuf,
    plugins_dir: PathBuf,
    plugin_data_dir: PathBuf,
    audio_cache_dir: PathBuf,
    artwork_cache_dir: PathBuf,
    lyrics_cache_dir: PathBuf,
    catalog_cache_dir: PathBuf,
    downloads_dir: PathBuf,
}

impl StorageLayout {
    fn resolve() -> Self {
        if let Some(override_root) = nsh_core::element::engine_context::<StorageRootOverride>() {
            let root = override_root.0.clone();
            let _ = std::fs::create_dir_all(&root);
            return Self::sandbox(&root);
        }

        let nsh_root = sandbox_root_dir();
        if cfg!(any(
            target_env = "ohos",
            target_os = "android",
            target_os = "ios"
        )) {
            return Self::sandbox(&nsh_root);
        }

        let mut layout = Self::sandbox(&nsh_root);
        layout.sandboxed = false;
        layout.settings_path = AppSettings::default_path();
        layout.session_path = PlaybackSession::default_path();
        layout
    }

    fn sandbox(root: &Path) -> Self {
        Self {
            sandboxed: true,
            settings_path: root.join("settings.json"),
            session_path: root.join("session.json"),
            local_covers_dir: root.join("local-covers"),
            local_library_path: root.join("local-library.json"),
            plugins_dir: root.join("plugins"),
            plugin_data_dir: root.join("plugin-data"),
            audio_cache_dir: root.join("audio-cache"),
            artwork_cache_dir: root.join("artwork-cache"),
            lyrics_cache_dir: root.join("lyrics-cache"),
            catalog_cache_dir: root.join("catalog-cache"),
            downloads_dir: root.join("downloads"),
        }
    }
}

fn load_or_backup_corrupt<'a, T, E, F>(path: &'a Path, loader: F) -> T
where
    T: Default,
    E: std::fmt::Display,
    F: FnOnce(&'a Path) -> Result<T, E>,
{
    match loader(path) {
        Ok(value) => value,
        Err(err) => {
            log::warn!(
                target: "nsh_music",
                "failed to load {}: {err}; falling back to defaults",
                path.display()
            );
            nsh_music_core::settings::backup_corrupt_file(path);
            T::default()
        }
    }
}

fn sandbox_root_dir() -> PathBuf {
    if let Some(dir) = nsh_core::element::data_dir()
        && std::fs::create_dir_all(&dir).is_ok()
    {
        return dir;
    }
    #[cfg(target_env = "ohos")]
    {
        let fallback = PathBuf::from("/data/storage/el2/base/haps/entry/files/nsh-music");
        if std::fs::create_dir_all(&fallback).is_ok() {
            return fallback;
        }
    }
    let fallback = std::env::temp_dir().join("nsh-music");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

const HARMONY_PICKER_MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
const HARMONY_MUSIC_PICK_LIMIT: u32 = 50;
const HARMONY_PLUGIN_PICK_LIMIT: u32 = 32;
const MAX_PICKED_STEM_BYTES: usize = 180;
const STREAM_COMPARE_CHUNK_BYTES: usize = 64 * 1024;
const MAX_MUSIC_ZIP_ENTRIES: usize = 2_048;
const MAX_MUSIC_ZIP_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_MUSIC_ZIP_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_MUSIC_ZIP_DEPTH: usize = 12;
const PICKER_STAGE_STALE_AGE: Duration = Duration::from_secs(15 * 60);
const PICKER_STAGE_MAX_KEEP: usize = 3;

static PICKER_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns `true` on HarmonyOS smartphones and tablets (excluding 2-in-1 / PC
/// desktop mode), where `DocumentSelectMode.FOLDER` is unsupported by the
/// system FileManager picker and external storage paths require `pick_files`
/// fd-backed reads into the app sandbox.
fn uses_harmony_mobile_file_picker() -> bool {
    cfg!(target_env = "ohos") && !os().is_desktop()
}

/// HarmonyOS `DocumentSelectOptions.fileSuffixFilters` enforces a 100-character
/// limit per `"Label|.ext1,.ext2"` string.
fn harmony_music_pick_request() -> FilePickRequest {
    FilePickRequest::new(true, HARMONY_MUSIC_PICK_LIMIT)
        .max_size(HARMONY_PICKER_MAX_FILE_BYTES)
        .filter(FileFilter::new(
            "Audio",
            [
                "mp3", "flac", "m4a", "ogg", "wav", "opus", "aac", "lrc", "zip",
            ],
        ))
}

fn harmony_plugin_folder_pick_request() -> FilePickRequest {
    FilePickRequest::new(true, HARMONY_PLUGIN_PICK_LIMIT)
        .max_size(HARMONY_PICKER_MAX_FILE_BYTES)
        .filter(FileFilter::new(
            "Plugin",
            ["zip", "json", "js", "ts", "mjs", "cjs"],
        ))
}

fn harmony_plugin_zip_pick_request() -> FilePickRequest {
    FilePickRequest::new(false, 1)
        .max_size(HARMONY_PICKER_MAX_FILE_BYTES)
        .filter(FileFilter::new("ZIP", ["zip"]))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ImportedMusicReport {
    imported_audio: usize,
    imported_lyrics: usize,
    extracted_archives: usize,
    skipped_too_large: Vec<String>,
    skipped_unsupported: usize,
    errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StagedPickedPlugin {
    Zip(PathBuf),
    Dir(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PickedPluginPrepError {
    TooLarge(String),
    DuplicateFilenames(String),
    NoReadableFiles,
    Io(String),
}

#[derive(Debug, Clone, Copy)]
struct MusicZipLimits {
    max_entries: usize,
    max_entry_bytes: u64,
    max_total_bytes: u64,
    max_depth: usize,
}

impl Default for MusicZipLimits {
    fn default() -> Self {
        Self {
            max_entries: MAX_MUSIC_ZIP_ENTRIES,
            max_entry_bytes: MAX_MUSIC_ZIP_ENTRY_BYTES,
            max_total_bytes: MAX_MUSIC_ZIP_TOTAL_BYTES,
            max_depth: MAX_MUSIC_ZIP_DEPTH,
        }
    }
}

fn sanitize_filename_part(raw: &str, max_bytes: usize) -> Option<String> {
    let mut clean: String = raw
        .chars()
        .map(|c| match c {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect();
    while clean.contains("..") {
        clean = clean.replace("..", "_");
    }
    let trimmed = clean.trim().trim_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    let mut end = max_bytes.min(trimmed.len());
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let trunc = trimmed[..end].trim_end_matches([' ', '.']);
    if trunc.is_empty() || trunc == "." || trunc == ".." {
        None
    } else {
        Some(trunc.to_owned())
    }
}

/// Strictly sanitizes a filename received from a file picker or archive entry:
/// - strips any directory components (`/`, `\`) and NUL/control characters;
/// - separates the file extension on the final `.` BEFORE collapsing `..` and
///   truncating the stem to a fixed UTF-8 byte budget (`MAX_PICKED_STEM_BYTES`)
///   so long paired `<stem>.flac` and `<stem>.lrc` filenames always share the
///   exact same truncated stem;
/// - canonicalizes `.lrc` extensions (any casing) to lowercase `"lrc"`.
fn sanitize_picked_filename(raw: &str) -> Option<String> {
    let segment = raw.rsplit(['/', '\\']).next()?;
    let no_ctrl: String = segment.chars().filter(|c| !c.is_control()).collect();
    let trimmed_raw = no_ctrl.trim();
    if trimmed_raw.is_empty()
        || trimmed_raw == "."
        || trimmed_raw == ".."
        || trimmed_raw.trim_matches('.').is_empty()
    {
        return None;
    }

    if let Some((raw_stem, raw_ext)) = trimmed_raw.rsplit_once('.')
        && !raw_stem.trim_matches('.').is_empty()
        && !raw_ext.is_empty()
        && raw_ext.len() <= 16
        && !raw_ext.chars().any(char::is_whitespace)
        && let Some(clean_stem) = sanitize_filename_part(raw_stem, MAX_PICKED_STEM_BYTES)
        && let Some(mut clean_ext) = sanitize_filename_part(raw_ext, 16)
    {
        if clean_ext.eq_ignore_ascii_case("lrc") {
            clean_ext = "lrc".to_owned();
        }
        return Some(format!("{clean_stem}.{clean_ext}"));
    }

    sanitize_filename_part(trimmed_raw, MAX_PICKED_STEM_BYTES)
}

fn split_stem_and_ext(filename: &str) -> Option<(&str, &str)> {
    let (stem, ext) = filename.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    Some((stem, ext))
}

fn is_supported_audio_ext(ext: &str) -> bool {
    SUPPORTED_AUDIO_EXTENSIONS
        .iter()
        .any(|supported| supported.eq_ignore_ascii_case(ext))
}

fn file_matches_bytes(path: &Path, bytes: &[u8]) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != bytes.len() as u64 {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut reader = BufReader::with_capacity(STREAM_COMPARE_CHUNK_BYTES, file);
    let mut buf = vec![0u8; STREAM_COMPARE_CHUNK_BYTES];
    let mut offset = 0usize;
    loop {
        let Ok(n) = reader.read(&mut buf) else {
            return false;
        };
        if n == 0 {
            return offset == bytes.len();
        }
        let end = offset.saturating_add(n);
        if end > bytes.len() || buf[..n] != bytes[offset..end] {
            return false;
        }
        offset = end;
    }
}

fn files_match_streaming(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return false;
    }
    let (Ok(fa), Ok(fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let mut ra = BufReader::with_capacity(STREAM_COMPARE_CHUNK_BYTES, fa);
    let mut rb = BufReader::with_capacity(STREAM_COMPARE_CHUNK_BYTES, fb);
    let mut ba = vec![0u8; STREAM_COMPARE_CHUNK_BYTES];
    let mut bb = vec![0u8; STREAM_COMPARE_CHUNK_BYTES];
    loop {
        let Ok(na) = ra.read(&mut ba) else {
            return false;
        };
        if na == 0 {
            return rb.read(&mut bb[..1]).is_ok_and(|nb| nb == 0);
        }
        let mut read_b = 0usize;
        while read_b < na {
            match rb.read(&mut bb[read_b..na]) {
                Ok(0) => return false,
                Ok(nb) => read_b += nb,
                Err(_) => return false,
            }
        }
        if ba[..na] != bb[..na] {
            return false;
        }
    }
}

fn replace_file_from_temp(tmp: &Path, target: &Path) -> Result<(), String> {
    if let Err(first_err) = std::fs::rename(tmp, target) {
        if target.exists() && std::fs::remove_file(target).is_ok() {
            std::fs::rename(tmp, target).map_err(|e| {
                let _ = std::fs::remove_file(tmp);
                format!("failed to replace {}: {e}", target.display())
            })?;
        } else {
            let _ = std::fs::remove_file(tmp);
            return Err(format!("failed to write {}: {first_err}", target.display()));
        }
    }
    Ok(())
}

enum BytePayload<'a> {
    Slice(&'a [u8]),
    TempFile(PathBuf),
}

impl BytePayload<'_> {
    fn matches_file(&self, existing: &Path) -> bool {
        match self {
            Self::Slice(bytes) => file_matches_bytes(existing, bytes),
            Self::TempFile(tmp) => files_match_streaming(existing, tmp),
        }
    }

    fn commit_to(self, target: &Path) -> Result<(), String> {
        match self {
            Self::Slice(bytes) => nsh_music_core::settings::atomic_write_bytes(target, bytes)
                .map_err(|e| format!("failed to write {}: {e}", target.display())),
            Self::TempFile(tmp) => replace_file_from_temp(&tmp, target),
        }
    }

    fn discard(self) {
        if let Self::TempFile(tmp) = self {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

/// Scans `dir` once into a case-insensitive map `stem_lower -> {ext_lower -> actual_filename}`
/// so sibling collision checks work identically on case-sensitive (Linux/HarmonyOS)
/// and case-insensitive (macOS/Windows) filesystems.
fn index_existing_dir_entries(dir: &Path) -> HashMap<String, HashMap<String, String>> {
    let mut index: HashMap<String, HashMap<String, String>> = HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return index;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some((stem, ext)) = split_stem_and_ext(&name) {
            index
                .entry(stem.to_ascii_lowercase())
                .or_default()
                .insert(ext.to_ascii_lowercase(), name);
        }
    }
    index
}

fn existing_sibling_path(
    dir: &Path,
    existing_index: &HashMap<String, HashMap<String, String>>,
    stem_lower: &str,
    ext_lower: &str,
) -> Option<PathBuf> {
    existing_index
        .get(stem_lower)
        .and_then(|exts| exts.get(ext_lower))
        .map(|actual_name| dir.join(actual_name))
        .filter(|p| p.is_file())
}

fn has_other_audio_sibling(
    existing_index: &HashMap<String, HashMap<String, String>>,
    stem_lower: &str,
    own_ext_lower: &str,
) -> bool {
    existing_index.get(stem_lower).is_some_and(|exts| {
        exts.keys()
            .any(|ext| ext != own_ext_lower && is_supported_audio_ext(ext))
    })
}

fn record_dir_entry(
    existing_index: &mut HashMap<String, HashMap<String, String>>,
    stem: &str,
    ext: &str,
) {
    existing_index
        .entry(stem.to_ascii_lowercase())
        .or_default()
        .insert(ext.to_ascii_lowercase(), format!("{stem}.{ext}"));
}

/// Allocates and commits an audio file together with its optional paired `.lrc`
/// sidecar, checking BOTH the unnumbered stem (`idx = 0`) and numbered suffixes
/// (`idx = 1..=10_000`) against:
/// - conflicting existing audio with the same extension,
/// - any other supported audio extension sharing the same stem (e.g. `Song.flac`
///   blocking `Song.mp3` from clobbering `Song.lrc`), and
/// - any existing non-matching `.lrc` sidecar.
fn commit_audio_and_optional_lrc(
    dir: &Path,
    stem: &str,
    ext: &str,
    audio: BytePayload<'_>,
    mut lrc: Option<BytePayload<'_>>,
    existing_index: &mut HashMap<String, HashMap<String, String>>,
) -> Result<(bool, bool), String> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        audio.discard();
        if let Some(l) = lrc {
            l.discard();
        }
        return Err(format!("failed to create {}: {e}", dir.display()));
    }

    let ext_lower = ext.to_ascii_lowercase();
    for idx in 0..=10_000_u32 {
        let cand_stem = if idx == 0 {
            stem.to_owned()
        } else {
            format!("{stem} ({idx})")
        };
        let cand_lower = cand_stem.to_ascii_lowercase();
        let existing_audio = existing_sibling_path(dir, existing_index, &cand_lower, &ext_lower);
        let existing_lrc = existing_sibling_path(dir, existing_index, &cand_lower, "lrc");
        let other_audio = has_other_audio_sibling(existing_index, &cand_lower, &ext_lower);

        if let Some(existing_audio_path) = existing_audio {
            if !audio.matches_file(&existing_audio_path) {
                continue;
            }
            if let Some(ref lrc_payload) = lrc
                && let Some(ref existing_lrc_path) = existing_lrc
                && other_audio
                && !lrc_payload.matches_file(existing_lrc_path)
            {
                continue;
            }

            // Identical audio already exists on disk: reuse it cleanly.
            audio.discard();
            let mut did_lrc = false;
            if let Some(lrc_payload) = lrc.take() {
                if let Some(existing_lrc_path) = existing_lrc {
                    if lrc_payload.matches_file(&existing_lrc_path) {
                        lrc_payload.discard();
                    } else {
                        lrc_payload.commit_to(&existing_lrc_path)?;
                    }
                } else {
                    let target_lrc = dir.join(format!("{cand_stem}.lrc"));
                    lrc_payload.commit_to(&target_lrc)?;
                    record_dir_entry(existing_index, &cand_stem, "lrc");
                }
                did_lrc = true;
            }
            return Ok((true, did_lrc));
        }

        // New audio file at `cand_stem`: never share a stem with another audio
        // format or overwrite a different existing `.lrc` sidecar.
        if other_audio {
            continue;
        }
        if let Some(ref existing_lrc_path) = existing_lrc {
            match lrc.as_ref() {
                Some(lrc_payload) if lrc_payload.matches_file(existing_lrc_path) => {}
                _ => continue,
            }
        }

        let target_audio = dir.join(format!("{cand_stem}.{ext}"));
        if let Err(err) = audio.commit_to(&target_audio) {
            if let Some(l) = lrc {
                l.discard();
            }
            return Err(err);
        }
        record_dir_entry(existing_index, &cand_stem, ext);

        let mut did_lrc = false;
        if let Some(lrc_payload) = lrc.take() {
            if let Some(existing_lrc_path) = existing_lrc
                && lrc_payload.matches_file(&existing_lrc_path)
            {
                lrc_payload.discard();
            } else {
                let target_lrc = dir.join(format!("{cand_stem}.lrc"));
                lrc_payload.commit_to(&target_lrc)?;
                record_dir_entry(existing_index, &cand_stem, "lrc");
            }
            did_lrc = true;
        }
        return Ok((true, did_lrc));
    }

    audio.discard();
    if let Some(l) = lrc {
        l.discard();
    }
    Err(format!("too many filename collisions for {stem}.{ext}"))
}

fn commit_standalone_lrc(
    dir: &Path,
    stem: &str,
    lrc: BytePayload<'_>,
    existing_index: &mut HashMap<String, HashMap<String, String>>,
) -> Result<(), String> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        lrc.discard();
        return Err(format!("failed to create {}: {e}", dir.display()));
    }
    for idx in 0..=10_000_u32 {
        let cand_stem = if idx == 0 {
            stem.to_owned()
        } else {
            format!("{stem} ({idx})")
        };
        let cand_lower = cand_stem.to_ascii_lowercase();
        if let Some(existing_lrc_path) =
            existing_sibling_path(dir, existing_index, &cand_lower, "lrc")
        {
            if lrc.matches_file(&existing_lrc_path) {
                lrc.discard();
                return Ok(());
            }
            continue;
        }
        let target = dir.join(format!("{cand_stem}.lrc"));
        lrc.commit_to(&target)?;
        record_dir_entry(existing_index, &cand_stem, "lrc");
        return Ok(());
    }
    lrc.discard();
    Err(format!("too many filename collisions for {stem}.lrc"))
}

fn write_audio_and_lrc_batch(
    dir: &Path,
    audio_items: &[(String, String, &[u8])],
    lrc_items: &[(String, &[u8])],
    report: &mut ImportedMusicReport,
) {
    let mut existing_index = index_existing_dir_entries(dir);
    let mut lrc_queues: HashMap<String, VecDeque<(String, &[u8])>> = HashMap::new();
    for (stem, bytes) in lrc_items {
        lrc_queues
            .entry(stem.to_ascii_lowercase())
            .or_default()
            .push_back((stem.clone(), *bytes));
    }

    for (stem, ext, bytes) in audio_items {
        let key = stem.to_ascii_lowercase();
        let paired_lrc = lrc_queues
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .map(|(_, lrc_bytes)| BytePayload::Slice(lrc_bytes));
        match commit_audio_and_optional_lrc(
            dir,
            stem,
            ext,
            BytePayload::Slice(bytes),
            paired_lrc,
            &mut existing_index,
        ) {
            Ok((did_audio, did_lrc)) => {
                if did_audio {
                    report.imported_audio += 1;
                }
                if did_lrc {
                    report.imported_lyrics += 1;
                }
            }
            Err(err) => report.errors.push(err),
        }
    }

    for (_, mut queue) in lrc_queues {
        while let Some((stem, bytes)) = queue.pop_front() {
            match commit_standalone_lrc(dir, &stem, BytePayload::Slice(bytes), &mut existing_index)
            {
                Ok(()) => report.imported_lyrics += 1,
                Err(err) => report.errors.push(err),
            }
        }
    }
}

fn is_ignored_music_zip_component(name: &str) -> bool {
    name == "__MACOSX"
        || name.starts_with('.')
        || name.eq_ignore_ascii_case("thumbs.db")
        || name.eq_ignore_ascii_case("desktop.ini")
}

struct MusicZipEntryMeta {
    index: usize,
    raw_name: String,
    stem: String,
    ext: String,
}

fn stream_zip_entry_to_temp(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    entry_meta: &MusicZipEntryMeta,
    zip_name: &str,
    target_dir: &Path,
    limits: MusicZipLimits,
    total_written: &mut u64,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(target_dir)
        .map_err(|e| format!("failed to create {}: {e}", target_dir.display()))?;

    let seq = PICKER_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = target_dir.join(format!(".nsh-zip-import-{}-{seq}.tmp", std::process::id()));
    let mut entry = archive
        .by_index(entry_meta.index)
        .map_err(|e| format!("{zip_name}: {e}"))?;

    let remaining_total = limits.max_total_bytes.saturating_sub(*total_written);
    let entry_cap = limits.max_entry_bytes.min(remaining_total);

    let write_res: Result<u64, String> = (|| {
        let out_file = std::fs::File::create(&tmp_path)
            .map_err(|e| format!("{zip_name}: failed creating temp file: {e}"))?;
        let mut writer = BufWriter::with_capacity(STREAM_COMPARE_CHUNK_BYTES, out_file);
        let mut limited = (&mut entry).take(entry_cap.saturating_add(1));
        let mut buf = vec![0u8; STREAM_COMPARE_CHUNK_BYTES];
        let mut written: u64 = 0;
        loop {
            let n = limited
                .read(&mut buf)
                .map_err(|e| format!("{zip_name}: failed reading {}: {e}", entry_meta.raw_name))?;
            if n == 0 {
                break;
            }
            written = written.saturating_add(n as u64);
            if written > limits.max_entry_bytes {
                return Err(format!(
                    "{zip_name}: entry {} exceeds {} bytes",
                    entry_meta.raw_name, limits.max_entry_bytes
                ));
            }
            if total_written.saturating_add(written) > limits.max_total_bytes {
                return Err(format!(
                    "{zip_name}: uncompressed archive exceeds {} bytes",
                    limits.max_total_bytes
                ));
            }
            writer
                .write_all(&buf[..n])
                .map_err(|e| format!("{zip_name}: failed writing temp file: {e}"))?;
        }
        writer
            .flush()
            .map_err(|e| format!("{zip_name}: failed flushing temp file: {e}"))?;
        Ok(written)
    })();

    match write_res {
        Ok(written) => {
            *total_written = total_written.saturating_add(written);
            Ok(tmp_path)
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

/// Two-pass streaming ZIP extractor:
/// - Pass 1 validates every entry path (zip-slip, symlinks, depth, entry limit)
///   and records lightweight metadata only without buffering audio bytes in RAM.
/// - Pass 2 streams kept audio/`.lrc` entries directly to temp files in 64 KiB
///   chunks and commits them with pair-aware collision disambiguation.
fn extract_music_zip_with_limits(
    zip_name: &str,
    zip_bytes: &[u8],
    dest_dir: &Path,
    limits: MusicZipLimits,
    report: &mut ImportedMusicReport,
) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))
        .map_err(|e| format!("{zip_name}: {e}"))?;

    if archive.len() > limits.max_entries {
        return Err(format!(
            "{zip_name}: archive contains {} entries (max {})",
            archive.len(),
            limits.max_entries
        ));
    }

    let archive_stem = split_stem_and_ext(zip_name)
        .map(|(s, _)| s)
        .and_then(sanitize_picked_filename)
        .unwrap_or_else(|| "imported-archive".to_owned());
    let archive_root = dest_dir.join(archive_stem);

    // Pass 1: metadata & path security validation only (zero audio byte buffering).
    let mut per_dir_audio: BTreeMap<PathBuf, Vec<MusicZipEntryMeta>> = BTreeMap::new();
    let mut per_dir_lrc: BTreeMap<PathBuf, Vec<MusicZipEntryMeta>> = BTreeMap::new();

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("{zip_name}: {e}"))?;
        let raw_name = entry
            .name()
            .map_err(|e| format!("{zip_name}: {e}"))?
            .into_owned();

        if entry.is_symlink() {
            return Err(format!("{zip_name}: symlink not allowed ({raw_name})"));
        }
        if raw_name.contains('\0') {
            return Err(format!("{zip_name}: unsafe archive path ({raw_name})"));
        }
        let normalized = raw_name.replace('\\', "/");
        if normalized.starts_with('/') {
            return Err(format!("{zip_name}: unsafe archive path ({raw_name})"));
        }
        for seg in normalized.split('/') {
            if seg == ".." || seg.contains(':') {
                return Err(format!("{zip_name}: unsafe archive path ({raw_name})"));
            }
        }
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!("{zip_name}: unsafe archive path ({raw_name})"));
        };

        let mut parts: Vec<String> = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(os_str) => {
                    parts.push(os_str.to_string_lossy().into_owned());
                }
                _ => {
                    return Err(format!("{zip_name}: unsafe archive path ({raw_name})"));
                }
            }
        }

        if entry.is_dir() || parts.is_empty() {
            continue;
        }
        if parts.iter().any(|p| is_ignored_music_zip_component(p)) {
            continue;
        }
        if parts.len() > limits.max_depth {
            report.skipped_unsupported += 1;
            continue;
        }

        let Some(leaf_raw) = parts.pop() else {
            continue;
        };
        let Some(safe_leaf) = sanitize_picked_filename(&leaf_raw) else {
            report.skipped_unsupported += 1;
            continue;
        };
        let Some((stem, ext)) = split_stem_and_ext(&safe_leaf) else {
            report.skipped_unsupported += 1;
            continue;
        };
        let is_audio = is_supported_audio_ext(ext);
        let is_lrc = ext.eq_ignore_ascii_case("lrc");
        if !is_audio && !is_lrc {
            report.skipped_unsupported += 1;
            continue;
        }

        let mut safe_rel_parent = PathBuf::new();
        let mut parent_valid = true;
        for dir_part in parts {
            if let Some(clean_dir) = sanitize_picked_filename(&dir_part) {
                safe_rel_parent.push(clean_dir);
            } else {
                parent_valid = false;
                break;
            }
        }
        if !parent_valid {
            report.skipped_unsupported += 1;
            continue;
        }

        let meta = MusicZipEntryMeta {
            index: i,
            raw_name,
            stem: stem.to_owned(),
            ext: if is_lrc {
                "lrc".to_owned()
            } else {
                ext.to_owned()
            },
        };
        if is_audio {
            per_dir_audio.entry(safe_rel_parent).or_default().push(meta);
        } else {
            per_dir_lrc.entry(safe_rel_parent).or_default().push(meta);
        }
    }

    // Pass 2: stream entries directly to disk per folder while preserving audio + `.lrc` pairing.
    let before_count = report.imported_audio + report.imported_lyrics;
    let mut total_written: u64 = 0;
    let mut dirs: Vec<PathBuf> = per_dir_audio
        .keys()
        .chain(per_dir_lrc.keys())
        .cloned()
        .collect();
    dirs.sort();
    dirs.dedup();

    for rel_dir in dirs {
        let target_dir = if rel_dir.as_os_str().is_empty() {
            archive_root.clone()
        } else {
            archive_root.join(&rel_dir)
        };
        let mut existing_index = index_existing_dir_entries(&target_dir);
        let audio_list = per_dir_audio.remove(&rel_dir).unwrap_or_default();
        let lrc_list = per_dir_lrc.remove(&rel_dir).unwrap_or_default();

        let mut lrc_queues: HashMap<String, VecDeque<MusicZipEntryMeta>> = HashMap::new();
        for lrc_meta in lrc_list {
            lrc_queues
                .entry(lrc_meta.stem.to_ascii_lowercase())
                .or_default()
                .push_back(lrc_meta);
        }

        for audio_meta in audio_list {
            let key = audio_meta.stem.to_ascii_lowercase();
            let paired_lrc_meta = lrc_queues.get_mut(&key).and_then(VecDeque::pop_front);

            let audio_tmp = stream_zip_entry_to_temp(
                &mut archive,
                &audio_meta,
                zip_name,
                &target_dir,
                limits,
                &mut total_written,
            )?;
            let lrc_payload = if let Some(ref lrc_meta) = paired_lrc_meta {
                match stream_zip_entry_to_temp(
                    &mut archive,
                    lrc_meta,
                    zip_name,
                    &target_dir,
                    limits,
                    &mut total_written,
                ) {
                    Ok(tmp) => Some(BytePayload::TempFile(tmp)),
                    Err(err) => {
                        let _ = std::fs::remove_file(&audio_tmp);
                        return Err(err);
                    }
                }
            } else {
                None
            };

            match commit_audio_and_optional_lrc(
                &target_dir,
                &audio_meta.stem,
                &audio_meta.ext,
                BytePayload::TempFile(audio_tmp),
                lrc_payload,
                &mut existing_index,
            ) {
                Ok((did_audio, did_lrc)) => {
                    if did_audio {
                        report.imported_audio += 1;
                    }
                    if did_lrc {
                        report.imported_lyrics += 1;
                    }
                }
                Err(err) => report.errors.push(err),
            }
        }

        for (_, mut queue) in lrc_queues {
            while let Some(lrc_meta) = queue.pop_front() {
                let lrc_tmp = stream_zip_entry_to_temp(
                    &mut archive,
                    &lrc_meta,
                    zip_name,
                    &target_dir,
                    limits,
                    &mut total_written,
                )?;
                match commit_standalone_lrc(
                    &target_dir,
                    &lrc_meta.stem,
                    BytePayload::TempFile(lrc_tmp),
                    &mut existing_index,
                ) {
                    Ok(()) => report.imported_lyrics += 1,
                    Err(err) => report.errors.push(err),
                }
            }
        }
    }

    if report.imported_audio + report.imported_lyrics > before_count {
        report.extracted_archives += 1;
    }

    Ok(())
}

/// Imports picked audio files, `.lrc` sidecars, and `.zip` music archives into
/// the app-owned sandbox directory `dest_dir`.
fn import_picked_music_files_blocking(
    files: &[PickedFile],
    dest_dir: &Path,
) -> Result<ImportedMusicReport, String> {
    let mut report = ImportedMusicReport::default();
    let mut audio_items: Vec<(String, String, &[u8])> = Vec::new();
    let mut lrc_items: Vec<(String, &[u8])> = Vec::new();
    let mut zip_items: Vec<(String, &[u8])> = Vec::new();

    for file in files {
        if file.status == PickedStatus::TooLarge {
            let label = sanitize_picked_filename(&file.name).unwrap_or_else(|| file.name.clone());
            report.skipped_too_large.push(label);
            continue;
        }
        let Some(safe_name) = sanitize_picked_filename(&file.name) else {
            report.skipped_unsupported += 1;
            continue;
        };
        let Some((stem, ext)) = split_stem_and_ext(&safe_name) else {
            report.skipped_unsupported += 1;
            continue;
        };
        if is_supported_audio_ext(ext) {
            audio_items.push((stem.to_owned(), ext.to_owned(), &file.data));
        } else if ext.eq_ignore_ascii_case("lrc") {
            lrc_items.push((stem.to_owned(), &file.data));
        } else if ext.eq_ignore_ascii_case("zip") {
            zip_items.push((safe_name, &file.data));
        } else {
            report.skipped_unsupported += 1;
        }
    }

    if !audio_items.is_empty() || !lrc_items.is_empty() {
        write_audio_and_lrc_batch(dest_dir, &audio_items, &lrc_items, &mut report);
    }

    for (zip_name, zip_bytes) in zip_items {
        if let Err(err) = extract_music_zip_with_limits(
            &zip_name,
            zip_bytes,
            dest_dir,
            MusicZipLimits::default(),
            &mut report,
        ) {
            report.errors.push(err);
        }
    }

    Ok(report)
}

fn cleanup_stale_picker_stage_entries(stage_root: &Path) {
    let Ok(entries) = std::fs::read_dir(stage_root) else {
        return;
    };
    let now = SystemTime::now();
    let mut retained: Vec<(SystemTime, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        let is_stale = now
            .duration_since(modified)
            .is_ok_and(|age| age > PICKER_STAGE_STALE_AGE);
        if is_stale {
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        } else {
            retained.push((modified, path));
        }
    }

    if retained.len() > PICKER_STAGE_MAX_KEEP {
        retained.sort_by_key(|(mtime, _)| *mtime);
        let drop_count = retained.len() - PICKER_STAGE_MAX_KEEP;
        for (_, path) in retained.into_iter().take(drop_count) {
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn create_unique_picker_stage_dir(stage_root: &Path, prefix: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(stage_root)
        .map_err(|e| format!("failed to create {}: {e}", stage_root.display()))?;
    cleanup_stale_picker_stage_entries(stage_root);

    let seq = PICKER_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = current_unix_secs();
    let dir = stage_root.join(format!("{prefix}-{}-{ts}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Stages a single picked plugin `.zip` archive into a sandbox temp directory so
/// `PluginManager::stage_from_zip` can inspect it via POSIX filesystem APIs.
fn prepare_picked_plugin_zip_blocking(
    files: &[PickedFile],
    stage_root: &Path,
) -> Result<PathBuf, PickedPluginPrepError> {
    if let Some(too_large) = files.iter().find(|f| f.status == PickedStatus::TooLarge) {
        let name =
            sanitize_picked_filename(&too_large.name).unwrap_or_else(|| too_large.name.clone());
        return Err(PickedPluginPrepError::TooLarge(name));
    }

    let Some(picked) = files.iter().find(|f| f.status == PickedStatus::Read) else {
        return Err(PickedPluginPrepError::NoReadableFiles);
    };
    let safe_name = sanitize_picked_filename(&picked.name)
        .filter(|n| n.to_ascii_lowercase().ends_with(".zip"))
        .unwrap_or_else(|| "plugin.zip".to_owned());

    let run_dir =
        create_unique_picker_stage_dir(stage_root, "zip").map_err(PickedPluginPrepError::Io)?;
    let zip_path = run_dir.join(safe_name);
    nsh_music_core::settings::atomic_write_bytes(&zip_path, &picked.data).map_err(|e| {
        let _ = std::fs::remove_dir_all(&run_dir);
        PickedPluginPrepError::Io(format!("failed to write {}: {e}", zip_path.display()))
    })?;
    Ok(zip_path)
}

/// Stages picked plugin files into either a sandbox temp `.zip` (when a `.zip`
/// archive is selected without a loose `plugin.json`) or a fresh sandbox staging
/// directory containing the sanitized loose plugin files (`plugin.json`, scripts,
/// helper modules) for `PluginManager::stage_from_dir`.
fn prepare_picked_plugin_for_staging_blocking(
    files: &[PickedFile],
    stage_root: &Path,
) -> Result<StagedPickedPlugin, PickedPluginPrepError> {
    if let Some(too_large) = files.iter().find(|f| f.status == PickedStatus::TooLarge) {
        let name =
            sanitize_picked_filename(&too_large.name).unwrap_or_else(|| too_large.name.clone());
        return Err(PickedPluginPrepError::TooLarge(name));
    }

    let mut readable: Vec<(String, &[u8])> = Vec::new();
    for file in files {
        if file.status != PickedStatus::Read {
            continue;
        }
        if let Some(mut safe_name) = sanitize_picked_filename(&file.name) {
            if safe_name.eq_ignore_ascii_case("plugin.json") {
                safe_name = "plugin.json".to_owned();
            }
            readable.push((safe_name, &file.data));
        }
    }

    if readable.is_empty() {
        return Err(PickedPluginPrepError::NoReadableFiles);
    }

    let has_plugin_json = readable.iter().any(|(name, _)| name == "plugin.json");
    if !has_plugin_json
        && let Some((zip_name, zip_bytes)) = readable
            .iter()
            .find(|(name, _)| name.to_ascii_lowercase().ends_with(".zip"))
    {
        let run_dir =
            create_unique_picker_stage_dir(stage_root, "zip").map_err(PickedPluginPrepError::Io)?;
        let zip_path = run_dir.join(zip_name);
        nsh_music_core::settings::atomic_write_bytes(&zip_path, zip_bytes).map_err(|e| {
            let _ = std::fs::remove_dir_all(&run_dir);
            PickedPluginPrepError::Io(format!("failed to write {}: {e}", zip_path.display()))
        })?;
        return Ok(StagedPickedPlugin::Zip(zip_path));
    }

    // Reject duplicate basenames from flattened subdirectories instead of silently
    // overwriting one module with another.
    let mut seen_lower: HashSet<String> = HashSet::with_capacity(readable.len());
    for (name, _) in &readable {
        if !seen_lower.insert(name.to_ascii_lowercase()) {
            return Err(PickedPluginPrepError::DuplicateFilenames(name.clone()));
        }
    }

    let run_dir =
        create_unique_picker_stage_dir(stage_root, "dir").map_err(PickedPluginPrepError::Io)?;
    for (name, bytes) in readable {
        let target = run_dir.join(&name);
        nsh_music_core::settings::atomic_write_bytes(&target, bytes).map_err(|e| {
            let _ = std::fs::remove_dir_all(&run_dir);
            PickedPluginPrepError::Io(format!("failed to write {}: {e}", target.display()))
        })?;
    }
    Ok(StagedPickedPlugin::Dir(run_dir))
}

#[cfg(test)]
fn sandbox_paths_from_root(root: &Path) -> StorageLayout {
    StorageLayout::sandbox(root)
}

#[cfg(test)]
impl AppStore {
    fn new_isolated_for_test(root: &Path) -> Self {
        let sandbox = sandbox_paths_from_root(root);
        let settings = AppSettings::default();
        let session = PlaybackSession::default();
        let local = Arc::new(LocalMusicSource::with_storage(
            Vec::new(),
            sandbox.local_covers_dir.clone(),
            Some(sandbox.local_library_path.clone()),
        ));
        let plugin_mgr = Arc::new(
            PluginManager::new(&sandbox.plugins_dir, &sandbox.plugin_data_dir)
                .expect("init isolated plugin manager"),
        );
        plugin_mgr.set_mobile_virtual_compat(settings.mobile_virtual_compat);
        let prefetch_count = settings.clamped_prefetch_count() as usize;
        let mut audio_cfg = AudioEngineConfig {
            prefetch_next: prefetch_count > 0,
            prefetch_count,
            ..AudioEngineConfig::default()
        };
        audio_cfg.cache.cache_dir = sandbox.audio_cache_dir.clone();
        let audio =
            AudioEngine::with_output(audio_cfg, Box::new(nsh_music_audio::NullOutput::new()))
                .expect("init isolated audio engine");
        let pending_remote_toggle_favorite = Arc::new(AtomicBool::new(false));
        let pending_remote_raise = Arc::new(AtomicBool::new(false));
        let pending_remote_quit = Arc::new(AtomicBool::new(false));
        {
            let remote = audio.remote_controller();
            let fav_flag = Arc::clone(&pending_remote_toggle_favorite);
            let raise_flag = Arc::clone(&pending_remote_raise);
            let quit_flag = Arc::clone(&pending_remote_quit);
            remote.on_command(Arc::new(move |cmd| match cmd {
                RemoteCommand::ToggleFavorite => fav_flag.store(true, Ordering::Release),
                RemoteCommand::RaiseWindow => raise_flag.store(true, Ordering::Release),
                RemoteCommand::QuitApp => quit_flag.store(true, Ordering::Release),
                _ => {}
            }));
        }
        let artwork = ArtworkLoader::new(sandbox.artwork_cache_dir.clone());
        let settings_window_open = signal(false);
        let focused_window = signal(AppWindow::Main);
        let toasts = ToastController::with_window_resolver(move |requested| {
            resolve_popup_window_id(requested, settings_window_open, focused_window)
        });

        Self {
            route: signal(Route::Home),
            nav_history: signal(vec![Route::Home]),
            nav_forward: signal(Vec::new()),
            page_scrolled: signal(false),
            sidebar_collapsed: signal(false),
            pad_sidebar_expanded: signal(false),
            mobile_drawer_open: signal(false),

            active_source_id: signal(LocalMusicSource::SOURCE_ID.to_owned()),
            source_gen: signal(0),
            sources: signal(Vec::new()),
            plugins: signal(Vec::new()),
            community: signal(community::Catalog::default()),
            plugin_busy: signal(false),
            plugin_error: signal(None),
            plugin_updates: signal(BTreeMap::new()),
            plugin_check_states: signal(BTreeMap::new()),
            plugin_updating: signal(HashSet::new()),
            plugin_update_errors: signal(BTreeMap::new()),
            qr_generation: stored(0),
            signing_in_source: signal(None),
            backend_caps: signal(audio_backend_capabilities()),

            playback_status: signal(PlaybackStatus::Stopped),
            is_playing: signal(false),
            current_track: signal(None),
            queue: signal(Vec::new()),
            current_index: signal(None),
            position_ms: signal(0),
            scrubber_preview_ms: signal(None),
            duration_ms: signal(0),
            buffered_ms: signal(0),
            volume: signal(1.0),
            muted: signal(false),
            shuffle: signal(false),
            repeat: signal(RepeatMode::Off),
            spectrum: signal([0.0; SPECTRUM_BANDS]),
            current_is_lossless: signal(false),
            current_artwork_uri: signal(SharedString::default()),
            current_accent: signal(theme::default_artwork_accent()),
            remote_devices: signal(Vec::new()),
            active_remote_device: signal(None),
            cache_used_bytes: signal(0),

            lyrics: signal(ParsedLyrics::default()),
            lyrics_loading: signal(false),
            active_lyric: signal(None),
            show_translation: signal(true),
            show_romaji: signal(false),
            comments: signal(Vec::new()),
            comments_total: signal(0),
            comments_loading: signal(false),
            comments_more: signal(false),
            comments_loading_more: signal(false),
            comments_error: signal(None),

            now_playing_open: signal(false),
            now_playing_mode: signal(NowPlayingMode::Cover),
            stage_style: signal(NowPlayingStageStyle::Flow),
            now_playing_panel: signal(NowPlayingPanel::Lyrics),
            stage_fullscreen: signal(false),

            search_query: signal(String::new()),
            search_tab: signal(SearchKind::Tracks),
            search_results: signal(SearchResult::default()),
            search_loading: signal(false),
            search_error: signal(None),
            sidebar_query: signal(String::new()),
            search_loading_more: signal(false),
            recent_searches: signal(Vec::new()),
            search_suggestions: signal(Vec::new()),
            search_suggest_open: signal(false),

            home_data: signal(Browse::default()),
            browse_data: signal(Browse::default()),
            browse_loading: signal(false),
            playlists: signal(Vec::new()),
            active_playlist: signal(None),
            active_album: signal(None),
            active_artist: signal(None),
            liked_tracks: signal(Vec::new()),
            liked_ids: signal(HashSet::new()),
            like_requests: stored(LikeRequests::default()),
            like_revision: signal(0),
            liked_more: signal(false),
            liked_loading_more: signal(false),
            liked_error: signal(None),
            recent_tracks: signal(Vec::new()),
            saved_albums: signal(Vec::new()),
            saved_albums_more: signal(false),
            saved_albums_loading_more: signal(false),
            saved_albums_error: signal(None),
            stations: signal(Vec::new()),
            podcasts: signal(Vec::new()),
            active_show: signal(None),
            show_episodes_loading_more: signal(false),
            show_episodes_error: signal(None),

            settings: signal(settings),
            local_scan_gen: signal(0),
            main_window_open: signal(true),
            main_window_focus_seq: signal(0),
            settings_window_open,
            settings_window_focus_seq: signal(0),
            focused_window,
            settings_section: signal(SettingsSection::General),
            locale: signal(Locale::En),
            theme_override: signal(ThemeMode::System),
            active_modal: signal(ActiveModal::None),
            active_modal_window: signal(AppWindow::Main),
            #[cfg(feature = "update")]
            app_update_state: signal(AppUpdateState::Idle),
            toasts,

            local: stored(local),
            plugin_mgr: stored(plugin_mgr),
            audio: stored(audio),
            artwork: stored(artwork),
            session: stored(session),
            settings_path: stored(sandbox.settings_path),
            session_path: stored(sandbox.session_path),
            lyrics_cache_dir: stored(sandbox.lyrics_cache_dir),
            catalog_cache_dir: stored(sandbox.catalog_cache_dir),
            downloads_dir: stored(sandbox.downloads_dir),
            last_audio_cache_bytes: stored(0),
            last_track_id: stored(None),
            last_played_reported_id: stored(None),
            last_snapshot: stored(None),
            pending_seek: stored(None),
            pending_play_intent: stored(None),
            active_station_id: stored(None),
            queue_continuation: stored(None),
            pending_sign_in_prompt: stored(Arc::new(Mutex::new(None))),
            has_sign_in_prompt: stored(Arc::new(AtomicBool::new(false))),
            pending_web_sign_in: stored(Arc::new(Mutex::new(None))),
            has_web_sign_in_request: stored(Arc::new(AtomicBool::new(false))),
            active_web_sign_in: stored(Arc::new(Mutex::new(None))),
            pending_open_urls: stored(Arc::new(Mutex::new(Vec::new()))),
            has_open_url_request: stored(Arc::new(AtomicBool::new(false))),
            pending_remote_toggle_favorite: stored(pending_remote_toggle_favorite),
            pending_remote_raise: stored(pending_remote_raise),
            pending_remote_quit: stored(pending_remote_quit),
            signing_in_source_id: stored(None),
            signing_in_window: stored(None),
            hydrate_gen: stored(0),
            playback_gen: stored(0),
            search_suggest_gen: stored(0),
            search_gen: stored(0),
            search_pages: stored(BoundedCache::new(12)),
            browse_cache: stored(HashMap::new()),
            browse_req_gen: stored(0),
            lyrics_cache: stored(BoundedCache::new(LYRICS_MEM_CACHE_MAX)),
            comments_cache: stored(BoundedCache::new(COMMENTS_MEM_CACHE_MAX)),
            catalog_snapshots: stored(HashMap::new()),
            playlist_detail_cache: stored(BoundedCache::new(DETAIL_MEM_CACHE_MAX)),
            album_detail_cache: stored(BoundedCache::new(DETAIL_MEM_CACHE_MAX)),
            artist_detail_cache: stored(BoundedCache::new(DETAIL_MEM_CACHE_MAX)),
            show_detail_cache: stored(BoundedCache::new(DETAIL_MEM_CACHE_MAX)),
            spectrum_is_zero: stored(true),
            pending_settings_save: stored(Arc::new(Mutex::new(None))),
            settings_saving: stored(Arc::new(AtomicBool::new(false))),
            pending_session_save: stored(Arc::new(Mutex::new(None))),
            session_saving: stored(Arc::new(AtomicBool::new(false))),
            #[cfg(feature = "update")]
            app_update_progress: stored(None),
            plugin_found_releases: stored(HashMap::new()),
            plugin_auto_check_running: stored(Arc::new(AtomicBool::new(false))),
            root_owner: Owner::current(),
        }
    }
}

/// Parses an upstream `mygo-music` / `nsh-music` `install-plugin` deep link and
/// returns the trimmed repository specifier or URL when valid.
///
/// Accepts case-insensitive schemes `mygo-music`, `mygo-music-dev`, and
/// `nsh-music`, with action `install-plugin` in either hierarchical authority
/// form (`mygo-music://install-plugin?repo=...`, `mygo-music://install-plugin/?repo=...`)
/// or opaque / empty-host path form (`mygo-music:install-plugin?repo=...`,
/// `mygo-music:///install-plugin?repo=...`). Prefers query param `repo` and
/// falls back to `url`.
pub fn parse_install_plugin_deep_link(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url.trim()).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(
        scheme.as_str(),
        "mygo-music" | "mygo-music-dev" | "nsh-music"
    ) {
        return None;
    }

    let is_install_plugin = match parsed.host_str() {
        Some(host) if !host.is_empty() => {
            host.eq_ignore_ascii_case("install-plugin")
                && parsed.path().trim_matches('/').is_empty()
        }
        _ => parsed
            .path()
            .trim_matches('/')
            .eq_ignore_ascii_case("install-plugin"),
    };
    if !is_install_plugin {
        return None;
    }

    let mut repo_val: Option<String> = None;
    let mut url_val: Option<String> = None;
    for (k, v) in parsed.query_pairs() {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        if k.eq_ignore_ascii_case("repo") && repo_val.is_none() {
            repo_val = Some(trimmed.to_owned());
        } else if k.eq_ignore_ascii_case("url") && url_val.is_none() {
            url_val = Some(trimmed.to_owned());
        }
    }
    repo_val.or(url_val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_music_audio::NullOutput;

    #[component]
    fn AuthStoreTestApp() -> impl IntoElement {
        let root =
            std::env::temp_dir().join(format!("nsh-music-auth-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);

        assert!(store.signing_in_source.get_untracked().is_none());

        store.sources.set(vec![SourceEntry {
            info: SourceInfo {
                id: "ytm-test".to_owned(),
                name: "YouTube Music".to_owned(),
                ..SourceInfo::default()
            },
            compat: SourceCompat::default(),
            is_local: false,
            account: None,
            capabilities: HashSet::new(),
        }]);

        store.apply_signed_in_account(
            "ytm-test",
            Account {
                id: "u42".to_owned(),
                name: "Alice".to_owned(),
                image_url: String::new(),
                page: String::new(),
            },
        );

        let applied = store.sources.with_untracked(|list| {
            list.iter()
                .find(|e| e.info.id == "ytm-test")
                .and_then(|e| e.account.clone())
        });
        assert_eq!(
            applied.as_ref().map(|a| (a.id.as_str(), a.name.as_str())),
            Some(("u42", "Alice"))
        );

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        store.active_web_sign_in.with(|slot| {
            *slot.lock().unwrap() = Some(tx);
        });
        store.open_modal(ActiveModal::WebSignIn {
            source_id: "ytm-test".to_owned(),
            url: "https://music.youtube.com/".to_owned(),
            title: "Sign In".to_owned(),
            cookies_of: Some("https://music.youtube.com".to_owned()),
            until: vec!["SAPISID".to_owned()],
            user_agent: None,
            allow_manual_cookie: true,
        });
        assert!(matches!(
            store.active_modal.get_untracked(),
            ActiveModal::WebSignIn { .. }
        ));

        store.submit_web_sign_in_result(WebSignInResult {
            ok: true,
            url: "https://music.youtube.com/".to_owned(),
            cookie: "SAPISID=tok".to_owned(),
            ..WebSignInResult::default()
        });
        assert_eq!(store.active_modal.get_untracked(), ActiveModal::None);
        let received = rx
            .try_recv()
            .expect("responder channel receives result")
            .expect("result is Ok");
        assert!(received.ok);
        assert_eq!(received.cookie, "SAPISID=tok");

        store.audio.with(|a| a.shutdown());
        let _ = std::fs::remove_dir_all(&root);

        view()
            .test_id("auth-store-test-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn apply_signed_in_account_and_submit_web_sign_in_result_work() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(400.0),
            nsh_core::geometry::Points(300.0),
        );
        let root = nsh_engine::Root::of::<AuthStoreTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.auth_store_test");
        let mut config = nsh_engine::EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = nsh_engine::Environment {
            window: viewport,
            ..nsh_engine::Environment::default()
        };
        let mut app = nsh_testing::Headless::start(config).expect("headless auth test starts");
        app.wait_for("id:auth-store-test-ok")
            .expect("auth store assertions passed");
    }

    #[component]
    fn BrowseCacheStoreTestApp() -> impl IntoElement {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-browse-cache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);
        store.hydrate_active_source_sync();

        let browse_root = Route::Browse {
            page: String::new(),
            title: String::new(),
        };

        // Track reactive route notifications to verify repeated switch_tab is a true no-op.
        let route_writes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let route_writes_eff = std::rc::Rc::clone(&route_writes);
        effect(move || {
            let _ = store.route.get();
            route_writes_eff.set(route_writes_eff.get() + 1);
        });

        // 1. Home -> Browse hits cache populated by hydrate_active_source_sync (browse_loading stays false).
        store.switch_tab(browse_root.clone());
        assert_eq!(store.route.get_untracked(), browse_root);
        assert!(
            !store.browse_loading.get_untracked(),
            "Home -> Browse must hit browse_cache without setting browse_loading"
        );

        // 2. Repeated switch_tab to active Browse tab is a no-op with zero redundant route updates.
        let writes_before = route_writes.get();
        store.switch_tab(browse_root.clone());
        store.switch_tab(browse_root.clone());
        store.navigate(browse_root.clone());
        assert_eq!(
            route_writes.get(),
            writes_before,
            "repeated switch_tab / navigate to active Browse must not emit redundant route writes"
        );
        assert!(!store.browse_loading.get_untracked());

        // 3. Home -> Browse -> Library -> Browse hits cache with browse_loading == false every step.
        store.switch_tab(Route::Library);
        assert_eq!(store.route.get_untracked(), Route::Library);
        assert!(!store.browse_loading.get_untracked());

        store.switch_tab(browse_root.clone());
        assert_eq!(store.route.get_untracked(), browse_root);
        assert!(
            !store.browse_loading.get_untracked(),
            "Browse -> Library -> Browse must hit cache with browse_loading == false"
        );

        store.audio.with(|a| a.shutdown());
        let _ = std::fs::remove_dir_all(&root);

        view()
            .test_id("browse-cache-test-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn browse_tab_switching_is_idempotent_and_uses_cache() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(400.0),
            nsh_core::geometry::Points(300.0),
        );
        let root = nsh_engine::Root::of::<BrowseCacheStoreTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.browse_cache_test");
        let mut config = nsh_engine::EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = nsh_engine::Environment {
            window: viewport,
            ..nsh_engine::Environment::default()
        };
        let mut app =
            nsh_testing::Headless::start(config).expect("headless browse cache test starts");
        app.wait_for("id:browse-cache-test-ok")
            .expect("browse cache & idempotent switch_tab assertions passed");
    }

    #[test]
    fn sandbox_paths_stay_inside_root_and_audio_engine_initializes() {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-sandbox-paths-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let paths = sandbox_paths_from_root(&root);
        let expected = [
            (&paths.settings_path, "settings.json"),
            (&paths.session_path, "session.json"),
            (&paths.local_covers_dir, "local-covers"),
            (&paths.local_library_path, "local-library.json"),
            (&paths.plugins_dir, "plugins"),
            (&paths.plugin_data_dir, "plugin-data"),
            (&paths.audio_cache_dir, "audio-cache"),
            (&paths.artwork_cache_dir, "artwork-cache"),
            (&paths.lyrics_cache_dir, "lyrics-cache"),
            (&paths.catalog_cache_dir, "catalog-cache"),
            (&paths.downloads_dir, "downloads"),
        ];
        for (path, leaf) in expected {
            assert!(
                path.starts_with(&root),
                "{} must stay inside {}",
                path.display(),
                root.display()
            );
            assert_eq!(path.file_name().and_then(|n| n.to_str()), Some(leaf));
        }

        let mut cfg = AudioEngineConfig::default();
        cfg.cache.cache_dir = paths.audio_cache_dir.clone();
        let engine = AudioEngine::with_output(cfg, Box::new(NullOutput::new()))
            .expect("AudioEngine initializes with sandbox audio_cache_dir");
        assert!(paths.audio_cache_dir.is_dir());
        engine.shutdown();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_section_and_phone_secondary_route_classification() {
        for section in SettingsSection::ALL {
            assert!(!section.key().is_empty());
            assert!(section.title_key().starts_with("settings.section."));
            let route = Route::SettingsDetail(section);
            assert_eq!(route.key(), format!("settings:{}", section.key()));
            assert_eq!(route.title_key(), section.title_key());
            assert!(AppStore::is_phone_secondary_route(&route));
        }

        // Root Phone tabs are never secondary routes.
        assert!(!AppStore::is_phone_secondary_route(&Route::Home));
        assert!(!AppStore::is_phone_secondary_route(&Route::Browse {
            page: String::new(),
            title: String::new(),
        }));
        assert!(!AppStore::is_phone_secondary_route(&Route::Library));
        assert!(!AppStore::is_phone_secondary_route(&Route::Settings));

        // Drilled-down / sub-pages ARE secondary routes.
        for secondary in [
            Route::Browse {
                page: "charts".to_owned(),
                title: "Charts".to_owned(),
            },
            Route::Search,
            Route::Liked,
            Route::Playlists,
            Route::PlaylistDetail { id: "p1".into() },
            Route::AlbumDetail { id: "a1".into() },
            Route::ArtistDetail { id: "ar1".into() },
            Route::ShowDetail { id: "s1".into() },
            Route::Recent,
            Route::Local,
            Route::Radio,
            Route::Podcasts,
        ] {
            assert!(
                AppStore::is_phone_secondary_route(&secondary),
                "{secondary:?} should be a secondary route on Phone"
            );
        }
    }

    #[component]
    fn MobileVirtualCompatStoreTestApp() -> impl IntoElement {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-mobile-compat-store-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);

        assert!(store.settings.with_untracked(|s| s.mobile_virtual_compat));
        assert!(store.plugin_manager().mobile_virtual_compat());

        store.set_mobile_virtual_compat(false);
        assert!(!store.settings.with_untracked(|s| s.mobile_virtual_compat));
        assert!(!store.plugin_manager().mobile_virtual_compat());

        store.refresh_plugin_summaries();
        store.set_mobile_virtual_compat(true);
        assert!(store.settings.with_untracked(|s| s.mobile_virtual_compat));
        assert!(store.plugin_manager().mobile_virtual_compat());

        store.audio.with(|a| a.shutdown());
        let _ = std::fs::remove_dir_all(&root);

        view()
            .test_id("mobile-compat-store-test-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn mobile_virtual_compat_toggle_updates_settings_and_plugin_manager() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(400.0),
            nsh_core::geometry::Points(300.0),
        );
        let root = nsh_engine::Root::of::<MobileVirtualCompatStoreTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.mobile_compat_store_test");
        let mut config = nsh_engine::EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = nsh_engine::Environment {
            window: viewport,
            ..nsh_engine::Environment::default()
        };
        let mut app = nsh_testing::Headless::start(config)
            .expect("headless mobile virtual compat test starts");
        app.wait_for("id:mobile-compat-store-test-ok")
            .expect("mobile virtual compat store assertions passed");
    }

    #[test]
    fn parse_install_plugin_deep_link_supports_all_mygo_and_nsh_formats() {
        assert_eq!(
            parse_install_plugin_deep_link(
                "mygo-music://install-plugin?repo=egoist/mygo-music-youtube-music"
            ),
            Some("egoist/mygo-music-youtube-music".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link(
                "mygo-music://install-plugin/?repo=egoist/mygo-music-youtube-music"
            ),
            Some("egoist/mygo-music-youtube-music".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link(
                "mygo-music:install-plugin?repo=egoist/mygo-music-youtube-music"
            ),
            Some("egoist/mygo-music-youtube-music".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link(
                "mygo-music:///install-plugin?repo=egoist/mygo-music-youtube-music"
            ),
            Some("egoist/mygo-music-youtube-music".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link(
                "mygo-music-dev://install-plugin?repo=egoist/mygo-music-youtube-music"
            ),
            Some("egoist/mygo-music-youtube-music".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link(
                "nsh-music://install-plugin?repo=egoist/mygo-music-youtube-music"
            ),
            Some("egoist/mygo-music-youtube-music".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link(
                "mygo-music://install-plugin?url=https://github.com/owner/repo"
            ),
            Some("https://github.com/owner/repo".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link(
                "mygo-music://install-plugin?url=https://github.com/fallback/repo&repo=owner/preferred"
            ),
            Some("owner/preferred".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link(
                "mygo-music://install-plugin?repo=&url=https://github.com/owner/repo"
            ),
            Some("https://github.com/owner/repo".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link("MYGO-MUSIC://INSTALL-PLUGIN?repo=Owner/Repo"),
            Some("Owner/Repo".to_owned())
        );
        assert_eq!(
            parse_install_plugin_deep_link("MYGO-MUSIC:INSTALL-PLUGIN?URL=https://github.com/a/b"),
            Some("https://github.com/a/b".to_owned())
        );

        // Reject missing/empty repo, unknown actions, and unrelated schemes.
        assert_eq!(
            parse_install_plugin_deep_link("mygo-music://install-plugin"),
            None
        );
        assert_eq!(
            parse_install_plugin_deep_link("mygo-music://install-plugin?repo="),
            None
        );
        assert_eq!(
            parse_install_plugin_deep_link("mygo-music://install-plugin?repo=%20%20"),
            None
        );
        assert_eq!(
            parse_install_plugin_deep_link("mygo-music://other-action?repo=owner/repo"),
            None
        );
        assert_eq!(
            parse_install_plugin_deep_link(
                "mygo-music://other-host/install-plugin?repo=owner/repo"
            ),
            None
        );
        assert_eq!(
            parse_install_plugin_deep_link("https://example.com/install-plugin?repo=owner/repo"),
            None
        );
        assert_eq!(parse_install_plugin_deep_link("not a url"), None);
    }

    #[component]
    fn SettingsFocusSeqStoreTestApp() -> impl IntoElement {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-settings-focus-seq-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);

        assert_eq!(store.settings_window_focus_seq.get_untracked(), 0);
        assert!(!store.settings_window_open.get_untracked());

        store.open_settings_window(SettingsSection::Plugins);
        assert!(store.settings_window_open.get_untracked());
        assert_eq!(
            store.settings_section.get_untracked(),
            SettingsSection::Plugins
        );
        assert_eq!(store.settings_window_focus_seq.get_untracked(), 1);

        // Re-opening while already open bumps focus_seq so Desktop raises the child window.
        store.open_settings_window(SettingsSection::Plugins);
        assert_eq!(store.settings_window_focus_seq.get_untracked(), 2);

        // Remote RaiseWindow re-opens the main window and bumps main_window_focus_seq.
        assert_eq!(store.main_window_focus_seq.get_untracked(), 0);
        store.close_main_window();
        assert!(!store.main_window_open.get_untracked());
        store
            .audio
            .with(|a| a.remote_controller().dispatch(RemoteCommand::RaiseWindow));
        store.sync_from_audio_engine();
        assert!(store.main_window_open.get_untracked());
        assert_eq!(store.main_window_focus_seq.get_untracked(), 1);

        store.audio.with(|a| a.shutdown());
        let _ = std::fs::remove_dir_all(&root);

        view()
            .test_id("settings-focus-seq-test-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn open_settings_window_bumps_focus_seq_when_already_open() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(1280.0),
            nsh_core::geometry::Points(800.0),
        );
        let root = nsh_engine::Root::of::<SettingsFocusSeqStoreTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.settings_focus_seq_test");
        let mut config = nsh_engine::EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = nsh_engine::Environment {
            window: viewport,
            ..nsh_engine::Environment::default()
        };
        let mut app =
            nsh_testing::Headless::start(config).expect("headless settings focus seq test starts");
        app.wait_for("id:settings-focus-seq-test-ok")
            .expect("settings focus seq assertions passed");
    }

    #[test]
    fn bounded_cache_evicts_least_recently_used_and_supports_retain() {
        let mut cache: BoundedCache<(String, String), i32> = BoundedCache::new(2);
        cache.insert(("yt".into(), "a".into()), 1);
        cache.insert(("yt".into(), "b".into()), 2);
        // Touch "a" so "b" becomes least recently used.
        assert_eq!(cache.get(&("yt".into(), "a".into())), Some(1));
        cache.insert(("bili".into(), "c".into()), 3);

        assert_eq!(cache.get(&("yt".into(), "b".into())), None);
        assert_eq!(cache.get(&("yt".into(), "a".into())), Some(1));
        assert_eq!(cache.get(&("bili".into(), "c".into())), Some(3));

        cache.retain(|k, _| k.0 != "yt");
        assert_eq!(cache.get(&("yt".into(), "a".into())), None);
        assert_eq!(cache.get(&("bili".into(), "c".into())), Some(3));
    }

    #[component]
    fn SwrCachesStoreTestApp() -> impl IntoElement {
        let root =
            std::env::temp_dir().join(format!("nsh-music-swr-caches-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);

        // 1. Catalog snapshot written to disk loads synchronously on select_source (browse_loading = false).
        let snap = SourceCatalogSnapshot {
            home: Browse {
                title: "YT Home".into(),
                sections: vec![nsh_music_core::model::Section {
                    title: "Quick Picks".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            playlists: vec![Playlist {
                id: "pl-1".into(),
                name: "Cached Playlist".into(),
                ..Default::default()
            }],
            liked_tracks: vec![Track {
                id: "t-liked".into(),
                source: "youtube-music".into(),
                name: "Liked Song".into(),
                ..Default::default()
            }],
            liked_more: true,
            ..Default::default()
        };
        let disk_path = catalog_snapshot_disk_path(&store.catalog_cache_dir.get(), "youtube-music");
        write_json_atomic(&disk_path, &snap);
        assert!(disk_path.is_file());

        // Loaded from disk -> fetched_at is None (not fresh), yet UI hydrates in 0ms with browse_loading == false.
        let loaded = store
            .load_catalog_snapshot("youtube-music")
            .expect("disk snapshot loads");
        assert!(!loaded.is_fresh());
        assert_eq!(loaded.home.title, "YT Home");

        // Mark fresh in memory and switch source -> 0ms instant hydration, browse_loading == false,
        // and skips re-running hydrate_active_source_async.
        let mut fresh_snap = loaded;
        fresh_snap.fetched_at = Some(Instant::now());
        store.catalog_snapshots.with(|m| {
            m.insert("youtube-music".into(), fresh_snap);
        });
        store.select_source("youtube-music");
        assert_eq!(store.active_source_id.get_untracked(), "youtube-music");
        assert!(!store.browse_loading.get_untracked());
        assert_eq!(
            store.home_data.with_untracked(|h| h.title.clone()),
            "YT Home"
        );
        assert_eq!(store.playlists.with_untracked(Vec::len), 1);
        assert!(store.liked_ids.with_untracked(|s| s.contains("t-liked")));
        assert!(store.liked_more.get_untracked());

        // 2. Detail SWR cache serves PlaylistDetail synchronously on route load & invalidates cleanly.
        let cached_pl = Playlist {
            id: "pl-1".into(),
            name: "Cached Playlist Detail".into(),
            ..Default::default()
        };
        store.playlist_detail_cache.with(|c| {
            c.insert(("youtube-music".into(), "pl-1".into()), cached_pl.clone());
        });
        store.load_data_for_route(&Route::PlaylistDetail { id: "pl-1".into() });
        assert_eq!(
            store
                .active_playlist
                .with_untracked(|p| p.as_ref().map(|x| x.name.clone())),
            Some("Cached Playlist Detail".into())
        );

        // Uncached detail clears stale active_playlist immediately instead of flashing previous playlist.
        store.load_data_for_route(&Route::PlaylistDetail {
            id: "pl-uncached".into(),
        });
        assert!(store.active_playlist.get_untracked().is_none());

        // Invalidating source snapshot removes disk file and detail cache entries for that source.
        store.invalidate_source_snapshot("youtube-music");
        assert!(!disk_path.exists());
        assert!(
            store
                .playlist_detail_cache
                .with(|c| c.get(&("youtube-music".into(), "pl-1".into())))
                .is_none()
        );

        // 3. In-memory lyrics cache hit resolves synchronously in load_track_extras (no spinner flash).
        let raw_lrc = "[00:01.00]Hello Cached Lyrics";
        let parsed = parse_lyrics(&nsh_music_core::model::Lyrics {
            lrc: raw_lrc.into(),
            ..Default::default()
        });
        store.lyrics_cache.with(|c| {
            c.insert(
                ("youtube-music".into(), "t-lrc".into()),
                (parsed, raw_lrc.into()),
            );
        });
        let track = Track {
            id: "t-lrc".into(),
            source: "youtube-music".into(),
            name: "Lyric Track".into(),
            ..Default::default()
        };
        store.load_track_extras(&track);
        assert!(!store.lyrics_loading.get_untracked());
        assert_eq!(store.lyrics.with_untracked(|l| l.lines.len()), 1);

        store.audio.with(|a| a.shutdown());
        let _ = std::fs::remove_dir_all(&root);

        view()
            .test_id("swr-caches-test-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn swr_catalog_detail_and_lyrics_caches_hydrate_synchronously() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(1280.0),
            nsh_core::geometry::Points(800.0),
        );
        let root = nsh_engine::Root::of::<SwrCachesStoreTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.swr_caches_test");
        let mut config = nsh_engine::EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = nsh_engine::Environment {
            window: viewport,
            ..nsh_engine::Environment::default()
        };
        let mut app =
            nsh_testing::Headless::start(config).expect("headless swr caches test starts");
        app.wait_for("id:swr-caches-test-ok")
            .expect("swr cache assertions passed");
    }

    #[component]
    fn SourceSwitchResetStoreTestApp() -> impl IntoElement {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-source-switch-reset-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);
        store.hydrate_active_source_sync();

        let demo_track = Track {
            id: "local-demo-track-1".into(),
            source: LocalMusicSource::SOURCE_ID.into(),
            name: "Local Demo Song".into(),
            duration: 18_000,
            url: "demo://local-demo-track-1?duration=18000".into(),
            ..Default::default()
        };

        // Populate playback, Now Playing, lyrics, comments, browse subpage, history, search, details, modal.
        store.play_track(demo_track.clone());
        let play_epoch = store.audio.with(|a| a.current_epoch());
        let play_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < play_deadline {
            let snap = store.audio.with(|a| a.snapshot());
            if snap.epoch == play_epoch && snap.status == PlaybackStatus::Playing {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        store.open_now_playing();
        store.set_now_playing_panel(NowPlayingPanel::Comments);
        store.stage_fullscreen.set(true);
        store.buffered_ms.set(4_200);
        store
            .current_artwork_uri
            .set(SharedString::from("file:///tmp/old-cover.png"));
        store
            .lyrics
            .set(parse_lyrics(&nsh_music_core::model::Lyrics {
                lrc: "[00:01.00]Old Source Lyric".into(),
                ..Default::default()
            }));
        store.comments.set(vec![Comment {
            id: "c1".into(),
            text: "Old comment".into(),
            ..Default::default()
        }]);
        store.comments_total.set(1);

        let browse_cat = Route::Browse {
            page: "old-charts".into(),
            title: "Old Charts".into(),
        };
        store.navigate(browse_cat.clone());
        store.navigate(Route::PlaylistDetail {
            id: "pl-old".into(),
        });
        assert!(store.go_back());
        assert_eq!(store.route.get_untracked(), browse_cat);
        assert!(store.can_go_back());
        assert!(store.can_go_forward());

        store.page_scrolled.set(true);
        store.mobile_drawer_open.set(true);
        store.browse_data.set(Browse {
            title: "Old Charts".into(),
            sections: vec![nsh_music_core::model::Section {
                title: "Old Chart Section".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        store.search_query.set("old query".into());
        store.sidebar_query.set("unsubmitted draft".into());
        store.search_error.set(Some("old error".into()));
        store.search_tab.set(SearchKind::Shows);
        store.search_suggestions.set(vec!["old hint".into()]);
        store.search_suggest_open.set(true);
        store.search_loading.set(true);
        store.search_loading_more.set(true);
        store.search_results.set(SearchResult {
            tracks: vec![demo_track.clone()],
            more: true,
            ..Default::default()
        });
        store.active_playlist.set(Some(Playlist {
            id: "pl-old".into(),
            name: "Old Playlist".into(),
            ..Default::default()
        }));
        store.active_album.set(Some(AlbumPage::default()));
        store.active_artist.set(Some(ArtistPage::default()));
        store.active_show.set(Some(ShowPage::default()));
        store.remote_devices.set(vec![RemoteDevice {
            id: "dev-1".into(),
            name: "Speaker".into(),
            active: true,
        }]);
        store.active_remote_device.set(Some("dev-1".into()));
        store.open_modal(ActiveModal::SourceSwitcher);

        // 1. Re-selecting the SAME active source is a strict no-op (closes only SourceSwitcher).
        store.select_source(LocalMusicSource::SOURCE_ID);
        assert_eq!(store.source_gen.get_untracked(), 0);
        assert_eq!(store.active_modal.get_untracked(), ActiveModal::None);
        assert_eq!(store.route.get_untracked(), browse_cat);
        assert!(store.is_playing.get_untracked());
        assert_eq!(
            store
                .current_track
                .with_untracked(|t| t.as_ref().map(|x| x.id.clone())),
            Some("local-demo-track-1".into())
        );
        assert!(store.now_playing_open.get_untracked());
        assert_eq!(store.search_query.get_untracked(), "old query");
        assert!(store.active_playlist.get_untracked().is_some());

        // 2. Switching to a DIFFERENT source resets playback, browse/route/history, search, details, and modals.
        let (web_tx, web_rx) = std::sync::mpsc::sync_channel(1);
        store.active_web_sign_in.with(|slot| {
            *slot.lock().unwrap() = Some(web_tx);
        });
        store.open_modal(ActiveModal::WebSignIn {
            source_id: LocalMusicSource::SOURCE_ID.into(),
            url: "https://example.com/login".into(),
            title: "Sign In".into(),
            cookies_of: None,
            until: Vec::new(),
            user_agent: None,
            allow_manual_cookie: false,
        });

        // Pre-populate a fresh snapshot for youtube-music so select_source stays deterministic offline.
        store.catalog_snapshots.with(|map| {
            map.insert(
                "youtube-music".into(),
                SourceCatalogSnapshot {
                    home: Browse {
                        title: "YT Fresh Home".into(),
                        sections: vec![nsh_music_core::model::Section {
                            title: "YT Picks".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    fetched_at: Some(Instant::now()),
                    ..Default::default()
                },
            );
        });

        store.select_source("youtube-music");
        let switch_epoch = store.audio.with(|a| a.current_epoch());

        // Immediate poll must NOT resurrect stale old-source playback while ClearQueue settles.
        store.sync_from_audio_engine();

        assert_eq!(store.active_source_id.get_untracked(), "youtube-music");
        assert_eq!(store.source_gen.get_untracked(), 1);
        assert_eq!(store.route.get_untracked(), Route::Home);
        assert_eq!(store.nav_history.get_untracked(), vec![Route::Home]);
        assert!(store.nav_forward.get_untracked().is_empty());
        assert!(!store.page_scrolled.get_untracked());
        assert!(!store.mobile_drawer_open.get_untracked());
        assert_eq!(store.active_modal.get_untracked(), ActiveModal::None);
        assert!(
            web_rx
                .try_recv()
                .expect("web sign-in responder cancelled on switch")
                .expect("Ok result")
                .cancelled
        );

        assert!(!store.is_playing.get_untracked());
        assert_eq!(
            store.playback_status.get_untracked(),
            PlaybackStatus::Stopped
        );
        assert!(store.current_track.get_untracked().is_none());
        assert!(store.queue.get_untracked().is_empty());
        assert!(store.current_index.get_untracked().is_none());
        assert_eq!(store.position_ms.get_untracked(), 0);
        assert_eq!(store.duration_ms.get_untracked(), 0);
        assert_eq!(store.buffered_ms.get_untracked(), 0);
        assert!(store.current_artwork_uri.get_untracked().is_empty());
        assert_eq!(
            store.current_accent.get_untracked(),
            theme::default_artwork_accent()
        );
        assert!(store.lyrics.with_untracked(|l| l.lines.is_empty()));
        assert!(store.active_lyric.get_untracked().is_none());
        assert!(store.comments.get_untracked().is_empty());
        assert_eq!(store.comments_total.get_untracked(), 0);
        assert!(!store.now_playing_open.get_untracked());
        assert!(!store.stage_fullscreen.get_untracked());
        assert_eq!(
            store.now_playing_panel.get_untracked(),
            store.preferred_lyrics_panel()
        );
        assert!(
            store
                .audio
                .with(|a| a.remote_controller().metadata().track_id.is_empty())
        );
        let settle_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < settle_deadline {
            if store.audio.with(|a| a.snapshot().epoch) == switch_epoch {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        store.sync_from_audio_engine();
        assert!(!store.is_playing.get_untracked());
        assert!(
            store
                .audio
                .with(|a| a.remote_controller().metadata().track_id.is_empty())
        );
        store.session.with(|s| {
            assert_eq!(s.active_source_id, "youtube-music");
            assert!(s.queue.is_empty());
            assert!(s.current_index.is_none());
            assert_eq!(s.position_ms, 0);
        });

        assert!(store.search_query.get_untracked().is_empty());
        assert!(store.sidebar_query.get_untracked().is_empty());
        assert!(store.search_error.get_untracked().is_none());
        assert_eq!(store.search_tab.get_untracked(), SearchKind::Tracks);
        assert!(store.search_results.with_untracked(|r| r.tracks.is_empty()));
        assert!(store.search_suggestions.get_untracked().is_empty());
        assert!(!store.search_suggest_open.get_untracked());
        assert!(!store.search_loading.get_untracked());
        assert!(!store.search_loading_more.get_untracked());
        assert!(store.active_playlist.get_untracked().is_none());
        assert!(store.active_album.get_untracked().is_none());
        assert!(store.active_artist.get_untracked().is_none());
        assert!(store.active_show.get_untracked().is_none());
        assert!(store.remote_devices.get_untracked().is_empty());
        assert!(store.active_remote_device.get_untracked().is_none());
        assert_eq!(
            store.browse_data.with_untracked(|b| b.title.clone()),
            "YT Fresh Home"
        );

        // 3. Switching while on SettingsDetail(Plugins) keeps SettingsDetail and resets history cleanly.
        store.navigate(Route::Browse {
            page: "yt-moods".into(),
            title: "Moods".into(),
        });
        store.navigate(Route::Settings);
        store.navigate(Route::SettingsDetail(SettingsSection::Plugins));
        store.set_now_playing_panel(NowPlayingPanel::Podcast);
        store.select_source(LocalMusicSource::SOURCE_ID);

        assert_eq!(
            store.active_source_id.get_untracked(),
            LocalMusicSource::SOURCE_ID
        );
        assert_eq!(store.source_gen.get_untracked(), 2);
        assert_eq!(
            store.route.get_untracked(),
            Route::SettingsDetail(SettingsSection::Plugins)
        );
        assert_eq!(
            store.nav_history.get_untracked(),
            vec![
                Route::Settings,
                Route::SettingsDetail(SettingsSection::Plugins)
            ]
        );
        assert!(store.nav_forward.get_untracked().is_empty());
        assert_eq!(
            store.now_playing_panel.get_untracked(),
            store.preferred_lyrics_panel()
        );
        assert_ne!(
            store.home_data.with_untracked(|h| h.title.clone()),
            "YT Fresh Home",
            "switching back to local must replace previous source's home_data immediately"
        );
        assert_ne!(
            store.browse_data.with_untracked(|b| b.title.clone()),
            "YT Fresh Home"
        );
        assert!(!store.browse_loading.get_untracked());
        // Back from SettingsDetail lands on Settings and has no old-source Browse entry beneath it.
        assert!(store.go_back());
        assert_eq!(store.route.get_untracked(), Route::Settings);
        assert!(!store.can_go_back());

        store.audio.with(|a| a.shutdown());
        let _ = std::fs::remove_dir_all(&root);

        view()
            .test_id("source-switch-reset-test-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn source_switch_resets_browsing_playback_and_preserves_noop_and_settings() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(1280.0),
            nsh_core::geometry::Points(800.0),
        );
        let root = nsh_engine::Root::of::<SourceSwitchResetStoreTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.source_switch_reset_test");
        let mut config = nsh_engine::EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = nsh_engine::Environment {
            window: viewport,
            ..nsh_engine::Environment::default()
        };
        let mut app =
            nsh_testing::Headless::start(config).expect("headless source switch reset test starts");
        app.wait_for("id:source-switch-reset-test-ok")
            .expect("source switch reset assertions passed");
    }

    #[test]
    fn infer_audio_ext_handles_mime_parameters_and_aliases() {
        assert_eq!(
            infer_audio_ext("audio/mpeg", "https://cdn.example/stream"),
            "mp3"
        );
        assert_eq!(
            infer_audio_ext("audio/mp4; codecs=\"mp4a.40.2\"", "https://cdn.example/s"),
            "m4a"
        );
        assert_eq!(infer_audio_ext("audio/x-m4a", ""), "m4a");
        assert_eq!(infer_audio_ext("audio/x-flac; charset=binary", ""), "flac");
        assert_eq!(infer_audio_ext("audio/x-wav", ""), "wav");
        assert_eq!(infer_audio_ext("audio/aac", ""), "aac");
        assert_eq!(infer_audio_ext("audio/opus", ""), "opus");
        assert_eq!(
            infer_audio_ext(
                "application/octet-stream",
                "https://cdn.example/track.flac?token=1"
            ),
            "flac"
        );
        assert_eq!(infer_audio_ext("", "https://cdn.example/no-ext"), "mp3");
    }

    #[test]
    fn download_track_to_sandbox_streams_across_redirects_writes_lrc_and_scans_local_library() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        fn build_minimal_wav() -> Vec<u8> {
            let sample_rate: u32 = 8000;
            let num_samples: u32 = 800; // 100ms mono 16-bit PCM
            let data_bytes = num_samples * 2;
            let mut wav = Vec::with_capacity(44 + data_bytes as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            wav.extend_from_slice(b"WAVE");
            wav.extend_from_slice(b"fmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
            wav.extend_from_slice(&1u16.to_le_bytes()); // Mono
            wav.extend_from_slice(&sample_rate.to_le_bytes());
            wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            wav.resize(44 + data_bytes as usize, 0u8);
            wav
        }

        let wav_bytes = build_minimal_wav();
        let wav_expected = wav_bytes.clone();

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback download server");
        let port = listener.local_addr().unwrap().port();
        let server_thread = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                let mut req_buf = [0u8; 4096];
                let n = conn.read(&mut req_buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                let has_referer = req_str.lines().any(|l| {
                    l.to_ascii_lowercase()
                        .starts_with("referer: https://lx.example/")
                });
                if first_line.starts_with("GET /start ") {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/audio-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = conn.write_all(resp.as_bytes());
                } else if first_line.starts_with("GET /audio-stream ") && has_referer {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/x-wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        wav_bytes.len()
                    );
                    let _ = conn.write_all(head.as_bytes());
                    let _ = conn.write_all(&wav_bytes);
                } else {
                    let resp =
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = conn.write_all(resp.as_bytes());
                }
                let _ = conn.flush();
            }
        });

        struct MockDownloadSource {
            stream_url: String,
        }
        impl MusicSource for MockDownloadSource {
            fn info(&self) -> SourceInfo {
                SourceInfo {
                    id: "lx-mock".into(),
                    name: "LX Mock".into(),
                    ..SourceInfo::default()
                }
            }
            fn can(&self, what: &str) -> bool {
                matches!(what, "stream" | "lyrics")
            }
            fn request_headers_for(&self, _url: &str, kind: RequestKind) -> Vec<(String, String)> {
                if kind == RequestKind::Audio {
                    vec![("Referer".into(), "https://lx.example/".into())]
                } else {
                    Vec::new()
                }
            }
            fn stream(
                &self,
                _id: &str,
                quality: Quality,
            ) -> Result<nsh_music_core::model::StreamInfo, SourceError> {
                Ok(nsh_music_core::model::StreamInfo {
                    url: self.stream_url.clone(),
                    media_type: String::new(),
                    quality: quality.as_str().to_owned(),
                    ..nsh_music_core::model::StreamInfo::default()
                })
            }
            fn lyrics(&self, _id: &str) -> Result<nsh_music_core::model::Lyrics, SourceError> {
                Ok(nsh_music_core::model::Lyrics {
                    lrc: "[00:01.00]Sandbox downloaded lyric".into(),
                    ..nsh_music_core::model::Lyrics::default()
                })
            }
        }

        let root = std::env::temp_dir().join(format!(
            "nsh-music-sandbox-download-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let paths = sandbox_paths_from_root(&root);
        let audio_cache =
            nsh_music_audio::AudioCache::with_dir(paths.audio_cache_dir.clone(), 8 * 1024 * 1024)
                .expect("init audio cache");

        let src = MockDownloadSource {
            stream_url: format!("http://127.0.0.1:{port}/start"),
        };
        let track = Track {
            id: "wy:12345".into(),
            source: "lx-mock".into(),
            name: "Sunny Day".into(),
            artists: vec![nsh_music_core::model::Artist {
                id: "a1".into(),
                name: "Jay".into(),
                ..nsh_music_core::model::Artist::default()
            }],
            ..Track::default()
        };

        let saved_path = download_track_to_sandbox_blocking(
            &track,
            "lx-mock",
            &src,
            Quality::Lossless,
            &PluginProxyConfig::direct(),
            &audio_cache,
            &paths.downloads_dir,
            &paths.lyrics_cache_dir,
            None,
        )
        .expect("sandbox download succeeds across redirect with preserved Referer");

        assert!(saved_path.starts_with(&paths.downloads_dir));
        assert_eq!(
            saved_path.file_name().and_then(|n| n.to_str()),
            Some("Sunny Day - Jay.wav")
        );
        assert_eq!(std::fs::read(&saved_path).unwrap(), wav_expected);

        let sidecar = saved_path.with_extension("lrc");
        assert!(sidecar.is_file(), "sidecar .lrc must be written");
        assert_eq!(
            std::fs::read_to_string(&sidecar).unwrap(),
            "[00:01.00]Sandbox downloaded lyric"
        );

        // No leftover .part files inside sandbox downloads directory.
        let leftover_parts = std::fs::read_dir(&paths.downloads_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("part"))
            .count();
        assert_eq!(leftover_parts, 0);

        // LocalMusicSource scans sandbox downloads directory and loads both the track & sidecar lyrics.
        let local = LocalMusicSource::with_storage(
            vec![paths.downloads_dir.clone()],
            paths.local_covers_dir.clone(),
            Some(paths.local_library_path.clone()),
        );
        let tracks = local.all_tracks();
        assert_eq!(tracks.len(), 1);
        let scanned_lyrics = local.lyrics(&tracks[0].id).expect("read sidecar lyrics");
        assert!(scanned_lyrics.lrc.contains("Sandbox downloaded lyric"));

        let _ = server_thread.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[component]
    fn WindowPopupIsolationTestApp() -> impl IntoElement {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-window-popup-isolation-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);

        // 1. Settings closed -> toasts targeting Settings fall back cleanly to Main.
        store.toasts.error_in(SETTINGS_WINDOW_ID, "Fallback error");
        assert_eq!(store.toasts.visible_in(MAIN_WINDOW_ID).len(), 1);
        assert!(store.toasts.visible_in(SETTINGS_WINDOW_ID).is_empty());
        store.toasts.clear_window(MAIN_WINDOW_ID);

        // 2. Open Settings window -> Settings and Main toast channels stay completely isolated.
        store.open_settings_window(SettingsSection::About);
        assert_eq!(store.focused_window.get_untracked(), AppWindow::Settings);

        with_window_scope(Some(SharedString::from(SETTINGS_WINDOW_ID)), || {
            store.toasts.error("Rate limit exceeded");
        });
        assert_eq!(store.toasts.visible_in(SETTINGS_WINDOW_ID).len(), 1);
        assert_eq!(
            store.toasts.visible_in(SETTINGS_WINDOW_ID)[0]
                .message
                .as_ref(),
            "Rate limit exceeded"
        );
        assert!(
            store.toasts.visible_in(MAIN_WINDOW_ID).is_empty(),
            "Settings toast must never duplicate into Main channel"
        );

        with_window_scope(Some(SharedString::from(MAIN_WINDOW_ID)), || {
            store.toasts.info("Queued track");
        });
        assert_eq!(store.toasts.visible_in(MAIN_WINDOW_ID).len(), 1);
        assert_eq!(
            store.toasts.visible_in(MAIN_WINDOW_ID)[0].message.as_ref(),
            "Queued track"
        );
        assert_eq!(
            store.toasts.visible_in(SETTINGS_WINDOW_ID).len(),
            1,
            "Main toast must never duplicate into Settings channel"
        );

        // 3. Modal opened in Settings belongs strictly to Settings; closing Settings clears it
        //    and clears Settings toasts without disturbing Main toasts.
        with_window_scope(Some(SharedString::from(SETTINGS_WINDOW_ID)), || {
            store.open_modal(ActiveModal::InstallPlugin);
        });
        assert!(store.modal_belongs_to(AppWindow::Settings));
        assert!(!store.modal_belongs_to(AppWindow::Main));

        // Closing modal from Main must NOT close Settings' modal.
        store.close_modal_in(AppWindow::Main);
        assert!(store.modal_belongs_to(AppWindow::Settings));

        store.close_settings_window();
        assert_eq!(store.active_modal.get_untracked(), ActiveModal::None);
        assert!(store.toasts.visible_in(SETTINGS_WINDOW_ID).is_empty());
        assert_eq!(store.toasts.visible_in(MAIN_WINDOW_ID).len(), 1);
        assert_eq!(store.focused_window.get_untracked(), AppWindow::Main);

        // 4. Re-open Settings, open a modal in Main -> closing Settings leaves Main's modal intact.
        store.open_settings_window(SettingsSection::General);
        with_window_scope(Some(SharedString::from(MAIN_WINDOW_ID)), || {
            store.open_modal(ActiveModal::InstallPlugin);
        });
        assert!(store.modal_belongs_to(AppWindow::Main));
        assert!(!store.modal_belongs_to(AppWindow::Settings));
        store.close_settings_window();
        assert_eq!(
            store.active_modal.get_untracked(),
            ActiveModal::InstallPlugin
        );
        assert!(store.modal_belongs_to(AppWindow::Main));

        store.audio.with(|a| a.shutdown());
        let _ = std::fs::remove_dir_all(&root);

        view()
            .test_id("window-popup-isolation-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn desktop_toasts_and_modals_stay_isolated_per_window() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(1280.0),
            nsh_core::geometry::Points(800.0),
        );
        let root = nsh_testing::windowed_root::<WindowPopupIsolationTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.test");
        let env = nsh_engine::Environment {
            window: viewport,
            os: nsh_core::platform::Os::MacOs,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..nsh_engine::Environment::default()
        };
        let mut config = nsh_engine::EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = env;

        let mut app = nsh_testing::Headless::start(config).expect("start popup isolation test");
        app.wait_for("id:window-popup-isolation-ok").unwrap();
    }

    #[component]
    fn ExternalInterruptUiSyncTestApp() -> impl IntoElement {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-external-interrupt-ui-sync-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);

        let wav_path = root.join("external-interrupt-test.wav");
        {
            let sample_rate: u32 = 8_000;
            let num_samples: u32 = sample_rate * 3;
            let data_bytes: u32 = num_samples * 2;
            let mut wav = Vec::with_capacity(44 + data_bytes as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            wav.extend_from_slice(b"WAVE");
            wav.extend_from_slice(b"fmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
            wav.extend_from_slice(&1u16.to_le_bytes()); // Mono
            wav.extend_from_slice(&sample_rate.to_le_bytes());
            wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            wav.resize(44 + data_bytes as usize, 0u8);
            std::fs::write(&wav_path, &wav).expect("write test wav");
        }

        let track = Track {
            id: "ext-int-1".into(),
            source: LocalMusicSource::SOURCE_ID.into(),
            name: "External Interrupt Track".into(),
            duration: 3_000,
            local_path: wav_path.to_string_lossy().into_owned(),
            ..Track::default()
        };
        store.play_track(track);

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            store.sync_from_audio_engine();
            if store.playback_status.get_untracked() == PlaybackStatus::Playing
                && store.is_playing.get_untracked()
            {
                let snap = store.audio.with(|a| a.snapshot());
                if snap.status == PlaybackStatus::Playing {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(store.is_playing.get_untracked());
        assert_eq!(
            store.playback_status.get_untracked(),
            PlaybackStatus::Playing
        );

        // External audio interrupts playback via RemoteController/AudioOutputEvent.
        store.audio.with(|a| {
            a.remote_controller()
                .dispatch_output_event(nsh_music_audio::AudioOutputEvent::SystemStop);
        });
        let pause_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < pause_deadline {
            store.sync_from_audio_engine();
            if !store.is_playing.get_untracked()
                && store.playback_status.get_untracked() == PlaybackStatus::Paused
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !store.is_playing.get_untracked(),
            "UI is_playing must immediately become false after external SystemStop"
        );
        assert_eq!(
            store.playback_status.get_untracked(),
            PlaybackStatus::Paused
        );

        // Simulate optimistic UI drift where UI shows Playing while engine snapshot stayed Paused
        // (same snapshot as `last_snapshot`) and the optimistic window has expired -> sync must reconcile.
        store.is_playing.set(true);
        store.playback_status.set(PlaybackStatus::Playing);
        store
            .pending_play_intent
            .replace(Some((true, Instant::now() - Duration::from_secs(1))));
        store.sync_from_audio_engine();
        assert!(
            !store.is_playing.get_untracked(),
            "expired optimistic UI playing state must reconcile back to engine Paused"
        );
        assert_eq!(
            store.playback_status.get_untracked(),
            PlaybackStatus::Paused
        );

        store.audio.with(|a| a.shutdown());
        let _ = std::fs::remove_dir_all(&root);

        view()
            .test_id("external-interrupt-ui-sync-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn store_reconciles_ui_state_after_external_audio_interrupt() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(1280.0),
            nsh_core::geometry::Points(800.0),
        );
        let root = nsh_testing::windowed_root::<ExternalInterruptUiSyncTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.test");
        let env = nsh_engine::Environment {
            window: viewport,
            os: nsh_core::platform::Os::MacOs,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..nsh_engine::Environment::default()
        };
        let mut config = nsh_engine::EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = env;

        let mut app = nsh_testing::Headless::start(config).expect("start external interrupt test");
        app.wait_for("id:external-interrupt-ui-sync-ok").unwrap();
    }

    #[component]
    fn PluginUpdateLifecycleTestApp() -> impl IntoElement {
        use std::io::{Cursor, Read as _, Write as _};
        use zip::ZipWriter;
        use zip::write::SimpleFileOptions;

        let root = std::env::temp_dir().join(format!(
            "nsh-music-plugin-update-lifecycle-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);

        let make_plugin_zip = |version: &str, hosts: &[&str]| -> Vec<u8> {
            let mut buf = Cursor::new(Vec::new());
            {
                let mut zw = ZipWriter::new(&mut buf);
                let opts = SimpleFileOptions::default();
                let manifest = serde_json::json!({
                    "id": "demo-gh-plugin",
                    "name": "Demo GH Plugin",
                    "version": version,
                    "main": "index.js",
                    "permissions": { "network": hosts }
                });
                zw.start_file("pkg/plugin.json", opts).unwrap();
                zw.write_all(manifest.to_string().as_bytes()).unwrap();
                zw.start_file("pkg/index.js", opts).unwrap();
                zw.write_all(
                    format!(
                        "export const version = '{version}'; export async function search() {{ return {{ tracks: [] }}; }}"
                    )
                    .as_bytes(),
                )
                .unwrap();
                zw.finish().unwrap();
            }
            buf.into_inner()
        };

        // 1. Install v1.0.0 from GitHub origin and store custom user data inside plugin data dir.
        let zip_v1 = make_plugin_zip("1.0.0", &["api.demo.test"]);
        let mgr = store.plugin_manager();
        mgr.installer()
            .install_from_zip_bytes(
                &zip_v1,
                nsh_music_plugin::InstallSource::GitHubRepo {
                    owner: "alice".to_owned(),
                    repo: "demo-gh-plugin".to_owned(),
                    git_ref: "v1.0.0".to_owned(),
                },
            )
            .expect("install v1");
        let _ = mgr.load_all();
        let data_file = mgr
            .data_dir()
            .join("demo-gh-plugin")
            .join("user-state.json");
        std::fs::create_dir_all(data_file.parent().unwrap()).unwrap();
        std::fs::write(&data_file, br#"{"token":"keep-me"}"#).unwrap();
        store.refresh_sources();
        assert_eq!(store.plugins.with_untracked(Vec::len), 1);
        assert!(store.has_github_plugins());

        // 2. Verify 24h auto-check cooldown math.
        assert!(store.is_plugin_auto_check_due(1_700_000_000));
        store.settings.update(|s| {
            s.plugins_checked_at = 1_700_000_000;
        });
        assert!(!store.is_plugin_auto_check_due(1_700_000_000 + 3600));
        assert!(store.is_plugin_auto_check_due(1_700_000_000 + PLUGIN_UPDATE_CHECK_INTERVAL_SECS));

        // 3. Exercise manual check result states: Failed -> UpToDate -> Newer v1.1.0.
        store.apply_manual_plugin_check_result("demo-gh-plugin", "v1.0.0", Err(()));
        assert_eq!(
            store
                .plugin_check_states
                .with_untracked(|m| m.get("demo-gh-plugin").copied()),
            Some(PluginUpdateCheckState::Failed)
        );

        store.apply_manual_plugin_check_result(
            "demo-gh-plugin",
            "v1.0.0",
            Ok(PluginRelease {
                repo: "alice/demo-gh-plugin".to_owned(),
                version: "v1.0.0".to_owned(),
                archive_url: "http://127.0.0.1:1/unused.zip".to_owned(),
            }),
        );
        assert_eq!(
            store
                .plugin_check_states
                .with_untracked(|m| m.get("demo-gh-plugin").copied()),
            Some(PluginUpdateCheckState::UpToDate)
        );
        assert_eq!(store.available_plugin_update_count(), 0);

        // Start a local mock HTTP server serving v1.1.0 (same permissions) and v2.0.0 (expanded permissions).
        let zip_v11 = make_plugin_zip("1.1.0", &["api.demo.test"]);
        let zip_v20 = make_plugin_zip("2.0.0", &["api.demo.test", "cdn.demo.test"]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock zip server");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_srv.load(Ordering::Acquire) {
                    break;
                }
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let payload = if req.contains("v2.0.0") {
                    &zip_v20
                } else {
                    &zip_v11
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(payload);
            }
        });

        // 4. Record discovered v1.1.0 release -> persisted in settings & cached in plugin_found_releases.
        let rel_v11 = PluginRelease {
            repo: "alice/demo-gh-plugin".to_owned(),
            version: "v1.1.0".to_owned(),
            archive_url: format!("http://{addr}/v1.1.0.zip"),
        };
        store.apply_manual_plugin_check_result("demo-gh-plugin", "v1.0.0", Ok(rel_v11.clone()));
        assert_eq!(store.available_plugin_update_count(), 1);
        assert_eq!(
            store
                .settings
                .with_untracked(|s| s.plugin_updates.get("demo-gh-plugin").cloned()),
            Some("v1.1.0".to_owned())
        );

        // Stage v1.1.0 (unchanged permissions) and apply directly via `apply_staged` / `finish_plugin_installed`:
        // verify permission check does NOT ask for more and does NOT open ConfirmPluginInstall.
        let had_v1 = store
            .plugins
            .with_untracked(|list| list[0].permissions.clone());
        let pending_v11 = mgr.stage_from_release(&rel_v11).expect("stage v1.1.0");
        assert!(
            !permissions_expanded(&had_v1, &pending_v11.permissions),
            "unchanged permissions must install silently without confirmation modal"
        );
        let meta_v11 = mgr
            .apply_staged(&pending_v11, Some(true))
            .expect("apply v1.1.0");
        store.finish_plugin_installed(&meta_v11.id, &meta_v11.name, true);
        assert_eq!(store.active_modal.get_untracked(), ActiveModal::None);
        assert_eq!(store.available_plugin_update_count(), 0);
        assert_eq!(
            store.plugins.with_untracked(|list| list[0].version.clone()),
            "1.1.0"
        );
        assert_eq!(
            std::fs::read_to_string(&data_file).unwrap(),
            r#"{"token":"keep-me"}"#,
            "plugin data directory must be preserved across updates"
        );

        // 5. Discover v2.0.0 with expanded permissions -> `proceed_with_staged_plugin_update`
        // MUST open `ConfirmPluginInstall` instead of installing silently.
        let rel_v20 = PluginRelease {
            repo: "alice/demo-gh-plugin".to_owned(),
            version: "v2.0.0".to_owned(),
            archive_url: format!("http://{addr}/v2.0.0.zip"),
        };
        store.apply_manual_plugin_check_result("demo-gh-plugin", "v1.1.0", Ok(rel_v20.clone()));
        assert_eq!(store.available_plugin_update_count(), 1);
        let had_v11 = store
            .plugins
            .with_untracked(|list| list[0].permissions.clone());
        let pending_v20 = mgr.stage_from_release(&rel_v20).expect("stage v2.0.0");
        assert!(permissions_expanded(&had_v11, &pending_v20.permissions));
        store.proceed_with_staged_plugin_update("demo-gh-plugin", had_v11, true, pending_v20);
        assert!(
            matches!(
                store.active_modal.get_untracked(),
                ActiveModal::ConfirmPluginInstall { ref pending }
                    if pending.id == "demo-gh-plugin" && pending.is_update && pending.version == "2.0.0"
            ),
            "expanded permissions must prompt ConfirmPluginInstall modal"
        );
        if let ActiveModal::ConfirmPluginInstall { pending } = store.active_modal.get_untracked() {
            mgr.cancel_staged(&pending);
            store.close_modal();
        }

        // 6. Uninstalling clears persisted `plugin_updates`.
        store.uninstall_plugin("demo-gh-plugin");
        assert_eq!(store.available_plugin_update_count(), 0);
        assert!(
            store
                .settings
                .with_untracked(|s| s.plugin_updates.is_empty())
        );

        store.audio.with(|a| a.shutdown());
        mgr.shutdown_all();
        stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);

        view()
            .test_id("plugin-update-lifecycle-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn store_plugin_update_lifecycle_aligned_with_mygo_music() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(1280.0),
            nsh_core::geometry::Points(800.0),
        );
        let root = nsh_testing::windowed_root::<PluginUpdateLifecycleTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.test");
        let env = nsh_engine::Environment {
            window: viewport,
            os: nsh_core::platform::Os::MacOs,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..nsh_engine::Environment::default()
        };
        let mut config = nsh_engine::EngineConfig::new(root);
        config.viewport = viewport;
        config.environment = env;

        let mut app =
            nsh_testing::Headless::start(config).expect("start plugin update lifecycle test");
        app.wait_for("id:plugin-update-lifecycle-ok").unwrap();
    }

    #[test]
    fn mobile_mini_player_hides_on_settings_routes_and_route_depths_match_hierarchy() {
        for music_route in [
            Route::Home,
            Route::Browse {
                page: String::new(),
                title: String::new(),
            },
            Route::Browse {
                page: "charts".into(),
                title: "Charts".into(),
            },
            Route::Library,
            Route::Liked,
            Route::Search,
            Route::PlaylistDetail { id: "pl1".into() },
            Route::AlbumDetail { id: "al1".into() },
            Route::ArtistDetail { id: "ar1".into() },
        ] {
            assert!(
                AppStore::shows_mobile_mini_player(&music_route),
                "expected mini-player visible on {music_route:?}"
            );
        }

        for settings_route in [
            Route::Settings,
            Route::SettingsDetail(SettingsSection::Plugins),
            Route::SettingsDetail(SettingsSection::General),
            Route::Plugins,
            Route::PluginDetail {
                id: "bilibili".into(),
            },
        ] {
            assert!(
                !AppStore::shows_mobile_mini_player(&settings_route),
                "expected mini-player hidden on {settings_route:?}"
            );
        }

        assert_eq!(AppStore::phone_route_depth(&Route::Home), 0);
        assert_eq!(AppStore::phone_route_depth(&Route::Settings), 0);
        assert_eq!(
            AppStore::phone_route_depth(&Route::SettingsDetail(SettingsSection::Plugins)),
            1
        );
        assert_eq!(
            AppStore::phone_route_depth(&Route::PluginDetail {
                id: "bilibili".into()
            }),
            2
        );
    }

    #[test]
    fn load_or_backup_corrupt_preserves_unreadable_json_before_defaulting() {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-corrupt-backup-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let settings_path = root.join("settings.json");
        std::fs::write(&settings_path, "{broken json").unwrap();

        let loaded = load_or_backup_corrupt(&settings_path, AppSettings::load_from);
        assert_eq!(loaded, AppSettings::default());
        let backups: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("settings.json.corrupt-") && n.ends_with(".bak"))
            .collect();
        assert_eq!(
            backups.len(),
            1,
            "expected 1 corrupt backup, got {backups:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(&backups[0])).unwrap(),
            "{broken json"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[component]
    fn StorageRootOverrideTestApp() -> impl IntoElement {
        let store = AppStore::new();
        let root = nsh_core::element::engine_context::<StorageRootOverride>()
            .expect("StorageRootOverride injected")
            .0
            .clone();

        assert_eq!(store.settings_path.get(), root.join("settings.json"));
        assert_eq!(store.session_path.get(), root.join("session.json"));
        assert_eq!(
            store.plugin_mgr.with(|m| m.plugins_dir().to_path_buf()),
            root.join("plugins")
        );
        assert_eq!(
            store.plugin_mgr.with(|m| m.data_dir().to_path_buf()),
            root.join("plugin-data")
        );
        assert_eq!(
            store.audio.with(|a| a.cache().cache_dir().to_path_buf()),
            root.join("audio-cache")
        );
        assert_eq!(
            store.artwork.get().cache_dir().to_path_buf(),
            root.join("artwork-cache")
        );
        assert_eq!(store.lyrics_cache_dir.get(), root.join("lyrics-cache"));
        assert_eq!(store.catalog_cache_dir.get(), root.join("catalog-cache"));
        assert_eq!(store.downloads_dir(), root.join("downloads"));

        store.audio.with(|a| a.shutdown());

        view()
            .test_id("storage-root-override-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn storage_root_override_isolates_all_app_store_paths() {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-storage-root-override-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(400.0),
            nsh_core::geometry::Points(300.0),
        );
        let app_root = nsh_engine::Root::of::<StorageRootOverrideTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.storage_override_test");
        let mut config = nsh_engine::EngineConfig::new(app_root);
        config.viewport = viewport;
        config.data_dir = Some(root.clone());
        config.context = config.context.with(StorageRootOverride(root.clone()));
        config.environment = nsh_engine::Environment {
            window: viewport,
            ..nsh_engine::Environment::default()
        };

        let mut app =
            nsh_testing::Headless::start(config).expect("headless storage override test starts");
        app.wait_for("id:storage-root-override-ok")
            .expect("StorageRootOverride assertions passed");
        drop(app);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[component]
    fn UpgradeRetentionTestApp() -> impl IntoElement {
        let store = AppStore::new();
        let root = nsh_core::element::engine_context::<StorageRootOverride>()
            .expect("StorageRootOverride injected")
            .0
            .clone();

        // 1. Settings migrated cleanly from v0.1.4 schema with user preferences preserved.
        store.settings.with_untracked(|s| {
            assert_eq!(s.cache_max_mb, 2048);
            assert_eq!(s.locale, Locale::En);
            assert_eq!(s.theme_mode, ThemeMode::Dark);
            assert_eq!(
                s.prefetch_count,
                nsh_music_core::settings::DEFAULT_PREFETCH_COUNT
            );
        });

        // 2. Installed user plugin survived container relocation with zero extra/fixture plugins.
        let loaded_ids: Vec<String> = store
            .plugin_mgr
            .with(|m| m.plugins().into_iter().map(|p| p.id).collect());
        assert_eq!(loaded_ids, vec!["kept-plugin".to_owned()]);
        let plugin = store
            .plugin_mgr
            .with(|m| m.get("kept-plugin"))
            .expect("kept-plugin loaded");
        assert_eq!(
            plugin.setting("scriptUrls"),
            "https://example.invalid/source.js"
        );
        assert_eq!(
            plugin.home().expect("plugin home").title,
            "Kept User Session: tok-42"
        );

        // 3. Active source, liked tracks, and recent searches survived intact.
        assert_eq!(store.active_source_id.get_untracked(), "kept-plugin");
        assert_eq!(
            store.recent_searches.get_untracked(),
            vec!["my favorite song".to_owned()]
        );
        store.session.with(|sess| {
            assert_eq!(sess.liked_tracks.len(), 1);
            assert_eq!(sess.liked_tracks[0].id, "fav-1");
            assert_eq!(sess.liked_tracks[0].name, "Saved Favorite");
        });

        // 4. Existing caches on disk were not cleared during startup.
        assert!(root.join("audio-cache/kept.audio").is_file());
        assert!(root.join("artwork-cache/kept.jpg").is_file());
        assert!(root.join("lyrics-cache/kept.json").is_file());
        assert!(root.join("catalog-cache/kept.json").is_file());

        store.audio.with(|a| a.shutdown());

        view()
            .test_id("upgrade-retention-ok")
            .w(px(120.0))
            .h(px(40.0))
            .child(text("ok"))
    }

    #[test]
    fn upgrade_preserves_settings_session_plugins_favorites_and_caches_without_extra_data() {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-upgrade-retention-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // Seed v0.1.4-era settings (omitting newer v0.1.5 fields like prefetchCount / pluginUpdates).
        std::fs::write(
            root.join("settings.json"),
            r#"{"themeMode":"dark","locale":"en","cacheMaxMb":2048,"replayGain":true}"#,
        )
        .unwrap();

        // Seed persisted playback session with liked track & recent search.
        std::fs::write(
            root.join("session.json"),
            r#"{
                "activeSourceId": "kept-plugin",
                "recentSearches": ["my favorite song"],
                "likedTracks": [
                    {
                        "id": "fav-1",
                        "source": "kept-plugin",
                        "name": "Saved Favorite",
                        "artists": [{"id": "a1", "name": "Artist One"}],
                        "album": {"id": "al1", "name": "Album One"},
                        "duration": 210000
                    }
                ]
            }"#,
        )
        .unwrap();

        // Seed installed plugin + plugin data + stale absolute path in registry.json.
        let plugin_dir = root.join("plugins/kept-plugin");
        let plugin_data_dir = root.join("plugin-data/kept-plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::create_dir_all(&plugin_data_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "id": "kept-plugin",
                "name": "Kept Plugin",
                "version": "1.0.0",
                "main": "index.js",
                "settings": [{"key": "scriptUrls", "label": "Scripts", "type": "text"}]
            }"#,
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("index.js"),
            r#"export function home() {
                const tok = host.storage.get("token") || "missing";
                return { title: "Kept User Session: " + tok, sections: [] };
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("plugins/registry.json"),
            r#"{
                "plugins": [{
                    "id": "kept-plugin",
                    "name": "Kept Plugin",
                    "version": "1.0.0",
                    "enabled": true,
                    "granted": true,
                    "source": {"kind": "discovered"},
                    "dir": "/stale/previous-container/plugins/kept-plugin",
                    "installedAt": 1700000000
                }]
            }"#,
        )
        .unwrap();
        std::fs::write(
            plugin_data_dir.join("storage.json"),
            r#"{"token":"tok-42"}"#,
        )
        .unwrap();
        std::fs::write(
            plugin_data_dir.join("settings.json"),
            r#"{"scriptUrls":"https://example.invalid/source.js"}"#,
        )
        .unwrap();

        // Seed pre-existing caches across audio, artwork, lyrics, and catalog.
        for (dir, file, body) in [
            ("audio-cache", "kept.audio", b"audio-bytes".as_slice()),
            ("artwork-cache", "kept.jpg", b"jpg-bytes".as_slice()),
            ("lyrics-cache", "kept.json", b"{}".as_slice()),
            ("catalog-cache", "kept.json", b"{}".as_slice()),
        ] {
            let d = root.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(file), body).unwrap();
        }

        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(400.0),
            nsh_core::geometry::Points(300.0),
        );
        let app_root = nsh_engine::Root::of::<UpgradeRetentionTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.upgrade_retention_test");
        let mut config = nsh_engine::EngineConfig::new(app_root);
        config.viewport = viewport;
        config.data_dir = Some(root.clone());
        config.context = config.context.with(StorageRootOverride(root.clone()));
        config.environment = nsh_engine::Environment {
            window: viewport,
            ..nsh_engine::Environment::default()
        };

        let mut app =
            nsh_testing::Headless::start(config).expect("headless upgrade retention test starts");
        app.wait_for("id:upgrade-retention-ok")
            .expect("upgrade retention assertions passed");
        drop(app);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn make_picked_file(name: &str, bytes: &[u8]) -> PickedFile {
        let mut file = PickedFile::default();
        file.name = name.to_owned();
        file.data = nsh_core::ImageData::new(bytes.to_vec());
        file.len = bytes.len() as u64;
        file.status = PickedStatus::Read;
        file
    }

    fn build_test_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, bytes) in entries {
                writer.start_file(*name, opts).expect("start zip entry");
                writer.write_all(bytes).expect("write zip entry");
            }
            writer.finish().expect("finish zip");
        }
        cursor.into_inner()
    }

    #[test]
    fn harmony_file_pick_requests_stay_under_ohos_100_char_filter_limit() {
        let music_req = harmony_music_pick_request();
        let plugin_folder_req = harmony_plugin_folder_pick_request();
        let plugin_zip_req = harmony_plugin_zip_pick_request();

        assert_eq!(music_req.limit, HARMONY_MUSIC_PICK_LIMIT);
        assert_eq!(music_req.max_size, Some(HARMONY_PICKER_MAX_FILE_BYTES));
        assert_eq!(plugin_folder_req.limit, HARMONY_PLUGIN_PICK_LIMIT);
        assert_eq!(
            plugin_folder_req.max_size,
            Some(HARMONY_PICKER_MAX_FILE_BYTES)
        );
        assert_eq!(plugin_zip_req.limit, 1);
        assert_eq!(plugin_zip_req.max_size, Some(HARMONY_PICKER_MAX_FILE_BYTES));

        for (label, req) in [
            ("music", music_req),
            ("plugin_folder", plugin_folder_req),
            ("plugin_zip", plugin_zip_req),
        ] {
            assert!(!req.filters.is_empty(), "{label} must declare a filter");
            for f in &req.filters {
                let suffixes: Vec<String> =
                    f.extensions.iter().map(|ext| format!(".{ext}")).collect();
                let serialized = format!("{}|{}", f.name, suffixes.join(","));
                assert!(
                    serialized.len() <= 100,
                    "{label} HarmonyOS fileSuffixFilters string exceeds 100 chars ({}): {serialized}",
                    serialized.len()
                );
            }
        }
    }

    #[test]
    fn sanitize_picked_filename_strips_traversal_controls_and_invalid_names() {
        assert_eq!(
            sanitize_picked_filename("../evil.mp3").as_deref(),
            Some("evil.mp3")
        );
        assert_eq!(
            sanitize_picked_filename("..\\..\\secret\\song.flac").as_deref(),
            Some("song.flac")
        );
        assert_eq!(
            sanitize_picked_filename("track\0\r\n.mp3").as_deref(),
            Some("track.mp3")
        );
        assert_eq!(
            sanitize_picked_filename("a..b:c*?.mp3").as_deref(),
            Some("a_b_c__.mp3")
        );
        assert_eq!(
            sanitize_picked_filename("Song..mp3").as_deref(),
            Some("Song.mp3")
        );
        assert_eq!(
            sanitize_picked_filename("Song...flac").as_deref(),
            Some("Song_.flac")
        );
        assert_eq!(
            sanitize_picked_filename("Song.Lrc").as_deref(),
            Some("Song.lrc")
        );
        assert_eq!(
            sanitize_picked_filename("Song.LRC").as_deref(),
            Some("Song.lrc")
        );
        assert_eq!(
            sanitize_picked_filename("夜曲 - 周杰伦.flac").as_deref(),
            Some("夜曲 - 周杰伦.flac")
        );

        // Long stems paired across different extension lengths (.flac vs .lrc) MUST truncate identically.
        let long_ascii = "a".repeat(196);
        let flac_name = sanitize_picked_filename(&format!("{long_ascii}.flac")).unwrap();
        let lrc_name = sanitize_picked_filename(&format!("{long_ascii}.Lrc")).unwrap();
        assert_eq!(
            split_stem_and_ext(&flac_name).unwrap().0,
            split_stem_and_ext(&lrc_name).unwrap().0
        );
        assert_eq!(split_stem_and_ext(&lrc_name).unwrap().1, "lrc");

        let long_cjk = "音".repeat(70); // 210 UTF-8 bytes
        let cjk_flac = sanitize_picked_filename(&format!("{long_cjk}.flac")).unwrap();
        let cjk_lrc = sanitize_picked_filename(&format!("{long_cjk}.lrc")).unwrap();
        assert_eq!(
            split_stem_and_ext(&cjk_flac).unwrap().0,
            split_stem_and_ext(&cjk_lrc).unwrap().0
        );

        for invalid in ["", ".", "..", "...", "foo/bar/..", "dir/", "\0\r\n"] {
            assert_eq!(
                sanitize_picked_filename(invalid),
                None,
                "expected None for invalid filename {invalid:?}"
            );
        }
    }

    #[test]
    fn import_picked_music_files_handles_audio_lrc_pairing_collisions_zip_and_errors() {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-picked-import-test-{}-{}",
            std::process::id(),
            PICKER_STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let dest = root.join("downloads").join("imported");
        let _ = std::fs::remove_dir_all(&root);

        // 1. Audio + matching .Lrc (mixed case canonicalized to .lrc) + path traversal filename.
        let batch1 = vec![
            make_picked_file("alpha.wav", b"AUDIO-V1"),
            make_picked_file("alpha.Lrc", b"[00:01.00]Lyrics V1"),
            make_picked_file("../evil.mp3", b"EVIL-SAFE"),
            make_picked_file("Song..mp3", b"DOTS-AUDIO"),
        ];
        let rep1 = import_picked_music_files_blocking(&batch1, &dest).expect("batch1 import");
        assert_eq!(rep1.imported_audio, 3);
        assert_eq!(rep1.imported_lyrics, 1);
        assert!(rep1.skipped_too_large.is_empty());
        assert!(rep1.errors.is_empty());
        assert_eq!(std::fs::read(dest.join("alpha.wav")).unwrap(), b"AUDIO-V1");
        assert_eq!(
            std::fs::read(dest.join("alpha.lrc")).unwrap(),
            b"[00:01.00]Lyrics V1"
        );
        assert_eq!(std::fs::read(dest.join("evil.mp3")).unwrap(), b"EVIL-SAFE");
        assert_eq!(std::fs::read(dest.join("Song.mp3")).unwrap(), b"DOTS-AUDIO");
        assert!(!root.join("evil.mp3").exists());

        // 2. Re-importing identical content reuses existing files without creating duplicates.
        let rep_dup = import_picked_music_files_blocking(
            &[
                make_picked_file("alpha.wav", b"AUDIO-V1"),
                make_picked_file("alpha.lrc", b"[00:01.00]Lyrics V1"),
            ],
            &dest,
        )
        .expect("identical re-import");
        assert_eq!(rep_dup.imported_audio, 1);
        assert_eq!(rep_dup.imported_lyrics, 1);
        assert!(!dest.join("alpha (1).wav").exists());
        assert!(!dest.join("alpha (1).lrc").exists());

        // 3. Different content with same basename disambiguates BOTH audio & paired .lrc together.
        let rep_collision = import_picked_music_files_blocking(
            &[
                make_picked_file("alpha.wav", b"AUDIO-V2-DIFFERENT"),
                make_picked_file("alpha.lrc", b"[00:02.00]Lyrics V2"),
            ],
            &dest,
        )
        .expect("collision import");
        assert_eq!(rep_collision.imported_audio, 1);
        assert_eq!(rep_collision.imported_lyrics, 1);
        assert_eq!(std::fs::read(dest.join("alpha.wav")).unwrap(), b"AUDIO-V1");
        assert_eq!(
            std::fs::read(dest.join("alpha.lrc")).unwrap(),
            b"[00:01.00]Lyrics V1"
        );
        assert_eq!(
            std::fs::read(dest.join("alpha (1).wav")).unwrap(),
            b"AUDIO-V2-DIFFERENT"
        );
        assert_eq!(
            std::fs::read(dest.join("alpha (1).lrc")).unwrap(),
            b"[00:02.00]Lyrics V2"
        );

        // 3b. Cross-codec collision on the UNNUMBERED stem:
        // Existing `Hero.flac` + `Hero.lrc` MUST NOT have `Hero.lrc` overwritten when importing
        // `Hero.mp3` + `Hero.lrc` — the new pair must allocate `Hero (1).mp3` + `Hero (1).lrc`.
        let rep_hero_flac = import_picked_music_files_blocking(
            &[
                make_picked_file("Hero.flac", b"HERO-FLAC"),
                make_picked_file("Hero.lrc", b"[00:01.00]FLAC Lyrics"),
            ],
            &dest,
        )
        .expect("hero flac");
        assert_eq!(rep_hero_flac.imported_audio, 1);
        assert_eq!(rep_hero_flac.imported_lyrics, 1);

        let rep_hero_mp3 = import_picked_music_files_blocking(
            &[
                make_picked_file("Hero.mp3", b"HERO-MP3"),
                make_picked_file("Hero.lrc", b"[00:01.00]MP3 Lyrics"),
            ],
            &dest,
        )
        .expect("hero mp3 cross-codec collision");
        assert_eq!(rep_hero_mp3.imported_audio, 1);
        assert_eq!(rep_hero_mp3.imported_lyrics, 1);
        assert_eq!(std::fs::read(dest.join("Hero.flac")).unwrap(), b"HERO-FLAC");
        assert_eq!(
            std::fs::read(dest.join("Hero.lrc")).unwrap(),
            b"[00:01.00]FLAC Lyrics"
        );
        assert!(!dest.join("Hero.mp3").exists());
        assert_eq!(
            std::fs::read(dest.join("Hero (1).mp3")).unwrap(),
            b"HERO-MP3"
        );
        assert_eq!(
            std::fs::read(dest.join("Hero (1).lrc")).unwrap(),
            b"[00:01.00]MP3 Lyrics"
        );

        // 3c. Multiple colliding pairs in a SINGLE batch stay independently paired.
        let rep_multi_pair = import_picked_music_files_blocking(
            &[
                make_picked_file("twin.mp3", b"TWIN-AUDIO-1"),
                make_picked_file("twin.lrc", b"[00:01.00]TWIN-1"),
                make_picked_file("twin.mp3", b"TWIN-AUDIO-2"),
                make_picked_file("twin.lrc", b"[00:01.00]TWIN-2"),
            ],
            &dest,
        )
        .expect("multi-pair batch");
        assert_eq!(rep_multi_pair.imported_audio, 2);
        assert_eq!(rep_multi_pair.imported_lyrics, 2);
        assert_eq!(
            std::fs::read(dest.join("twin.mp3")).unwrap(),
            b"TWIN-AUDIO-1"
        );
        assert_eq!(
            std::fs::read(dest.join("twin.lrc")).unwrap(),
            b"[00:01.00]TWIN-1"
        );
        assert_eq!(
            std::fs::read(dest.join("twin (1).mp3")).unwrap(),
            b"TWIN-AUDIO-2"
        );
        assert_eq!(
            std::fs::read(dest.join("twin (1).lrc")).unwrap(),
            b"[00:01.00]TWIN-2"
        );

        // 3d. Long-stem audio + .Lrc stay paired on the same truncated stem.
        let long_stem = "L".repeat(196);
        let rep_long = import_picked_music_files_blocking(
            &[
                make_picked_file(&format!("{long_stem}.flac"), b"LONG-FLAC"),
                make_picked_file(&format!("{long_stem}.Lrc"), b"[00:01.00]LONG-LRC"),
            ],
            &dest,
        )
        .expect("long stem pair");
        assert_eq!(rep_long.imported_audio, 1);
        assert_eq!(rep_long.imported_lyrics, 1);
        let trunc_stem = "L".repeat(MAX_PICKED_STEM_BYTES);
        assert_eq!(
            std::fs::read(dest.join(format!("{trunc_stem}.flac"))).unwrap(),
            b"LONG-FLAC"
        );
        assert_eq!(
            std::fs::read(dest.join(format!("{trunc_stem}.lrc"))).unwrap(),
            b"[00:01.00]LONG-LRC"
        );

        // 4. Streaming ZIP extraction (> 64 KiB chunk size), junk ignore, deduplication on re-import,
        //    and zero leftover temp files.
        let large_flac = vec![0x5Au8; STREAM_COMPARE_CHUNK_BYTES + 4096];
        let good_zip = build_test_zip_bytes(&[
            ("album/01.flac", &large_flac),
            ("album/01.Lrc", b"[00:00.50]Zip Lyric"),
            ("__MACOSX/album/._01.flac", b"JUNK"),
            (".DS_Store", b"JUNK"),
            ("album/readme.txt", b"not audio"),
        ]);
        let rep_zip = import_picked_music_files_blocking(
            &[make_picked_file("my-album.zip", &good_zip)],
            &dest,
        )
        .expect("zip import");
        assert_eq!(rep_zip.imported_audio, 1);
        assert_eq!(rep_zip.imported_lyrics, 1);
        assert_eq!(rep_zip.extracted_archives, 1);
        assert!(rep_zip.errors.is_empty());
        let album_dir = dest.join("my-album").join("album");
        assert_eq!(
            std::fs::read(album_dir.join("01.flac")).unwrap(),
            large_flac
        );
        assert_eq!(
            std::fs::read(album_dir.join("01.lrc")).unwrap(),
            b"[00:00.50]Zip Lyric"
        );
        assert!(!dest.join("my-album").join("__MACOSX").exists());
        assert!(!album_dir.join("readme.txt").exists());

        // Re-importing the exact same ZIP reuses via streaming compare without duplicates or temp files.
        let rep_zip_again = import_picked_music_files_blocking(
            &[make_picked_file("my-album.zip", &good_zip)],
            &dest,
        )
        .expect("zip re-import");
        assert_eq!(rep_zip_again.imported_audio, 1);
        assert_eq!(rep_zip_again.imported_lyrics, 1);
        assert!(!album_dir.join("01 (1).flac").exists());
        let leftovers: Vec<_> = std::fs::read_dir(&album_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "unexpected leftover temp files: {leftovers:?}"
        );

        // 5. Zip-slip archive is rejected cleanly without writing outside dest_dir.
        let evil_zip = build_test_zip_bytes(&[("../escaped.mp3", b"NOPE")]);
        let rep_evil =
            import_picked_music_files_blocking(&[make_picked_file("evil.zip", &evil_zip)], &dest)
                .expect("zip-slip handled");
        assert_eq!(rep_evil.imported_audio, 0);
        assert!(!rep_evil.errors.is_empty());
        assert!(!dest.join("escaped.mp3").exists());
        assert!(!root.join("escaped.mp3").exists());

        // 6. Zip uncompressed size cap rejects oversized entries and cleans up temp file.
        let big_zip = build_test_zip_bytes(&[("song.mp3", &[7u8; 512])]);
        let mut cap_report = ImportedMusicReport::default();
        let cap_err = extract_music_zip_with_limits(
            "big.zip",
            &big_zip,
            &dest,
            MusicZipLimits {
                max_entries: 10,
                max_entry_bytes: 128,
                max_total_bytes: 256,
                max_depth: 4,
            },
            &mut cap_report,
        );
        assert!(cap_err.is_err(), "expected size-cap rejection");
        if dest.join("big").is_dir() {
            let tmp_leftovers: Vec<_> = std::fs::read_dir(dest.join("big"))
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(tmp_leftovers.is_empty(), "temp file leaked on cap failure");
        }

        // 7. TooLarge & unsupported-only picks are reported accurately.
        let rep_bad = import_picked_music_files_blocking(
            &[
                PickedFile::too_large("huge.flac", "audio/flac", 999_999_999),
                make_picked_file("notes.txt", b"hello"),
                make_picked_file("cover.png", b"png"),
            ],
            &dest,
        )
        .expect("too large & unsupported");
        assert_eq!(rep_bad.imported_audio, 0);
        assert_eq!(rep_bad.imported_lyrics, 0);
        assert_eq!(rep_bad.skipped_too_large, vec!["huge.flac"]);
        assert_eq!(rep_bad.skipped_unsupported, 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prepare_picked_plugin_for_staging_handles_zip_loose_files_sanitization_and_too_large() {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-picked-plugin-test-{}-{}",
            std::process::id(),
            PICKER_STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let stage_root = root.join("stage");
        let plugins_dir = root.join("plugins");
        let plugin_data = root.join("plugin-data");
        let _ = std::fs::remove_dir_all(&root);

        let mgr = PluginManager::new(&plugins_dir, &plugin_data).expect("plugin manager");
        let manifest_json = br#"{
            "id": "picked-demo",
            "name": "Picked Demo",
            "version": "1.0.0",
            "entry": "index.js"
        }"#;
        let entry_js = br#"export function getHome() { return { sections: [] }; }"#;
        let plugin_zip = build_test_zip_bytes(&[
            ("picked-demo/plugin.json", manifest_json),
            ("picked-demo/index.js", entry_js),
        ]);

        // 1. Single ZIP passed to folder-picker helper routes to StagedPickedPlugin::Zip and stages cleanly.
        let staged_zip = prepare_picked_plugin_for_staging_blocking(
            &[make_picked_file("../picked-demo.zip", &plugin_zip)],
            &stage_root,
        )
        .expect("stage zip from folder flow");
        match staged_zip {
            StagedPickedPlugin::Zip(path) => {
                assert!(path.starts_with(&stage_root));
                assert_eq!(path.file_name().unwrap(), "picked-demo.zip");
                let pending = mgr.stage_from_zip(&path).expect("PluginManager stages zip");
                assert_eq!(pending.id, "picked-demo");
                mgr.cancel_staged(&pending);
            }
            other => panic!("expected Zip staging, got {other:?}"),
        }

        // 2. Multi-file loose plugin selection canonicalizes `Plugin.JSON` -> `plugin.json` and stages.
        let staged_dir = prepare_picked_plugin_for_staging_blocking(
            &[
                make_picked_file("../dir/Plugin.JSON", manifest_json),
                make_picked_file("nested\\index.js", entry_js),
            ],
            &stage_root,
        )
        .expect("stage loose plugin files");
        match staged_dir {
            StagedPickedPlugin::Dir(dir) => {
                assert!(dir.starts_with(&stage_root));
                assert!(dir.join("plugin.json").is_file());
                assert!(dir.join("index.js").is_file());
                let pending = mgr
                    .stage_from_dir(&dir)
                    .expect("PluginManager stages loose dir");
                assert_eq!(pending.id, "picked-demo");
                mgr.cancel_staged(&pending);
            }
            other => panic!("expected Dir staging, got {other:?}"),
        }

        // 2b. Duplicate sanitized basenames (including case collisions) are rejected explicitly.
        assert_eq!(
            prepare_picked_plugin_for_staging_blocking(
                &[
                    make_picked_file("plugin.json", manifest_json),
                    make_picked_file("a/helper.js", b"a"),
                    make_picked_file("b/helper.js", b"b"),
                ],
                &stage_root,
            ),
            Err(PickedPluginPrepError::DuplicateFilenames(
                "helper.js".to_owned()
            ))
        );
        assert_eq!(
            prepare_picked_plugin_for_staging_blocking(
                &[
                    make_picked_file("plugin.json", manifest_json),
                    make_picked_file("index.js", entry_js),
                    make_picked_file("Index.js", entry_js),
                ],
                &stage_root,
            ),
            Err(PickedPluginPrepError::DuplicateFilenames(
                "Index.js".to_owned()
            ))
        );

        // 3. Dedicated ZIP staging helper writes sandbox temp zip and stages cleanly.
        let zip_path = prepare_picked_plugin_zip_blocking(
            &[make_picked_file("archive.zip", &plugin_zip)],
            &stage_root,
        )
        .expect("stage zip helper");
        assert!(zip_path.starts_with(&stage_root));
        let pending = mgr.stage_from_zip(&zip_path).expect("stage zip helper ok");
        assert_eq!(pending.id, "picked-demo");
        mgr.cancel_staged(&pending);

        // 4. TooLarge returns PickedPluginPrepError::TooLarge in both helpers.
        let too_large = vec![PickedFile::too_large(
            "massive.zip",
            "application/zip",
            600 * 1024 * 1024,
        )];
        assert_eq!(
            prepare_picked_plugin_for_staging_blocking(&too_large, &stage_root),
            Err(PickedPluginPrepError::TooLarge("massive.zip".to_owned()))
        );
        assert_eq!(
            prepare_picked_plugin_zip_blocking(&too_large, &stage_root),
            Err(PickedPluginPrepError::TooLarge("massive.zip".to_owned()))
        );

        // 5. Invalid/empty picks return NoReadableFiles.
        assert_eq!(
            prepare_picked_plugin_for_staging_blocking(
                &[make_picked_file("..", b"x")],
                &stage_root
            ),
            Err(PickedPluginPrepError::NoReadableFiles)
        );
        assert_eq!(
            prepare_picked_plugin_zip_blocking(&[], &stage_root),
            Err(PickedPluginPrepError::NoReadableFiles)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recursive_cache_dir_bytes_and_clear_remove_nested_picker_stage_dirs() {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-cache-recursive-test-{}-{}",
            std::process::id(),
            PICKER_STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let catalog_dir = root.join("catalog-cache");
        let nested_stage = catalog_dir.join("plugin-picker-stage").join("dir-1");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&nested_stage).unwrap();
        std::fs::write(catalog_dir.join("snap.json"), b"12345").unwrap();
        std::fs::write(nested_stage.join("plugin.json"), b"abcdefghij").unwrap();

        assert_eq!(dir_file_bytes(&catalog_dir), 15);
        clear_dir_files(&catalog_dir);
        assert_eq!(dir_file_bytes(&catalog_dir), 0);
        assert!(!catalog_dir.join("plugin-picker-stage").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[component]
    fn LocalRefreshAndStageCleanupTestApp() -> impl IntoElement {
        let root = std::env::temp_dir().join(format!(
            "nsh-music-local-refresh-and-stage-cleanup-{}-{}",
            std::process::id(),
            PICKER_STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = AppStore::new_isolated_for_test(&root);

        // 1. `finish_local_scan_refresh` bumps `local_scan_gen` and invalidates only local lyrics cache.
        assert_eq!(store.local_scan_gen.get_untracked(), 0);
        store.lyrics_cache.with(|c| {
            c.insert(
                (LocalMusicSource::SOURCE_ID.to_owned(), "t1".to_owned()),
                (ParsedLyrics::default(), "local".to_owned()),
            );
            c.insert(
                ("remote-plugin".to_owned(), "t2".to_owned()),
                (ParsedLyrics::default(), "remote".to_owned()),
            );
        });
        store.finish_local_scan_refresh();
        assert_eq!(store.local_scan_gen.get_untracked(), 1);
        store.lyrics_cache.with(|c| {
            assert!(
                c.get(&(LocalMusicSource::SOURCE_ID.to_owned(), "t1".to_owned()))
                    .is_none(),
                "local lyrics cache entry must be invalidated on rescan"
            );
            assert!(
                c.get(&("remote-plugin".to_owned(), "t2".to_owned()))
                    .is_some(),
                "remote plugin lyrics cache entry must remain untouched"
            );
        });

        // 2. When `plugin_busy` is already true, `stage_*_with_cleanup` immediately removes temp stage dir.
        let busy_zip_dir = store.plugin_picker_stage_root().join("zip-busy-temp");
        std::fs::create_dir_all(&busy_zip_dir).unwrap();
        let busy_zip = busy_zip_dir.join("plugin.zip");
        std::fs::write(&busy_zip, b"PK").unwrap();
        store.plugin_busy.set(true);
        store.stage_zip_plugin_with_cleanup(busy_zip, Some(busy_zip_dir.clone()));
        assert!(
            !busy_zip_dir.exists(),
            "temp zip staging dir must be removed immediately even when plugin_busy skips staging"
        );
        store.plugin_busy.set(false);

        // 3. Real async `stage_local_plugin_dir_with_cleanup` opens ConfirmPluginInstall and removes
        //    its temporary `plugin-picker-stage` directory immediately after staging completes.
        let manifest_json = br#"{
            "id": "cleanup-demo",
            "name": "Cleanup Demo",
            "version": "1.0.0",
            "entry": "index.js"
        }"#;
        let entry_js = br#"export function getHome() { return { sections: [] }; }"#;
        let StagedPickedPlugin::Dir(temp_dir) = prepare_picked_plugin_for_staging_blocking(
            &[
                make_picked_file("Plugin.JSON", manifest_json),
                make_picked_file("index.js", entry_js),
            ],
            &store.plugin_picker_stage_root(),
        )
        .expect("stage loose files") else {
            panic!("expected Dir staging");
        };
        assert!(temp_dir.is_dir());
        let check_dir = temp_dir.clone();
        store.stage_local_plugin_dir_with_cleanup(temp_dir.clone(), Some(temp_dir));

        let done = signal(false);
        let root_cleanup = root.clone();
        effect(move || {
            let pending = store.active_modal.with(|m| match m {
                ActiveModal::ConfirmPluginInstall { pending } if pending.id == "cleanup-demo" => {
                    Some(pending.clone())
                }
                _ => None,
            });
            if let Some(pending) = pending
                && !done.get_untracked()
            {
                assert!(
                    !check_dir.exists(),
                    "temporary plugin-picker-stage dir must be cleaned up immediately after staging"
                );
                store.cancel_plugin_install(pending);
                store.audio.with(|a| a.shutdown());
                let _ = std::fs::remove_dir_all(&root_cleanup);
                done.set(true);
            }
        });

        view().w(px(120.0)).h(px(40.0)).child(when(
            move || done.get(),
            || {
                view()
                    .test_id("local-refresh-and-stage-cleanup-ok")
                    .child(text("ok"))
            },
        ))
    }

    #[test]
    fn finish_local_scan_refresh_and_stage_cleanup_behave_cleanly() {
        let viewport = nsh_core::geometry::Size::new(
            nsh_core::geometry::Points(400.0),
            nsh_core::geometry::Points(300.0),
        );
        let app_root = nsh_engine::Root::of::<LocalRefreshAndStageCleanupTestApp>()
            .tokens(crate::app_tokens())
            .app_id("com.richerfu.nshmusic.local_refresh_cleanup_test");
        let mut config = nsh_engine::EngineConfig::new(app_root);
        config.viewport = viewport;
        config.environment = nsh_engine::Environment {
            window: viewport,
            ..nsh_engine::Environment::default()
        };

        let mut app = nsh_testing::Headless::start(config)
            .expect("headless local refresh & stage cleanup test starts");
        app.wait_for("id:local-refresh-and-stage-cleanup-ok")
            .expect("local refresh and stage cleanup assertions passed");
    }
}
