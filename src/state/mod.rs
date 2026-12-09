//! Application state store, artwork cache loader, and app updater for `nsh-music`.

pub mod artwork;
pub mod store;
pub mod updater;
pub mod web_cookies;

pub use artwork::{ArtworkLoader, ResolvedArtwork};
pub use store::{
    ActiveModal, AppStore, AppWindow, NowPlayingMode, NowPlayingPanel, NowPlayingStageStyle,
    PluginUpdateCheckState, Route, SettingsSection, SourceEntry, provide_store, use_store,
};
pub use updater::{AppUpdateInfo, AppUpdateState, RelaunchStrategy, UpdateAction};
