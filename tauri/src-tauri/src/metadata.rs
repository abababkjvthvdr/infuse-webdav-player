//! User-edited card metadata ("edit metadata", like Infuse).
//!
//! TMDB matching can be wrong for badly named files or season-only folders.
//! Instead of guessing harder, the user can fix a card once: pick the right
//! show from a search, paste an image URL or upload a local image, and the
//! override is applied on top of every automatic lookup.
//!
//! Overrides live in `<app_data_dir>/metadata.json`, keyed by a string the
//! frontend derives from the server, the folder and the item, so re-opening
//! the folder shows the corrected card immediately.
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tauri::Manager;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetaOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    /// A data URL (uploaded file) or a remote image URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
}

impl MetaOverride {
    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.year.is_none()
            && self.overview.is_none()
            && self.poster.is_none()
    }
}

pub type MetaMap = BTreeMap<String, MetaOverride>;

pub const METADATA_FILE: &str = "metadata.json";

fn load_entries(path: &std::path::Path) -> MetaMap {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<MetaMap>(&text).ok())
        .unwrap_or_default()
}

pub struct MetaStore {
    path: PathBuf,
    entries: Mutex<MetaMap>,
}

impl MetaStore {
    pub fn open(app: &tauri::AppHandle) -> Self {
        let dir = app.path().app_data_dir().unwrap_or_else(|error| {
            log::warn!("Cannot resolve app data dir, using temp dir: {error}");
            std::env::temp_dir().join("brushllm-player-metadata")
        });
        let path = dir.join(METADATA_FILE);
        let entries = load_entries(&path);
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    pub fn all(&self) -> MetaMap {
        self.entries.lock().clone()
    }

    /// Upsert one key. An override with no fields removes the entry instead of
    /// leaving an empty object behind.
    pub fn set(&self, key: String, value: MetaOverride) -> Result<(), String> {
        let mut entries = self.entries.lock();
        let mut candidate = entries.clone();
        if value.is_empty() {
            candidate.remove(&key);
        } else {
            candidate.insert(key, value);
        }
        crate::library::atomic_json_write(&self.path, &candidate)
            .map_err(|error| format!("Cannot save metadata overrides: {error}"))?;
        *entries = candidate;
        Ok(())
    }

    pub fn remove(&self, key: &str) -> Result<(), String> {
        let mut entries = self.entries.lock();
        let mut candidate = entries.clone();
        candidate.remove(key);
        crate::library::atomic_json_write(&self.path, &candidate)
            .map_err(|error| format!("Cannot save metadata overrides: {error}"))?;
        *entries = candidate;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "brushllm-meta-{name}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn make_store(dir: &PathBuf) -> MetaStore {
        let path = dir.join(METADATA_FILE);
        MetaStore {
            entries: Mutex::new(load_entries(&path)),
            path,
        }
    }

    #[test]
    fn overrides_round_trip_to_disk() {
        let dir = temp_dir("roundtrip");
        let store = make_store(&dir);
        store
            .set(
                "series|s1|/tv|绝命毒师".into(),
                MetaOverride {
                    title: Some("绝命毒师".into()),
                    poster: Some("data:image/jpeg;base64,AAAA".into()),
                    ..Default::default()
                },
            )
            .expect("save");

        let reloaded = make_store(&dir);
        let entries = reloaded.all();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries["series|s1|/tv|绝命毒师"].title.as_deref(), Some("绝命毒师"));
        assert!(entries["series|s1|/tv|绝命毒师"]
            .poster
            .as_deref()
            .unwrap_or_default()
            .starts_with("data:image/jpeg"));
    }

    #[test]
    fn an_empty_override_removes_the_entry() {
        let dir = temp_dir("clear");
        let store = make_store(&dir);
        store
            .set("file|s1|/tv/a.mkv".into(), MetaOverride {
                title: Some("A".into()),
                ..Default::default()
            })
            .expect("save");
        store
            .set("file|s1|/tv/a.mkv".into(), MetaOverride::default())
            .expect("clear");
        assert!(store.all().is_empty());
        store
            .set("file|s1|/tv/b.mkv".into(), MetaOverride {
                title: Some("B".into()),
                ..Default::default()
            })
            .expect("save");
        store.remove("file|s1|/tv/b.mkv").expect("remove");
        assert!(store.all().is_empty());
    }
}