use crate::m3u8::{
    disable_delta_skipping, filter_master_portrait_and_variants, format_iso_ms,
    parse_ad_pod_metadata, parse_media_playlist, HlsSegment, MasterVariant, ParsedMediaPlaylist,
    PlaylistVerdict, SegmentClass,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use xtra_core::AdblockMode;
use xtra_twitch::TwitchClient;

const BASE_WINDOW_SIZE: usize = 14;
const MAX_WINDOW_SIZE: usize = 24;
const MAX_INGEST_PER_PASS: usize = 3;
const MAX_EVICT_PER_PASS: usize = 3;
const SEEN_IDENTITY_LIMIT: usize = 600;
const SHADOW_REFRESH_IDLE_MS: u64 = 4_000;
const SHADOW_REFRESH_HOT_MS: u64 = 1_000;
const SHADOW_STALE_ON_AD_MS: u64 = 800;
const SHADOW_FAST_REFRESH_TIMEOUT_MS: u64 = 1_200;
const SHADOW_HOT_WINDOW_MS: u64 = 90_000;
const SHADOW_MAX_AGE_MS: u64 = 15_000;
const SHADOW_MASTER_MAX_AGE_MS: u64 = 480_000;
const SHADOW_REQUEST_TIMEOUT_MS: u64 = 4_000;
const CLEAN_STREAK_TO_RETURN: u8 = 3;
const MAX_HOLD_PASSES: u8 = 3;

/// Exact XtraPlus `TvShadowAdblock.SHADOW_PLAYER_TYPES` parity:
/// Tier 1 HD anonymous shadow sources (NO "popout" which shares midroll pods with site/popout!).
const SHADOW_HD_CANDIDATES: &[(&str, &str, bool)] = &[
    ("web", "frontpage", false),
    ("web", "embed", false),
    ("web", "thunderdome", false),
    ("android", "frontpage", true),
];

/// Tier 2 fallback (raced in parallel only if all Tier 1 HD sources hit ads):
const SHADOW_FALLBACK_CANDIDATES: &[(&str, &str, bool)] = &[
    ("android", "autoplay", true),
    ("web", "picture-by-picture", false),
];

/// Classic Swap fallback candidates (used ONLY if `android/autoplay` ever fails!)
pub const SWAP_BACKUP_FALLBACK_TYPES: &[(&str, &str, bool)] = &[
    ("web", "picture-by-picture", false),
    ("web", "embed", false),
    ("web", "thunderdome", false),
    ("web", "frontpage", false),
    ("web", "popout", false),
];

#[derive(Debug, Clone, Copy, Default)]
pub struct ContinuityFloor {
    pub min_media_seq: u64,
    pub min_end_seq: u64,
    pub min_disc_seq: u64,
    pub min_disc_seq_for_reset: u64,
}

#[derive(Clone)]
struct WindowSegment {
    uri: String,
    duration_sec: f64,
    pdt_iso: Option<String>,
    identity_ms: Option<i64>,
    identity_key: String,
    has_discontinuity: bool,
    map_line: Option<String>,
    key_line: Option<String>,
    byte_range_line: Option<String>,
}

/// Exact Rust port of XtraPlus Android `TvShadowAdblock.ContinuityWindow`.
pub struct ContinuityWindow {
    window: VecDeque<WindowSegment>,
    seen_order: VecDeque<String>,
    seen_set: HashSet<String>,
    seen_uri_order: VecDeque<String>,
    seen_uri_set: HashSet<String>,
    seen_pdt_ms: VecDeque<(i64, i64)>,

    pub media_sequence: Option<u64>,
    pub discontinuity_sequence: u64,
    pub active_source_id: Option<String>,
    current_window_limit: usize,
    pub has_seen_content: bool,
    pub consecutive_clean_primary: u8,
    pub consecutive_hold_passes: u8,
    pub splice_count: u32,
    pub last_served_start_ms: Option<i64>,
    pub last_served_end_ms: Option<i64>,
    /// Strictly monotonic high-water mark across the entire session: NEVER cleared on source switch
    /// so ContinuityWindow can NEVER jump backwards in time (zero infinite rollback!).
    pub max_served_pdt_ms: Option<i64>,
    last_variant_url: Option<String>,
    pub last_clean_snapshot: Option<ParsedMediaPlaylist>,
}

impl ContinuityWindow {
    pub fn new() -> Self {
        Self {
            window: VecDeque::with_capacity(MAX_WINDOW_SIZE + 4),
            seen_order: VecDeque::with_capacity(SEEN_IDENTITY_LIMIT + 16),
            seen_set: HashSet::with_capacity(SEEN_IDENTITY_LIMIT * 2),
            seen_uri_order: VecDeque::with_capacity(SEEN_IDENTITY_LIMIT + 16),
            seen_uri_set: HashSet::with_capacity(SEEN_IDENTITY_LIMIT * 2),
            seen_pdt_ms: VecDeque::with_capacity(SEEN_IDENTITY_LIMIT + 16),
            media_sequence: None,
            discontinuity_sequence: 0,
            active_source_id: None,
            current_window_limit: BASE_WINDOW_SIZE,
            has_seen_content: false,
            consecutive_clean_primary: 0,
            consecutive_hold_passes: 0,
            splice_count: 0,
            last_served_start_ms: None,
            last_served_end_ms: None,
            max_served_pdt_ms: None,
            last_variant_url: None,
            last_clean_snapshot: None,
        }
    }

    pub fn reset(&mut self) {
        self.window.clear();
        self.seen_order.clear();
        self.seen_set.clear();
        self.seen_uri_order.clear();
        self.seen_uri_set.clear();
        self.seen_pdt_ms.clear();
        self.media_sequence = None;
        self.discontinuity_sequence = 0;
        self.active_source_id = None;
        self.current_window_limit = BASE_WINDOW_SIZE;
        self.has_seen_content = false;
        self.consecutive_clean_primary = 0;
        self.consecutive_hold_passes = 0;
        self.splice_count = 0;
        self.last_served_start_ms = None;
        self.last_served_end_ms = None;
        self.max_served_pdt_ms = None;
        self.last_variant_url = None;
        self.last_clean_snapshot = None;
    }

    pub fn is_empty(&self) -> bool {
        self.window.is_empty()
    }

    pub fn len(&self) -> usize {
        self.window.len()
    }

    pub fn discontinuity_count(&self) -> usize {
        self.window.iter().filter(|w| w.has_discontinuity).count()
    }

    /// Exact port of `TvShadowAdblock.ContinuityWindow.enforceContinuityFloor`:
    /// guarantees `media_sequence` and `media_sequence + window.len()` NEVER regress across
    /// passthrough -> window -> reset transitions (prevents hls.js stalls & rollbacks!).
    pub fn enforce_continuity_floor(&mut self, floor: ContinuityFloor) {
        if self.window.is_empty() || floor.min_end_seq == 0 {
            return;
        }
        let min_seq_for_end = floor.min_end_seq.saturating_sub(self.window.len() as u64);
        let required_seq = floor.min_media_seq.max(min_seq_for_end);
        let cur_seq = self.media_sequence.unwrap_or(0);
        if cur_seq < required_seq {
            self.media_sequence = Some(required_seq);
        }
        if self.discontinuity_sequence < floor.min_disc_seq {
            self.discontinuity_sequence = floor.min_disc_seq;
        }
    }

    pub fn note_hold_pass(&mut self, is_hold: bool) -> u8 {
        if is_hold {
            self.consecutive_hold_passes = self.consecutive_hold_passes.saturating_add(1);
        } else {
            self.consecutive_hold_passes = 0;
        }
        self.consecutive_hold_passes
    }

    pub fn note_clean_primary(&mut self, is_clean: bool) {
        if is_clean {
            self.consecutive_clean_primary = self.consecutive_clean_primary.saturating_add(1);
        } else {
            self.consecutive_clean_primary = 0;
        }
    }

    pub fn record_clean_snapshot(&mut self, parsed: ParsedMediaPlaylist) {
        self.last_clean_snapshot = Some(parsed);
        self.has_seen_content = true;
        self.consecutive_clean_primary = self.consecutive_clean_primary.saturating_add(1);
    }

    pub fn on_quality_switch(&mut self, new_variant_url: &str, incoming: &ParsedMediaPlaylist) {
        if let Some(ref prev_url) = self.last_variant_url {
            if prev_url != new_variant_url {
                self.last_clean_snapshot = None;
                if !self.window.is_empty() {
                    let old_seq_end = self.media_sequence.unwrap_or(0) + self.window.len() as u64;
                    let old_disc_count =
                        self.window.iter().filter(|w| w.has_discontinuity).count() as u64;
                    let match_idx = incoming.segments.first().and_then(|first| {
                        let key = segment_identity_key(first);
                        self.window.iter().position(|w| w.identity_key == key)
                    });
                    if let Some(idx) = match_idx {
                        let dropped_disc = self
                            .window
                            .iter()
                            .take(idx)
                            .filter(|w| w.has_discontinuity)
                            .count() as u64;
                        self.media_sequence = Some(self.media_sequence.unwrap_or(0) + idx as u64);
                        self.discontinuity_sequence += dropped_disc;
                    } else {
                        self.media_sequence = Some(old_seq_end);
                        self.discontinuity_sequence += old_disc_count;
                    }
                    self.window.clear();
                    self.seen_order.clear();
                    self.seen_set.clear();
                    self.seen_uri_order.clear();
                    self.seen_uri_set.clear();
                    self.seen_pdt_ms.clear();
                    self.active_source_id = None;
                    self.last_served_start_ms = None;
                    self.last_served_end_ms = None;
                    self.current_window_limit = BASE_WINDOW_SIZE;
                }
            }
        }
        self.last_variant_url = Some(new_variant_url.to_string());
    }

    /// Exact port of `TvShadowAdblock.ContinuityWindow.ingest`:
    /// - URI-anchored alignment FIRST (ignoring CDN edge hostname!)
    /// - Zero `#EXT-X-DISCONTINUITY` when URI-anchored on matching codec/container/map!
    /// - Strict `MAX_INGEST_PER_PASS = 3` and `MAX_EVICT_PER_PASS = 3`!
    #[allow(clippy::too_many_arguments)]
    pub fn ingest(
        &mut self,
        source_id: &str,
        segments: &[HlsSegment],
        source_media_sequence: u64,
        source_discontinuity_sequence: u64,
        primary_codec: &str,
        primary_container: &str,
        shadow_codec: &str,
        shadow_container: &str,
    ) -> usize {
        let non_ad: Vec<&HlsSegment> = segments
            .iter()
            .filter(|s| s.class != SegmentClass::Ad)
            .collect();
        if non_ad.is_empty() {
            return 0;
        }
        self.has_seen_content = true;

        let first_pass = self.media_sequence.is_none();
        if first_pass {
            self.media_sequence = Some(source_media_sequence);
            self.discontinuity_sequence = source_discontinuity_sequence;
        }

        let source_changed = self
            .active_source_id
            .as_deref()
            .map(|prev| prev != source_id)
            .unwrap_or(false);
        let prev_last_end_ms = self.last_served_end_ms;
        let monotonic_floor_ms = self.max_served_pdt_ms.or(prev_last_end_ms);

        // URI-anchored alignment when switching sources: Twitch primary & shadow share identical
        // `/v1/segment/<id>` origin paths even across different edge servers and drifted PDT clocks!
        let last_window_uri_key = self.window.back().map(|w| segment_uri_key(&w.uri));
        let mut last_seen_uri_idx: Option<usize> = None;
        if !first_pass && source_changed {
            for (i, seg) in non_ad.iter().enumerate() {
                if self.seen_uri_set.contains(&segment_uri_key(&seg.uri)) {
                    last_seen_uri_idx = Some(i);
                }
            }
        }
        let uri_anchored_to_window_tail = match (last_seen_uri_idx, last_window_uri_key.as_deref()) {
            (Some(idx), Some(tail_key)) => segment_uri_key(&non_ad[idx].uri) == tail_key,
            _ => false,
        };

        let mut fresh: Vec<&HlsSegment> = Vec::with_capacity(non_ad.len());
        let mut rejected_by_pdt: Vec<&HlsSegment> = Vec::with_capacity(non_ad.len());
        let mut rejected_count = 0usize;

        if let (Some(idx), true) = (last_seen_uri_idx, uri_anchored_to_window_tail) {
            for &seg in &non_ad[idx + 1..] {
                if self.seen_uri_set.contains(&segment_uri_key(&seg.uri)) {
                    continue;
                }
                fresh.push(seg);
            }
        } else {
            let start_idx = last_seen_uri_idx.map(|i| i + 1).unwrap_or(0);
            for &seg in &non_ad[start_idx..] {
                if self.is_already_seen(seg) {
                    continue;
                }
                if !first_pass {
                    if let (Some(floor_ms), Some(seg_pdt)) = (monotonic_floor_ms, seg.pdt_ms) {
                        let seg_dur_ms = ((seg.duration_sec * 1000.0).round() as i64).max(1000);
                        let tol_ms = ((seg_dur_ms as f64 * 0.40).round() as i64).max(400);
                        if seg_pdt < floor_ms - tol_ms {
                            rejected_by_pdt.push(seg);
                            rejected_count += 1;
                            continue;
                        }
                    }
                }
                fresh.push(seg);
            }

            // Anti-stall guard: ONLY if switching sources and every segment was rejected by > 4s clock skew,
            // take the newest 2 live-edge segments so playback never freezes (never old segments from the start!).
            if !first_pass && source_changed && fresh.is_empty() && !rejected_by_pdt.is_empty() {
                if let (Some(floor_ms), Some(newest_pdt)) =
                    (monotonic_floor_ms, rejected_by_pdt.last().and_then(|s| s.pdt_ms))
                {
                    if newest_pdt < floor_ms - 4_000 {
                        let candidates: Vec<&HlsSegment> = rejected_by_pdt
                            .iter()
                            .copied()
                            .filter(|s| !self.seen_uri_set.contains(&segment_uri_key(&s.uri)))
                            .collect();
                        let skip = candidates.len().saturating_sub(2);
                        fresh.extend_from_slice(&candidates[skip..]);
                    } else {
                        for seg in rejected_by_pdt {
                            self.mark_seen(seg);
                        }
                    }
                } else {
                    for seg in rejected_by_pdt {
                        self.mark_seen(seg);
                    }
                }
            } else {
                for seg in rejected_by_pdt {
                    self.mark_seen(seg);
                }
            }
        }

        // Minimize |delta| on boundary overlap
        if !first_pass && !uri_anchored_to_window_tail && fresh.len() >= 2 {
            if let (Some(prev_end), Some(first_pdt), Some(second_pdt)) =
                (prev_last_end_ms, fresh[0].pdt_ms, fresh[1].pdt_ms)
            {
                if first_pdt < prev_end
                    && (second_pdt - prev_end).abs() <= (first_pdt - prev_end).abs()
                {
                    let skipped = fresh.remove(0);
                    self.mark_seen(skipped);
                }
            }
        }

        if fresh.is_empty() {
            return 0;
        }

        let to_append: Vec<&HlsSegment> = if first_pass {
            let skip = fresh.len().saturating_sub(BASE_WINDOW_SIZE);
            if skip > 0 {
                if let Some(ref mut ms) = self.media_sequence {
                    *ms += skip as u64;
                }
            }
            for &seg in &fresh {
                self.mark_seen(seg);
            }
            fresh[skip..].to_vec()
        } else if source_changed && !uri_anchored_to_window_tail && fresh.len() > MAX_INGEST_PER_PASS {
            // CRITICAL anti-rollback fix: when switching onto a non-URI-anchored source with many segments,
            // take the NEWEST live-edge segments (NEVER the oldest 3 from 25 seconds ago!) and mark skipped ones seen!
            let skip = fresh.len() - MAX_INGEST_PER_PASS;
            for &seg in &fresh {
                self.mark_seen(seg);
            }
            fresh[skip..].to_vec()
        } else {
            let take_n = fresh.len().min(MAX_INGEST_PER_PASS);
            let slice = fresh[..take_n].to_vec();
            for &seg in &slice {
                self.mark_seen(seg);
            }
            slice
        };

        // Seamless continuation: omit EXT-X-DISCONTINUITY when URI-anchored directly onto previous tail
        // on the same codec/container/init-map!
        let seamless_continuation = if let (true, Some(prev_tail), Some(first_new)) =
            (source_changed, self.window.back(), to_append.first())
        {
            uri_anchored_to_window_tail
                && map_line_key(first_new.map_line.as_deref())
                    == map_line_key(prev_tail.map_line.as_deref())
                && first_new.key_line == prev_tail.key_line
                && (primary_codec.is_empty()
                    || shadow_codec.is_empty()
                    || primary_codec == shadow_codec)
                && (primary_container.is_empty()
                    || shadow_container.is_empty()
                    || primary_container == shadow_container)
        } else {
            false
        };
        let need_discontinuity = source_changed && !seamless_continuation;

        if source_changed {
            self.current_window_limit = MAX_WINDOW_SIZE;
            self.splice_count = self.splice_count.saturating_add(1);
        } else if self.current_window_limit > BASE_WINDOW_SIZE {
            self.current_window_limit = (self.current_window_limit - 1).max(BASE_WINDOW_SIZE);
        }

        let inserted_count = to_append.len();
        for (idx, seg) in to_append.into_iter().enumerate() {
            let disc = need_discontinuity && idx == 0 && !self.window.is_empty();
            let seg_dur_ms = ((seg.duration_sec * 1000.0).round() as i64).max(1);
            let seg_pdt_ms = seg.pdt_ms.or(self.last_served_end_ms);
            self.window.push_back(WindowSegment {
                uri: seg.uri.clone(),
                duration_sec: seg.duration_sec,
                pdt_iso: seg.pdt_iso.clone(),
                identity_ms: seg_pdt_ms,
                identity_key: segment_identity_key(seg),
                has_discontinuity: disc,
                map_line: seg.map_line.clone(),
                key_line: seg.key_line.clone(),
                byte_range_line: seg.byte_range_line.clone(),
            });
            if let Some(p) = seg_pdt_ms {
                let end = p + seg_dur_ms;
                self.last_served_start_ms = Some(p);
                self.last_served_end_ms = Some(end);
                self.max_served_pdt_ms = Some(
                    self.max_served_pdt_ms.map_or(end, |prev| prev.max(end)),
                );
            }
        }

        self.active_source_id = Some(source_id.to_string());

        let mut evicted = 0usize;
        while self.window.len() > self.current_window_limit && evicted < MAX_EVICT_PER_PASS {
            if let Some(dropped) = self.window.pop_front() {
                if let Some(ref mut ms) = self.media_sequence {
                    *ms += 1;
                }
                if dropped.has_discontinuity {
                    self.discontinuity_sequence += 1;
                }
                evicted += 1;
            }
        }

        if source_changed || rejected_count > 0 || need_discontinuity {
            let short_src = if source_id.starts_with("shadow@") {
                "shadow"
            } else {
                source_id
            };
            xtra_core::diag::info(
                "ADBLOCK",
                format!(
                    "Window ingest src={short_src} switched={source_changed} anchored={uri_anchored_to_window_tail} disc={need_discontinuity} +{}segs rej_pdt={rejected_count} seq={} dseq={} win={}",
                    inserted_count,
                    self.media_sequence.unwrap_or(0),
                    self.discontinuity_sequence,
                    self.window.len()
                ),
            );
        }

        inserted_count
    }

    pub fn emit(&self, primary_headers: &[String], active_map_fallback: Option<&str>) -> String {
        let mut out = String::with_capacity(2048);
        let mut has_extm3u = false;
        let mut has_version = false;
        let mut has_target_dur = false;

        for line in primary_headers {
            let t = line.trim();
            if t == "#EXTM3U" {
                has_extm3u = true;
            }
            if t.starts_with("#EXT-X-VERSION:") {
                has_version = true;
            }
            if t.starts_with("#EXT-X-TARGETDURATION:") {
                has_target_dur = true;
            }
            if t.starts_with("#EXT-X-MEDIA-SEQUENCE:")
                || t.starts_with("#EXT-X-DISCONTINUITY-SEQUENCE:")
            {
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        if !has_extm3u {
            out.insert_str(0, "#EXTM3U\n");
        }
        if !has_version {
            out.push_str("#EXT-X-VERSION:3\n");
        }
        if !has_target_dur {
            let max_dur = self
                .window
                .iter()
                .map(|s| s.duration_sec.ceil() as u32)
                .max()
                .unwrap_or(6)
                .max(2);
            out.push_str(&format!("#EXT-X-TARGETDURATION:{max_dur}\n"));
        }
        out.push_str(&format!(
            "#EXT-X-MEDIA-SEQUENCE:{}\n",
            self.media_sequence.unwrap_or(0)
        ));
        if self.discontinuity_sequence > 0 || self.splice_count > 0 {
            out.push_str(&format!(
                "#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
                self.discontinuity_sequence
            ));
        }
        if self.splice_count == 0
            && self
                .active_source_id
                .as_deref()
                .map(|s| s.starts_with("shadow@"))
                .unwrap_or(false)
            && self.window.len() >= 4
        {
            out.push_str("#EXT-X-START:TIME-OFFSET=-4.0,PRECISE=NO\n");
        }

        let mut current_map: Option<&str> = None;
        let mut current_key: Option<&str> = None;
        for (idx, seg) in self.window.iter().enumerate() {
            if seg.has_discontinuity {
                out.push_str("#EXT-X-DISCONTINUITY\n");
                if let Some(ref m) = seg.map_line {
                    out.push_str(m);
                    out.push('\n');
                    current_map = Some(m.as_str());
                } else {
                    current_map = None;
                }
            } else if idx == 0 {
                let first_map = seg.map_line.as_deref().or(active_map_fallback);
                if let Some(m) = first_map {
                    out.push_str(m);
                    out.push('\n');
                    current_map = Some(m);
                }
            } else if let Some(ref m) = seg.map_line {
                if current_map != Some(m.as_str()) {
                    out.push_str(m);
                    out.push('\n');
                    current_map = Some(m.as_str());
                }
            }

            if let Some(ref k) = seg.key_line {
                if current_key != Some(k.as_str()) {
                    out.push_str(k);
                    out.push('\n');
                    current_key = Some(k.as_str());
                }
            }
            if let Some(ref pdt) = seg.pdt_iso {
                out.push_str(&format!("#EXT-X-PROGRAM-DATE-TIME:{pdt}\n"));
            } else if let Some(ms) = seg.identity_ms {
                let iso = format_iso_ms(ms);
                if !iso.is_empty() {
                    out.push_str(&format!("#EXT-X-PROGRAM-DATE-TIME:{iso}\n"));
                }
            }
            if let Some(ref br) = seg.byte_range_line {
                out.push_str(br);
                out.push('\n');
            }
            out.push_str(&format!(
                "#EXTINF:{:.3},live\n{}\n",
                seg.duration_sec, seg.uri
            ));
        }
        out
    }

    fn is_already_seen(&self, seg: &HlsSegment) -> bool {
        if self.seen_uri_set.contains(&segment_uri_key(&seg.uri)) {
            return true;
        }
        let key = segment_identity_key(seg);
        if self.seen_set.contains(&key) {
            return true;
        }
        let Some(pdt) = seg.pdt_ms else {
            return false;
        };
        let threshold_ms = ((seg.duration_sec * 1000.0 * 0.45).round() as i64).max(450);
        for &(seen_ms, seen_dur) in &self.seen_pdt_ms {
            let tol = threshold_ms.min(((seen_dur as f64 * 0.45).round() as i64).max(450));
            if (pdt - seen_ms).abs() <= tol {
                return true;
            }
        }
        false
    }

    fn mark_seen(&mut self, seg: &HlsSegment) {
        let uri_key = segment_uri_key(&seg.uri);
        if self.seen_uri_set.insert(uri_key.clone()) {
            self.seen_uri_order.push_back(uri_key);
            if self.seen_uri_order.len() > SEEN_IDENTITY_LIMIT {
                if let Some(old) = self.seen_uri_order.pop_front() {
                    self.seen_uri_set.remove(&old);
                }
            }
        }
        let key = segment_identity_key(seg);
        if self.seen_set.insert(key.clone()) {
            self.seen_order.push_back(key);
            if self.seen_order.len() > SEEN_IDENTITY_LIMIT {
                if let Some(old) = self.seen_order.pop_front() {
                    self.seen_set.remove(&old);
                }
            }
        }
        if let Some(pdt) = seg.pdt_ms {
            let dur_ms = ((seg.duration_sec * 1000.0).round() as i64).max(1000);
            self.seen_pdt_ms.push_back((pdt, dur_ms));
            if self.seen_pdt_ms.len() > SEEN_IDENTITY_LIMIT {
                self.seen_pdt_ms.pop_front();
            }
        }
    }
}

fn segment_identity_key(seg: &HlsSegment) -> String {
    if let Some(ms) = seg.pdt_ms {
        format!("pdt:{ms}")
    } else {
        segment_uri_key(&seg.uri)
    }
}

pub fn segment_uri_key(uri: &str) -> String {
    let clean = uri.trim().split('?').next().unwrap_or("");
    if let Some(idx) = clean.find("/v1/segment/") {
        format!("seg:{}", &clean[idx + "/v1/segment/".len()..])
    } else {
        format!("uri:{clean}")
    }
}

fn map_line_key(map_line: Option<&str>) -> Option<String> {
    let line = map_line?.trim();
    if line.is_empty() {
        return None;
    }
    let Some(start) = line.find("URI=\"") else {
        return Some(line.to_string());
    };
    let rest = &line[start + 5..];
    let Some(end) = rest.find('"') else {
        return Some(line.to_string());
    };
    let uri = &rest[..end];
    let tail = rest[end + 1..].trim();
    Some(format!("{}|{tail}", segment_uri_key(uri)))
}

/// For `hls.js` (which ignores `#EXT-X-TWITCH-PREFETCH` on passthrough), NEVER fabricate prefetch
/// segments that weren't in `hls.js`'s sequence table — return only the real finalized segments!
fn build_clean_snapshot_seed_segments(snap: &ParsedMediaPlaylist) -> Vec<HlsSegment> {
    snap.segments.clone()
}

/// Exact port of `TvShadowAdblock.pickShadowVariant`.
pub fn pick_shadow_variant(
    variants: &[MasterVariant],
    target_meta: Option<&MasterVariant>,
    target_height: u32,
) -> Option<MasterVariant> {
    if variants.is_empty() {
        return None;
    }
    let desired_codec = target_meta.map(|m| m.video_codec_family()).unwrap_or("");
    let pool: Vec<&MasterVariant> = if !desired_codec.is_empty() {
        let matched: Vec<&MasterVariant> = variants
            .iter()
            .filter(|v| v.video_codec_family() == desired_codec)
            .collect();
        if matched.is_empty() {
            return None;
        }
        matched
    } else {
        variants.iter().collect()
    };

    let eff_height = target_meta
        .map(|m| m.height)
        .filter(|&h| h > 0)
        .unwrap_or(target_height);
    let eff_width = target_meta.map(|m| m.width).unwrap_or(0);
    let eff_fps = target_meta.map(|m| m.frame_rate).unwrap_or(0.0);

    if eff_height == 0 {
        return pool.into_iter().max_by_key(|v| v.bandwidth).cloned();
    }

    pool.into_iter()
        .min_by(|a, b| {
            let dh_a = (a.height as i64 - eff_height as i64).abs();
            let dh_b = (b.height as i64 - eff_height as i64).abs();
            let dw_a = if eff_width > 0 && a.width > 0 {
                (a.width as i64 - eff_width as i64).abs()
            } else {
                0
            };
            let dw_b = if eff_width > 0 && b.width > 0 {
                (b.width as i64 - eff_width as i64).abs()
            } else {
                0
            };
            let df_a = if eff_fps > 0.0 && a.frame_rate > 0.0 {
                ((a.frame_rate - eff_fps).abs() * 10.0) as i64
            } else {
                0
            };
            let df_b = if eff_fps > 0.0 && b.frame_rate > 0.0 {
                ((b.frame_rate - eff_fps).abs() * 10.0) as i64
            } else {
                0
            };
            dh_a.cmp(&dh_b)
                .then(dw_a.cmp(&dw_b))
                .then(df_a.cmp(&df_b))
                .then(b.bandwidth.cmp(&a.bandwidth))
        })
        .cloned()
}

/// Per-channel Swap+ (TvShadowAdblock) & Swap-observer session state.
pub struct ChannelShadowState {
    pub channel: String,
    pub window: ContinuityWindow,
    pub target_height: u32,
    pub primary_variant_meta: Option<MasterVariant>,
    pub last_primary_ad_at: Option<Instant>,
    pub last_primary_access_at: Instant,

    // Shadow state (pre-warmed + continuously refreshed in background!)
    pub shadow_master_variants: Vec<MasterVariant>,
    pub shadow_master_fetched_at: Option<Instant>,
    pub shadow_variant_url: Option<String>,
    pub shadow_variant_meta: Option<MasterVariant>,
    pub shadow_player_type: Option<String>,
    pub shadow_parsed: Option<ParsedMediaPlaylist>,
    pub shadow_fetched_at: Option<Instant>,
    pub bg_loop_running: bool,
    pub bg_stop_requested: bool,
    pub bg_generation: u64,
    pub warm_in_flight: bool,
    pub warm_backoff_until: Option<Instant>,
    pub continuity_floor: ContinuityFloor,
    pub swap_backup_locked: bool,

    // Ad pod & UI telemetry
    pub ad_times_cache: HashMap<String, (i64, i64)>,
    pub ad_started_at: Option<Instant>,
    pub in_ad_break: bool,
    pub swap_needs_backup: bool,
    pub ads_blocked_count: u32,
    pub current_ad_index: u32,
    pub total_ads_in_break: u32,
    pub ad_total_secs: u32,
    pub ad_remaining_secs: u32,
    pub ad_progress_pct: u8,
    pub ad_start_wall_ms: i64,
    pub ad_end_wall_ms: i64,
    pub ad_roll_type: String,
    pub shadow_source_label: String,
    pub shadow_quality_label: String,
}

impl ChannelShadowState {
    pub fn new(channel: &str) -> Self {
        Self {
            channel: channel.to_string(),
            window: ContinuityWindow::new(),
            target_height: 1080,
            primary_variant_meta: None,
            last_primary_ad_at: None,
            last_primary_access_at: Instant::now(),
            shadow_master_variants: Vec::new(),
            shadow_master_fetched_at: None,
            shadow_variant_url: None,
            shadow_variant_meta: None,
            shadow_player_type: None,
            shadow_parsed: None,
            shadow_fetched_at: None,
            bg_loop_running: false,
            bg_stop_requested: false,
            bg_generation: 0,
            warm_in_flight: false,
            warm_backoff_until: None,
            continuity_floor: ContinuityFloor::default(),
            swap_backup_locked: false,
            ad_times_cache: HashMap::new(),
            ad_started_at: None,
            in_ad_break: false,
            swap_needs_backup: false,
            ads_blocked_count: 0,
            current_ad_index: 0,
            total_ads_in_break: 0,
            ad_total_secs: 0,
            ad_remaining_secs: 0,
            ad_progress_pct: 0,
            ad_start_wall_ms: 0,
            ad_end_wall_ms: 0,
            ad_roll_type: String::new(),
            shadow_source_label: String::new(),
            shadow_quality_label: String::new(),
        }
    }

    pub fn is_shadow_fresh(&self) -> bool {
        self.shadow_parsed.is_some()
            && self.shadow_variant_url.is_some()
            && self
                .shadow_fetched_at
                .map(|t| t.elapsed().as_millis() < SHADOW_MAX_AGE_MS as u128)
                .unwrap_or(false)
    }

    pub fn invalidate_shadow(&mut self) {
        self.shadow_variant_url = None;
        self.shadow_variant_meta = None;
        self.shadow_parsed = None;
        self.shadow_fetched_at = None;
    }

    fn update_ad_pod_telemetry(
        &mut self,
        raw_text: &str,
        parsed: &ParsedMediaPlaylist,
        is_initial: bool,
    ) {
        let now_wall_ms = chrono::Utc::now().timestamp_millis();
        let live_edge_ms = parsed.segments.last().and_then(|s| {
            s.pdt_ms
                .map(|p| p + (s.duration_sec * 1000.0).round() as i64)
        });
        let pod = parse_ad_pod_metadata(
            raw_text,
            live_edge_ms,
            now_wall_ms,
            &mut self.ad_times_cache,
        );

        let started = *self.ad_started_at.get_or_insert_with(Instant::now);
        let elapsed_local = started.elapsed().as_secs_f64();

        if let Some(p) = pod {
            if p.length > 0 {
                self.total_ads_in_break = p.length;
                self.current_ad_index = p.position.clamp(1, p.length);
            }
            if let Some(ref roll) = p.roll_type {
                self.ad_roll_type = roll.clone();
            }
            if let (Some(start_ms), Some(end_ms)) = (p.start_wall_ms, p.end_wall_ms) {
                let total_ms = (end_ms - start_ms).max(1000);
                let rem_ms = (end_ms - now_wall_ms).max(0);
                let done_ms = (now_wall_ms - start_ms).clamp(0, total_ms);
                self.ad_start_wall_ms = start_ms;
                self.ad_end_wall_ms = end_ms;
                self.ad_total_secs = (total_ms as f64 / 1000.0).round() as u32;
                self.ad_remaining_secs = (rem_ms as f64 / 1000.0).ceil() as u32;
                self.ad_progress_pct =
                    ((done_ms as f64 / total_ms as f64) * 100.0).clamp(2.0, 99.0) as u8;
                return;
            }
        }

        if self.ad_roll_type.is_empty() {
            self.ad_roll_type = if is_initial {
                "preroll".to_string()
            } else {
                "midroll".to_string()
            };
        }
        if self.ad_total_secs > 0 {
            let total_f = self.ad_total_secs as f64;
            let rem = (total_f - elapsed_local).max(0.0);
            self.ad_remaining_secs = rem.ceil() as u32;
            self.ad_progress_pct = ((elapsed_local / total_f) * 100.0).clamp(4.0, 99.0) as u8;
        }
    }

    fn clear_ad_telemetry(&mut self) {
        self.in_ad_break = false;
        self.swap_needs_backup = false;
        self.swap_backup_locked = false;
        self.ad_started_at = None;
        self.ad_times_cache.clear();
        self.current_ad_index = 0;
        self.total_ads_in_break = 0;
        self.ad_total_secs = 0;
        self.ad_remaining_secs = 0;
        self.ad_progress_pct = 0;
        self.ad_start_wall_ms = 0;
        self.ad_end_wall_ms = 0;
        self.ad_roll_type.clear();
    }

    pub fn update_floor(&mut self, media_seq: u64, seg_count: u64, disc_seq: u64, disc_in_pl: u64) {
        if seg_count == 0 {
            return;
        }
        self.continuity_floor.min_media_seq = self.continuity_floor.min_media_seq.max(media_seq);
        self.continuity_floor.min_end_seq = self
            .continuity_floor
            .min_end_seq
            .max(media_seq.saturating_add(seg_count));
        self.continuity_floor.min_disc_seq = self.continuity_floor.min_disc_seq.max(disc_seq);
        self.continuity_floor.min_disc_seq_for_reset = self
            .continuity_floor
            .min_disc_seq_for_reset
            .max(disc_seq.saturating_add(disc_in_pl));
    }

    /// Mode `AdblockMode::Swap` (Exact XtraPlus Android Classic Swap observer):
    /// NEVER mutates `#mainVideo`'s playlist so `#mainVideo` stays locked at 1080p60/1440p60/4K!
    /// Simply detects ad start/end accurately and flags `swap_needs_backup = true` for the frontend backup player.
    pub fn process_swap_observer(
        &mut self,
        primary_url: &str,
        primary_text: &str,
        quality_label: &str,
    ) -> String {
        self.last_primary_access_at = Instant::now();
        let parsed = parse_media_playlist(primary_url, primary_text);
        let is_initial = !self.window.has_seen_content;
        let has_ad = if is_initial {
            parsed.verdict == PlaylistVerdict::FullAd
                || parsed.verdict == PlaylistVerdict::PartialAd
                || parsed.has_prefetch_ad()
        } else {
            parsed.has_active_ad_at_live_edge
        };
        if !has_ad && parsed.verdict != PlaylistVerdict::Empty {
            self.window.has_seen_content = true;
        }

        if has_ad {
            self.window.note_clean_primary(false);
            if !self.in_ad_break {
                self.in_ad_break = true;
                self.ad_started_at = Some(Instant::now());
                self.ad_times_cache.clear();
                self.ads_blocked_count = self.ads_blocked_count.saturating_add(1);
                xtra_core::diag::info(
                    "SWAP",
                    format!(
                        "[{}] Pub #{} détectée (verdict={:?}, initial={is_initial}, qual={quality_label}) -> signal backup ON",
                        self.channel, self.ads_blocked_count, parsed.verdict
                    ),
                );
                tracing::info!(
                    "[{}] Swap: ad break #{} detected, signaling backup player",
                    self.channel,
                    self.ads_blocked_count
                );
            }
            self.swap_needs_backup = true;
            self.update_ad_pod_telemetry(primary_text, &parsed, is_initial);
        } else {
            if self.in_ad_break {
                self.window.note_clean_primary(true);
                // Keep backup up for 2 clean refreshes to guarantee zero ad tail flash
                if self.window.consecutive_clean_primary < 2 {
                    self.swap_needs_backup = true;
                    self.update_ad_pod_telemetry(primary_text, &parsed, false);
                } else {
                    xtra_core::diag::info(
                        "SWAP",
                        format!(
                            "[{}] Fin de pub confirmée (2 refreshes propres) -> retour sur #mainVideo ({quality_label})",
                            self.channel
                        ),
                    );
                    self.clear_ad_telemetry();
                    self.shadow_quality_label = quality_label.to_string();
                }
            } else {
                self.swap_needs_backup = false;
                self.shadow_quality_label = quality_label.to_string();
            }
        }

        disable_delta_skipping(primary_text)
    }
}

/// Spawns XtraPlus Android's exact background pre-warming & continuous refresh loop
/// (4s idle / 1s hot during 90s after any ad, stops automatically if channel is unused for 90s).
pub fn spawn_shadow_prewarm_and_refresh(
    session: Arc<Mutex<ChannelShadowState>>,
    twitch: TwitchClient,
) {
    tokio::spawn(async move {
        let my_gen = {
            let mut st = session.lock().await;
            if st.bg_loop_running && !st.bg_stop_requested {
                return;
            }
            st.bg_generation = st.bg_generation.wrapping_add(1);
            st.bg_stop_requested = false;
            st.bg_loop_running = true;
            st.bg_generation
        };

        loop {
            let (channel, target_meta, target_height, shadow_url, master_age_expired, in_hot, should_stop) = {
                let st = session.lock().await;
                let idle_secs = st.last_primary_access_at.elapsed().as_secs();
                let in_hot = st
                    .last_primary_ad_at
                    .map(|t| t.elapsed().as_millis() < SHADOW_HOT_WINDOW_MS as u128)
                    .unwrap_or(false);
                let master_expired = st
                    .shadow_master_fetched_at
                    .map(|t| t.elapsed().as_millis() >= SHADOW_MASTER_MAX_AGE_MS as u128)
                    .unwrap_or(false);
                (
                    st.channel.clone(),
                    st.primary_variant_meta.clone(),
                    st.target_height,
                    st.shadow_variant_url.clone(),
                    master_expired && !in_hot,
                    in_hot,
                    st.bg_stop_requested || st.bg_generation != my_gen || idle_secs > 90,
                )
            };

            if should_stop {
                let mut st = session.lock().await;
                if st.bg_generation == my_gen {
                    st.bg_loop_running = false;
                    st.invalidate_shadow();
                }
                return;
            }

            if shadow_url.is_none() || master_age_expired {
                let can_warm = {
                    let mut st = session.lock().await;
                    if st.bg_stop_requested || st.bg_generation != my_gen {
                        if st.bg_generation == my_gen {
                            st.bg_loop_running = false;
                        }
                        return;
                    }
                    let backoff_ok = st
                        .warm_backoff_until
                        .map(|t| Instant::now() >= t)
                        .unwrap_or(true);
                    if !st.warm_in_flight && backoff_ok {
                        st.warm_in_flight = true;
                        true
                    } else {
                        false
                    }
                };
                if !can_warm {
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    continue;
                }
                let t_bg = Instant::now();
                let res =
                    warm_shadow_candidate(&twitch, &channel, target_meta.as_ref(), target_height)
                        .await;
                {
                    let mut st = session.lock().await;
                    st.warm_in_flight = false;
                    if st.bg_stop_requested || st.bg_generation != my_gen {
                        if st.bg_generation == my_gen {
                            st.bg_loop_running = false;
                            st.invalidate_shadow();
                        }
                        return;
                    }
                    if let Some(warmed) = res {
                        xtra_core::diag::info(
                            "ADBLOCK",
                            format!(
                                "[{channel}] Swap+ ombre prête (arrière-plan): {} · {} ({}ms)",
                                warmed.player_type,
                                warmed.chosen.label(),
                                t_bg.elapsed().as_millis()
                            ),
                        );
                        st.warm_backoff_until = None;
                        st.shadow_master_variants = warmed.master_variants;
                        st.shadow_master_fetched_at = Some(Instant::now());
                        if !(st.in_ad_break && st.is_shadow_fresh()) {
                            st.shadow_source_label = short_player_type(&warmed.player_type);
                            st.shadow_quality_label = warmed.chosen.label();
                            st.shadow_variant_url = Some(warmed.chosen.url.clone());
                            st.shadow_variant_meta = Some(warmed.chosen);
                            st.shadow_player_type = Some(warmed.player_type);
                            st.shadow_parsed = Some(warmed.parsed);
                            st.shadow_fetched_at = Some(Instant::now());
                        }
                    } else {
                        st.warm_backoff_until = Some(Instant::now() + Duration::from_secs(4));
                        drop(st);
                        tokio::time::sleep(Duration::from_secs(4)).await;
                        continue;
                    }
                }
            } else if let Some(ref url) = shadow_url {
                if let Some(parsed) = fetch_clean_shadow_variant(&twitch, url).await {
                    let mut st = session.lock().await;
                    if st.bg_stop_requested || st.bg_generation != my_gen {
                        if st.bg_generation == my_gen {
                            st.bg_loop_running = false;
                            st.invalidate_shadow();
                        }
                        return;
                    }
                    if st.shadow_variant_url.as_deref() == Some(url.as_str()) {
                        st.shadow_parsed = Some(parsed);
                        st.shadow_fetched_at = Some(Instant::now());
                    }
                } else {
                    let mut st = session.lock().await;
                    if st.bg_stop_requested || st.bg_generation != my_gen {
                        if st.bg_generation == my_gen {
                            st.bg_loop_running = false;
                            st.invalidate_shadow();
                        }
                        return;
                    }
                    if st.shadow_variant_url.as_deref() == Some(url.as_str()) {
                        st.invalidate_shadow();
                    }
                    continue;
                }
            }

            let wait_ms = if in_hot {
                SHADOW_REFRESH_HOT_MS
            } else {
                SHADOW_REFRESH_IDLE_MS
            };
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
    });
}

struct WarmedShadow {
    player_type: String,
    master_variants: Vec<MasterVariant>,
    chosen: MasterVariant,
    parsed: ParsedMediaPlaylist,
}

/// Parallel Tier-1 HD (1080p60) race (~300ms) -> Tier-2 fallback race,
/// using XtraPlus's exact OkHttp client, persistedQuery, and Usher v2 params!
async fn warm_shadow_candidate(
    twitch: &TwitchClient,
    channel: &str,
    target_meta: Option<&MasterVariant>,
    target_height: u32,
) -> Option<WarmedShadow> {
    if let Some(hd) =
        race_shadow_tier(twitch, channel, target_meta, target_height, SHADOW_HD_CANDIDATES).await
    {
        return Some(hd);
    }
    race_shadow_tier(
        twitch,
        channel,
        target_meta,
        target_height,
        SHADOW_FALLBACK_CANDIDATES,
    )
    .await
}

async fn race_shadow_tier(
    twitch: &TwitchClient,
    channel: &str,
    target_meta: Option<&MasterVariant>,
    target_height: u32,
    candidates: &[(&str, &str, bool)],
) -> Option<WarmedShadow> {
    let mut futs = Vec::with_capacity(candidates.len());
    for &(platform, player_type, use_android) in candidates {
        let client = twitch.clone();
        let ch = channel.to_string();
        let t_meta = target_meta.cloned();
        futs.push(async move {
            tokio::time::timeout(Duration::from_millis(SHADOW_REQUEST_TIMEOUT_MS), async {
                let tok = client
                    .fetch_stream_playback_token(&ch, platform, player_type, use_android, false)
                    .await
                    .ok()?;
                let master_url =
                    TwitchClient::build_usher_live_url(&ch, &tok, "avc1", platform).ok()?;
                let m_resp = client.stream_http().get(&master_url).send().await.ok()?;
                if !m_resp.status().is_success() {
                    return None;
                }
                let m_text = m_resp.text().await.ok()?;
                let (_, variants) = filter_master_portrait_and_variants(&master_url, &m_text);
                if variants.is_empty() {
                    return None;
                }
                let chosen = pick_shadow_variant(&variants, t_meta.as_ref(), target_height)
                    .or_else(|| pick_shadow_variant(&variants, None, target_height))?;
                let v_resp = client.stream_http().get(&chosen.url).send().await.ok()?;
                if !v_resp.status().is_success() {
                    return None;
                }
                let v_text = v_resp.text().await.ok()?;
                let mut parsed = parse_media_playlist(&chosen.url, &v_text);
                if parsed.verdict == PlaylistVerdict::PartialAd && !parsed.has_active_ad_at_live_edge {
                    let tail = parsed.clean_tail_only();
                    if tail.verdict == PlaylistVerdict::Clean && !tail.segments.is_empty() {
                        parsed = tail;
                    }
                }
                if parsed.verdict == PlaylistVerdict::Clean && !parsed.has_prefetch_ad() {
                    tracing::info!(
                        "[{}] Shadow warmed: {}/{} {} ({}x{}@{:.0}fps, codec={})",
                        ch,
                        platform,
                        player_type,
                        chosen.label(),
                        chosen.width,
                        chosen.height,
                        chosen.frame_rate,
                        chosen.video_codec_family()
                    );
                    Some(WarmedShadow {
                        player_type: format!("{platform}/{player_type}"),
                        master_variants: variants,
                        chosen,
                        parsed,
                    })
                } else {
                    None
                }
            })
            .await
            .ok()
            .flatten()
        });
    }

    let results = futures_util::future::join_all(futs).await;
    results
        .into_iter()
        .flatten()
        .max_by_key(|w| (w.chosen.height as u64, w.chosen.bandwidth))
}

async fn fetch_clean_shadow_variant(
    twitch: &TwitchClient,
    variant_url: &str,
) -> Option<ParsedMediaPlaylist> {
    let resp = tokio::time::timeout(
        Duration::from_millis(SHADOW_FAST_REFRESH_TIMEOUT_MS),
        twitch.stream_http().get(variant_url).send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    let mut parsed = parse_media_playlist(variant_url, &text);
    if parsed.verdict == PlaylistVerdict::PartialAd && !parsed.has_active_ad_at_live_edge {
        let tail = parsed.clean_tail_only();
        if tail.verdict == PlaylistVerdict::Clean && !tail.segments.is_empty() {
            parsed = tail;
        }
    }
    if parsed.verdict == PlaylistVerdict::Clean && !parsed.has_prefetch_ad() {
        Some(parsed)
    } else {
        None
    }
}

/// Exact XtraPlus Android Classic Swap backup resolver:
/// ALWAYS tries `android/autoplay` (360p — zero midroll ads, ~150ms startup!) FIRST,
/// and only falls back to other anonymous candidates if `autoplay` ever fails!
pub async fn resolve_clean_swap_backup_master(
    twitch: &TwitchClient,
    channel: &str,
) -> Option<(String, String, String)> {
    // 1. Primary Classic Swap source (exact XtraPlus Android): `android/autoplay` (360p, ad-free!)
    if let Some(primary) = probe_single_swap_backup(twitch, channel, "android", "autoplay", true).await {
        return Some(primary);
    }

    // 2. Fallback race only if `autoplay` wasn't available
    let mut futs = Vec::new();
    for &(platform, player_type, use_android) in SWAP_BACKUP_FALLBACK_TYPES {
        let client = twitch.clone();
        let ch = channel.to_string();
        futs.push(async move {
            probe_single_swap_backup(&client, &ch, platform, player_type, use_android).await
        });
    }
    futures_util::future::join_all(futs)
        .await
        .into_iter()
        .flatten()
        .next()
}

async fn probe_single_swap_backup(
    client: &TwitchClient,
    channel: &str,
    platform: &str,
    player_type: &str,
    use_android: bool,
) -> Option<(String, String, String)> {
    // Exact XtraPlus ExoPlayerService.kt parity: try anonymous token first (cleanest backup),
    // and if Twitch rejects anonymous access (restricted/geo/sub-gated), retry with account token.
    for include_auth in [false, true] {
        let Ok(tok) = client
            .fetch_stream_playback_token(channel, platform, player_type, use_android, include_auth)
            .await
        else {
            continue;
        };
        let Ok(master_url) = TwitchClient::build_usher_live_url(channel, &tok, "avc1", platform) else {
            continue;
        };
        let Ok(m_resp) = client
            .stream_http()
            .get(&master_url)
            .timeout(Duration::from_secs(3))
            .send()
            .await
        else {
            continue;
        };
        if !m_resp.status().is_success() {
            continue;
        }
        let Ok(m_text) = m_resp.text().await else {
            continue;
        };
        let (filtered, variants) = filter_master_portrait_and_variants(&master_url, &m_text);
        let Some(best) = variants
            .iter()
            .filter(|v| v.height > 0)
            .max_by_key(|v| (v.height as u64, v.bandwidth))
        else {
            continue;
        };
        let Ok(v_resp) = client
            .stream_http()
            .get(&best.url)
            .timeout(Duration::from_secs(3))
            .send()
            .await
        else {
            continue;
        };
        if !v_resp.status().is_success() {
            continue;
        }
        let Ok(v_text) = v_resp.text().await else {
            continue;
        };
        let parsed = parse_media_playlist(&best.url, &v_text);
        if parsed.has_active_ad_at_live_edge || parsed.verdict == PlaylistVerdict::FullAd {
            xtra_core::diag::warn(
                "SWAP",
                format!(
                    "[{channel}] Candidat {platform}/{player_type} (auth={include_auth} · {}) rejeté: verdict={:?}",
                    best.label(),
                    parsed.verdict
                ),
            );
            return None;
        }
        return Some((
            master_url,
            filtered,
            format!("{player_type} · {}", best.label()),
        ));
    }
    None
}

/// Core Swap+ request handler (exact port of `TvShadowAdblock.interceptPlaylistText` + `processMediaPlaylistDecision`).
pub async fn process_swap_plus_playlist(
    session: &Arc<Mutex<ChannelShadowState>>,
    twitch: &TwitchClient,
    variant_url: &str,
    primary_raw_text: &str,
    primary_meta: Option<&MasterVariant>,
    quality_label: &str,
) -> String {
    let parsed = parse_media_playlist(variant_url, primary_raw_text);

    // Step 1: check whether we need a fast shadow refresh or on-demand warm (WITHOUT holding lock across HTTP!)
    let (need_fast_refresh_url, need_warm, is_initial, has_ad, target_meta, target_height, channel) = {
        let mut st = session.lock().await;
        st.last_primary_access_at = Instant::now();
        if let Some(m) = primary_meta {
            if m.height > 0 {
                st.target_height = m.height;
            }
            st.primary_variant_meta = Some(m.clone());
        }
        let is_initial = !st.window.has_seen_content;
        let has_ad = if is_initial {
            parsed.verdict == PlaylistVerdict::FullAd
                || parsed.verdict == PlaylistVerdict::PartialAd
                || parsed.has_prefetch_ad()
        } else {
            parsed.has_active_ad_at_live_edge
        };

        let in_shadow_cooldown = !has_ad
            && st
                .window
                .active_source_id
                .as_deref()
                .map(|s| s.starts_with("shadow@"))
                .unwrap_or(false)
            && (st.window.consecutive_clean_primary + 1) < CLEAN_STREAK_TO_RETURN;

        let mut fast_url = None;
        let mut need_warm = false;

        if has_ad || in_shadow_cooldown {
            if has_ad {
                st.last_primary_ad_at = Some(Instant::now());
            }
            let last_content_end_ms = st.window.last_served_end_ms.or_else(|| {
                st.window.last_clean_snapshot.as_ref().and_then(|snap| {
                    let seed = build_clean_snapshot_seed_segments(snap);
                    seed.last().and_then(|last| {
                        last.pdt_ms
                            .map(|p| p + (last.duration_sec * 1000.0).round() as i64)
                    })
                })
            });
            let shadow_last_pdt_ms = st
                .shadow_parsed
                .as_ref()
                .and_then(|sp| sp.segments.last())
                .and_then(|s| s.pdt_ms);
            let shadow_lags = match (last_content_end_ms, shadow_last_pdt_ms) {
                (Some(lc), Some(sl)) => sl < lc - 500,
                _ => false,
            };
            let fetched_age_ms = st
                .shadow_fetched_at
                .map(|t| t.elapsed().as_millis() as u64)
                .unwrap_or(u64::MAX);
            if let Some(ref su) = st.shadow_variant_url {
                if fetched_age_ms >= SHADOW_STALE_ON_AD_MS || (shadow_lags && fetched_age_ms >= 200)
                {
                    fast_url = Some(su.clone());
                }
            }
            if !st.is_shadow_fresh() && fast_url.is_none() {
                need_warm = true;
            }
        }
        (
            fast_url,
            need_warm,
            is_initial,
            has_ad,
            st.primary_variant_meta.clone(),
            st.target_height,
            st.channel.clone(),
        )
    };

    // Fast single-GET shadow refresh outside lock
    let mut refreshed_ok = false;
    if let Some(ref su) = need_fast_refresh_url {
        if let Some(sp) = fetch_clean_shadow_variant(twitch, su).await {
            let mut st = session.lock().await;
            st.shadow_parsed = Some(sp);
            st.shadow_fetched_at = Some(Instant::now());
            refreshed_ok = true;
        } else {
            let mut st = session.lock().await;
            st.invalidate_shadow();
        }
    }

    // If shadow wasn't warm yet or just failed refresh during an active ad, warm immediately
    // (respecting warm_in_flight & 4s backoff so we NEVER spam 60+ GQL requests during a channel-wide midroll!)
    if (need_warm || (need_fast_refresh_url.is_some() && !refreshed_ok)) && has_ad {
        let allow_warm = {
            let mut st = session.lock().await;
            let backoff_ok = st
                .warm_backoff_until
                .map(|t| Instant::now() >= t)
                .unwrap_or(true);
            if !st.warm_in_flight && backoff_ok && !st.swap_backup_locked {
                st.warm_in_flight = true;
                true
            } else {
                false
            }
        };
        if allow_warm {
            let t_warm = Instant::now();
            if let Some(warmed) =
                warm_shadow_candidate(twitch, &channel, target_meta.as_ref(), target_height).await
            {
                xtra_core::diag::info(
                    "ADBLOCK",
                    format!(
                        "[{channel}] Swap+ shadow préchauffé: {} · {} ({}ms)",
                        warmed.player_type,
                        warmed.chosen.label(),
                        t_warm.elapsed().as_millis()
                    ),
                );
                let mut st = session.lock().await;
                st.warm_in_flight = false;
                st.warm_backoff_until = None;
                st.shadow_master_variants = warmed.master_variants;
                st.shadow_master_fetched_at = Some(Instant::now());
                st.shadow_source_label = short_player_type(&warmed.player_type);
                st.shadow_quality_label = warmed.chosen.label();
                st.shadow_variant_url = Some(warmed.chosen.url.clone());
                st.shadow_variant_meta = Some(warmed.chosen);
                st.shadow_player_type = Some(warmed.player_type);
                st.shadow_parsed = Some(warmed.parsed);
                st.shadow_fetched_at = Some(Instant::now());
            } else {
                xtra_core::diag::warn(
                    "ADBLOCK",
                    format!(
                        "[{channel}] Swap+ aucun shadow propre trouvé pendant la pub ({}ms · prochain essai dans 4s)",
                        t_warm.elapsed().as_millis()
                    ),
                );
                let mut st = session.lock().await;
                st.warm_in_flight = false;
                st.warm_backoff_until = Some(Instant::now() + Duration::from_secs(4));
            }
        }
    }

    // Ensure background pre-warm/refresh loop is always alive
    spawn_shadow_prewarm_and_refresh(session.clone(), twitch.clone());

    // Step 2: Run exact XtraPlus `processMediaPlaylistDecision`
    let mut st = session.lock().await;
    // CRITICAL PREROLL FIX: NEVER wipe a clean active shadow window when hls.js upgrades quality (e.g. 480p -> 1080p60)
    // in the middle of an active ad break! Wiping `st.window` mid-preroll caused empty-window fallback to leak raw ad segments.
    if has_ad && st.in_ad_break && !st.window.is_empty() {
        if st.window.last_variant_url.as_deref() != Some(variant_url) {
            xtra_core::diag::info(
                "ADBLOCK",
                format!(
                    "[{}] Swap+ changement de qualité ignoré pendant la pub (fenêtre shadow préservée · win={} · src={})",
                    st.channel,
                    st.window.len(),
                    st.shadow_source_label
                ),
            );
            st.window.last_variant_url = Some(variant_url.to_string());
        }
    } else {
        let prev_url = st.window.last_variant_url.clone();
        st.window.on_quality_switch(variant_url, &parsed);
        if prev_url.is_some() && prev_url.as_deref() != Some(variant_url) {
            xtra_core::diag::info(
                "ADBLOCK",
                format!(
                    "[{}] Swap+ changement de piste -> {quality_label} (verdict={:?} has_ad={has_ad})",
                    st.channel, parsed.verdict
                ),
            );
        }
    }

    let primary_clean_at_live_edge = !has_ad
        && (parsed.verdict == PlaylistVerdict::Clean || parsed.verdict == PlaylistVerdict::PartialAd);
    let on_shadow = st
        .window
        .active_source_id
        .as_deref()
        .map(|s| s.starts_with("shadow@"))
        .unwrap_or(false);

    let primary_has_map = parsed.active_map_line.is_some()
        || st
            .window
            .last_clean_snapshot
            .as_ref()
            .and_then(|s| s.active_map_line.as_ref())
            .is_some();
    let shadow_has_map = st
        .shadow_parsed
        .as_ref()
        .and_then(|s| s.active_map_line.as_ref())
        .is_some();
    let primary_container = if primary_has_map { "fmp4" } else { "ts" };
    let shadow_container = if shadow_has_map { "fmp4" } else { "ts" };
    let primary_codec = st
        .primary_variant_meta
        .as_ref()
        .map(|m| m.video_codec_family())
        .unwrap_or("");
    let shadow_codec = st
        .shadow_variant_meta
        .as_ref()
        .map(|m| m.video_codec_family())
        .unwrap_or("");
    let container_compatible = st.window.is_empty() || primary_has_map == shadow_has_map;
    let codec_compatible =
        primary_codec.is_empty() || shadow_codec.is_empty() || primary_codec == shadow_codec;

    let shadow_fresh = st.is_shadow_fresh();
    let shadow_is_clean = st
        .shadow_parsed
        .as_ref()
        .map(|sp| sp.verdict == PlaylistVerdict::Clean && !sp.has_prefetch_ad())
        .unwrap_or(false);
    let clean_shadow_available = shadow_fresh
        && shadow_is_clean
        && st.shadow_variant_url.is_some()
        && container_compatible
        && codec_compatible;
    if has_ad && !clean_shadow_available {
        xtra_core::diag::warn(
            "ADBLOCK",
            format!(
                "[{}] Swap+ shadow indisponible sur pub (fresh={shadow_fresh} clean={shadow_is_clean} container_ok={container_compatible} [{primary_container}/{shadow_container}] codec_ok={codec_compatible} [{primary_codec}/{shadow_codec}] verdict={:?})",
                st.channel, parsed.verdict
            ),
        );
    }

    // Once Swap+ handed off to Classic Swap backup for this ad break, STAY on Classic Swap until
    // primary is completely clean for 2 consecutive refreshes — NEVER yank #backupVideo early to
    // expose buffered ad segments on #mainVideo!
    if st.swap_backup_locked {
        let disc_in_pl = parsed.segments.iter().filter(|s| s.has_discontinuity).count() as u64;
        st.update_floor(parsed.media_sequence, parsed.segments.len() as u64, parsed.discontinuity_sequence, disc_in_pl);
        if has_ad {
            st.window.note_clean_primary(false);
            st.in_ad_break = true;
            st.swap_needs_backup = true;
            st.update_ad_pod_telemetry(primary_raw_text, &parsed, is_initial);
            return disable_delta_skipping(primary_raw_text);
        } else {
            st.window.note_clean_primary(true);
            if st.window.consecutive_clean_primary < 2 {
                st.in_ad_break = true;
                st.swap_needs_backup = true;
                st.update_ad_pod_telemetry(primary_raw_text, &parsed, false);
                return disable_delta_skipping(primary_raw_text);
            } else {
                xtra_core::diag::info(
                    "ADBLOCK",
                    format!(
                        "[{}] Fin du secours Swap (2 refreshes propres) -> retour propre sur flux principal ({quality_label})",
                        st.channel
                    ),
                );
                let clean_snap = if parsed.verdict == PlaylistVerdict::Clean {
                    parsed.clone()
                } else {
                    parsed.clean_tail_only()
                };
                if !clean_snap.segments.is_empty() {
                    st.window.record_clean_snapshot(clean_snap);
                }
                st.clear_ad_telemetry();
                st.shadow_quality_label = quality_label.to_string();
                return disable_delta_skipping(primary_raw_text);
            }
        }
    }

    // Pure passthrough before any splice has ever occurred (zero overhead, full LL-HLS / prefetch intact!)
    if primary_clean_at_live_edge && st.window.splice_count == 0 && !on_shadow && st.window.is_empty()
    {
        st.window.note_hold_pass(false);
        let disc_in_pl = parsed.segments.iter().filter(|s| s.has_discontinuity).count() as u64;
        st.update_floor(parsed.media_sequence, parsed.segments.len() as u64, parsed.discontinuity_sequence, disc_in_pl);
        let clean_snap = if parsed.verdict == PlaylistVerdict::Clean {
            parsed.clone()
        } else {
            parsed.clean_tail_only()
        };
        if !clean_snap.segments.is_empty() {
            st.window.record_clean_snapshot(clean_snap);
        }
        st.clear_ad_telemetry();
        st.shadow_quality_label = quality_label.to_string();
        return disable_delta_skipping(primary_raw_text);
    }

    // First mid-roll after clean passthrough: seed ContinuityWindow from lastCleanSnapshot + clean prefetch!
    if has_ad && st.window.is_empty() {
        if let Some(snap) = st.window.last_clean_snapshot.clone() {
            let seed = build_clean_snapshot_seed_segments(&snap);
            st.window.ingest(
                "primary",
                &seed,
                snap.media_sequence,
                snap.discontinuity_sequence,
                primary_codec,
                primary_container,
                shadow_codec,
                shadow_container,
            );
        }
        if !st.window.is_empty()
            && (parsed.verdict == PlaylistVerdict::PartialAd
                || parsed.verdict == PlaylistVerdict::Clean)
        {
            st.window.ingest(
                "primary",
                &parsed.segments,
                parsed.media_sequence,
                parsed.discontinuity_sequence,
                primary_codec,
                primary_container,
                shadow_codec,
                shadow_container,
            );
        }
    }

    if primary_clean_at_live_edge {
        st.window.note_clean_primary(true);
    } else if has_ad {
        st.window.note_clean_primary(false);
    }

    let source_used: &str;
    if has_ad && clean_shadow_available {
        source_used = "shadow";
        st.window.note_hold_pass(false);
        let shadow_url = st.shadow_variant_url.clone().unwrap_or_default();
        let shadow_pl = st.shadow_parsed.clone().unwrap();
        let src_id = format!("shadow@{shadow_url}");
        let anchor_to_prev = st.window.is_empty() && st.continuity_floor.min_end_seq > 0;
        let start_seq = if anchor_to_prev {
            st.continuity_floor
                .min_media_seq
                .max(st.continuity_floor.min_end_seq)
        } else {
            shadow_pl.media_sequence
        };
        let start_disc = if anchor_to_prev {
            shadow_pl
                .discontinuity_sequence
                .max(st.continuity_floor.min_disc_seq_for_reset + 1)
        } else {
            shadow_pl.discontinuity_sequence
        };
        st.window.ingest(
            &src_id,
            &shadow_pl.segments,
            start_seq,
            start_disc,
            primary_codec,
            primary_container,
            shadow_codec,
            shadow_container,
        );
    } else if has_ad
        && !clean_shadow_available
        && (on_shadow || (parsed.verdict == PlaylistVerdict::FullAd && !st.window.is_empty()))
    {
        let hold_count = st.window.note_hold_pass(true);
        if hold_count > MAX_HOLD_PASSES {
            xtra_core::diag::warn(
                "ADBLOCK",
                format!(
                    "[{}] Swap+ shadow indisponible après {hold_count} holds -> bascule secours Swap (verrouillé jusqu'à fin pub)",
                    st.channel
                ),
            );
            // Shadow completely unavailable -> hand off cleanly to Classic Swap backup player!
            st.window.reset();
            st.swap_backup_locked = true;
            st.swap_needs_backup = true;
            st.in_ad_break = true;
            st.update_ad_pod_telemetry(primary_raw_text, &parsed, is_initial);
            return disable_delta_skipping(primary_raw_text);
        }
        xtra_core::diag::warn(
            "ADBLOCK",
            format!("[{}] Swap+ hold #{hold_count}/{MAX_HOLD_PASSES} (shadow pas prêt)", st.channel),
        );
        source_used = "hold";
    } else if has_ad
        && !clean_shadow_available
        && (parsed.verdict == PlaylistVerdict::PartialAd || parsed.verdict == PlaylistVerdict::Clean)
    {
        source_used = "primary-partial";
        st.window.note_hold_pass(false);
        st.window.ingest(
            "primary",
            &parsed.segments,
            parsed.media_sequence,
            parsed.discontinuity_sequence,
            primary_codec,
            primary_container,
            shadow_codec,
            shadow_container,
        );
    } else if primary_clean_at_live_edge
        && on_shadow
        && st.window.consecutive_clean_primary < CLEAN_STREAK_TO_RETURN
        && clean_shadow_available
    {
        source_used = "shadow-cooldown";
        st.window.note_hold_pass(false);
        let shadow_url = st.shadow_variant_url.clone().unwrap_or_default();
        let shadow_pl = st.shadow_parsed.clone().unwrap();
        let src_id = format!("shadow@{shadow_url}");
        st.window.ingest(
            &src_id,
            &shadow_pl.segments,
            shadow_pl.media_sequence,
            shadow_pl.discontinuity_sequence,
            primary_codec,
            primary_container,
            shadow_codec,
            shadow_container,
        );
    } else if primary_clean_at_live_edge {
        source_used = "primary";
        st.window.note_hold_pass(false);
        let tail = if parsed.verdict == PlaylistVerdict::Clean {
            parsed.clone()
        } else {
            parsed.clean_tail_only()
        };
        st.window.ingest(
            "primary",
            &tail.segments,
            tail.media_sequence,
            tail.discontinuity_sequence,
            primary_codec,
            primary_container,
            shadow_codec,
            shadow_container,
        );
    } else {
        source_used = "fallback";
        st.window.note_hold_pass(false);
    }

    let ad_badge_active = matches!(
        source_used,
        "shadow" | "shadow-cooldown" | "shadow-fallback" | "hold"
    ) || (has_ad && source_used != "fallback");

    if ad_badge_active {
        if !st.in_ad_break {
            st.in_ad_break = true;
            st.ad_started_at = Some(Instant::now());
            st.ad_times_cache.clear();
            st.ads_blocked_count = st.ads_blocked_count.saturating_add(1);
            xtra_core::diag::info(
                "ADBLOCK",
                format!(
                    "[{}] Swap+ pub #{} interceptée · mode={source_used} · shadow={} ({}) · verdict={:?}",
                    st.channel,
                    st.ads_blocked_count,
                    st.shadow_source_label,
                    st.shadow_quality_label,
                    parsed.verdict
                ),
            );
        }
        st.swap_needs_backup = false;
        st.update_ad_pod_telemetry(primary_raw_text, &parsed, is_initial);
    } else if has_ad && source_used == "fallback" {
        // Empty preroll where no shadow could warm: trigger Classic Swap backup player!
        if !st.in_ad_break {
            st.in_ad_break = true;
            st.ad_started_at = Some(Instant::now());
            st.ad_times_cache.clear();
            st.ads_blocked_count = st.ads_blocked_count.saturating_add(1);
            xtra_core::diag::warn(
                "ADBLOCK",
                format!(
                    "[{}] Swap+ fallback vers Swap backup (shadow non prêt sur verdict={:?})",
                    st.channel, parsed.verdict
                ),
            );
        }
        st.swap_backup_locked = true;
        st.swap_needs_backup = true;
        st.update_ad_pod_telemetry(primary_raw_text, &parsed, is_initial);
    } else {
        if st.in_ad_break {
            xtra_core::diag::info(
                "ADBLOCK",
                format!(
                    "[{}] Swap+ retour propre sur flux principal ({quality_label})",
                    st.channel
                ),
            );
        }
        st.clear_ad_telemetry();
        st.shadow_quality_label = quality_label.to_string();
    }

    if !st.window.is_empty() {
        let floor = st.continuity_floor;
        st.window.enforce_continuity_floor(floor);
        let emitted = st
            .window
            .emit(&parsed.header_lines, parsed.active_map_line.as_deref());
        let ms = st.window.media_sequence.unwrap_or(0);
        let wl = st.window.len() as u64;
        let ds = st.window.discontinuity_sequence;
        let dc = st.window.discontinuity_count() as u64;
        st.update_floor(ms, wl, ds, dc);
        return emitted;
    }

    // Empty window fallback: never return an empty playlist
    if has_ad {
        xtra_core::diag::warn(
            "ADBLOCK",
            format!(
                "[{}] Swap+ ATTENTION fallback fenêtre vide (verdict={:?} segs={} swap_backup={})",
                st.channel,
                parsed.verdict,
                parsed.segments.len(),
                st.swap_needs_backup
            ),
        );
    }
    let disc_in_pl = parsed.segments.iter().filter(|s| s.has_discontinuity).count() as u64;
    st.update_floor(
        parsed.media_sequence,
        parsed.segments.len() as u64,
        parsed.discontinuity_sequence,
        disc_in_pl,
    );
    disable_delta_skipping(primary_raw_text)
}

fn short_player_type(pt: &str) -> String {
    pt.rsplit('/').next().unwrap_or(pt).to_string()
}

pub fn should_use_swap_observer(mode: AdblockMode) -> bool {
    mode == AdblockMode::Swap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_anchored_splice_is_seamless_and_monotonic() {
        let mut win = ContinuityWindow::new();
        let make_seg = |host: &str, id: u32, pdt_ms: i64| HlsSegment {
            uri: format!("https://{host}.hls.ttvnw.net/v1/segment/SEG_{id}.ts"),
            duration_sec: 2.0,
            title: "live".into(),
            pdt_iso: Some(format_iso_ms(pdt_ms)),
            pdt_ms: Some(pdt_ms),
            map_line: None,
            key_line: None,
            byte_range_line: None,
            has_discontinuity: false,
            class: SegmentClass::Content,
        };

        let primary_segs: Vec<HlsSegment> = (1..=6)
            .map(|i| make_seg("edge-a", i, 1_700_000_000_000 + (i as i64) * 2000))
            .collect();
        win.ingest("primary", &primary_segs, 100, 0, "avc1", "ts", "avc1", "ts");
        assert_eq!(win.window.len(), 6);
        assert_eq!(win.media_sequence, Some(100));

        // Shadow on a DIFFERENT CDN host (`edge-b`) shares segment 6 and adds 7, 8!
        let shadow_segs: Vec<HlsSegment> = (4..=8)
            .map(|i| make_seg("edge-b", i, 1_700_000_005_000 + (i as i64) * 2000))
            .collect();
        let added = win.ingest(
            "shadow@frontpage",
            &shadow_segs,
            200,
            0,
            "avc1",
            "ts",
            "avc1",
            "ts",
        );
        assert_eq!(added, 2); // ONLY segments 7 & 8 — zero duplicates!
        assert_eq!(win.window.len(), 8);
        let rendered = win.emit(&["#EXTM3U".into(), "#EXT-X-TARGETDURATION:2".into()], None);
        // Seamless URI-anchored splice on matching codec/container must NOT emit EXT-X-DISCONTINUITY!
        assert!(!rendered.contains("#EXT-X-DISCONTINUITY\n"));
        assert!(rendered.contains("SEG_7.ts"));
        assert!(rendered.contains("SEG_8.ts"));
    }
}
