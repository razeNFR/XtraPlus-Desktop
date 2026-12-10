use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::HashMap;
use url::Url;

static BRAND_AD_TITLE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[A-Za-z][\w .-]{0,40}\|[\w-]{4,}$").unwrap());
static NUMERIC_AD_TITLE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\d{6,}$").unwrap());
static STRONG_AD_ID_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?i)ID="(?:stitched-ad|ad-|preroll-|midroll-)"#).unwrap());
static URI_ATTR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"URI="([^"]+)""#).unwrap());
static DATERANGE_START_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"START-DATE="([^"]+)""#).unwrap());
static DATERANGE_ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"(?:^|,)ID="([^"]+)""#).unwrap());
static DATERANGE_DUR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"(?:^|,)DURATION=([\d.]+)"#).unwrap());
static DATERANGE_PLANNED_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"PLANNED-DURATION=([\d.]+)"#).unwrap());
static DATERANGE_POS_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?i)X-TV-TWITCH-AD-POD-POSITION="?(\d+)"#).unwrap());
static DATERANGE_LEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?i)X-TV-TWITCH-AD-POD-LENGTH="?(\d+)"#).unwrap());
static DATERANGE_ROLL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?i)X-TV-TWITCH-AD-ROLL-TYPE="?([A-Za-z]+)"#).unwrap());
static SUPPRESS_TRUE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?i)SUPPRESS="true""#).unwrap());
static VALUE_TRUE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r#"(?i)VALUE="true""#).unwrap());
static STREAM_SOURCE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?i)X-TV-TWITCH-STREAM-SOURCE="[^"]+""#).unwrap());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentClass {
    Content,
    Ad,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistVerdict {
    Master,
    Empty,
    Clean,
    FullAd,
    PartialAd,
}

#[derive(Debug, Clone)]
pub struct MasterVariant {
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub bandwidth: u64,
    pub frame_rate: f64,
    pub codecs: String,
}

impl MasterVariant {
    pub fn label(&self) -> String {
        if self.height == 0 {
            "Audio".to_string()
        } else if self.frame_rate.is_finite() && self.frame_rate > 0.5 {
            format!("{}p{}", self.height, self.frame_rate.round() as u32)
        } else {
            format!("{}p", self.height)
        }
    }

    pub fn video_codec_family(&self) -> &'static str {
        normalize_video_codec_family(&self.codecs)
    }
}

pub fn normalize_video_codec_family(codecs: &str) -> &'static str {
    for raw in codecs.split(',') {
        let token = raw.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        if token.starts_with("avc1") || token.starts_with("avc3") || token == "h264" {
            return "avc1";
        }
        if token.starts_with("hev1")
            || token.starts_with("hvc1")
            || token == "h265"
            || token == "hevc"
        {
            return "hevc";
        }
        if token.starts_with("av01") || token == "av1" {
            return "av01";
        }
    }
    ""
}

#[derive(Debug, Clone)]
pub struct HlsSegment {
    pub uri: String,
    pub duration_sec: f64,
    pub title: String,
    pub pdt_iso: Option<String>,
    pub pdt_ms: Option<i64>,
    pub map_line: Option<String>,
    pub key_line: Option<String>,
    pub byte_range_line: Option<String>,
    pub has_discontinuity: bool,
    pub class: SegmentClass,
}

#[derive(Debug, Clone)]
pub struct ParsedAdPod {
    pub id: String,
    pub roll_type: Option<String>,
    pub position: u32,
    pub length: u32,
    pub start_wall_ms: Option<i64>,
    pub end_wall_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ParsedMediaPlaylist {
    pub verdict: PlaylistVerdict,
    pub header_lines: Vec<String>,
    pub target_duration: u32,
    pub media_sequence: u64,
    pub discontinuity_sequence: u64,
    pub segments: Vec<HlsSegment>,
    pub prefetch_lines: Vec<String>,
    pub active_map_line: Option<String>,
    pub prefetch_ad_count: usize,
    pub has_active_ad_at_live_edge: bool,
    pub any_ad: bool,
}

impl ParsedMediaPlaylist {
    pub fn has_prefetch_ad(&self) -> bool {
        self.prefetch_ad_count > 0
    }

    /// Exact port of XtraPlus `ParsedPlaylist::cleanTailOnly()` — returns trailing clean segments after the last ad.
    pub fn clean_tail_only(&self) -> Self {
        let Some(last_ad_idx) = self.segments.iter().rposition(|s| s.class == SegmentClass::Ad) else {
            return self.clone();
        };
        let tail = self.segments[last_ad_idx + 1..].to_vec();
        Self {
            verdict: if tail.is_empty() {
                PlaylistVerdict::Empty
            } else {
                PlaylistVerdict::Clean
            },
            header_lines: self.header_lines.clone(),
            target_duration: self.target_duration,
            media_sequence: self.media_sequence + (last_ad_idx + 1) as u64,
            discontinuity_sequence: self.discontinuity_sequence,
            segments: tail,
            prefetch_lines: Vec::new(),
            active_map_line: self.active_map_line.clone(),
            prefetch_ad_count: 0,
            has_active_ad_at_live_edge: false,
            any_ad: false,
        }
    }
}

pub fn resolve_url(base: &str, relative: &str) -> String {
    if relative.starts_with("http://") || relative.starts_with("https://") {
        return relative.to_string();
    }
    Url::parse(base)
        .and_then(|b| b.join(relative))
        .map(|u| u.to_string())
        .unwrap_or_else(|_| relative.to_string())
}

pub fn absolutize_uri_attribute(base_url: &str, line: &str) -> String {
    URI_ATTR_RE
        .replace(line, |caps: &regex::Captures| {
            let abs = resolve_url(base_url, &caps[1]);
            format!("URI=\"{abs}\"")
        })
        .into_owned()
}

pub fn parse_iso_ms(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

pub fn format_iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default()
}

/// Filters portrait/vertical variants (exact port of `TvShadowAdblock.filterMasterAndExtractVariants`).
pub fn filter_master_portrait_and_variants(
    master_url: &str,
    master_text: &str,
) -> (String, Vec<MasterVariant>) {
    let lines: Vec<&str> = master_text.lines().collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut variants = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT-X-STREAM-INF:") {
            let url_line = lines.get(i + 1).map(|s| s.trim()).unwrap_or("");
            let (w, h) = parse_resolution(trimmed);
            let is_portrait = (w > 0 && h > w) || trimmed.to_ascii_lowercase().contains("portrait");
            if !is_portrait && !url_line.is_empty() && !url_line.starts_with('#') {
                out.push(line);
                out.push(url_line);
                variants.push(MasterVariant {
                    url: resolve_url(master_url, url_line),
                    width: w,
                    height: h,
                    bandwidth: parse_u64_attr(trimmed, "BANDWIDTH="),
                    frame_rate: parse_f64_attr(trimmed, "FRAME-RATE="),
                    codecs: parse_quoted_attr(trimmed, "CODECS="),
                });
            }
            i += 2;
            continue;
        }
        if trimmed.starts_with("#EXT-X-MEDIA:") && trimmed.to_ascii_lowercase().contains("portrait") {
            i += 1;
            continue;
        }
        out.push(line);
        i += 1;
    }
    (out.join("\n"), variants)
}

/// Extracts Twitch's native `audio_only` variant from a master playlist and emits a pure audio-only
/// HLS master (no `RESOLUTION`, no `VIDEO="audio_only"`, no `#EXT-X-MEDIA:TYPE=VIDEO`) so hls.js / MSE
/// allocates ONLY an AAC audio SourceBuffer with 0% GPU video decoding!
pub fn extract_audio_only_master(
    master_url: &str,
    master_text: &str,
) -> Option<(String, Vec<MasterVariant>)> {
    let lines: Vec<&str> = master_text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with("#EXT-X-STREAM-INF:") {
            let url_line = lines.get(i + 1).map(|s| s.trim()).unwrap_or("");
            let (w, h) = parse_resolution(trimmed);
            let is_audio_only = trimmed.contains("VIDEO=\"audio_only\"")
                || trimmed.to_ascii_lowercase().contains("name=\"audio only\"")
                || (w == 0 && h == 0 && !trimmed.contains("RESOLUTION="));
            if is_audio_only && !url_line.is_empty() && !url_line.starts_with('#') {
                let abs = resolve_url(master_url, url_line);
                let bw = parse_u64_attr(trimmed, "BANDWIDTH=").max(64_000);
                let raw_codecs = parse_quoted_attr(trimmed, "CODECS=");
                let audio_codec = raw_codecs
                    .split(',')
                    .map(|c| c.trim())
                    .find(|c| {
                        let lc = c.to_ascii_lowercase();
                        lc.starts_with("mp4a") || lc.starts_with("opus") || lc.starts_with("ac-3")
                    })
                    .unwrap_or("mp4a.40.2")
                    .to_string();
                let master = format!(
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH={bw},CODECS=\"{audio_codec}\"\n{abs}\n"
                );
                let variant = MasterVariant {
                    url: abs,
                    width: 0,
                    height: 0,
                    bandwidth: bw,
                    frame_rate: 0.0,
                    codecs: audio_codec,
                };
                return Some((master, vec![variant]));
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    None
}

/// Keeps only `#EXT-X-STREAM-INF` variants matching `codec_family` (e.g. `"avc1"`), exact port of `TvShadowAdblock.kt:280`.
pub fn filter_master_to_codec_family(master_text: &str, codec_family: &str) -> String {
    let lines: Vec<&str> = master_text.lines().collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut kept = 0usize;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT-X-STREAM-INF:") {
            let url_line = lines.get(i + 1).copied();
            let fam = normalize_video_codec_family(&parse_quoted_attr(trimmed, "CODECS="));
            if fam.is_empty() || fam == codec_family {
                out.push(line);
                if let Some(u) = url_line {
                    out.push(u);
                }
                kept += 1;
            }
            i += 2;
            continue;
        }
        out.push(line);
        i += 1;
    }
    if kept > 0 {
        out.join("\n")
    } else {
        master_text.to_string()
    }
}

/// Strips `CAN-SKIP-UNTIL` / `CAN-SKIP-DATERANGES` from `#EXT-X-SERVER-CONTROL` on passthrough playlists
/// so full playlists (with `#EXT-X-PROGRAM-DATE-TIME` and `#EXT-X-MAP` intact) are always requested.
/// Exact port of `TvShadowAdblock.disableDeltaSkipping`.
pub fn disable_delta_skipping(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("can-skip-until") && !lower.contains("can-skip-dateranges") {
        return text.to_string();
    }
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed
            .to_ascii_uppercase()
            .starts_with("#EXT-X-SERVER-CONTROL:")
        {
            if let Some(colon) = trimmed.find(':') {
                let prefix = &trimmed[..=colon];
                let attrs = split_attributes_respecting_quotes(&trimmed[colon + 1..]);
                let kept: Vec<String> = attrs
                    .into_iter()
                    .filter(|a| {
                        let k = a.split('=').next().unwrap_or("").trim().to_ascii_uppercase();
                        k != "CAN-SKIP-UNTIL" && k != "CAN-SKIP-DATERANGES"
                    })
                    .collect();
                if !kept.is_empty() {
                    out.push(format!("{prefix}{}", kept.join(",")));
                }
            }
        } else {
            out.push(line.to_string());
        }
    }
    let mut joined = out.join("\n");
    if text.ends_with('\n') && !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

fn is_segment_scoped_tag(trimmed: &str) -> bool {
    trimmed.starts_with("#EXTINF:")
        || (trimmed.starts_with("#EXT-X-DISCONTINUITY")
            && !trimmed.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE"))
        || trimmed.starts_with("#EXT-X-PROGRAM-DATE-TIME:")
        || trimmed.starts_with("#EXT-X-KEY:")
        || trimmed.starts_with("#EXT-X-MAP:")
        || trimmed.starts_with("#EXT-X-BYTERANGE:")
}

fn clean_header_line(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("#EXT-X-START")
        || trimmed.starts_with("#EXT-X-SKIP")
        || trimmed.starts_with("#EXT-X-SERVER-CONTROL")
        || trimmed.starts_with("#EXT-X-PART-INF")
        || trimmed.starts_with("#EXT-X-PART:")
        || trimmed.starts_with("#EXT-X-PRELOAD-HINT")
        || trimmed.starts_with("#EXT-X-RENDITION-REPORT")
    {
        return None;
    }
    if trimmed.starts_with("#EXT-X-DATERANGE:") {
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("stitched-ad")
            || lower.contains("twitch-stitched-ad")
            || lower.contains("x-tv-twitch-ad-")
            || STRONG_AD_ID_RE.is_match(trimmed)
        {
            return None;
        }
    }
    let mut cleaned = raw.to_string();
    if cleaned.to_ascii_lowercase().contains("suppress=\"true\"") {
        cleaned = SUPPRESS_TRUE_RE
            .replace_all(&cleaned, "SUPPRESS=\"false\"")
            .into_owned();
    }
    if cleaned.to_ascii_lowercase().contains("data-id=\"suppress\"")
        && cleaned.to_ascii_lowercase().contains("value=\"true\"")
    {
        cleaned = VALUE_TRUE_RE
            .replace_all(&cleaned, "VALUE=\"false\"")
            .into_owned();
    }
    if cleaned
        .to_ascii_lowercase()
        .contains("x-tv-twitch-stream-source")
    {
        cleaned = STREAM_SOURCE_RE
            .replace_all(&cleaned, "X-TV-TWITCH-STREAM-SOURCE=\"live\"")
            .into_owned();
    }
    Some(cleaned)
}

fn parse_ad_daterange_window(trimmed: &str) -> Option<(i64, i64)> {
    let lower = trimmed.to_ascii_lowercase();
    let is_ad = lower.contains("stitched-ad")
        || lower.contains("twitch-stitched-ad")
        || lower.contains("x-tv-twitch-ad-")
        || STRONG_AD_ID_RE.is_match(trimmed);
    if !is_ad {
        return None;
    }
    let body = trimmed.strip_prefix("#EXT-X-DATERANGE:")?;
    let attrs = split_attributes_respecting_quotes(body);
    let mut start_ms: Option<i64> = None;
    let mut end_ms: Option<i64> = None;
    let mut dur_sec: Option<f64> = None;
    let mut planned_sec: Option<f64> = None;
    for attr in attrs {
        let Some((k, v)) = attr.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_uppercase();
        let val = v.trim().trim_matches('"');
        match key.as_str() {
            "START-DATE" => start_ms = parse_iso_ms(val),
            "END-DATE" => end_ms = parse_iso_ms(val),
            "DURATION" => dur_sec = val.parse::<f64>().ok(),
            "PLANNED-DURATION" => planned_sec = val.parse::<f64>().ok(),
            _ => {}
        }
    }
    let start = start_ms?;
    let end = end_ms
        .or_else(|| {
            dur_sec
                .filter(|&d| d > 0.0)
                .map(|d| start + (d * 1000.0).round() as i64)
        })
        .or_else(|| {
            planned_sec
                .filter(|&d| d > 0.0)
                .map(|d| start + (d * 1000.0).round() as i64)
        })?;
    if end > start {
        Some((start, end))
    } else {
        None
    }
}

/// Exact port of `TvShadowAdblock.parseAndClassifyMediaPlaylist`.
pub fn parse_media_playlist(base_url: &str, text: &str) -> ParsedMediaPlaylist {
    if text.contains("#EXT-X-STREAM-INF:") {
        return ParsedMediaPlaylist {
            verdict: PlaylistVerdict::Master,
            header_lines: Vec::new(),
            target_duration: 2,
            media_sequence: 0,
            discontinuity_sequence: 0,
            segments: Vec::new(),
            prefetch_lines: Vec::new(),
            active_map_line: None,
            prefetch_ad_count: 0,
            has_active_ad_at_live_edge: false,
            any_ad: false,
        };
    }

    let lines: Vec<&str> = text.lines().collect();
    let mut header_lines: Vec<String> = Vec::with_capacity(16);
    let mut prefetch_lines: Vec<String> = Vec::with_capacity(4);
    let mut segments: Vec<HlsSegment> = Vec::with_capacity(24);

    let mut target_duration = 2u32;
    let mut media_sequence = 0u64;
    let mut discontinuity_sequence = 0u64;
    let mut stream_source_not_live = false;
    let mut active_map_line: Option<String> = None;
    let mut active_key_line: Option<String> = None;
    let mut in_segments = false;

    let mut cur_duration = 2.0f64;
    let mut cur_title = String::new();
    let mut cur_pdt_iso: Option<String> = None;
    let mut cur_pdt_ms: Option<i64> = None;
    let mut cur_byte_range: Option<String> = None;
    let mut cur_disc = false;
    let mut cur_tags: Vec<String> = Vec::with_capacity(6);

    // Pass 1: collect all ad DATERANGE time windows across the entire playlist
    let mut ad_date_ranges: Vec<(i64, i64)> = Vec::with_capacity(4);
    for raw in &lines {
        let trimmed = raw.trim();
        if trimmed.starts_with("#EXT-X-DATERANGE:") {
            if let Some(w) = parse_ad_daterange_window(trimmed) {
                ad_date_ranges.push(w);
            }
        }
    }

    let mut last_pdt_ms: Option<i64> = None;
    let mut elapsed_since_pdt_ms: f64 = 0.0;
    let mut prefetch_ad_count = 0usize;

    for raw in &lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(pref_uri_raw) = trimmed.strip_prefix("#EXT-X-TWITCH-PREFETCH:") {
            let pref_uri = pref_uri_raw.trim();
            if !pref_uri.is_empty() {
                let abs_pref = resolve_url(base_url, pref_uri);
                let pref_pdt_ms = last_pdt_ms.map(|b| b + elapsed_since_pdt_ms.round() as i64);
                elapsed_since_pdt_ms += 2000.0;
                let pref_mid_ms = pref_pdt_ms.map(|p| p + 1000);
                let pref_in_ad = pref_pdt_ms.map_or(false, |p| {
                    ad_date_ranges.iter().any(|&(s, e)| {
                        (p >= s && p < e) || pref_mid_ms.map_or(false, |m| m >= s && m < e)
                    })
                });
                let lp = abs_pref.to_ascii_lowercase();
                let pref_uri_ad = lp.contains("/stitched/")
                    || lp.contains("amazon-adsystem")
                    || lp.contains("/ad/")
                    || lp.contains("/ads/")
                    || lp.contains("adsegment");
                if pref_in_ad || pref_uri_ad {
                    prefetch_ad_count += 1;
                }
                prefetch_lines.push(format!("#EXT-X-TWITCH-PREFETCH:{abs_pref}"));
            }
            continue;
        }

        if trimmed
            .to_ascii_lowercase()
            .contains("x-tv-twitch-stream-source")
        {
            let lower = trimmed.to_ascii_lowercase();
            let is_live = lower.contains("x-tv-twitch-stream-source=\"live\"")
                || lower.contains("x-tv-twitch-stream-source=live");
            stream_source_not_live = !is_live;
        }

        if !in_segments && !is_segment_scoped_tag(trimmed) {
            if let Some(rest) = trimmed.strip_prefix("#EXT-X-TARGETDURATION:") {
                target_duration = rest.trim().parse().unwrap_or(2);
                header_lines.push(trimmed.to_string());
            } else if let Some(rest) = trimmed.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                media_sequence = rest.trim().parse().unwrap_or(0);
            } else if let Some(rest) = trimmed.strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:") {
                discontinuity_sequence = rest.trim().parse().unwrap_or(0);
            } else if trimmed.starts_with("#EXT-X-START") || trimmed.starts_with("#EXT-X-SKIP:") {
                // skip
            } else if let Some(cleaned) = clean_header_line(raw) {
                header_lines.push(cleaned);
            }
            continue;
        }

        in_segments = true;
        if trimmed.starts_with('#') {
            if let Some(after) = trimmed.strip_prefix("#EXTINF:") {
                if let Some((d, t)) = after.split_once(',') {
                    cur_duration = d.trim().parse::<f64>().ok().filter(|&v| v > 0.0).unwrap_or(2.0);
                    cur_title = t.trim().to_string();
                } else {
                    cur_duration = after.trim().parse::<f64>().ok().filter(|&v| v > 0.0).unwrap_or(2.0);
                    cur_title.clear();
                }
            } else if let Some(iso) = trimmed.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
                let iso_t = iso.trim().to_string();
                if let Some(ms) = parse_iso_ms(&iso_t) {
                    cur_pdt_ms = Some(ms);
                    last_pdt_ms = Some(ms);
                    elapsed_since_pdt_ms = 0.0;
                }
                cur_pdt_iso = Some(iso_t);
            } else if trimmed.starts_with("#EXT-X-MAP:") {
                let abs_map = absolutize_uri_attribute(base_url, trimmed);
                active_map_line = Some(abs_map.clone());
                cur_tags.push(abs_map);
            } else if trimmed.starts_with("#EXT-X-KEY:") {
                let abs_key = absolutize_uri_attribute(base_url, trimmed);
                active_key_line = Some(abs_key.clone());
                cur_tags.push(abs_key);
            } else if trimmed.starts_with("#EXT-X-BYTERANGE:") {
                cur_byte_range = Some(trimmed.to_string());
            } else if trimmed == "#EXT-X-DISCONTINUITY" {
                cur_disc = true;
            } else if trimmed.starts_with("#EXT-X-PART:")
                || trimmed.starts_with("#EXT-X-PRELOAD-HINT:")
                || trimmed.starts_with("#EXT-X-RENDITION-REPORT:")
                || trimmed.starts_with("#EXT-X-SKIP:")
            {
                // skip LL-HLS partial tags
            } else {
                cur_tags.push(trimmed.to_string());
            }
        } else {
            let abs_uri = resolve_url(base_url, trimmed);
            let seg_pdt_ms = cur_pdt_ms
                .or_else(|| last_pdt_ms.map(|b| b + elapsed_since_pdt_ms.round() as i64));
            let seg_dur_ms = ((cur_duration * 1000.0).round() as i64).max(1);
            elapsed_since_pdt_ms += cur_duration * 1000.0;
            let seg_mid_ms = seg_pdt_ms.map(|p| p + seg_dur_ms / 2);
            let in_ad_range = seg_pdt_ms.map_or(false, |p| {
                ad_date_ranges.iter().any(|&(s, e)| {
                    (p >= s && p < e) || seg_mid_ms.map_or(false, |m| m >= s && m < e)
                })
            });
            let seg_class = classify_segment(
                &cur_title,
                &abs_uri,
                &cur_tags,
                stream_source_not_live,
                in_ad_range,
            );
            segments.push(HlsSegment {
                uri: abs_uri,
                duration_sec: cur_duration,
                title: std::mem::take(&mut cur_title),
                pdt_iso: cur_pdt_iso.take(),
                pdt_ms: seg_pdt_ms,
                map_line: active_map_line.clone(),
                key_line: active_key_line.clone(),
                byte_range_line: cur_byte_range.take(),
                has_discontinuity: cur_disc,
                class: seg_class,
            });
            cur_duration = 2.0;
            cur_pdt_ms = None;
            cur_disc = false;
            cur_tags.clear();
        }
    }

    let any_ad = segments.iter().any(|s| s.class == SegmentClass::Ad);
    let verdict = if segments.is_empty() {
        PlaylistVerdict::Empty
    } else if !any_ad {
        PlaylistVerdict::Clean
    } else if segments.iter().all(|s| s.class == SegmentClass::Ad) {
        PlaylistVerdict::FullAd
    } else {
        PlaylistVerdict::PartialAd
    };

    let has_active_ad_at_live_edge = prefetch_ad_count > 0
        || verdict == PlaylistVerdict::FullAd
        || (verdict == PlaylistVerdict::PartialAd
            && segments
                .last()
                .map(|s| s.class == SegmentClass::Ad)
                .unwrap_or(false));

    ParsedMediaPlaylist {
        verdict,
        header_lines,
        target_duration,
        media_sequence,
        discontinuity_sequence,
        segments,
        prefetch_lines,
        active_map_line,
        prefetch_ad_count,
        has_active_ad_at_live_edge,
        any_ad,
    }
}

fn classify_segment(
    title: &str,
    uri: &str,
    tags: &[String],
    stream_source_not_live: bool,
    in_ad_daterange: bool,
) -> SegmentClass {
    let strong_content = title.eq_ignore_ascii_case("live");
    let title_prefix = title.split('|').next().unwrap_or("").trim();
    let known_ad_brand = title_prefix.eq_ignore_ascii_case("Amazon")
        || title_prefix.eq_ignore_ascii_case("Adform")
        || title_prefix.eq_ignore_ascii_case("DCM");
    let mut strong_ad =
        in_ad_daterange || known_ad_brand || BRAND_AD_TITLE_RE.is_match(title);
    if !strong_ad {
        for tag in tags {
            let tl = tag.to_ascii_lowercase();
            if tl.contains("twitch-stitched-ad")
                || tl.contains("stitched-ad")
                || tl.contains("twitch-ad-quartile")
                || tl.contains("x-tv-twitch-ad-")
                || STRONG_AD_ID_RE.is_match(tag)
            {
                strong_ad = true;
                break;
            }
        }
    }
    let ul = uri.to_ascii_lowercase();
    let medium_ad = NUMERIC_AD_TITLE_RE.is_match(title)
        || ul.contains("/stitched/")
        || ul.contains("amazon-adsystem")
        || ul.contains("/ad/")
        || ul.contains("/ads/")
        || ul.contains("adsegment")
        || (stream_source_not_live && !strong_content);

    if strong_ad {
        SegmentClass::Ad
    } else if strong_content {
        SegmentClass::Content
    } else if medium_ad {
        SegmentClass::Ad
    } else {
        SegmentClass::Unknown
    }
}

/// Exact port of `TvShadowAdblock.parseAdPodMetadata` (with persistent `ad_times_cache` per ad ID
/// so countdown & progress bar tick smoothly from 0% -> 100%).
pub fn parse_ad_pod_metadata(
    playlist_text: &str,
    live_edge_ms: Option<i64>,
    now_wall_ms: i64,
    ad_times_cache: &mut HashMap<String, (i64, i64)>,
) -> Option<ParsedAdPod> {
    let mut current_id: Option<String> = None;
    let mut current_start: Option<i64> = None;
    let mut current_duration: Option<f64> = None;
    let mut current_position: Option<u32> = None;
    let mut current_length: Option<u32> = None;
    let mut current_roll: Option<String> = None;
    let mut current_is_stitched = false;

    for raw in playlist_text.lines() {
        let tag = raw.trim();
        let lower = tag.to_ascii_lowercase();
        if !tag.starts_with("#EXT-X-DATERANGE")
            || (!lower.contains("stitched") && !lower.contains("x-tv-twitch-ad-"))
        {
            continue;
        }
        let body = tag.strip_prefix("#EXT-X-DATERANGE:").unwrap_or("");
        let is_stitched = lower.contains("stitched");
        let start = DATERANGE_START_RE
            .captures(body)
            .and_then(|c| parse_iso_ms(&c[1]));
        let duration = DATERANGE_DUR_RE
            .captures(body)
            .and_then(|c| c[1].parse::<f64>().ok())
            .or_else(|| {
                DATERANGE_PLANNED_RE
                    .captures(body)
                    .and_then(|c| c[1].parse::<f64>().ok())
            });
        let position = DATERANGE_POS_RE
            .captures(body)
            .and_then(|c| c[1].parse::<u32>().ok());
        let length = DATERANGE_LEN_RE
            .captures(body)
            .and_then(|c| c[1].parse::<u32>().ok());
        let roll = DATERANGE_ROLL_RE.captures(body).and_then(|c| {
            let r = c[1].to_ascii_lowercase();
            if r.contains("pre") {
                Some("preroll".to_string())
            } else if r.contains("mid") {
                Some("midroll".to_string())
            } else {
                None
            }
        });
        if roll.is_some() && current_roll.is_none() {
            current_roll = roll.clone();
        }
        let has_timing_or_pod = duration.is_some() || length.is_some() || position.is_some();
        if !is_stitched && current_is_stitched && !has_timing_or_pod {
            continue;
        }
        let prefer = if current_id.is_none() {
            true
        } else if is_stitched && !current_is_stitched {
            true
        } else if !is_stitched && current_is_stitched {
            false
        } else if let Some(s) = start {
            if current_start.map_or(true, |cs| s > cs) {
                has_timing_or_pod || current_duration.is_none()
            } else if current_start == Some(s) && current_duration.is_none() && duration.is_some() {
                true
            } else {
                false
            }
        } else {
            false
        };
        if prefer {
            current_id = Some(
                DATERANGE_ID_RE
                    .captures(body)
                    .map(|c| c[1].to_string())
                    .unwrap_or_else(|| tag.to_string()),
            );
            current_is_stitched = is_stitched;
            if start.is_some() {
                current_start = start;
            }
            if duration.is_some() {
                current_duration = duration;
            }
            if position.is_some() {
                current_position = position;
            }
            if length.is_some() {
                current_length = length;
            }
            if roll.is_some() {
                current_roll = roll;
            }
        }
    }

    let id = current_id?;
    let position = current_position.map(|p| p + 1).unwrap_or(0);
    let length = current_length.filter(|&l| l > 0).unwrap_or(0);
    let times = match (current_start, current_duration) {
        (Some(start), Some(dur)) if dur > 0.0 => {
            let entry = *ad_times_cache.entry(id.clone()).or_insert_with(|| {
                let elapsed = live_edge_ms
                    .map(|le| ((le - start) as f64 / 1000.0).clamp(0.0, dur))
                    .unwrap_or(0.0);
                let end = now_wall_ms + ((dur - elapsed) * 1000.0) as i64;
                (end - (dur * 1000.0) as i64, end)
            });
            Some(entry)
        }
        _ => None,
    };

    Some(ParsedAdPod {
        id,
        roll_type: current_roll,
        position,
        length,
        start_wall_ms: times.map(|t| t.0),
        end_wall_ms: times.map(|t| t.1),
    })
}

/// Keeps only the latest `max_segments` segments on growing live VOD playlists (for Multi-Stream/PiP).
pub fn apply_sliding_window(playlist_text: &str, max_segments: usize) -> String {
    let mut header = Vec::new();
    let mut seg_blocks: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut media_seq: u64 = 0;
    let mut saw_seg = false;

    for line in playlist_text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_seq = rest.trim().parse().unwrap_or(0);
            continue;
        }
        if !saw_seg
            && !trimmed.starts_with("#EXTINF:")
            && !trimmed.starts_with("#EXT-X-PROGRAM-DATE-TIME:")
            && !trimmed.starts_with("#EXT-X-DISCONTINUITY")
        {
            header.push(line);
            continue;
        }
        saw_seg = true;
        current.push(line);
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            seg_blocks.push(std::mem::take(&mut current));
        }
    }

    if seg_blocks.len() <= max_segments {
        return playlist_text.to_string();
    }
    let drop_count = seg_blocks.len() - max_segments;
    let kept = &seg_blocks[drop_count..];

    let mut out = String::new();
    for h in header {
        out.push_str(h);
        out.push('\n');
    }
    out.push_str(&format!(
        "#EXT-X-MEDIA-SEQUENCE:{}\n",
        media_seq + drop_count as u64
    ));
    for blk in kept {
        for l in blk {
            out.push_str(l);
            out.push('\n');
        }
    }
    out
}

fn split_attributes_respecting_quotes(input: &str) -> Vec<String> {
    let mut res = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        }
        if ch == ',' && !in_quotes {
            res.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        res.push(cur);
    }
    res
}

fn parse_resolution(line: &str) -> (u32, u32) {
    let Some(idx) = line.find("RESOLUTION=") else {
        return (0, 0);
    };
    let rest = &line[idx + 11..];
    let token = rest.split(',').next().unwrap_or("");
    let mut parts = token.split('x');
    let w = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let h = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (w, h)
}

fn parse_u64_attr(line: &str, key: &str) -> u64 {
    let Some(idx) = line.find(key) else { return 0 };
    line[idx + key.len()..]
        .split(',')
        .next()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn parse_f64_attr(line: &str, key: &str) -> f64 {
    let Some(idx) = line.find(key) else { return 0.0 };
    line[idx + key.len()..]
        .split(',')
        .next()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0.0)
}

fn parse_quoted_attr(line: &str, key: &str) -> String {
    let Some(idx) = line.find(key) else {
        return String::new();
    };
    let rest = &line[idx + key.len()..];
    if let Some(after_q) = rest.strip_prefix('"') {
        after_q.split('"').next().unwrap_or("").to_string()
    } else {
        rest.split(',').next().unwrap_or("").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_stitched_ads_and_filters_portrait() {
        let master = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,FRAME-RATE=60.000,CODECS=\"avc1.64002A\"\n\
https://cdn.example/1080p60.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=720x1280,FRAME-RATE=60.000,CODECS=\"avc1.640020\"\n\
https://cdn.example/portrait.m3u8\n";
        let (filtered, variants) =
            filter_master_portrait_and_variants("https://usher.ttvnw.net/master.m3u8", master);
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].label(), "1080p60");
        assert_eq!(variants[0].video_codec_family(), "avc1");
        assert!(!filtered.contains("portrait.m3u8"));

        let media = "#EXTM3U\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:100\n\
#EXT-X-PROGRAM-DATE-TIME:2026-12-07T08:00:00.000Z\n\
#EXT-X-DATERANGE:ID=\"stitched-ad-123\",CLASS=\"twitch-stitched-ad\",START-DATE=\"2026-12-07T08:00:00.000Z\",DURATION=30.0,X-TV-TWITCH-AD-POD-POSITION=\"0\",X-TV-TWITCH-AD-POD-LENGTH=\"2\",X-TV-TWITCH-AD-ROLL-TYPE=\"MIDROLL\"\n\
#EXTINF:2.000,Amazon|abcd1234\n\
https://cdn.example/ad_1.ts\n";
        let parsed = parse_media_playlist("https://cdn.example/1080p60.m3u8", media);
        assert!(parsed.any_ad);
        assert!(parsed.has_active_ad_at_live_edge);
        assert_eq!(parsed.verdict, PlaylistVerdict::FullAd);
        assert_eq!(parsed.segments[0].class, SegmentClass::Ad);

        let mut cache = HashMap::new();
        let pod = parse_ad_pod_metadata(media, Some(parse_iso_ms("2026-12-07T08:00:05.000Z").unwrap()), 1_700_000_000_000, &mut cache).unwrap();
        assert_eq!(pod.position, 1);
        assert_eq!(pod.length, 2);
        assert_eq!(pod.roll_type.as_deref(), Some("midroll"));
    }

    #[test]
    fn extracts_pure_audio_only_master_without_video_tags() {
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"1080p60\",NAME=\"1080p60 (source)\",AUTOSELECT=YES,DEFAULT=YES\n\
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,FRAME-RATE=60.000,CODECS=\"avc1.64002A,mp4a.40.2\",VIDEO=\"1080p60\"\n\
https://cdn.example/1080p60.m3u8\n\
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"audio_only\",NAME=\"audio_only\",AUTOSELECT=NO,DEFAULT=NO\n\
#EXT-X-STREAM-INF:BANDWIDTH=183000,CODECS=\"mp4a.40.2\",VIDEO=\"audio_only\"\n\
https://cdn.example/audio_only.m3u8\n";
        let (audio_master, vars) =
            extract_audio_only_master("https://usher.ttvnw.net/master.m3u8", master).unwrap();
        assert_eq!(vars.len(), 1);
        assert_eq!(vars[0].height, 0);
        assert_eq!(vars[0].label(), "Audio");
        assert_eq!(vars[0].codecs, "mp4a.40.2");
        assert!(audio_master.contains("CODECS=\"mp4a.40.2\""));
        assert!(!audio_master.contains("VIDEO=\"audio_only\""));
        assert!(!audio_master.contains("RESOLUTION="));
        assert!(audio_master.contains("https://cdn.example/audio_only.m3u8"));
    }
}
