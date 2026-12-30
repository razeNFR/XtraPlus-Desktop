//! Multi-connection native Rust HLS VOD & Clip downloader (XtraPlus Android VideoDownloadService parity).
//!
//! Features:
//! - Concurrent segment downloads (8 parallel workers via `tokio::sync::Semaphore`)
//! - Optional `[from_secs, to_secs]` time-range slicing for VODs
//! - Automatic DMCA muted segment fallback (`-unmuted.` -> `-muted.` on HTTP 403/404)
//! - Ordered streaming disk writer into `.part` file (low constant RAM even for 10+ GB VODs)
//! - True Pause / Resume (persists segment & byte progress in SQLite and resumes from exact offset)
//! - Automatic lossless `ffmpeg -c copy` `.ts` -> `.mp4` remux when `ffmpeg` is present on PATH
//! - Exact `#EXT-X-BYTERANGE` segment index stored in SQLite so even `.ts` downloads play with
//!   instant seeking directly inside XtraPlus without needing FFmpeg!

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use futures_util::StreamExt;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use url::Url;
use xtra_storage::{DownloadRecord, Storage};

const CONCURRENT_SEGMENTS: usize = 8;
const MAX_SEGMENT_RETRIES: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentByteRange {
    pub dur: f64,
    pub offset: u64,
    pub len: u64,
    #[serde(default)]
    pub is_init: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadProgressEvent {
    pub id: String,
    pub status: String,
    pub segments_done: u32,
    pub segments_total: u32,
    pub bytes_downloaded: u64,
    pub total_bytes: u64,
    pub progress_pct: f64,
    pub speed_bps: u64,
    pub eta_secs: u64,
    pub output_path: String,
    pub media_format: String,
    pub needs_mp4_remux: bool,
    pub error_msg: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FfmpegStatus {
    pub available: bool,
    pub source: String, // "managed" | "system" | "none"
    pub path: String,
    pub installing: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FfmpegInstallProgress {
    pub stage: String, // "downloading" | "extracting" | "done" | "error"
    pub bytes_downloaded: u64,
    pub total_bytes: u64,
    pub progress_pct: f64,
    pub error: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartDownloadRequest {
    pub kind: String, // "vod" | "clip"
    pub video_id: String,
    pub channel_login: String,
    pub channel_name: String,
    pub title: String,
    pub thumbnail_url: String,
    pub quality: String,
    pub source_url: String,
    pub output_dir: String,
    pub from_secs: u64,
    pub to_secs: u64,
    pub duration_secs: u64,
    pub remux_mp4: bool,
}

#[derive(Debug, Clone)]
struct ParsedHlsSegment {
    url: String,
    duration_secs: f64,
}

#[derive(Debug, Clone)]
struct ParsedMediaPlaylist {
    init_segment_url: Option<String>,
    segments: Vec<ParsedHlsSegment>,
    is_fmp4: bool,
}

struct ActiveJobControl {
    cancel_flag: Arc<AtomicBool>,
    pause_requested: Arc<AtomicBool>,
}

pub type ProgressCallback = Arc<dyn Fn(DownloadProgressEvent) + Send + Sync>;

#[derive(Clone)]
pub struct DownloadManager {
    storage: Storage,
    data_dir: PathBuf,
    http: reqwest::Client,
    active: Arc<Mutex<HashMap<String, ActiveJobControl>>>,
    ffmpeg_installing: Arc<AtomicBool>,
    on_progress: ProgressCallback,
}

impl DownloadManager {
    pub fn new(storage: Storage, data_dir: PathBuf, on_progress: ProgressCallback) -> Self {
        let _ = storage.mark_interrupted_downloads_paused();
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(12)
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(120))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/134.0.0.0 Safari/537.36")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            storage,
            data_dir,
            http,
            active: Arc::new(Mutex::new(HashMap::new())),
            ffmpeg_installing: Arc::new(AtomicBool::new(false)),
            on_progress,
        }
    }

    fn managed_ffmpeg_path(&self) -> PathBuf {
        let bin_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        self.data_dir.join("bin").join(bin_name)
    }

    async fn resolve_ffmpeg_binary(&self) -> Option<(PathBuf, &'static str)> {
        let managed = self.managed_ffmpeg_path();
        tokio::task::spawn_blocking(move || {
            if managed.is_file() && probe_ffmpeg_binary(&managed) {
                return Some((managed, "managed"));
            }
            let sys = PathBuf::from("ffmpeg");
            if probe_ffmpeg_binary(&sys) {
                return Some((sys, "system"));
            }
            None
        })
        .await
        .ok()
        .flatten()
    }

    pub async fn ffmpeg_status(&self) -> FfmpegStatus {
        let installing = self.ffmpeg_installing.load(Ordering::SeqCst);
        match self.resolve_ffmpeg_binary().await {
            Some((p, src)) => FfmpegStatus {
                available: true,
                source: src.to_string(),
                path: p.to_string_lossy().to_string(),
                installing,
            },
            None => FfmpegStatus {
                available: false,
                source: "none".to_string(),
                path: String::new(),
                installing,
            },
        }
    }

    pub async fn install_ffmpeg<F>(&self, on_progress: F) -> Result<FfmpegStatus>
    where
        F: Fn(FfmpegInstallProgress) + Send + Sync + 'static,
    {
        if self
            .ffmpeg_installing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(anyhow!("FFmpeg installation already in progress"));
        }
        struct InstallGuard(Arc<AtomicBool>);
        impl Drop for InstallGuard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _guard = InstallGuard(self.ffmpeg_installing.clone());

        let emit = |stage: &str, bytes_downloaded: u64, total_bytes: u64, progress_pct: f64, error: String| {
            on_progress(FfmpegInstallProgress {
                stage: stage.to_string(),
                bytes_downloaded,
                total_bytes,
                progress_pct,
                error,
            });
        };

        let bin_dir = self.data_dir.join("bin");
        if let Err(e) = fs::create_dir_all(&bin_dir).await {
            emit("error", 0, 0, 0.0, e.to_string());
            return Err(e.into());
        }

        let dl_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .user_agent("XtraPlus-Desktop/0.4.0")
            .build()
            .unwrap_or_else(|_| self.http.clone());

        // Official Windows FFmpeg builds listed on ffmpeg.org/download.html
        let candidate_urls = [
            "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip",
            "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip",
        ];

        let zip_part = bin_dir.join("ffmpeg-download.zip.part");
        let mut downloaded_ok = false;
        let mut last_err = String::from("FFmpeg download failed");

        for url in candidate_urls {
            let _ = fs::remove_file(&zip_part).await;
            xtra_core::diag::info("APP", format!("[ffmpeg] Téléchargement depuis {url}…"));
            emit("downloading", 0, 0, 1.0, String::new());

            let resp = match dl_client.get(url).send().await {
                Ok(r) if r.status().is_success() => r,
                Ok(r) => {
                    last_err = format!("HTTP {}", r.status().as_u16());
                    continue;
                }
                Err(e) => {
                    last_err = e.to_string();
                    continue;
                }
            };

            let total_bytes = resp.content_length().unwrap_or(0);
            let mut out_file = match fs::File::create(&zip_part).await {
                Ok(f) => f,
                Err(e) => {
                    last_err = e.to_string();
                    continue;
                }
            };

            let mut stream = resp.bytes_stream();
            let mut downloaded: u64 = 0;
            let mut last_emit = Instant::now();
            let mut write_failed = false;

            while let Some(chunk_res) = stream.next().await {
                match chunk_res {
                    Ok(chunk) => {
                        if let Err(e) = out_file.write_all(&chunk).await {
                            last_err = e.to_string();
                            write_failed = true;
                            break;
                        }
                        downloaded += chunk.len() as u64;
                        if last_emit.elapsed() >= Duration::from_millis(160) {
                            let pct = if total_bytes > 0 {
                                ((downloaded as f64 / total_bytes as f64) * 88.0).clamp(1.0, 89.0)
                            } else {
                                40.0
                            };
                            emit("downloading", downloaded, total_bytes, pct, String::new());
                            last_emit = Instant::now();
                        }
                    }
                    Err(e) => {
                        last_err = e.to_string();
                        write_failed = true;
                        break;
                    }
                }
            }
            let _ = out_file.flush().await;
            drop(out_file);

            if !write_failed && downloaded > 1_000_000 {
                downloaded_ok = true;
                emit("extracting", downloaded, total_bytes.max(downloaded), 92.0, String::new());
                break;
            }
        }

        if !downloaded_ok {
            let _ = fs::remove_file(&zip_part).await;
            emit("error", 0, 0, 0.0, last_err.clone());
            return Err(anyhow!(last_err));
        }

        let target_bin = self.managed_ffmpeg_path();
        let tmp_bin = bin_dir.join(if cfg!(windows) {
            "ffmpeg.exe.tmp"
        } else {
            "ffmpeg.tmp"
        });
        let zip_clone = zip_part.clone();
        let tmp_clone = tmp_bin.clone();

        let extract_res = tokio::task::spawn_blocking(move || -> Result<()> {
            let f = std::fs::File::open(&zip_clone)?;
            let mut archive = zip::ZipArchive::new(f)?;
            let mut found_idx: Option<usize> = None;
            for i in 0..archive.len() {
                let entry = archive.by_index(i)?;
                let name = entry.name().replace('\\', "/");
                if name.contains("..") {
                    continue;
                }
                let lower = name.to_ascii_lowercase();
                if lower == "ffmpeg.exe" || lower.ends_with("/ffmpeg.exe") {
                    found_idx = Some(i);
                    break;
                }
            }
            let idx = found_idx.ok_or_else(|| anyhow!("ffmpeg.exe not found inside archive"))?;
            let mut entry = archive.by_index(idx)?;
            let mut out = std::fs::File::create(&tmp_clone)?;
            std::io::copy(&mut entry, &mut out)?;
            out.sync_all()?;
            drop(out);
            if !probe_ffmpeg_binary(&tmp_clone) {
                let _ = std::fs::remove_file(&tmp_clone);
                return Err(anyhow!("Extracted ffmpeg.exe failed verification"));
            }
            Ok(())
        })
        .await;

        let _ = fs::remove_file(&zip_part).await;

        match extract_res {
            Ok(Ok(())) => {
                if target_bin.exists() {
                    let _ = fs::remove_file(&target_bin).await;
                }
                if let Err(e) = fs::rename(&tmp_bin, &target_bin).await {
                    let _ = fs::remove_file(&tmp_bin).await;
                    emit("error", 0, 0, 0.0, e.to_string());
                    return Err(e.into());
                }
                xtra_core::diag::info(
                    "APP",
                    format!("[ffmpeg] Installé avec succès : {}", target_bin.display()),
                );
                emit("done", 0, 0, 100.0, String::new());
                Ok(FfmpegStatus {
                    available: true,
                    source: "managed".to_string(),
                    path: target_bin.to_string_lossy().to_string(),
                    installing: false,
                })
            }
            Ok(Err(e)) => {
                let _ = fs::remove_file(&tmp_bin).await;
                emit("error", 0, 0, 0.0, e.to_string());
                Err(e)
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_bin).await;
                emit("error", 0, 0, 0.0, e.to_string());
                Err(e.into())
            }
        }
    }

    pub fn default_download_dir() -> PathBuf {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let videos = PathBuf::from(&profile).join("Videos").join("XtraPlus");
            return videos;
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join("Videos").join("XtraPlus");
        }
        PathBuf::from("XtraPlus-Downloads")
    }

    pub fn list(&self) -> Result<Vec<DownloadRecord>> {
        self.storage.list_downloads()
    }

    pub fn get(&self, id: &str) -> Result<Option<DownloadRecord>> {
        self.storage.get_download(id)
    }

    pub fn start_new(&self, req: StartDownloadRequest) -> Result<DownloadRecord> {
        let target_dir = if req.output_dir.trim().is_empty() {
            Self::default_download_dir()
        } else {
            PathBuf::from(req.output_dir.trim())
        };
        std::fs::create_dir_all(&target_dir)
            .with_context(|| format!("Cannot create download directory {}", target_dir.display()))?;

        let now_ms = Utc::now().timestamp_millis();
        let id = format!("dl_{}_{:x}", now_ms, rand_u32_simple(now_ms as u64));
        let kind = if req.kind.eq_ignore_ascii_case("clip") {
            "clip".to_string()
        } else {
            "vod".to_string()
        };

        let base_name = build_safe_filename(
            &req.channel_name,
            &req.channel_login,
            &req.title,
            &req.quality,
            req.from_secs,
            req.to_secs,
            req.duration_secs,
        );
        // Initial placeholder path; VOD worker updates extension (.mp4 vs .ts) once playlist format is known
        let initial_ext = if kind == "clip" { "mp4" } else { "ts" };
        let output_path = unique_output_path(&target_dir, &base_name, initial_ext);

        let rec = DownloadRecord {
            id: id.clone(),
            kind,
            video_id: req.video_id,
            channel_login: req.channel_login,
            channel_name: req.channel_name,
            title: req.title,
            thumbnail_url: req.thumbnail_url,
            quality: req.quality,
            source_url: req.source_url,
            output_path: output_path.to_string_lossy().to_string(),
            from_secs: req.from_secs,
            to_secs: req.to_secs,
            duration_secs: req.duration_secs,
            status: "queued".to_string(),
            segments_done: 0,
            segments_total: 0,
            bytes_downloaded: 0,
            total_bytes: 0,
            error_msg: String::new(),
            media_format: initial_ext.to_string(),
            byterange_index_json: String::new(),
            created_at_ms: now_ms,
            completed_at_ms: 0,
        };
        self.storage.upsert_download(&rec)?;
        self.spawn_worker(rec.clone(), req.remux_mp4);
        Ok(rec)
    }

    pub fn pause(&self, id: &str) -> Result<bool> {
        let ctrl = self.active.lock().get(id).map(|c| {
            c.pause_requested.store(true, Ordering::SeqCst);
            c.cancel_flag.store(true, Ordering::SeqCst);
        });
        if ctrl.is_some() {
            return Ok(true);
        }
        if let Some(mut rec) = self.storage.get_download(id)? {
            if matches!(rec.status.as_str(), "queued" | "downloading") {
                rec.status = "paused".to_string();
                self.storage.upsert_download(&rec)?;
                self.emit_record(&rec, 0, 0);
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn resume(&self, id: &str, remux_mp4: bool) -> Result<DownloadRecord> {
        let mut rec = self
            .storage
            .get_download(id)?
            .ok_or_else(|| anyhow!("Download not found"))?;
        if self.active.lock().contains_key(id) {
            return Ok(rec);
        }
        if rec.status == "completed" {
            return Ok(rec);
        }
        rec.status = "queued".to_string();
        rec.error_msg.clear();
        self.storage.upsert_download(&rec)?;
        self.emit_record(&rec, 0, 0);
        self.spawn_worker(rec.clone(), remux_mp4);
        Ok(rec)
    }

    pub fn cancel(&self, id: &str) -> Result<()> {
        let is_active = if let Some(c) = self.active.lock().get(id) {
            c.pause_requested.store(false, Ordering::SeqCst);
            c.cancel_flag.store(true, Ordering::SeqCst);
            true
        } else {
            false
        };
        if let Some(mut rec) = self.storage.get_download(id)? {
            // If currently converting with FFmpeg, let the worker kill FFmpeg and finalize
            // the already-downloaded video intact instead of deleting `.part`!
            if rec.status == "muxing" && is_active {
                return Ok(());
            }
            if rec.status != "completed" {
                rec.status = "cancelled".to_string();
                self.storage.upsert_download(&rec)?;
                let part = part_path_for(&rec.output_path);
                let _ = std::fs::remove_file(part);
                self.emit_record(&rec, 0, 0);
            }
        }
        Ok(())
    }

    pub fn delete(&self, id: &str, delete_file: bool) -> Result<()> {
        if let Some(c) = self.active.lock().get(id) {
            c.pause_requested.store(false, Ordering::SeqCst);
            c.cancel_flag.store(true, Ordering::SeqCst);
        }
        if let Some(rec) = self.storage.get_download(id)? {
            let part = part_path_for(&rec.output_path);
            let _ = std::fs::remove_file(&part);
            if delete_file && !rec.output_path.is_empty() {
                let _ = std::fs::remove_file(&rec.output_path);
            }
        }
        self.storage.delete_download(id)?;
        Ok(())
    }

    pub fn remux_completed_to_mp4(&self, id: &str) -> Result<DownloadRecord> {
        let mut rec = self
            .storage
            .get_download(id)?
            .ok_or_else(|| anyhow!("Download not found"))?;
        if self.active.lock().contains_key(id) {
            return Ok(rec);
        }
        if rec.status != "completed" || rec.kind != "vod" {
            return Err(anyhow!("Only completed VOD downloads can be converted to MP4"));
        }
        let src_path = PathBuf::from(&rec.output_path);
        if rec.output_path.is_empty() || !src_path.is_file() {
            return Err(anyhow!("Downloaded file not found on disk"));
        }
        if rec.media_format.eq_ignore_ascii_case("mp4") && rec.byterange_index_json.trim().is_empty()
        {
            return Ok(rec);
        }

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let pause_requested = Arc::new(AtomicBool::new(false));
        {
            self.active.lock().insert(
                rec.id.clone(),
                ActiveJobControl {
                    cancel_flag: cancel_flag.clone(),
                    pause_requested,
                },
            );
        }

        rec.status = "muxing".to_string();
        rec.error_msg.clear();
        self.storage.upsert_download(&rec)?;
        self.emit_record(&rec, 0, 0);

        let mgr = self.clone();
        let rec_bg = rec.clone();
        tokio::spawn(async move {
            let mut cur = rec_bg;
            let job_id = cur.id.clone();

            if let Some((ffmpeg_bin, _src)) = mgr.resolve_ffmpeg_binary().await {
                let src = PathBuf::from(&cur.output_path);
                if let (Some(parent), Some(stem)) =
                    (src.parent(), src.file_stem().and_then(|s| s.to_str()))
                {
                    let remux_tmp = parent.join(format!("{stem}.remux.mp4"));
                    let remux_res = remux_to_mp4_cancellable(
                        &ffmpeg_bin,
                        &src,
                        &remux_tmp,
                        cancel_flag.clone(),
                    )
                    .await;

                    if remux_res.is_ok() {
                        let is_same_mp4 = src
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
                        let final_target = if is_same_mp4 {
                            src.clone()
                        } else {
                            unique_output_path(parent, stem, "mp4")
                        };

                        let swapped = if is_same_mp4 {
                            let backup = parent.join(format!("{stem}.orig.bak"));
                            let _ = fs::remove_file(&backup).await;
                            if fs::rename(&src, &backup).await.is_ok() {
                                if fs::rename(&remux_tmp, &final_target).await.is_ok() {
                                    let _ = fs::remove_file(&backup).await;
                                    true
                                } else {
                                    let _ = fs::rename(&backup, &src).await;
                                    let _ = fs::remove_file(&remux_tmp).await;
                                    false
                                }
                            } else {
                                let _ = fs::remove_file(&remux_tmp).await;
                                false
                            }
                        } else if fs::rename(&remux_tmp, &final_target).await.is_ok() {
                            let _ = fs::remove_file(&src).await;
                            true
                        } else {
                            let _ = fs::remove_file(&remux_tmp).await;
                            false
                        };

                        if swapped {
                            if let Ok(meta) = fs::metadata(&final_target).await {
                                cur.bytes_downloaded = meta.len();
                                cur.total_bytes = meta.len();
                            }
                            cur.output_path = final_target.to_string_lossy().to_string();
                            cur.media_format = "mp4".to_string();
                            cur.byterange_index_json.clear();
                            xtra_core::diag::info(
                                "APP",
                                format!(
                                    "[download] Conversion MP4 terminée : {}",
                                    cur.output_path
                                ),
                            );
                        }
                    } else {
                        let _ = fs::remove_file(&remux_tmp).await;
                    }
                }
            }

            cur.status = "completed".to_string();
            let _ = mgr.storage.upsert_download(&cur);
            mgr.active.lock().remove(&job_id);
            mgr.emit_record(&cur, 0, 0);
        });

        Ok(rec)
    }

    fn emit_record(&self, rec: &DownloadRecord, speed_bps: u64, eta_secs: u64) {
        let progress_pct = if rec.status == "completed" {
            100.0
        } else if rec.segments_total > 0 {
            ((rec.segments_done as f64 / rec.segments_total as f64) * 100.0).clamp(0.0, 99.9)
        } else if rec.total_bytes > 0 {
            ((rec.bytes_downloaded as f64 / rec.total_bytes as f64) * 100.0).clamp(0.0, 99.9)
        } else {
            0.0
        };
        let needs_mp4_remux = rec.kind == "vod"
            && rec.status == "completed"
            && (!rec.media_format.eq_ignore_ascii_case("mp4")
                || !rec.byterange_index_json.trim().is_empty());
        (self.on_progress)(DownloadProgressEvent {
            id: rec.id.clone(),
            status: rec.status.clone(),
            segments_done: rec.segments_done,
            segments_total: rec.segments_total,
            bytes_downloaded: rec.bytes_downloaded,
            total_bytes: rec.total_bytes,
            progress_pct,
            speed_bps,
            eta_secs,
            output_path: rec.output_path.clone(),
            media_format: rec.media_format.clone(),
            needs_mp4_remux,
            error_msg: rec.error_msg.clone(),
        });
    }

    fn spawn_worker(&self, rec: DownloadRecord, remux_mp4: bool) {
        let id = rec.id.clone();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let pause_requested = Arc::new(AtomicBool::new(false));
        {
            self.active.lock().insert(
                id.clone(),
                ActiveJobControl {
                    cancel_flag: cancel_flag.clone(),
                    pause_requested: pause_requested.clone(),
                },
            );
        }
        let mgr = self.clone();
        tokio::spawn(async move {
            let result = if rec.kind == "clip" {
                mgr.run_clip_download(rec.clone(), cancel_flag.clone(), pause_requested.clone())
                    .await
            } else {
                mgr.run_vod_download(
                    rec.clone(),
                    remux_mp4,
                    cancel_flag.clone(),
                    pause_requested.clone(),
                )
                .await
            };

            mgr.active.lock().remove(&id);

            match result {
                Ok(final_rec) => {
                    let _ = mgr.storage.upsert_download(&final_rec);
                    mgr.emit_record(&final_rec, 0, 0);
                }
                Err(e) => {
                    if let Ok(Some(mut cur)) = mgr.storage.get_download(&id) {
                        if pause_requested.load(Ordering::SeqCst) {
                            cur.status = "paused".to_string();
                            cur.error_msg.clear();
                        } else if cancel_flag.load(Ordering::SeqCst) {
                            cur.status = "cancelled".to_string();
                            cur.error_msg.clear();
                            let _ = std::fs::remove_file(part_path_for(&cur.output_path));
                        } else {
                            cur.status = "failed".to_string();
                            cur.error_msg = e.to_string();
                        }
                        let _ = mgr.storage.upsert_download(&cur);
                        mgr.emit_record(&cur, 0, 0);
                    }
                }
            }
        });
    }

    async fn run_clip_download(
        &self,
        mut rec: DownloadRecord,
        cancel_flag: Arc<AtomicBool>,
        pause_requested: Arc<AtomicBool>,
    ) -> Result<DownloadRecord> {
        rec.status = "downloading".to_string();
        rec.media_format = "mp4".to_string();
        self.storage.upsert_download(&rec)?;
        self.emit_record(&rec, 0, 0);

        let part = part_path_for(&rec.output_path);
        if let Some(parent) = Path::new(&rec.output_path).parent() {
            fs::create_dir_all(parent).await?;
        }

        let existing_bytes = fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
        let resume_offset = if rec.bytes_downloaded > 0 && existing_bytes >= rec.bytes_downloaded {
            rec.bytes_downloaded
        } else {
            0
        };

        let mut req_builder = self.http.get(&rec.source_url);
        if resume_offset > 0 {
            req_builder = req_builder.header("Range", format!("bytes={resume_offset}-"));
        }
        let resp = req_builder.send().await.context("Clip download request failed")?;
        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(anyhow!("HTTP {} while downloading clip", resp.status().as_u16()));
        }

        let actual_resume = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT && resume_offset > 0;
        let content_len = resp.content_length().unwrap_or(0);
        rec.total_bytes = if actual_resume && content_len > 0 {
            resume_offset + content_len
        } else if content_len > 0 {
            content_len
        } else {
            rec.total_bytes
        };

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(!actual_resume)
            .open(&part)
            .await?;
        if actual_resume {
            file.set_len(resume_offset).await?;
            file.seek(std::io::SeekFrom::End(0)).await?;
            rec.bytes_downloaded = resume_offset;
        } else {
            rec.bytes_downloaded = 0;
        }

        let started = Instant::now();
        let bytes_at_start = rec.bytes_downloaded;
        let mut last_emit = Instant::now();
        let mut stream = resp.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            if cancel_flag.load(Ordering::SeqCst) {
                file.flush().await.ok();
                rec.status = if pause_requested.load(Ordering::SeqCst) {
                    "paused".to_string()
                } else {
                    "cancelled".to_string()
                };
                self.storage.upsert_download(&rec)?;
                if rec.status == "cancelled" {
                    let _ = fs::remove_file(&part).await;
                }
                return Ok(rec);
            }
            let chunk = chunk_res.context("Clip stream interrupted")?;
            file.write_all(&chunk).await?;
            rec.bytes_downloaded += chunk.len() as u64;

            if last_emit.elapsed() >= Duration::from_millis(250) {
                let dt = started.elapsed().as_secs_f64().max(0.1);
                let speed = ((rec.bytes_downloaded.saturating_sub(bytes_at_start)) as f64 / dt) as u64;
                let eta = if speed > 0 && rec.total_bytes > rec.bytes_downloaded {
                    (rec.total_bytes - rec.bytes_downloaded) / speed
                } else {
                    0
                };
                let _ = self.storage.upsert_download(&rec);
                self.emit_record(&rec, speed, eta);
                last_emit = Instant::now();
            }
        }
        file.flush().await?;
        drop(file);

        let final_path = PathBuf::from(&rec.output_path);
        if final_path.exists() {
            let _ = fs::remove_file(&final_path).await;
        }
        fs::rename(&part, &final_path).await?;

        rec.status = "completed".to_string();
        rec.total_bytes = rec.bytes_downloaded;
        rec.segments_done = 1;
        rec.segments_total = 1;
        rec.completed_at_ms = Utc::now().timestamp_millis();
        xtra_core::diag::info(
            "APP",
            format!("[download] Clip terminé : {} ({} Ko)", rec.output_path, rec.bytes_downloaded / 1024),
        );
        Ok(rec)
    }

    async fn run_vod_download(
        &self,
        mut rec: DownloadRecord,
        remux_mp4: bool,
        cancel_flag: Arc<AtomicBool>,
        pause_requested: Arc<AtomicBool>,
    ) -> Result<DownloadRecord> {
        rec.status = "downloading".to_string();
        self.storage.upsert_download(&rec)?;
        self.emit_record(&rec, 0, 0);

        let playlist_text = self
            .http
            .get(&rec.source_url)
            .send()
            .await
            .context("Failed to fetch VOD playlist")?
            .error_for_status()
            .context("VOD playlist returned HTTP error")?
            .text()
            .await?;

        let parsed = parse_vod_media_playlist(&rec.source_url, &playlist_text, rec.from_secs, rec.to_secs)?;
        if parsed.segments.is_empty() {
            return Err(anyhow!("No video segments found in selected time range"));
        }

        // Update final file extension to `.mp4` on fresh fMP4 VODs (never change path mid-resume!)
        if rec.segments_done == 0 && parsed.is_fmp4 && rec.output_path.ends_with(".ts") {
            let p = PathBuf::from(&rec.output_path);
            if let (Some(parent), Some(stem)) = (p.parent(), p.file_stem().and_then(|s| s.to_str())) {
                let mp4_path = unique_output_path(parent, stem, "mp4");
                rec.output_path = mp4_path.to_string_lossy().to_string();
                rec.media_format = "mp4".to_string();
            }
        } else if parsed.is_fmp4 {
            rec.media_format = "mp4".to_string();
        } else {
            rec.media_format = "ts".to_string();
        }

        let sliced_dur: f64 = parsed.segments.iter().map(|s| s.duration_secs).sum();
        if sliced_dur > 0.5 {
            rec.duration_secs = sliced_dur.round() as u64;
        }
        rec.segments_total = parsed.segments.len() as u32;

        let part = part_path_for(&rec.output_path);
        if let Some(parent) = Path::new(&rec.output_path).parent() {
            fs::create_dir_all(parent).await?;
        }

        // Load existing byte-range index when resuming a VOD download (both .ts and fMP4!)
        let mut ranges: Vec<SegmentByteRange> = if rec.segments_done > 0 && !rec.byterange_index_json.is_empty() {
            serde_json::from_str(&rec.byterange_index_json).unwrap_or_default()
        } else {
            Vec::new()
        };

        let expected_range_count = rec.segments_done as usize
            + usize::from(parsed.is_fmp4 && parsed.init_segment_url.is_some());
        let existing_len = fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
        let can_resume = rec.segments_done > 0
            && (rec.segments_done as usize) < parsed.segments.len()
            && existing_len >= rec.bytes_downloaded
            && ranges.len() == expected_range_count;

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(!can_resume)
            .open(&part)
            .await?;

        if can_resume {
            file.set_len(rec.bytes_downloaded).await?;
            file.seek(std::io::SeekFrom::End(0)).await?;
        } else {
            rec.segments_done = 0;
            rec.bytes_downloaded = 0;
            ranges.clear();
            // Write fMP4 init segment first if present (`#EXT-X-MAP:URI="..."`) and record its byte range
            if let Some(ref init_url) = parsed.init_segment_url {
                let init_bytes = download_segment_with_retries(&self.http, init_url, &cancel_flag).await?;
                file.write_all(&init_bytes).await?;
                let init_len = init_bytes.len() as u64;
                ranges.push(SegmentByteRange {
                    dur: 0.0,
                    offset: 0,
                    len: init_len,
                    is_init: true,
                });
                rec.bytes_downloaded += init_len;
            }
        }
        self.storage.upsert_download(&rec)?;
        self.emit_record(&rec, 0, 0);

        let start_idx = rec.segments_done as usize;
        let total_segs = parsed.segments.len();
        let sem = Arc::new(Semaphore::new(CONCURRENT_SEGMENTS));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(usize, f64, Result<Vec<u8>>)>(CONCURRENT_SEGMENTS * 2);

        // Spawn bounded concurrent producer that schedules segments in order with at most CONCURRENT_SEGMENTS in flight
        let producer_http = self.http.clone();
        let producer_cancel = cancel_flag.clone();
        let remaining_segs = parsed.segments[start_idx..].to_vec();
        let producer_handle = tokio::spawn(async move {
            for (rel_idx, seg) in remaining_segs.into_iter().enumerate() {
                if producer_cancel.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(permit) = sem.clone().acquire_owned().await else {
                    break;
                };
                if producer_cancel.load(Ordering::SeqCst) {
                    drop(permit);
                    break;
                }
                let http_c = producer_http.clone();
                let cancel_c = producer_cancel.clone();
                let tx_c = tx.clone();
                let abs_idx = start_idx + rel_idx;
                tokio::spawn(async move {
                    let res = download_segment_with_retries(&http_c, &seg.url, &cancel_c).await;
                    let _ = tx_c.send((abs_idx, seg.duration_secs, res)).await;
                    drop(permit);
                });
            }
        });

        let started = Instant::now();
        let bytes_at_start = rec.bytes_downloaded;
        let mut last_emit = Instant::now();
        let mut last_db_save = Instant::now();
        let mut next_write_idx = start_idx;
        let mut pending: BTreeMap<usize, (f64, Vec<u8>)> = BTreeMap::new();
        let mut first_err: Option<anyhow::Error> = None;

        while next_write_idx < total_segs {
            let Some((idx, dur, res)) = rx.recv().await else {
                break;
            };
            match res {
                Ok(data) => {
                    pending.insert(idx, (dur, data));
                    while let Some((seg_dur, seg_bytes)) = pending.remove(&next_write_idx) {
                        let offset = rec.bytes_downloaded;
                        let len = seg_bytes.len() as u64;
                        file.write_all(&seg_bytes).await?;
                        rec.bytes_downloaded += len;
                        rec.segments_done += 1;
                        ranges.push(SegmentByteRange {
                            dur: seg_dur,
                            offset,
                            len,
                            is_init: false,
                        });
                        next_write_idx += 1;
                    }
                    if last_emit.elapsed() >= Duration::from_millis(250) || next_write_idx == total_segs {
                        let dt = started.elapsed().as_secs_f64().max(0.1);
                        let delta_bytes = rec.bytes_downloaded.saturating_sub(bytes_at_start);
                        let speed = (delta_bytes as f64 / dt) as u64;
                        let done_in_run = (rec.segments_done as usize).saturating_sub(start_idx);
                        let rem_segs = total_segs.saturating_sub(rec.segments_done as usize);
                        let eta = if done_in_run > 0 {
                            ((dt / done_in_run as f64) * rem_segs as f64).round() as u64
                        } else {
                            0
                        };
                        if last_db_save.elapsed() >= Duration::from_secs(2) {
                            rec.byterange_index_json =
                                serde_json::to_string(&ranges).unwrap_or_default();
                            let _ = self.storage.upsert_download(&rec);
                            last_db_save = Instant::now();
                        }
                        self.emit_record(&rec, speed, eta);
                        last_emit = Instant::now();
                    }
                }
                Err(e) => {
                    cancel_flag.store(true, Ordering::SeqCst);
                    first_err = Some(e);
                    break;
                }
            }
            if cancel_flag.load(Ordering::SeqCst) {
                break;
            }
        }

        producer_handle.abort();
        file.flush().await?;
        drop(file);

        rec.byterange_index_json = serde_json::to_string(&ranges).unwrap_or_default();

        if cancel_flag.load(Ordering::SeqCst) {
            if let Some(err) = first_err {
                return Err(err);
            }
            rec.status = if pause_requested.load(Ordering::SeqCst) {
                "paused".to_string()
            } else {
                "cancelled".to_string()
            };
            self.storage.upsert_download(&rec)?;
            if rec.status == "cancelled" {
                let _ = fs::remove_file(&part).await;
            }
            return Ok(rec);
        }

        if (rec.segments_done as usize) < total_segs {
            return Err(anyhow!(
                "Incomplete VOD download ({}/{} segments)",
                rec.segments_done,
                total_segs
            ));
        }

        // Optional lossless single-pass remux to standard `.mp4` (covers BOTH `.ts` AND fragmented fMP4)
        // when opted-in by the user and FFmpeg is available (managed or system PATH).
        // Cancellable via `cancel_flag`: stopping conversion keeps the already-downloaded video intact!
        let mut final_path = PathBuf::from(&rec.output_path);
        if remux_mp4 {
            if let Some((ffmpeg_bin, _src)) = self.resolve_ffmpeg_binary().await {
                rec.status = "muxing".to_string();
                let _ = self.storage.upsert_download(&rec);
                self.emit_record(&rec, 0, 0);

                if let (Some(parent), Some(stem)) =
                    (final_path.parent(), final_path.file_stem().and_then(|s| s.to_str()))
                {
                    let remux_tmp = parent.join(format!("{stem}.remux.mp4"));
                    if remux_to_mp4_cancellable(&ffmpeg_bin, &part, &remux_tmp, cancel_flag.clone())
                        .await
                        .is_ok()
                    {
                        let _ = fs::remove_file(&part).await;
                        let mp4_target = if final_path
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
                        {
                            final_path.clone()
                        } else {
                            unique_output_path(parent, stem, "mp4")
                        };
                        if mp4_target.exists() {
                            let _ = fs::remove_file(&mp4_target).await;
                        }
                        if fs::rename(&remux_tmp, &mp4_target).await.is_ok() {
                            if let Ok(meta) = fs::metadata(&mp4_target).await {
                                rec.bytes_downloaded = meta.len();
                            }
                            rec.output_path = mp4_target.to_string_lossy().to_string();
                            rec.media_format = "mp4".to_string();
                            rec.byterange_index_json.clear();
                            final_path = mp4_target;
                        } else {
                            let _ = fs::remove_file(&remux_tmp).await;
                        }
                    } else {
                        let _ = fs::remove_file(&remux_tmp).await;
                    }
                }
            }
        }

        // If we didn't remux (or fMP4), atomically rename `.part` -> final file
        if part.exists() {
            if final_path.exists() {
                let _ = fs::remove_file(&final_path).await;
            }
            fs::rename(&part, &final_path).await?;
        }

        rec.status = "completed".to_string();
        rec.total_bytes = rec.bytes_downloaded;
        rec.completed_at_ms = Utc::now().timestamp_millis();
        xtra_core::diag::info(
            "APP",
            format!(
                "[download] VOD terminée : {} ({} Mo · {})",
                rec.output_path,
                rec.bytes_downloaded / (1024 * 1024),
                rec.media_format
            ),
        );
        Ok(rec)
    }
}

/// Generates a local HLS `#EXT-X-BYTERANGE` playlist so BOTH `.ts` AND fragmented `.mp4` (fMP4)
/// downloads play inside XtraPlus with instant seeking and zero RAM/scan freezes even without FFmpeg.
pub fn build_local_byterange_m3u8(media_url: &str, ranges: &[SegmentByteRange]) -> String {
    let init_seg = ranges.first().filter(|r| r.is_init);
    let media_segs: &[SegmentByteRange] = if init_seg.is_some() {
        &ranges[1..]
    } else {
        ranges
    };
    let target_dur = media_segs
        .iter()
        .map(|r| r.dur.ceil() as u64)
        .max()
        .unwrap_or(10)
        .max(1);
    let version = if init_seg.is_some() { 7 } else { 4 };
    let mut out = format!(
        "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:{target_dur}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n"
    );
    if let Some(init) = init_seg {
        out.push_str(&format!(
            "#EXT-X-MAP:URI=\"{media_url}\",BYTERANGE=\"{}@{}\"\n",
            init.len, init.offset
        ));
    }
    for r in media_segs {
        out.push_str(&format!(
            "#EXTINF:{:.3},\n#EXT-X-BYTERANGE:{}@{}\n{}\n",
            r.dur, r.len, r.offset, media_url
        ));
    }
    out.push_str("#EXT-X-ENDLIST\n");
    out
}

/// Fast (<5 ms even on 4+ GB SSD files) top-level MP4 box scanner that auto-heals existing
/// concatenated fragmented `.mp4` VODs (with empty `byterange_index_json`) by seeking only across
/// 8-byte box headers (`ftyp`/`moov` -> init, each `moof`+`mdat` -> fragment) without reading video data.
/// Returns `None` for standard non-fragmented `.mp4` files (e.g. Clips or FFmpeg-remuxed VODs).
pub fn index_fragmented_mp4_boxes(path: &Path, total_duration_secs: u64) -> Option<Vec<SegmentByteRange>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = std::fs::File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 64 {
        return None;
    }

    let mut pos: u64 = 0;
    let mut moov_end: Option<u64> = None;
    let mut styp_starts: Vec<u64> = Vec::new();
    let mut moof_starts: Vec<u64> = Vec::new();
    let mut hdr = [0u8; 8];
    let mut ext = [0u8; 8];

    while pos + 8 <= file_len {
        f.seek(SeekFrom::Start(pos)).ok()?;
        if f.read_exact(&mut hdr).is_err() {
            break;
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let box_type = &hdr[4..8];
        let box_size = if size32 == 1 {
            if pos + 16 > file_len || f.read_exact(&mut ext).is_err() {
                break;
            }
            u64::from_be_bytes(ext)
        } else if size32 == 0 {
            file_len - pos
        } else {
            size32
        };
        if box_size < 8 || pos + box_size > file_len {
            break;
        }

        if box_type == b"moov" {
            moov_end = Some(pos + box_size);
        } else if box_type == b"styp" && moov_end.is_some() {
            styp_starts.push(pos);
        } else if box_type == b"moof" && moov_end.is_some() {
            moof_starts.push(pos);
        }

        pos += box_size;
    }

    // Only treat as fragmented fMP4 if we saw `moov` and at least 2 `moof` fragments!
    let init_len = moov_end?;
    if moof_starts.len() < 2 || init_len == 0 {
        return None;
    }
    // Prefer `styp` boundaries when present (exact Twitch CMAF keyframe segment boundaries);
    // otherwise fall back to `moof` starts for `styp`-less fMP4 recordings.
    let clean_starts = if styp_starts.len() >= 2 {
        styp_starts
    } else {
        moof_starts
    };

    let n = clean_starts.len();
    let est_dur = if total_duration_secs > 0 {
        (total_duration_secs as f64) / (n as f64)
    } else {
        10.0
    };
    let mut out = Vec::with_capacity(n + 1);
    out.push(SegmentByteRange {
        dur: 0.0,
        offset: 0,
        len: init_len,
        is_init: true,
    });
    for i in 0..n {
        let start = clean_starts[i];
        let end = if i + 1 < n { clean_starts[i + 1] } else { file_len };
        if end > start {
            out.push(SegmentByteRange {
                dur: est_dur.max(0.5),
                offset: start,
                len: end - start,
                is_init: false,
            });
        }
    }
    Some(out)
}

fn parse_vod_media_playlist(
    playlist_url: &str,
    text: &str,
    from_secs: u64,
    to_secs: u64,
) -> Result<ParsedMediaPlaylist> {
    let base = Url::parse(playlist_url).context("Invalid playlist URL")?;
    let mut init_segment_url: Option<String> = None;
    let mut all_segments = Vec::new();
    let mut pending_dur: Option<f64> = None;
    let mut is_fmp4 = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#EXT-X-MAP:") {
            if let Some(uri) = extract_quoted_uri(line) {
                if let Ok(resolved) = base.join(&uri) {
                    init_segment_url = Some(resolved.to_string());
                    is_fmp4 = true;
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let num = rest.split(',').next().unwrap_or("0").trim();
            pending_dur = Some(num.parse::<f64>().unwrap_or(0.0).max(0.0));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let dur = pending_dur.take().unwrap_or(10.0);
        let resolved = base
            .join(line)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| line.to_string());
        let low_path = resolved.split('?').next().unwrap_or("").to_ascii_lowercase();
        if low_path.ends_with(".mp4") || low_path.ends_with(".m4s") {
            is_fmp4 = true;
        }
        all_segments.push(ParsedHlsSegment {
            url: resolved,
            duration_secs: dur,
        });
    }

    let from_f = from_secs as f64;
    let to_f = if to_secs > from_secs {
        to_secs as f64
    } else {
        f64::INFINITY
    };

    let mut filtered = Vec::new();
    let mut cursor = 0.0_f64;
    for seg in all_segments {
        let seg_start = cursor;
        let seg_end = cursor + seg.duration_secs;
        cursor = seg_end;
        if seg_end <= from_f {
            continue;
        }
        if seg_start < to_f {
            filtered.push(seg);
        } else {
            break;
        }
    }

    Ok(ParsedMediaPlaylist {
        init_segment_url,
        segments: filtered,
        is_fmp4,
    })
}

async fn download_segment_with_retries(
    http: &reqwest::Client,
    url: &str,
    cancel_flag: &AtomicBool,
) -> Result<Vec<u8>> {
    let mut candidate_url = url.to_string();
    let mut last_err = anyhow!("Segment download failed");
    for attempt in 0..MAX_SEGMENT_RETRIES {
        if cancel_flag.load(Ordering::SeqCst) {
            return Err(anyhow!("Cancelled"));
        }
        match http.get(&candidate_url).send().await {
            Ok(resp) if resp.status().is_success() => {
                match resp.bytes().await {
                    Ok(b) => return Ok(b.to_vec()),
                    Err(e) => last_err = e.into(),
                }
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                // Exact XtraPlus Android DMCA handling: `-unmuted.` returns 403/404 -> fallback to `-muted.`!
                if (code == 403 || code == 404) && candidate_url.contains("-unmuted.") {
                    candidate_url = candidate_url.replace("-unmuted.", "-muted.");
                    continue;
                }
                last_err = anyhow!("Segment HTTP {code}");
            }
            Err(e) => {
                last_err = e.into();
            }
        }
        let backoff = Duration::from_millis(350 * (attempt as u64 + 1));
        tokio::time::sleep(backoff).await;
    }
    Err(last_err)
}

fn probe_ffmpeg_binary(bin: &Path) -> bool {
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

async fn remux_to_mp4_cancellable(
    ffmpeg_bin: &Path,
    input_path: &Path,
    output_mp4: &Path,
    cancel_flag: Arc<AtomicBool>,
) -> Result<()> {
    let bin = ffmpeg_bin.to_path_buf();
    let inp = input_path.to_path_buf();
    let out = output_mp4.to_path_buf();
    let res = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut cmd = std::process::Command::new(&bin);
        // Single-pass lossless remux (no `-movflags +faststart` second full-file rewrite pass -> 2x faster!)
        cmd.arg("-y")
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-i")
            .arg(&inp)
            .arg("-c")
            .arg("copy")
            .arg(&out)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn()?;
        loop {
            if cancel_flag.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&out);
                return Err(anyhow!("Remux cancelled by user"));
            }
            match child.try_wait()? {
                Some(st) => {
                    if !st.success() {
                        let _ = std::fs::remove_file(&out);
                        return Err(anyhow!("ffmpeg remux exited with {}", st));
                    }
                    return Ok(());
                }
                None => std::thread::sleep(Duration::from_millis(150)),
            }
        }
    })
    .await?;
    res
}

fn extract_quoted_uri(line: &str) -> Option<String> {
    let idx = line.find("URI=\"")?;
    let rest = &line[idx + 5..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn part_path_for(output_path: &str) -> PathBuf {
    PathBuf::from(format!("{output_path}.part"))
}

fn sanitize_filename_component(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => ' ',
            c if c.is_control() => ' ',
            _ => c,
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim().trim_matches('.');
    trimmed.chars().take(max_chars).collect::<String>().trim().to_string()
}

pub fn build_safe_filename(
    channel_name: &str,
    channel_login: &str,
    title: &str,
    quality: &str,
    from_secs: u64,
    to_secs: u64,
    duration_secs: u64,
) -> String {
    let ch = sanitize_filename_component(
        if !channel_name.trim().is_empty() {
            channel_name
        } else {
            channel_login
        },
        32,
    );
    let ti = sanitize_filename_component(title, 72);
    let ql = sanitize_filename_component(quality.split(' ').next().unwrap_or(quality), 18);
    let mut base = if !ch.is_empty() && !ti.is_empty() {
        format!("{ch} - {ti}")
    } else if !ti.is_empty() {
        ti
    } else if !ch.is_empty() {
        ch
    } else {
        "XtraPlus-Video".to_string()
    };
    if !ql.is_empty() {
        base.push_str(&format!(" [{ql}]"));
    }
    if from_secs > 0 || (to_secs > from_secs && duration_secs > 0 && to_secs < duration_secs) {
        let end_lbl = if to_secs > from_secs {
            format_hms_compact(to_secs)
        } else {
            "end".to_string()
        };
        base.push_str(&format!(" ({}-{})", format_hms_compact(from_secs), end_lbl));
    }
    base
}

fn format_hms_compact(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h{m:02}m{s:02}s")
    } else {
        format!("{m:02}m{s:02}s")
    }
}

fn unique_output_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() && !part_path_for(&first.to_string_lossy()).exists() {
        return first;
    }
    for n in 2..=999 {
        let cand = dir.join(format!("{stem} ({n}).{ext}"));
        if !cand.exists() && !part_path_for(&cand.to_string_lossy()).exists() {
            return cand;
        }
    }
    dir.join(format!("{stem}-{}.{ext}", Utc::now().timestamp()))
}

fn rand_u32_simple(seed: u64) -> u32 {
    let x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (x >> 32) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fmp4_vod_playlist_and_slices_time_range() {
        let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:10
#EXT-X-MAP:URI=\"init-0.mp4\"
#EXTINF:10.0,
0.mp4
#EXTINF:10.0,
1.mp4
#EXTINF:10.0,
2.mp4
#EXTINF:10.0,
3.mp4
#EXT-X-ENDLIST
";
        let parsed = parse_vod_media_playlist(
            "https://d1.cloudfront.net/vod/chunked/index-dvr.m3u8",
            m3u8,
            10,
            30,
        )
        .unwrap();
        assert!(parsed.is_fmp4);
        assert_eq!(
            parsed.init_segment_url.as_deref(),
            Some("https://d1.cloudfront.net/vod/chunked/init-0.mp4")
        );
        assert_eq!(parsed.segments.len(), 2);
        assert_eq!(parsed.segments[0].url, "https://d1.cloudfront.net/vod/chunked/1.mp4");
        assert_eq!(parsed.segments[1].url, "https://d1.cloudfront.net/vod/chunked/2.mp4");
    }

    #[test]
    fn sanitizes_windows_filenames_and_formats_byterange_m3u8() {
        let name = build_safe_filename("Sam:TV", "sam", "A/B*C?D \"Live\" | Test", "1080p60 (Source)", 65, 180, 600);
        assert!(!name.contains(':'));
        assert!(!name.contains('/'));
        assert!(!name.contains('*'));
        assert!(!name.contains('?'));
        assert!(!name.contains('"'));
        assert!(name.contains("[1080p60]"));
        assert!(name.contains("(01m05s-03m00s)"));

        let playlist = build_local_byterange_m3u8(
            "http://127.0.0.1:9999/local-media/dl_1/media.mp4?token=abc",
            &[
                SegmentByteRange { dur: 0.0, offset: 0, len: 512, is_init: true },
                SegmentByteRange { dur: 10.0, offset: 512, len: 1024, is_init: false },
                SegmentByteRange { dur: 9.5, offset: 1536, len: 900, is_init: false },
            ],
        );
        assert!(playlist.contains("#EXT-X-VERSION:7"));
        assert!(playlist.contains("#EXT-X-MAP:URI=\"http://127.0.0.1:9999/local-media/dl_1/media.mp4?token=abc\",BYTERANGE=\"512@0\""));
        assert!(playlist.contains("#EXT-X-BYTERANGE:1024@512"));
        assert!(playlist.contains("#EXT-X-BYTERANGE:900@1536"));
        assert!(playlist.contains("#EXT-X-ENDLIST"));
    }

    #[test]
    fn indexes_concatenated_fmp4_boxes_fast_without_reading_mdat() {
        let tmp = std::env::temp_dir().join("xtraplus_test_fmp4_boxes.mp4");
        let mut bytes = Vec::new();
        let push_box = |buf: &mut Vec<u8>, tag: &[u8; 4], payload_len: usize| {
            let sz = (8 + payload_len) as u32;
            buf.extend_from_slice(&sz.to_be_bytes());
            buf.extend_from_slice(tag);
            buf.resize(buf.len() + payload_len, 0u8);
        };
        push_box(&mut bytes, b"ftyp", 16);
        push_box(&mut bytes, b"moov", 40);
        let first_moof = bytes.len() as u64;
        push_box(&mut bytes, b"moof", 32);
        push_box(&mut bytes, b"mdat", 200);
        let second_moof = bytes.len() as u64;
        push_box(&mut bytes, b"moof", 32);
        push_box(&mut bytes, b"mdat", 250);
        std::fs::write(&tmp, &bytes).unwrap();

        let idx = index_fragmented_mp4_boxes(&tmp, 20).expect("should detect fMP4");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(idx.len(), 3);
        assert!(idx[0].is_init);
        assert_eq!(idx[0].offset, 0);
        assert_eq!(idx[0].len, first_moof);
        assert!(!idx[1].is_init);
        assert_eq!(idx[1].offset, first_moof);
        assert_eq!(idx[1].len, second_moof - first_moof);
        assert_eq!(idx[2].offset, second_moof);
        assert_eq!(idx[2].len, (bytes.len() as u64) - second_moof);
    }
}
