use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

const MAX_DIAG_ENTRIES: usize = 3000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagEntry {
    pub id: u64,
    pub ts_ms: i64,
    pub level: String, // "INFO" | "WARN" | "ERROR" | "MARK"
    pub cat: String,   // "ADBLOCK" | "SWAP" | "HLS" | "DVR" | "VOD" | "PREVIEW" | "NET" | "CHAT" | "APP"
    pub src: String,   // "RUST" | "JS"
    pub msg: String,
}

struct DiagStore {
    enabled: AtomicBool,
    next_id: AtomicU64,
    entries: RwLock<VecDeque<DiagEntry>>,
}

static STORE: OnceLock<DiagStore> = OnceLock::new();

fn store() -> &'static DiagStore {
    STORE.get_or_init(|| DiagStore {
        enabled: AtomicBool::new(false),
        next_id: AtomicU64::new(1),
        entries: RwLock::new(VecDeque::with_capacity(512)),
    })
}

pub fn set_enabled(enabled: bool) {
    store().enabled.store(enabled, Ordering::Relaxed);
}

pub fn is_enabled() -> bool {
    store().enabled.load(Ordering::Relaxed)
}

/// Automatically redact Twitch OAuth tokens, signatures, and Authorization headers
/// so users can safely share / paste diagnostic logs without leaking credentials.
pub fn redact_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &input[i..];

        // Query parameters: sig=..., token=..., nauthsig=..., nauth=...
        if let Some(prefix_len) = match_secret_param(rest) {
            out.push_str(&rest[..prefix_len]);
            out.push_str("[REDACTED]");
            i += prefix_len;
            while i < bytes.len() && !matches!(bytes[i], b'&' | b' ' | b'\n' | b'\r' | b'"' | b'\'' | b')') {
                i += 1;
            }
            continue;
        }

        // OAuth / Bearer tokens in prose or headers
        if let Some(prefix_len) = match_auth_token(rest) {
            out.push_str(&rest[..prefix_len]);
            out.push_str("[REDACTED]");
            i += prefix_len;
            while i < bytes.len() && !matches!(bytes[i], b' ' | b'\n' | b'\r' | b'"' | b'\'' | b',' | b';') {
                i += 1;
            }
            continue;
        }

        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn match_secret_param(s: &str) -> Option<usize> {
    let prefixes = [
        "nauthsig=",
        "nauth=",
        "sig=",
        "token=",
        "access_token=",
        "client_secret=",
    ];
    let sb = s.as_bytes();
    for p in prefixes {
        let pb = p.as_bytes();
        if sb.len() >= pb.len() && sb[..pb.len()].eq_ignore_ascii_case(pb) {
            return Some(pb.len());
        }
    }
    None
}

fn match_auth_token(s: &str) -> Option<usize> {
    let prefixes = ["oauth:", "OAuth ", "Bearer "];
    let sb = s.as_bytes();
    for p in prefixes {
        let pb = p.as_bytes();
        if sb.len() >= pb.len() && sb[..pb.len()].eq_ignore_ascii_case(pb) {
            return Some(pb.len());
        }
    }
    None
}

pub fn push(level: &str, cat: &str, src: &str, msg: impl AsRef<str>) {
    let st = store();
    if !st.enabled.load(Ordering::Relaxed) && level != "MARK" {
        return;
    }
    let clean = redact_secrets(msg.as_ref());
    let id = st.next_id.fetch_add(1, Ordering::Relaxed);
    let entry = DiagEntry {
        id,
        ts_ms: Utc::now().timestamp_millis(),
        level: level.to_ascii_uppercase(),
        cat: cat.to_ascii_uppercase(),
        src: src.to_ascii_uppercase(),
        msg: clean,
    };
    if let Ok(mut q) = st.entries.write() {
        if q.len() >= MAX_DIAG_ENTRIES {
            q.pop_front();
        }
        q.push_back(entry);
    }
}

pub fn info(cat: &str, msg: impl AsRef<str>) {
    push("INFO", cat, "RUST", msg);
}

pub fn warn(cat: &str, msg: impl AsRef<str>) {
    push("WARN", cat, "RUST", msg);
}

pub fn error(cat: &str, msg: impl AsRef<str>) {
    push("ERROR", cat, "RUST", msg);
}

pub fn snapshot(since_id: Option<u64>) -> Vec<DiagEntry> {
    let min_id = since_id.unwrap_or(0);
    let Ok(q) = store().entries.read() else {
        return Vec::new();
    };
    q.iter().filter(|e| e.id > min_id).cloned().collect()
}

pub fn clear() {
    if let Ok(mut q) = store().entries.write() {
        q.clear();
    }
}

pub fn export_text(cat_filter: Option<&str>) -> String {
    let entries = snapshot(None);
    let cat_up = cat_filter
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty() && s != "ALL");

    let mut out = String::with_capacity(entries.len() * 96 + 256);
    out.push_str("=== XtraPlus Desktop — Diagnostic Logs ===\n");
    out.push_str(&format!(
        "Exported: {} | Entries: {}\n\n",
        Local::now().format("%Y-%m-%d %H:%M:%S"),
        entries.len()
    ));

    for e in entries {
        if let Some(ref cf) = cat_up {
            if cf == "ERR" {
                if e.level != "ERROR" && e.level != "WARN" {
                    continue;
                }
            } else if e.cat != *cf && e.level != "MARK" {
                continue;
            }
        }
        let ts = DateTime::from_timestamp_millis(e.ts_ms)
            .map(|dt| dt.with_timezone(&Local).format("%H:%M:%S%.3f").to_string())
            .unwrap_or_else(|| "00:00:00.000".to_string());
        out.push_str(&format!(
            "[{}] [{}] [{}] [{}] {}\n",
            ts, e.src, e.level, e.cat, e.msg
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_twitch_tokens_and_sigs() {
        let raw = "GET https://usher.ttvnw.net/api/v2/ch.m3u8?sig=abc123def&token=%7Bsecret%7D&allow_source=true Authorization: OAuth xyz987 PASS oauth:secretpass";
        let clean = redact_secrets(raw);
        assert!(!clean.contains("abc123def"));
        assert!(!clean.contains("%7Bsecret%7D"));
        assert!(!clean.contains("xyz987"));
        assert!(!clean.contains("secretpass"));
        assert!(clean.contains("allow_source=true"));
        assert!(clean.contains("sig=[REDACTED]"));
        assert!(clean.contains("token=[REDACTED]"));
    }

    #[test]
    fn handles_utf8_french_accents_without_panicking() {
        let raw = "XtraPlus Desktop v0.2.0 démarré · proxy=127.0.0.1:57390 · éàçùô → sig=secret123&ok=1";
        let clean = redact_secrets(raw);
        assert!(clean.contains("démarré · proxy=127.0.0.1:57390 · éàçùô → sig=[REDACTED]&ok=1"));
        assert!(!clean.contains("secret123"));
    }
}
