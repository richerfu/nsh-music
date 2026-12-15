//! Unified playback queue continuation for paginated lists (`Liked`, `Show`,
//! `SearchTracks`) and endless radio stations (`Station`), with two-way sync
//! between `AudioEngine`'s background auto-refill and UI page signals.

use super::*;
use nsh_music_audio::{QueueRefillBatch, QueueRefillCallback};

/// Identifies which paginated list or radio station backs the active queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueOrigin {
    Liked {
        source_id: String,
    },
    Show {
        source_id: String,
        show_id: String,
    },
    SearchTracks {
        source_id: String,
        query: String,
    },
    Station {
        source_id: String,
        station_id: String,
    },
}

impl QueueOrigin {
    pub(super) fn source_id(&self) -> &str {
        match self {
            Self::Liked { source_id }
            | Self::Show { source_id, .. }
            | Self::SearchTracks { source_id, .. }
            | Self::Station { source_id, .. } => source_id,
        }
    }
}

struct QueueContinuationState {
    offset: usize,
    has_more: bool,
    seen_ids: HashSet<String>,
    pending_ui_sync: Vec<(Vec<Track>, bool)>,
}

pub(super) struct QueueContinuation {
    origin: QueueOrigin,
    state: Mutex<QueueContinuationState>,
    has_pending_ui_sync: AtomicBool,
}

impl QueueContinuation {
    fn new(
        origin: QueueOrigin,
        initial_tracks: &[Track],
        initial_offset: usize,
        has_more: bool,
    ) -> Self {
        let seen_ids: HashSet<String> = initial_tracks
            .iter()
            .filter(|t| !t.id.is_empty())
            .map(|t| t.id.clone())
            .collect();
        Self {
            origin,
            state: Mutex::new(QueueContinuationState {
                offset: initial_offset,
                has_more,
                seen_ids,
                pending_ui_sync: Vec::new(),
            }),
            has_pending_ui_sync: AtomicBool::new(false),
        }
    }

    pub(super) fn has_more(&self) -> bool {
        self.state.lock().map(|g| g.has_more).unwrap_or(false)
    }

    fn build_refill_callback(
        handle: Arc<QueueContinuation>,
        src: Arc<dyn MusicSource>,
    ) -> QueueRefillCallback {
        Arc::new(move |_| {
            let (req_offset, has_more) = match handle.state.lock() {
                Ok(g) => (g.offset, g.has_more),
                Err(_) => return QueueRefillBatch::default(),
            };
            if !has_more {
                return QueueRefillBatch {
                    tracks: Vec::new(),
                    has_more: false,
                };
            }

            let fetched: Result<(Vec<Track>, bool), SourceError> = match &handle.origin {
                QueueOrigin::Liked { .. } => src.liked(req_offset).map(|p| (p.tracks, p.more)),
                QueueOrigin::Show { show_id, .. } => {
                    src.show(show_id, req_offset).map(|p| (p.episodes, p.more))
                }
                QueueOrigin::SearchTracks { query, .. } => src
                    .search(query, SearchKind::Tracks, req_offset)
                    .map(|r| (r.tracks, r.more)),
                QueueOrigin::Station { station_id, .. } => {
                    // Match `mygo-music`'s `radioFeed`: retry up to 3 times if a station
                    // batch contains only unavailable tracks.
                    let mut tracks = Vec::new();
                    let mut last_err = None;
                    for _ in 0..3 {
                        match src.station_next(station_id) {
                            Ok(batch) => {
                                let playable: Vec<Track> =
                                    batch.into_iter().filter(|t| !t.unavailable).collect();
                                if !playable.is_empty() {
                                    tracks = playable;
                                    break;
                                }
                            }
                            Err(err) => {
                                last_err = Some(err);
                                break;
                            }
                        }
                    }
                    match last_err {
                        Some(err) => Err(err),
                        None => Ok((tracks, true)),
                    }
                }
            };

            let Ok((raw_tracks, page_more)) = fetched else {
                // Keep `has_more` armed on transient errors so a later manual skip
                // or track change can retry without spinning.
                return QueueRefillBatch {
                    tracks: Vec::new(),
                    has_more: true,
                };
            };

            let Ok(mut state) = handle.state.lock() else {
                return QueueRefillBatch::default();
            };

            let mut added = Vec::new();
            for track in raw_tracks {
                if track.id.is_empty() || state.seen_ids.insert(track.id.clone()) {
                    added.push(track);
                }
            }

            if matches!(handle.origin, QueueOrigin::Station { .. }) {
                return QueueRefillBatch {
                    tracks: added,
                    has_more: true,
                };
            }

            if state.offset == req_offset {
                state.offset += added.len();
                let next_more = page_more && !added.is_empty();
                state.has_more = next_more;
                if !added.is_empty() || !next_more {
                    state.pending_ui_sync.push((added.clone(), next_more));
                    handle.has_pending_ui_sync.store(true, Ordering::Release);
                }
                QueueRefillBatch {
                    tracks: added,
                    has_more: next_more,
                }
            } else {
                // A concurrent UI pagination request already advanced `state.offset`.
                // Preserve its `has_more` flag instead of falsely exhausting pagination.
                state.offset += added.len();
                let current_more = state.has_more;
                if !added.is_empty() {
                    state.pending_ui_sync.push((added.clone(), current_more));
                    handle.has_pending_ui_sync.store(true, Ordering::Release);
                }
                QueueRefillBatch {
                    tracks: added,
                    has_more: current_more,
                }
            }
        })
    }
}

impl AppStore {
    pub(super) fn has_active_queue_continuation(&self) -> bool {
        self.queue_continuation
            .with(|opt| opt.as_ref().is_some_and(|h| h.has_more()))
    }

    pub(super) fn play_list_with_continuation(
        &self,
        tracks: Vec<Track>,
        start_index: usize,
        continuation: Option<(QueueOrigin, usize, bool)>,
    ) {
        if tracks.is_empty() {
            return;
        }
        let idx = start_index.min(tracks.len() - 1);
        let selected = tracks[idx].clone();
        self.playback_gen.with(|g| *g = g.wrapping_add(1));
        self.pending_seek.replace(None);
        self.pending_play_intent.replace(None);

        let mut station_id = None;
        let mut refill_cb: Option<QueueRefillCallback> = None;
        let mut handle_slot: Option<Arc<QueueContinuation>> = None;

        if let Some((origin, offset, has_more)) = continuation {
            if let QueueOrigin::Station {
                station_id: ref sid,
                ..
            } = origin
            {
                station_id = Some(sid.clone());
            }
            if has_more {
                let src = self.source_by_id(origin.source_id());
                let handle = Arc::new(QueueContinuation::new(origin, &tracks, offset, true));
                refill_cb = Some(QueueContinuation::build_refill_callback(
                    Arc::clone(&handle),
                    src,
                ));
                handle_slot = Some(handle);
            }
        }

        self.active_station_id.replace(station_id);
        self.queue_continuation.replace(handle_slot);

        self.audio.with(|a| {
            a.set_queue_refill(None);
            a.play_queue(tracks.clone(), idx);
            if let Some(cb) = refill_cb {
                a.set_queue_refill(Some(cb));
            }
        });

        batch(|| {
            self.queue.set(tracks);
            self.current_index.set(Some(idx));
            self.current_track.set(Some(selected.clone()));
            self.playback_status.set(PlaybackStatus::Playing);
            self.is_playing.set(true);
            self.scrubber_preview_ms.set(None);
            self.position_ms.set(0);
            self.duration_ms.set(selected.duration.max(0) as u64);
        });
        self.on_track_changed(&selected);
    }

    /// Plays the active source's Liked Songs list starting from `start_index`,
    /// automatically loading subsequent pages as playback approaches the end.
    pub fn play_liked(&self, start_index: usize) {
        let tracks = self.liked_tracks.get_untracked();
        if tracks.is_empty() {
            return;
        }
        let offset = tracks.len();
        let more = self.liked_more.get_untracked();
        let source_id = self.active_source_id.get_untracked();
        self.play_list_with_continuation(
            tracks,
            start_index,
            Some((QueueOrigin::Liked { source_id }, offset, more)),
        );
    }

    /// Shuffles and plays the active source's Liked Songs list, continuing into
    /// unloaded pages once the loaded page nears its end.
    pub fn shuffle_play_liked(&self) {
        let mut tracks = self.liked_tracks.get_untracked();
        if tracks.is_empty() {
            return;
        }
        if !self.shuffle.get_untracked() {
            self.toggle_shuffle();
        }
        let offset = tracks.len();
        let more = self.liked_more.get_untracked();
        let source_id = self.active_source_id.get_untracked();
        let seed = (nsh_core::time::unix_ms() as usize) % tracks.len();
        tracks.rotate_left(seed);
        self.play_list_with_continuation(
            tracks,
            0,
            Some((QueueOrigin::Liked { source_id }, offset, more)),
        );
    }

    /// Plays episodes of the currently open podcast show starting from `start_index`,
    /// continuing into subsequent paginated episodes automatically.
    pub fn play_active_show(&self, start_index: usize) {
        let Some((show_id, episodes, more)) = self.active_show.with_untracked(|opt| {
            opt.as_ref().map(|page| {
                (
                    page.show.id.clone(),
                    page.episodes.clone(),
                    page.more && !page.show.id.is_empty(),
                )
            })
        }) else {
            return;
        };
        if episodes.is_empty() {
            return;
        }
        let offset = episodes.len();
        let source_id = self.active_source_id.get_untracked();
        self.play_list_with_continuation(
            episodes,
            start_index,
            Some((QueueOrigin::Show { source_id, show_id }, offset, more)),
        );
    }

    /// Loads page 0 of a podcast show and starts playing its episodes with automatic
    /// pagination continuation.
    pub fn play_show(&self, show_id: &str) {
        let show_id = show_id.trim().to_owned();
        if show_id.is_empty() {
            return;
        }
        let source_id = self.active_source_id.get_untracked();
        let src_gen = self.source_gen.get_untracked();
        let src = self.active_source();
        let store = *self;
        self.spawn_app(async move {
            let sid_bg = show_id.clone();
            let res = blocking(move || src.show(&sid_bg, 0)).await;
            if store.source_gen.get_untracked() != src_gen
                || store.active_source_id.get_untracked() != source_id
            {
                return;
            }
            if let Ok(Ok(mut page)) = res
                && !page.episodes.is_empty()
            {
                if page.show.id.is_empty() {
                    page.show.id = show_id.clone();
                }
                store
                    .show_detail_cache
                    .with(|c| c.insert((source_id.clone(), show_id.clone()), page.clone()));
                let offset = page.episodes.len();
                let more = page.more;
                store.play_list_with_continuation(
                    page.episodes,
                    0,
                    Some((QueueOrigin::Show { source_id, show_id }, offset, more)),
                );
            }
        });
    }

    /// Plays the active search results (`SearchKind::Tracks`) starting from `start_index`,
    /// continuing into subsequent search pages automatically.
    pub fn play_search_tracks(&self, start_index: usize) {
        let (tracks, more) = self
            .search_results
            .with_untracked(|r| (r.tracks.clone(), r.more));
        if tracks.is_empty() {
            return;
        }
        let query = self.search_query.get_untracked().trim().to_owned();
        let source_id = self.active_source_id.get_untracked();
        let offset = tracks.len();
        let continuation = (!query.is_empty()).then_some((
            QueueOrigin::SearchTracks { source_id, query },
            offset,
            more,
        ));
        self.play_list_with_continuation(tracks, start_index, continuation);
    }

    /// Mirrors tracks loaded by UI pagination (`load_more_*`) into the active
    /// playback queue if the queue originated from the same paginated list.
    pub(super) fn sync_loaded_page_to_active_queue(
        &self,
        origin: &QueueOrigin,
        added_tracks: &[Track],
        new_offset: usize,
        has_more: bool,
    ) {
        let Some(handle) = self
            .queue_continuation
            .with(|opt| opt.as_ref().filter(|h| &h.origin == origin).cloned())
        else {
            return;
        };

        let to_append = match handle.state.lock() {
            Ok(mut state) => {
                let mut extra = Vec::new();
                for track in added_tracks {
                    if track.id.is_empty() || state.seen_ids.insert(track.id.clone()) {
                        extra.push(track.clone());
                    }
                }
                state.offset = state.offset.max(new_offset);
                state.has_more = has_more;
                extra
            }
            Err(_) => return,
        };

        if !to_append.is_empty() {
            self.audio.with(|a| a.append_queue(to_append.clone()));
            self.queue.update(|q| {
                let mut seen: HashSet<(String, String)> = q
                    .iter()
                    .filter(|t| !t.id.is_empty())
                    .map(|t| (t.source.clone(), t.id.clone()))
                    .collect();
                for track in to_append {
                    if track.id.is_empty() || seen.insert((track.source.clone(), track.id.clone()))
                    {
                        q.push(track);
                    }
                }
            });
        }
        if !has_more {
            self.audio.with(|a| a.set_queue_refill(None));
            self.queue_continuation.replace(None);
        }
    }

    /// Keeps an active `QueueOrigin::Liked` offset in sync when the user likes
    /// or unlikes a track while playing their Liked list.
    pub(super) fn notify_liked_mutated(&self, source_id: &str, track_id: &str, liked: bool) {
        if track_id.is_empty() {
            return;
        }
        let handle = self.queue_continuation.with(|opt| {
            opt.as_ref()
                .filter(|h| {
                    matches!(
                        &h.origin,
                        QueueOrigin::Liked { source_id: sid } if sid == source_id
                    )
                })
                .cloned()
        });
        if let Some(handle) = handle
            && let Ok(mut state) = handle.state.lock()
        {
            if liked {
                if state.seen_ids.insert(track_id.to_owned()) {
                    state.offset = state.offset.saturating_add(1);
                }
            } else if state.seen_ids.remove(track_id) {
                state.offset = state.offset.saturating_sub(1);
            }
        }
    }

    /// Drains any pages fetched by `AudioEngine`'s background queue refill and
    /// mirrors them back into the matching UI page signal (Liked / Show / Search).
    pub(super) fn sync_queue_continuation_to_ui(&self) {
        let Some(handle) = self.queue_continuation.with(|opt| opt.clone()) else {
            return;
        };
        if !handle.has_pending_ui_sync.swap(false, Ordering::AcqRel) {
            return;
        }
        let batches = match handle.state.lock() {
            Ok(mut state) => std::mem::take(&mut state.pending_ui_sync),
            Err(_) => return,
        };
        if batches.is_empty() {
            return;
        }

        let mut merged_tracks = Vec::new();
        let mut final_more = true;
        for (tracks, more) in batches {
            merged_tracks.extend(tracks);
            final_more = more;
        }

        let active_source = self.active_source_id.get_untracked();
        match &handle.origin {
            QueueOrigin::Liked { source_id } if *source_id == active_source => {
                let mut added_ids = Vec::new();
                self.liked_tracks.update(|list| {
                    let mut seen: HashSet<String> = list.iter().map(|t| t.id.clone()).collect();
                    for track in merged_tracks {
                        if track.id.is_empty() || seen.insert(track.id.clone()) {
                            if !track.id.is_empty() {
                                added_ids.push(track.id.clone());
                            }
                            list.push(track);
                        }
                    }
                });
                batch(|| {
                    if !added_ids.is_empty() {
                        self.liked_ids.update(|ids| {
                            for id in added_ids {
                                ids.insert(id);
                            }
                        });
                    }
                    self.liked_more.set(final_more);
                    self.liked_error.set(None);
                });
                self.sync_current_favorite();
            }
            QueueOrigin::Show { source_id, show_id } if *source_id == active_source => {
                let mut updated_page: Option<ShowPage> = None;
                self.active_show.update(|opt| {
                    if let Some(cur) = opt
                        && cur.show.id == *show_id
                    {
                        let mut seen: HashSet<String> =
                            cur.episodes.iter().map(|e| e.id.clone()).collect();
                        for ep in merged_tracks {
                            if ep.id.is_empty() || seen.insert(ep.id.clone()) {
                                cur.episodes.push(ep);
                            }
                        }
                        cur.more = final_more;
                        updated_page = Some(cur.clone());
                    }
                });
                if let Some(page) = updated_page {
                    self.show_episodes_error.set(None);
                    self.show_detail_cache
                        .with(|c| c.insert((source_id.clone(), show_id.clone()), page));
                }
            }
            QueueOrigin::SearchTracks { source_id, query }
                if *source_id == active_source
                    && self.search_tab.get_untracked() == SearchKind::Tracks
                    && self.search_query.with_untracked(|q| q.trim() == query) =>
            {
                let mut snapshot: Option<SearchResult> = None;
                self.search_results.update(|cur| {
                    let mut seen: HashSet<String> =
                        cur.tracks.iter().map(|t| t.id.clone()).collect();
                    for track in merged_tracks {
                        if track.id.is_empty() || seen.insert(track.id.clone()) {
                            cur.tracks.push(track);
                        }
                    }
                    cur.more = final_more;
                    if !cur.is_empty() {
                        snapshot = Some(cur.clone());
                    }
                });
                self.search_error.set(None);
                if let Some(res) = snapshot {
                    self.search_pages
                        .with(|c| c.insert((query.clone(), SearchKind::Tracks), res));
                }
            }
            _ => {}
        }

        if !final_more {
            self.queue_continuation.replace(None);
        }
    }
}
