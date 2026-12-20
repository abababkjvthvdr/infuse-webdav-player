//! Online danmaku (bullet comments) support.
//!
//! Flow: video title/file name -> danmu_api `/api/v2/match` (auto match anime
//! + episode) -> `/api/v2/comment/{id}?format=json` (fetch comments) -> build
//! an ASS subtitle file with scrolling `\move` effects -> hand the path back
//! so the caller can feed it to mpv via `sub-add`.
//!
//! No API key is needed: a list of public danmu_api-compatible servers is
//! tried in order. The user can override with a custom base URL.

use serde_json::Value;

/// Public danmu_api-compatible servers (free, no key). Tried in order.
const PUBLIC_SERVERS: &[&str] = &[
    "https://api.danmu.icu",
    "https://danmu-api.aqua-ovo.com",
    "https://dm.kkk.lol",
];

fn normalize_base(base: &str) -> String {
    let mut b = base.trim().trim_end_matches('/').to_string();
    if !b.starts_with("http://") && !b.starts_with("https://") {
        b = format!("https://{b}");
    }
    b
}

/// Try to reach a server with a lightweight search request.
fn server_alive(agent: &ureq::Agent, base: &str) -> bool {
    let url = format!(
        "{base}/api/v2/search/anime?keyword={}",
        urlencode("test")
    );
    agent.get(&url).timeout(std::time::Duration::from_secs(6)).call().is_ok()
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

/// One fetched danmaku comment.
struct Comment {
    time: f64,
    text: String,
    color: u32,
    mode: i32, // 1 = scroll, 4 = bottom, 5 = top
    size: i32, // 25 = medium, 18 = small
}

fn pick_comments(v: &Value) -> Vec<Comment> {
    // danmu_api may return a bare array, or an object with comments/danmaku.
    let arr: Option<&Vec<Value>> = if let Value::Array(a) = v {
        Some(a)
    } else {
        v.get("comments")
            .or_else(|| v.get("danmaku"))
            .or_else(|| v.get("comments"))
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
        let color = item
            .get("color")
            .and_then(Value::as_u64)
            .unwrap_or(16777215) as u32;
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
    for (i, c) in comments.iter().enumerate() {
        let start = c.time.max(0.0);
        // Duration: scroll across screen; top/bottom fixed for ~4s.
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
            // scroll from right edge to fully off the left edge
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
        let _ = i;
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

/// Fetch danmaku for a video title and write an ASS file into `out_dir`.
pub fn fetch(
    title: &str,
    out_dir: &std::path::Path,
    custom_server: Option<&str>,
) -> Result<DanmakuFile, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(15))
        .build();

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

    let mut last_err = String::new();
    for base in &servers {
        // Ping: /match directly; if it responds we use this server.
        let match_url = format!("{base}/api/v2/match");
        let body = serde_json::json!({ "title": title }).to_string();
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
        // Extract episodeId. Some servers nest it; accept several shapes.
        let episode_id = matched
            .get("episodeId")
            .or_else(|| matched.get("episode_id"))
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string())));
        let Some(episode_id) = episode_id else {
            last_err = format!("{base}: no episodeId in match result");
            log::warn!("danmaku: {last_err}");
            continue;
        };
        let anime = matched
            .get("animeTitle")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let episode = matched
            .get("episodeTitle")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        // Fetch comments.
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

        std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
        let file = out_dir.join(format!("danmaku_{episode_id}.ass"));
        let ass = build_ass(&comments, 640, 360);
        std::fs::write(&file, ass).map_err(|e| e.to_string())?;
        log::info!("danmaku: {} comments from {base} -> {:?}", comments.len(), file);
        return Ok(DanmakuFile {
            path: file,
            count: comments.len(),
            anime,
            episode,
        });
    }
    Err(format!("没有找到弹幕（{last_err}）"))
}
