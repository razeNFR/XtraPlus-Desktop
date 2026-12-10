use once_cell::sync::Lazy;
use parking_lot::RwLock;
use regex::Regex;
use reqwest::Client;
use std::collections::HashMap;
use std::time::Duration;
use xtra_core::VodAudioState;

use crate::m3u8::resolve_url;

static MUTED_SEG_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^(.*/)?(\d+)-muted\.(mp4|m4s|ts)(\?.*)?$").unwrap());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryMode {
    Unmuted,
    Plain,
    Muted,
}

pub struct VodAudioSession {
    cache: RwLock<HashMap<String, RecoveryMode>>,
}

impl VodAudioSession {
    pub fn new() -> Self {
        Self {
            cache: RwLock::new(HashMap::new()),
        }
    }
}

struct MutedSeg {
    line_idx: usize,
    prefix: String,
    number: String,
    ext: String,
    query: String,
    start_ms: u64,
    end_ms: u64,
}

impl MutedSeg {
    fn key(&self) -> String {
        format!("{}{}.{}", self.prefix, self.number, self.ext)
    }

    fn url_for(&self, mode: RecoveryMode) -> String {
        match mode {
            RecoveryMode::Unmuted => format!("{}{}-unmuted.{}{}", self.prefix, self.number, self.ext, self.query),
            RecoveryMode::Plain => format!("{}{}.{}{}", self.prefix, self.number, self.ext, self.query),
            RecoveryMode::Muted => format!("{}{}-muted.{}{}", self.prefix, self.number, self.ext, self.query),
        }
    }
}

/// Port of XtraPlus `TvVodAudioRecovery`:
/// Probes `N-unmuted.<ext>` then plain `N.<ext>` on CloudFront (representative probing per muted range)
/// and returns the rewritten playlist + green/red seekbar ranges.
pub async fn process_vod_playlist(
    session: &VodAudioSession,
    http: &Client,
    playlist_url: &str,
    playlist_text: &str,
) -> (String, VodAudioState) {
    let mut lines: Vec<String> = playlist_text.lines().map(String::from).collect();
    let mut muted_segs = Vec::new();
    let mut cursor_ms = 0u64;
    let mut last_dur_ms = 10_000u64;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("#EXTINF:") {
            let secs: f64 = rest.split(',').next().unwrap_or("10.0").trim().parse().unwrap_or(10.0);
            last_dur_ms = (secs * 1000.0).round() as u64;
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            let start_ms = cursor_ms;
            let end_ms = cursor_ms + last_dur_ms;
            cursor_ms = end_ms;

            if let Some(caps) = MUTED_SEG_RE.captures(trimmed) {
                muted_segs.push(MutedSeg {
                    line_idx: idx,
                    prefix: caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string(),
                    number: caps[2].to_string(),
                    ext: caps[3].to_string(),
                    query: caps.get(4).map(|m| m.as_str()).unwrap_or("").to_string(),
                    start_ms,
                    end_ms,
                });
            }
        }
    }

    if muted_segs.is_empty() {
        return (playlist_text.to_string(), VodAudioState::default());
    }

    // Group contiguous muted segments into ranges and probe 1..3 representative points per range
    let mut ranges: Vec<Vec<usize>> = Vec::new();
    for (i, seg) in muted_segs.iter().enumerate() {
        let append = ranges
            .last()
            .and_then(|r| r.last())
            .map(|&prev_i| seg.start_ms.saturating_sub(muted_segs[prev_i].end_ms) <= 1500)
            .unwrap_or(false);
        if append {
            ranges.last_mut().unwrap().push(i);
        } else {
            ranges.push(vec![i]);
        }
    }

    for range_indices in &ranges {
        let first_key = muted_segs[range_indices[0]].key();
        let cached = session.cache.read().get(&first_key).copied();
        let mode = match cached {
            Some(m) => m,
            None => {
                // Probe start / mid / end representatives in parallel
                let rep_indices: Vec<usize> = if range_indices.len() <= 2 {
                    range_indices.clone()
                } else {
                    vec![
                        range_indices[0],
                        range_indices[range_indices.len() / 2],
                        *range_indices.last().unwrap(),
                    ]
                };
                let mut futs = Vec::new();
                for &ri in &rep_indices {
                    let seg = &muted_segs[ri];
                    let u_unmuted = resolve_url(playlist_url, &seg.url_for(RecoveryMode::Unmuted));
                    let u_plain = resolve_url(playlist_url, &seg.url_for(RecoveryMode::Plain));
                    let c = http.clone();
                    futs.push(async move { probe_segment(&c, &u_unmuted, &u_plain).await });
                }
                let modes = futures_util::future::join_all(futs).await;
                let decided = modes
                    .iter()
                    .find(|&&m| m == RecoveryMode::Unmuted)
                    .or_else(|| modes.iter().find(|&&m| m == RecoveryMode::Plain))
                    .copied()
                    .unwrap_or(RecoveryMode::Muted);

                let mut w = session.cache.write();
                for &ri in range_indices {
                    w.insert(muted_segs[ri].key(), decided);
                }
                decided
            }
        };

        if mode != RecoveryMode::Muted {
            for &ri in range_indices {
                let seg = &muted_segs[ri];
                lines[seg.line_idx] = resolve_url(playlist_url, &seg.url_for(mode));
            }
        }
    }

    let cache_read = session.cache.read();
    let mut recovered_raw = Vec::new();
    let mut muted_raw = Vec::new();
    for seg in &muted_segs {
        let m = cache_read.get(&seg.key()).copied().unwrap_or(RecoveryMode::Muted);
        if m != RecoveryMode::Muted {
            recovered_raw.push((seg.start_ms, seg.end_ms));
        } else {
            muted_raw.push((seg.start_ms, seg.end_ms));
        }
    }
    let recovered_ranges = merge_ranges(recovered_raw);
    let muted_ranges = merge_ranges(muted_raw);
    let recovered_duration_ms = recovered_ranges
        .iter()
        .map(|(s, e)| e.saturating_sub(*s))
        .sum();

    let state = VodAudioState {
        recovered_ranges,
        muted_ranges,
        recovered_duration_ms,
    };

    (lines.join("\n") + "\n", state)
}

async fn probe_segment(http: &Client, unmuted_url: &str, plain_url: &str) -> RecoveryMode {
    if head_ok(http, unmuted_url).await {
        return RecoveryMode::Unmuted;
    }
    if head_ok(http, plain_url).await {
        return RecoveryMode::Plain;
    }
    RecoveryMode::Muted
}

async fn head_ok(http: &Client, url: &str) -> bool {
    let Ok(resp) = http.head(url).timeout(Duration::from_secs(3)).send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let len = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    len.map(|l| l > 512).unwrap_or(true)
}

fn merge_ranges(mut raw: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    if raw.is_empty() {
        return raw;
    }
    raw.sort_by_key(|r| r.0);
    let mut merged = vec![raw[0]];
    for (s, e) in raw.into_iter().skip(1) {
        let last = merged.last_mut().unwrap();
        if s <= last.1 + 500 {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn muted_regex_matches_cloudfront_segments() {
        let c = MUTED_SEG_RE
            .captures("https://d2nvs31859zcd8.cloudfront.net/abc/chunked/42-muted.ts")
            .unwrap();
        assert_eq!(&c[2], "42");
        assert_eq!(&c[3], "ts");
    }
}
