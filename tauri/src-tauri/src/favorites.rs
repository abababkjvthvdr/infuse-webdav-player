//! Favorites: folders the user pinned from the browser, shown on the home
//! screen next to the servers. A favorite keeps the breadcrumb trail it was
//! created from, so opening it lands on exactly the same page as clicking
//! through the folder tree by hand.
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::Manager;

pub const FAVORITES_FILE: &str = "favorites.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Crumb {
    pub path: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Favorite {
    pub id: u64,
    pub server_id: String,
    pub server_name: String,
    /// Folder path on the server.
    pub path: String,
    /// Display name (the folder's own name).
    pub name: String,
    /// Breadcrumbs that reproduce the manual navigation.
    pub trail: Vec<Crumb>,
    pub created_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FavoritesFile {
    #[serde(default)]
    next_id: u64,
    favorites: Vec<Favorite>,
}

pub struct FavoritesStore {
    path: PathBuf,
    state: Mutex<FavoritesFile>,
    next_id: AtomicU64,
}

impl FavoritesStore {
    pub fn open(app: &tauri::AppHandle) -> Self {
        let dir = app.path().app_data_dir().unwrap_or_else(|error| {
            log::warn!("Cannot resolve app data dir, using temp dir: {error}");
            std::env::temp_dir().join("brushllm-player-favorites")
        });
        let path = dir.join(FAVORITES_FILE);
        let mut file = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<FavoritesFile>(&text).ok())
            .unwrap_or(FavoritesFile {
                next_id: 0,
                favorites: Vec::new(),
            });
        if file.next_id == 0 {
            file.next_id = file.favorites.iter().map(|entry| entry.id + 1).max().unwrap_or(1);
        }
        let next_id = AtomicU64::new(file.next_id);
        Self {
            path,
            state: Mutex::new(file),
            next_id,
        }
    }

    pub fn all(&self) -> Vec<Favorite> {
        self.state.lock().favorites.clone()
    }

    pub fn add(&self, mut favorite: Favorite) -> Result<Favorite, String> {
        let mut state = self.state.lock();
        if let Some(existing) = state
            .favorites
            .iter()
            .find(|entry| entry.server_id == favorite.server_id && entry.path == favorite.path)
        {
            return Ok(existing.clone());
        }
        favorite.id = self.next_id.fetch_add(1, Ordering::SeqCst);
        favorite.created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut candidate = state.favorites.clone();
        candidate.push(favorite.clone());
        let next_id = self.next_id.load(Ordering::SeqCst);
        crate::library::atomic_json_write(
            &self.path,
            &FavoritesFile {
                next_id,
                favorites: candidate.clone(),
            },
        )
        .map_err(|error| format!("Cannot save favorites: {error}"))?;
        state.favorites = candidate;
        state.next_id = next_id;
        Ok(favorite)
    }

    pub fn remove(&self, id: u64) -> Result<(), String> {
        let mut state = self.state.lock();
        let candidate: Vec<Favorite> = state
            .favorites
            .iter()
            .filter(|entry| entry.id != id)
            .cloned()
            .collect();
        let next_id = state.next_id;
        crate::library::atomic_json_write(
            &self.path,
            &FavoritesFile {
                next_id,
                favorites: candidate.clone(),
            },
        )
        .map_err(|error| format!("Cannot save favorites: {error}"))?;
        state.favorites = candidate;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "brushllm-fav-{name}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn make(dir: &PathBuf) -> FavoritesStore {
        FavoritesStore {
            path: dir.join(FAVORITES_FILE),
            state: Mutex::new(FavoritesFile {
                next_id: 1,
                favorites: Vec::new(),
            }),
            next_id: AtomicU64::new(1),
        }
    }

    fn favorite(path: &str) -> Favorite {
        Favorite {
            id: 0,
            server_id: "s1".into(),
            server_name: "AList".into(),
            path: path.into(),
            name: "绝命毒师".into(),
            trail: vec![
                Crumb {
                    path: String::new(),
                    name: "AList".into(),
                },
                Crumb {
                    path: path.into(),
                    name: "绝命毒师".into(),
                },
            ],
            created_at: 0,
        }
    }

    #[test]
    fn favorites_round_trip_and_deduplicate() {
        let dir = temp_dir("roundtrip");
        let store = make(&dir);
        let first = store.add(favorite("/tv/绝命毒师")).expect("add");
        assert!(first.id > 0);
        assert_eq!(first.trail.len(), 2);
        // Same server + path returns the existing entry instead of a copy.
        let again = store.add(favorite("/tv/绝命毒师")).expect("add again");
        assert_eq!(again.id, first.id);
        assert_eq!(store.all().len(), 1);

        let reloaded = make(&dir);
        let text = std::fs::read_to_string(dir.join(FAVORITES_FILE)).expect("file");
        assert!(text.contains("绝命毒师"));
        let _ = reloaded;
    }

    #[test]
    fn removing_a_favorite_keeps_the_rest() {
        let dir = temp_dir("remove");
        let store = make(&dir);
        let a = store.add(favorite("/tv/a")).expect("a");
        store.add(favorite("/tv/b")).expect("b");
        store.remove(a.id).expect("remove");
        let all = store.all();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].path, "/tv/b");
    }
}