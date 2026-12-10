use anyhow::Result;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct DownloadJob {
    pub id: String,
    pub title: String,
    pub output_path: PathBuf,
    pub progress_percent: f32,
}

/// Multi-threaded HLS VOD downloader & live recorder foundation (expanded in Milestone 6).
pub struct Downloader {
    output_dir: PathBuf,
}

impl Downloader {
    pub fn new(output_dir: PathBuf) -> Self {
        Self { output_dir }
    }

    pub fn output_dir(&self) -> &PathBuf {
        &self.output_dir
    }

    pub fn ensure_dir(&self) -> Result<()> {
        std::fs::create_dir_all(&self.output_dir)?;
        Ok(())
    }
}
