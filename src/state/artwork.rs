//! Artwork resolution, authenticated disk caching, offline fallback SVG
//! generation, and pixel-based HSV dominant color extraction (`egoist/mygo-music`
//! `artwork.go:822-899`) for Now Playing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ui::theme;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct CachedAccent {
    h: f32,
    s: f32,
    l: f32,
    a: f32,
}

impl From<Hsla> for CachedAccent {
    fn from(c: Hsla) -> Self {
        Self {
            h: c.h,
            s: c.s,
            l: c.l,
            a: c.a,
        }
    }
}

impl CachedAccent {
    fn into_hsla(self) -> Option<Hsla> {
        if self.h.is_finite() && self.s.is_finite() && self.l.is_finite() && self.a.is_finite() {
            Some(hsla(self.h, self.s, self.l, self.a))
        } else {
            None
        }
    }
}

/// Resolved artwork entry ready for UI rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedArtwork {
    /// Local `file://...` URI (or pass-through URI) suitable for `image(...)`.
    pub uri: SharedString,
    /// Vivid dominant cover accent color (consumed by `theme::artwork_fog_colors`
    /// and `theme::artwork_backdrop_colors` without double-muting).
    pub accent: Hsla,
}

/// Resolves `{size}` artwork templates, downloads remote covers using plugin
/// `requestHeaders` into a persistent local disk cache, generates tasteful
/// fallback artwork for offline/missing covers, and extracts a pixel-based
/// dominant cover accent [`Hsla`].
#[derive(Clone)]
pub struct ArtworkLoader {
    cache_dir: PathBuf,
    client: reqwest::Client,
    proxy_clients: Arc<RwLock<HashMap<String, reqwest::Client>>>,
    mem: Arc<RwLock<HashMap<String, ResolvedArtwork>>>,
}

impl ArtworkLoader {
    /// Creates an [`ArtworkLoader`] backed by `cache_dir`.
    pub fn new(cache_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&cache_dir);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(8))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            cache_dir,
            client,
            proxy_clients: Arc::new(RwLock::new(HashMap::new())),
            mem: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    fn client_for_proxy(
        &self,
        proxy: Option<&nsh_music_core::settings::PluginProxyConfig>,
    ) -> reqwest::Client {
        let Some(cfg) = proxy.filter(|p| !p.is_system()) else {
            return self.client.clone();
        };
        let key = cfg.cache_key();
        if let Ok(guard) = self.proxy_clients.read()
            && let Some(c) = guard.get(&key)
        {
            return c.clone();
        }
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(8));
        if cfg.is_direct() {
            builder = builder.no_proxy();
        } else if let Ok(Some(url)) = cfg.to_proxy_url()
            && let Ok(p) = reqwest::Proxy::all(&url)
        {
            let p = p.no_proxy(reqwest::NoProxy::from_string(
                nsh_music_core::settings::LOOPBACK_NO_PROXY,
            ));
            builder = builder.no_proxy().proxy(p);
        } else {
            return self.client.clone();
        }
        let built = builder.build().unwrap_or_else(|_| self.client.clone());
        if let Ok(mut guard) = self.proxy_clients.write() {
            if guard.len() >= 32 {
                guard.clear();
            }
            guard.insert(key, built.clone());
        }
        built
    }

    /// Creates an [`ArtworkLoader`] in the platform's default cache/data path.
    pub fn default_location() -> Self {
        let base =
            nsh_core::element::data_dir().unwrap_or_else(|| std::env::temp_dir().join("nsh-music"));
        Self::new(base.join("artwork-cache"))
    }

    /// Expands `{size}`, `{w}`, `{h}` placeholders (both literal and percent-encoded
    /// `%7Bsize%7D` / `%7bsize%7d` variants) in an artwork template URL.
    pub fn resolve_template(url: &str, size_px: u32) -> String {
        let s = size_px.to_string();
        let out = replace_template_token(url, "size", &s);
        let out = replace_template_token(&out, "w", &s);
        replace_template_token(&out, "h", &s)
    }

    /// Returns the local cache directory.
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    fn ensure_cache_dir(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.cache_dir)
    }

    /// Returns a live in-memory cached entry, evicting it if an external cleaner
    /// removed the backing file from disk while the app was running.
    fn lookup_mem_valid(&self, key: &str) -> Option<ResolvedArtwork> {
        let hit = self.mem.read().ok()?.get(key).cloned()?;
        let uri = hit.uri.as_str();
        let is_remote = uri.starts_with("http://") || uri.starts_with("https://");
        if !is_remote && resolve_local_uri(uri).is_none() {
            if let Ok(mut guard) = self.mem.write() {
                guard.remove(key);
            }
            return None;
        }
        Some(hit)
    }

    /// Prunes in-memory entries whose local cache files were removed externally.
    pub fn prune_missing(&self) {
        if let Ok(mut guard) = self.mem.write() {
            guard.retain(|_, v| {
                let uri = v.uri.as_str();
                uri.starts_with("http://")
                    || uri.starts_with("https://")
                    || resolve_local_uri(uri).is_some()
            });
        }
    }

    /// Synchronous cache lookup checking in-memory cache first, then disk
    /// cover + persisted `.accent` sidecar (without decoding image pixels on
    /// the UI thread), populating the in-memory cache on disk hit.
    pub fn cached(&self, raw_url: &str, size_px: u32) -> Option<ResolvedArtwork> {
        let expanded = Self::resolve_template(raw_url.trim(), size_px);
        let key = cache_key(&expanded, size_px);
        if let Some(hit) = self.lookup_mem_valid(&key) {
            return Some(hit);
        }
        if expanded.is_empty() {
            return None;
        }
        if let Some(local) = resolve_local_uri(&expanded) {
            let accent = self.read_accent_sidecar(&key)?;
            let res = ResolvedArtwork {
                uri: path_to_file_uri(&local).into(),
                accent,
            };
            self.remember(key, res.clone());
            return Some(res);
        }
        let existing = self.find_cached_file(&key)?;
        let accent = self.read_accent_sidecar(&key)?;
        let res = ResolvedArtwork {
            uri: path_to_file_uri(&existing).into(),
            accent,
        };
        self.remember(key, res.clone());
        Some(res)
    }

    /// Clears both the in-memory artwork cache and all cached files on disk.
    pub fn clear(&self) {
        if let Ok(mut guard) = self.mem.write() {
            guard.clear();
        }
        if let Ok(entries) = std::fs::read_dir(&self.cache_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let _ = self.ensure_cache_dir();
    }

    /// Resolves artwork asynchronously (safe to run inside `tokio` / `background`).
    ///
    /// - Empty URLs produce a clean local SVG fallback cover in cache.
    /// - `file://` URLs or existing filesystem paths are reused directly.
    /// - `http://` / `https://` URLs are fetched with `headers` and cached to disk.
    pub async fn load(
        &self,
        raw_url: &str,
        size_px: u32,
        seed: &str,
        headers: &[(String, String)],
    ) -> ResolvedArtwork {
        self.load_with_proxy(raw_url, size_px, seed, headers, None)
            .await
    }

    /// Same as [`Self::load`], routing remote image downloads through `proxy` when configured.
    pub async fn load_with_proxy(
        &self,
        raw_url: &str,
        size_px: u32,
        seed: &str,
        headers: &[(String, String)],
        proxy: Option<&nsh_music_core::settings::PluginProxyConfig>,
    ) -> ResolvedArtwork {
        let expanded = Self::resolve_template(raw_url.trim(), size_px);
        let cache_id = cache_key(if expanded.is_empty() { seed } else { &expanded }, size_px);

        if let Some(hit) = self.lookup_mem_valid(&cache_id) {
            return hit;
        }

        // Local file URI or direct path
        if let Some(local) = resolve_local_uri(&expanded) {
            let accent = self.read_accent_sidecar(&cache_id).unwrap_or_else(|| {
                let extracted = extract_accent_from_path(&local, seed);
                self.write_accent_sidecar(&cache_id, extracted);
                extracted
            });
            let res = ResolvedArtwork {
                uri: path_to_file_uri(&local).into(),
                accent,
            };
            self.remember(cache_id, res.clone());
            return res;
        }

        // Remote HTTP(S) image with plugin requestHeaders & optional plugin proxy
        if expanded.starts_with("http://") || expanded.starts_with("https://") {
            if let Some(existing) = self.find_cached_file(&cache_id) {
                let accent = self.read_accent_sidecar(&cache_id).unwrap_or_else(|| {
                    let extracted = extract_accent_from_path(&existing, &expanded);
                    self.write_accent_sidecar(&cache_id, extracted);
                    extracted
                });
                let res = ResolvedArtwork {
                    uri: path_to_file_uri(&existing).into(),
                    accent,
                };
                self.remember(cache_id, res.clone());
                return res;
            }

            if let Ok(resolved) = self
                .fetch_and_cache(&expanded, &cache_id, headers, proxy)
                .await
            {
                self.remember(cache_id, resolved.clone());
                return resolved;
            }
        }

        // Fallback generated SVG artwork when remote URL is empty or fails to load
        let fallback =
            self.generate_fallback(&cache_id, if seed.is_empty() { &expanded } else { seed });
        self.remember(cache_id, fallback.clone());
        fallback
    }

    /// Extracts a deterministic cover accent [`Hsla`] synchronously from a seed or URL.
    pub fn accent_for_seed(seed: &str) -> Hsla {
        let (start, _) = theme::fallback_cover_gradient(seed);
        start
    }

    /// Generates and caches a clean SVG fallback cover for missing/offline artwork.
    pub fn generate_fallback(&self, key: &str, seed: &str) -> ResolvedArtwork {
        let (hsla_a, _) = theme::fallback_cover_gradient(seed);
        let path = self.cache_dir.join(format!("fallback-{key}.svg"));
        if !path.is_file() {
            let _ = self.ensure_cache_dir();
            let svg = theme::fallback_cover_svg(seed);
            let _ = std::fs::write(&path, svg.as_bytes());
        }
        ResolvedArtwork {
            uri: path_to_file_uri(&path).into(),
            accent: hsla_a,
        }
    }

    async fn fetch_and_cache(
        &self,
        url: &str,
        cache_id: &str,
        headers: &[(String, String)],
        proxy: Option<&nsh_music_core::settings::PluginProxyConfig>,
    ) -> Result<ResolvedArtwork, String> {
        let client = self.client_for_proxy(proxy);
        let mut req = client.get(url);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        if bytes.is_empty() {
            return Err("empty artwork payload".to_owned());
        }

        let ext = guess_extension(&content_type, &bytes);
        let dest = self.cache_dir.join(format!("{cache_id}.{ext}"));
        let tmp = self.cache_dir.join(format!("{cache_id}.{ext}.part"));
        self.ensure_cache_dir().map_err(|e| e.to_string())?;
        if let Err(err) = std::fs::write(&tmp, &bytes).and_then(|()| std::fs::rename(&tmp, &dest)) {
            let _ = std::fs::remove_file(&tmp);
            if !dest.is_file() {
                return Err(err.to_string());
            }
        }

        let accent = extract_accent_from_bytes(&bytes, url);
        self.write_accent_sidecar(cache_id, accent);
        Ok(ResolvedArtwork {
            uri: path_to_file_uri(&dest).into(),
            accent,
        })
    }

    fn accent_sidecar_path(&self, cache_id: &str) -> PathBuf {
        self.cache_dir.join(format!("{cache_id}.accent"))
    }

    fn read_accent_sidecar(&self, cache_id: &str) -> Option<Hsla> {
        let bytes = std::fs::read(self.accent_sidecar_path(cache_id)).ok()?;
        let parsed: CachedAccent = serde_json::from_slice(&bytes).ok()?;
        parsed.into_hsla()
    }

    fn write_accent_sidecar(&self, cache_id: &str, accent: Hsla) {
        let Ok(bytes) = serde_json::to_vec(&CachedAccent::from(accent)) else {
            return;
        };
        let _ = self.ensure_cache_dir();
        let dest = self.accent_sidecar_path(cache_id);
        let tmp = self.cache_dir.join(format!("{cache_id}.accent.part"));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &dest);
        }
    }

    fn find_cached_file(&self, cache_id: &str) -> Option<PathBuf> {
        for ext in ["jpg", "png", "webp", "svg", "bin"] {
            let candidate = self.cache_dir.join(format!("{cache_id}.{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    fn remember(&self, key: String, resolved: ResolvedArtwork) {
        if let Ok(mut guard) = self.mem.write() {
            if guard.len() > 256 {
                guard.clear();
            }
            guard.insert(key, resolved);
        }
    }
}

fn cache_key(url: &str, size_px: u32) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    hasher.update(b":");
    hasher.update(size_px.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(24);
    for b in &digest[..12] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn resolve_local_uri(uri: &str) -> Option<PathBuf> {
    if uri.is_empty() || uri.starts_with("http://") || uri.starts_with("https://") {
        return None;
    }
    if let Some(rest) = uri.strip_prefix("file://") {
        if let Ok(parsed) = url::Url::parse(uri)
            && let Ok(path) = parsed.to_file_path()
        {
            return path.is_file().then_some(path);
        }
        // Fallback for Windows `file:///C:/...` URIs (strip leading `/` before drive letter).
        let normalized = rest
            .strip_prefix('/')
            .filter(|tail| tail.as_bytes().get(1) == Some(&b':'))
            .unwrap_or(rest);
        let path = PathBuf::from(normalized);
        return path.is_file().then_some(path);
    }
    let path = PathBuf::from(uri);
    path.is_file().then_some(path)
}

fn path_to_file_uri(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.starts_with("file://") {
        s.into_owned()
    } else if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{}", s.replace('\\', "/"))
    }
}

fn guess_extension(content_type: &str, bytes: &[u8]) -> &'static str {
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("png") || bytes.starts_with(&[137, b'P', b'N', b'G']) {
        "png"
    } else if ct.contains("webp")
        || (bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
    {
        "webp"
    } else if ct.contains("svg") || bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml") {
        "svg"
    } else if ct.contains("jpeg") || ct.contains("jpg") || bytes.starts_with(&[255, 216, 255]) {
        "jpg"
    } else {
        "bin"
    }
}

fn extract_accent_from_path(path: &Path, seed: &str) -> Hsla {
    if let Ok(bytes) = std::fs::read(path) {
        extract_accent_from_bytes(&bytes, seed)
    } else {
        ArtworkLoader::accent_for_seed(seed)
    }
}

/// Extracts the most vivid dominant cover [`Hsla`] from image bytes using real
/// pixel decoding and HSV hue-bucket voting matching `egoist/mygo-music`
/// (`internal/app/artwork.go:822-899`).
///
/// - Raster images (JPEG / PNG / WebP): decoded via `image::load_from_memory`,
///   block-averaged to `24×24`, voted into 18 hue buckets weighted by `s*s*v`
///   (ignoring `s < 0.15 || v < 0.15`), falling back to mean gray when the best
///   bucket weight is `< 2.0`, and converted with `theme::raw_accent_from_rgb`.
/// - SVG images: reads the first `stop-color="#rrggbb"` stop into `raw_accent_from_rgb`.
/// - Undecodable inputs: falls back cleanly to `ArtworkLoader::accent_for_seed`.
pub(crate) fn extract_accent_from_bytes(bytes: &[u8], seed: &str) -> Hsla {
    if let Ok(text) = std::str::from_utf8(bytes)
        && let Some(idx) = text.find("stop-color=\"#")
    {
        let start = idx + "stop-color=\"#".len();
        if text.len() >= start + 6
            && let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&text[start..start + 2], 16),
                u8::from_str_radix(&text[start + 2..start + 4], 16),
                u8::from_str_radix(&text[start + 4..start + 6], 16),
            )
        {
            return theme::raw_accent_from_rgb(r, g, b);
        }
    }

    if let Ok(img) = image::load_from_memory(bytes) {
        return dominant_color_from_image(&img);
    }

    ArtworkLoader::accent_for_seed(seed)
}

/// Computes the dominant RGB color of `img` matching `mygo-music` `dominantColor`:
/// averages down to `24×24`, tallies 18 HSV hue buckets weighted by `s * s * v`,
/// ignores desaturated/dark pixels (`s < 0.15 || v < 0.15`), and returns mean gray
/// if no vivid bucket reaches weight `2.0`.
fn dominant_color_from_image(img: &image::DynamicImage) -> Hsla {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return theme::default_artwork_accent();
    }

    const GRID: u32 = 24;
    const BUCKETS: usize = 18;

    let mut weight = [0.0_f64; BUCKETS];
    let mut sum = [[0.0_f64; 3]; BUCKETS];
    let mut gray = [0.0_f64; 3];
    let total_cells = (GRID * GRID) as f64;

    for gy in 0..GRID {
        let y0 = (gy * h) / GRID;
        let y1 = (((gy + 1) * h) / GRID).max(y0 + 1).min(h);
        let step_y = ((y1 - y0) / 4).max(1);

        for gx in 0..GRID {
            let x0 = (gx * w) / GRID;
            let x1 = (((gx + 1) * w) / GRID).max(x0 + 1).min(w);
            let step_x = ((x1 - x0) / 4).max(1);

            let mut sr: u32 = 0;
            let mut sg: u32 = 0;
            let mut sb: u32 = 0;
            let mut cnt: u32 = 0;

            let mut yy = y0;
            while yy < y1 {
                let mut xx = x0;
                while xx < x1 {
                    let px = rgb.get_pixel(xx, yy).0;
                    sr += u32::from(px[0]);
                    sg += u32::from(px[1]);
                    sb += u32::from(px[2]);
                    cnt += 1;
                    xx += step_x;
                }
                yy += step_y;
            }

            let inv = 1.0 / (f64::from(cnt.max(1)) * 255.0);
            let r = f64::from(sr) * inv;
            let g = f64::from(sg) * inv;
            let b = f64::from(sb) * inv;

            gray[0] += r;
            gray[1] += g;
            gray[2] += b;

            let (hue, sat, val) = rgb_to_hsv(r, g, b);
            if sat < 0.15 || val < 0.15 {
                continue;
            }
            let w_px = sat * sat * val;
            let k = ((hue / 360.0 * BUCKETS as f64) as usize) % BUCKETS;
            weight[k] += w_px;
            sum[k][0] += r * w_px;
            sum[k][1] += g * w_px;
            sum[k][2] += b * w_px;
        }
    }

    let mut best = 0;
    for k in 1..BUCKETS {
        if weight[k] > weight[best] {
            best = k;
        }
    }

    let (r_out, g_out, b_out) = if weight[best] < 2.0 {
        (
            ((gray[0] / total_cells) * 255.0).clamp(0.0, 255.0) as u8,
            ((gray[1] / total_cells) * 255.0).clamp(0.0, 255.0) as u8,
            ((gray[2] / total_cells) * 255.0).clamp(0.0, 255.0) as u8,
        )
    } else {
        let bw = weight[best];
        (
            ((sum[best][0] / bw) * 255.0).clamp(0.0, 255.0) as u8,
            ((sum[best][1] / bw) * 255.0).clamp(0.0, 255.0) as u8,
            ((sum[best][2] / bw) * 255.0).clamp(0.0, 255.0) as u8,
        )
    };

    theme::raw_accent_from_rgb(r_out, g_out, b_out)
}

fn rgb_to_hsv(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let mx = r.max(g.max(b));
    let mn = r.min(g.min(b));
    let v = mx;
    if mx <= 0.0 {
        return (0.0, 0.0, 0.0);
    }
    let d = mx - mn;
    let s = d / mx;
    let mut h = if d <= 0.0 {
        0.0
    } else if (mx - r).abs() < f64::EPSILON {
        (((g - b) / d) % 6.0) * 60.0
    } else if (mx - g).abs() < f64::EPSILON {
        ((b - r) / d + 2.0) * 60.0
    } else {
        ((r - g) / d + 4.0) * 60.0
    };
    if h < 0.0 {
        h += 360.0;
    }
    (h, s, v)
}

fn replace_template_token(input: &str, token: &str, value: &str) -> String {
    let literal = format!("{{{token}}}");
    let mut out = input.replace(&literal, value);
    for open in ["%7B", "%7b"] {
        for close in ["%7D", "%7d"] {
            let encoded = format!("{open}{token}{close}");
            if out.contains(&encoded) {
                out = out.replace(&encoded, value);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};

    use super::extract_accent_from_bytes;

    fn encode_solid_png(r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut img = RgbImage::new(32, 32);
        for px in img.pixels_mut() {
            *px = Rgb([r, g, b]);
        }
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode test png");
        out.into_inner()
    }

    #[test]
    fn dominant_color_extracts_vivid_hue_and_preserves_gray() {
        let blue_png = encode_solid_png(30, 110, 235);
        let blue = extract_accent_from_bytes(&blue_png, "blue-test");
        assert!(
            blue.s > 0.5,
            "vivid blue cover must stay saturated: {blue:?}"
        );
        assert!(
            (0.55..0.68).contains(&blue.h),
            "blue cover hue expected near 0.60, got {}",
            blue.h
        );

        let gray_png = encode_solid_png(132, 132, 132);
        let gray = extract_accent_from_bytes(&gray_png, "gray-test");
        assert!(
            gray.s < 0.05,
            "neutral gray cover must stay neutral: {gray:?}"
        );
    }

    #[test]
    fn cached_resolves_disk_cover_and_accent_sidecar_across_restarts_and_clear_wipes() {
        let dir = std::env::temp_dir().join(format!(
            "nsh-music-artwork-cache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let url = "https://cdn.example.com/album/{size}/cover.png";
        let expanded = super::ArtworkLoader::resolve_template(url, 600);
        let key = super::cache_key(&expanded, 600);
        let blue_png = encode_solid_png(30, 110, 235);
        let expected_accent = extract_accent_from_bytes(&blue_png, &expanded);

        // Simulate a prior app run having written cover + .accent sidecar to disk.
        let loader1 = super::ArtworkLoader::new(dir.clone());
        std::fs::write(dir.join(format!("{key}.png")), &blue_png).expect("write cached png");
        loader1.write_accent_sidecar(&key, expected_accent);

        // Fresh ArtworkLoader simulates cold app restart (empty mem map).
        let loader2 = super::ArtworkLoader::new(dir.clone());
        let hit = loader2
            .cached(url, 600)
            .expect("cached() must hit disk cover + accent sidecar synchronously on frame 0");
        assert!(hit.uri.ends_with(&format!("{key}.png")));
        assert!((hit.accent.h - expected_accent.h).abs() < 1e-4);
        assert!((hit.accent.s - expected_accent.s).abs() < 1e-4);
        assert!((hit.accent.l - expected_accent.l).abs() < 1e-4);

        // clear() wipes both in-memory map and disk cache files.
        loader2.clear();
        assert!(loader2.cached(url, 600).is_none());
        let remaining = std::fs::read_dir(&dir)
            .expect("read cache dir")
            .flatten()
            .count();
        assert_eq!(remaining, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_template_expands_literal_and_percent_encoded_placeholders() {
        let qishui = "https://p3-luna.douyinpic.com/img/tos-cn-v-2774c002/oAHeIMIGA4eCCeCA5r8F1h0I7AL9ZmKisxEeYA~tplv-b829550vbb-resize:%7Bsize%7D:%7Bsize%7D.png";
        assert_eq!(
            super::ArtworkLoader::resolve_template(qishui, 400),
            "https://p3-luna.douyinpic.com/img/tos-cn-v-2774c002/oAHeIMIGA4eCCeCA5r8F1h0I7AL9ZmKisxEeYA~tplv-b829550vbb-resize:400:400.png"
        );

        let mixed = "https://cdn.example.com/%7bsize%7D/%7Bsize%7d/%7bw%7d/%7Bh%7D.jpg";
        assert_eq!(
            super::ArtworkLoader::resolve_template(mixed, 300),
            "https://cdn.example.com/300/300/300/300.jpg"
        );

        let literal = "https://cdn.example.com/{size}/{w}x{h}.webp";
        assert_eq!(
            super::ArtworkLoader::resolve_template(literal, 600),
            "https://cdn.example.com/600/600x600.webp"
        );
    }

    #[test]
    fn external_cache_dir_deletion_invalidates_mem_and_recreates_dir() {
        let dir = std::env::temp_dir().join(format!(
            "nsh-music-artwork-external-wipe-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let url = "https://cdn.example.com/album/{size}/wipe.png";
        let expanded = super::ArtworkLoader::resolve_template(url, 400);
        let key = super::cache_key(&expanded, 400);
        let png = encode_solid_png(220, 60, 90);
        let accent = extract_accent_from_bytes(&png, &expanded);

        let loader = super::ArtworkLoader::new(dir.clone());
        std::fs::write(dir.join(format!("{key}.png")), &png).expect("write png");
        loader.write_accent_sidecar(&key, accent);

        // Populate in-memory cache from disk.
        assert!(loader.cached(url, 400).is_some());

        // Simulate an external cleaner deleting the entire artwork cache directory.
        std::fs::remove_dir_all(&dir).expect("externally delete artwork cache dir");
        assert!(!dir.exists());

        // cached() must detect the missing file, evict the dead mem entry, and return None.
        assert!(
            loader.cached(url, 400).is_none(),
            "cached() must not return dead file:// URIs after external cache cleanup"
        );

        // Generating fallback artwork & writing accent sidecars must recreate cache_dir cleanly.
        let fb = loader.generate_fallback("seed-key", "seed-title");
        let fb_path = super::resolve_local_uri(fb.uri.as_str())
            .expect("fallback SVG must exist on disk after recreating cache_dir");
        assert!(fb_path.is_file());
        let svg_text = std::fs::read_to_string(&fb_path).expect("read fallback SVG");
        assert!(
            svg_text.contains(r#"width="400" height="400""#),
            "fallback SVG must specify explicit pixel dimensions"
        );

        loader.write_accent_sidecar("seed-key", accent);
        assert!(loader.read_accent_sidecar("seed-key").is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
