use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub fn data_dir() -> PathBuf {
    let new = ProjectDirs::from("com", "Droven", "Droven")
        .map(|d| d.data_local_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    // One-time migration from the old RustDM data folder.
    if !new.exists() {
        if let Some(old) = ProjectDirs::from("com", "RustDM", "RustDM")
            .map(|d| d.data_local_dir().to_path_buf())
        {
            if old.is_dir() {
                if let Some(parent) = new.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::rename(&old, &new);
            }
        }
    }

    new
}

/// Windows default Downloads folder (used as the starting location in the picker).
pub fn default_download_dir() -> PathBuf {
    UserDirs::new()
        .and_then(|u| u.download_dir().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Settings stored in `settings.json`.
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Settings {
    pub download_dir: Option<PathBuf>,
    /// Number of downloads the queue may run at the same time.
    #[serde(default)]
    pub max_parallel: Option<usize>,
    /// UI language code (see `i18n::LANGUAGES`).
    #[serde(default)]
    pub language: Option<String>,
    /// "dark" or "light".
    #[serde(default)]
    pub theme: Option<String>,
    /// Set once the first-run screen has been completed.
    #[serde(default)]
    pub onboarded: bool,
    /// One-time queue schedule, "HH:MM" in local time. Cleared after it fires.
    #[serde(default)]
    pub schedule_start: Option<String>,
    #[serde(default)]
    pub schedule_stop: Option<String>,
    /// Turn the computer off when the whole queue finishes.
    #[serde(default)]
    pub queue_shutdown: bool,
}

pub fn load_settings(dir: &Path) -> Settings {
    fs::read(dir.join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_settings(dir: &Path, s: &Settings) {
    let _ = fs::create_dir_all(dir);
    if let Ok(json) = serde_json::to_vec_pretty(s) {
        let _ = fs::write(dir.join("settings.json"), json);
    }
}

/// Read settings, modify them, then save again (other fields are preserved).
pub fn update_settings(dir: &Path, f: impl FnOnce(&mut Settings)) {
    let mut s = load_settings(dir);
    f(&mut s);
    save_settings(dir, &s);
}

/// Native Windows folder picker. `None` when the user presses Cancel.
pub fn pick_folder(start: &Path) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(crate::i18n::pick_folder_title())
        .set_directory(start)
        .pick_folder()
}

/// Secret token so only our extension can send downloads to the app.
pub fn load_or_create_token(dir: &PathBuf) -> String {
    let path = dir.join("token.txt");
    if let Ok(s) = fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    let t = uuid::Uuid::new_v4().simple().to_string();
    let _ = fs::create_dir_all(dir);
    let _ = fs::write(&path, &t);
    t
}
