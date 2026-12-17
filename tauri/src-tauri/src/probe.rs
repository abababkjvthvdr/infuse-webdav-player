//! Technical media information (container, codecs, bitrates, resolution) for
//! the detail sheet.
//!
//! Probing runs a throw-away mpv with `--vo=null --ao=null`, so no second
//! window appears and playback is untouched. Results are cached per URL for
//! the session: opening the same card twice is instant.
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::mpv::controller::MpvPlayer;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaInfo {
    pub container: Option<String>,
    pub video_codec: Option<String>,
    pub video_profile: Option<String>,
    pub video_bitrate: Option<f64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub fps: Option<f64>,
    pub bit_depth: Option<i64>,
    pub hdr: Option<String>,
    pub color: Option<String>,
    pub audio_codec: Option<String>,
    pub audio_profile: Option<String>,
    pub channels: Option<String>,
    pub samplerate: Option<i64>,
    pub audio_bitrate: Option<f64>,
    pub audio_bit_depth: Option<i64>,
    pub subtitle_count: Option<i64>,
    pub subtitle_languages: Vec<String>,
    pub chapter_count: Option<i64>,
    pub duration: Option<f64>,
    pub file_size: Option<f64>,
    pub overall_bitrate: Option<f64>,
}

impl MediaInfo {
    fn is_empty(&self) -> bool {
        self.container.is_none()
            && self.video_codec.is_none()
            && self.audio_codec.is_none()
            && self.width.is_none()
            && self.audio_codec.is_none()
    }
}

fn cache() -> &'static Mutex<HashMap<String, Option<MediaInfo>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<MediaInfo>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn get(player: &MpvPlayer, name: &str) -> Option<Value> {
    let result = player
        .command(&[json!("get_property"), json!(name)], false)
        .ok()?;
    match result.data {
        Value::Null => None,
        value => Some(value),
    }
}

fn text(player: &MpvPlayer, name: &str) -> Option<String> {
    get(player, name)?
        .as_str()
        .map(str::to_owned)
        .filter(|value| !value.is_empty() && value != "unknown")
}

fn number(player: &MpvPlayer, name: &str) -> Option<f64> {
    get(player, name).and_then(|value| value.as_f64())
}

fn integer(player: &MpvPlayer, name: &str) -> Option<i64> {
    get(player, name).and_then(|value| value.as_i64())
}

/// Load `url` in a silent mpv and read the technical properties. Blocking:
/// callers run it on the blocking pool.
pub fn probe(url: &str) -> Option<MediaInfo> {
    if let Some(cached) = cache().lock().get(url) {
        return cached.clone();
    }
    let info = probe_uncached(url);
    cache().lock().insert(url.to_string(), info.clone());
    info
}

fn probe_uncached(url: &str) -> Option<MediaInfo> {
    let player = MpvPlayer::new_probe();
    let loaded = player
        .command(&[json!("loadfile"), json!(url), json!("replace")], true)
        .is_ok();
    if !loaded {
        return None;
    }
    // Wait for the demuxer to publish a duration (or give up): remote WebDAV
    // files can take a moment to open.
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let duration = number(&player, "duration");
        if duration.map(|value| value > 0.0).unwrap_or(false) {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }

    let video = get(&player, "video-params");
    let video_field = |name: &str| -> Option<String> {
        video
            .as_ref()
            .and_then(|value| value.get(name))
            .and_then(|value| value.as_str())
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
    };
    let audio = get(&player, "audio-params");
    let audio_field = |name: &str| -> Option<String> {
        audio
            .as_ref()
            .and_then(|value| value.get(name))
            .and_then(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| value.as_i64().map(|number| number.to_string()))
            })
            .filter(|value| !value.is_empty())
    };

    let pixel_format = video_field("pixelformat").unwrap_or_default();
    let bit_depth = if pixel_format.contains("12") {
        Some(12)
    } else if pixel_format.contains("10") {
        Some(10)
    } else if pixel_format.contains("p") || pixel_format.contains("yuv") || pixel_format.contains("gbr") {
        Some(8)
    } else {
        None
    };
    let gamma = video_field("gamma").unwrap_or_default();
    let primaries = video_field("primaries").unwrap_or_default();
    let hdr = if gamma == "pq" {
        Some("HDR10".to_string())
    } else if gamma == "hlg" {
        Some("HLG".to_string())
    } else if primaries == "bt.2020" {
        Some("BT.2020".to_string())
    } else {
        None
    };
    let color = {
        let matrix = video_field("colormatrix").unwrap_or_default();
        if !primaries.is_empty() && !matrix.is_empty() {
            Some(format!("{primaries} / {matrix}"))
        } else if !primaries.is_empty() {
            Some(primaries)
        } else if !matrix.is_empty() {
            Some(matrix)
        } else {
            None
        }
    };

    let tracks = get(&player, "track-list");
    let (subtitle_count, subtitle_languages) = tracks
        .as_ref()
        .and_then(|value| value.as_array())
        .map(|tracks| {
            let mut count = 0;
            let mut languages: Vec<String> = Vec::new();
            for track in tracks {
                let kind = track.get("type").and_then(|value| value.as_str()).unwrap_or("");
                if kind != "sub" && kind != "secondSub" {
                    continue;
                }
                count += 1;
                if let Some(language) = track.get("lang").and_then(|value| value.as_str()) {
                    if !language.is_empty() && language != "und" && !languages.iter().any(|value| value == language) {
                        languages.push(language.to_string());
                    }
                }
            }
            (Some(count), languages)
        })
        .unwrap_or((None, Vec::new()));
    let chapter_count = get(&player, "chapter-list")
        .as_ref()
        .and_then(|value| value.as_array())
        .map(|chapters| chapters.len() as i64);

    let duration = number(&player, "duration");
    let file_size = number(&player, "file-size");
    let overall_bitrate = match (file_size, duration) {
        (Some(size), Some(seconds)) if seconds > 0.0 => Some(size * 8.0 / seconds / 1000.0),
        _ => None,
    };

    let info = MediaInfo {
        container: text(&player, "file-format"),
        video_codec: text(&player, "video-format").or_else(|| text(&player, "video-codec")),
        video_profile: video_field("pixelformat"),
        video_bitrate: number(&player, "video-bitrate"),
        width: integer(&player, "width"),
        height: integer(&player, "height"),
        fps: number(&player, "container-fps").or_else(|| number(&player, "estimated-vf-fps")),
        bit_depth,
        hdr,
        color,
        audio_codec: text(&player, "audio-codec-name"),
        audio_profile: audio_field("format"),
        channels: text(&player, "audio-channels").or_else(|| audio_field("channel-layout")),
        samplerate: integer(&player, "audio-samplerate"),
        audio_bitrate: number(&player, "audio-bitrate"),
        audio_bit_depth: audio_field("format").and_then(|format| {
            if format.contains("flt") {
                Some(32)
            } else if format.starts_with("s16") {
                Some(16)
            } else if format.starts_with("s32") {
                Some(32)
            } else {
                None
            }
        }),
        subtitle_count,
        subtitle_languages,
        chapter_count,
        duration,
        file_size,
        overall_bitrate,
    };
    let _ = player.shutdown();

    if info.is_empty() {
        None
    } else {
        Some(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_info_is_rejected() {
        assert!(MediaInfo::default().is_empty());
        let info = MediaInfo {
            container: Some("Matroska".into()),
            ..Default::default()
        };
        assert!(!info.is_empty());
    }
}