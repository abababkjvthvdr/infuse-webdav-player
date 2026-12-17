//! Home-screen media catalog ("剧集 / 电影").
//!
//! The library is not indexed up front: a bounded WebDAV scan walks a server
//! a few levels deep, groups each folder's videos into a show (numbered
//! episodes) or individual movies, and stores the result in `catalog.json`
//! so the home screen renders instantly on the next launch.
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::Manager;

use crate::servers::dav;
use crate::servers::model::{MediaItem, ServerSource};
use crate::servers::{is_video_name, natural_compare};

pub const CATALOG_FILE: &str = "catalog.json";
/// Bump whenever classification changes: an older cache would otherwise keep
/// showing the old (wrong) cards until the user rescans by hand.
const CATALOG_VERSION: u32 = 9;
const MAX_DEPTH: usize = 4;
const MAX_FOLDERS: usize = 1500;
const WORKERS: usize = 6;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogFile {
    version: u32,
    entries: Vec<CatalogEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogEntry {
    /// "show" or "movie".
    pub kind: String,
    pub server_id: String,
    #[serde(default)]
    pub server_base_url: String,
    /// Name did not follow any convention: playable, but no TMDB poster is
    /// forced onto it.
    #[serde(default)]
    pub unmatched: bool,
    /// Folder that holds the media (opening a show starts here).
    pub path: String,
    pub title: String,
    /// Representative playable item.
    pub item_id: String,
    pub item_name: String,
    pub episodes: u32,
    pub seasons: u32,
    /// Lowest season this entry covers (1 when nothing says otherwise).
    pub season: u32,
    pub year: Option<String>,
    pub updated_at: u64,
}

#[derive(Clone)]
pub struct CatalogStore {
    path: PathBuf,
    entries: std::sync::Arc<Mutex<Vec<CatalogEntry>>>,
}

impl CatalogStore {
    pub fn open(app: &tauri::AppHandle) -> Self {
        let dir = app.path().app_data_dir().unwrap_or_else(|error| {
            log::warn!("Cannot resolve app data dir, using temp dir: {error}");
            std::env::temp_dir().join("brushllm-player-catalog")
        });
        let path = dir.join(CATALOG_FILE);
        let entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<CatalogFile>(&text).ok())
            .filter(|file| file.version == CATALOG_VERSION)
            .map(|file| file.entries)
            .unwrap_or_default();
        Self {
            path,
            entries: std::sync::Arc::new(Mutex::new(entries)),
        }
    }

    pub fn all(&self) -> Vec<CatalogEntry> {
        self.entries.lock().clone()
    }

    pub fn replace_for_server(&self, server_id: &str, found: Vec<CatalogEntry>) -> Result<(), String> {
        let mut entries = self.entries.lock();
        let mut candidate: Vec<CatalogEntry> = entries
            .iter()
            .filter(|entry| entry.server_id != server_id)
            .cloned()
            .collect();
        candidate.extend(found);
        crate::library::atomic_json_write(
            &self.path,
            &CatalogFile {
                version: CATALOG_VERSION,
                entries: candidate.clone(),
            },
        )
        .map_err(|error| format!("Cannot save the media catalog: {error}"))?;
        *entries = candidate;
        Ok(())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn stem(name: &str) -> &str {
    name.rsplit_once('.').map(|(value, _)| value).unwrap_or(name)
}

fn folder_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// Season number encoded in a folder name: "s02", "Season 2", "第2季".
fn season_number(name: &str) -> Option<u32> {
    let lower = name.trim().to_lowercase();
    if let Some(rest) = lower.strip_prefix('s') {
        if !rest.is_empty() && rest.len() <= 2 && rest.bytes().all(|byte| byte.is_ascii_digit()) {
            return rest.parse().ok();
        }
    }
    if let Some(rest) = lower.strip_prefix("season") {
        let rest = rest.trim_start_matches([' ', '.', '_', '-']);
        if !rest.is_empty() && rest.len() <= 3 && rest.bytes().all(|byte| byte.is_ascii_digit()) {
            return rest.parse().ok();
        }
    }
    if let Some(position) = lower.find('季') {
        let prefix = &lower[..position];
        let digits: String = prefix
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if !digits.is_empty() {
            return digits.parse().ok();
        }
    }
    None
}

/// A filename that states its own season (S01E02 / 1x02) wins over the folder.
fn has_season_marker(name: &str) -> bool {
    let lower = name.to_lowercase();
    let bytes = lower.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b's' && index + 1 < bytes.len() && bytes[index + 1].is_ascii_digit() {
            let mut cursor = index + 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            let mut next = cursor;
            while next < bytes.len() && matches!(bytes[next], b' ' | b'.' | b'_' | b'-') {
                next += 1;
            }
            if next < bytes.len() && bytes[next] == b'e' && next + 1 < bytes.len() && bytes[next + 1].is_ascii_digit() {
                return true;
            }
        }
        if bytes[index] == b'x'
            && index > 0
            && index + 1 < bytes.len()
            && bytes[index - 1].is_ascii_digit()
            && bytes[index + 1].is_ascii_digit()
        {
            return true;
        }
        index += 1;
    }
    false
}

/// "s02", "Season 2", "第2季": the folder only names a season, so the show
/// name has to come from its parent folder.
fn is_season_folder(name: &str) -> bool {
    let lower = name.to_lowercase();
    if lower.contains('季') || lower == "specials" || lower == "special" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix('s') {
        return !rest.is_empty() && rest.len() <= 2 && rest.bytes().all(|byte| byte.is_ascii_digit());
    }
    lower.starts_with("season")
}

fn fallback_title(path: &str) -> String {
    let name = folder_name(path);
    if !is_season_folder(&name) {
        return name;
    }
    let trimmed = path.trim_end_matches('/');
    let mut parts = trimmed.rsplitn(3, '/');
    let _season = parts.next();
    let parent = parts.next().unwrap_or("");
    let parent_name = folder_name(parent);
    if parent_name.is_empty() {
        name
    } else {
        parent_name
    }
}

fn is_year(text: &str) -> bool {
    text.len() == 4
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && text
            .parse::<u32>()
            .map(|value| (1900..=2030).contains(&value))
            .unwrap_or(false)
}

fn year_in(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    for index in 0..bytes.len().saturating_sub(3) {
        // All four bytes must be ASCII digits, so the slice is a valid
        // char boundary even for Chinese titles.
        if !bytes[index..index + 4].iter().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let window = &name[index..index + 4];
        if is_year(window) {
            return Some(window.to_string());
        }
    }
    None
}

/// "3" / "十二" / "二十" → a number (episode markers in Chinese).
fn chinese_number(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = trimmed.parse::<u32>() {
        return Some(value);
    }
    if trimmed == "十" {
        return Some(10);
    }
    let digit = |c: char| match c {
        '零' => Some(0),
        '一' => Some(1),
        '二' | '两' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        _ => None,
    };
    let mut total = 0;
    let mut current: Option<u32> = None;
    for ch in trimmed.chars() {
        if ch == '十' {
            total += current.unwrap_or(1) * 10;
            current = None;
        } else if let Some(value) = digit(ch) {
            current = Some(value);
        } else {
            return None;
        }
    }
    Some(total + current.unwrap_or(0))
}

/// S01E02 / 1x02 / 第3集 / EP03 / E03 / trailing "03" → (season, episode).
pub fn parse_episode(name: &str) -> Option<(u32, u32)> {
    let stem = stem(name);
    let lower = stem.to_lowercase();
    let bytes = lower.as_bytes();

    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b's'
            && index + 1 < bytes.len()
            && bytes[index + 1].is_ascii_digit()
            && (index == 0 || !bytes[index - 1].is_ascii_alphabetic())
        {
            let start = index + 1;
            let mut cursor = start;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if let Ok(season) = lower[start..cursor].parse::<u32>() {
                let mut next = cursor;
                while next < bytes.len() && matches!(bytes[next], b' ' | b'.' | b'_' | b'-') {
                    next += 1;
                }
                if next < bytes.len() && bytes[next] == b'e' {
                    let episode_start = next + 1;
                    let mut end = episode_start;
                    while end < bytes.len() && bytes[end].is_ascii_digit() {
                        end += 1;
                    }
                    if let Ok(episode) = lower[episode_start..end].parse::<u32>() {
                        return Some((season, episode));
                    }
                }
            }
        }
        index += 1;
    }

    for index in 1..bytes.len().saturating_sub(1) {
        if bytes[index] == b'x' && bytes[index - 1].is_ascii_digit() && bytes[index + 1].is_ascii_digit() {
            let mut start = index;
            while start > 0 && bytes[start - 1].is_ascii_digit() {
                start -= 1;
            }
            let mut end = index + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if let (Ok(season), Ok(episode)) = (
                lower[start..index].parse::<u32>(),
                lower[index + 1..end].parse::<u32>(),
            ) {
                return Some((season, episode));
            }
        }
    }

    if let Some(position) = lower.find('第') {
        let rest = &lower[position + '第'.len_utf8()..];
        let digits: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || "零一二三四五六七八九十两".contains(*c))
            .collect();
        if !digits.is_empty() {
            let after = &rest[digits.len()..];
            if after.starts_with('集') || after.starts_with('话') {
                if let Some(episode) = chinese_number(&digits) {
                    return Some((1, episode));
                }
            }
        }
    }

    let body = lower
        .rsplit([' ', '.', '_', '-'])
        .next()
        .unwrap_or(&lower);
    let body = body.strip_prefix("ep").or_else(|| body.strip_prefix('e'));
    // "EP.01" / "E_01": the separator may follow the marker.
    let body = body.map(|value| value.trim_start_matches(['.', '_', '-', ' ']));
    if let Some(body) = body {
        if !body.is_empty() && body.len() <= 3 && body.bytes().all(|byte| byte.is_ascii_digit()) {
            if let Ok(episode) = body.parse::<u32>() {
                return Some((1, episode));
            }
        }
    }

    None
}

/// A bare number ("01.mkv", "红色警戒 999.mp4") is only an episode inside a
/// season folder; on its own it is a movie.
pub fn bare_episode_number(name: &str) -> Option<u32> {
    let stem = trim_noise_tail(stem(name));
    let trimmed = trim_noise_tail(stem).trim_end();
    // The number can be its own token ("完美世界 200", "01") or glued to the
    // title ("绝世网红10").
    let token = trimmed.rsplit([' ', '.', '_', '-']).next().unwrap_or(trimmed);
    if !token.is_empty() && token.len() <= 3 && token.bytes().all(|byte| byte.is_ascii_digit()) {
        return token.parse::<u32>().ok();
    }
    let digits: String = trimmed
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if digits.is_empty() || digits.len() > 3 {
        return None;
    }
    let prefix = &trimmed[..trimmed.len() - digits.len()];
    if prefix.is_empty() || prefix.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok()
}

/// "S01E02", "EP03", "E03", "第3集": describes an episode, not a title.
fn is_episode_token(token: &str) -> bool {
    let lower = token.to_lowercase();
    if lower.starts_with('第') && (lower.ends_with('集') || lower.ends_with('话')) {
        return true;
    }
    if let Some(rest) = lower.strip_prefix('s') {
        if let Some((season, episode)) = rest.split_once('e') {
            if !season.is_empty()
                && season.bytes().all(|byte| byte.is_ascii_digit())
                && !episode.is_empty()
                && episode.bytes().all(|byte| byte.is_ascii_digit())
            {
                return true;
            }
        }
    }
    let body = lower.strip_prefix("ep").or_else(|| lower.strip_prefix('e'));
    match body {
        Some(body) => !body.is_empty() && body.len() <= 3 && body.bytes().all(|byte| byte.is_ascii_digit()),
        None => false,
    }
}

const NOISE: &[&str] = &[
    "2160p", "1080p", "720p", "4k", "uhd", "bluray", "blu-ray", "web-dl", "webrip", "web", "hdtv",
    "remux", "x264", "x265", "h264", "h265", "h.264", "h.265", "hevc", "avc", "10bit", "8bit",
    "hdr", "dv", "dts", "aac", "ac3", "ddp", "atmos", "中字", "国语", "粤语", "双语", "简中",
    "繁中", "内封", "外挂", "chs", "cht",
];

/// Drop trailing release tags ("完美世界 200 2160p 4K") so the episode number
/// is the last thing left.
fn trim_noise_tail(stem: &str) -> &str {
    let mut text = stem.trim();
    loop {
        let Some((head, tail)) = text.rsplit_once([' ', '.', '_', '-']) else {
            break;
        };
        if tail.is_empty() {
            break;
        }
        if NOISE.contains(&tail.to_ascii_lowercase().as_str()) {
            text = head.trim_end();
        } else {
            break;
        }
    }
    text
}

/// Cuts `S01E02` anywhere ("剧名S01E01.mkv") and drops `第3集` segments, so
/// the remaining text is the show name even without separators.
fn strip_episode_markers(text: &str) -> String {
    let lower = text.to_lowercase();
    let bytes = lower.as_bytes();
    let mut cut = None;
    let mut index = 0;
    while index + 3 < bytes.len() {
        if bytes[index] == b's' && bytes[index + 1].is_ascii_digit() {
            let mut cursor = index + 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            let mut next = cursor;
            while next < bytes.len() && matches!(bytes[next], b' ' | b'.' | b'_' | b'-') {
                next += 1;
            }
            if next < bytes.len()
                && bytes[next] == b'e'
                && next + 1 < bytes.len()
                && bytes[next + 1].is_ascii_digit()
            {
                cut = Some(index);
                break;
            }
        }
        index += 1;
    }
    let text = match cut {
        Some(position) => &text[..position],
        None => text,
    };
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '第' {
            let mut cursor = index + 1;
            let start = cursor;
            while cursor < chars.len()
                && (chars[cursor].is_ascii_digit() || "零一二三四五六七八九十两".contains(chars[cursor]))
            {
                cursor += 1;
            }
            if cursor > start && cursor < chars.len() && (chars[cursor] == '集' || chars[cursor] == '话')
            {
                index = cursor + 1;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// The show/movie title a filename states: "绝命毒师.S01E02.1080p.mkv" →
/// "绝命毒师". Episode/release noise and brackets are dropped.
pub fn show_title(name: &str) -> String {
    let stem = stem(name);
    let stem = strip_episode_markers(stem);
    let stem = stem.as_str();
    let mut text = String::with_capacity(stem.len());
    let mut depth = 0usize;
    for ch in stem.chars() {
        match ch {
            '[' | '【' | '(' | '（' => depth += 1,
            ']' | '】' | ')' | '）' => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            '.' | '_' | '+' => text.push(' '),
            _ => text.push(ch),
        }
    }
    let tokens: Vec<String> = text
        .split_whitespace()
        .filter(|token| {
            let lower = token.to_lowercase();
            !NOISE.contains(&lower.as_str()) && !lower.contains("://") && !is_episode_token(token)
        })
        .map(|token| {
            let trimmed = token.trim_end_matches(|c: char| c.is_ascii_digit());
            let digits = token.len() - trimmed.len();
            if (1..=3).contains(&digits)
                && !trimmed.is_empty()
                && trimmed.chars().any(|c| !c.is_ascii_digit())
            {
                trimmed.to_string()
            } else {
                token.to_string()
            }
        })
        .collect();
    let mut tokens = tokens;
    while tokens.len() > 1
        && tokens
            .last()
            .map(|token| token.bytes().all(|byte| byte.is_ascii_digit()) && token.len() <= 4)
            .unwrap_or(false)
    {
        tokens.pop();
    }
    let title = tokens.join(" ").trim().to_string();
    if title.bytes().all(|byte| byte.is_ascii_digit()) {
        String::new()
    } else {
        title
    }
}

/// A movie whose filename carries almost no title text: playable, but no
/// poster should be forced onto it.
fn title_is_weak(name: &str) -> bool {
    let title = show_title(name);
    let text: String = title
        .chars()
        .filter(|c| !c.is_ascii_digit() && !c.is_whitespace() && !"[]()【】._-+".contains(*c))
        .collect();
    text.chars().count() < 2
}

fn classify(path: &str, items: &[MediaItem], now_ts: u64) -> Vec<CatalogEntry> {
    let videos: Vec<&MediaItem> = items
        .iter()
        .filter(|item| !item.is_directory && is_video_name(&item.name) && !item.name.starts_with('.'))
        .collect();
    if videos.is_empty() {
        return Vec::new();
    }
    let folder_season = season_number(&folder_name(path));

    // Group by the show name the filename states, not by the folder: one
    // folder often holds many different shows.
    let mut buckets: HashMap<String, Vec<(&MediaItem, u32, u32)>> = HashMap::new();
    let mut movies: Vec<&MediaItem> = Vec::new();
    // Bare numbers are episodes when the folder itself names a season, or when
    // several files form a numbered sequence (a single "红色警戒999.mp4" is a
    // movie, not episode 999).
    let bare_count = videos
        .iter()
        .filter(|item| parse_episode(&item.name).is_none() && bare_episode_number(&item.name).is_some())
        .count();
    let allow_bare = folder_season.is_some() || bare_count >= 2;
    // In a season folder every video is an episode, even when the name is
    // irregular: number them by natural order instead of calling them movies.
    let mut irregular: Vec<&MediaItem> = Vec::new();
    for item in &videos {
        let parsed = parse_episode(&item.name).or_else(|| {
            if !allow_bare {
                return None;
            }
            bare_episode_number(&item.name).map(|episode| (folder_season.unwrap_or(1), episode))
        });
        let Some((season, episode)) = parsed else {
            if folder_season.is_some() {
                irregular.push(item);
                continue;
            }
            movies.push(item);
            continue;
        };
        // "01.mkv" inside "s02" is season 2: the filename does not repeat the
        // season that the folder already states.
        let season = if has_season_marker(&item.name) {
            season
        } else {
            folder_season.unwrap_or(season)
        };
        let title = show_title(&item.name);
        let title = if title.is_empty() {
            fallback_title(path)
        } else {
            title
        };
        buckets
            .entry(title)
            .or_default()
            .push((item, season, episode));
    }

    let mut irregular_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(season) = folder_season {
        irregular.sort_by(|left, right| natural_compare(&left.name, &right.name));
        for item in &irregular {
            irregular_names.insert(item.name.clone());
        }
        for (index, item) in irregular.iter().enumerate() {
            let title = show_title(&item.name);
            let title = if title.is_empty() {
                fallback_title(path)
            } else {
                title
            };
            buckets
                .entry(title)
                .or_default()
                .push((item, season, index as u32 + 1));
        }
    }

    let mut entries: Vec<CatalogEntry> = Vec::new();
    for (title, mut episodes) in buckets {
        episodes.sort_by(|left, right| {
            left.1
                .cmp(&right.1)
                .then(left.2.cmp(&right.2))
                .then_with(|| natural_compare(&left.0.name, &right.0.name))
        });
        let first = episodes[0].0;
        let mut seasons: Vec<u32> = episodes.iter().map(|entry| entry.1).collect();
        seasons.sort_unstable();
        seasons.dedup();
        entries.push(CatalogEntry {
            kind: "show".into(),
            server_id: String::new(),
            server_base_url: String::new(),
            unmatched: episodes
                .iter()
                .any(|(item, _, _)| irregular_names.contains(&item.name)),
            path: path.to_string(),
            title,
            item_id: first.id.clone(),
            item_name: first.name.clone(),
            episodes: episodes.len() as u32,
            seasons: seasons.len() as u32,
            season: episodes[0].1,
            year: year_in(&first.name).or_else(|| year_in(path)),
            updated_at: now_ts,
        });
    }

    for item in movies {
        let title = show_title(&item.name);
        entries.push(CatalogEntry {
            kind: "movie".into(),
            server_id: String::new(),
            server_base_url: String::new(),
            path: path.to_string(),
            title: if title.is_empty() {
                fallback_title(path)
            } else {
                title
            },
            item_id: item.id.clone(),
            item_name: item.name.clone(),
            episodes: 1,
            seasons: 1,
            season: 1,
            unmatched: title_is_weak(&item.name),
            year: year_in(&item.name).or_else(|| year_in(path)),
            updated_at: now_ts,
        });
    }

    entries
}

/// Bounded breadth-first walk with a small worker pool. Returns entries with
/// an empty `server_id`; the caller stamps it before storing.
pub fn scan_server(source: &ServerSource) -> Vec<CatalogEntry> {
    let root = crate::servers::root_path(source);
    let queue = Mutex::new(VecDeque::from([(root, 0usize)]));
    let results = Mutex::new(Vec::new());
    let active = AtomicUsize::new(0);
    let budget = AtomicUsize::new(MAX_FOLDERS);
    let now_ts = now();

    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| loop {
                let job = queue.lock().pop_front();
                let Some((path, depth)) = job else {
                    if active.load(Ordering::SeqCst) == 0 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                    continue;
                };
                active.fetch_add(1, Ordering::SeqCst);
                if let Ok(items) = dav::list(source, &path) {
                    let found = classify(&path, &items, now_ts);
                    if !found.is_empty() {
                        results.lock().extend(found);
                    }
                    if depth < MAX_DEPTH {
                        let mut next: Vec<String> = items
                            .iter()
                            .filter(|item| item.is_directory)
                            .map(|item| item.id.clone())
                            .collect();
                        next.sort_by(|left, right| natural_compare(left, right));
                        let mut queue = queue.lock();
                        for path in next {
                            let allowed = budget
                                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                                    if value == 0 {
                                        None
                                    } else {
                                        Some(value - 1)
                                    }
                                })
                                .is_ok();
                            if !allowed {
                                break;
                            }
                            queue.push_back((path, depth + 1));
                        }
                    }
                }
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    let mut entries = results.into_inner();
    entries.sort_by(|left, right| {
        natural_compare(&left.title, &right.title)
            .then_with(|| natural_compare(&left.item_id, &right.item_id))
    });
    // Deduplicate on the exact row, never on the folder alone: several shows
    // legitimately share one folder, and a folder-based filter silently threw
    // most of them away (the old bug: only some shows of a mixed folder were
    // recognised).
    let mut seen: std::collections::HashSet<(String, String, String)> = std::collections::HashSet::new();
    entries.retain(|entry| {
        seen.insert((entry.kind.clone(), entry.path.clone(), entry.title.to_lowercase()))
    });
    entries
}

/// One show living in `s01/`, `s02/`, ... must be one card: fold the per-folder
/// entries together, keeping the earliest season as the playable entry point.
fn merge_shows(entries: Vec<CatalogEntry>) -> Vec<CatalogEntry> {
    let mut shows: HashMap<String, CatalogEntry> = HashMap::new();
    let mut out: Vec<CatalogEntry> = Vec::new();
    for entry in entries {
        if entry.kind != "show" {
            out.push(entry);
            continue;
        }
        let key = format!("{}|{}", entry.server_id, entry.title.to_lowercase());
        match shows.get_mut(&key) {
            Some(existing) => {
                existing.seasons += entry.seasons;
                existing.episodes += entry.episodes;
                if entry.season < existing.season {
                    existing.season = entry.season;
                    existing.path = entry.path;
                    existing.item_id = entry.item_id;
                    existing.item_name = entry.item_name;
                    existing.year = entry.year;
                }
            }
            None => {
                shows.insert(key, entry);
            }
        }
    }
    out.extend(shows.into_values());
    out
}

/// Scan one server and merge the result into the store.
pub fn scan_and_store(store: &CatalogStore, source: &ServerSource) -> Result<Vec<CatalogEntry>, String> {
    let mut found = scan_server(source);
    for entry in &mut found {
        entry.server_id = source.id.clone();
        entry.server_base_url = source.base_url.clone();
    }
    found = merge_shows(found);
    // Irregular names stay playable in the folder view but must not appear on
    // the home poster wall with a made-up title/poster.
    found.retain(|entry| !entry.unmatched);
    store.replace_for_server(&source.id, found.clone())?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str) -> MediaItem {
        MediaItem {
            id: format!("/dav/{name}"),
            name: name.to_string(),
            is_directory: false,
            size: 1,
            modified_at: None,
            media_type: None,
        }
    }

    #[test]
    fn episodes_parse_from_common_names() {
        assert_eq!(parse_episode("Show.S01E02.1080p.mkv"), Some((1, 2)));
        assert_eq!(parse_episode("Show 1x10.mkv"), Some((1, 10)));
        assert_eq!(parse_episode("剧名 第03集.mkv"), Some((1, 3)));
        // Bare numbers are not episodes: "红色警戒999.mp4" is a movie.
        assert_eq!(parse_episode("绝世网红03.mkv"), None);
        assert_eq!(parse_episode("红色警戒999.mp4"), None);
        assert_eq!(parse_episode("Movie.2019.mkv"), None);
        assert_eq!(parse_episode("Interstellar.mkv"), None);
    }

    #[test]
    fn titles_come_from_filenames() {
        assert_eq!(show_title("绝命毒师.S01E02.1080p.WEB-DL.mkv"), "绝命毒师");
        assert_eq!(show_title("绝世网红03.mkv"), "绝世网红");
        assert_eq!(show_title("Breaking.Bad.S02E05.mkv"), "Breaking Bad");
        assert_eq!(show_title("01.mkv"), "");
    }

    #[test]
    fn a_folder_of_episodes_becomes_one_show() {
        let items = vec![
            item("绝命毒师.S02E03.mkv"),
            item("绝命毒师.S02E01.mkv"),
            item("绝命毒师.S02E02.mkv"),
            item("cover.jpg"),
        ];
        let entries = classify("/dav/TV/绝命毒师/s02", &items, 1);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.kind, "show");
        assert_eq!(entry.title, "绝命毒师");
        assert_eq!(entry.episodes, 3);
        assert_eq!(entry.seasons, 1);
        assert_eq!(entry.item_name, "绝命毒师.S02E01.mkv");
    }

    #[test]
    fn single_episode_shows_in_one_folder_are_all_kept() {
        // Each show contributes exactly one episode: all must stay.
        let items = vec![
            item("完美世界 第01集.mp4"),
            item("风骚律师 第01集.mp4"),
            item("怪奇物语 第01集.mp4"),
            item("绝命毒师 第01集.mp4"),
        ];
        let entries = classify("/dav/混合", &items, 1);
        let mut titles: Vec<&str> = entries.iter().map(|entry| entry.title.as_str()).collect();
        titles.sort_unstable();
        assert_eq!(titles.len(), 4, "all four shows must survive: {titles:?}");
        for expected in ["完美世界", "风骚律师", "怪奇物语", "绝命毒师"] {
            assert!(titles.contains(&expected), "{expected} missing from {titles:?}");
        }
    }

    #[test]
    fn one_folder_can_hold_several_shows() {
        // 绝命毒师 / 风骚律师 / 怪奇物语 all in one folder must not merge.
        let items = vec![
            item("绝命毒师S01E01.mkv"),
            item("绝命毒师S01E02.mkv"),
            item("风骚律师S01E01.mkv"),
            item("风骚律师S01E02.mkv"),
            item("怪奇物语 第01集.mp4"),
            item("怪奇物语 第02集.mp4"),
        ];
        let entries = classify("/dav/电视剧", &items, 1);
        let shows: Vec<&CatalogEntry> = entries.iter().filter(|entry| entry.kind == "show").collect();
        assert_eq!(shows.len(), 3);
        let mut titles: Vec<&str> = shows.iter().map(|entry| entry.title.as_str()).collect();
        titles.sort_unstable();
        assert_eq!(titles, ["怪奇物语", "绝命毒师", "风骚律师"]);
        for show in &shows {
            assert_eq!(show.episodes, 2);
        }
    }

    #[test]
    fn the_reported_names_group_together() {
        // 完美世界s01e200 / 完美世界s01e201 are one show.
        assert_eq!(show_title("完美世界s01e200.mp4"), "完美世界");
        assert_eq!(show_title("完美世界s01e201.mp4"), "完美世界");
        assert_eq!(parse_episode("完美世界s01e200.mp4"), Some((1, 200)));
        let items = vec![item("完美世界s01e200.mp4"), item("完美世界s01e201.mp4")];
        let entries = classify("/dav/完美世界/s01", &items, 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "完美世界");
        assert_eq!(entries[0].episodes, 2);
    }

    #[test]
    fn release_tags_after_the_episode_number_do_not_hide_it() {
        assert_eq!(bare_episode_number("完美世界 200 2160p 4K.mkv"), Some(200));
        assert_eq!(bare_episode_number("01.mkv"), Some(1));
        assert_eq!(bare_episode_number("完美世界.201.1080p.mkv"), Some(201));
        assert_eq!(show_title("完美世界 200 2160p 4K.mkv"), "完美世界");
    }

    #[test]
    fn chinese_episode_numbers_are_recognized() {
        assert_eq!(parse_episode("剧名 第三集.mp4"), Some((1, 3)));
        assert_eq!(parse_episode("剧名 第十二集.mp4"), Some((1, 12)));
        assert_eq!(show_title("剧名 第三集.mp4"), "剧名");
    }

    #[test]
    fn glued_episode_markers_are_not_part_of_the_title() {
        assert_eq!(show_title("绝命毒师S01E01.1080p.mkv"), "绝命毒师");
        assert_eq!(show_title("绝命毒师第03集.mp4"), "绝命毒师");
        assert_eq!(show_title("Show.S01E02.mkv"), "Show");
    }

    #[test]
    fn loose_movies_become_movie_entries() {
        let items = vec![item("流浪地球.2019.mkv"), item("another.mkv")];
        let entries = classify("/dav/Movies", &items, 1);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, "movie");
        assert_eq!(entries[0].title, "流浪地球");
        assert_eq!(entries[0].year.as_deref(), Some("2019"));
    }

    #[test]
    fn seasons_of_one_show_merge_into_one_entry() {
        let first = classify("/dav/TV/绝命毒师/s01", &[item("01.mkv"), item("02.mkv")], 1)
            .remove(0);
        let second = classify("/dav/TV/绝命毒师/s02", &[item("01.mkv"), item("02.mkv")], 1)
            .remove(0);
        assert_eq!(first.season, 1);
        assert_eq!(second.season, 2);
        let merged = merge_shows(vec![first, second]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].seasons, 2);
        assert_eq!(merged[0].episodes, 4);
        assert_eq!(merged[0].season, 1);
        assert!(merged[0].path.ends_with("s01"));
    }

    #[test]
    fn a_season_folder_with_bare_numbers_is_a_show() {
        let items = vec![item("01.mkv"), item("02.mkv"), item("03.mkv")];
        let entries = classify("/dav/TV/绝命毒师/s02", &items, 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, "show");
        assert_eq!(entries[0].title, "绝命毒师");
        assert_eq!(entries[0].episodes, 3);
    }
}