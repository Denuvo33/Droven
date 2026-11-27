use crate::{db::Db, DetailInfo, DownloadItem, MainWindow};
use idm_core::{
    category_for, discard, download, ext_label, filename_from_url, probe, saved_progress,
    unique_path_with, DlError, DownloadHandle, DownloadRequest,
};
use slint::{Model, VecModel, Weak};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::Duration,
};

// The master model (containing ALL downloads) may only be touched from the UI thread,
// so it lives in a thread_local. The UI tabs only filter this model.
thread_local! {
    static MASTER: RefCell<Option<Rc<VecModel<DownloadItem>>>> = const { RefCell::new(None) };
    // id -> row position, rebuilt whenever rows are added or removed, so a progress
    // tick can update its row without scanning the whole list.
    static ROW_INDEX: RefCell<HashMap<i32, usize>> = RefCell::new(HashMap::new());
}

pub fn set_master(m: Rc<VecModel<DownloadItem>>) {
    MASTER.with(|c| *c.borrow_mut() = Some(m));
    ROW_INDEX.with(|c| c.borrow_mut().clear());
}

fn with_model<R>(f: impl FnOnce(&VecModel<DownloadItem>) -> R) -> Option<R> {
    MASTER.with(|c| c.borrow().as_ref().map(|m| f(m)))
}

/// Rebuild the id -> row position map (after rows were inserted or removed).
fn reindex_rows(m: &VecModel<DownloadItem>) {
    ROW_INDEX.with(|c| {
        let mut idx = c.borrow_mut();
        idx.clear();
        for i in 0..m.row_count() {
            if let Some(it) = m.row_data(i) {
                idx.insert(it.id, i);
            }
        }
    });
}

/// Position and data of row `id`. A stale position is repaired by rebuilding the
/// map once, instead of scanning the whole list on every progress update.
fn find_row(m: &VecModel<DownloadItem>, id: i32) -> Option<(usize, DownloadItem)> {
    if let Some(i) = ROW_INDEX.with(|c| c.borrow().get(&id).copied()) {
        if let Some(it) = m.row_data(i) {
            if it.id == id {
                return Some((i, it));
            }
        }
    }
    reindex_rows(m);
    let i = ROW_INDEX.with(|c| c.borrow().get(&id).copied())?;
    m.row_data(i).map(|it| (i, it))
}

/// One download tracked by Droven (running, paused, queued, failed, or completed).
struct Job {
    req: DownloadRequest,
    handle: DownloadHandle,
    running: bool,
    done: bool,
    resolved: bool, // real file name and destination folder are already determined
    total: u64,
    limit_kb: u64, // speed limit KB/s, 0 = unlimited
    added: String,
    category: &'static str,
    queued: bool,     // waiting its turn in the queue
    from_queue: bool, // started by the queue (not manually)
    requeue: bool,    // if paused by the system, put it back in the queue
    shutdown: bool,   // turn the computer off when this one finishes
    // Wakes the progress monitor the moment Pause/Cancel is pressed, so the download
    // stops without waiting for the next 500 ms tick.
    wake: Arc<tokio::sync::Notify>,
}

enum Outcome {
    Done,
    Cancelled,
    Paused,
    Failed(String),
}

#[derive(Clone)]
pub struct Manager {
    rt: tokio::runtime::Handle,
    ui: Weak<MainWindow>,
    jobs: Arc<Mutex<HashMap<i32, Job>>>,
    // Serializes destination-path allocation, so the jobs lock is never held
    // while the filesystem is being checked.
    path_lock: Arc<Mutex<()>>,
    db: Arc<Db>,
    dir: Arc<Mutex<PathBuf>>,
    client: reqwest::Client,
    queue_on: Arc<AtomicBool>,
    max_parallel: Arc<AtomicUsize>,
    queue_shutdown: Arc<AtomicBool>,
    shutdown_requested: Arc<AtomicBool>,
}

fn outcome_of(e: DlError) -> Outcome {
    match e {
        DlError::Cancelled => Outcome::Cancelled,
        DlError::Paused => Outcome::Paused,
        e => Outcome::Failed(e.to_string()),
    }
}

fn fmt_bytes(b: u64) -> String {
    const U: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", U[i])
}

#[cfg(windows)]
fn reveal(path: &Path) {
    use std::os::windows::process::CommandExt;
    let _ = Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn();
}
#[cfg(not(windows))]
fn reveal(path: &Path) {
    if let Some(p) = path.parent() {
        let _ = Command::new("xdg-open").arg(p).spawn();
    }
}

#[cfg(windows)]
fn open_path(path: &Path) {
    let _ = Command::new("explorer").arg(path).spawn();
}
#[cfg(not(windows))]
fn open_path(path: &Path) {
    let _ = Command::new("xdg-open").arg(path).spawn();
}

impl Manager {
    pub fn new(
        rt: tokio::runtime::Handle,
        ui: Weak<MainWindow>,
        dir: PathBuf,
        db: Arc<Db>,
        max_parallel: usize,
    ) -> Self {
        Self {
            rt,
            ui,
            jobs: Default::default(),
            path_lock: Default::default(),
            db,
            dir: Arc::new(Mutex::new(dir)),
            client: reqwest::Client::new(),
            queue_on: Arc::new(AtomicBool::new(false)),
            max_parallel: Arc::new(AtomicUsize::new(max_parallel.clamp(1, 10))),
            queue_shutdown: Arc::new(AtomicBool::new(false)),
            shutdown_requested: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn dir(&self) -> PathBuf {
        self.dir.lock().unwrap().clone()
    }

    /// Change the main folder. Only applies to new downloads.
    pub fn set_dir(&self, p: PathBuf) {
        *self.dir.lock().unwrap() = p;
    }

    fn notify(&self, msg: String) {
        let _ = self.ui.upgrade_in_event_loop(move |ui| ui.set_status_text(msg.into()));
    }

    pub fn queue_is_running(&self) -> bool {
        self.queue_on.load(Relaxed)
    }

    pub fn set_queue_shutdown(&self, on: bool) {
        self.queue_shutdown.store(on, Relaxed);
    }

    /// Warn the user, then shut the computer down with a 60 second grace period.
    fn request_shutdown(&self) {
        if self.shutdown_requested.swap(true, Relaxed) {
            return;
        }
        let l = crate::i18n::t();
        let text = l.shutdown_notice.replace("{seconds}", "60");
        self.notify(text.clone());
        let title = l.shutdown_title.to_string();
        let _ = self.ui.upgrade_in_event_loop(move |ui| {
            ui.set_info_title(title.clone().into());
            ui.set_info_text(text.clone().into());
            ui.set_show_info(true);
        });
        crate::shutdown_computer();
    }

    /// Delete a temporary (.part) file in the background instead of on the UI thread.
    fn spawn_discard(&self, dest: PathBuf) {
        if dest.as_os_str().is_empty() {
            return;
        }
        self.rt.spawn_blocking(move || discard(&dest));
    }

    fn reveal_new_download(&self) {
        let _ = self.ui.upgrade_in_event_loop(move |ui| {
            if crate::show_download_window(&ui) {
                ui.set_filter(0);
            }
        });
    }

    fn update_row(&self, id: i32, f: impl FnOnce(&mut DownloadItem) + Send + 'static) {
        let _ = self.ui.upgrade_in_event_loop(move |_ui| {
            with_model(|m| {
                if let Some((i, mut it)) = find_row(m, id) {
                    f(&mut it);
                    m.set_row_data(i, it);
                }
            });
        });
    }

    fn remove_rows(&self, ids: Vec<i32>) {
        let _ = self.ui.upgrade_in_event_loop(move |_ui| {
            with_model(|m| {
                let mut i = m.row_count();
                while i > 0 {
                    i -= 1;
                    if let Some(r) = m.row_data(i) {
                        if ids.contains(&r.id) {
                            m.remove(i);
                        }
                    }
                }
                reindex_rows(m);
            });
        });
    }

    // ------------------------------------------------------------------
    // History
    // ------------------------------------------------------------------

    /// Load history from SQLite when the app opens. MUST be called from the UI thread.
    pub fn restore(&self) {
        let records = self.db.load_all();
        let mut items: Vec<DownloadItem> = Vec::with_capacity(records.len());

        {
            let mut jobs = self.jobs.lock().unwrap();
            for r in records {
                let dest = PathBuf::from(&r.dest);
                let done = r.state == "D";
                let queued = r.state == "Q";
                let failed = r.state == "F";

                // The latest progress lives in the .part.json file (saved every 2 seconds by the download engine).
                let (mut downloaded, mut total) = (r.downloaded, r.total);
                if !done {
                    if let Some((d, t)) = saved_progress(&dest) {
                        downloaded = d;
                        total = t;
                    }
                }

                let progress = if done {
                    1.0
                } else if total > 0 {
                    downloaded as f32 / total as f32
                } else {
                    0.0
                };
                let size_text = if done {
                    fmt_bytes(total)
                } else if total > 0 {
                    format!("{} / {}", fmt_bytes(downloaded), fmt_bytes(total))
                } else {
                    String::new()
                };
                let status = match r.state.as_str() {
                    "D" => "completed",
                    "Q" => "queued",
                    "F" => "failed",
                    _ => "paused", // includes downloads that were running when the app closed
                };
                let category = category_for(&r.name);

                items.push(DownloadItem {
                    id: r.id,
                    name: r.name.clone().into(),
                    status: status.into(),
                    error: r.error.clone().into(),
                    progress,
                    size_text: size_text.into(),
                    speed_text: "".into(),
                    running: false,
                    finished: done,
                    category: category.into(),
                    ext: ext_label(&r.name).into(),
                    queued,
                    failed,
                });

                jobs.insert(
                    r.id,
                    Job {
                        req: DownloadRequest { url: r.url, dest, segments: 8, headers: r.headers },
                        handle: DownloadHandle::default(),
                        running: false,
                        done,
                        resolved: r.resolved,
                        total,
                        limit_kb: r.limit_kb,
                        added: r.added,
                        category,
                        queued,
                        from_queue: false,
                        requeue: false,
                        shutdown: r.shutdown,
                        wake: Arc::new(tokio::sync::Notify::new()),
                    },
                );
            }
        }

        items.reverse(); // newest first
        with_model(|m| {
            for it in items {
                m.push(it);
            }
            reindex_rows(m);
        });
        self.refresh_queue_ui();
    }

    /// Called when the app closes: pause all running downloads and wait for their progress
    /// to be saved, so they can resume safely the next time the app opens.
    pub fn shutdown(&self) {
        self.queue_on.store(false, Relaxed);
        {
            let mut jobs = self.jobs.lock().unwrap();
            for j in jobs.values_mut() {
                if j.running {
                    j.requeue = j.from_queue; // queue downloads go back to "Queued"
                    j.handle.pause.store(true, Relaxed);
                }
            }
        }
        for _ in 0..50 {
            if !self.jobs.lock().unwrap().values().any(|j| j.running) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    // ------------------------------------------------------------------
    // Queue
    // ------------------------------------------------------------------

    pub fn refresh_queue_ui(&self) {
        let waiting = self
            .jobs
            .lock()
            .unwrap()
            .values()
            .filter(|j| j.queued && !j.running && !j.done)
            .count() as i32;
        let on = self.queue_on.load(Relaxed);
        let max = self.max_parallel.load(Relaxed) as i32;
        let _ = self.ui.upgrade_in_event_loop(move |ui| {
            ui.set_queued_count(waiting);
            ui.set_queue_running(on);
            ui.set_max_parallel(max);
        });
    }

    /// Scheduler: if the queue is active and a slot is free, start the next queued file
    /// (the one added earlier is downloaded earlier).
    pub fn schedule(&self) {
        if self.queue_on.load(Relaxed) {
            loop {
                let next = {
                    let jobs = self.jobs.lock().unwrap();
                    let running = jobs.values().filter(|j| j.running).count();
                    if running >= self.max_parallel.load(Relaxed) {
                        None
                    } else {
                        jobs.iter()
                            .filter(|(_, j)| j.queued && !j.running && !j.done)
                            .map(|(id, _)| *id)
                            .min()
                    }
                };
                let Some(id) = next else { break };
                self.run(id, true);
            }

            // Queue is drained and nothing else from the queue is running -> queue finished.
            let idle = {
                let jobs = self.jobs.lock().unwrap();
                !jobs.values().any(|j| j.queued) && !jobs.values().any(|j| j.running && j.from_queue)
            };
            if idle {
                self.queue_on.store(false, Relaxed);
                self.notify(crate::i18n::t().notify_queue_finished.into());
                if self.queue_shutdown.load(Relaxed) {
                    self.request_shutdown();
                }
            }
        }
        self.refresh_queue_ui();
    }

    pub fn toggle_queue(&self) {
        if self.queue_on.load(Relaxed) {
            self.stop_queue();
            return;
        }
        let any = self
            .jobs
            .lock()
            .unwrap()
            .values()
            .any(|j| j.queued && !j.running && !j.done);
        if !any {
            self.notify(crate::i18n::t().notify_queue_empty.into());
            return;
        }
        self.queue_on.store(true, Relaxed);
        self.schedule();
    }

    /// Stop the queue: no new files are started, and files currently running
    /// from the queue are paused and put back in the queue.
    pub fn stop_queue(&self) {
        self.queue_on.store(false, Relaxed);
        {
            let mut jobs = self.jobs.lock().unwrap();
            for j in jobs.values_mut() {
                if j.running && j.from_queue {
                    j.requeue = true;
                    j.handle.pause.store(true, Relaxed);
                }
            }
        }
        self.refresh_queue_ui();
    }

    pub fn set_max_parallel(&self, v: usize) -> usize {
        let v = v.clamp(1, 10);
        self.max_parallel.store(v, Relaxed);
        self.schedule();
        v
    }

    // ------------------------------------------------------------------
    // Download
    // ------------------------------------------------------------------

    /// New download. `queued = true` -> added to the queue (waiting its turn),
    /// `false` -> downloaded right away.
    pub fn start(&self, url: String, headers: Vec<(String, String)>, queued: bool) {
        // Temporary guess from the URL; the real name and folder are determined after contacting the server.
        let guess = filename_from_url(&url);
        let category = category_for(&guess);
        let ext = ext_label(&guess);
        let added = chrono::Local::now().format("%d/%m/%Y %H:%M").to_string();

        let id = self
            .db
            .insert(&url, &headers, &guess, if queued { "Q" } else { "P" }, &added);

        self.jobs.lock().unwrap().insert(
            id,
            Job {
                req: DownloadRequest { url, dest: PathBuf::new(), segments: 8, headers },
                handle: DownloadHandle::default(),
                running: false,
                done: false,
                resolved: false,
                total: 0,
                limit_kb: 0,
                added,
                category,
                queued,
                from_queue: false,
                requeue: false,
                shutdown: false,
                wake: Arc::new(tokio::sync::Notify::new()),
            },
        );

        let status = if queued { "queued" } else { "waiting" };
        let _ = self.ui.upgrade_in_event_loop(move |_ui| {
            with_model(|m| {
                // insert at position 0 = newest download appears at the top
                m.insert(
                    0,
                    DownloadItem {
                        id,
                        name: guess.into(),
                        status: status.into(),
                        error: "".into(),
                        progress: 0.0,
                        size_text: "".into(),
                        speed_text: "".into(),
                        running: false,
                        finished: false,
                        category: category.into(),
                        ext: ext.into(),
                        queued,
                        failed: false,
                    },
                );
                reindex_rows(m);
            });
        });

        self.reveal_new_download();

        if queued {
            self.schedule();
        } else {
            self.run(id, false);
        }
    }

    pub fn pause(&self, id: i32) {
        if let Some(job) = self.jobs.lock().unwrap().get(&id) {
            if job.running {
                job.handle.pause.store(true, Relaxed);
                job.wake.notify_one();
                self.update_row(id, |it| it.status = "pausing".into());
            }
        }
    }

    /// Resume / start now (outside the queue).
    pub fn resume(&self, id: i32) {
        self.run(id, false);
    }

    pub fn cancel(&self, id: i32) {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(job) = jobs.get(&id) else { return };

        if job.running {
            // Running: signal the task, then drop the row right away so the click feels instant.
            // The task deletes the temporary file in the background and `finish` removes the job.
            job.handle.cancel.store(true, Relaxed);
            job.wake.notify_one();
            drop(jobs);
            self.db.delete(id);
            self.remove_rows(vec![id]);
            self.refresh_queue_ui();
            return;
        }

        // Paused / queued / failed: no task, so delete the temporary file in the background.
        if let Some(job) = jobs.remove(&id) {
            drop(jobs);
            self.spawn_discard(job.req.dest);
            self.db.delete(id);
            self.remove_rows(vec![id]);
            self.refresh_queue_ui();
        }
    }

    /// Remove from the Droven list only. Already-downloaded files are NOT deleted from disk.
    pub fn remove(&self, id: i32) {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(job) = jobs.get(&id) else { return };
        if job.running {
            return;
        }
        if let Some(job) = jobs.remove(&id) {
            drop(jobs);
            if !job.done {
                self.spawn_discard(job.req.dest); // not finished: clean up the temporary file
            }
            self.db.delete(id);
            self.remove_rows(vec![id]);
            self.refresh_queue_ui();
        }
    }

    /// Clear all completed downloads from the list (files on disk stay safe).
    pub fn clear_finished(&self) {
        let ids: Vec<i32> = {
            let mut jobs = self.jobs.lock().unwrap();
            let ids: Vec<i32> = jobs.iter().filter(|(_, j)| j.done).map(|(id, _)| *id).collect();
            for id in &ids {
                jobs.remove(id);
            }
            ids
        };
        for id in &ids {
            self.db.delete(*id);
        }
        if !ids.is_empty() {
            self.remove_rows(ids);
        }
    }

    fn done_path(&self, id: i32) -> Option<PathBuf> {
        let jobs = self.jobs.lock().unwrap();
        let j = jobs.get(&id)?;
        (j.done && !j.req.dest.as_os_str().is_empty()).then(|| j.req.dest.clone())
    }

    /// Open the file with the default Windows application.
    pub fn open_file(&self, id: i32) {
        let Some(p) = self.done_path(id) else { return };
        if p.exists() {
            open_path(&p);
        } else {
            self.notify(crate::i18n::t().notify_file_not_found.into());
        }
    }

    /// Open Explorer and highlight the file.
    pub fn show_in_folder(&self, id: i32) {
        let Some(p) = self.done_path(id) else { return };
        if p.exists() {
            reveal(&p);
        } else if let Some(parent) = p.parent().filter(|d| d.exists()) {
            open_path(parent);
            self.notify(crate::i18n::t().notify_file_not_found_folder.into());
        } else {
            self.notify(crate::i18n::t().notify_file_and_folder_not_found.into());
        }
    }

    /// Set the speed limit (KB/s) for one file. Empty/0 = unlimited.
    pub fn set_limit(&self, id: i32, text: &str) {
        let kb = text.trim().parse::<u64>().unwrap_or(0);
        if let Some(job) = self.jobs.lock().unwrap().get_mut(&id) {
            job.limit_kb = kb;
            job.handle.speed_limit.store(kb * 1024, Relaxed); // takes effect immediately if running
        }
        self.db.set_limit(id, kb);
    }

    /// Turn the computer off when this specific download finishes.
    pub fn set_item_shutdown(&self, id: i32, on: bool) {
        if let Some(job) = self.jobs.lock().unwrap().get_mut(&id) {
            job.shutdown = on;
        }
        self.db.set_shutdown(id, on);
    }

    /// Data for the Details dialog + the initial value of the speed limit field.
    pub fn detail(&self, id: i32) -> Option<(DetailInfo, String)> {
        let jobs = self.jobs.lock().unwrap();
        let j = jobs.get(&id)?;

        let mut name = String::new();
        let mut status = String::new();
        let mut error = String::new();
        with_model(|m| {
            if let Some((_, r)) = find_row(m, id) {
                name = r.name.to_string();
                status = r.status.to_string();
                error = r.error.to_string();
            }
        });

        let t = crate::i18n::t();
        let path = if j.req.dest.as_os_str().is_empty() {
            t.detail_not_determined.to_string()
        } else {
            j.req.dest.display().to_string()
        };
        let size = if j.total > 0 { fmt_bytes(j.total) } else { t.detail_unknown.to_string() };

        Some((
            DetailInfo {
                id,
                name: name.into(),
                path: path.into(),
                url: j.req.url.clone().into(),
                size_text: size.into(),
                category: j.category.into(),
                status: status.into(),
                error: error.into(),
                added: j.added.clone().into(),
                finished: j.done,
                shutdown: j.shutdown,
            },
            j.limit_kb.to_string(),
        ))
    }

    /// Called once when a download round ends (completed, paused, failed, or cancelled).
    fn finish(&self, id: i32, outcome: Outcome, downloaded: u64) {
        let err_text = if let Outcome::Failed(e) = &outcome { e.clone() } else { String::new() };
        let failed = matches!(&outcome, Outcome::Failed(_));
        let mut total = 0u64;
        let mut item_shutdown = false;

        let (status, finished, queued, remove) = {
            let mut jobs = self.jobs.lock().unwrap();
            match outcome {
                Outcome::Cancelled => {
                    jobs.remove(&id);
                    (String::new(), false, false, true)
                }
                other => {
                    let Some(j) = jobs.get_mut(&id) else { return };
                    j.running = false;
                    total = j.total;
                    match other {
                        Outcome::Done => {
                            j.done = true;
                            j.queued = false;
                            item_shutdown = j.shutdown && !self.queue_shutdown.load(Relaxed);
                            ("completed".to_string(), true, false, false)
                        }
                        Outcome::Paused => {
                            let rq = j.requeue;
                            j.requeue = false;
                            if rq {
                                j.queued = true;
                                ("queued".to_string(), false, true, false)
                            } else {
                                ("paused".to_string(), false, false, false)
                            }
                        }
                        Outcome::Failed(_) => ("failed".to_string(), false, false, false),
                        Outcome::Cancelled => unreachable!(),
                    }
                }
            }
        };
        if remove {
            self.db.delete(id);
            self.remove_rows(vec![id]); // cancelled = disappears from the list
        } else {
            // Save to SQLite first (important if the app is closing).
            if finished {
                self.db.mark_done(id);
            } else if failed {
                self.db.set_state(id, "F", &err_text);
                self.db.set_progress(id, downloaded, total);
            } else {
                self.db.set_state(id, if queued { "Q" } else { "P" }, "");
                self.db.set_progress(id, downloaded, total);
            }

            self.update_row(id, move |it| {
                it.status = status.into();
                it.error = err_text.into();
                it.running = false;
                it.finished = finished;
                it.queued = queued;
                it.failed = failed;
                it.speed_text = "".into();
                if finished {
                    it.progress = 1.0;
                }
            });
        }

        if finished && item_shutdown {
            self.request_shutdown();
        }

        self.schedule(); // a slot opened up -> start the next queued file
    }

    /// Run (or resume) the download for job `id`.
    fn run(&self, id: i32, from_queue: bool) {
        // Fresh wake-up signal for this round (Pause/Cancel rings it).
        let wake = Arc::new(tokio::sync::Notify::new());
        let (req, handle, resolved) = {
            let mut jobs = self.jobs.lock().unwrap();
            let Some(job) = jobs.get_mut(&id) else { return };
            if job.running || job.done {
                return;
            }
            job.running = true;
            job.queued = false;
            job.from_queue = from_queue;
            job.requeue = false;
            job.handle = DownloadHandle::default(); // fresh pause/cancel flags for this round
            job.handle.speed_limit.store(job.limit_kb * 1024, Relaxed);
            job.wake = wake.clone();
            (job.req.clone(), job.handle.clone(), job.resolved)
        };

        self.update_row(id, |it| {
            it.running = true;
            it.queued = false;
            it.failed = false;
            it.status = "starting".into();
        });
        self.refresh_queue_ui();

        let this = self.clone();
        self.rt.spawn(async move {
            let mut req = req;
            let mut info = None;

            // Step 1 (new downloads only): ask the server for the REAL file name,
            // then decide the sub-folder from that, not from the URL.
            if !resolved {
                this.update_row(id, |it| it.status = "checking".into());
                match probe(&this.client, &req, &handle).await {
                    Ok(i) => {
                        let name = i.name.clone();
                        let category = category_for(&name);
                        let dir = this.dir().join(category);
                        let _ = std::fs::create_dir_all(&dir);

                        // The filesystem check below (`exists()`) can be slow on a disk that is
                        // busy writing a big download, so it must never run while holding the
                        // jobs lock: Pause / Cancel on the UI thread wait on that lock and the
                        // whole window would stop responding.
                        let dest = {
                            let _alloc = this.path_lock.lock().unwrap();
                            let taken: Vec<PathBuf> = this
                                .jobs
                                .lock()
                                .unwrap()
                                .values()
                                .map(|j| j.req.dest.clone())
                                .collect();
                            let dest =
                                unique_path_with(&dir, &name, |p| taken.iter().any(|d| d == p));
                            if let Some(j) = this.jobs.lock().unwrap().get_mut(&id) {
                                j.req.dest = dest.clone();
                                j.resolved = true;
                                j.category = category;
                                j.total = i.total.unwrap_or(0);
                            }
                            dest
                        };
                        this.db.set_resolved(
                            id,
                            &dest.display().to_string(),
                            &name,
                            i.total.unwrap_or(0),
                        );
                        req.dest = dest;

                        let ext = ext_label(&name);
                        this.update_row(id, move |it| {
                            it.name = name.into();
                            it.category = category.into();
                            it.ext = ext.into();
                        });
                        info = Some(i);
                    }
                    Err(e) => {
                        this.finish(id, outcome_of(e), 0);
                        return;
                    }
                }
            }

            // Step 2: download + monitor progress.
            let cleanup_dest = req.dest.clone();
            let task = tokio::spawn(download(this.client.clone(), req, handle.clone(), info));

            let mut last = 0u64;
            let mut ticks = 0u32;
            let mut stop_since: Option<std::time::Instant> = None;
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            while !task.is_finished() {
                // Normal tick every 500 ms, but Pause/Cancel wakes this loop at once
                // (instead of up to 500 ms later).
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = wake.notified() => tick.reset(),
                }

                let done = handle.downloaded.load(Relaxed);
                let total = handle.total.load(Relaxed);
                let speed = done.saturating_sub(last) * 2; // interval 500 ms
                last = done;

                let cancelling = handle.cancel.load(Relaxed);
                let pausing = handle.pause.load(Relaxed);

                // Safety net: pause/cancel was requested but the task hasn't stopped
                // (e.g. a stuck server) -> force-stop after 1.5 seconds.
                if cancelling || pausing {
                    let since = *stop_since.get_or_insert_with(std::time::Instant::now);
                    if since.elapsed() > Duration::from_millis(1500) {
                        task.abort();
                        break;
                    }
                }

                // A cancelled row is already gone from the list: refreshing it would just
                // rebuild the row index, and its progress is about to be thrown away.
                if cancelling {
                    continue;
                }

                ticks += 1;
                if ticks % 4 == 0 && !pausing {
                    this.db.set_progress(id, done, total); // save progress every ~2 seconds
                }

                this.update_row(id, move |it| {
                    it.status = if pausing {
                        "pausing".into()
                    } else {
                        "downloading".into()
                    };
                    it.progress = if total > 0 { done as f32 / total as f32 } else { 0.0 };
                    it.size_text = if total > 0 {
                        format!("{} / {}", fmt_bytes(done), fmt_bytes(total)).into()
                    } else {
                        fmt_bytes(done).into()
                    };
                    it.speed_text = format!("{}/s", fmt_bytes(speed)).into();
                });
            }

            let downloaded = handle.downloaded.load(Relaxed);
            let outcome = match task.await {
                Ok(Ok(())) => Outcome::Done,
                Ok(Err(e)) => outcome_of(e),
                // Task was force-stopped (abort)
                Err(e) => {
                    if handle.cancel.load(Relaxed) {
                        tokio::time::sleep(Duration::from_millis(300)).await; // give the file time to close
                        this.spawn_discard(cleanup_dest); // delete the .part off the runtime threads
                        Outcome::Cancelled
                    } else if handle.pause.load(Relaxed) {
                        Outcome::Paused // latest progress is already in the .part.json file
                    } else {
                        Outcome::Failed(e.to_string())
                    }
                }
            };
            this.finish(id, outcome, downloaded);
        });
    }
}
