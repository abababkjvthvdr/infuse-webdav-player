//! Media-server subsystem: the `servers.json` configuration store, five
//! protocol clients (WebDAV/SMB/FTP/Emby/Jellyfin) and the Tauri command
//! surface (`servers_*`).
//!
//! Dispatch mirrors the macOS `MediaServerBrowser`: browse routes by kind
//! (WebDAV path, FTP path, Emby ParentId, SMB share-relative path); playback
//! composes a URL mpv opens natively — http(s) with embedded Basic
//! credentials (mpv follows 302s itself, which is how 115/OpenList works),
//! ftp:// with credentials, an Emby direct-stream URL with `api_key`, or a
//! Windows UNC path.
pub mod dav;
pub mod emby;
pub mod ftp;
pub mod model;
pub mod smb;
pub mod subtitles;

use model::{
    kind_uses_emby_client, MediaItem, ServerSource, ServerStore, KIND_EMBY, KIND_FTP,
    KIND_JELLYFIN, KIND_SMB, KIND_WEBDAV,
};
use serde::Serialize;
use serde_json::{json, Value};

/// Unified command error: a stable `code` the frontend can switch on plus a
/// human-readable message (the per-protocol error enums map onto it).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerError {
    pub code: String,
    pub message: String,
}

impl ServerError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl From<dav::DavError> for ServerError {
    fn from(error: dav::DavError) -> Self {
        match error {
            dav::DavError::BadUrl => Self::new("badUrl", error.to_string()),
            dav::DavError::Http(0) => Self::new("connection", "Could not reach the server"),
            dav::DavError::Http(401) => Self::new("auth", "Authentication failed"),
            dav::DavError::Http(403) => Self::new("forbidden", "The server denied access"),
            dav::DavError::Http(404) => Self::new("notFound", "The WebDAV path was not found"),
            dav::DavError::Http(405) | dav::DavError::Http(501) => {
                Self::new("notWebdav", "The server does not support WebDAV")
            }
            dav::DavError::Http(code) => Self::new("http", format!("Server returned HTTP {code}")),
            dav::DavError::Parse => Self::new("parse", error.to_string()),
        }
    }
}

impl From<ftp::FtpError> for ServerError {
    fn from(error: ftp::FtpError) -> Self {
        match error {
            ftp::FtpError::BadUrl => Self::new("badUrl", error.to_string()),
            ftp::FtpError::Connection(_) => Self::new("connection", error.to_string()),
            ftp::FtpError::Login => Self::new("auth", error.to_string()),
            ftp::FtpError::Listing => Self::new("listing", error.to_string()),
            ftp::FtpError::Timeout => Self::new("timeout", error.to_string()),
            ftp::FtpError::ResponseTooLarge => Self::new("responseTooLarge", error.to_string()),
        }
    }
}

impl From<emby::EmbyError> for ServerError {
    fn from(error: emby::EmbyError) -> Self {
        match error {
            emby::EmbyError::BadUrl => Self::new("badUrl", error.to_string()),
            emby::EmbyError::Auth => Self::new("auth", error.to_string()),
            emby::EmbyError::Http(code) => {
                Self::new("http", format!("Server returned HTTP {code}"))
            }
        }
    }
}

impl From<smb::SmbError> for ServerError {
    fn from(error: smb::SmbError) -> Self {
        match error {
            smb::SmbError::BadUrl => Self::new("badUrl", error.to_string()),
            smb::SmbError::BadPath => Self::new("badPath", error.to_string()),
            smb::SmbError::BrowseRequiresWindows => Self::new("unsupported", error.to_string()),
            smb::SmbError::Io(_) => Self::new("io", error.to_string()),
        }
    }
}

/// mac `MediaServerBrowser.rootPath`: where browsing starts. An empty `path`
/// argument to `servers_browse` resolves to this.
pub fn root_path(source: &ServerSource) -> String {
    match source.kind.as_str() {
        KIND_WEBDAV => dav::base_path(source),
        KIND_FTP => ftp::root_path(source),
        _ => String::new(), // smb/emby/jellyfin start at the share/library root
    }
}

/// Emby item ids carry the media type (`video:{id}` / `audio:{id}`) so that
/// `servers_play(serverId, itemId)` alone can pick the stream endpoint.
/// Directory ids stay plain. Frontends treat ids as opaque.
fn tag_emby_items(items: Vec<MediaItem>) -> Vec<MediaItem> {
    items
        .into_iter()
        .map(|mut item| {
            if !item.is_directory && item.media_type.is_some() {
                let media_type = item.media_type.clone().unwrap_or_default();
                item.id = format!("{media_type}:{}", item.id);
            }
            item
        })
        .collect()
}

fn split_emby_id(item_id: &str) -> Option<(String, String)> {
    if let Some(id) = item_id.strip_prefix("video:") {
        Some(("video".to_string(), id.to_string()))
    } else if let Some(id) = item_id.strip_prefix("audio:") {
        Some(("audio".to_string(), id.to_string()))
    } else {
        None
    }
}

/// mac `MediaServerBrowser.list`: dispatch by kind. Blocking network I/O —
/// commands run this inside `spawn_blocking`.
pub fn browse(source: &ServerSource, path: &str) -> Result<Vec<MediaItem>, ServerError> {
    let path = if path.is_empty() {
        root_path(source)
    } else {
        path.to_string()
    };
    match source.kind.as_str() {
        KIND_WEBDAV => Ok(dav::list(source, &path)?),
        KIND_FTP => Ok(ftp::list(source, &path)?),
        KIND_EMBY | KIND_JELLYFIN => {
            // A tagged id is never a valid ParentId; strip defensively.
            let parent = split_emby_id(&path).map(|(_, id)| id).unwrap_or(path);
            Ok(tag_emby_items(emby::list(source, &parent)?))
        }
        KIND_SMB => Ok(smb::list(source, &path)?),
        other => Err(ServerError::new(
            "badUrl",
            format!("Unsupported server kind: {other}"),
        )),
    }
}

/// mac `MediaServerBrowser.playbackURL`: compose the URL/path mpv opens.
pub fn playback_url(source: &ServerSource, item_id: &str) -> Result<String, ServerError> {
    match source.kind.as_str() {
        KIND_WEBDAV => dav::playback_url(source, item_id)
            .ok_or_else(|| ServerError::new("badUrl", "Invalid WebDAV URL")),
        KIND_FTP => ftp::playback_url(source, item_id)
            .ok_or_else(|| ServerError::new("badUrl", "Invalid FTP URL")),
        KIND_SMB => Ok(smb::playback_path(source, item_id)?),
        KIND_EMBY | KIND_JELLYFIN => {
            let Some((media_type, id)) = split_emby_id(item_id) else {
                return Err(ServerError::new(
                    "notPlayable",
                    "This item cannot be played directly",
                ));
            };
            let item = MediaItem {
                id,
                name: String::new(),
                is_directory: false,
                size: 0,
                modified_at: None,
                media_type: Some(media_type),
            };
            Ok(emby::playback_url(source, &item)?)
        }
        other => Err(ServerError::new(
            "badUrl",
            format!("Unsupported server kind: {other}"),
        )),
    }
}

// ---- Tauri commands ----
// CRUD is synchronous and cheap (one small JSON file under a Mutex), like
// the library commands. Browse/play/test do blocking network I/O and run
// inside spawn_blocking off the async runtime.

#[tauri::command]
pub fn servers_list(store: tauri::State<'_, ServerStore>) -> Vec<ServerSource> {
    store.list()
}

#[tauri::command]
pub fn servers_add(
    store: tauri::State<'_, ServerStore>,
    kind: String,
    name: String,
    base_url: String,
    username: String,
    password: String,
) -> Result<ServerSource, ServerError> {
    store
        .add(kind, name, base_url, username, password)
        .map_err(|message| ServerError::new("store", message))
}

/// mac `MediaServerStore.update`: replaces the saved source by id; an empty
/// password keeps the stored one. The Emby session cache is invalidated on
/// every successful update — the mac rule invalidates on identity change or
/// a new password, and unconditionally invalidating is strictly at least as
/// conservative (the next browse re-authenticates once).
#[tauri::command]
pub fn servers_update(
    store: tauri::State<'_, ServerStore>,
    source: ServerSource,
    password: Option<String>,
) -> Result<bool, ServerError> {
    let mut source = source;
    if let Some(password) = password {
        source.password = password;
    }
    store
        .update(source.clone())
        .map_err(|message| ServerError::new("store", message))?;
    emby::SessionCache::shared().invalidate(&source.id);
    Ok(true)
}

#[tauri::command]
pub fn servers_remove(
    store: tauri::State<'_, ServerStore>,
    server_id: String,
) -> Result<bool, ServerError> {
    emby::SessionCache::shared().invalidate(&server_id);
    store
        .remove(&server_id)
        .map_err(|message| ServerError::new("store", message))?;
    Ok(true)
}

/// Look a server up by id, then by its address: ids change when a server is
/// re-added, and a stale id must not break browsing or playback.
/// Finds the server whose base path prefixes `path`.
fn all_matching_path(store: &ServerStore, path: &str) -> Option<ServerSource> {
    store.list().into_iter().find(|source| {
        let base = dav::base_path(source);
        let base = base.trim_matches('/');
        let trimmed = path.trim_start_matches('/');
        base.is_empty() || trimmed == base || trimmed.starts_with(&format!("{base}/"))
    })
}

pub fn resolve_source(
    store: &ServerStore,
    server_id: &str,
    fallback_base_url: Option<&str>,
) -> Result<ServerSource, ServerError> {
    resolve_source_with_hint(store, server_id, fallback_base_url, None)
}

pub fn resolve_source_with_hint(
    store: &ServerStore,
    server_id: &str,
    fallback_base_url: Option<&str>,
    hint_path: Option<&str>,
) -> Result<ServerSource, ServerError> {
    if let Ok(source) = store.source(server_id) {
        return Ok(source);
    }
    if let Some(base) = fallback_base_url {
        if let Some(source) = store.list().into_iter().find(|entry| entry.base_url == base) {
            return Ok(source);
        }
    }
    // A path that embeds the server's base path ("/dav/<mount>/...") also
    // identifies the server, even when the stored id is stale.
    if let Some(path) = hint_path {
        if let Some(source) = all_matching_path(store, path) {
            return Ok(source);
        }
    }
    // Last resort: a single configured server can only be the intended one.
    let all = store.list();
    if all.len() == 1 {
        return Ok(all[0].clone());
    }
    Err(ServerError::new(
        "unknownServer",
        format!("This server is no longer configured (id {server_id})"),
    ))
}

/// Lists one directory. `path: ""` (or omitted) starts at the server root.
#[tauri::command]
pub async fn servers_browse(
    store: tauri::State<'_, ServerStore>,
    server_id: String,
    path: String,
    fallback_base_url: Option<String>,
) -> Result<Vec<MediaItem>, ServerError> {
    let source = resolve_source_with_hint(
        &store,
        &server_id,
        fallback_base_url.as_deref(),
        Some(&path),
    )?;
    tauri::async_runtime::spawn_blocking(move || browse(&source, &path))
        .await
        .map_err(|error| ServerError::new("internal", format!("Browse task failed: {error}")))?
}

/// Plays one item: compose the URL (authenticating first for Emby), then
/// `loadfile replace` with the same reopen semantics as `load_file`.
#[tauri::command]
pub async fn servers_play(
    player: tauri::State<'_, crate::Player>,
    store: tauri::State<'_, ServerStore>,
    server_id: String,
    item_id: String,
    fallback_base_url: Option<String>,
) -> Result<crate::mpv::controller::CommandResult, ServerError> {
    let source = resolve_source_with_hint(
        &store,
        &server_id,
        fallback_base_url.as_deref(),
        Some(&item_id),
    )?;
    let player = player.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let url = playback_url(&source, &item_id)?;
        let _ = player.command(&[json!("playlist-clear")], false);
        player
            .command(&[json!("loadfile"), json!(url), json!("replace")], true)
            .map_err(|error| ServerError::new("player", error.message))
    })
    .await
    .map_err(|error| ServerError::new("internal", format!("Play task failed: {error}")))?
}

/// Loads one item and appends the rest of its folder in natural order. mpv
/// advances its own playlist when the current file ends, so a folder behaves
/// like a normal episode queue even though video is shown in a separate mpv
/// window. Queue URLs are resolved once at play time; AList's WebDAV URLs are
/// deterministic, so later entries remain valid for the session.
#[tauri::command]
pub async fn servers_play_queue(
    player: tauri::State<'_, crate::Player>,
    store: tauri::State<'_, ServerStore>,
    app: tauri::AppHandle,
    server_id: String,
    item_id: String,
    folder_path: String,
    queue: Vec<String>,
    derive_queue: bool,
    start_index: Option<u32>,
    fallback_base_url: Option<String>,
    start_position: Option<f64>,
) -> Result<Value, ServerError> {
    let source = resolve_source(&store, &server_id, fallback_base_url.as_deref())?;
    let player = player.0.clone();
    let _subtitle_dir = {
        use tauri::Manager;
        app.path()
            .app_data_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("brushllm-player"))
            .join("subtitles")
    };
    tauri::async_runtime::spawn_blocking(move || {
        let url = playback_url(&source, &item_id)?;
        let _ = player.command(&[json!("playlist-clear")], false);
        let complete = start_index.is_some() && !queue.is_empty();
        let first_url = if complete {
            playback_url(&source, &queue[0])?
        } else {
            url.clone()
        };
        let result = match player.command(
            &[json!("loadfile"), json!(first_url), json!("replace")],
            true,
        ) {
            Ok(result) => result,
            Err(error) => {
                // Leave mpv in a clean idle state so the next attempt can play.
                log::warn!("play: loadfile failed: {}", error.message);
                let _ = player.command(&[json!("playlist-clear")], false);
                let _ = player.command(&[json!("stop")], false);
                return Err(ServerError::new("player", error.message));
            }
        };
        // A previous "stop" leaves mpv paused; resuming from history must play.
        let _ = player.command(&[json!("set_property"), json!("pause"), json!(false)], false);

        if complete {
            // Whole show in the playlist, then jump to the clicked episode.
            for path in queue.iter().skip(1).take(500) {
                let Ok(url) = playback_url(&source, path) else {
                    continue;
                };
                let _ = player.command(&[json!("loadfile"), json!(url), json!("append")], false);
            }
            let _ = player.command(
                &[json!("set_property"), json!("playlist-pos"), json!(start_index.unwrap_or(0))],
                false,
            );
            if let Some(position) = start_position {
                if position > 1.0 {
                    // Resume where the user left off.
                    let _ = player.command(
                        &[json!("seek"), json!(position), json!("absolute")],
                        false,
                    );
                }
            }
        }

        // Prefer a queue derived from the server's own folder listing. The
        // browser can be stale while a directory is refreshing; deriving the
        // episode order here keeps auto-next working in that case.
        let mut paths = queue;
        let mut subtitle_items: Option<Vec<MediaItem>> = None;
        if source.kind == "webdav" {
            let folder = if folder_path.is_empty() {
                root_path(&source)
            } else {
                folder_path
            };
            if let Ok(items) = dav::list(&source, &folder) {
                if derive_queue {
                    let mut videos: Vec<&MediaItem> = items
                        .iter()
                        .filter(|item| !item.is_directory && is_video_name(&item.name))
                        .collect();
                    videos.sort_by(|left, right| natural_compare(&left.name, &right.name));
                    if let Some(index) = videos.iter().position(|item| item.id == item_id) {
                        paths = videos[index + 1..].iter().map(|item| item.id.clone()).collect();
                    } else {
                        paths = videos
                            .iter()
                            .filter(|item| item.id != item_id)
                            .map(|item| item.id.clone())
                            .collect();
                    }
                }
                subtitle_items = Some(items);
            }
        }

        let mut appended = 0usize;
        // Keep `paths` for the subtitle watcher: it needs every queued episode,
        // not only the ones this call appended.
        let paths_to_append: Vec<String> = if complete { Vec::new() } else { paths.clone() };
        for path in paths_to_append.iter().take(500) {
            let Ok(url) = playback_url(&source, path) else {
                continue;
            };
            if player
                .command(&[json!("loadfile"), json!(url), json!("append")], false)
                .is_ok()
            {
                appended += 1;
            }
        }
        Ok(json!({
            "generation": result.generation,
            "appended": appended,
        }))
    })
    .await
    .map_err(|error| ServerError::new("internal", format!("Play queue task failed: {error}")))?
}

/// Sidecars already handed to mpv (video name + subtitle name) and videos with
/// a load in flight: adding the same file twice creates duplicate tracks, which
/// makes the menu ids shift under the user's click.
fn loaded_subtitles() -> &'static parking_lot::Mutex<std::collections::HashSet<String>> {
    static LOADED: std::sync::OnceLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    LOADED.get_or_init(|| parking_lot::Mutex::new(std::collections::HashSet::new()))
}

fn subtitles_in_flight() -> &'static parking_lot::Mutex<std::collections::HashSet<String>> {
    static BUSY: std::sync::OnceLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    BUSY.get_or_init(|| parking_lot::Mutex::new(std::collections::HashSet::new()))
}

struct InFlight(String);

impl Drop for InFlight {
    fn drop(&mut self) {
        subtitles_in_flight().lock().remove(&self.0);
    }
}

fn auto_load_subtitles(
    source: &ServerSource,
    video_name: &str,
    items: &[MediaItem],
    player: &crate::mpv::controller::MpvPlayer,
    cache_dir: &std::path::Path,
    expected_url: &str,
) {
    if !subtitles_in_flight().lock().insert(video_name.to_string()) {
        return;
    }
    let _in_flight = InFlight(video_name.to_string());
    let mut candidates = subtitles::candidates(video_name, items);
    if candidates.is_empty() {
        // Some libraries put sidecars in Subs/Subtitles/字幕. Search those
        // direct child folders only, never the whole tree.
        for child in items.iter().filter(|item| item.is_directory) {
            let lower = child.name.to_ascii_lowercase();
            if !["subs", "subtitles", "sub", "字幕", "字幕文件"].contains(&lower.as_str()) {
                continue;
            }
            if let Ok(nested) = dav::list(source, &child.id) {
                candidates = subtitles::candidates(video_name, &nested);
                if !candidates.is_empty() {
                    break;
                }
            }
        }
    }
    if candidates.is_empty() {
        log::info!("subtitles: no sidecar matched {:?}", video_name);
        return;
    }
    log::info!(
        "subtitles: {} candidate(s) for {:?}: {:?}",
        candidates.len(),
        video_name,
        candidates.iter().map(|item| item.name.clone()).collect::<Vec<_>>()
    );
    // The mpv window can take a few seconds to open a remote 4K file. Wait
    // until it has actually left idle before adding sidecars, otherwise
    // sub-add can target no playback.
    // Wait until *this* file is the loaded one: adding a sidecar while the
    // previous episode is still playing attaches it to the wrong media, which
    // is why episode 2 looked like it had no selectable subtitles.
    for _ in 0..80 {
        let snapshot = player.snapshot();
        // Compare the file name, not the whole URL: mpv may re-encode it.
        let current = snapshot
            .properties
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let current = current.rsplit('/').next().unwrap_or(current);
        let current = model::percent_decode(current).unwrap_or_else(|| current.to_string());
        let loaded = current == video_name;
        let playing = snapshot.properties.get("idle-active") == Some(&serde_json::Value::Bool(false));
        if snapshot.connected && loaded && playing {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let _ = expected_url;
    if std::fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    for (index, candidate) in candidates.iter().take(6).enumerate() {
        let Ok(bytes) = dav::fetch_bytes(source, &candidate.id, 32 * 1024 * 1024) else {
            continue;
        };
        let utf8 = subtitles::decode_to_utf8(&bytes);
        let extension = subtitles::extension_of(&candidate.name);
        if extension.is_empty() {
            continue;
        }
        let path = cache_dir.join(format!(
            "sidecar-{}-{index}.{}",
            std::process::id(),
            extension
        ));
        if std::fs::write(&path, utf8).is_err() {
            continue;
        }
        let key = format!("{}|{}", video_name, candidate.name);
        if !loaded_subtitles().lock().insert(key) {
            continue;
        }
        log::info!(
            "subtitles: adding sidecar {:?} for {:?} (candidate {} of {})",
            candidate.name,
            video_name,
            index + 1,
            candidates.len()
        );
        let flag = if index == 0 { "select" } else { "auto" };
        // Pass the sidecar's real name (and language) as the track title:
        // otherwise mpv shows the downloaded temp name, e.g.
        // "sidecar-18860-0.ass".
        let language = subtitles::language_of(&candidate.name);
        match player.command(
            &[
                json!("sub-add"),
                json!(path.to_string_lossy().to_string()),
                json!(flag),
                json!(candidate.name),
                json!(language),
            ],
            false,
        ) {
            Ok(result) => log::info!("subtitles: sub-add ok, reply {:?}", result.data),
            Err(error) => log::warn!("subtitles: sub-add failed: {}", error.message),
        }
    }
    log::info!("loaded {} sidecar subtitle(s) for {video_name}", candidates.len().min(6));
}

/// Find the folder of the currently playing URL, list it, and attach that
/// file's sidecars. Returns how many were handed to mpv.
/// True when mpv already reports at least one subtitle track for this file
/// (embedded or previously added). In that case sidecars are not attached: the
/// embedded track is what the user wants and extra files can stall playback.
fn has_subtitle_track(player: &crate::mpv::controller::MpvPlayer) -> bool {
    player
        .snapshot()
        .properties
        .get("track-list")
        .and_then(|value| value.as_array())
        .map(|tracks| {
            tracks
                .iter()
                .any(|track| track.get("type").and_then(|value| value.as_str()) == Some("sub"))
        })
        .unwrap_or(false)
}

pub fn refresh_current_subtitles(
    player: &crate::mpv::controller::MpvPlayer,
    sources: &[ServerSource],
    current_url: &str,
    cache_dir: &std::path::Path,
) -> usize {
    if has_subtitle_track(player) {
        return 0;
    }
    let Some(name) = current_url.rsplit('/').next() else {
        return 0;
    };
    let name = model::percent_decode(name).unwrap_or_else(|| name.to_string());
    if name.is_empty() {
        return 0;
    }
    let Some(scheme_end) = current_url.find("://") else {
        return 0;
    };
    let rest = &current_url[scheme_end + 3..];
    let Some(slash) = rest.find('/') else {
        return 0;
    };
    let full_path = &rest[slash + 1..];
    for source in sources {
        if source.kind != KIND_WEBDAV {
            continue;
        }
        let base = dav::base_path(source);
        let base = base.trim_matches('/');
        let trimmed = full_path.trim_start_matches('/');
        let relative = if base.is_empty() {
            trimmed
        } else {
            trimmed
                .strip_prefix(base)
                .map(|value| value.trim_start_matches('/'))
                .unwrap_or(trimmed)
        };
        let Some((folder, _)) = relative.rsplit_once('/') else {
            continue;
        };
        let folder = folder
            .split('/')
            .map(|segment| model::percent_decode(segment).unwrap_or_else(|| segment.to_string()))
            .collect::<Vec<_>>()
            .join("/");
        let Ok(items) = dav::list(source, &folder) else {
            continue;
        };
        let before = player.snapshot().properties.get("track-list").cloned();
        auto_load_subtitles(source, &name, &items, player, cache_dir, current_url);
        let after = player.snapshot().properties.get("track-list").cloned();
        if before != after {
            return 1;
        }
        return 0;
    }
    0
}

/// Resuming one file from history should still behave like normal playback:
/// append the rest of that folder to the mpv playlist. Best effort — an
/// unreachable server or a local file simply leaves the single entry.
pub fn append_sibling_queue(
    player: &crate::mpv::controller::MpvPlayer,
    source: &ServerSource,
    current_url: &str,
) -> usize {
    if source.kind != KIND_WEBDAV {
        return 0;
    }
    let Some(scheme_end) = current_url.find("://") else {
        return 0;
    };
    let rest = &current_url[scheme_end + 3..];
    let Some(slash) = rest.find('/') else {
        return 0;
    };
    let full_path = &rest[slash + 1..];
    let base = dav::base_path(source);
    let base = base.trim_matches('/');
    let trimmed = full_path.trim_start_matches('/');
    let relative = if base.is_empty() {
        trimmed
    } else {
        trimmed
            .strip_prefix(base)
            .map(|value| value.trim_start_matches('/'))
            .unwrap_or(trimmed)
    };
    let Some((folder, current_name)) = relative.rsplit_once('/') else {
        return 0;
    };
    // The URL is percent-encoded; WebDAV paths must be decoded per segment or
    // a Chinese folder name never matches and nothing is queued.
    let folder = folder
        .split('/')
        .map(|segment| model::percent_decode(segment).unwrap_or_else(|| segment.to_string()))
        .collect::<Vec<_>>()
        .join("/");
    let folder = folder.as_str();
    let current_name = model::percent_decode(current_name)
        .unwrap_or_else(|| current_name.to_string());
    let Ok(items) = dav::list(source, folder) else {
        return 0;
    };
    let mut videos: Vec<&MediaItem> = items
        .iter()
        .filter(|item| !item.is_directory && is_video_name(&item.name))
        .collect();
    videos.sort_by(|left, right| natural_compare(&left.name, &right.name));
    let start = videos
        .iter()
        .position(|item| item.name == current_name)
        .map(|index| index + 1)
        .unwrap_or(0);
    let mut appended = 0usize;
    for item in videos.iter().skip(start).take(500) {
        if let Some(url) = dav::playback_url(source, &item.id) {
            if player
                .command(&[json!("loadfile"), json!(url), json!("append")], false)
                .is_ok()
            {
                appended += 1;
            }
        }
    }
    appended
}

pub(crate) fn is_video_name(name: &str) -> bool {
    const VIDEO: &[&str] = &[
        "mkv", "mp4", "m4v", "mov", "avi", "wmv", "flv", "webm", "mpg", "mpeg", "ts", "m2ts",
        "mts", "vob", "3gp", "ogm", "ogv", "rm", "rmvb", "asf", "divx", "f4v", "mxf", "wtv",
        "iso",
    ];
    name.rsplit_once('.')
        .map(|(stem, extension)| !stem.is_empty() && VIDEO.contains(&extension.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub(crate) fn natural_compare(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let a = left.to_lowercase();
    let b = right.to_lowercase();
    let (mut ai, mut bi) = (0usize, 0usize);
    while ai < a.len() && bi < b.len() {
        let ad = a.as_bytes()[ai].is_ascii_digit();
        let bd = b.as_bytes()[bi].is_ascii_digit();
        if ad && bd {
            let ae = (ai..a.len()).find(|index| !a.as_bytes()[*index].is_ascii_digit()).unwrap_or(a.len());
            let be = (bi..b.len()).find(|index| !b.as_bytes()[*index].is_ascii_digit()).unwrap_or(b.len());
            let an: u128 = a[ai..ae].parse().unwrap_or(0);
            let bn: u128 = b[bi..be].parse().unwrap_or(0);
            if an != bn {
                return an.cmp(&bn);
            }
            ai = ae;
            bi = be;
            continue;
        }
        let ac = a[ai..].chars().next().unwrap_or('\0');
        let bc = b[bi..].chars().next().unwrap_or('\0');
        if ac != bc {
            return ac.cmp(&bc);
        }
        ai += ac.len_utf8();
        bi += bc.len_utf8();
    }
    match (ai < a.len(), bi < b.len()) {
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => left.cmp(right),
    }
}

/// Appends one item to the playlist without interrupting playback
/// (folder-to-playlist: the frontend composes the list and appends each).
#[tauri::command]
pub async fn servers_enqueue(
    player: tauri::State<'_, crate::Player>,
    store: tauri::State<'_, ServerStore>,
    server_id: String,
    item_id: String,
    fallback_base_url: Option<String>,
) -> Result<crate::mpv::controller::CommandResult, ServerError> {
    let source = resolve_source_with_hint(
        &store,
        &server_id,
        fallback_base_url.as_deref(),
        Some(&item_id),
    )?;
    let player = player.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let url = playback_url(&source, &item_id)?;
        player
            .command(&[json!("loadfile"), json!(url), json!("append")], false)
            .map_err(|error| ServerError::new("player", error.message))
    })
    .await
    .map_err(|error| ServerError::new("internal", format!("Enqueue task failed: {error}")))?
}

/// Tests a not-yet-saved server form. The caller passes the composed base URL
/// (scheme/host/port/path), so "Test" works before "Save".
#[tauri::command]
pub async fn servers_test_draft(
    kind: String,
    base_url: String,
    username: String,
    password: String,
) -> Result<Value, ServerError> {
    let source = ServerSource {
        id: "draft".into(),
        kind,
        name: "Draft".into(),
        base_url,
        username,
        password,
    };
    tauri::async_runtime::spawn_blocking(move || {
        if source.kind == KIND_WEBDAV {
            dav::test_connection(&source)?;
        } else {
            browse(&source, "")?;
        }
        Ok(json!({ "ok": true }))
    })
    .await
    .map_err(|error| ServerError::new("internal", format!("Test task failed: {error}")))?
}

/// Fetches a cover image from the same WebDAV directory and returns a data
/// URL. Covers are limited to 8 MiB. The frontend discovers candidate image
/// names from the already-loaded directory listing, so this adds one request
/// per visible cover rather than another PROPFIND.
#[tauri::command]
pub async fn servers_cover(
    store: tauri::State<'_, ServerStore>,
    server_id: String,
    path: String,
    fallback_base_url: Option<String>,
) -> Result<Option<String>, ServerError> {
    let source = resolve_source(&store, &server_id, fallback_base_url.as_deref())?;
    tauri::async_runtime::spawn_blocking(move || {
        dav::cover_data_url(&source, &path)
            .map(Some)
            .map_err(ServerError::from)
    })
    .await
    .map_err(|error| ServerError::new("internal", format!("Cover task failed: {error}")))?
}

/// Connection test: list the root and report the first entry (mac behavior:
/// a successful root listing with at least one reachable entry).
#[tauri::command]
pub async fn servers_test(
    store: tauri::State<'_, ServerStore>,
    server_id: String,
    fallback_base_url: Option<String>,
) -> Result<Value, ServerError> {
    let source = resolve_source(&store, &server_id, fallback_base_url.as_deref())?;
    let items = tauri::async_runtime::spawn_blocking(move || browse(&source, ""))
        .await
        .map_err(|error| ServerError::new("internal", format!("Test task failed: {error}")))??;
    Ok(json!({
        "ok": true,
        "rootItems": items.len(),
        "sample": items.first().map(|item| item.name.clone()),
    }))
}

/// Kind helper for the frontend-facing docs: which kinds use the Emby client.
#[allow(dead_code)]
pub fn uses_emby_client(kind: &str) -> bool {
    kind_uses_emby_client(kind)
}

#[cfg(test)]
#[path = "servers_tests.rs"]
mod tests;
