use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
#[cfg(target_os = "windows")]
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(target_os = "windows")]
use windows::core::{w, PCWSTR};
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
#[cfg(target_os = "windows")]
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_RETRY_AFTER, WINHTTP_QUERY_STATUS_CODE,
};
#[cfg(target_os = "windows")]
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LyricLine {
    pub time_secs: f64,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LyricStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    NotFound,
}

#[derive(Debug, Clone, Default)]
pub struct TrackLyrics {
    pub track_key: String,
    pub status: LyricStatus,
    pub lines: Vec<LyricLine>,
    /// Fallback track duration from LRCLIB when a player (like Apple Music Windows) reports `EndTime = 0`.
    pub duration_secs: Option<f64>,
}

/// Base audio-to-lyric timing offset (0.0s aligns directly with the OS media playback clock).
pub const BASE_LYRIC_DELAY_SECS: f64 = 0.0;

impl TrackLyrics {
    /// Returns `(line_index, text)` for the lyric active at `pos_secs`, plus the timestamp
    /// of the next upcoming lyric line (for 0%-CPU kernel sleeping between sentences!).
    /// `user_offset_secs` shifts timing (+ delays lyrics when they feel too fast, - advances them).
    pub fn line_at(
        &self,
        pos_secs: f64,
        user_offset_secs: f64,
    ) -> (Option<(usize, &str)>, Option<f64>) {
        if self.lines.is_empty() {
            return (None, None);
        }
        let audio_delay = BASE_LYRIC_DELAY_SECS + user_offset_secs;
        let t = (pos_secs - audio_delay).max(0.0);
        let idx = self.lines.partition_point(|l| l.time_secs <= t);
        let cur = if idx > 0 {
            let i = idx - 1;
            let txt = self.lines[i].text.as_str();
            if txt.is_empty() {
                None
            } else {
                Some((i, txt))
            }
        } else {
            None
        };
        let next_t = self
            .lines
            .get(idx)
            .map(|l| (l.time_secs + audio_delay).max(0.0));
        (cur, next_t)
    }
}

#[derive(Debug, Clone)]
enum LyricsMsg {
    Fetch {
        track_key: String,
        cache_key: String,
        title: String,
        artist: String,
        album: String,
        duration_secs: f64,
        source_hint: String,
        video_id: Option<String>,
    },
    Clear,
}

pub struct LyricsController {
    pub latest: Arc<Mutex<TrackLyrics>>,
    tx: Sender<LyricsMsg>,
    last_requested_key: String,
}

fn is_valid_yt_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl LyricsController {
    pub fn request(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        duration_secs: f64,
        source_hint: &str,
        video_id: Option<&str>,
    ) {
        let t = title.trim();
        if t.is_empty() {
            self.clear();
            return;
        }
        let a = artist.trim();
        let track_key = format!("{t}|{a}");
        let dur_bucket = if duration_secs >= 15.0 {
            (duration_secs / 4.0).round() as u32
        } else {
            0
        };
        let vid_clean = video_id.map(str::trim).filter(|v| is_valid_yt_video_id(v));
        let cache_key = format!("{track_key}|{dur_bucket}|{}", vid_clean.unwrap_or(""));
        if cache_key == self.last_requested_key {
            return;
        }
        self.last_requested_key = cache_key.clone();
        let _ = self.tx.send(LyricsMsg::Fetch {
            track_key,
            cache_key,
            title: t.to_string(),
            artist: a.to_string(),
            album: album.trim().to_string(),
            duration_secs,
            source_hint: source_hint.trim().to_string(),
            video_id: vid_clean.map(str::to_string),
        });
    }

    pub fn clear(&mut self) {
        if !self.last_requested_key.is_empty() {
            self.last_requested_key.clear();
            let _ = self.tx.send(LyricsMsg::Clear);
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrcLibRecord {
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
}

#[cfg(target_os = "windows")]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            b' ' => out.push_str("%20"),
            _ => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{:02X}", b);
            }
        }
    }
    out
}

/// Converts fullwidth ASCII characters (`！..～`, ideographic space) to halfwidth equivalents
/// without requiring external Unicode normalization crates.
pub(crate) fn fold_fullwidth(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{3000}' => ' ',
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            _ => c,
        })
        .collect()
}

pub(crate) fn norm_words(s: &str) -> String {
    fold_fullwidth(s)
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Strips invisible zero-width / BOM characters that break exact title/artist matching
/// (preserves ZWJ/ZWNJ needed for emoji sequences and Indic/Persian scripts).
fn strip_invisible_chars(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(*c, '\u{200B}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}'))
        .collect()
}

/// True when a pipe-separated YouTube title segment is purely a video/release noise tag
/// (e.g. `"OFFICIAL PERFORMANCE"`, `"Official Music Video"`, `"MV Lyrics"`, `"4K"`).
fn is_video_tag_segment(seg: &str) -> bool {
    let low = fold_fullwidth(seg).to_lowercase();
    let words: Vec<&str> = low
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return true;
    }
    const TAG_WORDS: &[&str] = &[
        "official",
        "officiel",
        "music",
        "video",
        "videoclip",
        "mv",
        "m",
        "v",
        "audio",
        "lyric",
        "lyrics",
        "lyrical",
        "performance",
        "live",
        "stage",
        "visualizer",
        "visualiser",
        "vietsub",
        "engsub",
        "karaoke",
        "hd",
        "4k",
        "hq",
        "full",
        "song",
        "prod",
        "teaser",
        "trailer",
        "ost",
    ];
    words.iter().all(|w| TAG_WORDS.contains(w))
}

/// True when a YouTube title segment looks like the artist credit (e.g. `"TRÚC NHÂN ft. RHYMASTIC"`
/// when channel/artist is `"Trúc Nhân"`).
fn segment_is_artist_credit(seg: &str, artist_norm: &str) -> bool {
    if artist_norm.is_empty() {
        return false;
    }
    let seg_norm = norm_words(seg);
    if seg_norm.is_empty() {
        return false;
    }
    if seg_norm == artist_norm {
        return true;
    }
    if let Some(rest) = seg_norm.strip_prefix(artist_norm) {
        let rest_t = rest.trim_start();
        if rest_t.starts_with("ft ")
            || rest_t.starts_with("feat ")
            || rest_t.starts_with("featuring ")
            || rest_t.starts_with("x ")
            || rest_t.starts_with("and ")
        {
            return true;
        }
    }
    false
}

/// Strips noisy suffixes from Spotify/YouTube titles & extracts clean `(title, primary_artist)`
/// for high hit-rate matching on LRCLIB and NetEase.
pub fn clean_track_query(raw_title: &str, raw_artist: &str) -> (String, String) {
    let mut title = strip_invisible_chars(raw_title).trim().to_string();
    let mut artist = strip_invisible_chars(raw_artist).trim().to_string();

    // Clean artist early so pipe-segment disambiguation knows the primary artist name!
    // Strip Apple Music "Artist — Album" / "Artist – Album" suffix
    for dash in [" \u{2014} ", " \u{2013} "] {
        if let Some((first, _)) = artist.split_once(dash) {
            let f = first.trim();
            if !f.is_empty() {
                artist = f.to_string();
                break;
            }
        }
    }
    // Strip channel/performance suffixes after '|' or '//' in artist
    for sep in [" | ", " // ", " || "] {
        if let Some((first, _)) = artist.split_once(sep) {
            let f = first.trim();
            if !f.is_empty() {
                artist = f.to_string();
            }
        }
    }
    artist = artist
        .trim_end_matches(" - Topic")
        .trim_end_matches("VEVO")
        .trim_end_matches(" Official")
        .trim()
        .to_string();
    if let Some(pos) = artist.find([',', ';']) {
        let first = artist[..pos].trim();
        if !first.is_empty() {
            artist = first.to_string();
        }
    }
    for sep in [" feat. ", " ft. ", " & ", " x ", " X "] {
        if let Some(pos) = artist.find(sep) {
            let first = artist[..pos].trim();
            if first.len() >= 2 {
                artist = first.to_string();
                break;
            }
        }
    }

    // Handle YouTube "Artist - Title" format when artist is missing or generic channel
    let artist_generic = artist.is_empty()
        || artist.eq_ignore_ascii_case("YouTube Browser Tab")
        || artist.eq_ignore_ascii_case("YouTube");
    if artist_generic {
        if let Some((left, right)) = title.split_once(" - ") {
            let l = left.trim();
            let r = right.trim();
            if !l.is_empty() && !r.is_empty() {
                artist = l.to_string();
                title = r.to_string();
            }
        }
    }

    // Smart pipe/slash splitting: handles BOTH:
    //   "NGƯỜI NHƯ ANH | MAI TIẾN DŨNG | OFFICIAL MV"          -> "NGƯỜI NHƯ ANH"
    //   "TRÚC NHÂN ft. RHYMASTIC | VỀ ĐI EM | OFFICIAL PERFORMANCE" -> "VỀ ĐI EM"
    let artist_norm_early = norm_words(&artist);
    for sep in [" | ", " // ", " || "] {
        if title.contains(sep) {
            let meaningful: Vec<&str> = title
                .split(sep)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !is_video_tag_segment(s))
                .collect();
            if meaningful.len() >= 2 && segment_is_artist_credit(meaningful[0], &artist_norm_early) {
                title = meaningful[1].to_string();
            } else if let Some(first) = meaningful.first() {
                title = (*first).to_string();
            }
            break;
        }
    }

    // Remove bracketed/parenthesized video tags like (Official Music Video), [MV], (Lyrics), (Audio)
    title = strip_noise_brackets(&title);
    title = strip_trailing_video_tags(&title);

    // Strip " - Remastered 2009", " - Radio Edit", " - Single Version", " - Live" suffixes
    // while preserving dashes that belong to the song title itself.
    const DASH_SUFFIX_NOISE: &[&str] = &[
        "remaster",
        "remastered",
        "radio edit",
        "single version",
        "album version",
        "live",
        "mono",
        "stereo",
        "rerecorded",
        "re-recorded",
    ];
    let title_low = title.to_ascii_lowercase();
    for (idx, _) in title_low.match_indices(" - ") {
        if idx < 2 {
            continue;
        }
        let tail = &title_low[idx + 3..];
        let is_noise_tail = DASH_SUFFIX_NOISE.iter().any(|p| tail.contains(p))
            || (tail
                .split_whitespace()
                .next()
                .is_some_and(|w| w.len() == 4 && w.bytes().all(|b| b.is_ascii_digit()))
                && tail.contains("version"));
        if is_noise_tail {
            title.truncate(idx);
            title = title.trim().to_string();
            break;
        }
    }

    // Strip "ft." / "feat." / "featuring" trailing credits from title if present
    let lower = title.to_ascii_lowercase();
    for sep in [
        " featuring ",
        " feat. ",
        " ft. ",
        " feat ",
        " (feat.",
        " (ft.",
    ] {
        if let Some(pos) = lower.find(sep) {
            if pos >= 2 {
                title = title[..pos].trim().to_string();
                break;
            }
        }
    }

    // If a YouTube/browser title leads with "Artist - Song" and the leading side matches
    // the artist, strip it upfront so `/api/get` hits on the very first request!
    if !artist.is_empty() {
        let artist_norm = norm_words(&artist);
        if !artist_norm.is_empty() {
            for sep in [" - ", " \u{2013} ", " \u{2014} "] {
                if let Some((lead, rest)) = title.split_once(sep) {
                    let rest_t = rest.trim();
                    if !rest_t.is_empty() && norm_words(lead) == artist_norm {
                        title = rest_t.to_string();
                        break;
                    }
                }
            }
        }
    }

    (title.trim().to_string(), artist.trim().to_string())
}

fn strip_noise_brackets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let open = chars[i];
        let close = match open {
            '(' => Some(')'),
            '[' => Some(']'),
            '【' => Some('】'),
            '（' => Some('）'),
            '［' => Some('］'),
            _ => None,
        };
        if let Some(close_ch) = close {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == close_ch) {
                let inner: String = chars[i + 1..i + 1 + end_rel].iter().collect();
                let low = fold_fullwidth(&inner).to_ascii_lowercase();
                let is_noise = low.contains("official")
                    || low.contains("officiel")
                    || low.contains("video")
                    || low.contains("videoclip")
                    || low.contains("lyric")
                    || low.contains("lyrical")
                    || low.contains("audio")
                    || low.contains("mv")
                    || low.contains("m/v")
                    || low.contains("visualizer")
                    || low.contains("visualiser")
                    || low.contains("remaster")
                    || low.contains("feat.")
                    || low.contains("ft.")
                    || low.contains("prod")
                    || low.contains("vietsub")
                    || low.contains("karaoke")
                    || low.contains("full song")
                    || low.contains("hd")
                    || low.contains("4k");
                if is_noise {
                    i += end_rel + 2;
                    continue;
                }
            }
        }
        out.push(open);
        i += 1;
    }
    // Collapse double spaces cleanly
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_trailing_video_tags(input: &str) -> String {
    let mut s = input.trim().to_string();
    loop {
        let low = s.to_ascii_lowercase();
        let mut stripped = false;
        for tag in [
            " official music video",
            " official lyric video",
            " official mv lyrics",
            " official video",
            " official audio",
            " official visualizer",
            " official visualiser",
            " official mv",
            " music video",
            " lyric video",
            " lyrics video",
            " with lyrics",
            " mv lyrics",
            " full song",
            " vietsub",
            " lyrics",
            " official",
            " mv",
        ] {
            if low.ends_with(tag) && s.len() > tag.len() + 1 {
                s.truncate(s.len() - tag.len());
                s = s.trim_end_matches([' ', '-', '|', '/']).trim().to_string();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    s
}

/// Splits a YouTube-style `"Part A - Part B"` title into clean `(left, right)` halves.
pub fn split_youtube_title_pair(clean_title: &str) -> Option<(String, String)> {
    for sep in [" - ", " \u{2013} ", " \u{2014} "] {
        if let Some((l, r)) = clean_title.split_once(sep) {
            let left = strip_trailing_video_tags(&strip_noise_brackets(l.trim()));
            let right = strip_trailing_video_tags(&strip_noise_brackets(r.trim()));
            if left.chars().count() >= 2 && right.chars().count() >= 2 {
                return Some((left, right));
            }
        }
    }
    None
}

/// Verifies that an LRCLIB record's `track_name` actually matches `expected_title`
/// (NEVER matches against `artist_name` so a search for one song can never return a different
/// song by the same artist!).
fn track_title_matches(record_title: &str, expected_title: &str, record_artist: &str) -> bool {
    // Strip a leading "Artist | " or "Artist - " prefix from LRCLIB track titles like "Trúc Nhân | Không Ra Gì"
    let mut cleaned_rec = record_title.trim();
    let rec_artist_norm = norm_words(record_artist);
    if !rec_artist_norm.is_empty() {
        for sep in [" | ", " - ", " \u{2013} ", " \u{2014} "] {
            if let Some((lead, rest)) = cleaned_rec.split_once(sep) {
                if norm_words(lead) == rec_artist_norm && !rest.trim().is_empty() {
                    cleaned_rec = rest.trim();
                    break;
                }
            }
        }
    }

    let rt = norm_words(cleaned_rec);
    let et = norm_words(expected_title);
    if rt.is_empty() || et.is_empty() {
        return false;
    }
    if rt == et {
        return true;
    }
    // Substring match only when the shorter side is reasonably specific (>= 4 chars)
    if rt.chars().count() >= 4 && et.chars().count() >= 4 && (rt.contains(&et) || et.contains(&rt)) {
        return true;
    }
    let rec_words: Vec<&str> = rt.split_whitespace().collect();
    let exp_words: Vec<&str> = et.split_whitespace().collect();
    if rec_words.is_empty() || exp_words.is_empty() {
        return false;
    }
    let matched = exp_words.iter().filter(|w| rec_words.contains(w)).count();
    let rev_matched = rec_words.iter().filter(|w| exp_words.contains(w)).count();
    // Require strong mutual overlap (>= 60% of both sides) so unrelated songs never false-match!
    matched * 5 >= exp_words.len() * 3 && rev_matched * 5 >= rec_words.len() * 3
}

// ------------------------------------------------------------------- Credit & Notice Filtering
// Strips songwriter/production credit lines and instrumental notices so only real sung lyrics show.

const WRITER_TAGS: &[&str] = &[
    "词",
    "詞",
    "作词",
    "作詞",
    "曲",
    "作曲",
    "词曲",
    "詞曲",
    "作词作曲",
    "作詞作曲",
    "writtenby",
    "lyricsby",
    "composedby",
    "lyricist",
    "composer",
];
const CREDIT_TAGS: &[&str] = &[
    "编曲",
    "編曲",
    "和声",
    "和聲",
    "混音",
    "吉他",
    "制作人",
    "製作人",
    "演唱",
    "原唱",
    "翻唱",
    "后期",
    "後期",
    "和音",
    "录音",
    "錄音",
    "策划",
    "策劃",
    "伴奏",
    "美工",
    "海报",
    "海報",
    "旁白",
    "producedby",
    "arrangedby",
    "mixing",
    "mastering",
    "vocal",
    "vocals",
    "guitar",
    "bass",
    "drums",
    "producer",
    "arranger",
];
const CREDIT_SUFFIXES: &[char] = &['词', '詞', '曲', '声', '聲', '音'];

fn split_label(t: &str) -> Option<(&str, &str)> {
    let i = t.find([':', '：'])?;
    let sep = t[i..].chars().next()?.len_utf8();
    let (name, rest) = (&t[..i], t[i + sep..].trim_start());
    (!name.is_empty() && !rest.is_empty()).then_some((name, rest))
}

fn is_credit_tag(t: &str) -> bool {
    WRITER_TAGS.contains(&t)
        || CREDIT_TAGS.contains(&t)
        || (t.chars().count() <= 4 && t.ends_with(CREDIT_SUFFIXES))
}

fn is_credit_label(t: &str) -> bool {
    let n: String = t.to_lowercase().split_whitespace().collect();
    if WRITER_TAGS.contains(&n.as_str()) || CREDIT_TAGS.contains(&n.as_str()) {
        return true;
    }
    let no_latin: String = n.chars().filter(|c| !c.is_ascii_lowercase()).collect();
    let pieces: Vec<&str> = no_latin
        .split(['/', '&', '、', ',', '，', '・', '·'])
        .filter(|s| !s.is_empty())
        .collect();
    !pieces.is_empty() && pieces.iter().all(|p| is_credit_tag(p))
}

/// True for non-lyric credit lines (`"作词 : ..."`, `"Written by: ..."`, NetEase copyright notices).
fn is_credit_or_notice_line(t: &str) -> bool {
    let trimmed = t.trim();
    if trimmed.contains("纯音乐，请欣赏") || trimmed.contains("純音樂，請欣賞") {
        return true;
    }
    split_label(trimmed).is_some_and(|(name, _)| name.contains("版权") || is_credit_label(name))
}

// ------------------------------------------------------------------- LRC & Enhanced LRC Parser

/// Removes inline Enhanced LRC word timestamps (`<mm:ss.xx>` or `<h:mm:ss.xx>`) and optional
/// trailing `[bg: ...]` tags, returning `(clean_text, last_word_timestamp_secs)`.
fn strip_enhanced_lrc_tags(raw: &str) -> (String, Option<f64>) {
    // Strip trailing `[bg: ...]` background vocal markup if present
    let main = match raw.rfind("[bg:") {
        Some(i) if raw[i..].trim_end().ends_with(']') => raw[..i].trim_end(),
        _ => raw,
    };

    let mut out = String::with_capacity(main.len());
    let mut last_word_ts: Option<f64> = None;
    let mut i = 0;
    while let Some(rel_open) = main[i..].find('<') {
        let open = i + rel_open;
        out.push_str(&main[i..open]);
        if let Some(rel_close) = main[open + 1..].find('>') {
            let inner = &main[open + 1..open + 1 + rel_close];
            if let Some(ts) = parse_lrc_timestamp(inner) {
                last_word_ts = Some(match last_word_ts {
                    Some(prev) => prev.max(ts),
                    None => ts,
                });
                i = open + 1 + rel_close + 1;
                continue;
            }
        }
        out.push('<');
        i = open + 1;
    }
    out.push_str(&main[i..]);
    (out.split_whitespace().collect::<Vec<_>>().join(" "), last_word_ts)
}

/// Inserts empty instrumental-break clear markers (`text: ""`) after sung lines with a known
/// end timestamp when followed by a >5s silence.
const INSTRUMENTAL_GAP_SECS: f64 = 5.0;

fn insert_instrumental_breaks(
    mut timed_lines: Vec<(f64, Option<f64>, String)>,
    song_secs: Option<f64>,
) -> Vec<LyricLine> {
    let mut out = Vec::with_capacity(timed_lines.len() + 4);
    let n = timed_lines.len();
    for i in 0..n {
        let start = timed_lines[i].0;
        let end_opt = timed_lines[i].1;
        let text = std::mem::take(&mut timed_lines[i].2);
        let is_empty = text.is_empty();
        out.push(LyricLine {
            time_secs: start,
            text,
        });
        if is_empty {
            continue;
        }
        if let Some(end) = end_opt {
            if end > start {
                let next_start = timed_lines.get(i + 1).map(|(s, _, _)| *s);
                let next_is_empty = timed_lines.get(i + 1).is_some_and(|(_, _, t)| t.is_empty());
                if let Some(ns) = next_start {
                    if !next_is_empty && ns - end > INSTRUMENTAL_GAP_SECS {
                        out.push(LyricLine {
                            time_secs: end,
                            text: String::new(),
                        });
                    }
                } else if let Some(dur) = song_secs {
                    if dur - end > INSTRUMENTAL_GAP_SECS && i + 1 == n {
                        out.push(LyricLine {
                            time_secs: end,
                            text: String::new(),
                        });
                    }
                }
            }
        }
    }
    out
}

/// Parses standard & enhanced LRC synced lyrics (`[mm:ss.xx]Text`, `[h:mm:ss.xx]`, `<mm:ss.xx>`)
/// into sorted `LyricLine`s, filtering out credit/notice lines and cleaning inline word stamps.
#[cfg(test)]
pub fn parse_lrc(lrc: &str) -> Vec<LyricLine> {
    parse_lrc_with_duration(lrc, None)
}

/// Splits a single raw LRC line into separate segments whenever a valid `[mm:ss.xx]` (or
/// `[h:mm:ss.xx]`) timestamp appears AFTER lyric text on the same line (handles broken LRCLIB
/// uploads missing `\n` newlines), while preserving leading multi-timestamp chorus lines like
/// `[00:12.00][01:45.00] Chorus text`.
fn split_inline_lrc_segments(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut seg_start = 0usize;
    let mut has_text_in_seg = false;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(rel_close) = line[i + 1..].find(']') {
                let close = i + 1 + rel_close;
                if parse_lrc_timestamp(&line[i + 1..close]).is_some() {
                    if has_text_in_seg && i > seg_start {
                        out.push(line[seg_start..i].trim());
                        seg_start = i;
                        has_text_in_seg = false;
                    }
                    i = close + 1;
                    continue;
                }
            }
        }
        if !bytes[i].is_ascii_whitespace() {
            has_text_in_seg = true;
        }
        i += 1;
    }
    let tail = line[seg_start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

pub fn parse_lrc_with_duration(lrc: &str, song_secs: Option<f64>) -> Vec<LyricLine> {
    let mut entries: Vec<(f64, Option<f64>, String)> = Vec::new();
    let mut offset_secs: f64 = 0.0;

    for raw_line in lrc.lines() {
        let trimmed_raw = raw_line.trim();
        if trimmed_raw.is_empty() || trimmed_raw.starts_with('{') {
            // Skip blank lines and NetEase JSON credit headers (`{"t":0,"c":[...]}`)
            continue;
        }
        for line in split_inline_lrc_segments(trimmed_raw) {
            // Check [offset:±ms]
            if let Some(rest) = line.strip_prefix("[offset:") {
                if let Some(end) = rest.find(']') {
                    if let Ok(ms) = rest[..end].trim().parse::<f64>() {
                        offset_secs = ms / 1000.0;
                    }
                }
                continue;
            }

            let mut timestamps = Vec::new();
            let mut cursor = line;
            while cursor.starts_with('[') {
                let Some(close_idx) = cursor.find(']') else {
                    break;
                };
                let tag = &cursor[1..close_idx];
                if let Some(ts) = parse_lrc_timestamp(tag) {
                    timestamps.push(ts);
                    cursor = &cursor[close_idx + 1..];
                } else {
                    // Non-timestamp metadata tag like [ar:...], [ti:...] -> skip segment
                    timestamps.clear();
                    break;
                }
            }

            if timestamps.is_empty() {
                continue;
            }

            let (cleaned, last_word_ts) = strip_enhanced_lrc_tags(cursor.trim());
            if !cleaned.is_empty() && is_credit_or_notice_line(&cleaned) {
                continue;
            }
            // Treat pure-symbol / music-note placeholders (e.g. "[00:00.00] ♪", "♫", "...", "---")
            // as empty instrumental markers so the pill shows the full song title instead of a bare "♪"!
            let text = if cleaned.chars().any(|c| c.is_alphanumeric()) {
                cleaned
            } else {
                String::new()
            };
            let ts_len = timestamps.len();
            let multi = ts_len > 1;
            let mut text_opt = Some(text);
            for (ti, ts) in timestamps.into_iter().enumerate() {
                if entries.len() >= 2000 {
                    break;
                }
                let start = (ts - offset_secs).max(0.0);
                // If Enhanced LRC provided word end timestamps on a single-stamp line, keep a slight
                // tail (+0.6s) as the sung line's approximate end for instrumental gap clearing.
                let end_opt = if !multi {
                    last_word_ts.map(|w| (w - offset_secs + 0.6).max(start))
                } else {
                    None
                };
                let line_text = if ti + 1 == ts_len {
                    text_opt.take().unwrap_or_default()
                } else {
                    text_opt.as_ref().cloned().unwrap_or_default()
                };
                entries.push((start, end_opt, line_text));
            }
        }
    }

    if !entries.iter().any(|(_, _, t)| !t.is_empty()) {
        return Vec::new();
    }
    entries.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    insert_instrumental_breaks(entries, song_secs)
}

fn parse_lrc_timestamp(tag: &str) -> Option<f64> {
    let trimmed = tag.trim();
    let mut parts = trimmed.split(':');
    let first = parts.next()?.trim();
    let second = parts.next()?.trim();
    if let Some(third) = parts.next() {
        if parts.next().is_some() {
            return None;
        }
        let hours: f64 = first.parse().ok()?;
        let mins: f64 = second.parse().ok()?;
        let secs: f64 = third.trim().parse().ok()?;
        if hours < 0.0 || !(0.0..60.0).contains(&mins) || !(0.0..60.0).contains(&secs) {
            return None;
        }
        return Some(hours * 3600.0 + mins * 60.0 + secs);
    }
    let mins: f64 = first.parse().ok()?;
    let secs: f64 = second.parse().ok()?;
    if mins < 0.0 || !(0.0..60.0).contains(&secs) {
        return None;
    }
    Some(mins * 60.0 + secs)
}

// ------------------------------------------------------------------- Speed-Edit Auto-Retiming
// Automatically finds the original track's synced lyrics on LRCLIB and scales timestamps
// proportionally when playing Slowed / Sped Up / Nightcore edits.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeedEdit {
    Slowed,
    SpedUp,
}

impl SpeedEdit {
    fn from_marker(marker: &str) -> Option<Self> {
        let norm = lrclib_norm(&marker.replace('-', " "));
        let base = norm
            .split_once('+')
            .filter(|(_, rest)| rest.trim() == "reverb")
            .map_or(norm.as_str(), |(speed, _)| speed);
        match base.trim() {
            "slowed down" | "slowed" | "super slowed" | "daycore" => Some(Self::Slowed),
            "sped up" | "speed up" | "nightcore" => Some(Self::SpedUp),
            _ => None,
        }
    }

    pub fn ratio(self, current_dur: f64, original_dur: f64) -> Option<f64> {
        if current_dur <= 0.0 || original_dur <= 0.0 {
            return None;
        }
        let ratio = current_dur / original_dur;
        let range = match self {
            Self::Slowed => 1.02..=2.0,
            Self::SpedUp => 0.5..=0.98,
        };
        range.contains(&ratio).then_some(ratio)
    }
}

fn lrclib_norm(name: &str) -> String {
    fold_fullwidth(name)
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Detects speed-edit markers in brackets or at either end of a dashed title and returns
/// `(original_title, SpeedEdit)`.
pub fn extract_speed_edit_original(title: &str) -> Option<(String, SpeedEdit)> {
    const BRACKETS: &[(char, char)] = &[
        ('(', ')'),
        ('[', ']'),
        ('{', '}'),
        ('<', '>'),
        ('（', '）'),
        ('［', '］'),
        ('｛', '｝'),
        ('＜', '＞'),
        ('【', '】'),
        ('「', '」'),
        ('『', '』'),
    ];
    for (i, c) in title.char_indices() {
        if let Some((_, close)) = BRACKETS.iter().find(|(open, _)| *open == c) {
            if let Some((marker, after)) = title[i + c.len_utf8()..].split_once(*close) {
                if let Some(edit) = SpeedEdit::from_marker(marker) {
                    let original = [title[..i].trim(), after.trim()]
                        .into_iter()
                        .filter(|t| !t.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !original.is_empty() {
                        return Some((original, edit));
                    }
                }
            }
        }
    }
    for (i, dash) in title.match_indices(['-', '\u{2013}', '\u{2014}']) {
        let lead = title[..i].trim();
        let tail = title[i + dash.len()..].trim();
        if lead.is_empty() || tail.is_empty() {
            continue;
        }
        if let Some(edit) = SpeedEdit::from_marker(lead) {
            return Some((tail.to_owned(), edit));
        }
        if let Some(edit) = SpeedEdit::from_marker(tail) {
            return Some((lead.to_owned(), edit));
        }
    }
    None
}

fn select_retimed_original(
    records: &[LrcLibRecord],
    orig_title: &str,
    artist: &str,
    edit: SpeedEdit,
    current_dur: f64,
) -> Option<Vec<LyricLine>> {
    let target_title = lrclib_norm(orig_title);
    let target_artist = lrclib_norm(artist);
    let candidates: Vec<(f64, Vec<LyricLine>)> = records
        .iter()
        .filter_map(|r| {
            if r.instrumental {
                return None;
            }
            let rt = lrclib_norm(r.track_name.as_deref()?);
            let ra = lrclib_norm(r.artist_name.as_deref()?);
            if rt != target_title || ra != target_artist {
                return None;
            }
            let orig_dur = r.duration.filter(|&d| d >= 15.0)?;
            let lrc = r.synced_lyrics.as_deref()?;
            let lines = parse_lrc_with_duration(lrc, Some(orig_dur));
            (!lines.is_empty()).then_some((orig_dur, lines))
        })
        .collect();

    if candidates.is_empty() {
        return None;
    }

    // Consensus duration clustering: pick the duration cluster (within ±1.0s) with the
    // most matching uploads so stray alternate edits don't skew the speed ratio!
    let near = |a: f64, b: f64| (a - b).abs() <= 1.0;
    let (centre, _) = candidates.iter().rev().max_by_key(|(len, _)| {
        candidates.iter().filter(|(d, _)| near(*len, *d)).count()
    })?;
    let centre = *centre;
    let (orig_dur, mut lines) = candidates
        .into_iter()
        .find(|(len, _)| near(centre, *len))?;
    let ratio = edit.ratio(current_dur, orig_dur)?;
    for line in &mut lines {
        line.time_secs = (line.time_secs * ratio).max(0.0);
    }
    Some(lines)
}

// ------------------------------------------------------------------- NetEase Cloud Music Fallback
// High-precision fallback for C-pop, J-pop, K-pop, V-pop, and anime OSTs via native WinHTTP.

fn netease_norm(name: &str) -> String {
    let n: String = fold_fullwidth(name)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    n.replace("sloweddown", "slowed")
        .replace("speedup", "spedup")
}

fn netease_names(v: &Value) -> Vec<String> {
    let other = ["alia", "alias", "tns", "transNames"]
        .into_iter()
        .filter_map(|k| v[k].as_array())
        .flatten()
        .filter_map(Value::as_str);
    v["name"]
        .as_str()
        .into_iter()
        .chain(other)
        .map(netease_norm)
        .filter(|n| !n.is_empty())
        .collect()
}

fn is_latin_script(s: &str) -> bool {
    s.chars().filter(|c| c.is_alphabetic()).all(|c| {
        c.is_ascii() || matches!(c, '\u{C0}'..='\u{24F}' | '\u{1E00}'..='\u{1EFF}')
    })
}

/// Extracts the base non-Latin title before its English translation suffix
/// (e.g. `"孤勇者 - Warrior of the Darkness"` -> `Some("孤勇者")`) while preserving version tags.
pub fn netease_base_title(title: &str) -> Option<String> {
    const VERSION_WORDS: &[&str] = &[
        "live",
        "remix",
        "mix",
        "edit",
        "slowed",
        "sped",
        "speed",
        "nightcore",
        "daycore",
        "reverb",
        "acoustic",
        "instrumental",
        "inst",
        "version",
        "ver",
        "cover",
        "demo",
        "karaoke",
        "remaster",
        "remastered",
    ];
    let t = fold_fullwidth(title);
    let t = t.trim_end();
    let (base, extra) = match t.rfind(['(', '[']) {
        Some(open) if t.ends_with([')', ']']) => t.split_at(open),
        _ => [" - ", " \u{2013} ", " \u{2014} "]
            .into_iter()
            .find_map(|dash| t.rsplit_once(dash))
            .filter(|(_, extra)| {
                extra.chars().any(char::is_alphabetic) && is_latin_script(extra)
            })?,
    };
    let extra_low = extra.to_lowercase();
    let is_version = extra_low
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| VERSION_WORDS.contains(&w))
        || ["版", "现场", "現場", "伴奏", "翻唱"]
            .iter()
            .any(|w| extra_low.contains(w));
    let base = (!is_version
        && base.chars().any(char::is_alphabetic)
        && !is_latin_script(base))
    .then(|| base.trim_end().to_owned())?;
    Some(netease_base_title(&base).unwrap_or(base))
}

fn netease_matches(hits: &Value, title: &str, artist: &str, duration_ms: u64) -> Vec<u64> {
    struct Hit<'a> {
        shortened: bool,
        aliased: bool,
        delta: u64,
        id: u64,
        length: u64,
        name: String,
        first: &'a str,
        credits: Vec<String>,
    }

    let titles: Vec<String> = std::iter::once(title.to_owned())
        .chain(netease_base_title(title))
        .map(|t| netease_norm(&t))
        .filter(|t| !t.is_empty())
        .collect();
    let (artist_latin, artist_norm) = (is_latin_script(artist), netease_norm(artist));
    if titles.is_empty() || artist_norm.is_empty() {
        return Vec::new();
    }

    let mut all = Vec::new();
    let mut named = Vec::new();
    let mut by_length = Vec::new();
    for song in hits.as_array().into_iter().flatten() {
        let Some(id) = song["id"].as_u64() else {
            continue;
        };
        let Some(length) = song["dt"]
            .as_u64()
            .or_else(|| song["duration"].as_u64())
        else {
            continue;
        };
        let delta = length.abs_diff(duration_ms);
        let artists = song["ar"]
            .as_array()
            .or_else(|| song["artists"].as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let names = netease_names(song);
        if delta > 4000 || !names.iter().any(|n| titles.contains(n)) {
            continue;
        }
        let first = artists
            .first()
            .and_then(|a| a["name"].as_str())
            .unwrap_or_default();
        let mut credits: Vec<String> = artists
            .iter()
            .map(|a| netease_norm(a["name"].as_str().unwrap_or_default()))
            .collect();
        credits.sort();
        let shortened = !names.contains(&titles[0]);
        let name = netease_norm(song["name"].as_str().unwrap_or_default());
        let hit = Hit {
            shortened,
            aliased: !titles.contains(&name),
            delta,
            id,
            length,
            name,
            first,
            credits,
        };
        if artists
            .iter()
            .any(|a| netease_names(a).contains(&artist_norm))
        {
            named.push(all.len());
        } else if !first.is_empty() && delta <= 1000 && is_latin_script(first) != artist_latin {
            by_length.push(all.len());
        }
        all.push(hit);
    }

    let picks = if !named.is_empty()
        || by_length
            .windows(2)
            .any(|w| all[w[0]].first != all[w[1]].first)
    {
        named
    } else {
        by_length
    };
    let Some(best) = picks
        .iter()
        .map(|&i| &all[i])
        .min_by_key(|h| (h.shortened, h.aliased, h.delta, h.id))
    else {
        return Vec::new();
    };
    let mut same: Vec<&Hit> = all
        .iter()
        .filter(|h| {
            h.name == best.name
                && h.credits == best.credits
                && h.length.abs_diff(best.length) <= 1000
        })
        .collect();
    same.sort_by_key(|h| (h.id != best.id, h.delta, h.id));
    same.iter().map(|h| h.id).collect()
}

fn yrc_ms(s: &str) -> Option<i32> {
    s.trim()
        .parse()
        .ok()
        .filter(|ms| (0..=86_400_000).contains(ms))
}

fn yrc_stamp(s: &str) -> Option<(i32, i32, &str)> {
    let (inner, after) = s.strip_prefix('(')?.split_once(')')?;
    let mut n = inner.split(',');
    let start = n.next().and_then(yrc_ms)?;
    let dur = n.next().and_then(yrc_ms)?;
    let flag = n.next()?;
    if n.next().is_some() {
        return None;
    }
    flag.trim().parse::<i32>().ok()?;
    Some((start, dur, after))
}

/// Parses NetEase word-timed `yrc` (`[start,dur](start,dur,0)word...`) into clean synced lines
/// with accurate instrumental gap markers (>5s silence clears the last sung line!).
pub fn parse_yrc(text: &str, song_secs: Option<f64>) -> Vec<LyricLine> {
    let mut entries: Vec<(f64, Option<f64>, String)> = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        let Some((head, mut rest)) = trimmed.strip_prefix('[').and_then(|r| r.split_once(']'))
        else {
            continue;
        };
        let Some((Some(start_ms), Some(dur_ms))) = head
            .split_once(',')
            .map(|(s, d)| (yrc_ms(s), yrc_ms(d)))
        else {
            continue;
        };
        let mut line_text = String::new();
        while let Some(c) = rest.chars().next() {
            if let Some((_, _, after)) = yrc_stamp(rest) {
                rest = after;
            } else {
                line_text.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
        let cleaned = line_text.trim().to_string();
        if cleaned.is_empty() || is_credit_or_notice_line(&cleaned) {
            continue;
        }
        let start = start_ms as f64 / 1000.0;
        let end = if dur_ms > 0 {
            Some((start_ms + dur_ms) as f64 / 1000.0)
        } else {
            None
        };
        entries.push((start, end, cleaned));
        if entries.len() >= 2000 {
            break;
        }
    }
    if entries.is_empty() {
        return Vec::new();
    }
    entries.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    insert_instrumental_breaks(entries, song_secs)
}

fn extract_netease_lyrics(value: &Value, song_secs: f64) -> Vec<LyricLine> {
    if let Some(yrc) = value["yrc"]["lyric"].as_str() {
        let parsed = parse_yrc(yrc, Some(song_secs));
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if let Some(lrc) = value["lrc"]["lyric"].as_str() {
        let parsed = parse_lrc_with_duration(lrc, Some(song_secs));
        // Reject untimed NetEase responses where every sung line shares timestamp 0
        let sung_times: Vec<f64> = parsed
            .iter()
            .filter(|l| !l.text.is_empty())
            .map(|l| l.time_secs)
            .collect();
        let has_timing = sung_times.windows(2).any(|w| (w[0] - w[1]).abs() > 0.01)
            || (sung_times.len() == 1 && sung_times[0] > 0.0);
        if has_timing {
            return parsed;
        }
    }
    Vec::new()
}

// ------------------------------------------------------------------- Persistent Disk Cache
// Atomic writes, separate found/not-found TTLs, and LRU cap eviction by mtime (~2-4 KB per song JSON).

const DISK_CACHE_VERSION: u32 = 9;
const DISK_CACHE_TTL_FOUND_SECS: u64 = 14 * 24 * 3600;
const DISK_CACHE_TTL_NONE_SECS: u64 = 3 * 24 * 3600;
const DISK_CACHE_MAX_BYTES: u64 = 5 * 1024 * 1024; // 5 MB cap (~1500+ songs!)
const DISK_CACHE_SWEEP_EVERY: u32 = 25;

#[derive(Serialize, Deserialize)]
struct DiskCacheEntry {
    version: u32,
    saved_secs: u64,
    track_key: String,
    duration_secs: Option<f64>,
    lines: Vec<LyricLine>,
}

struct LyricsDiskCache {
    dir: PathBuf,
    ttl_found: u64,
    ttl_none: u64,
    writes: u32,
    write_seq: u64,
}

fn fnv1a_64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl LyricsDiskCache {
    fn default_dir() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            let base = std::env::var("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("."));
            base.join("DynamicRust").join("lyrics_cache")
        }
        #[cfg(target_os = "macos")]
        {
            let base = std::env::var("HOME")
                .map(|h| PathBuf::from(h).join("Library").join("Caches"))
                .unwrap_or_else(|_| PathBuf::from("/tmp"));
            base.join("Rustamic").join("lyrics_cache")
        }
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        {
            let base = std::env::var("XDG_CACHE_HOME")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var("HOME")
                        .ok()
                        .map(|h| PathBuf::from(h).join(".cache"))
                })
                .unwrap_or_else(|| PathBuf::from("/tmp"));
            base.join("rustamic").join("lyrics_cache")
        }
    }

    fn new(dir: PathBuf, ttl_found: u64, ttl_none: u64) -> Self {
        Self {
            dir,
            ttl_found,
            ttl_none,
            writes: 0,
            write_seq: 0,
        }
    }

    fn path_for(&self, track_key: &str) -> PathBuf {
        self.dir.join(format!("{:016x}.json", fnv1a_64(track_key)))
    }

    /// Stale-while-outage fallback: returns previously found (non-empty) lyrics even if past TTL
    /// when upstream requests fail transiently (never returns a stale negative/empty result!).
    fn load_stale_found(&self, track_key: &str) -> Option<(Vec<LyricLine>, Option<f64>)> {
        let path = self.path_for(track_key);
        let bytes = std::fs::read(&path).ok()?;
        if bytes.len() > 256 * 1024 {
            return None;
        }
        let entry = serde_json::from_slice::<DiskCacheEntry>(&bytes).ok()?;
        if entry.version == DISK_CACHE_VERSION
            && entry.track_key == track_key
            && !entry.lines.is_empty()
        {
            Some((entry.lines, entry.duration_secs))
        } else {
            None
        }
    }

    fn load(&self, track_key: &str, now: u64) -> Option<(Vec<LyricLine>, Option<f64>)> {
        let path = self.path_for(track_key);
        let bytes = std::fs::read(&path).ok()?;
        if bytes.len() > 256 * 1024 {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let entry = match serde_json::from_slice::<DiskCacheEntry>(&bytes) {
            Ok(e) if e.version == DISK_CACHE_VERSION && e.track_key == track_key => e,
            _ => {
                let _ = std::fs::remove_file(&path);
                return None;
            }
        };
        let ttl = if entry.lines.is_empty() {
            self.ttl_none
        } else {
            self.ttl_found
        };
        if now.saturating_sub(entry.saved_secs) >= ttl {
            if entry.lines.is_empty() {
                let _ = std::fs::remove_file(&path);
            }
            // Keep expired found entries on disk until overwritten or LRU-swept so
            // `load_stale_found` can serve them if upstream is temporarily unreachable.
            return None;
        }
        // Touch modified time for LRU eviction order
        if let Ok(f) = std::fs::File::options().write(true).open(&path) {
            let _ = f.set_modified(SystemTime::now());
        }
        Some((entry.lines, entry.duration_secs))
    }

    fn store(&mut self, track_key: &str, lines: &[LyricLine], duration_secs: Option<f64>, now: u64) {
        let path = self.path_for(track_key);
        let entry = DiskCacheEntry {
            version: DISK_CACHE_VERSION,
            saved_secs: now,
            track_key: track_key.to_owned(),
            duration_secs,
            lines: lines.to_vec(),
        };
        let Ok(bytes) = serde_json::to_vec(&entry) else {
            return;
        };
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        self.write_seq = self.write_seq.wrapping_add(1);
        let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), self.write_seq));
        if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&path);
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        self.writes = self.writes.wrapping_add(1);
        if self.writes.is_multiple_of(DISK_CACHE_SWEEP_EVERY) {
            self.sweep_to(now, DISK_CACHE_MAX_BYTES);
        }
    }

    fn sweep_to(&self, now: u64, cap_bytes: u64) {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut kept = Vec::new();
        for e in rd.flatten() {
            let path = e.path();
            let Ok(meta) = e.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !name.ends_with(".json") {
                if name.ends_with(".tmp") {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let mtime_secs = mtime.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            let fast_fresh = mtime_secs <= now
                && now.saturating_sub(mtime_secs) < self.ttl_none.min(self.ttl_found)
                && meta.len() > 2;
            if !fast_fresh {
                let remove_file = std::fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<DiskCacheEntry>(&b).ok())
                    .is_none_or(|en| {
                        en.version != DISK_CACHE_VERSION
                            || (en.lines.is_empty()
                                && now.saturating_sub(en.saved_secs) >= self.ttl_none)
                    });
                if remove_file {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
            }
            kept.push((mtime, meta.len(), path));
        }
        let mut total: u64 = kept.iter().map(|k| k.1).sum();
        if total <= cap_bytes {
            return;
        }
        kept.sort_by_key(|k| k.0);
        for (_, len, path) in kept {
            if total <= cap_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}

// ------------------------------------------------------------------- Pooled WinHTTP Client
// Reuses one WinHTTP session + per-host HTTPS keep-alive connections across fallback queries
// (eliminates redundant TCP/TLS handshakes while keeping ZERO third-party HTTP/TLS crates!).

#[cfg(target_os = "windows")]
pub(crate) struct WinHttpClient {
    session: *mut c_void,
    conns: HashMap<&'static str, *mut c_void>,
}

#[cfg(target_os = "windows")]
impl WinHttpClient {
    pub(crate) fn new() -> Self {
        let session = unsafe {
            let s = WinHttpOpen(
                w!("Rustamic/1.1.0 (https://github.com/AndrewQng/DynamicRust)"),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            );
            if !s.is_null() {
                let _ = WinHttpSetTimeouts(s, 3000, 3000, 3000, 4000);
            }
            s
        };
        Self {
            session,
            conns: HashMap::with_capacity(2),
        }
    }

    fn conn_for(&mut self, host: &'static str) -> Option<*mut c_void> {
        if self.session.is_null() {
            return None;
        }
        if let Some(&c) = self.conns.get(host) {
            if !c.is_null() {
                return Some(c);
            }
        }
        let wide_host = to_wide(host);
        let conn = unsafe { WinHttpConnect(self.session, PCWSTR(wide_host.as_ptr()), 443, 0) };
        if conn.is_null() {
            return None;
        }
        self.conns.insert(host, conn);
        Some(conn)
    }

    fn drop_conn(&mut self, host: &'static str) {
        if let Some(conn) = self.conns.remove(host) {
            unsafe {
                let _ = WinHttpCloseHandle(conn);
            }
        }
    }

    /// Performs a pooled native Win32 WinHTTP HTTPS GET with bounded retry on `429` (`Retry-After`)
    /// and `502..=504` transient upstream overloads.
    /// Returns `Ok((status_code, body))` on a clean HTTP response, or `Err(())` on network/timeout failure.
    pub(crate) fn get(
        &mut self,
        host: &'static str,
        path_and_query: &str,
        extra_headers: &str,
    ) -> Result<(u32, String), ()> {
        self.request_method(host, "GET", path_and_query, extra_headers, &[], 512 * 1024)
    }

    pub(crate) fn post(
        &mut self,
        host: &'static str,
        path_and_query: &str,
        extra_headers: &str,
        body: &[u8],
    ) -> Result<(u32, String), ()> {
        self.request_method(host, "POST", path_and_query, extra_headers, body, 1536 * 1024)
    }

    #[allow(dead_code)]
    pub(crate) fn put(
        &mut self,
        host: &'static str,
        path_and_query: &str,
        extra_headers: &str,
        body: &[u8],
    ) -> Result<(u32, String), ()> {
        self.request_method(host, "PUT", path_and_query, extra_headers, body, 256 * 1024)
    }

    fn request_method(
        &mut self,
        host: &'static str,
        method: &'static str,
        path_and_query: &str,
        extra_headers: &str,
        req_body: &[u8],
        max_body_bytes: usize,
    ) -> Result<(u32, String), ()> {
        // Retry once with a fresh connection handle on stale socket, and up to 2 short waits on 429/502-504
        for attempt in 0..3 {
            let Some(conn) = self.conn_for(host) else {
                return Err(());
            };
            match Self::send_on_conn(
                conn,
                method,
                path_and_query,
                extra_headers,
                req_body,
                max_body_bytes,
            ) {
                Ok((status, body, retry_after_secs)) => {
                    let retryable = status == 429 || matches!(status, 502..=504);
                    if retryable && attempt < 2 {
                        let wait_secs = retry_after_secs.unwrap_or(1);
                        if wait_secs <= 3 {
                            std::thread::sleep(std::time::Duration::from_secs(wait_secs.max(1)));
                            continue;
                        }
                    }
                    return Ok((status, body));
                }
                Err(()) => {
                    self.drop_conn(host);
                    if attempt >= 1 {
                        return Err(());
                    }
                }
            }
        }
        Err(())
    }

    fn send_on_conn(
        conn: *mut c_void,
        method: &'static str,
        path_and_query: &str,
        extra_headers: &str,
        req_body: &[u8],
        max_body_bytes: usize,
    ) -> Result<(u32, String, Option<u64>), ()> {
        unsafe {
            let wide_path = to_wide(path_and_query);
            let method_w = match method {
                "POST" => w!("POST"),
                "PUT" => w!("PUT"),
                _ => w!("GET"),
            };
            let req = WinHttpOpenRequest(
                conn,
                method_w,
                PCWSTR(wide_path.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            );
            if req.is_null() {
                return Err(());
            }

            let headers_wide: Vec<u16> = extra_headers.encode_utf16().collect();
            let headers_opt = if headers_wide.is_empty() {
                None
            } else {
                Some(headers_wide.as_slice())
            };
            let (opt_ptr, opt_len) = if req_body.is_empty() {
                (None, 0u32)
            } else {
                (Some(req_body.as_ptr() as *const c_void), req_body.len() as u32)
            };
            let sent = WinHttpSendRequest(req, headers_opt, opt_ptr, opt_len, opt_len, 0).is_ok()
                && WinHttpReceiveResponse(req, std::ptr::null_mut()).is_ok();
            if !sent {
                let _ = WinHttpCloseHandle(req);
                return Err(());
            }

            let mut status_code: u32 = 0;
            let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
            let _ = WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status_code as *mut u32 as *mut _),
                &mut status_len,
                std::ptr::null_mut(),
            );

            let retry_after_secs = if status_code == 429 || matches!(status_code, 502..=504) {
                let mut ra: u32 = 0;
                let mut ra_len: u32 = std::mem::size_of::<u32>() as u32;
                WinHttpQueryHeaders(
                    req,
                    WINHTTP_QUERY_RETRY_AFTER | WINHTTP_QUERY_FLAG_NUMBER,
                    PCWSTR::null(),
                    Some(&mut ra as *mut u32 as *mut _),
                    &mut ra_len,
                    std::ptr::null_mut(),
                )
                .ok()
                .map(|()| u64::from(ra))
            } else {
                None
            };

            let mut body: Vec<u8> = Vec::with_capacity(4096);
            let mut buf = [0u8; 16 * 1024];
            while body.len() < max_body_bytes {
                let mut avail: u32 = 0;
                if WinHttpQueryDataAvailable(req, &mut avail).is_err() || avail == 0 {
                    break;
                }
                let remaining = max_body_bytes - body.len();
                let chunk_len = (avail as usize).min(buf.len()).min(remaining);
                if chunk_len == 0 {
                    break;
                }
                let mut read: u32 = 0;
                if WinHttpReadData(req, buf.as_mut_ptr() as *mut _, chunk_len as u32, &mut read)
                    .is_err()
                    || read == 0
                {
                    break;
                }
                body.extend_from_slice(&buf[..read as usize]);
            }

            let _ = WinHttpCloseHandle(req);
            let text = match String::from_utf8(body) {
                Ok(s) => s,
                Err(e) => {
                    let valid_up_to = e.utf8_error().valid_up_to();
                    let incomplete_tail = e.utf8_error().error_len().is_none();
                    let mut raw = e.into_bytes();
                    if incomplete_tail && raw.len().saturating_sub(valid_up_to) <= 3 {
                        raw.truncate(valid_up_to);
                        String::from_utf8(raw).map_err(|_| ())?
                    } else {
                        String::from_utf8_lossy(&raw).into_owned()
                    }
                }
            };
            Ok((status_code, text, retry_after_secs))
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WinHttpClient {
    fn drop(&mut self) {
        unsafe {
            for (_, conn) in self.conns.drain() {
                if !conn.is_null() {
                    let _ = WinHttpCloseHandle(conn);
                }
            }
            if !self.session.is_null() {
                let _ = WinHttpCloseHandle(self.session);
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) struct WinHttpClient;

#[cfg(not(target_os = "windows"))]
impl WinHttpClient {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) fn get(
        &mut self,
        host: &'static str,
        path_and_query: &str,
        extra_headers: &str,
    ) -> Result<(u32, String), ()> {
        self.request_method(host, "GET", path_and_query, extra_headers, &[])
    }

    pub(crate) fn post(
        &mut self,
        host: &'static str,
        path_and_query: &str,
        extra_headers: &str,
        body: &[u8],
    ) -> Result<(u32, String), ()> {
        self.request_method(host, "POST", path_and_query, extra_headers, body)
    }

    #[allow(dead_code)]
    pub(crate) fn put(
        &mut self,
        host: &'static str,
        path_and_query: &str,
        extra_headers: &str,
        body: &[u8],
    ) -> Result<(u32, String), ()> {
        self.request_method(host, "PUT", path_and_query, extra_headers, body)
    }

    fn request_method(
        &mut self,
        host: &'static str,
        method: &'static str,
        path_and_query: &str,
        extra_headers: &str,
        req_body: &[u8],
    ) -> Result<(u32, String), ()> {
        let url = format!("https://{host}{path_and_query}");
        for attempt in 0..3 {
            let mut cmd = std::process::Command::new("curl");
            cmd.args([
                "-sS",
                "--compressed",
                "--connect-timeout",
                "3",
                "--max-time",
                "5",
                "--max-filesize",
                "786432",
                "-A",
                "Rustamic/1.5 (https://github.com/AndrewQng/DynamicRust)",
                "-w",
                "\n%{http_code}",
            ]);
            if method != "GET" {
                cmd.arg("-X").arg(method);
                if let Ok(body_str) = std::str::from_utf8(req_body) {
                    cmd.arg("--data-raw").arg(body_str);
                }
            }
            for line in extra_headers.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    cmd.arg("-H").arg(trimmed);
                }
            }
            cmd.arg(&url);
            let output = match cmd.output() {
                Ok(out) if out.status.success() => out,
                _ => {
                    if attempt >= 1 {
                        return Err(());
                    }
                    continue;
                }
            };
            let raw = String::from_utf8_lossy(&output.stdout);
            let Some((body, code_str)) = raw.rsplit_once('\n') else {
                return Err(());
            };
            let status: u32 = code_str.trim().parse().unwrap_or(0);
            let retryable = status == 429 || matches!(status, 502..=504);
            if retryable && attempt < 2 {
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
            return Ok((status, body.to_string()));
        }
        Err(())
    }
}

fn clean_album_query(raw_album: &str) -> String {
    let mut alb = raw_album.trim().to_string();
    for suffix in [
        " - Single",
        " - EP",
        " (Single)",
        " (EP)",
        " (Apple Digital Master)",
        " (Deluxe Edition)",
        " (Deluxe)",
    ] {
        if let Some(stripped) = alb.strip_suffix(suffix) {
            alb = stripped.trim().to_string();
        }
    }
    alb
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

struct FetchOutcome {
    lines: Vec<LyricLine>,
    duration_secs: Option<f64>,
    /// True only when every queried upstream answered cleanly (200/404), so transient network
    /// errors are NEVER cached as "NotFound" on disk!
    clean: bool,
}

// ------------------------------------------------------------------- MV Intro / Non-Music Offset Sync
// Pure-Rust FIPS 180-4 SHA-256 (0 extra crates) + privacy-preserving k-anonymity SponsorBlock
// lookup so Official MVs with non-music intros or mid-song skits automatically align with studio LRC.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OfftopicSegment {
    pub start: f64,
    pub end: f64,
    pub video_duration: f64,
}

/// Computes the raw 32-byte SHA-256 digest of `bytes` using zero external crates (FIPS 180-4).
pub(crate) fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (bytes.len() as u64) * 8;
    let mut msg = Vec::with_capacity((bytes.len() + 9).div_ceil(64) * 64);
    msg.extend_from_slice(bytes);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, b) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*b);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Computes the first 4 lowercase hex characters of SHA-256(input) using zero external crates.
pub fn sha256_prefix_hex4(input: &str) -> String {
    let digest = sha256_bytes(input.as_bytes());
    format!("{:02x}{:02x}", digest[0], digest[1])
}

fn title_looks_like_mv(raw_title: &str) -> bool {
    let low = fold_fullwidth(raw_title).to_lowercase();
    if low.contains("official mv")
        || low.contains("official music video")
        || low.contains("music video")
        || low.contains("official video")
        || low.contains("official lyric")
        || low.contains("lyric video")
        || low.contains("videoclip")
        || low.contains("m/v")
    {
        return true;
    }
    low.split(|c: char| !c.is_alphanumeric())
        .any(|w| w == "mv")
}

fn parse_mmss_duration(s: &str) -> Option<f64> {
    let trimmed = s.trim();
    let mut parts = trimmed.split(':');
    let p1: u64 = parts.next()?.parse().ok()?;
    let p2: u64 = parts.next()?.parse().ok()?;
    if let Some(p3_s) = parts.next() {
        if parts.next().is_some() {
            return None;
        }
        let p3: u64 = p3_s.parse().ok()?;
        if p2 >= 60 || p3 >= 60 {
            return None;
        }
        return Some((p1 * 3600 + p2 * 60 + p3) as f64);
    }
    if p2 >= 60 {
        return None;
    }
    Some((p1 * 60 + p2) as f64)
}

fn collect_ytm_video_candidates(val: &Value, depth: u8, out: &mut Vec<(String, String, f64)>) {
    if depth > 16 || out.len() >= 24 {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(item) = map.get("musicResponsiveListItemRenderer") {
                if let Some(cols) = item.get("flexColumns").and_then(Value::as_array) {
                    let first_run = cols
                        .first()
                        .and_then(|c| c.pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs/0"));
                    let vid = first_run
                        .and_then(|r| r.pointer("/navigationEndpoint/watchEndpoint/videoId"))
                        .and_then(Value::as_str);
                    let title = first_run
                        .and_then(|r| r.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let dur = cols
                        .get(1)
                        .and_then(|c| c.pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs"))
                        .and_then(Value::as_array)
                        .and_then(|runs| {
                            runs.iter()
                                .rev()
                                .filter_map(|r| r.get("text").and_then(Value::as_str))
                                .find_map(parse_mmss_duration)
                        });
                    if let (Some(v), Some(d)) = (vid, dur) {
                        if is_valid_yt_video_id(v) {
                            out.push((v.to_string(), title.to_string(), d));
                        }
                    }
                }
            }
            if let Some(card) = map.get("musicCardShelfRenderer") {
                let vid = card
                    .pointer("/title/runs/0/navigationEndpoint/watchEndpoint/videoId")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        card.pointer("/onTap/watchEndpoint/videoId")
                            .and_then(Value::as_str)
                    });
                let title = card
                    .pointer("/title/runs/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let dur = card
                    .pointer("/subtitle/runs")
                    .and_then(Value::as_array)
                    .and_then(|runs| {
                        runs.iter()
                            .rev()
                            .filter_map(|r| r.get("text").and_then(Value::as_str))
                            .find_map(parse_mmss_duration)
                    });
                if let (Some(v), Some(d)) = (vid, dur) {
                    if is_valid_yt_video_id(v) {
                        out.push((v.to_string(), title.to_string(), d));
                    }
                }
            }
            for child in map.values() {
                collect_ytm_video_candidates(child, depth + 1, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_ytm_video_candidates(child, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn collect_yt_web_video_candidates(val: &Value, out: &mut Vec<(String, String, f64)>) {
    fn push_video_renderer(v: &Value, out: &mut Vec<(String, String, f64)>) {
        if out.len() >= 24 {
            return;
        }
        let Some(vid) = v.get("videoId").and_then(Value::as_str) else {
            return;
        };
        if !is_valid_yt_video_id(vid) {
            return;
        }
        let dur = v
            .pointer("/lengthText/simpleText")
            .and_then(Value::as_str)
            .and_then(parse_mmss_duration);
        let Some(d) = dur else {
            return;
        };
        let title = if let Some(runs) = v.pointer("/title/runs").and_then(Value::as_array) {
            let mut s = String::new();
            for r in runs {
                if let Some(t) = r.get("text").and_then(Value::as_str) {
                    s.push_str(t);
                }
            }
            s
        } else {
            v.pointer("/title/simpleText")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        if !title.is_empty() {
            out.push((vid.to_string(), title, d));
        }
    }

    if let Some(sections) = val
        .pointer("/contents/twoColumnSearchResultsRenderer/primaryContents/sectionListRenderer/contents")
        .and_then(Value::as_array)
    {
        for sec in sections {
            if let Some(items) = sec
                .pointer("/itemSectionRenderer/contents")
                .and_then(Value::as_array)
            {
                for item in items {
                    if let Some(vr) = item.get("videoRenderer") {
                        push_video_renderer(vr, out);
                    } else if let Some(shelf_items) = item
                        .pointer("/shelfRenderer/content/verticalListRenderer/items")
                        .and_then(Value::as_array)
                    {
                        for si in shelf_items {
                            if let Some(vr) = si.get("videoRenderer") {
                                push_video_renderer(vr, out);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn candidate_derivative_penalty(item_title: &str, raw_title: &str) -> f64 {
    let it = item_title.to_lowercase();
    let rt = raw_title.to_lowercase();
    const DERIVATIVE_TAGS: &[&str] = &[
        "karaoke",
        "instrumental",
        "beat",
        "cover",
        "remix",
        "slowed",
        "sped up",
        "nightcore",
        "1 hour",
        "1 giờ",
    ];
    if DERIVATIVE_TAGS
        .iter()
        .any(|tag| it.contains(tag) && !rt.contains(tag))
    {
        3.0
    } else {
        0.0
    }
}

fn pick_best_yt_video_candidate(
    cands: &[(String, String, f64)],
    raw_title: &str,
    clean_title: &str,
    clean_artist: &str,
    duration_secs: f64,
) -> Option<String> {
    let mut best: Option<(&str, f64)> = None;
    for (vid, item_title, item_dur) in cands {
        let diff = (*item_dur - duration_secs).abs();
        if diff > 4.0 {
            continue;
        }
        let title_ok = track_title_matches(item_title, clean_title, clean_artist)
            || track_title_matches(item_title, raw_title, clean_artist);
        if !title_ok {
            continue;
        }
        let score = diff + candidate_derivative_penalty(item_title, raw_title);
        if best.is_none_or(|b| score < b.1) {
            best = Some((vid.as_str(), score));
        }
    }
    best.map(|(vid, _)| vid.to_string())
}

/// Resolves the exact 11-char YouTube video ID for a background YouTube / YouTube Music MV tab
/// by matching title + duration against public YouTube search (0 auth/cookies).
fn resolve_youtube_video_id(
    http: &mut WinHttpClient,
    raw_title: &str,
    clean_title: &str,
    clean_artist: &str,
    duration_secs: f64,
) -> Option<String> {
    if duration_secs < 45.0 {
        return None;
    }
    let headers = "Content-Type: application/json; charset=utf-8\r\nAccept: application/json\r\n";

    let search_yt_web = |http: &mut WinHttpClient, q: &str| -> Option<String> {
        let q_trim = q.trim();
        if q_trim.is_empty() {
            return None;
        }
        let payload = serde_json::json!({
            "context": {
                "client": {
                    "clientName": "WEB",
                    "clientVersion": "2.20241120.01.00",
                    "hl": "en"
                }
            },
            "query": q_trim
        });
        let body_bytes = serde_json::to_vec(&payload).ok()?;
        let Ok((200, body)) = http.post(
            "www.youtube.com",
            "/youtubei/v1/search?prettyPrint=false",
            headers,
            &body_bytes,
        )
        else {
            return None;
        };
        let val = serde_json::from_str::<Value>(&body).ok()?;
        let mut cands = Vec::new();
        collect_yt_web_video_candidates(&val, &mut cands);
        pick_best_yt_video_candidate(&cands, raw_title, clean_title, clean_artist, duration_secs)
    };

    let search_ytm = |http: &mut WinHttpClient, q: &str| -> Option<String> {
        let q_trim = q.trim();
        if q_trim.is_empty() {
            return None;
        }
        let payload = serde_json::json!({
            "context": {
                "client": {
                    "clientName": "WEB_REMIX",
                    "clientVersion": "1.20241120.01.00",
                    "hl": "en"
                }
            },
            "query": q_trim,
            "params": "EgWKAQIQAWoKEAkQBRAKEAMQBA%3D%3D"
        });
        let body_bytes = serde_json::to_vec(&payload).ok()?;
        let Ok((200, body)) = http.post(
            "music.youtube.com",
            "/youtubei/v1/search?prettyPrint=false",
            headers,
            &body_bytes,
        )
        else {
            return None;
        };
        let val = serde_json::from_str::<Value>(&body).ok()?;
        let mut cands = Vec::new();
        collect_ytm_video_candidates(&val, 0, &mut cands);
        pick_best_yt_video_candidate(&cands, raw_title, clean_title, clean_artist, duration_secs)
    };

    // Primary: YouTube Web search with clean "{title} {artist}" reliably ranks Official MVs,
    // Official Lyric Videos, and Official Audio cuts side-by-side (unlike YTM's filtered Videos
    // shelf which frequently omits the Official MV in favor of covers).
    let primary_q = format!("{clean_title} {clean_artist}");
    if let Some(vid) = search_yt_web(http, &primary_q) {
        return Some(vid);
    }
    let raw_q = format!("{} {}", truncate_chars(raw_title, 100), clean_artist);
    if raw_q.trim() != primary_q.trim() {
        if let Some(vid) = search_yt_web(http, &raw_q) {
            return Some(vid);
        }
    }
    search_ytm(http, &primary_q)
}

#[derive(Debug, Deserialize)]
struct SbVideo {
    #[serde(rename = "videoID")]
    video_id: String,
    #[serde(default)]
    segments: Vec<SbSegment>,
}

#[derive(Debug, Deserialize)]
struct SbSegment {
    segment: [f64; 2],
    #[serde(rename = "actionType", default)]
    action_type: String,
    #[serde(rename = "videoDuration", default)]
    video_duration: f64,
}

/// Privacy-preserving SponsorBlock k-anonymity query (sends only the 4-hex SHA-256 prefix of `video_id`).
fn fetch_sponsorblock_segments(
    http: &mut WinHttpClient,
    video_id: &str,
    duration_secs: f64,
) -> Vec<OfftopicSegment> {
    if !is_valid_yt_video_id(video_id) {
        return Vec::new();
    }
    let prefix = sha256_prefix_hex4(video_id);
    let path = format!(
        "/api/skipSegments/{prefix}?categories=%5B%22music_offtopic%22%2C%22intro%22%5D&actionType=skip"
    );
    let Ok((200, body)) = http.get("sponsor.ajay.app", &path, "Accept: application/json\r\n") else {
        return Vec::new();
    };
    let Ok(videos) = serde_json::from_str::<Vec<SbVideo>>(&body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for v in videos {
        if v.video_id != video_id {
            continue;
        }
        for s in v.segments {
            if s.action_type != "skip" || s.segment[1] <= s.segment[0] + 0.5 {
                continue;
            }
            let fits_dur = s.video_duration <= 0.0
                || duration_secs <= 0.0
                || (s.video_duration - duration_secs).abs() <= 4.0;
            if fits_dur {
                out.push(OfftopicSegment {
                    start: s.segment[0].max(0.0),
                    end: s.segment[1],
                    video_duration: s.video_duration,
                });
            }
        }
    }
    out
}

/// Aligns studio-timed synced lyrics to a Music Video timeline using SponsorBlock non-music
/// intro / mid-song skit segments, with strict mathematical guards against double-shifting
/// lyrics that were already MV-timed OR over-shifting when a contributor marks the song's
/// own musical instrumental intro (already included inside `matched_dur`).
pub fn apply_sponsorblock_mv_shift(
    lines: &mut Vec<LyricLine>,
    segments: &[OfftopicSegment],
    duration_secs: f64,
    matched_dur: Option<f64>,
) -> bool {
    if lines.is_empty() || segments.is_empty() || duration_secs < 45.0 {
        return false;
    }

    // Sort and merge overlapping skip segments
    let mut sorted: Vec<(f64, f64)> = segments
        .iter()
        .filter(|s| s.end > s.start + 0.5 && s.start < duration_secs)
        .map(|s| (s.start.max(0.0), s.end.min(duration_secs)))
        .collect();
    if sorted.is_empty() {
        return false;
    }
    sorted.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(sorted.len());
    for (s, e) in sorted {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 + 0.3 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    // Separate any trailing non-music outro segment so we know the real end of the song audio
    let mut music_end = duration_secs;
    if let Some(&(s, e)) = merged.last() {
        if e >= duration_secs - 3.0 && s >= duration_secs * 0.65 {
            music_end = s;
            merged.pop();
        }
    }

    // Keep only non-outro intro / mid-song non-music segments
    let mut interior: Vec<(f64, f64)> = merged
        .into_iter()
        .filter(|&(s, e)| s < music_end - 2.0 && e - s >= 1.5)
        .collect();
    if interior.is_empty() {
        return false;
    }
    let mut total_skip: f64 = interior.iter().map(|&(s, e)| e - s).sum();
    if !(1.5..=120.0).contains(&total_skip) {
        return false;
    }

    // Duration-delta clamp: when a SponsorBlock intro segment (`[0, seg_end]`) skips all the way
    // through the song's normal musical instrumental intro to the first vocal (common on Live
    // Sessions / Acoustic videos), `total_skip` exceeds `music_end - matched_dur`. Clamp the
    // leading intro to the true extra non-music duration so lyrics are never shifted 10-20s late!
    //
    // Exception: some community uploaders submit *unshifted* studio LRC timestamps tagged with the
    // YouTube MV's longer duration (`extra_dur < 1.5`, e.g. 302s Lyric Video with 8.3s non-music
    // intro whose LRC ends at 282.8s). When `total_skip <= 18s` and the LRC's final timestamp has
    // >= `total_skip + 4s` of trailing slack before `music_end`, allow the SponsorBlock shift
    // while still refusing double-shifts on genuinely MV-timed LRCs!
    if let Some(md) = matched_dur.filter(|&d| d >= 45.0) {
        let extra_dur = music_end - md;
        if total_skip > extra_dur + 3.5 {
            if extra_dur < 1.5 {
                let last_any_ts = lines
                    .iter()
                    .map(|l| l.time_secs)
                    .reduce(f64::max)
                    .unwrap_or(0.0);
                let unshifted_mv_upload = lines.len() >= 2
                    && last_any_ts >= music_end * 0.55
                    && last_any_ts + total_skip <= music_end - 4.0;
                if !unshifted_mv_upload {
                    return false;
                }
            } else if let Some((seg_start, seg_end)) = interior.first_mut() {
                if *seg_start <= 2.5 {
                    let overshoot = total_skip - extra_dur;
                    let trimmed_end = (*seg_end - overshoot).max(*seg_start);
                    if trimmed_end - *seg_start >= 1.5 {
                        *seg_end = trimmed_end;
                    } else {
                        interior.remove(0);
                    }
                    total_skip = interior.iter().map(|&(s, e)| e - s).sum();
                    if !(1.5..=120.0).contains(&total_skip) {
                        return false;
                    }
                }
            }
        }
    }

    // Double-shift safety guard: if adding `total_skip` pushes the last sung line past the end
    // of the song's music section (+4.5s tolerance), the LRC is ALREADY MV-timed!
    let Some(last_sung_ts) = lines
        .iter()
        .filter(|l| !l.text.is_empty())
        .map(|l| l.time_secs)
        .reduce(f64::max)
    else {
        return false;
    };
    if last_sung_ts + total_skip > music_end + 4.5 {
        return false;
    }

    let mut clear_markers: Vec<f64> = Vec::new();
    for &(seg_start, _) in &interior {
        if seg_start > 2.5 {
            clear_markers.push(seg_start);
        }
    }

    for line in lines.iter_mut() {
        let mut t = line.time_secs;
        for &(seg_start, seg_end) in &interior {
            if seg_start <= t + 0.5 {
                t += seg_end - seg_start;
            }
        }
        line.time_secs = t.max(0.0);
    }

    for cm in clear_markers {
        lines.push(LyricLine {
            time_secs: cm,
            text: String::new(),
        });
    }
    lines.sort_by(|a, b| {
        a.time_secs
            .partial_cmp(&b.time_secs)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    true
}

#[allow(clippy::too_many_arguments)]
fn maybe_align_mv_lyrics(
    http: &mut WinHttpClient,
    lines: &mut Vec<LyricLine>,
    matched_dur: Option<f64>,
    raw_title: &str,
    clean_title: &str,
    clean_artist: &str,
    duration_secs: f64,
    source_hint: &str,
    video_id: Option<&str>,
) {
    if lines.is_empty() || duration_secs < 45.0 {
        return;
    }
    let hint_low = source_hint.to_ascii_lowercase();
    let is_browser_source = hint_low.contains("chrome")
        || hint_low.contains("edge")
        || hint_low.contains("brave")
        || hint_low.contains("firefox")
        || hint_low.contains("opera")
        || hint_low.contains("vivaldi")
        || hint_low.contains("cốc cốc")
        || hint_low.contains("coccoc")
        || hint_low.contains("zen")
        || hint_low.contains("arc");
    let looks_youtube = video_id.is_some()
        || hint_low.contains("youtube")
        || title_looks_like_mv(raw_title)
        || is_browser_source;
    if !looks_youtube {
        return;
    }

    let last_sung_ts = lines
        .iter()
        .filter(|l| !l.text.is_empty())
        .map(|l| l.time_secs)
        .reduce(f64::max)
        .unwrap_or(0.0);
    let has_gap_clue = matched_dur.is_some_and(|d| d + 4.0 < duration_secs)
        || last_sung_ts + 10.0 < duration_secs;
    if video_id.is_none() && !title_looks_like_mv(raw_title) && !has_gap_clue {
        return;
    }

    let resolved_vid = video_id.map(str::to_string).or_else(|| {
        resolve_youtube_video_id(http, raw_title, clean_title, clean_artist, duration_secs)
    });
    let Some(vid) = resolved_vid else {
        return;
    };
    let segs = fetch_sponsorblock_segments(http, &vid, duration_secs);
    if !segs.is_empty() {
        let _ = apply_sponsorblock_mv_shift(lines, &segs, duration_secs, matched_dur);
    }
}

fn decode_xml_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let ent = &after[..semi];
            match ent {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    if let Some(c) = u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                    {
                        out.push(c);
                    }
                }
                _ if ent.starts_with('#') => {
                    if let Some(c) = ent[1..].parse::<u32>().ok().and_then(char::from_u32) {
                        out.push(c);
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn parse_ttml_clock(raw: &str) -> Option<f64> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(ms) = t.strip_suffix("ms") {
        return ms.trim().parse::<f64>().ok().map(|v| v / 1000.0);
    }
    if let Some(s) = t.strip_suffix('s') {
        return s.trim().parse::<f64>().ok();
    }
    let parts: Vec<&str> = t.split(':').collect();
    match parts.len() {
        1 => parts[0].parse::<f64>().ok(),
        2 => {
            let m: f64 = parts[0].parse().ok()?;
            let s: f64 = parts[1].parse().ok()?;
            Some(m * 60.0 + s)
        }
        3 => {
            let h: f64 = parts[0].parse().ok()?;
            let m: f64 = parts[1].parse().ok()?;
            let s: f64 = parts[2].parse().ok()?;
            Some(h * 3600.0 + m * 60.0 + s)
        }
        _ => None,
    }
}

fn extract_xml_attr<'a>(tag_attrs: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag_attrs.as_bytes();
    let nb = name.as_bytes();
    if nb.is_empty() || bytes.len() < nb.len() + 3 {
        return None;
    }
    let mut offset = 0;
    while offset + nb.len() < bytes.len() {
        let rel = tag_attrs[offset..].find(name)?;
        let pos = offset + rel;
        let boundary_ok = pos == 0 || bytes[pos - 1].is_ascii_whitespace();
        let after_name = pos + nb.len();
        if boundary_ok && after_name < bytes.len() {
            let after_ws = tag_attrs[after_name..].trim_start();
            if let Some(after_eq) = after_ws.strip_prefix('=') {
                let rest = after_eq.trim_start();
                let quote = rest.chars().next()?;
                if quote == '"' || quote == '\'' {
                    let inner = &rest[1..];
                    let end = inner.find(quote)?;
                    return Some(&inner[..end]);
                }
            }
        }
        offset = after_name;
    }
    None
}

/// Lightweight zero-crate TTML `<p begin="..." end="...">...</p>` parser for community synced lyrics.
pub fn parse_ttml_lines(xml: &str, song_dur: Option<f64>) -> Vec<LyricLine> {
    let mut timed_lines: Vec<(f64, Option<f64>, String)> = Vec::new();
    let mut rest = xml;
    while let Some(open) = rest.find("<p") {
        if timed_lines.len() >= 2000 {
            break;
        }
        let after_p = &rest[open + 2..];
        let next_ch = after_p.chars().next().unwrap_or(' ');
        if !next_ch.is_whitespace() && next_ch != '>' {
            rest = after_p;
            continue;
        }
        let Some(tag_end) = after_p.find('>') else {
            break;
        };
        let attrs = &after_p[..tag_end];
        let body_start = &after_p[tag_end + 1..];
        let Some(close) = body_start.find("</p>") else {
            break;
        };
        let inner = &body_start[..close];
        rest = &body_start[close + 4..];

        if let Some(begin) = extract_xml_attr(attrs, "begin").and_then(parse_ttml_clock) {
            let end_opt = extract_xml_attr(attrs, "end").and_then(parse_ttml_clock);
            // Strip nested <span> / <br/> tags and collapse whitespace cleanly
            let mut stripped = String::with_capacity(inner.len());
            let mut in_tag = false;
            for ch in inner.chars() {
                match ch {
                    '<' => in_tag = true,
                    '>' => in_tag = false,
                    _ if !in_tag => stripped.push(ch),
                    _ => {}
                }
            }
            let decoded = decode_xml_entities(&stripped);
            let clean: String = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
            if !clean.is_empty() && !is_credit_or_notice_line(&clean) {
                timed_lines.push((begin.max(0.0), end_opt.map(|e| e.max(0.0)), clean));
            }
        }
    }
    timed_lines.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    insert_instrumental_breaks(timed_lines, song_dur)
}

/// Queries the public Unison community synced lyrics database keyed directly by YouTube `videoId`.
/// Returns `(lines, exact_video_match, clean)` where `exact_video_match` indicates the timestamps
/// were specifically authored for that exact video ID (so no MV intro shifting is needed).
fn fetch_unison_by_video_id(
    http: &mut WinHttpClient,
    video_id: &str,
    clean_title: &str,
    clean_artist: &str,
    duration_secs: f64,
) -> (Vec<LyricLine>, bool, bool) {
    if !is_valid_yt_video_id(video_id) {
        return (Vec::new(), false, true);
    }
    let mut path = format!("/lyrics?v={}", url_encode_component(video_id));
    if !clean_title.is_empty() {
        path.push_str("&song=");
        path.push_str(&url_encode_component(clean_title));
    }
    if !clean_artist.is_empty() {
        path.push_str("&artist=");
        path.push_str(&url_encode_component(clean_artist));
    }
    if duration_secs >= 15.0 {
        path.push_str(&format!("&duration={}", duration_secs.round() as u32));
    }
    let (status, body) = match http.get(
        "unison.betterlyrics.org",
        &path,
        "Accept: application/json\r\n",
    ) {
        Ok(res) => res,
        Err(()) => return (Vec::new(), false, false),
    };
    if status == 404 {
        return (Vec::new(), false, true);
    }
    if status != 200 {
        return (Vec::new(), false, false);
    }
    let Ok(val) = serde_json::from_str::<Value>(&body) else {
        return (Vec::new(), false, true);
    };
    let data = &val["data"];
    let Some(fmt) = data["format"].as_str() else {
        return (Vec::new(), false, true);
    };
    let Some(text) = data["lyrics"].as_str() else {
        return (Vec::new(), false, true);
    };
    let song_dur_opt = (duration_secs >= 15.0).then_some(duration_secs);
    let lines = match fmt {
        "lrc" => parse_lrc_with_duration(text, song_dur_opt),
        "ttml" => parse_ttml_lines(text, song_dur_opt),
        _ => Vec::new(),
    };
    let matched_vid = data["videoId"].as_str() == Some(video_id);
    (lines, matched_vid, true)
}

#[allow(clippy::too_many_arguments)]
fn fetch_synced_lyrics(
    http: &mut WinHttpClient,
    raw_title: &str,
    raw_artist: &str,
    raw_album: &str,
    duration_secs: f64,
    source_hint: &str,
    video_id: Option<&str>,
    cancelled: &mut dyn FnMut() -> bool,
) -> FetchOutcome {
    let (raw_ct, raw_ca) = clean_track_query(raw_title, raw_artist);
    let clean_title = truncate_chars(&raw_ct, 160);
    let clean_artist = truncate_chars(&raw_ca, 120);

    if cancelled() {
        return FetchOutcome {
            lines: Vec::new(),
            duration_secs: None,
            clean: false,
        };
    }

    // 0. For YouTube / YouTube Music tracks with a known videoId, check Unison's videoId-keyed
    // community synced lyrics first — when matched by exact videoId, timestamps already match that cut!
    if let Some(vid) = video_id.filter(|v| is_valid_yt_video_id(v)) {
        let (u_lines, exact_vid, _u_clean) =
            fetch_unison_by_video_id(http, vid, &clean_title, &clean_artist, duration_secs);
        if !u_lines.is_empty() {
            let mut lines = u_lines;
            if !exact_vid && !cancelled() {
                maybe_align_mv_lyrics(
                    http,
                    &mut lines,
                    None,
                    raw_title,
                    &clean_title,
                    &clean_artist,
                    duration_secs,
                    source_hint,
                    video_id,
                );
            }
            return FetchOutcome {
                lines,
                duration_secs: (duration_secs >= 15.0).then_some(duration_secs),
                clean: true,
            };
        }
    }

    if cancelled() {
        return FetchOutcome {
            lines: Vec::new(),
            duration_secs: None,
            clean: false,
        };
    }

    let mut outcome =
        fetch_synced_lyrics_raw(http, raw_title, raw_artist, raw_album, duration_secs, cancelled);
    if !outcome.lines.is_empty() && !cancelled() {
        maybe_align_mv_lyrics(
            http,
            &mut outcome.lines,
            outcome.duration_secs,
            raw_title,
            &clean_title,
            &clean_artist,
            duration_secs,
            source_hint,
            video_id,
        );
    }
    outcome
}

fn fetch_synced_lyrics_raw(
    http: &mut WinHttpClient,
    raw_title: &str,
    raw_artist: &str,
    raw_album: &str,
    duration_secs: f64,
    cancelled: &mut dyn FnMut() -> bool,
) -> FetchOutcome {
    let (raw_ct, raw_ca) = clean_track_query(raw_title, raw_artist);
    let clean_title = truncate_chars(&raw_ct, 160);
    let clean_artist = truncate_chars(&raw_ca, 120);
    if clean_title.is_empty() {
        return FetchOutcome {
            lines: Vec::new(),
            duration_secs: None,
            clean: false,
        };
    }
    let clean_album = truncate_chars(&clean_album_query(raw_album), 120);
    let song_dur_opt = (duration_secs >= 15.0).then_some(duration_secs);
    let mut all_ok = true;

    // 1. Exact LRCLIB match with full metadata (highest precision for Spotify & Apple Music!)
    if !clean_artist.is_empty() {
        let mut try_get = |http: &mut WinHttpClient,
                           with_album: bool|
         -> Option<(Vec<LyricLine>, Option<f64>)> {
            let mut q = format!(
                "/api/get?track_name={}&artist_name={}",
                url_encode_component(&clean_title),
                url_encode_component(&clean_artist)
            );
            if with_album && !clean_album.is_empty() {
                q.push_str("&album_name=");
                q.push_str(&url_encode_component(&clean_album));
            }
            if duration_secs >= 15.0 {
                q.push_str(&format!("&duration={}", duration_secs.round() as u32));
            }
            match http.get("lrclib.net", &q, "Accept: application/json\r\n") {
                Ok((200, body)) => {
                    let rec = serde_json::from_str::<LrcLibRecord>(&body).ok()?;
                    if rec.instrumental {
                        return None;
                    }
                    let lrc = rec.synced_lyrics?;
                    let parsed = parse_lrc_with_duration(&lrc, rec.duration.or(song_dur_opt));
                    (!parsed.is_empty()).then_some((parsed, rec.duration))
                }
                Ok((404, _)) => None,
                _ => {
                    all_ok = false;
                    None
                }
            }
        };

        if !clean_album.is_empty() {
            if cancelled() {
                return FetchOutcome { lines: Vec::new(), duration_secs: None, clean: false };
            }
            if let Some((lines, dur)) = try_get(http, true) {
                return FetchOutcome {
                    lines,
                    duration_secs: dur,
                    clean: true,
                };
            }
        }
        if cancelled() {
            return FetchOutcome { lines: Vec::new(), duration_secs: None, clean: false };
        }
        if let Some((lines, dur)) = try_get(http, false) {
            return FetchOutcome {
                lines,
                duration_secs: dur,
                clean: true,
            };
        }
    }

    if cancelled() {
        return FetchOutcome { lines: Vec::new(), duration_secs: None, clean: false };
    }

    // 2. Smart LRCLIB search fallback (handles Spotify, Apple Music, and YouTube Music live/MV performances!)
    // Always verify `track_title_matches` so an unavailable song NEVER grabs a different song by the same artist!
    if !clean_artist.is_empty() {
        let search_q = format!(
            "/api/search?track_name={}&artist_name={}",
            url_encode_component(&clean_title),
            url_encode_component(&clean_artist)
        );
        let (lines, dur, ok) =
            pick_best_from_search(http, &search_q, duration_secs, &clean_title, 25.0, true);
        all_ok &= ok;
        if !lines.is_empty() {
            return FetchOutcome {
                lines,
                duration_secs: dur,
                clean: true,
            };
        }
    }

    // 3. YouTube MV smart split ("Song - Artist" OR "Artist - Song", ignoring uploader channel name!)
    if let Some((left, right)) = split_youtube_title_pair(&clean_title) {
        let q_song_artist = format!(
            "/api/search?track_name={}&artist_name={}",
            url_encode_component(&left),
            url_encode_component(&right)
        );
        let (lines, dur, ok) =
            pick_best_from_search(http, &q_song_artist, duration_secs, &left, 22.0, true);
        all_ok &= ok;
        if !lines.is_empty() {
            return FetchOutcome {
                lines,
                duration_secs: dur,
                clean: true,
            };
        }

        let q_artist_song = format!(
            "/api/search?track_name={}&artist_name={}",
            url_encode_component(&right),
            url_encode_component(&left)
        );
        let (lines, dur, ok) =
            pick_best_from_search(http, &q_artist_song, duration_secs, &right, 22.0, true);
        all_ok &= ok;
        if !lines.is_empty() {
            return FetchOutcome {
                lines,
                duration_secs: dur,
                clean: true,
            };
        }

        if cancelled() {
            return FetchOutcome { lines: Vec::new(), duration_secs: None, clean: false };
        }
        let q_pair = format!(
            "/api/search?q={}",
            url_encode_component(&format!("{left} {right}"))
        );
        let (records, ok) = fetch_search_records(http, &q_pair);
        all_ok &= ok;
        if let Some(recs) = records {
            let (lines, dur) = pick_best_from_records(&recs, duration_secs, &left, 16.0, true);
            if !lines.is_empty() {
                return FetchOutcome {
                    lines,
                    duration_secs: dur,
                    clean: true,
                };
            }
            let (lines_r, dur_r) =
                pick_best_from_records(&recs, duration_secs, &right, 16.0, true);
            if !lines_r.is_empty() {
                return FetchOutcome {
                    lines: lines_r,
                    duration_secs: dur_r,
                    clean: true,
                };
            }
        }
    }

    if cancelled() {
        return FetchOutcome { lines: Vec::new(), duration_secs: None, clean: false };
    }

    // 4. Broader combined fallback (when artist tag differs slightly)
    if !clean_artist.is_empty() {
        let broad_q = format!(
            "/api/search?q={}",
            url_encode_component(&format!("{clean_title} {clean_artist}"))
        );
        let (lines, dur, ok) =
            pick_best_from_search(http, &broad_q, duration_secs, &clean_title, 18.0, true);
        all_ok &= ok;
        if !lines.is_empty() {
            return FetchOutcome {
                lines,
                duration_secs: dur,
                clean: true,
            };
        }
    }

    // 5. Title-only fallback (strict duration <= 12s + title verification so random YouTube vlogs
    // and 90-second Apple Music previews NEVER false-match!)
    if duration_secs >= 45.0 {
        let title_q = format!("/api/search?q={}", url_encode_component(&clean_title));
        let (lines, dur, ok) =
            pick_best_from_search(http, &title_q, duration_secs, &clean_title, 12.0, true);
        all_ok &= ok;
        if !lines.is_empty() {
            return FetchOutcome {
                lines,
                duration_secs: dur,
                clean: true,
            };
        }
    }

    // 6. Speed-edit auto-retiming (Slowed / Slowed + Reverb / Sped Up / Nightcore / Daycore):
    // finds the original track on LRCLIB and scales timestamps proportionally.
    if duration_secs >= 15.0 && !clean_artist.is_empty() {
        if let Some((orig_title, edit)) = extract_speed_edit_original(&clean_title) {
            let orig_q = format!(
                "/api/search?track_name={}&artist_name={}",
                url_encode_component(&orig_title),
                url_encode_component(&clean_artist)
            );
            match http.get("lrclib.net", &orig_q, "Accept: application/json\r\n") {
                Ok((200, body)) => {
                    if let Ok(records) = serde_json::from_str::<Vec<LrcLibRecord>>(&body) {
                        if let Some(lines) = select_retimed_original(
                            &records,
                            &orig_title,
                            &clean_artist,
                            edit,
                            duration_secs,
                        ) {
                            return FetchOutcome {
                                lines,
                                duration_secs: Some(duration_secs),
                                clean: true,
                            };
                        }
                    }
                }
                Ok((404, _)) => {}
                _ => all_ok = false,
            }
        }
    }

    if cancelled() {
        return FetchOutcome { lines: Vec::new(), duration_secs: None, clean: false };
    }

    // 7. NetEase Cloud Music fallback (C-pop, J-pop, K-pop, V-pop, anime OSTs).
    if duration_secs >= 15.0 && !clean_artist.is_empty() {
        let (lines, ok) = fetch_netease_lyrics(http, &clean_title, &clean_artist, duration_secs);
        all_ok &= ok;
        if !lines.is_empty() {
            return FetchOutcome {
                lines,
                duration_secs: Some(duration_secs),
                clean: true,
            };
        }
    }

    FetchOutcome {
        lines: Vec::new(),
        duration_secs: None,
        clean: all_ok,
    }
}

fn fetch_netease_lyrics(
    http: &mut WinHttpClient,
    title: &str,
    artist: &str,
    duration_secs: f64,
) -> (Vec<LyricLine>, bool) {
    let base = netease_base_title(title);
    let search_title = base.as_deref().unwrap_or(title);
    let query = format!("{search_title} {artist}");
    let search_path = format!(
        "/api/cloudsearch/pc?s={}&type=1&limit=10",
        url_encode_component(&query)
    );
    let headers = "Accept: application/json\r\nReferer: https://music.163.com\r\n";
    let Ok((status, body)) = http.get("music.163.com", &search_path, headers) else {
        return (Vec::new(), false);
    };
    if status != 200 {
        return (Vec::new(), status == 404);
    }
    let Ok(found) = serde_json::from_str::<Value>(&body) else {
        return (Vec::new(), true);
    };
    let duration_ms = (duration_secs * 1000.0).round().max(0.0) as u64;
    let ids = netease_matches(&found["result"]["songs"], title, artist, duration_ms);
    let mut all_ok = true;
    // Try best match first; if it lacks synced lyrics, try up to 1 alternate release of the same recording
    for id in ids.into_iter().take(2) {
        let lyr_path = format!("/api/song/lyric/v1?id={id}&lv=-1&tv=-1&rv=-1&yv=-1");
        match http.get("music.163.com", &lyr_path, headers) {
            Ok((200, lyr_body)) => {
                if let Ok(val) = serde_json::from_str::<Value>(&lyr_body) {
                    let lines = extract_netease_lyrics(&val, duration_secs);
                    if !lines.is_empty() {
                        return (lines, true);
                    }
                }
            }
            Ok((404, _)) => {}
            _ => all_ok = false,
        }
    }
    (Vec::new(), all_ok)
}

fn fetch_search_records(
    http: &mut WinHttpClient,
    path_and_query: &str,
) -> (Option<Vec<LrcLibRecord>>, bool) {
    let Ok((status, body)) = http.get("lrclib.net", path_and_query, "Accept: application/json\r\n")
    else {
        return (None, false);
    };
    if status != 200 {
        return (None, status == 404);
    }
    match serde_json::from_str::<Vec<LrcLibRecord>>(&body) {
        Ok(records) => (Some(records), true),
        Err(_) => (None, true),
    }
}

fn pick_best_from_records(
    records: &[LrcLibRecord],
    duration_secs: f64,
    expected_title: &str,
    max_dur_diff: f64,
    require_title_match: bool,
) -> (Vec<LyricLine>, Option<f64>) {
    let song_dur_opt = (duration_secs >= 15.0).then_some(duration_secs);
    let mut best_lines: Vec<LyricLine> = Vec::new();
    let mut best_dur: Option<f64> = None;
    let mut best_diff = f64::INFINITY;
    for rec in records {
        if rec.instrumental {
            continue;
        }
        let Some(ref lrc) = rec.synced_lyrics else {
            continue;
        };
        if require_title_match {
            let rec_title = rec.track_name.as_deref().unwrap_or("");
            let rec_artist = rec.artist_name.as_deref().unwrap_or("");
            if !track_title_matches(rec_title, expected_title, rec_artist) {
                continue;
            }
        }
        let parsed = parse_lrc_with_duration(lrc, rec.duration.or(song_dur_opt));
        if parsed.is_empty() {
            continue;
        }
        if duration_secs >= 15.0 {
            let diff = rec
                .duration
                .map(|d| (d - duration_secs).abs())
                .unwrap_or(999.0);
            if diff <= max_dur_diff && diff < best_diff {
                best_diff = diff;
                best_lines = parsed;
                best_dur = rec.duration;
            }
        } else {
            return (parsed, rec.duration);
        }
    }
    (best_lines, best_dur)
}

fn pick_best_from_search(
    http: &mut WinHttpClient,
    path_and_query: &str,
    duration_secs: f64,
    expected_title: &str,
    max_dur_diff: f64,
    require_title_match: bool,
) -> (Vec<LyricLine>, Option<f64>, bool) {
    let (records, ok) = fetch_search_records(http, path_and_query);
    let Some(records) = records else {
        return (Vec::new(), None, ok);
    };
    let (lines, dur) = pick_best_from_records(
        &records,
        duration_secs,
        expected_title,
        max_dur_diff,
        require_title_match,
    );
    (lines, dur, true)
}

#[cfg(target_os = "windows")]
pub fn start_lyrics_service(hwnd_raw: isize, msg_id: u32) -> LyricsController {
    start_lyrics_service_inner(Arc::new(move || unsafe {
        let _ = PostMessageW(
            HWND(hwnd_raw as *mut _),
            msg_id,
            WPARAM(0),
            LPARAM(0),
        );
    }))
}

#[cfg(not(target_os = "windows"))]
pub fn start_lyrics_service(wake: Arc<dyn Fn() + Send + Sync>) -> LyricsController {
    start_lyrics_service_inner(wake)
}

fn start_lyrics_service_inner(wake_ui: Arc<dyn Fn() + Send + Sync>) -> LyricsController {
    let latest = Arc::new(Mutex::new(TrackLyrics::default()));
    let (tx, rx) = mpsc::channel::<LyricsMsg>();
    let latest_bg = latest.clone();

    let _ = std::thread::Builder::new()
        .name("lyrics-service".to_string())
        .stack_size(384 * 1024)
        .spawn(move || {
            let mut cache: HashMap<String, (Vec<LyricLine>, Option<f64>)> =
                HashMap::with_capacity(16);
            let mut cache_order: Vec<String> = Vec::with_capacity(32);
            let mut disk_cache = LyricsDiskCache::new(
                LyricsDiskCache::default_dir(),
                DISK_CACHE_TTL_FOUND_SECS,
                DISK_CACHE_TTL_NONE_SECS,
            );
            let mut initial_sweep_done = false;
            let mut http = WinHttpClient::new();

            let notify_ui = |data: TrackLyrics| {
                if let Ok(mut guard) = latest_bg.lock() {
                    *guard = data;
                }
                wake_ui();
            };

            let mut pending: Option<LyricsMsg> = None;
            loop {
                let mut msg = match pending.take() {
                    Some(m) => m,
                    None if !initial_sweep_done => {
                        match rx.recv_timeout(std::time::Duration::from_secs(4)) {
                            Ok(m) => m,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                disk_cache.sweep_to(unix_secs(), DISK_CACHE_MAX_BYTES);
                                initial_sweep_done = true;
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    None => match rx.recv() {
                        Ok(m) => m,
                        Err(_) => break,
                    },
                };
                // Drain backlog so rapid track skipping only fetches the final song!
                while let Ok(newer) = rx.try_recv() {
                    msg = newer;
                }

                match msg {
                    LyricsMsg::Clear => {
                        notify_ui(TrackLyrics::default());
                    }
                    LyricsMsg::Fetch {
                        track_key,
                        cache_key,
                        title,
                        artist,
                        album,
                        duration_secs,
                        source_hint,
                        video_id,
                    } => {
                        // 1. Hot in-memory LRU cache (12 tracks)
                        if let Some((cached_lines, cached_dur)) = cache.get(&cache_key) {
                            notify_ui(TrackLyrics {
                                track_key,
                                status: if cached_lines.is_empty() {
                                    LyricStatus::NotFound
                                } else {
                                    LyricStatus::Ready
                                },
                                lines: cached_lines.clone(),
                                duration_secs: *cached_dur,
                            });
                            continue;
                        }

                        // 2. Persistent disk cache (<1ms hit on replay or app restart!)
                        if let Some((disk_lines, disk_dur)) =
                            disk_cache.load(&cache_key, unix_secs())
                        {
                            if cache_order.len() >= 12 {
                                let oldest = cache_order.remove(0);
                                cache.remove(&oldest);
                            }
                            cache_order.push(cache_key.clone());
                            cache.insert(cache_key.clone(), (disk_lines.clone(), disk_dur));
                            notify_ui(TrackLyrics {
                                track_key,
                                status: if disk_lines.is_empty() {
                                    LyricStatus::NotFound
                                } else {
                                    LyricStatus::Ready
                                },
                                lines: disk_lines,
                                duration_secs: disk_dur,
                            });
                            continue;
                        }

                        notify_ui(TrackLyrics {
                            track_key: track_key.clone(),
                            status: LyricStatus::Loading,
                            lines: Vec::new(),
                            duration_secs: None,
                        });

                        let mut was_cancelled = false;
                        let mut outcome = {
                            let mut check_cancel = || {
                                if let Ok(newer) = rx.try_recv() {
                                    pending = Some(newer);
                                    was_cancelled = true;
                                    true
                                } else {
                                    false
                                }
                            };
                            fetch_synced_lyrics(
                                &mut http,
                                &title,
                                &artist,
                                &album,
                                duration_secs,
                                &source_hint,
                                video_id.as_deref(),
                                &mut check_cancel,
                            )
                        };
                        if was_cancelled {
                            continue;
                        }

                        // Stale-while-outage fallback: if upstream failed transiently, serve any
                        // expired-but-previously-found lyrics on disk instead of showing NotFound!
                        if outcome.lines.is_empty() && !outcome.clean {
                            if let Some((stale_lines, stale_dur)) =
                                disk_cache.load_stale_found(&cache_key)
                            {
                                outcome.lines = stale_lines;
                                outcome.duration_secs = stale_dur;
                            }
                        }

                        // Persist to disk ONLY when all queried upstreams answered cleanly AND
                        // track duration was known (prevents caching offline/timeout failures!).
                        if outcome.clean && duration_secs >= 15.0 {
                            disk_cache.store(
                                &cache_key,
                                &outcome.lines,
                                outcome.duration_secs,
                                unix_secs(),
                            );
                        }

                        // Keep RAM cache tightly bounded to 12 recent tracks (~35 KB RAM max)
                        if outcome.clean || !outcome.lines.is_empty() {
                            if cache_order.len() >= 12 {
                                let oldest = cache_order.remove(0);
                                cache.remove(&oldest);
                            }
                            cache_order.push(cache_key.clone());
                            cache.insert(
                                cache_key.clone(),
                                (outcome.lines.clone(), outcome.duration_secs),
                            );
                        }

                        // If a newer track arrived while we were fetching, stash it & skip stale UI update!
                        if let Ok(newer) = rx.try_recv() {
                            pending = Some(newer);
                            continue;
                        }

                        notify_ui(TrackLyrics {
                            track_key,
                            status: if outcome.lines.is_empty() {
                                LyricStatus::NotFound
                            } else {
                                LyricStatus::Ready
                            },
                            lines: outcome.lines,
                            duration_secs: outcome.duration_secs,
                        });
                    }
                }
            }
        });

    LyricsController {
        latest,
        tx,
        last_requested_key: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_parse_lrc_vietnamese_and_multi_timestamp() {
        let sample = "\
[ti:Hà Nội]
[ar:Obito]
[offset:0]
[00:00.00] ♪
[00:10.50]Chào Hà Nội những ngày đông
[00:15.25][01:02.00]Điệp khúc lặp lại
[00:20.00]
";
        let lines = parse_lrc(sample);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0].text, "");
        assert!((lines[1].time_secs - 10.5).abs() < 0.01);
        assert_eq!(lines[1].text, "Chào Hà Nội những ngày đông");
        assert!((lines[2].time_secs - 15.25).abs() < 0.01);
        assert_eq!(lines[2].text, "Điệp khúc lặp lại");
        assert!((lines[3].time_secs - 20.0).abs() < 0.01);
        assert_eq!(lines[3].text, "");
        assert!((lines[4].time_secs - 62.0).abs() < 0.01);
        assert_eq!(lines[4].text, "Điệp khúc lặp lại");
    }

    #[test]
    fn test_parse_inline_missing_newline_lrc_timestamps() {
        // Real LRCLIB failure mode: multiple timed lines concatenated onto one line without `\n`
        let lrc = "[00:38.20] Không còn nhớ gì nữa [00:41.86] Và ta nhớ về một chiều mưa [00:46.11] Mình đã ôm lấy nhau [00:47.44] Vì sao lại thế\n[01:10.00][02:10.00] Điệp khúc lặp lại";
        let lines = parse_lrc(lrc);
        let texts: Vec<&str> = lines
            .iter()
            .filter(|l| !l.text.is_empty())
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(
            texts,
            vec![
                "Không còn nhớ gì nữa",
                "Và ta nhớ về một chiều mưa",
                "Mình đã ôm lấy nhau",
                "Vì sao lại thế",
                "Điệp khúc lặp lại",
                "Điệp khúc lặp lại",
            ]
        );
        // Ensure zero raw `[mm:ss.xx]` timestamps leak into lyric lines
        assert!(lines.iter().all(|l| !l.text.contains('[')));
    }

    #[test]
    fn test_parse_enhanced_lrc_credits_and_instrumental_gaps() {
        let sample = "\
[00:00.00]作词 : 方文山
[00:01.00]Written by: Someone
[00:02.00]纯音乐，请欣赏
[00:05.00]<00:05.00>Hello <00:05.50>world [bg: <00:06.00>ooh]
[00:20.00]After solo
[01:02:03.50]Long mix timestamp
";
        let lines = parse_lrc_with_duration(sample, Some(4000.0));
        // Credits & notice stripped; Enhanced LRC inline tags & [bg:] stripped; >5s gap after 5.5+0.6=6.1s cleared!
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].text, "Hello world");
        assert!((lines[0].time_secs - 5.0).abs() < 0.01);
        // Auto-inserted instrumental break marker at ~6.1s so "Hello world" clears during the 14s solo!
        assert_eq!(lines[1].text, "");
        assert!((lines[1].time_secs - 6.1).abs() < 0.01);
        assert_eq!(lines[2].text, "After solo");
        assert!((lines[3].time_secs - 3723.5).abs() < 0.01);
    }

    #[test]
    fn test_clean_track_query_spotify_and_youtube() {
        let (t, a) = clean_track_query("Hà Nội", "Obito, Shiki, VSTRA");
        assert_eq!(t, "Hà Nội");
        assert_eq!(a, "Obito");

        let (t2, a2) = clean_track_query(
            "Vũ. - Không Yêu Em Thì Yêu Ai? (feat. Low G) [Official MV]",
            "YouTube Browser Tab",
        );
        assert_eq!(t2, "Không Yêu Em Thì Yêu Ai?");
        assert_eq!(a2, "Vũ.");

        // Apple Music Windows "Artist — Album" format
        let (t3, a3) = clean_track_query(
            "Chúng Ta Của Hiện Tại",
            "Sơn Tùng M-TP \u{2014} Chúng Ta Của Hiện Tại - Single",
        );
        assert_eq!(t3, "Chúng Ta Của Hiện Tại");
        assert_eq!(a3, "Sơn Tùng M-TP");

        // YouTube MV "Song - Artist | Official MV Lyrics" on a third-party uploader channel
        let (t4, _a4) = clean_track_query(
            "Thành Đô - GUrbane | Official MV Lyrics",
            "ZuongZero Entertainment",
        );
        assert_eq!(t4, "Thành Đô - GUrbane");
        assert_eq!(
            split_youtube_title_pair(&t4),
            Some(("Thành Đô".to_string(), "GUrbane".to_string()))
        );

        // YouTube Music live performance channel tag in artist (`| PERFORMANCE`)
        let (t5, a5) = clean_track_query("chờ chút...", "TINH HÀ \"SAY HI\" | PERFORMANCE");
        assert_eq!(t5, "chờ chút...");
        assert_eq!(a5, "TINH HÀ \"SAY HI\"");

        // Leading "Artist - Song" stripped upfront even when artist is already known
        let (t6, a6) = clean_track_query(
            "Dua Lipa - Levitating (feat. DaBaby) (Official Music Video)",
            "Dua Lipa",
        );
        assert_eq!(t6, "Levitating");
        assert_eq!(a6, "Dua Lipa");

        // Pipe-separated "ARTIST ft. GUEST | SONG | OFFICIAL PERFORMANCE" picks the real song title!
        let (t7, a7) = clean_track_query(
            "TRÚC NHÂN ft. RHYMASTIC | VỀ ĐI EM | OFFICIAL PERFORMANCE",
            "Trúc Nhân",
        );
        assert_eq!(t7, "VỀ ĐI EM");
        assert_eq!(a7, "Trúc Nhân");

        // Pipe-separated "SONG | ARTIST | OFFICIAL MV" still picks the real song title!
        let (t8, a8) = clean_track_query(
            "NGƯỜI NHƯ ANH | MAI TIẾN DŨNG | OFFICIAL MV",
            "MAI TIẾN DŨNG [OFFICIAL CHANNEL]",
        );
        assert_eq!(t8, "NGƯỜI NHƯ ANH");
        assert_eq!(a8, "MAI TIẾN DŨNG [OFFICIAL CHANNEL]");

        // Strict title verification rejects different songs by the same artist!
        assert!(track_title_matches("Về Đi Em", "VỀ ĐI EM", "Trúc Nhân, Rhymastic"));
        assert!(!track_title_matches("Trúc Nhân | Không Ra Gì", "TRÚC NHÂN", "Trúc Nhân"));
        assert!(!track_title_matches("Trúc Nhân | Lớn Rồi Còn Khóc Nhè", "VỀ ĐI EM", "Trúc Nhân"));
    }

    #[test]
    fn test_speed_edit_extraction_and_consensus_retiming() {
        assert_eq!(
            extract_speed_edit_original("After Dark (Slowed + Reverb)"),
            Some(("After Dark".to_string(), SpeedEdit::Slowed))
        );
        assert_eq!(
            extract_speed_edit_original("Nightcore - Rockefeller Street"),
            Some(("Rockefeller Street".to_string(), SpeedEdit::SpedUp))
        );
        assert_eq!(
            extract_speed_edit_original("Apple Vines [Sped Up]"),
            Some(("Apple Vines".to_string(), SpeedEdit::SpedUp))
        );
        assert_eq!(extract_speed_edit_original("Normal Song (Live)"), None);

        let records = vec![
            LrcLibRecord {
                track_name: Some("After Dark".into()),
                artist_name: Some("Mr.Kitty".into()),
                synced_lyrics: Some("[00:10.00]I see you\n[00:20.00]You see me".into()),
                duration: Some(259.0),
                instrumental: false,
            },
            LrcLibRecord {
                track_name: Some("After Dark".into()),
                artist_name: Some("Mr.Kitty".into()),
                synced_lyrics: Some("[00:10.00]I see you\n[00:20.00]You see me".into()),
                duration: Some(259.5),
                instrumental: false,
            },
            LrcLibRecord {
                track_name: Some("After Dark".into()),
                artist_name: Some("Mr.Kitty".into()),
                synced_lyrics: Some("[00:05.00]Wrong cut".into()),
                duration: Some(180.0),
                instrumental: false,
            },
        ];
        // Slowed to ~1.2x (310.8s vs 259.0s)
        let retimed = select_retimed_original(
            &records,
            "After Dark",
            "Mr.Kitty",
            SpeedEdit::Slowed,
            310.8,
        )
        .expect("should retime from consensus original");
        assert!((retimed[0].time_secs - 12.0).abs() < 0.05);
        assert!((retimed[1].time_secs - 24.0).abs() < 0.05);
    }

    #[test]
    fn test_netease_matching_and_yrc_parsing() {
        let found = json!([
            {"name": "孤勇者", "ar": [{"name": "陈奕迅", "alias": ["Eason Chan"]}], "dt": 256000, "id": 1},
            {"name": "孤勇者 (Live)", "ar": [{"name": "陈奕迅", "alias": ["Eason Chan"]}], "dt": 257000, "id": 2}
        ]);
        assert_eq!(
            netease_base_title("孤勇者 - Warrior of the Darkness").as_deref(),
            Some("孤勇者")
        );
        assert_eq!(
            netease_matches(&found, "孤勇者 - Warrior of the Darkness", "Eason Chan", 256000),
            vec![1]
        );
        assert_eq!(
            netease_matches(&found, "孤勇者", "Someone Else", 258500),
            Vec::<u64>::new()
        );

        let yrc = "\
{\"t\":0,\"c\":[{\"tx\":\"作词: \"},{\"tx\":\"Writer\"}]}
[1000,2000](1000,800,0)Hello (1800,1200,0)world
[12000,1500](12000,1500,0)Again
";
        let lines = parse_yrc(yrc, Some(20.0));
        // 1s..3s "Hello world", 3s..12s (9s > 5s gap -> empty clear at 3.0s!), 12s..13.5s "Again", 13.5s..20s (6.5s > 5s -> clear at 13.5s!)
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].text, "Hello world");
        assert!((lines[0].time_secs - 1.0).abs() < 0.01);
        assert_eq!(lines[1].text, "");
        assert!((lines[1].time_secs - 3.0).abs() < 0.01);
        assert_eq!(lines[2].text, "Again");
        assert_eq!(lines[3].text, "");
        assert!((lines[3].time_secs - 13.5).abs() < 0.01);
    }

    #[test]
    fn test_disk_cache_roundtrip_ttl_and_eviction() {
        let dir = std::env::temp_dir().join(format!("dynamic-rust-lyr-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cache = LyricsDiskCache::new(dir.clone(), 1000, 100);
        let sample = vec![LyricLine {
            time_secs: 1.5,
            text: "Xin chào".into(),
        }];
        cache.store("Song|Artist", &sample, Some(200.0), 10);
        cache.store("NoLyric|Artist", &[], None, 10);

        let loaded = cache.load("Song|Artist", 500).expect("cache hit");
        assert_eq!(loaded.0, sample);
        assert_eq!(loaded.1, Some(200.0));
        // Negative cache hit within 100s, expired at 110s
        assert!(cache.load("NoLyric|Artist", 90).is_some());
        assert!(cache.load("NoLyric|Artist", 115).is_none());
        // Found cache expired at 1015s
        assert!(cache.load("Song|Artist", 1015).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_url_encode_vietnamese() {
        assert_eq!(url_encode_component("Hà Nội"), "H%C3%A0%20N%E1%BB%99i");
    }

    #[test]
    fn test_sha256_prefix_and_sponsorblock_mv_shift() {
        // NIST SHA-256("abc") = ba7816bf...
        assert_eq!(sha256_prefix_hex4("abc"), "ba78");
        assert_eq!(sha256_prefix_hex4("WgYQhO5D9uk").len(), 4);

        // Real Official MV case: 274s MV with 11.79s non-music intro + 5.56s outro vs studio LRC
        let segs = vec![
            OfftopicSegment {
                start: 0.0,
                end: 11.79,
                video_duration: 274.121,
            },
            OfftopicSegment {
                start: 268.557,
                end: 274.121,
                video_duration: 274.121,
            },
        ];
        let mut studio_lines = vec![
            LyricLine {
                time_secs: 13.49,
                text: "Em hãy cứ lang thang dưới những tán cây".into(),
            },
            LyricLine {
                time_secs: 254.0,
                text: "Câu cuối".into(),
            },
        ];
        assert!(apply_sponsorblock_mv_shift(
            &mut studio_lines,
            &segs,
            274.0,
            Some(256.8)
        ));
        assert!((studio_lines[0].time_secs - 25.28).abs() < 0.01);
        assert!((studio_lines[1].time_secs - 265.79).abs() < 0.01);

        // Double-shift guard: already MV-timed lines must NOT be shifted a second time!
        assert!(!apply_sponsorblock_mv_shift(
            &mut studio_lines,
            &segs,
            274.0,
            Some(256.8)
        ));
        assert!((studio_lines[0].time_secs - 25.28).abs() < 0.01);

        // Mid-song dialogue skit: lines after skit shift by intro + skit, and clear marker added at skit start
        let skit_segs = vec![
            OfftopicSegment {
                start: 0.0,
                end: 8.0,
                video_duration: 243.0,
            },
            OfftopicSegment {
                start: 120.0,
                end: 145.0,
                video_duration: 243.0,
            },
        ];
        let mut skit_lines = vec![
            LyricLine {
                time_secs: 10.0,
                text: "Verse 1".into(),
            },
            LyricLine {
                time_secs: 115.0,
                text: "Verse 2".into(),
            },
            LyricLine {
                time_secs: 205.0,
                text: "Final line".into(),
            },
        ];
        assert!(apply_sponsorblock_mv_shift(
            &mut skit_lines,
            &skit_segs,
            243.0,
            Some(210.0)
        ));
        assert_eq!(skit_lines.len(), 4);
        assert!((skit_lines[0].time_secs - 18.0).abs() < 0.01);
        assert_eq!(skit_lines[1].text, "");
        assert!((skit_lines[1].time_secs - 120.0).abs() < 0.01);
        assert!((skit_lines[2].time_secs - 148.0).abs() < 0.01);
        assert!((skit_lines[3].time_secs - 238.0).abs() < 0.01);
    }

    #[test]
    fn test_sponsorblock_clamps_instrumental_intro_overshoot() {
        // Real Live Session case (211s video vs 201s Solo Version LRC starting at 15.65s):
        // SponsorBlock marks [0, 25] covering both the 10s live intro AND the 15s guitar intro.
        // Clamping to extra_dur (211 - 201 = 10s) aligns the first vocal to 25.65s instead of 40.65s!
        let segs = vec![OfftopicSegment {
            start: 0.0,
            end: 25.0,
            video_duration: 211.0,
        }];
        let mut lines = vec![
            LyricLine {
                time_secs: 15.65,
                text: "Nỗi buồn là giọt sương đang rơi trên mắt em và anh".into(),
            },
            LyricLine {
                time_secs: 175.58,
                text: "Như vậy thôi".into(),
            },
        ];
        assert!(apply_sponsorblock_mv_shift(
            &mut lines,
            &segs,
            211.0,
            Some(201.0)
        ));
        assert!((lines[0].time_secs - 25.65).abs() < 0.01);
        assert!((lines[1].time_secs - 185.58).abs() < 0.01);

        // When video duration equals studio track duration (no extra intro), never shift!
        let mut same_dur = vec![LyricLine {
            time_secs: 15.65,
            text: "Opening line".into(),
        }];
        assert!(!apply_sponsorblock_mv_shift(
            &mut same_dur,
            &segs,
            201.0,
            Some(201.0)
        ));
        assert!((same_dur[0].time_secs - 15.65).abs() < 0.01);
    }

    #[test]
    fn test_parse_ttml_synced_lines_and_entities() {
        let xml = r#"<tt><body><div>
            <p begin="00:12.500" end="00:16.000"><span>Hello</span> <span>world &amp; friends</span></p>
            <p begin="1:05.25" end="1:09.00">Second &quot;line&quot;</p>
        </div></body></tt>"#;
        let lines = parse_ttml_lines(xml, Some(180.0));
        let sung: Vec<&LyricLine> = lines.iter().filter(|l| !l.text.is_empty()).collect();
        assert_eq!(sung.len(), 2);
        assert!((sung[0].time_secs - 12.5).abs() < 0.01);
        assert_eq!(sung[0].text, "Hello world & friends");
        assert!((sung[1].time_secs - 65.25).abs() < 0.01);
        assert_eq!(sung[1].text, "Second \"line\"");

        // Ensure substring attribute names (e.g. `append=`) never shadow `end=` or `begin=`
        let xml_tricky = r#"<p append="99:99.0" prebegin="99:00.0" begin="00:10.0" end="00:15.0">Clean line</p>"#;
        let tricky = parse_ttml_lines(xml_tricky, Some(60.0));
        let sung2: Vec<&LyricLine> = tricky.iter().filter(|l| !l.text.is_empty()).collect();
        assert_eq!(sung2.len(), 1);
        assert!((sung2[0].time_secs - 10.0).abs() < 0.01);
        assert_eq!(sung2[0].text, "Clean line");
    }

    #[test]
    fn test_sponsorblock_shifts_unshifted_lrc_with_mv_duration_and_guards_already_shifted() {
        // Real-world case (Official Lyric Video 302s with 8.325s non-music intro [0.675, 9.0]):
        // LRCLIB record tagged with duration=302s but unshifted studio timestamps (21.22..282.81s).
        let segs = vec![OfftopicSegment {
            start: 0.675,
            end: 9.0,
            video_duration: 301.781,
        }];
        let mut unshifted = vec![
            LyricLine {
                time_secs: 21.22,
                text: "Cách đây vài năm thôi".into(),
            },
            LyricLine {
                time_secs: 273.57,
                text: "Câu chuyện thật đẹp".into(),
            },
            LyricLine {
                time_secs: 282.81,
                text: String::new(),
            },
        ];
        assert!(apply_sponsorblock_mv_shift(
            &mut unshifted,
            &segs,
            302.0,
            Some(302.0)
        ));
        assert!((unshifted[0].time_secs - 29.545).abs() < 0.02);
        assert!((unshifted[1].time_secs - 281.895).abs() < 0.02);

        // Already-shifted MV LRC (29.55..291.14s) must NOT be double-shifted!
        assert!(!apply_sponsorblock_mv_shift(
            &mut unshifted,
            &segs,
            302.0,
            Some(302.0)
        ));
        assert!((unshifted[0].time_secs - 29.545).abs() < 0.02);

        // Long cinematic MV intro (360s MV with 54.58s intro [0, 54.578] + outro [347, 360.221],
        // LRCLIB record tagged with duration=361s but unshifted studio timestamps 20.30..283.17s)
        let long_segs = vec![
            OfftopicSegment {
                start: 0.0,
                end: 54.578,
                video_duration: 360.221,
            },
            OfftopicSegment {
                start: 347.0,
                end: 360.221,
                video_duration: 360.221,
            },
        ];
        let mut long_mv = vec![
            LyricLine {
                time_secs: 20.30,
                text: "Anh như thấy quá khứ chúng ta quay về".into(),
            },
            LyricLine {
                time_secs: 271.10,
                text: "Một ngày chúng ta sẽ bình an suốt đời".into(),
            },
            LyricLine {
                time_secs: 283.17,
                text: String::new(),
            },
        ];
        assert!(apply_sponsorblock_mv_shift(
            &mut long_mv,
            &long_segs,
            361.0,
            Some(361.0)
        ));
        assert!((long_mv[0].time_secs - 74.878).abs() < 0.02);
        assert!((long_mv[1].time_secs - 325.678).abs() < 0.02);
        // Must NOT double-shift once aligned!
        assert!(!apply_sponsorblock_mv_shift(
            &mut long_mv,
            &long_segs,
            361.0,
            Some(361.0)
        ));
    }

    #[test]
    fn test_collect_yt_web_video_candidates_and_pick_best() {
        let sample = serde_json::json!({
            "contents": {
                "twoColumnSearchResultsRenderer": {
                    "primaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "itemSectionRenderer": {
                                    "contents": [
                                        {
                                            "videoRenderer": {
                                                "videoId": "cX2uLlc0su4",
                                                "title": { "runs": [{ "text": "HOÀNG DŨNG - ĐOẠN KẾT MỚI | OFFICIAL AUDIO" }] },
                                                "lengthText": { "simpleText": "4:55" }
                                            }
                                        },
                                        {
                                            "videoRenderer": {
                                                "videoId": "I-Y4kN5LXy8",
                                                "title": { "runs": [{ "text": "ĐOẠN KẾT MỚI | OFFICIAL MV | EP 'YÊN' - 3/3" }] },
                                                "lengthText": { "simpleText": "6:01" }
                                            }
                                        },
                                        {
                                            "videoRenderer": {
                                                "videoId": "8n_r-bfiAr0",
                                                "title": { "runs": [{ "text": "NẾU NGÀY ẤY - Soobin Hoàng Sơn [Acoustic Piano Instrumental Beat]" }] },
                                                "lengthText": { "simpleText": "5:02" }
                                            }
                                        },
                                        {
                                            "videoRenderer": {
                                                "videoId": "BMtaUb-E5Uc",
                                                "title": { "runs": [{ "text": "NẾU NGÀY ẤY | SOOBIN HOÀNG SƠN [Official Lyric Video]" }] },
                                                "lengthText": { "simpleText": "5:03" }
                                            }
                                        }
                                    ]
                                }
                            }]
                        }
                    }
                }
            }
        });
        let mut cands = Vec::new();
        collect_yt_web_video_candidates(&sample, &mut cands);
        assert_eq!(cands.len(), 4);

        // Matches the 6:01 Official MV even when SMTC reports the counterpart Piano Version title
        assert_eq!(
            pick_best_yt_video_candidate(
                &cands,
                "Đoạn Kết Mới (Piano Version)",
                "Đoạn Kết Mới",
                "Hoàng Dũng",
                361.0
            )
            .as_deref(),
            Some("I-Y4kN5LXy8")
        );

        // Official Lyric Video (5:03, diff=1s) beats an exact-duration Instrumental Beat (5:02, diff=0s)
        assert_eq!(
            pick_best_yt_video_candidate(
                &cands,
                "NẾU NGÀY ẤY | SOOBIN HOÀNG SƠN [Official Lyric Video]",
                "NẾU NGÀY ẤY",
                "SOOBIN",
                302.0
            )
            .as_deref(),
            Some("BMtaUb-E5Uc")
        );
    }

    #[test]
    #[ignore = "live network check for YouTube search + SponsorBlock alignment"]
    fn live_youtube_mv_alignment_smoke() {
        let mut http = WinHttpClient::new();
        let mut never_cancel = || false;

        let out1 = fetch_synced_lyrics(
            &mut http,
            "Đoạn Kết Mới (Piano Version)",
            "Hoàng Dũng",
            "",
            361.0,
            "Chrome",
            None,
            &mut never_cancel,
        );
        assert!(!out1.lines.is_empty(), "expected lyrics for I-Y4kN5LXy8");
        eprintln!(
            "I-Y4kN5LXy8 first={:.3}s text={:?} count={}",
            out1.lines[0].time_secs,
            out1.lines[0].text,
            out1.lines.len()
        );
        assert!(
            out1.lines[0].time_secs > 70.0 && out1.lines[0].time_secs < 80.0,
            "expected ~74.88s, got {:.3}s",
            out1.lines[0].time_secs
        );

        let out2 = fetch_synced_lyrics(
            &mut http,
            "NẾU NGÀY ẤY | SOOBIN HOÀNG SƠN [Official Lyric Video]",
            "SOOBIN Official",
            "",
            302.0,
            "Chrome",
            None,
            &mut never_cancel,
        );
        assert!(!out2.lines.is_empty(), "expected lyrics for BMtaUb-E5Uc");
        eprintln!(
            "BMtaUb-E5Uc first={:.3}s text={:?} count={}",
            out2.lines[0].time_secs,
            out2.lines[0].text,
            out2.lines.len()
        );
        assert!(
            out2.lines[0].time_secs > 28.0 && out2.lines[0].time_secs < 32.0,
            "expected ~29.55s, got {:.3}s",
            out2.lines[0].time_secs
        );
    }
}
