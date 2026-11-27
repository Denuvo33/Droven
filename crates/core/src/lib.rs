//! Download engine (no GUI). Reusable by any GUI or CLI.
mod downloader;
mod util;

pub use downloader::{discard, download, probe, saved_progress, DlError, DownloadHandle, DownloadRequest, FileInfo};
pub use util::{
    category_for, ext_label, filename_from_url, resolve_filename, unique_path, unique_path_with,
};
