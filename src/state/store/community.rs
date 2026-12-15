use super::*;
use nsh_music_plugin::installer::community::{self, Entry};

#[derive(Clone, Default, PartialEq)]
pub struct Catalog {
    pub query: String,
    pub entries: Vec<Entry>,
    pub busy: bool,
    pub error: Option<String>,
    pub more: bool,
    loaded: usize,
    fetched: Option<Instant>,
    generation: u64,
}

impl AppStore {
    pub fn open_community(&self) {
        self.open_modal(ActiveModal::Community);
        let catalog = self.community.get_untracked();
        if !catalog.busy
            && catalog
                .fetched
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(3600))
        {
            self.search_community(catalog.query, false);
        }
    }

    pub fn load_more_community_auto(&self) {
        let current = self.community.get_untracked();
        if current.busy || !current.more || current.error.is_some() {
            return;
        }
        self.search_community(current.query, true);
    }

    pub fn search_community(&self, query: String, append: bool) {
        let query = query.trim().to_owned();
        let current = self.community.get_untracked();
        if append && (current.busy || !current.more || current.query != query) {
            return;
        }
        let generation = current.generation.wrapping_add(1);
        let page = if append { current.loaded + 1 } else { 1 };
        self.community.update(|c| {
            if !append {
                *c = Catalog {
                    query: query.clone(),
                    ..Default::default()
                };
            }
            c.busy = true;
            c.error = None;
            c.generation = generation;
        });
        let store = *self;
        self.spawn_app(async move {
            let result = blocking(move || community::search(&query, page))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            if !store
                .community
                .with_untracked(|c| c.generation == generation)
            {
                return;
            }
            store.community.update(|c| {
                c.busy = false;
                match result {
                    Ok(next) => {
                        let mut seen: HashSet<_> = c
                            .entries
                            .iter()
                            .map(|r| r.full_name.to_ascii_lowercase())
                            .collect();
                        c.entries.extend(
                            next.items
                                .into_iter()
                                .filter(|r| seen.insert(r.full_name.to_ascii_lowercase())),
                        );
                        c.loaded = page;
                        c.more = next.more;
                        if page == 1 {
                            c.fetched = Some(Instant::now());
                        }
                    }
                    Err(error) => c.error = Some(error),
                }
            });
        });
    }
}
