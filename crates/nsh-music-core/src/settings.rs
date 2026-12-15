use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::i18n::Locale;
use crate::model::{PlayerStyle, Quality, StageStyle};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum supported crossfade duration in milliseconds (12 seconds).
pub const MAX_CROSSFADE_MS: u32 = 12_000;
/// Default number of upcoming queued tracks preloaded into the audio disk cache.
pub const DEFAULT_PREFETCH_COUNT: u32 = 1;
/// Maximum configurable number of upcoming queued tracks preloaded into cache.
pub const MAX_PREFETCH_COUNT: u32 = 20;

/// Theme appearance mode preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }
}

/// Network proxy mode configured for an individual plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginProxyMode {
    /// Inherit operating system / environment proxy settings (default).
    #[default]
    System,
    /// Bypass all proxies and connect directly.
    Direct,
    /// Route all plugin network traffic through an explicit custom proxy server.
    Custom,
}

impl PluginProxyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Direct => "direct",
            Self::Custom => "custom",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "direct" => Self::Direct,
            "custom" => Self::Custom,
            _ => Self::System,
        }
    }
}

/// Supported proxy transport protocols for custom per-plugin proxy configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginProxyProtocol {
    #[default]
    Http,
    Https,
    Socks5,
}

impl PluginProxyProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "https" => Self::Https,
            "socks5" | "socks5h" | "socks" => Self::Socks5,
            _ => Self::Http,
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Http => 7890,
            Self::Https => 443,
            Self::Socks5 => 1080,
        }
    }
}

/// Per-plugin network proxy configuration supporting HTTP, HTTPS, and SOCKS5 protocols.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PluginProxyConfig {
    pub mode: PluginProxyMode,
    pub protocol: PluginProxyProtocol,
    pub host: String,
    pub port: u16,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub password: String,
}

impl Default for PluginProxyConfig {
    fn default() -> Self {
        Self {
            mode: PluginProxyMode::System,
            protocol: PluginProxyProtocol::Http,
            host: String::new(),
            port: 7890,
            username: String::new(),
            password: String::new(),
        }
    }
}

/// Environment variable names used by external child processes for proxy configuration.
pub const PROXY_ENV_KEYS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// Loopback hosts that must always bypass proxies.
pub const LOOPBACK_NO_PROXY: &str = "127.0.0.1,localhost,::1";

fn percent_encode_userinfo(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if is_unreserved {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl PluginProxyConfig {
    pub fn system() -> Self {
        Self::default()
    }

    pub fn direct() -> Self {
        Self {
            mode: PluginProxyMode::Direct,
            ..Self::default()
        }
    }

    pub fn custom(protocol: PluginProxyProtocol, host: impl Into<String>, port: u16) -> Self {
        Self {
            mode: PluginProxyMode::Custom,
            protocol,
            host: host.into(),
            port,
            username: String::new(),
            password: String::new(),
        }
    }

    pub fn is_system(&self) -> bool {
        self.mode == PluginProxyMode::System
    }

    pub fn is_direct(&self) -> bool {
        self.mode == PluginProxyMode::Direct
    }

    pub fn is_custom(&self) -> bool {
        self.mode == PluginProxyMode::Custom
    }

    pub fn is_socks5(&self) -> bool {
        self.mode == PluginProxyMode::Custom && self.protocol == PluginProxyProtocol::Socks5
    }

    /// Validates the proxy configuration, returning an error message if custom settings are invalid.
    pub fn validate(&self) -> Result<(), String> {
        if self.mode != PluginProxyMode::Custom {
            return Ok(());
        }
        let host = self.normalized_host()?;
        if host.is_empty() {
            return Err("proxy host cannot be empty".to_owned());
        }
        if self.port == 0 {
            return Err("proxy port must be between 1 and 65535".to_owned());
        }
        Ok(())
    }

    fn normalized_host(&self) -> Result<String, String> {
        let mut h = self.host.trim();
        for prefix in ["http://", "https://", "socks5h://", "socks5://"] {
            if let Some(rest) = h.strip_prefix(prefix) {
                h = rest;
                break;
            }
        }
        h = h.trim_end_matches('/');
        if h.is_empty() {
            return Err("proxy host cannot be empty".to_owned());
        }
        if h.chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '@'))
        {
            return Err(format!("invalid proxy host: {h}"));
        }
        if h.contains(':') && !(h.starts_with('[') && h.ends_with(']')) {
            Ok(format!("[{h}]"))
        } else {
            Ok(h.to_owned())
        }
    }

    fn format_url(
        &self,
        socks5_scheme: &str,
        include_auth: bool,
    ) -> Result<Option<String>, String> {
        if self.mode != PluginProxyMode::Custom {
            return Ok(None);
        }
        self.validate()?;
        let host = self.normalized_host()?;
        let scheme = match self.protocol {
            PluginProxyProtocol::Http => "http",
            PluginProxyProtocol::Https => "https",
            PluginProxyProtocol::Socks5 => socks5_scheme,
        };
        let auth = if include_auth && (!self.username.is_empty() || !self.password.is_empty()) {
            let user = percent_encode_userinfo(&self.username);
            if self.password.is_empty() {
                format!("{user}@")
            } else {
                let pass = percent_encode_userinfo(&self.password);
                format!("{user}:{pass}@")
            }
        } else {
            String::new()
        };
        Ok(Some(format!("{scheme}://{auth}{host}:{}", self.port)))
    }

    /// Builds a proxy URL suitable for `reqwest::Proxy::all(...)` and child process env vars.
    /// Uses `socks5h://` for SOCKS5 so DNS queries are resolved through the proxy without leaking.
    pub fn to_proxy_url(&self) -> Result<Option<String>, String> {
        self.format_url("socks5h", true)
    }

    /// Builds a proxy URL suitable for native WebViews (uses `socks5://` for SOCKS5).
    pub fn to_webview_proxy_url(&self) -> Result<Option<String>, String> {
        self.format_url("socks5", true)
    }

    /// Returns a deterministic cache key distinguishing proxy configurations for HTTP client pools.
    pub fn cache_key(&self) -> String {
        match self.mode {
            PluginProxyMode::System => "system".to_owned(),
            PluginProxyMode::Direct => "direct".to_owned(),
            PluginProxyMode::Custom => self.to_proxy_url().ok().flatten().unwrap_or_else(|| {
                format!(
                    "invalid:{}:{}:{}",
                    self.protocol.as_str(),
                    self.host,
                    self.port
                )
            }),
        }
    }

    /// Returns a human-readable summary with any password redacted for UI display and logging.
    pub fn redacted_display(&self) -> String {
        match self.mode {
            PluginProxyMode::System => "system".to_owned(),
            PluginProxyMode::Direct => "direct".to_owned(),
            PluginProxyMode::Custom => {
                let host = self
                    .normalized_host()
                    .unwrap_or_else(|_| self.host.trim().to_owned());
                let scheme = self.protocol.as_str();
                if self.username.is_empty() {
                    format!("{scheme}://{host}:{}", self.port)
                } else if self.password.is_empty() {
                    format!("{scheme}://{}@{host}:{}", self.username, self.port)
                } else {
                    format!("{scheme}://{}:*****@{host}:{}", self.username, self.port)
                }
            }
        }
    }
}

/// Errors encountered while loading or persisting [`AppSettings`].
#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("settings I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("settings JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Persistent application settings for `nsh-music`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    pub theme_mode: ThemeMode,
    pub locale: Locale,
    pub audio_quality: Quality,
    pub replay_gain: bool,
    pub crossfade_ms: u32,
    pub prefetch_count: u32,
    pub cache_max_mb: u64,
    pub default_player_style: PlayerStyle,
    pub default_stage_style: StageStyle,
    pub lyrics_stage: bool,
    pub hot_comments: bool,
    pub stage_sparks: bool,
    pub fog_backdrop: bool,
    pub smoke_progress: bool,
    pub grow_from_cover: bool,
    pub sidebar_mine_collapsed: bool,
    pub sidebar_saved_collapsed: bool,
    pub enabled_plugins: Vec<String>,
    pub disabled_plugins: Vec<String>,
    pub plugin_configs: BTreeMap<String, serde_json::Value>,
    pub plugin_proxies: BTreeMap<String, PluginProxyConfig>,
    /// Unix timestamp (seconds) of the last automatic plugin update sweep.
    #[serde(default, skip_serializing_if = "is_zero_u64", alias = "pluginsChecked")]
    pub plugins_checked_at: u64,
    /// Persisted map of `plugin_id -> latest_upstream_version` discovered by update checks.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugin_updates: BTreeMap<String, String>,
    pub mobile_virtual_compat: bool,
    pub ffmpeg_path: Option<PathBuf>,
    pub local_folders: Vec<PathBuf>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::System,
            locale: Locale::ZhCn,
            audio_quality: Quality::High,
            replay_gain: true,
            crossfade_ms: 0,
            prefetch_count: DEFAULT_PREFETCH_COUNT,
            cache_max_mb: 1024,
            default_player_style: PlayerStyle::Cover,
            default_stage_style: StageStyle::Flow,
            lyrics_stage: false,
            hot_comments: true,
            stage_sparks: true,
            fog_backdrop: true,
            smoke_progress: true,
            grow_from_cover: true,
            sidebar_mine_collapsed: false,
            sidebar_saved_collapsed: false,
            enabled_plugins: Vec::new(),
            disabled_plugins: Vec::new(),
            plugin_configs: BTreeMap::new(),
            plugin_proxies: BTreeMap::new(),
            plugins_checked_at: 0,
            plugin_updates: BTreeMap::new(),
            mobile_virtual_compat: true,
            ffmpeg_path: None,
            local_folders: Vec::new(),
        }
    }
}

impl AppSettings {
    /// Returns the default OS config path (`<config_dir>/nsh-music/settings.json`).
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("nsh-music")
            .join("settings.json")
    }

    /// Loads settings from [`Self::default_path`], returning defaults if the file does not exist.
    pub fn load() -> Result<Self, SettingsError> {
        Self::load_from(Self::default_path())
    }

    /// Loads settings from a custom path (ideal for tests or portable profiles).
    /// Returns [`Self::default`] if the file does not exist.
    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, SettingsError> {
        match fs::read_to_string(path.as_ref()) {
            Ok(raw) => {
                let mut settings: Self = serde_json::from_str(&raw)?;
                settings.crossfade_ms = settings.crossfade_ms.min(MAX_CROSSFADE_MS);
                settings.prefetch_count = settings.prefetch_count.min(MAX_PREFETCH_COUNT);
                Ok(settings)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(SettingsError::Io(err)),
        }
    }

    /// Atomically saves settings to [`Self::default_path`].
    pub fn save(&self) -> Result<(), SettingsError> {
        self.save_to(Self::default_path())
    }

    /// Atomically saves settings to `path` via a sibling temporary file + rename.
    pub fn save_to(&self, path: impl AsRef<Path>) -> Result<(), SettingsError> {
        let json = serde_json::to_vec_pretty(self)?;
        atomic_write_bytes(path.as_ref(), &json)?;
        Ok(())
    }

    /// Returns whether `plugin_id` is enabled (plugins default to enabled unless explicitly disabled).
    pub fn is_plugin_enabled(&self, plugin_id: &str) -> bool {
        !self.disabled_plugins.iter().any(|id| id == plugin_id)
    }

    /// Marks a plugin enabled or disabled, keeping both lists deduplicated and consistent.
    pub fn set_plugin_enabled(&mut self, plugin_id: &str, enabled: bool) {
        self.enabled_plugins.retain(|id| id != plugin_id);
        self.disabled_plugins.retain(|id| id != plugin_id);
        if enabled {
            self.enabled_plugins.push(plugin_id.to_owned());
        } else {
            self.disabled_plugins.push(plugin_id.to_owned());
        }
    }

    /// Gets the persisted JSON configuration object for `plugin_id`.
    pub fn plugin_config(&self, plugin_id: &str) -> Option<&serde_json::Value> {
        self.plugin_configs.get(plugin_id)
    }

    /// Sets the persisted JSON configuration value for `plugin_id`.
    pub fn set_plugin_config(&mut self, plugin_id: impl Into<String>, config: serde_json::Value) {
        self.plugin_configs.insert(plugin_id.into(), config);
    }

    /// Returns the persisted network proxy configuration for `plugin_id` (defaults to System).
    pub fn plugin_proxy(&self, plugin_id: &str) -> PluginProxyConfig {
        self.plugin_proxies
            .get(plugin_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Updates the persisted network proxy configuration for `plugin_id`.
    /// Selecting `PluginProxyMode::System` removes the explicit override entry.
    pub fn set_plugin_proxy(&mut self, plugin_id: impl Into<String>, proxy: PluginProxyConfig) {
        let id = plugin_id.into();
        if proxy.is_system() {
            self.plugin_proxies.remove(&id);
        } else {
            self.plugin_proxies.insert(id, proxy);
        }
    }

    /// Adds a local music folder if it is not already configured. Returns `true` if added.
    pub fn add_local_folder(&mut self, folder: impl Into<PathBuf>) -> bool {
        let path = folder.into();
        if self.local_folders.iter().any(|existing| existing == &path) {
            return false;
        }
        self.local_folders.push(path);
        true
    }

    /// Removes a local music folder. Returns `true` if present and removed.
    pub fn remove_local_folder(&mut self, folder: &Path) -> bool {
        let before = self.local_folders.len();
        self.local_folders.retain(|existing| existing != folder);
        self.local_folders.len() != before
    }

    /// Returns crossfade duration clamped to `0..=MAX_CROSSFADE_MS`.
    pub fn clamped_crossfade_ms(&self) -> u32 {
        self.crossfade_ms.min(MAX_CROSSFADE_MS)
    }

    /// Returns queue preload track count clamped to `0..=MAX_PREFETCH_COUNT`.
    pub fn clamped_prefetch_count(&self) -> u32 {
        self.prefetch_count.min(MAX_PREFETCH_COUNT)
    }
}

/// Atomically writes `bytes` to `target` by writing to a unique sibling temp file,
/// flushing to disk, and renaming over `target`.
pub fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");

    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        // Windows rename fails if destination already exists; fallback to remove + rename.
        #[cfg(windows)]
        {
            if target.exists() {
                let _ = fs::remove_file(target);
                if fs::rename(&tmp_path, target).is_ok() {
                    return Ok(());
                }
            }
        }
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

/// Copies an unreadable or malformed persisted file to a unique sibling
/// `<name>.corrupt-<unix_secs>-<seq>.bak` path before falling back to defaults.
///
/// Returns `None` when `path` does not exist or copying fails.
pub fn backup_corrupt_file(path: &Path) -> Option<PathBuf> {
    if !path.is_file() {
        return None;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");
    let backup = path.with_file_name(format!("{name}.corrupt-{ts}-{seq}.bak"));
    fs::copy(path, &backup).ok()?;
    Some(backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file_path(name: &str) -> PathBuf {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!(
                "nsh-music-core-settings-test-{}-{seq}",
                std::process::id()
            ))
            .join(name)
    }

    #[test]
    fn missing_file_loads_defaults() {
        let path = temp_file_path("does-not-exist.json");
        let loaded = AppSettings::load_from(&path).expect("default load");
        assert_eq!(loaded, AppSettings::default());
        assert_eq!(loaded.theme_mode, ThemeMode::System);
        assert_eq!(loaded.locale, Locale::ZhCn);
        assert_eq!(loaded.audio_quality, Quality::High);
        assert!(loaded.replay_gain);
        assert_eq!(loaded.cache_max_mb, 1024);
    }

    #[test]
    fn atomic_save_and_reload_roundtrip() {
        let path = temp_file_path("nested/settings.json");
        let mut settings = AppSettings {
            theme_mode: ThemeMode::Dark,
            locale: Locale::En,
            audio_quality: Quality::Lossless,
            replay_gain: false,
            crossfade_ms: 4_500,
            cache_max_mb: 2048,
            default_player_style: PlayerStyle::Vinyl,
            default_stage_style: StageStyle::Tilt,
            lyrics_stage: true,
            ffmpeg_path: Some(PathBuf::from("/opt/homebrew/bin/ffmpeg")),
            ..AppSettings::default()
        };
        settings.set_plugin_enabled("netease", true);
        settings.set_plugin_enabled("bilibili", false);
        settings.set_plugin_config(
            "netease",
            serde_json::json!({ "cookie": "MUSIC_U=abc", "quality": "lossless" }),
        );
        assert!(settings.add_local_folder("/Users/music/FLAC"));
        assert!(!settings.add_local_folder("/Users/music/FLAC"));

        settings.save_to(&path).expect("save settings");
        let reloaded = AppSettings::load_from(&path).expect("reload settings");
        assert_eq!(reloaded, settings);
        assert!(reloaded.is_plugin_enabled("netease"));
        assert!(!reloaded.is_plugin_enabled("bilibili"));
        assert_eq!(
            reloaded
                .plugin_config("netease")
                .and_then(|v| v.get("quality"))
                .and_then(|v| v.as_str()),
            Some("lossless")
        );

        // Overwrite atomically and ensure no stray temp files remain
        let mut updated = reloaded;
        updated.theme_mode = ThemeMode::Light;
        updated.save_to(&path).expect("overwrite settings");
        let reloaded2 = AppSettings::load_from(&path).expect("reload updated");
        assert_eq!(reloaded2.theme_mode, ThemeMode::Light);

        let dir = path.parent().unwrap();
        let leftover_tmps: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty());

        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn mobile_virtual_compat_defaults_true_and_deserializes_camel_case() {
        assert!(AppSettings::default().mobile_virtual_compat);

        let from_empty: AppSettings = serde_json::from_str("{}").expect("empty object");
        assert!(from_empty.mobile_virtual_compat);

        let disabled: AppSettings =
            serde_json::from_str(r#"{"mobileVirtualCompat": false}"#).expect("camelCase false");
        assert!(!disabled.mobile_virtual_compat);

        let serialized = serde_json::to_string(&disabled).expect("serialize");
        assert!(serialized.contains(r#""mobileVirtualCompat":false"#));
    }

    #[test]
    fn prefetch_count_defaults_to_one_serializes_and_clamps_on_load() {
        assert_eq!(
            AppSettings::default().prefetch_count,
            DEFAULT_PREFETCH_COUNT
        );
        let from_empty: AppSettings = serde_json::from_str("{}").expect("empty object");
        assert_eq!(from_empty.prefetch_count, DEFAULT_PREFETCH_COUNT);

        let path = temp_file_path("prefetch-clamp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"prefetchCount": 99}"#).unwrap();
        let clamped = AppSettings::load_from(&path).expect("load clamped");
        assert_eq!(clamped.prefetch_count, MAX_PREFETCH_COUNT);

        let mut off = clamped;
        off.prefetch_count = 0;
        off.save_to(&path).expect("save 0");
        let reloaded = AppSettings::load_from(&path).expect("reload 0");
        assert_eq!(reloaded.prefetch_count, 0);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn plugin_update_metadata_roundtrips_and_omits_defaults() {
        let default_json = serde_json::to_string(&AppSettings::default()).expect("serialize");
        assert!(!default_json.contains("pluginsCheckedAt"));
        assert!(!default_json.contains("pluginUpdates"));

        let from_legacy: AppSettings = serde_json::from_str(
            r#"{"pluginsChecked": 1700000000, "pluginUpdates": {"demo": "v1.2.0"}}"#,
        )
        .expect("deserialize alias");
        assert_eq!(from_legacy.plugins_checked_at, 1_700_000_000);
        assert_eq!(
            from_legacy.plugin_updates.get("demo").map(String::as_str),
            Some("v1.2.0")
        );

        let path = temp_file_path("plugin-updates.json");
        from_legacy.save_to(&path).expect("save");
        let reloaded = AppSettings::load_from(&path).expect("reload");
        assert_eq!(reloaded.plugins_checked_at, 1_700_000_000);
        assert_eq!(reloaded.plugin_updates, from_legacy.plugin_updates);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn backup_corrupt_file_creates_unique_backups_and_ignores_missing_files() {
        let path = temp_file_path("settings.json");
        assert!(backup_corrupt_file(&path).is_none());

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{broken").unwrap();

        let first = backup_corrupt_file(&path).expect("first backup created");
        let second = backup_corrupt_file(&path).expect("second backup created");
        assert_ne!(first, second);
        assert_eq!(fs::read_to_string(&first).unwrap(), "{broken");
        assert_eq!(fs::read_to_string(&second).unwrap(), "{broken");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
