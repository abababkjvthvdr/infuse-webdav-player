//! Minimal TMDB poster lookup for the AList library.
//!
//! This intentionally does only what the poster wall needs: derive a title
//! and year from a file/folder name, search TMDB, and return a w342 poster as
//! a data URL. Responses and poster bytes are memoized for the session.

use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;

const API_BASE: &str = "https://api.themoviedb.org/3";
const IMAGE_BASE: &str = "https://image.tmdb.org/t/p/w342";

#[derive(Clone, Debug)]
struct Query {
    text: String,
    year: Option<u32>,
    media_type: &'static str,
}

fn cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn details_cache() -> &'static Mutex<HashMap<String, Option<Value>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Value>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Key entered in the app's Settings panel. Stored in memory here and persisted
/// by `lib.rs` to `<app_data_dir>/tmdb_key.txt`; takes priority over the
/// compile-time embedded key so a user can change it without a rebuild.
fn user_key() -> &'static Mutex<Option<String>> {
    static KEY: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    KEY.get_or_init(|| Mutex::new(None))
}

pub fn set_user_key(key: Option<String>) {
    *user_key().lock() = key.map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
}

pub fn get_user_key() -> Option<String> {
    user_key().lock().clone()
}

/// Drop memoized TMDB results so a newly entered key is used for everything.
pub fn clear_caches() {
    cache().lock().clear();
    details_cache().lock().clear();
}

fn api_key() -> Option<String> {
    if let Ok(value) = std::env::var("BRUSHLLM_TMDB_KEY") {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }
    if let Some(value) = get_user_key() {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    if let Some(value) = option_env!("BRUSHLLM_TMDB_KEY") {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if let Ok(value) = std::fs::read_to_string(dir.join("tmdb_key.txt")) {
                let value = value.trim().to_string();
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn strip_extension(name: &str) -> &str {
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

fn clean_title(name: &str) -> String {
    let name = strip_extension(name);
    let mut text = String::with_capacity(name.len());
    let mut bracket_depth = 0u32;
    for ch in name.chars() {
        match ch {
            '[' | '【' => bracket_depth += 1,
            ']' | '】' => bracket_depth = bracket_depth.saturating_sub(1),
            _ if bracket_depth > 0 => {}
            '.' | '_' | '+' | '(' | ')' | '（' | '）' => text.push(' '),
            _ => text.push(ch),
        }
    }
    let noise = [
        "2160p", "1080p", "720p", "4k", "bluray", "blu-ray", "web-dl", "webrip", "web",
        "hdtv", "remux", "x264", "x265", "h264", "h265", "h.264", "h.265", "hevc", "avc",
        "10bit", "8bit", "dts", "aac", "ddp", "atmos", "hdr", "dv", "国粤", "国语", "粤语",
        "中字", "双语", "内封", "外挂", "简中", "繁中",
    ];
    let tokens: Vec<&str> = text
        .split_whitespace()
        .filter(|token| !noise.contains(&token.to_ascii_lowercase().as_str()))
        .filter(|token| !is_episode_token(token))
        .map(strip_glued_number)
        .collect();
    let has_title = tokens.iter().any(|token| {
        !(token.len() == 4
            && token.bytes().all(|byte| byte.is_ascii_digit())
            && token.parse::<u32>().is_ok_and(|value| (1900..=2030).contains(&value)))
    });
    tokens
        .into_iter()
        .filter(|token| {
            !has_title
                || !(token.len() == 4
                    && token.bytes().all(|byte| byte.is_ascii_digit())
                    && token.parse::<u32>().is_ok_and(|value| (1900..=2030).contains(&value)))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// "S01E02", "E03", "EP03", "第3集": tokens that describe an episode, not a
/// title. Keeping them in the query drags TMDB towards unrelated results.
fn is_episode_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if lower.starts_with('第') && (lower.ends_with('集') || lower.ends_with('话')) {
        return true;
    }
    if let Some(rest) = lower.strip_prefix('s') {
        if let Some((season, episode)) = rest.split_once('e') {
            if !season.is_empty()
                && season.bytes().all(|b| b.is_ascii_digit())
                && !episode.is_empty()
                && episode.bytes().all(|b| b.is_ascii_digit())
            {
                return true;
            }
        }
    }
    let body = lower
        .strip_prefix("ep")
        .or_else(|| lower.strip_prefix('e'));
    match body {
        Some(body) => !body.is_empty() && body.len() <= 3 && body.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// "s01", "S1E01", "Season 2", "第3季", "第三季", "Specials": a folder that
/// names a season only. It never carries the show name, so the parent folder
/// must be used for the lookup instead.
fn is_season_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower == "specials" || lower == "special" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix('s') {
        if !rest.is_empty() && rest.len() <= 2 && rest.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
        if rest.starts_with('e') {
            return true;
        }
    }
    lower.starts_with("season") || lower.contains('季')
}


/// "绝世网红01" → "绝世网红": a 1-3 digit episode number glued to the title.
/// Years (4 digits) and bare numbers are left alone.
fn strip_glued_number(token: &str) -> &str {
    let trimmed = token.trim_end_matches(|c: char| c.is_ascii_digit());
    let digits = token.len() - trimmed.len();
    if (1..=3).contains(&digits)
        && !trimmed.is_empty()
        && trimmed.chars().any(|c| !c.is_ascii_digit())
    {
        trimmed
    } else {
        token
    }
}

fn year_of(name: &str) -> Option<u32> {
    let bytes = name.as_bytes();
    for index in 0..bytes.len().saturating_sub(3) {
        if !bytes[index..index + 4].iter().all(u8::is_ascii_digit) {
            continue;
        }
        let value = name[index..index + 4].parse::<u32>().ok()?;
        if (1900..=2100).contains(&value) && value <= 2030 {
            return Some(value);
        }
    }
    None
}

fn tv_marker(name: &str) -> Option<usize> {
    let lower = name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for index in 0..bytes.len().saturating_sub(3) {
        if bytes[index] == b's' && bytes[index + 1].is_ascii_digit() {
            let mut cursor = index + 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'e' && cursor + 1 < bytes.len() && bytes[cursor + 1].is_ascii_digit() {
                return Some(index);
            }
        }
    }
    None
}

fn derive(name: &str, context: &str, is_directory: bool) -> Query {
    let context = clean_title(context);
    let year = year_of(name).or_else(|| year_of(&context));
    if is_directory && is_season_name(name) {
        return Query {
            text: if context.is_empty() { clean_title(name) } else { context },
            year,
            media_type: "tv",
        };
    }
    if let Some(index) = tv_marker(name) {
        let title = clean_title(&name[..index]);
        return Query {
            text: if title.is_empty() { context } else { title },
            year,
            media_type: "tv",
        };
    }
    let own = clean_title(name);
    if !is_directory {
        // The filename is the source of truth: one folder can hold several
        // shows, so the folder name must not decide the poster. Only an
        // episode-number-only name ("01.mkv") falls back to the folder.
        let own_is_title = !own.is_empty() && own.chars().any(|c| !c.is_ascii_digit());
        if own_is_title {
            return Query { text: own, year, media_type: "multi" };
        }
        if !context.is_empty() {
            return Query { text: context, year, media_type: "tv" };
        }
    }
    Query {
        text: if own.is_empty() { context } else { own },
        year,
        media_type: "multi",
    }
}

/// Where downloaded posters are cached on disk. The in-memory cache dies with
/// the process, so every launch re-downloaded all ~20 posters before the wall
/// could render. A file next to the other app data makes the second launch
/// instant.
fn poster_dir() -> &'static Mutex<Option<std::path::PathBuf>> {
    static DIR: OnceLock<Mutex<Option<std::path::PathBuf>>> = OnceLock::new();
    DIR.get_or_init(|| Mutex::new(None))
}

/// Point the disk cache at `<app data>/tmdb_posters`. Called once at startup.
pub fn set_cache_dir(dir: std::path::PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    *poster_dir().lock() = Some(dir);
}

fn poster_file(cache_key: &str) -> Option<std::path::PathBuf> {
    let dir = poster_dir().lock().clone()?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in cache_key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Some(dir.join(format!("{hash:016x}.img")))
}

/// Removes cached posters untouched for `keep_days`.
pub fn prune_poster_cache(keep_days: u64) {
    let Some(dir) = poster_dir().lock().clone() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(keep_days * 86_400));
    for entry in entries.flatten() {
        let expired = match (cutoff, entry.metadata().and_then(|meta| meta.modified())) {
            (Some(cutoff), Ok(modified)) => modified < cutoff,
            _ => false,
        };
        if expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Given a display name, its parent folder name and whether it is a folder,
/// search TMDB and return a w342 poster data URL. `None` means no key, no
/// match, or any network failure; the UI then keeps its local/placeholder
/// poster.
pub fn poster_for(name: &str, context: &str, is_directory: bool) -> Option<String> {
    let key = api_key()?;
    let query = derive(name, context, is_directory);
    if query.text.is_empty() {
        return None;
    }
    // Keep the original cache key so already-downloaded posters (the image
    // bytes are language-independent) keep showing instead of going blank.
    let cache_key = format!("{}|{}|{:?}", query.media_type, query.text, query.year);
    if let Some(value) = cache().lock().get(&cache_key).cloned() {
        return value;
    }
    // Disk first: a poster downloaded yesterday is still valid today.
    if let Some(file) = poster_file(&cache_key) {
        if let Ok(bytes) = std::fs::read(&file) {
            if !bytes.is_empty() {
                let value = Some(format!(
                    "data:image/jpeg;base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                ));
                cache().lock().insert(cache_key, value.clone());
                return value;
            }
        }
    }
    let result = lookup(&key, &query);
    // Persist the encoded payload so the next run skips the network entirely.
    if let (Some(file), Some(data)) = (poster_file(&cache_key), result.as_deref()) {
        if let Some(encoded) = data.strip_prefix("data:image/jpeg;base64,") {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) {
                let _ = std::fs::write(&file, bytes);
            }
        }
    }
    cache().lock().insert(cache_key, result.clone());
    result
}

/// Run one TMDB search in a given language and return the raw results array.
fn search_results_lang(
    agent: &ureq::Agent,
    key: &str,
    endpoint: &str,
    text: &str,
    language: &str,
    year: Option<u32>,
    media_type: &str,
) -> Vec<Value> {
    let mut request = agent
        .get(endpoint)
        .query("api_key", key)
        .query("query", text)
        .query("language", language)
        .query("include_adult", "false");
    if let Some(year) = year {
        match media_type {
            "tv" => request = request.query("first_air_date_year", &year.to_string()),
            "movie" => request = request.query("year", &year.to_string()),
            _ => {}
        }
    }
    let response = match request.call() {
        Ok(response) => response,
        Err(_) => return Vec::new(),
    };
    let value: Value = match response.into_string().ok().and_then(|t| serde_json::from_str(&t).ok()) {
        Some(value) => value,
        None => return Vec::new(),
    };
    value.get("results").and_then(Value::as_array).cloned().unwrap_or_default()
}

/// Pick the best match from a merged pool of results. Rank by title similarity
/// (against the display name AND the original-language name), then popularity.
fn best_from_results(query: &Query, wanted: &str, results: &[Value]) -> Option<Value> {
    results
        .iter()
        .filter(|item| {
            query.media_type != "multi"
                || item.get("media_type").and_then(Value::as_str) != Some("person")
        })
        .filter(|item| item.get("poster_path").and_then(Value::as_str).is_some())
        .max_by_key(|item| {
            let popularity = item.get("popularity").and_then(Value::as_f64).unwrap_or(0.0);
            (title_match_score(item, wanted), (popularity * 1000.0) as i64)
        })
        .cloned()
}

fn search_result(key: &str, query: &Query) -> Option<Value> {
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(15))
        .build();
    let endpoint = match query.media_type {
        "tv" => format!("{API_BASE}/search/tv"),
        "movie" => format!("{API_BASE}/search/movie"),
        _ => format!("{API_BASE}/search/multi"),
    };
    // Two searches: zh-CN keeps Chinese-name recognition; en-US matches
    // original Latin/Japanese titles like "Gachiakuta" that zh-CN misses
    // (this is what the stock iOS Infuse does). Merge, then rank by name match.
    let mut pool = search_results_lang(&agent, key, &endpoint, &query.text, "zh-CN", query.year, query.media_type);
    let en = search_results_lang(&agent, key, &endpoint, &query.text, "en-US", query.year, query.media_type);
    // Prefer en-US entries when the two searches found the same id: the en
    // record carries the original_name used to match Latin titles. Dedup by id.
    for item in en {
        let id = item.get("id").and_then(Value::as_i64);
        let duplicate = pool.iter().any(|existing| {
            id.is_some() && existing.get("id").and_then(Value::as_i64) == id
        });
        if !duplicate {
            pool.push(item);
        }
    }
    let wanted = normalized(&query.text);
    best_from_results(query, &wanted, &pool)
}

/// Case/punctuation-insensitive form used to compare a folder name with a
/// TMDB title ("绝命毒师" vs "绝命毒师 ", "Breaking Bad" vs "breaking.bad").
fn normalized(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn title_match_score(item: &Value, wanted: &str) -> i32 {
    if wanted.is_empty() {
        return 0;
    }
    let mut best = 0;
    for key in ["name", "original_name", "title", "original_title"] {
        let Some(value) = item.get(key).and_then(Value::as_str) else {
            continue;
        };
        let candidate = normalized(value);
        if candidate.is_empty() {
            continue;
        }
        let score = if candidate == wanted {
            100
        } else if candidate.starts_with(wanted) || wanted.starts_with(&candidate) {
            70
        } else if candidate.contains(wanted) || wanted.contains(&candidate) {
            45
        } else {
            10
        };
        best = best.max(score);
    }
    best
}

fn poster_for_result(agent: &ureq::Agent, result: &Value) -> Option<String> {
    let poster_path = result.get("poster_path").and_then(Value::as_str)?;
    image_data(agent, poster_path)
}

/// Download one poster path and inline it as a data URL. Kept separate so the
/// "edit metadata" picker can store the chosen artwork without another search.
fn image_data(agent: &ureq::Agent, poster_path: &str) -> Option<String> {
    if !poster_path.starts_with('/') {
        return None;
    }
    let image_url = format!("{IMAGE_BASE}{poster_path}");
    let response = agent.get(&image_url).call().ok()?;
    let mut bytes = Vec::new();
    use std::io::Read as _;
    response
        .into_reader()
        .take(8 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

fn lookup(key: &str, query: &Query) -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(15))
        .build();
    let result = search_result(key, query)?;
    poster_for_result(&agent, &result)
}

/// Season artwork: `/tv/{id}/season/{n}` has its own poster, so a "s02"
/// folder shows season 2 instead of the show-level poster (which would make
/// every season look like the first one). Falls back to the show poster.
pub fn season_poster(name: &str, context: &str, season: u32) -> Option<String> {
    let key = api_key()?;
    let query = derive(name, context, true);
    if query.text.is_empty() {
        return None;
    }
    let cache_key = format!("season|{}|{season}", query.text);
    if let Some(value) = cache().lock().get(&cache_key).cloned() {
        return value;
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(15))
        .build();
    let show = search_tv(&agent, &key, &query.text);
    let result = show.as_ref().and_then(|show| {
        let id = show.get("id").and_then(Value::as_i64)?;
        let season_value = agent
            .get(&format!("{API_BASE}/tv/{id}/season/{season}"))
            .query("api_key", &key)
            .query("language", "zh-CN")
            .call()
            .ok()
            .and_then(|response| response.into_string().ok())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        let season_path = season_value
            .as_ref()
            .and_then(|value| value.get("poster_path"))
            .and_then(Value::as_str);
        let path = season_path
            .or_else(|| show.get("poster_path").and_then(Value::as_str))?;
        image_data(&agent, path)
    });
    cache().lock().insert(cache_key, result.clone());
    result
}

fn search_tv(agent: &ureq::Agent, key: &str, text: &str) -> Option<Value> {
    let endpoint = format!("{API_BASE}/search/tv");
    let mut pool = search_results_lang(agent, key, &endpoint, text, "zh-CN", None, "tv");
    let en = search_results_lang(agent, key, &endpoint, text, "en-US", None, "tv");
    for item in en {
        let id = item.get("id").and_then(Value::as_i64);
        let duplicate = pool.iter().any(|existing| {
            id.is_some() && existing.get("id").and_then(Value::as_i64) == id
        });
        if !duplicate {
            pool.push(item);
        }
    }
    let wanted = normalized(text);
    let query = Query { text: text.to_owned(), year: None, media_type: "tv" };
    best_from_results(&query, &wanted, &pool)
}

/// Candidates for the "edit metadata" picker: id, type, localized and
/// original titles, year, overview and the poster path (the UI can render
/// `https://image.tmdb.org/t/p/w185<posterPath>` directly).
pub fn search_candidates(query: &str) -> Vec<Value> {
    let Some(key) = api_key() else {
        return Vec::new();
    };
    let text = query.trim();
    if text.is_empty() {
        return Vec::new();
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(15))
        .build();
    let Ok(response) = agent
        .get(&format!("{API_BASE}/search/multi"))
        .query("api_key", &key)
        .query("query", text)
        .query("language", "zh-CN")
        .query("include_adult", "false")
        .call()
    else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&response.into_string().unwrap_or_default()) else {
        return Vec::new();
    };
    let Some(results) = value.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    results
        .iter()
        .filter(|item| {
            let media_type = item.get("media_type").and_then(Value::as_str).unwrap_or("");
            (media_type == "tv" || media_type == "movie")
                && item.get("poster_path").and_then(Value::as_str).is_some()
        })
        .take(12)
        .map(|item| {
            let media_type = item.get("media_type").and_then(Value::as_str).unwrap_or("movie");
            let title = item
                .get("name")
                .or_else(|| item.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let original = item
                .get("original_name")
                .or_else(|| item.get("original_title"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let date = item
                .get("first_air_date")
                .or_else(|| item.get("release_date"))
                .and_then(Value::as_str)
                .unwrap_or("");
            serde_json::json!({
                "id": item.get("id").cloned().unwrap_or(Value::Null),
                "mediaType": media_type,
                "title": title,
                "originalTitle": original,
                "year": if date.len() >= 4 { date[..4].to_string() } else { String::new() },
                "overview": item.get("overview").and_then(Value::as_str).unwrap_or(""),
                "posterPath": item.get("poster_path").and_then(Value::as_str).unwrap_or(""),
            })
        })
        .collect()
}

/// Inline a poster path chosen in the picker as a data URL.
pub fn poster_data(poster_path: &str) -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(20))
        .build();
    image_data(&agent, poster_path)
}

/// Detail page payload for a movie/show:/// Detail page payload for a movie/show: title, original title, overview,
/// rating, year, poster and principal cast. No server address or path is sent
/// to TMDB.
pub fn details_for(
    name: &str,
    context: &str,
    is_directory: bool,
    media_type: Option<&str>,
) -> Option<Value> {
    let key = api_key()?;
    let mut query = derive(name, context, is_directory);
    // A single movie file is a movie: searching /movie first avoids picking an
    // unrelated TV entry with a similar name (and gives the movie's cast).
    if let Some(kind) = media_type {
        if kind == "movie" || kind == "tv" {
            query.media_type = if kind == "movie" { "movie" } else { "tv" };
            if kind == "movie" && query.text.is_empty() {
                return None;
            }
        }
    }
    if query.text.is_empty() {
        return None;
    }
    let cache_key = format!("details|{}|{}|{:?}", query.media_type, query.text, query.year);
    if let Some(value) = details_cache().lock().get(&cache_key).cloned() {
        return value;
    }
    let result = search_result(&key, &query);
    let value = result.and_then(|result| details_from_result(&key, &result, &query));
    details_cache().lock().insert(cache_key, value.clone());
    value
}

fn details_from_result(key: &str, result: &Value, query: &Query) -> Option<Value> {
    let id = result.get("id")?.as_i64()?;
    let media_type = if query.media_type == "tv" || query.media_type == "movie" {
        query.media_type
    } else {
        result.get("media_type").and_then(Value::as_str).unwrap_or("movie")
    };
    let endpoint = format!("{API_BASE}/{media_type}/{id}");
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(15))
        .build();
    let response = agent
        .get(&endpoint)
        .query("api_key", key)
        .query("language", "zh-CN")
        .query("append_to_response", "credits")
        .call()
        .ok()?;
    let value: Value = serde_json::from_str(&response.into_string().ok()?).ok()?;
    let title = value.get("title").or_else(|| value.get("name")).and_then(Value::as_str).unwrap_or(&query.text);
    let original = value
        .get("original_title")
        .or_else(|| value.get("original_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let overview = value.get("overview").and_then(Value::as_str).unwrap_or("");
    let year = value
        .get("release_date")
        .or_else(|| value.get("first_air_date"))
        .and_then(Value::as_str)
        .and_then(|date| date.get(..4));
    let cast = value
        .get("credits")
        .and_then(|credits| credits.get("cast"))
        .and_then(Value::as_array)
        .map(|cast| {
            cast.iter()
                .take(10)
                .filter_map(|person| {
                    let actor = person.get("name").and_then(Value::as_str)?;
                    let character = person.get("character").and_then(Value::as_str).unwrap_or("");
                    Some(serde_json::json!({ "name": actor, "character": character }))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let poster = poster_for_result(&agent, &value);
    Some(serde_json::json!({
        "id": id,
        "mediaType": media_type,
        "title": title,
        "originalTitle": original,
        "overview": overview,
        "year": year,
        "rating": value.get("vote_average").and_then(Value::as_f64).unwrap_or(0.0),
        "poster": poster,
        "cast": cast,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_episode_queries() {
        let query = derive("Show.S01E02.1080p.WEB-DL.mkv", "", false);
        assert_eq!(query.text, "Show");
        assert_eq!(query.media_type, "tv");
    }

    #[test]
    fn movie_folder_and_year() {
        let query = derive("Interstellar.2014.mkv", "Interstellar (2014)", false);
        assert_eq!(query.text, "Interstellar");
        assert_eq!(query.year, Some(2014));
    }

    #[test]
    fn season_folder_uses_show_context() {
        let query = derive("Season 1", "The Show", true);
        assert_eq!(query.text, "The Show");
        assert_eq!(query.media_type, "tv");
    }

    #[test]
    #[ignore = "network + real TMDB API key"]
    fn live_poster_lookup() {
        let poster = poster_for("Interstellar.2014.mkv", "Interstellar (2014)", false);
        assert!(poster.is_some_and(|value| value.starts_with("data:image/jpeg;base64,")));
    }

    #[test]
    #[ignore = "network + real TMDB API key"]
    fn live_details_lookup() {
        let details = details_for("Interstellar.2014.mkv", "Interstellar (2014)", false, None);
        let details = details.expect("details");
        assert!(details.get("overview").and_then(Value::as_str).is_some());
        assert!(!details.get("cast").and_then(Value::as_array).unwrap().is_empty());
    }

    #[test]
    fn bare_season_folder_uses_the_show_name() {
        // 绝命毒师/s01/… must be looked up as 绝命毒师, not as "s01".
        for season in ["s01", "S1", "Season 1", "第1季", "第一季"] {
            let query = derive(season, "绝命毒师", true);
            assert_eq!(query.text, "绝命毒师", "{season}");
            assert_eq!(query.media_type, "tv", "{season}");
        }
        assert_eq!(derive("specials", "Breaking Bad", true).text, "Breaking Bad");
    }

    #[test]
    fn episode_tokens_are_not_part_of_the_title() {
        let query = derive("绝命毒师.S01E01.1080p.mkv", "", false);
        assert_eq!(query.text, "绝命毒师");
        assert_eq!(query.media_type, "tv");
        assert_eq!(derive("绝命毒师 第03集.mkv", "绝命毒师", false).text, "绝命毒师");
        assert_eq!(derive("绝命毒师.EP03.mkv", "绝命毒师", false).text, "绝命毒师");
    }

    #[test]
    fn a_real_filename_beats_a_generic_folder() {
        // "电影/流浪地球.mkv": the file is the title, the folder is a category.
        assert_eq!(derive("流浪地球.mkv", "电影", false).text, "流浪地球");
        // "剧名/01.mkv": the file has no title, so the show folder wins.
        let query = derive("01.mkv", "绝命毒师", false);
        assert_eq!(query.text, "绝命毒师");
        assert_eq!(query.media_type, "tv");
    }

    #[test]
    fn filenames_beat_the_folder_name() {
        // One folder can hold several shows; the poster follows the file.
        let query = derive("绝世网红03.mkv", "电视剧", false);
        assert_eq!(query.text, "绝世网红");
        let query = derive("绝命毒师.S01E01.1080p.mkv", "电视剧", false);
        assert_eq!(query.text, "绝命毒师");
        assert_eq!(derive("风骚律师.S02E05.mkv", "电视剧", false).text, "风骚律师");
    }

    #[test]
    fn exact_titles_outrank_popular_mismatches() {
        let wanted = normalized("绝命毒师");
        let exact = serde_json::json!({
            "name": "绝命毒师", "popularity": 1.0, "poster_path": "/a.jpg"
        });
        let popular = serde_json::json!({
            "name": "绝命毒师：续命之徒", "popularity": 900.0, "poster_path": "/b.jpg"
        });
        assert!(title_match_score(&exact, &wanted) > title_match_score(&popular, &wanted));
    }

    #[test]
    fn title_2012_is_not_treated_as_a_year() {
        let query = derive("2012.mkv", "", false);
        assert_eq!(query.text, "2012");
    }
}
