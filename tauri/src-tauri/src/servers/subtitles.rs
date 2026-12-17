//! Sidecar subtitle discovery and encoding normalization.
//!
//! AList exposes subtitles as ordinary files in the same WebDAV directory.
//! mpv does not scan a remote directory for sidecars, so the app lists the
//! folder, picks matching names, downloads them with WebDAV auth and hands a
//! local UTF-8 copy to `sub-add`.

use super::model::MediaItem;

const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "vtt", "sub"];

fn extension(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(stem, extension)| {
            if stem.is_empty() {
                String::new()
            } else {
                extension.to_ascii_lowercase()
            }
        })
        .unwrap_or_default()
}

fn stem(name: &str) -> &str {
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

/// Lower is better. Default priority: Simplified Chinese, Traditional
/// Chinese, English, then anything else, with an unqualified sidecar last.
fn language_priority(suffix: &str) -> u8 {
    let lower = suffix.to_ascii_lowercase().replace('_', "-");
    let token = lower.rsplit('.').next().unwrap_or("");
    match token {
        "zh-hans" | "zh-cn" | "chs" | "sc" | "zh" | "chi" | "zho" | "简体" | "简中" | "中字" => 0,
        "zh-hant" | "zh-tw" | "zh-hk" | "cht" | "tc" | "繁體" | "繁体" | "繁中" => 1,
        "en" | "eng" | "english" | "英文" | "英语" => 2,
        "" => 9,
        _ => 5,
    }
}

/// mpv track language for a sidecar, derived from its suffix.
pub fn language_of(name: &str) -> String {
    let stem = stem(name);
    let Some((_, suffix)) = stem.split_once('.') else {
        return String::new();
    };
    let lower = suffix.to_ascii_lowercase().replace('_', "-");
    match lower.as_str() {
        "zh-hans" | "zh-cn" | "chs" | "sc" | "zh" | "chi" | "zho" | "简体" | "简中" | "中字" => "zh".into(),
        "zh-hant" | "zh-tw" | "zh-hk" | "cht" | "tc" | "繁體" | "繁体" | "繁中" => "zh-TW".into(),
        "en" | "eng" | "english" | "英文" | "英语" => "en".into(),
        _ => String::new(),
    }
}

/// Returns matching sidecars for `video_name`, best language first. A
/// candidate must share the complete video stem and differ only by a
/// `.language`/`.tag` suffix, so `Movie2.srt` never matches `Movie.mkv`.
pub fn candidates(video_name: &str, items: &[MediaItem]) -> Vec<MediaItem> {
    let video_stem = stem(video_name).to_lowercase();
    let mut candidates: Vec<(u8, String, MediaItem)> = items
        .iter()
        .filter(|item| !item.is_directory && SUBTITLE_EXTENSIONS.contains(&extension(&item.name).as_str()))
        .filter_map(|item| {
            let item_stem = stem(&item.name).to_lowercase();
            if item_stem == video_stem {
                return Some((9, item.name.clone(), item.clone()));
            }
            // A suffix that starts with a separator belongs to this episode:
            // "第02集.chs.ass", "第02集 简体.ass", "第02集[1080p].ass". A direct
            // continuation ("Movie2") is a different title.
            if let Some(rest) = item_stem.strip_prefix(&video_stem) {
                if rest.starts_with(['.', ' ', '_', '-', '[', '(']) {
                    let suffix = rest.trim_start_matches(['.', ' ', '_', '-', '[', '(']);
                    if !suffix.is_empty() {
                        return Some((language_priority(suffix), item.name.clone(), item.clone()));
                    }
                }
            }
            // A sidecar named only by the episode number ("02.ass").
            let video_number = video_stem
                .rsplit(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap_or("")
                .to_string();
            if !video_number.is_empty() && item_stem == video_number {
                return Some((4, item.name.clone(), item.clone()));
            }
            None
        })
        .collect();
    candidates.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    candidates.into_iter().map(|(_, _, item)| item).collect()
}

/// Converts a subtitle byte stream to UTF-8. BOMs win, then valid UTF-8 is
/// kept as-is, then chardetng detects GBK/BIG5/UTF-16 and encoding_rs
/// transcodes. Invalid bytes are replaced instead of failing playback.
pub fn decode_to_utf8(bytes: &[u8]) -> Vec<u8> {
    if let Some((encoding, _bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (text, _, _) = encoding.decode(bytes);
        return text.into_owned().into_bytes();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        if !text.contains('\u{fffd}') {
            return bytes.to_vec();
        }
    }
    // chardetng is deliberately conservative on tiny samples and may guess
    // EUC-KR for a two-character Chinese line. Score the common Chinese
    // sidecar encodings as well and keep the most plausible decode.
    fn score(text: &str, had_errors: bool) -> i64 {
        let cjk = text
            .chars()
            .filter(|ch| ('\u{3400}'..='\u{9fff}').contains(ch))
            .count() as i64;
        let replacement = text.chars().filter(|ch| *ch == '\u{fffd}').count() as i64;
        cjk * 3 - replacement * 20 - if had_errors { 10 } else { 0 }
    }
    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(bytes, true);
    let detected = detector.guess(None, true);
    let mut best: Option<(i64, String)> = None;
    // Chinese sidecars are overwhelmingly GBK/BIG5; prefer them on score
    // ties over chardetng's sometimes-odd short-sample guess.
    for encoding in [
        encoding_rs::GBK,
        encoding_rs::BIG5,
        encoding_rs::UTF_16LE,
        encoding_rs::UTF_16BE,
        detected,
    ] {
        let (text, _, had_errors) = encoding.decode(bytes);
        let value = score(&text, had_errors);
        if best.as_ref().is_none_or(|(score_value, _)| value > *score_value) {
            best = Some((value, text.into_owned()));
        }
    }
    best.map(|(_, text)| text.into_bytes()).unwrap_or_else(|| bytes.to_vec())
}

pub fn extension_of(name: &str) -> String {
    extension(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str) -> MediaItem {
        MediaItem {
            id: format!("/dav/{name}"),
            name: name.into(),
            is_directory: false,
            size: 1,
            modified_at: None,
            media_type: None,
        }
    }

    #[test]
    fn matches_only_the_video_stem_and_prefers_simplified_chinese() {
        let items = vec![
            item("Movie.en.srt"),
            item("Movie.zh-Hant.ass"),
            item("Movie.zh-Hans.srt"),
            item("Movie2.srt"),
            item("Movie.srt"),
            item("Movie.mkv"),
        ];
        let names: Vec<String> = candidates("Movie.mkv", &items).into_iter().map(|item| item.name).collect();
        assert_eq!(names, vec!["Movie.zh-Hans.srt", "Movie.zh-Hant.ass", "Movie.en.srt", "Movie.srt"]);
    }

    #[test]
    fn episode_suffixes_and_language_tags_are_ordered() {
        let items = vec![
            item("Show.S01E02.eng.srt"),
            item("Show.S01E02.chs.srt"),
            item("Show.S01E02.cht.srt"),
        ];
        let names: Vec<String> = candidates("Show.S01E02.mkv", &items).into_iter().map(|item| item.name).collect();
        assert_eq!(names, vec!["Show.S01E02.chs.srt", "Show.S01E02.cht.srt", "Show.S01E02.eng.srt"]);
    }

    #[test]
    fn decodes_utf8_gbk_and_utf16() {
        let utf8 = "你好\n".as_bytes();
        assert_eq!(decode_to_utf8(utf8), utf8);
        let (gbk, _, _) = encoding_rs::GBK.encode("你好\n");
        assert_eq!(decode_to_utf8(&gbk), utf8);
        let mut utf16 = Vec::new();
        for unit in "你好\n".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let mut bom = vec![0xff, 0xfe];
        bom.extend_from_slice(&utf16);
        assert_eq!(decode_to_utf8(&bom), utf8);
    }
}
