use percent_encoding::percent_decode_str;
use std::path::{Path, PathBuf};

/// Remove Windows-illegal characters from a file name.
pub fn sanitize_filename(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let t = cleaned.trim().trim_end_matches(|c| c == '.' || c == ' ');
    t.chars().take(150).collect()
}

fn name_from_url(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    let seg = u.path_segments()?.last()?.to_string();
    let dec = percent_decode_str(&seg).decode_utf8_lossy().to_string();
    let n = sanitize_filename(&dec);
    if n.is_empty() {
        None
    } else {
        Some(n)
    }
}

/// Best-guess file name from the URL alone (used before contacting the server).
pub fn filename_from_url(url: &str) -> String {
    name_from_url(url).unwrap_or_else(|| "download".to_string())
}

/// Extract the file name from the `Content-Disposition` header.
fn parse_content_disposition(cd: &str) -> Option<String> {
    let lower = cd.to_ascii_lowercase();

    // RFC 5987 form: filename*=UTF-8''name%20file.mp4 (preferred)
    if let Some(i) = lower.find("filename*=") {
        let v = cd[i + 10..].split(';').next()?.trim();
        let enc = v.splitn(3, '\'').nth(2).unwrap_or(v);
        let dec = percent_decode_str(enc).decode_utf8_lossy().to_string();
        let dec = dec.trim_matches('"').to_string();
        if !dec.is_empty() {
            return Some(dec);
        }
    }

    // Common form: filename="name file.mp4"
    if let Some(i) = lower.find("filename=") {
        let v = cd[i + 9..].trim_start();
        let name = if let Some(rest) = v.strip_prefix('"') {
            rest.split('"').next()?.to_string()
        } else {
            v.split(';').next()?.trim().to_string()
        };
        if !name.is_empty() {
            return Some(percent_decode_str(&name).decode_utf8_lossy().to_string());
        }
    }
    None
}

fn ext_from_mime(m: &str) -> Option<&'static str> {
    Some(match m {
        "video/mp4" => "mp4",
        "video/x-matroska" => "mkv",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "video/x-msvideo" => "avi",
        "video/mpeg" => "mpg",
        "audio/mpeg" => "mp3",
        "audio/mp4" | "audio/x-m4a" => "m4a",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/ogg" => "ogg",
        "audio/aac" => "aac",
        "application/pdf" => "pdf",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/x-rar-compressed" | "application/vnd.rar" => "rar",
        "application/x-7z-compressed" => "7z",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-tar" => "tar",
        "application/x-iso9660-image" => "iso",
        "application/msword" => "doc",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/vnd.android.package-archive" => "apk",
        "application/x-msdownload" | "application/vnd.microsoft.portable-executable" => "exe",
        "application/x-msi" => "msi",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "text/plain" => "txt",
        "text/csv" => "csv",
        _ => return None,
    })
}

/// Determine the REAL file name from the server response.
/// Order: Content-Disposition -> final URL (after redirects) -> original URL.
/// If the extension is missing/odd (e.g. .php), fill it in from Content-Type.
pub fn resolve_filename(
    url: &str,
    final_url: &str,
    content_disposition: Option<&str>,
    content_type: Option<&str>,
) -> String {
    let mut name = content_disposition
        .and_then(parse_content_disposition)
        .map(|n| {
            let base = n.rsplit(['/', '\\']).next().unwrap_or("").to_string();
            sanitize_filename(&base)
        })
        .filter(|n| !n.is_empty())
        .or_else(|| name_from_url(final_url))
        .or_else(|| name_from_url(url))
        .unwrap_or_else(|| "download".to_string());

    let p = Path::new(&name);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let dynamic = matches!(
        ext.as_deref(),
        None | Some("php" | "asp" | "aspx" | "jsp" | "cgi" | "bin" | "html" | "htm" | "do" | "action")
    );

    if dynamic {
        if let Some(new_ext) = content_type.and_then(ext_from_mime) {
            let stem = if ext.is_some() {
                p.file_stem().and_then(|s| s.to_str()).unwrap_or("download").to_string()
            } else {
                name.clone()
            };
            name = format!("{stem}.{new_ext}");
        }
    }
    name
}

/// Free = neither the final file nor the temporary (.part) file exists.
fn is_free(p: &Path) -> bool {
    let mut part = p.as_os_str().to_owned();
    part.push(".part");
    !p.exists() && !Path::new(&part).exists()
}

/// If the file already exists, append " (1)", " (2)", etc.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    unique_path_with(dir, name, |_| false)
}

/// Like `unique_path`, but `taken` can mark names already used by another download.
pub fn unique_path_with(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let free = |p: &Path| is_free(p) && !taken(p);

    let first = dir.join(name);
    if free(&first) {
        return first;
    }
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = p.extension().and_then(|s| s.to_str());
    for i in 1.. {
        let cand = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let path = dir.join(cand);
        if free(&path) {
            return path;
        }
    }
    unreachable!()
}

/// Determine the sub-folder from the file extension (similar to IDM categories).
pub fn category_for(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" | "opus" | "mid" | "midi" => "Music",
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "mpg" | "mpeg" | "3gp" => "Videos",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "rtf" | "odt" | "ods"
        | "odp" | "csv" | "epub" | "md" => "Documents",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "iso" => "Compressed",
        "exe" | "msi" | "msix" | "appx" | "apk" | "dmg" | "deb" | "rpm" | "bat" => "Programs",
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "svg" | "ico" | "tif" | "tiff" | "heic" => "Images",
        _ => "Other",
    }
}

/// Extension label for the UI icon, e.g. "MP4".
pub fn ext_label(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_uppercase().chars().take(4).collect::<String>())
        .unwrap_or_else(|| "FILE".to_string())
}
