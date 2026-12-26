//! Online danmaku (bullet comments) support.
//!
//! Two backends:
//! 1. Official dandanplay Open Danmaku Network (`https://api.dandanplay.net`)
//!    using signed-header auth (`X-AppId`, `X-Timestamp`, `X-Signature`).
//!    Credentials are entered by the user in Settings and stored only on their
//!    machine — never embedded in the binary or repository.
//! 2. Optional public danmu_api-compatible servers (custom server / fallback).
//!
//! Flow: title -> `/api/v2/match` or `/api/v2/search/episodes` -> episodeId
//! -> `/api/v2/comment/{id}` -> build an ASS subtitle with scrolling `\move`
//! effects -> hand the path back so the caller can feed it to mpv via `sub-add`.

use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

/// Official dandanplay Open Danmaku Network base URL.
const OFFICIAL_BASE: &str = "https://api.dandanplay.net";

/// Public danmu_api-compatible servers (free, no key). Tried when no official
/// credentials are configured, or as a fallback after the official source.
const PUBLIC_SERVERS: &[&str] = &[
    "https://api.danmu.icu",
    "https://danmu-api.aqua-ovo.com",
    "https://dm.kkk.lol",
];

/// User-supplied official API credentials.
#[derive(Clone)]
pub struct DanmakuCredentials {
    pub app_id: String,
    pub app_secret: String,
}

impl DanmakuCredentials {
    pub fn is_usable(&self) -> bool {
        !self.app_id.trim().is_empty() && !self.app_secret.trim().is_empty()
    }
}

fn normalize_base(base: &str) -> String {
    let mut b = base.trim().trim_end_matches('/').to_string();
    if !b.starts_with("http://") && !b.starts_with("https://") {
        b = format!("https://{b}");
    }
    b
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build signed authentication headers for one official API request.
/// `path` must be the URL path only, without host or query string.
/// Algorithm: base64(sha256(AppId + Timestamp + Path + AppSecret)).
fn auth_headers(cred: &DanmakuCredentials, path: &str) -> Vec<(String, String)> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .to_string();
    let data = format!("{}{}{}{}", cred.app_id.trim(), ts, path, cred.app_secret.trim());
    let digest = Sha256::digest(data.as_bytes());
    let sig = base64::engine::general_purpose::STANDARD.encode(digest);
    vec![
        ("X-AppId".to_string(), cred.app_id.trim().to_string()),
        ("X-Timestamp".to_string(), ts),
        ("X-Signature".to_string(), sig),
    ]
}

fn apply_auth(req: ureq::Request, headers: &[(String, String)]) -> ureq::Request {
    let mut r = req;
    for (k, v) in headers {
        r = r.set(k, v);
    }
    r
}

/// Translate an official 403 `X-Error-Message` into a helpful Chinese message.
fn describe_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, resp) => {
            let reason = resp
                .header("X-Error-Message")
                .unwrap_or("")
                .to_string();
            let hint = match reason.as_str() {
                "Missing Authentication Headers" => "未填写弹幕凭证",
                "Invalid AppId" => "AppId 无效",
                "Invalid AppSecret" => "AppSecret 无效",
                "Invalid Signature" => "签名不匹配（请检查 AppSecret 是否复制完整）",
                "Invalid Timestamp" => "系统时间不准，请开启自动校准时间",
                _ => if reason.is_empty() { "请求被拒绝" } else { &reason },
            };
            format!("HTTP {code}: {hint}")
        }
        other => other.to_string(),
    }
}

/// One fetched danmaku comment.
struct Comment {
    time: f64,
    text: String,
    color: u32,
    mode: i32, // 1 = scroll, 4 = bottom, 5 = top
    size: i32, // 25 = medium, 18 = small
}

fn parse_color(v: Option<&Value>) -> u32 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0xFFFFFF) as u32,
        Some(Value::String(s)) => {
            let s = s.trim().trim_start_matches('#');
            u32::from_str_radix(s, 16).unwrap_or(0xFFFFFF)
        }
        _ => 0xFFFFFF,
    }
}

fn pick_comments(v: &Value) -> Vec<Comment> {
    // danmu_api may return a bare array, or an object with comments/danmaku.
    let arr: Option<&Vec<Value>> = if let Value::Array(a) = v {
        Some(a)
    } else {
        v.get("comments")
            .or_else(|| v.get("danmaku"))
            .and_then(Value::as_array)
    };
    let Some(arr) = arr else { return Vec::new() };
    let mut out = Vec::new();
    for item in arr {
        let text = item
            .get("text")
            .or_else(|| item.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if text.is_empty() {
            continue;
        }
        let time = item
            .get("time")
            .or_else(|| item.get("timeStamp"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let color = parse_color(item.get("color"));
        let mode = item
            .get("mode")
            .and_then(Value::as_i64)
            .unwrap_or(1) as i32;
        let size = item
            .get("size")
            .and_then(Value::as_i64)
            .unwrap_or(25) as i32;
        // ASS colors are &HBBGGRR; API colors are decimal RGB (0xRRGGBB).
        let r = (color >> 16) & 0xFF;
        let g = (color >> 8) & 0xFF;
        let b = color & 0xFF;
        let ass_color = (b << 16) | (g << 8) | r;
        let clean = text
            .replace('\\', "\\\\")
            .replace('{', "【")
            .replace('}', "】")
            .replace('\n', " ")
            .replace('\r', " ");
        out.push(Comment { time, text: clean, color: ass_color, mode, size });
    }
    out
}

/// Escape text for an ASS dialogue field.
fn ass_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('{', "【")
        .replace('}', "】")
}

/// Build a scrolling ASS subtitle from the comments.
fn build_ass(comments: &[Comment], playres_x: u32, playres_y: u32) -> String {
    let mut s = String::new();
    s.push_str("[Script Info]\n");
    s.push_str("ScriptType: v4.00+\n");
    s.push_str("PlayResX: 640\n");
    s.push_str("PlayResY: 360\n");
    s.push_str("WrapStyle: 2\n");
    s.push_str("ScaledBorderAndShadow: yes\n\n");
    s.push_str("[V4+ Styles]\n");
    s.push_str("Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n");
    // Scroll / top / bottom styles. Alignment 8=top, 2=bottom.
    s.push_str("Style: DScroll,Microsoft YaHei,22,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1.5,0,8,10,10,10,1\n");
    s.push_str("Style: DTop,Microsoft YaHei,22,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1.5,0,8,10,10,6,1\n");
    s.push_str("Style: DBottom,Microsoft YaHei,22,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1.5,0,2,10,10,6,1\n");
    s.push_str("\n[Events]\n");
    s.push_str("Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");

    let speed = 110.0_f64; // px per second, leftward
    let x = playres_x.max(640) as f64;
    let y = playres_y.max(360) as f64;
    for c in comments.iter() {
        let start = c.time.max(0.0);
        let dur = if c.mode == 1 {
            let w = c.text.chars().count() as f64 * 16.0 + x;
            (w / speed).clamp(4.0, 12.0)
        } else {
            4.0
        };
        let end = start + dur;
        let style = if c.mode == 5 { "DTop" } else if c.mode == 4 { "DBottom" } else { "DScroll" };
        let fontsize = if c.size <= 18 { 18 } else { 22 };
        let color_hex = format!("&H{:06X}", c.color);
        let text = ass_escape(&c.text);
        let start_t = ass_time(start);
        let end_t = ass_time(end);
        let effect = if c.mode == 1 {
            format!("{{\\move({:.0},{:.0},{:.0},{:.0})\\fs{}\\c{}}}", x, y * 0.18, -((c.text.chars().count() as f64) * 16.0 + 40.0), y * 0.18, fontsize, color_hex)
        } else if c.mode == 5 {
            format!("{{\\an8\\pos({:.0},{:.0})\\fs{}\\c{}}}", x / 2.0, y * 0.12, fontsize, color_hex)
        } else {
            format!("{{\\an2\\pos({:.0},{:.0})\\fs{}\\c{}}}", x / 2.0, y * 0.86, fontsize, color_hex)
        };
        s.push_str(&format!(
            "Dialogue: 0,{},{},{},,0,0,0,,{}{}\n",
            start_t, end_t, style, effect, text
        ));
    }
    s
}

fn ass_time(sec: f64) -> String {
    let cs = (sec * 100.0).round() as u64;
    let h = cs / 360000;
    let m = (cs % 360000) / 6000;
    let s = (cs % 6000) / 100;
    let c = cs % 100;
    format!("{h}:{m:02}:{s:02}.{c:02}")
}

/// Result of a fetch: the ASS file path + a short status message.
pub struct DanmakuFile {
    pub path: std::path::PathBuf,
    pub count: usize,
    pub anime: String,
    pub episode: String,
}

fn write_ass(
    out_dir: &std::path::Path,
    episode_id: &str,
    comments: &[Comment],
    anime: &str,
    episode: &str,
    source: &str,
) -> Result<DanmakuFile, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let file = out_dir.join(format!("danmaku_{episode_id}.ass"));
    let ass = build_ass(comments, 640, 360);
    std::fs::write(&file, ass).map_err(|e| e.to_string())?;
    log::info!("danmaku: {} comments from {source} -> {:?}", comments.len(), file);
    Ok(DanmakuFile {
        path: file,
        count: comments.len(),
        anime: anime.to_string(),
        episode: episode.to_string(),
    })
}

fn id_as_string(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::to_string)
        .or_else(|| v.as_u64().map(|n| n.to_string()))
}

/// Extract (episodeId, animeTitle, episodeTitle) from a match/search response.
fn extract_episode(v: &Value) -> Option<(String, String, String)> {
    // Direct match result: {"episodeId": ..., "animeTitle": ..., "episodeTitle": ...}
    if let Some(id) = v.get("episodeId").or_else(|| v.get("episode_id")).and_then(id_as_string) {
        let anime = v.get("animeTitle").and_then(Value::as_str).unwrap_or("").to_string();
        let episode = v.get("episodeTitle").and_then(Value::as_str).unwrap_or("").to_string();
        return Some((id, anime, episode));
    }
    // Search result: {"animes": [{"animeTitle": ..., "episodes": [{"episodeId": ...}]}]}
    let animes = v
        .get("animes")
        .or_else(|| v.get("data").and_then(|d| d.get("animes")))
        .and_then(Value::as_array);
    if let Some(animes) = animes {
        for anime in animes {
            let anime_title = anime.get("animeTitle").and_then(Value::as_str).unwrap_or("");
            if let Some(eps) = anime.get("episodes").and_then(Value::as_array) {
                for ep in eps {
                    if let Some(id) = ep.get("episodeId").or_else(|| ep.get("episode_id")).and_then(id_as_string) {
                        let ep_title = ep.get("episodeTitle").and_then(Value::as_str).unwrap_or("");
                        return Some((id, anime_title.to_string(), ep_title.to_string()));
                    }
                }
            }
        }
    }
    // Match result with a "matches" array.
    if let Some(matches) = v.get("matches").and_then(Value::as_array) {
        for m in matches {
            if let Some(id) = m.get("episodeId").or_else(|| m.get("episode_id")).and_then(id_as_string) {
                let anime = m.get("animeTitle").and_then(Value::as_str).unwrap_or("").to_string();
                let episode = m.get("episodeTitle").and_then(Value::as_str).unwrap_or("").to_string();
                return Some((id, anime, episode));
            }
        }
    }
    None
}

/// Fetch comments from the official dandanplay API with signed auth headers.
fn fetch_official(
    agent: &ureq::Agent,
    title: &str,
    out_dir: &std::path::Path,
    cred: &DanmakuCredentials,
) -> Result<DanmakuFile, String> {
    // Step 1: match by file name (no file access needed, so fileNameOnly).
    let path = "/api/v2/match";
    let body = serde_json::json!({ "fileName": title, "matchMode": "fileNameOnly" }).to_string();
    let headers = auth_headers(cred, path);
    let matched: Option<Value> = match apply_auth(agent.post(&format!("{OFFICIAL_BASE}{path}")), &headers)
        .set("Content-Type", "application/json")
        .send_string(&body)
    {
        Ok(resp) => resp.into_string().ok().and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok()),
        Err(e) => return Err(describe_error(e)),
    };

    let mut chosen = matched.as_ref().and_then(extract_episode);

    // Step 2: fall back to title search if match failed / found nothing.
    if chosen.is_none() {
        let path = "/api/v2/search/episodes";
        let url = format!("{OFFICIAL_BASE}{path}?anime={}", urlencode(title));
        let headers = auth_headers(cred, path);
        let resp = apply_auth(agent.get(&url), &headers)
            .call()
            .map_err(describe_error)?;
        let text = resp.into_string().map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("搜索结果解析失败: {e}"))?;
        chosen = extract_episode(&v);
    }

    let (episode_id, anime, episode) = chosen
        .ok_or_else(|| format!("没有匹配到《{title}》对应的弹幕库"))?;

    // Step 3: fetch comments. `withRelated=true` merges third-site comments.
    let path = format!("/api/v2/comment/{episode_id}");
    let url = format!("{OFFICIAL_BASE}{path}?withRelated=true&chConvert=0");
    let headers = auth_headers(cred, &path);
    let resp = apply_auth(agent.get(&url), &headers)
        .call()
        .map_err(describe_error)?;
    let text = resp.into_string().map_err(|e| e.to_string())?;
    let raw: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("弹幕解析失败: {e}"))?;
    let comments = pick_comments(&raw);
    if comments.is_empty() {
        return Err(format!("《{anime} {episode}》暂无在线弹幕"));
    }
    write_ass(out_dir, &episode_id, &comments, &anime, &episode, "dandanplay")
}

/// Fetch danmaku for a video title and write an ASS file into `out_dir`.
/// Official credentials take priority; public servers are the fallback.
pub fn fetch(
    title: &str,
    out_dir: &std::path::Path,
    custom_server: Option<&str>,
    credentials: Option<&DanmakuCredentials>,
) -> Result<DanmakuFile, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(15))
        .build();

    let mut last_err = String::new();
    if let Some(cred) = credentials {
        if cred.is_usable() {
            match fetch_official(&agent, title, out_dir, cred) {
                Ok(file) => return Ok(file),
                Err(e) => {
                    log::warn!("danmaku: official API failed: {e}");
                    last_err = format!("弹弹play官方接口: {e}");
                }
            }
        }
    }

    // Build the candidate server list: custom first, then public ones.
    let mut servers: Vec<String> = Vec::new();
    if let Some(c) = custom_server {
        if !c.trim().is_empty() {
            servers.push(normalize_base(c));
        }
    }
    for s in PUBLIC_SERVERS {
        servers.push(normalize_base(s));
    }

    for base in &servers {
        let match_url = format!("{base}/api/v2/match");
        let body = serde_json::json!({ "fileName": title, "matchMode": "fileNameOnly" }).to_string();
        let resp = agent
            .post(&match_url)
            .set("Content-Type", "application/json")
            .send_string(&body);
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{base}: {e}");
                log::warn!("danmaku: server {base} match failed: {e}");
                continue;
            }
        };
        let resp_text = match resp.into_string() {
            Ok(t) => t,
            Err(e) => {
                last_err = format!("{base}: match body: {e}");
                continue;
            }
        };
        let matched: Value = match serde_json::from_str(resp_text.trim_start_matches('\u{feff}')) {
            Ok(v) => v,
            Err(e) => {
                last_err = format!("{base}: bad match json: {e}");
                continue;
            }
        };
        let Some((episode_id, anime, episode)) = extract_episode(&matched) else {
            last_err = format!("{base}: no episodeId in match result");
            log::warn!("danmaku: {last_err}");
            continue;
        };

        let comment_url = format!(
            "{base}/api/v2/comment/{}?format=json",
            urlencode(&episode_id)
        );
        let resp = match agent.get(&comment_url).call() {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{base}: comment fetch failed: {e}");
                continue;
            }
        };
        let resp_text = match resp.into_string() {
            Ok(t) => t,
            Err(e) => {
                last_err = format!("{base}: comment body: {e}");
                continue;
            }
        };
        let raw: Value = match serde_json::from_str(resp_text.trim_start_matches('\u{feff}')) {
            Ok(v) => v,
            Err(e) => {
                last_err = format!("{base}: bad comment json: {e}");
                continue;
            }
        };
        let comments = pick_comments(&raw);
        if comments.is_empty() {
            last_err = format!("{base}: no comments returned");
            continue;
        }
        return write_ass(out_dir, &episode_id, &comments, &anime, &episode, base);
    }
    Err(format!("没有找到弹幕（{last_err}）"))
}
