use std::{
    fs,
    io,
    path::{Path, PathBuf},
};

// Extension files are embedded into the .exe at compile time.
const CHROME_MANIFEST: &str = include_str!("../../../extension/manifest.json");
const BACKGROUND: &str = include_str!("../../../extension/background.js");
const LOGO: &[u8] = include_bytes!("../../../logo.png");

// Firefox requires Mozilla-signed add-ons, so we ship the already-signed .xpi
// and let the user install it with a simple drag and drop.
const FIREFOX_XPI: &[u8] = include_bytes!("../../../droven-firefox.xpi");

#[cfg(windows)]
fn open_folder(dir: &Path) {
    let _ = std::process::Command::new("explorer").arg(dir).spawn();
}
#[cfg(not(windows))]
fn open_folder(dir: &Path) {
    let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
}

#[cfg(windows)]
fn reveal(file: &Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", file.display()))
        .spawn();
}
#[cfg(not(windows))]
fn reveal(file: &Path) {
    if let Some(p) = file.parent() {
        open_folder(p);
    }
}

/// Chrome / Edge / Brave: write the unpacked extension folder ("Load unpacked"), then open it in Explorer.
pub fn install_chrome(data_dir: &Path) -> io::Result<PathBuf> {
    let dir = data_dir.join("extension");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("manifest.json"), CHROME_MANIFEST)?;
    fs::write(dir.join("background.js"), BACKGROUND)?;
    fs::write(dir.join("logo.png"), LOGO)?;
    let _ = fs::remove_file(dir.join("config.json")); // leftover from an older version (tokens now come from pairing)
    open_folder(&dir);
    Ok(dir)
}

/// Firefox: write the embedded Mozilla-signed .xpi, then highlight it in Explorer.
pub fn install_firefox(data_dir: &Path) -> io::Result<PathBuf> {
    let dir = data_dir.join("extension-firefox");
    fs::create_dir_all(&dir)?;
    let xpi = dir.join("droven-firefox.xpi");
    fs::write(&xpi, FIREFOX_XPI)?;
    reveal(&xpi);
    Ok(xpi)
}
