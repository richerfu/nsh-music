//! Hearts belong to a source and a track. The paged library alone cannot
//! answer whether a search hit (or an episode) has already been liked.
use super::*;

#[derive(Clone, Copy)]
enum LikeStatus {
    Requested,
    Known(bool),
    Saving(bool),
}

#[derive(Default)]
pub(super) struct LikeRequests {
    generation: u64,
    states: HashMap<(String, String), LikeStatus>,
    queued: HashMap<String, Vec<String>>,
}

impl AppStore {
    pub(super) fn reset_like_requests(&self) {
        self.like_requests.with(|state| {
            state.generation = state.generation.wrapping_add(1);
            state.queued.clear();
            state.states.clear();
        });
        self.like_revision.update(|n| *n = n.wrapping_add(1));
    }

    pub(super) fn reset_account_likes(&self, source: &str) {
        batch(|| {
            self.reset_like_requests();
            if self.active_source_id.with_untracked(|id| id == source) {
                self.clear_search();
                self.forget_search_pages();
                self.liked_ids.set(HashSet::new());
                self.liked_tracks.set(Vec::new());
                self.liked_more.set(false);
                self.liked_loading_more.set(false);
                self.liked_error.set(None);
            }
        });
    }

    fn like_source(&self, track: &Track) -> String {
        if track.source.is_empty() {
            self.active_source_id.get()
        } else {
            track.source.clone()
        }
    }

    pub fn can_like_track(&self, track: &Track) -> bool {
        if track.id.is_empty() {
            return false;
        }
        let source = self.like_source(track);
        let cap = if track.is_episode() {
            "likeEpisode"
        } else {
            "like"
        };
        self.sources.with(|entries| {
            entries
                .iter()
                .any(|e| e.info.id == source && e.capabilities.contains(cap))
        })
    }

    pub fn can_like_current(&self) -> bool {
        self.current_track
            .with(|t| t.as_ref().is_some_and(|tr| self.can_like_track(tr)))
    }

    pub fn track_is_liked(&self, track: &Track) -> bool {
        if track.id.is_empty() {
            return false;
        }
        let source = self.like_source(track);
        let _ = self.like_revision.get();
        let key = (source.clone(), track.id.clone());
        let status = self
            .like_requests
            .with(|state| state.states.get(&key).copied());
        if let Some(LikeStatus::Saving(value)) = status {
            return value;
        }
        let listed = self.active_source_id.with(|id| id == &source)
            && self.liked_ids.with(|ids| ids.contains(&track.id));
        if let Some(LikeStatus::Known(value)) = status {
            return listed || value;
        }
        if !listed
            && status.is_none()
            && self.sources.with(|entries| {
                entries
                    .iter()
                    .any(|e| e.info.id == source && e.capabilities.contains("isLiked"))
            })
        {
            untracked(|| self.queue_like_check(key));
        }
        listed
    }

    // Coalesce visible rows in the same frame. The job belongs to the app so
    // recycling the first cell cannot cancel the entire batch.
    fn queue_like_check(&self, key: (String, String)) {
        let (first, generation) = self.like_requests.with(|state| {
            let first = state.queued.is_empty();
            state
                .queued
                .entry(key.0.clone())
                .or_default()
                .push(key.1.clone());
            state.states.insert(key, LikeStatus::Requested);
            (first, state.generation)
        });
        if !first {
            return;
        }
        let store = *self;
        self.spawn_app(async move {
            timer(Duration::from_millis(16)).await;
            let Some(batches) = store.like_requests.with(|state| {
                (state.generation == generation).then(|| std::mem::take(&mut state.queued))
            }) else {
                return;
            };
            for (source, ids) in batches {
                let src = store.source_by_id(&source);
                let answer = if src.info().id == source {
                    let requested = ids.clone();
                    blocking(move || src.is_liked(&requested))
                        .await
                        .ok()
                        .and_then(Result::ok)
                } else {
                    None
                };
                let changed = store.like_requests.with(|state| {
                    if state.generation != generation {
                        return false;
                    }
                    let mut changed = false;
                    for id in ids {
                        let key = (source.clone(), id);
                        // A local write started while isLiked was running.
                        if !matches!(state.states.get(&key), Some(LikeStatus::Requested)) {
                            continue;
                        }
                        if let Some(&liked) = answer.as_ref().and_then(|map| map.get(&key.1)) {
                            state.states.insert(key, LikeStatus::Known(liked));
                            changed |= liked;
                        } else {
                            state.states.remove(&key);
                        }
                    }
                    changed
                });
                if changed {
                    store.like_revision.update(|n| *n = n.wrapping_add(1));
                    store.sync_current_favorite();
                }
            }
        });
    }

    pub(super) fn sync_current_favorite(&self) {
        if let Some(track) = self.current_track.get_untracked() {
            let key = (untracked(|| self.like_source(&track)), track.id.clone());
            if self
                .like_requests
                .with(|s| matches!(s.states.get(&key), Some(LikeStatus::Saving(_))))
            {
                return;
            }
            let liked = untracked(|| self.track_is_liked(&track));
            self.audio
                .with(|a| a.remote_controller().update_favorite(&track.id, liked));
        }
    }

    pub fn toggle_like(&self, track: Track) {
        if !untracked(|| self.can_like_track(&track)) {
            return;
        }
        let source = self.like_source(&track);
        let src = self.source_by_id(&source);
        if src.info().id != source {
            return;
        }
        let key = (source.clone(), track.id.clone());
        let liked = !untracked(|| self.track_is_liked(&track));
        let generation = self.like_requests.with(|state| {
            if matches!(state.states.get(&key), Some(LikeStatus::Saving(_))) {
                return None;
            }
            state.states.insert(key.clone(), LikeStatus::Saving(liked));
            Some(state.generation)
        });
        let Some(generation) = generation else {
            return;
        };
        self.like_revision.update(|n| *n = n.wrapping_add(1));
        let episode = track.is_episode();
        let id = track.id.clone();
        let store = *self;
        self.spawn_app(async move {
            let result = blocking(move || {
                if episode {
                    src.like_episode(&id, liked)
                } else {
                    src.like(&id, liked)
                }
            })
            .await;
            if store
                .like_requests
                .with(|state| state.generation != generation)
            {
                return;
            }
            let success = store.action_result(&source, result).is_some();
            store.like_requests.with(|state| {
                state
                    .states
                    .insert(key, LikeStatus::Known(if success { liked } else { !liked }));
            });
            // Only the heart was optimistic. A rejected write cannot pollute
            // the library, persisted session or system media controls.
            batch(|| {
                store.like_revision.update(|n| *n = n.wrapping_add(1));
                if success && store.active_source_id.get_untracked() == source {
                    store.liked_ids.update(|set| {
                        if liked {
                            set.insert(track.id.clone());
                        } else {
                            set.remove(&track.id);
                        }
                    });
                    store.liked_tracks.update(|list| {
                        list.retain(|t| t.id != track.id);
                        if liked {
                            list.insert(0, track.clone());
                        }
                    });
                    store.notify_liked_mutated(&source, &track.id, liked);
                }
            });
            if success {
                store.session.with(|s| {
                    s.liked_tracks
                        .retain(|t| t.id != track.id || t.source != track.source);
                    if liked {
                        s.liked_tracks.insert(0, track);
                    }
                });
                store.persist_session();
                store.sync_current_favorite();
            }
        });
    }

    pub fn toggle_like_current(&self) {
        if let Some(track) = self.current_track.get_untracked() {
            self.toggle_like(track);
        }
    }
}
