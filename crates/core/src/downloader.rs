use futures_util::StreamExt;
use reqwest::{header, Client, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc,
    },
    time::{Duration, Instant},
};
use crate::util::resolve_filename;
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncSeekExt, AsyncWriteExt},
    task::JoinSet,
};

#[derive(Debug, thiserror::Error)]
pub enum DlError {
    #[error("HTTP: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Disk: {0}")]
    Io(#[from] std::io::Error),
    #[error("Cancelled")]
    Cancelled,
    #[error("Paused")]
    Paused,
    #[error("Server: {0}")]
    Server(String),
    #[error("Task: {0}")]
    Join(#[from] tokio::task::JoinError),
}

#[derive(Clone, Debug)]
pub struct DownloadRequest {
    pub url: String,
    pub dest: PathBuf,
    pub segments: usize,
    /// Extra headers: Referer, Cookie, User-Agent, etc.
    pub headers: Vec<(String, String)>,
}

/// Status that the GUI can read/change at any time (thread-safe).
#[derive(Clone, Default)]
pub struct DownloadHandle {
    pub downloaded: Arc<AtomicU64>,
    pub total: Arc<AtomicU64>, // 0 = unknown
    pub cancel: Arc<AtomicBool>, // true -> stop and delete the temporary file
    pub pause: Arc<AtomicBool>,  // true -> stop but keep progress
    /// Speed limit in bytes/sec for this file. 0 = unlimited. Can be changed while running.
    pub speed_limit: Arc<AtomicU64>,
    pub throttle: Arc<Throttle>,
}

/// Speed limiter shared by all segments of one file.
pub struct Throttle {
    start: Instant,
    next_ns: AtomicU64,
}

impl Default for Throttle {
    fn default() -> Self {
        Self { start: Instant::now(), next_ns: AtomicU64::new(0) }
    }
}

impl Throttle {
    /// Record the `bytes` just written; return how long the caller must wait
    /// so the average speed does not exceed `limit` bytes/sec.
    fn reserve(&self, bytes: u64, limit: u64) -> Duration {
        let now = self.start.elapsed().as_nanos() as u64;
        let cost = (bytes as u128 * 1_000_000_000u128 / limit as u128) as u64;
        let prev = self
            .next_ns
            .fetch_update(Relaxed, Relaxed, |n| Some(n.max(now) + cost))
            .unwrap_or(now);
        let end = prev.max(now) + cost;
        Duration::from_nanos(end.saturating_sub(now))
    }
}

/// Result of the initial probe of the server.
#[derive(Clone, Debug)]
pub struct FileInfo {
    /// Real file name (from Content-Disposition / final URL / Content-Type).
    pub name: String,
    pub total: Option<u64>,
    pub ranged: bool,
    pub content_type: Option<String>,
}

/// One file chunk: bytes [start, end], `done` = bytes already saved.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct SegState {
    start: u64,
    end: u64,
    done: u64,
}

/// Contents of the `<name>.part.json` file next to the temporary file.
#[derive(Serialize, Deserialize)]
struct ResumeState {
    url: String,
    total: u64,
    segs: Vec<SegState>,
}

fn build(client: &Client, req: &DownloadRequest, range: Option<String>) -> RequestBuilder {
    let mut rb = client.get(&req.url);
    for (k, v) in &req.headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    if let Some(r) = range {
        rb = rb.header(header::RANGE, r);
    }
    rb
}

/// Send a request, but keep it interruptible via the Pause/Cancel buttons.
/// (Without this, a slow-to-respond server could make Pause/Cancel wait a long time.)
async fn send_cancellable(
    rb: RequestBuilder,
    h: &DownloadHandle,
    halt: &AtomicBool,
) -> Result<Response, DlError> {
    let fut = rb.send();
    tokio::pin!(fut);
    loop {
        if h.cancel.load(Relaxed) {
            return Err(DlError::Cancelled);
        }
        if h.pause.load(Relaxed) || halt.load(Relaxed) {
            return Err(DlError::Paused);
        }
        tokio::select! {
            res = &mut fut => return Ok(res?),
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn state_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(".part.json");
    PathBuf::from(s)
}

/// Read the progress saved on disk (downloaded bytes, total size), used when the app opens again.
pub fn saved_progress(dest: &Path) -> Option<(u64, u64)> {
    if dest.as_os_str().is_empty() {
        return None;
    }
    let bytes = std::fs::read(state_path(dest)).ok()?;
    let st: ResumeState = serde_json::from_slice(&bytes).ok()?;
    Some((st.segs.iter().map(|x| x.done).sum(), st.total))
}

/// Delete the temporary file + progress file (used when a download is cancelled).
pub fn discard(dest: &Path) {
    if dest.as_os_str().is_empty() {
        return;
    }
    let _ = std::fs::remove_file(part_path(dest));
    let _ = std::fs::remove_file(state_path(dest));
}

/// Probe the server: file size, Range support, and the real file name.
pub async fn probe(
    client: &Client,
    req: &DownloadRequest,
    h: &DownloadHandle,
) -> Result<FileInfo, DlError> {
    let resp = send_cancellable(
        build(client, req, Some("bytes=0-0".into())),
        h,
        &AtomicBool::new(false),
    )
    .await?
    .error_for_status()?;

    let final_url = resp.url().to_string();
    let cd = resp
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).to_string());
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or("").trim().to_ascii_lowercase());

    let name = resolve_filename(&req.url, &final_url, cd.as_deref(), content_type.as_deref());

    let (total, ranged) = if resp.status() == StatusCode::PARTIAL_CONTENT {
        let total = resp
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit('/').next())
            .and_then(|s| s.parse::<u64>().ok());
        (total, total.is_some())
    } else {
        (resp.content_length(), false)
    };

    Ok(FileInfo { name, total, ranged, content_type })
}

pub async fn download(
    client: Client,
    req: DownloadRequest,
    h: DownloadHandle,
    info: Option<FileInfo>,
) -> Result<(), DlError> {
    // `info` is already present if the caller just probed the server; otherwise (resume), probe again.
    let info = match info {
        Some(i) => i,
        None => probe(&client, &req, &h).await?,
    };
    let (total, ranged) = (info.total, info.ranged);
    h.total.store(total.unwrap_or(0), Relaxed);
    let part = part_path(&req.dest);
    let state = state_path(&req.dest);

    let result = match (total, ranged) {
        (Some(t), true) if t > 0 => multi(&client, &req, &part, &state, t, &h).await,
        _ => single(&client, &req, &part, &h).await,
    };

    match result {
        Ok(()) => {
            tokio::fs::rename(&part, &req.dest).await?;
            let _ = tokio::fs::remove_file(&state).await;
            Ok(())
        }
        Err(DlError::Cancelled) => {
            discard(&req.dest);
            Err(DlError::Cancelled)
        }
        // Paused / other errors: keep the .part and .part.json files so the download can resume.
        Err(e) => Err(e),
    }
}

/// Read the data stream from the server and write it to disk, while checking the pause/cancel flags.
async fn pump(
    resp: reqwest::Response,
    file: &mut File,
    h: &DownloadHandle,
    halt: &AtomicBool,
    seg_done: Option<&AtomicU64>,
) -> Result<(), DlError> {
    let mut stream = resp.bytes_stream();

    let result: Result<(), DlError> = async {
        loop {
            if h.cancel.load(Relaxed) {
                return Err(DlError::Cancelled);
            }
            if h.pause.load(Relaxed) || halt.load(Relaxed) {
                return Err(DlError::Paused);
            }
            // 1-second timeout: keeps Pause responsive even when the server is slow
            match tokio::time::timeout(Duration::from_secs(1), stream.next()).await {
                Err(_) => continue,
                Ok(None) => return Ok(()),
                Ok(Some(chunk)) => {
                    let chunk = chunk?;
                    file.write_all(&chunk).await?;
                    let n = chunk.len() as u64;
                    if let Some(s) = seg_done {
                        s.fetch_add(n, Relaxed);
                    }
                    h.downloaded.fetch_add(n, Relaxed);

                    // Per-file speed limit (0 = unlimited).
                    let limit = h.speed_limit.load(Relaxed);
                    if limit > 0 {
                        let mut wait = h.throttle.reserve(n, limit);
                        while !wait.is_zero() {
                            let step = wait.min(Duration::from_millis(200));
                            tokio::time::sleep(step).await;
                            wait -= step;
                            if h.cancel.load(Relaxed) {
                                return Err(DlError::Cancelled);
                            }
                            if h.pause.load(Relaxed) || halt.load(Relaxed) {
                                return Err(DlError::Paused);
                            }
                        }
                    }
                }
            }
        }
    }
    .await;

    // Make sure all bytes we counted have actually reached the disk.
    let _ = file.flush().await;
    result
}

/// Fallback mode (server without Range). Not resumable: starts from the beginning.
async fn single(
    client: &Client,
    req: &DownloadRequest,
    path: &Path,
    h: &DownloadHandle,
) -> Result<(), DlError> {
    h.downloaded.store(0, Relaxed);
    let resp = send_cancellable(build(client, req, None), h, &AtomicBool::new(false))
        .await?
        .error_for_status()?;
    let mut file = File::create(path).await?;
    pump(resp, &mut file, h, &AtomicBool::new(false), None).await
}

fn plan(total: u64, segments: usize) -> Vec<SegState> {
    let n = segments.max(1) as u64;
    let chunk = total.div_ceil(n);
    (0..n)
        .filter_map(|i| {
            let start = i * chunk;
            if start >= total {
                return None;
            }
            let end = ((i + 1) * chunk).min(total) - 1;
            Some(SegState { start, end, done: 0 })
        })
        .collect()
}

/// Load old progress only if the URL, size, and .part file still match.
async fn load_state(path: &Path, url: &str, total: u64, part: &Path) -> Option<Vec<SegState>> {
    let bytes = tokio::fs::read(path).await.ok()?;
    let st: ResumeState = serde_json::from_slice(&bytes).ok()?;
    let meta = tokio::fs::metadata(part).await.ok()?;
    (st.url == url && st.total == total && meta.len() == total).then_some(st.segs)
}

async fn save_state(path: &Path, url: &str, total: u64, segs: &[SegState], done: &[AtomicU64]) {
    let segs = segs
        .iter()
        .zip(done)
        .map(|(s, d)| SegState { start: s.start, end: s.end, done: d.load(Relaxed) })
        .collect();
    let st = ResumeState { url: url.to_string(), total, segs };
    if let Ok(json) = serde_json::to_vec(&st) {
        let _ = tokio::fs::write(path, json).await;
    }
}

async fn multi(
    client: &Client,
    req: &DownloadRequest,
    part: &Path,
    state: &Path,
    total: u64,
    h: &DownloadHandle,
) -> Result<(), DlError> {
    // Resume from old progress if available, otherwise start fresh.
    let segs = match load_state(state, &req.url, total, part).await {
        Some(s) => s,
        None => {
            let f = File::create(part).await?;
            f.set_len(total).await?;
            drop(f);
            plan(total, req.segments)
        }
    };

    let done: Arc<Vec<AtomicU64>> =
        Arc::new(segs.iter().map(|s| AtomicU64::new(s.done)).collect());
    h.downloaded.store(segs.iter().map(|s| s.done).sum::<u64>(), Relaxed);

    let halt = Arc::new(AtomicBool::new(false)); // used to stop the other segments if one fails
    let mut set = JoinSet::new();

    for (i, s) in segs.iter().enumerate() {
        let begin = s.start + s.done;
        if begin > s.end {
            continue; // this segment is already complete
        }
        let end = s.end;
        let (c, r, p, hh, d, hl) = (
            client.clone(),
            req.clone(),
            part.to_path_buf(),
            h.clone(),
            done.clone(),
            halt.clone(),
        );
        set.spawn(async move { fetch_range(&c, &r, &p, begin, end, &d[i], &hh, &hl).await });
    }

    let mut err: Option<DlError> = None;
    let mut paused = false;
    let mut tick = tokio::time::interval(Duration::from_secs(2));

    loop {
        tokio::select! {
            res = set.join_next() => {
                let Some(res) = res else { break };
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(DlError::Paused)) => paused = true,
                    Ok(Err(e)) => { halt.store(true, Relaxed); let _ = err.get_or_insert(e); }
                    Err(e) => { halt.store(true, Relaxed); let _ = err.get_or_insert(DlError::Join(e)); }
                }
            }
            // save progress every 2 seconds (in case the app crashes or is closed)
            _ = tick.tick() => save_state(state, &req.url, total, &segs, &done).await,
        }
    }

    if err.is_some() || paused {
        save_state(state, &req.url, total, &segs, &done).await;
    }
    if let Some(e) = err {
        return Err(e);
    }
    if paused {
        return Err(DlError::Paused);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn fetch_range(
    client: &Client,
    req: &DownloadRequest,
    path: &Path,
    begin: u64,
    end: u64,
    seg_done: &AtomicU64,
    h: &DownloadHandle,
    halt: &AtomicBool,
) -> Result<(), DlError> {
    let resp = send_cancellable(build(client, req, Some(format!("bytes={begin}-{end}"))), h, halt)
        .await?
        .error_for_status()?;
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return Err(DlError::Server("server ignored the Range header".into()));
    }
    let mut file = OpenOptions::new().write(true).open(path).await?;
    file.seek(SeekFrom::Start(begin)).await?;
    pump(resp, &mut file, h, halt, Some(seg_done)).await
}
