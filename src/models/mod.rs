//! Which models there are: the live list, else a recent cached one, else the list bundled with
//! this build.

pub mod choice;
pub mod preset;
pub mod preset_table;
mod routing;
pub mod table;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::api::Api;
use crate::api::models::{self, Listing, Model};
use crate::config::limits;
use crate::config::paths::Paths;
use crate::data;
use crate::io;

/// The list shipped in the binary, used when crowbot is unreachable and nothing is cached.
/// Refreshed by saving a verbatim `GET /v1/models` reply over data/models.json.
const SNAPSHOT: &str = data::raw!("models.json");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Live,
    Cache,
    Snapshot,
}

pub struct Catalog {
    pub models: Vec<Model>,
    pub source: Source,
    pub fetched_at: Option<Timestamp>,
    /// Why the live list was not used, when that is worth telling the user.
    pub note: Option<String>,
}

impl Catalog {
    pub fn get(&self, id: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.id == id)
    }
}

#[derive(Serialize, Deserialize)]
struct Cached {
    fetched_at: Timestamp,
    data: Vec<Model>,
}

/// Fresh cache, else live, else stale cache, else the bundled snapshot: never fails. A stale
/// cache is served at once and refreshed in the background, so startup never waits on the model
/// list; an explicit `refresh` (and a first run with no cache) still fetches now.
pub async fn load(api: &Api, paths: &Paths, refresh: bool) -> Catalog {
    load_with(api, paths, refresh, true).await
}

/// Like `load`, but waits for a stale cache to refresh: for `crowbot models`, where someone asking
/// for the list expects it current before the command exits.
pub async fn load_now(api: &Api, paths: &Paths, refresh: bool) -> Catalog {
    load_with(api, paths, refresh, false).await
}

async fn load_with(api: &Api, paths: &Paths, refresh: bool, stale_ok: bool) -> Catalog {
    let path = paths.models_cache();
    let cached = read_cache(&path);
    let now = io::clock::now();
    let ttl = limits::get().models.cache_ttl_secs.signed_secs();

    if !refresh && let Some(cache) = &cached {
        if io::clock::fresh(cache.fetched_at, now, ttl) {
            return from_cache(cache, None);
        }
        if stale_ok {
            spawn_refresh(api.clone(), paths.clone());
            return from_cache(cache, None);
        }
    }

    let note = match models::fetch(api).await {
        Ok(models) => {
            let cache = Cached {
                fetched_at: now,
                data: models,
            };
            // A cache that fails to write only costs a fetch next time.
            let _ = io::fs::write_json(&path, &cache, io::fs::Access::Shared);
            return Catalog {
                models: cache.data,
                source: Source::Live,
                fetched_at: Some(now),
                note: None,
            };
        }
        Err(why) => why,
    };

    match &cached {
        Some(cache) => from_cache(cache, Some(note)),
        None => Catalog {
            models: snapshot(),
            source: Source::Snapshot,
            fetched_at: None,
            note: Some(note),
        },
    }
}

/// Refreshes the cache after a stale one was served; a failure leaves the old cache in place.
fn spawn_refresh(api: Api, paths: Paths) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        if let Ok(models) = models::fetch(&api).await {
            let cache = Cached {
                fetched_at: io::clock::now(),
                data: models,
            };
            let _ = io::fs::write_json(&paths.models_cache(), &cache, io::fs::Access::Shared);
        }
    });
}

/// An empty list, live or cached, is not "no models": the previous list is kept.
fn usable(models: &[Model]) -> bool {
    !models.is_empty()
}

fn read_cache(path: &std::path::Path) -> Option<Cached> {
    io::fs::read_json::<Cached>(path)
        .ok()
        .flatten()
        .filter(|cache| usable(&cache.data))
}

fn from_cache(cache: &Cached, note: Option<String>) -> Catalog {
    Catalog {
        models: cache.data.clone(),
        source: Source::Cache,
        fetched_at: Some(cache.fetched_at),
        note,
    }
}

/// The list bundled with this build, for when crowbot cannot be reached.
pub fn snapshot() -> Vec<Model> {
    serde_json::from_str::<Listing>(SNAPSHOT)
        .expect("data/models.json is checked by tests")
        .data
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::extract::State;
    use axum::http::header;
    use axum::response::IntoResponse;
    use axum::routing::get;

    use super::*;

    async fn listing(State(hits): State<Arc<AtomicUsize>>) -> impl IntoResponse {
        hits.fetch_add(1, Ordering::SeqCst);
        (
            [(header::CONTENT_TYPE, "application/json")],
            include_str!("../../data/models.json"),
        )
    }

    #[tokio::test]
    async fn a_stale_cache_is_served_at_once_and_refreshed_in_the_background() {
        let hits = Arc::new(AtomicUsize::new(0));
        let state = hits.clone();
        let base = crate::testing::serve(move |_| {
            axum::Router::new()
                .route("/v1/models", get(listing))
                .with_state(state.clone())
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"), dir.path().join("project"));
        let old = "2020-01-01T00:00:00Z".parse().unwrap();
        let cache = Cached {
            fetched_at: old,
            data: snapshot(),
        };
        io::fs::write_json(&paths.models_cache(), &cache, io::fs::Access::Shared).unwrap();
        let api = Api::redirected(
            crate::io::http::Http::new(Duration::from_secs(2)).unwrap(),
            "k",
            &base,
        );
        let catalog = load(&api, &paths, false).await;
        assert_eq!(catalog.source, Source::Cache);
        assert_eq!(catalog.models.len(), snapshot().len());
        // The refresh runs beside the caller; wait for it to land in the cache.
        let mut refreshed = false;
        for _ in 0..200 {
            if let Some(cache) = read_cache(&paths.models_cache())
                && cache.fetched_at != old
            {
                refreshed = true;
                break;
            }
            io::clock::sleep(Duration::from_millis(10)).await;
        }
        assert!(refreshed, "background refresh did not update the cache");
        assert!(hits.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn snapshot_parses_and_is_not_empty() {
        assert!(!snapshot().is_empty());
    }

    #[test]
    fn an_empty_cache_counts_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        let write = |data: Vec<Model>| {
            let cache = Cached {
                fetched_at: io::clock::now(),
                data,
            };
            io::fs::write_atomic(
                &path,
                &serde_json::to_vec(&cache).unwrap(),
                io::fs::Access::Shared,
            )
            .unwrap();
        };
        write(Vec::new());
        assert!(read_cache(&path).is_none());
        write(snapshot());
        assert!(read_cache(&path).is_some());
    }
}
