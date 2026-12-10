use directories::ProjectDirs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub is_portable: bool,
    pub data_dir: PathBuf,
    pub config_file: PathBuf,
    pub db_file: PathBuf,
    pub logs_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));

        let portable_flag = exe_dir.join("portable.txt");
        let is_portable = portable_flag.exists();

        let data_dir = if is_portable {
            exe_dir.join("data")
        } else if let Some(proj) = ProjectDirs::from("com", "razeNFR", "XtraPlusDesktop") {
            proj.data_dir().to_path_buf()
        } else {
            exe_dir.join("data")
        };

        let cache_dir = if is_portable {
            data_dir.join("cache")
        } else if let Some(proj) = ProjectDirs::from("com", "razeNFR", "XtraPlusDesktop") {
            proj.cache_dir().to_path_buf()
        } else {
            data_dir.join("cache")
        };

        let paths = Self {
            is_portable,
            config_file: data_dir.join("config.json"),
            db_file: data_dir.join("xtraplus.db"),
            logs_dir: data_dir.join("logs"),
            downloads_dir: data_dir.join("downloads"),
            data_dir,
            cache_dir,
        };
        let _ = paths.ensure_dirs();
        paths
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(&self.logs_dir)?;
        std::fs::create_dir_all(&self.downloads_dir)?;
        std::fs::create_dir_all(&self.cache_dir)?;
        Ok(())
    }

    /// Locates `libmpv-2.dll` across standard locations (exe dir, `./libs`, and ancestor `libs/`).
    pub fn find_libmpv_dll() -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        for start in [
            std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())),
            std::env::current_dir().ok(),
        ]
        .into_iter()
        .flatten()
        {
            let mut dir = Some(start.as_path());
            for _ in 0..5 {
                if let Some(d) = dir {
                    candidates.push(d.join("libmpv-2.dll"));
                    candidates.push(d.join("libs").join("libmpv-2.dll"));
                    dir = d.parent();
                }
            }
        }
        candidates.into_iter().find(|p| p.exists())
    }

    pub fn from_root(root: &Path) -> Self {
        Self {
            is_portable: true,
            config_file: root.join("config.json"),
            db_file: root.join("xtraplus.db"),
            logs_dir: root.join("logs"),
            downloads_dir: root.join("downloads"),
            cache_dir: root.join("cache"),
            data_dir: root.to_path_buf(),
        }
    }
}
