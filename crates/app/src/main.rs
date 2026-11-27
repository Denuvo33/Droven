// Hide the console window in release builds (Windows).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod config;
mod db;
mod extension;
mod i18n;
mod manager;
mod server;
mod tray;

slint::include_modules!();

use chrono::Timelike;
use slint::{ComponentHandle, ModelExt, ModelRc, VecModel};
#[cfg(windows)]
use std::sync::atomic::Ordering;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};

#[cfg(windows)]
mod winapi {
    use std::os::raw::{c_int, c_void};
    use std::sync::atomic::{AtomicBool, AtomicIsize};

    pub type Hwnd = *mut c_void;
    pub type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;
    pub type EnumProc = unsafe extern "system" fn(Hwnd, isize) -> c_int;

    pub static USE_ACCENT_FALLBACK: AtomicBool = AtomicBool::new(false);
    pub static ORIGINAL_WNDPROC: AtomicIsize = AtomicIsize::new(0);
    pub static SUBCLASSED_HWND: AtomicIsize = AtomicIsize::new(0);

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn EnumWindows(lpEnumFunc: EnumProc, lParam: isize) -> c_int;
        pub fn IsWindowVisible(hWnd: Hwnd) -> c_int;
        pub fn GetWindowTextW(hWnd: Hwnd, lpString: *mut u16, nMaxCount: c_int) -> c_int;
        pub fn GetForegroundWindow() -> Hwnd;
        pub fn GetWindowThreadProcessId(hWnd: Hwnd, lpdwProcessId: *mut u32) -> u32;
        pub fn AttachThreadInput(idAttach: u32, idAttachTo: u32, fAttach: c_int) -> c_int;
        pub fn ShowWindow(hWnd: Hwnd, nCmdShow: c_int) -> c_int;
        pub fn SetForegroundWindow(hWnd: Hwnd) -> c_int;
        pub fn FlashWindow(hWnd: Hwnd, bInvert: c_int) -> c_int;
        pub fn CallWindowProcW(
            lpPrevWndFunc: WndProc,
            hWnd: Hwnd,
            Msg: u32,
            wParam: usize,
            lParam: isize,
        ) -> isize;
    }

    #[cfg(target_pointer_width = "64")]
    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn GetWindowLongPtrW(hWnd: Hwnd, nIndex: c_int) -> isize;
        pub fn SetWindowLongPtrW(hWnd: Hwnd, nIndex: c_int, dwNewLong: isize) -> isize;
    }

    #[cfg(target_pointer_width = "32")]
    #[link(name = "user32")]
    unsafe extern "system" {
        #[link_name = "GetWindowLongW"]
        pub fn GetWindowLongPtrW(hWnd: Hwnd, nIndex: c_int) -> isize;
        #[link_name = "SetWindowLongW"]
        pub fn SetWindowLongPtrW(hWnd: Hwnd, nIndex: c_int, dwNewLong: isize) -> isize;
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        pub fn DwmSetWindowAttribute(
            hWnd: Hwnd,
            dwAttribute: u32,
            pvAttribute: *const c_void,
            cbAttribute: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetCurrentThreadId() -> u32;
        pub fn GetModuleHandleW(lpModuleName: *const u16) -> *mut c_void;
        pub fn GetProcAddress(hModule: *mut c_void, lpProcName: *const u8) -> *const c_void;
    }

    #[repr(C)]
    pub struct AccentPolicy {
        pub accent_state: i32,
        pub accent_flags: i32,
        pub gradient_color: u32,
        pub animation_id: i32,
    }

    #[repr(C)]
    pub struct WindowCompositionAttributeData {
        pub attribute: i32,
        pub data: *mut c_void,
        pub size: usize,
    }
}

pub const PORT: u16 = 38621;

/// Current UI theme, read by the native window effects.
static THEME_DARK: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Copy, Default)]
struct Schedule {
    start: Option<u32>,
    stop: Option<u32>,
    start_done: bool,
    stop_done: bool,
}

fn set_theme_dark(dark: bool) {
    THEME_DARK.store(dark, std::sync::atomic::Ordering::Relaxed);
}

fn show_info(weak: &slint::Weak<MainWindow>, title: &str, text: String) {
    if let Some(ui) = weak.upgrade() {
        ui.set_info_title(title.into());
        ui.set_info_text(text.into());
        ui.set_show_info(true);
    }
}

#[cfg(windows)]
fn find_main_window() -> winapi::Hwnd {
    struct Search {
        pid: u32,
        found: winapi::Hwnd,
    }

    unsafe extern "system" fn callback(hwnd: winapi::Hwnd, lparam: isize) -> i32 {
        let search = &mut *(lparam as *mut Search);
        let mut pid = 0u32;
        winapi::GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != search.pid {
            return 1;
        }
        if winapi::IsWindowVisible(hwnd) == 0 {
            return 1;
        }

        let mut text = [0u16; 64];
        let len = winapi::GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32);
        if len == 6 && String::from_utf16_lossy(&text[..6]) == "Droven" {
            search.found = hwnd;
            return 0;
        }
        1
    }

    let mut search = Search {
        pid: std::process::id(),
        found: std::ptr::null_mut(),
    };
    unsafe {
        winapi::EnumWindows(callback, &mut search as *mut Search as isize);
    }
    search.found
}

#[cfg(windows)]
fn bring_to_front() -> bool {
    const SW_RESTORE: i32 = 9;

    unsafe {
        let hwnd = find_main_window();
        if hwnd.is_null() {
            return false;
        }

        let mut pid = 0u32;
        winapi::GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != std::process::id() {
            return false;
        }

        let was_foreground = winapi::GetForegroundWindow() == hwnd;
        winapi::ShowWindow(hwnd, SW_RESTORE);
        if was_foreground {
            return false;
        }

        if winapi::SetForegroundWindow(hwnd) != 0 {
            return true;
        }

        let foreground = winapi::GetForegroundWindow();
        if !foreground.is_null() && foreground != hwnd {
            let fg_thread = winapi::GetWindowThreadProcessId(foreground, std::ptr::null_mut());
            let current_thread = winapi::GetCurrentThreadId();
            if fg_thread != 0 && fg_thread != current_thread {
                winapi::AttachThreadInput(fg_thread, current_thread, 1);
                let foregrounded = winapi::SetForegroundWindow(hwnd) != 0;
                winapi::AttachThreadInput(fg_thread, current_thread, 0);
                if foregrounded {
                    return true;
                }
            }
        }

        winapi::FlashWindow(hwnd, 1);
        true
    }
}

#[cfg(not(windows))]
fn bring_to_front() -> bool {
    false
}

#[cfg(windows)]
fn set_blur(hwnd: winapi::Hwnd, enable: bool) {
    use std::os::raw::c_void;

    const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
    const DWMSBT_NONE: i32 = 1;
    const DWMSBT_TRANSIENTWINDOW: i32 = 3;

    const WCA_ACCENT_POLICY: i32 = 19;
    const ACCENT_DISABLED: i32 = 0;
    const ACCENT_ENABLE_ACRYLICBLURBEHIND: i32 = 4;
    const ACCENT_FLAG_BLUR_BEHIND: i32 = 2;

    unsafe {
        let tint: u32 = if THEME_DARK.load(Ordering::Relaxed) {
            0x660e_1010
        } else {
            0x66f2_efe9
        };

        if !winapi::USE_ACCENT_FALLBACK.load(Ordering::Relaxed) {
            let backdrop = if enable {
                DWMSBT_TRANSIENTWINDOW
            } else {
                DWMSBT_NONE
            };
            let hr = winapi::DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &backdrop as *const _ as *const c_void,
                4,
            );
            if hr >= 0 {
                return;
            }
            winapi::USE_ACCENT_FALLBACK.store(true, Ordering::Relaxed);
        }

        let user32: Vec<u16> = "user32.dll".encode_utf16().chain(std::iter::once(0)).collect();
        let module = winapi::GetModuleHandleW(user32.as_ptr());
        if module.is_null() {
            return;
        }
        let proc_name = b"SetWindowCompositionAttribute\0";
        let proc = winapi::GetProcAddress(module, proc_name.as_ptr());
        if proc.is_null() {
            return;
        }
        let set_composition: unsafe extern "system" fn(
            winapi::Hwnd,
            *mut winapi::WindowCompositionAttributeData,
        ) -> i32 = std::mem::transmute(proc);

        let mut policy = winapi::AccentPolicy {
            accent_state: if enable {
                ACCENT_ENABLE_ACRYLICBLURBEHIND
            } else {
                ACCENT_DISABLED
            },
            accent_flags: if enable { ACCENT_FLAG_BLUR_BEHIND } else { 0 },
            gradient_color: if enable { tint } else { 0 },
            animation_id: 0,
        };
        let mut data = winapi::WindowCompositionAttributeData {
            attribute: WCA_ACCENT_POLICY,
            data: &mut policy as *mut _ as *mut c_void,
            size: std::mem::size_of::<winapi::AccentPolicy>(),
        };
        let _ = set_composition(hwnd, &mut data);
    }
}

#[cfg(windows)]
unsafe extern "system" fn drag_window_proc(
    hwnd: winapi::Hwnd,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        0x0231 => set_blur(hwnd, false),
        0x0232 => set_blur(hwnd, true),
        _ => {}
    }

    let previous: winapi::WndProc =
        std::mem::transmute(winapi::ORIGINAL_WNDPROC.load(Ordering::Relaxed));
    winapi::CallWindowProcW(previous, hwnd, msg, wparam, lparam)
}

#[cfg(windows)]
unsafe fn install_drag_hook(hwnd: winapi::Hwnd) {
    const GWLP_WNDPROC: i32 = -4;

    if winapi::SUBCLASSED_HWND.load(Ordering::Relaxed) == hwnd as isize {
        return;
    }
    let previous = winapi::GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
    if previous == 0 {
        return;
    }
    winapi::ORIGINAL_WNDPROC.store(previous, Ordering::Relaxed);
    let hooked = winapi::SetWindowLongPtrW(
        hwnd,
        GWLP_WNDPROC,
        drag_window_proc as *const () as isize,
    );
    if hooked != 0 {
        winapi::SUBCLASSED_HWND.store(hwnd as isize, Ordering::Relaxed);
    }
}

#[cfg(windows)]
fn apply_window_effects() {
    use std::os::raw::c_void;

    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_ROUND: i32 = 2;
    const DWMWA_COLOR_NONE: u32 = 0xffff_fffe;

    unsafe {
        let hwnd = find_main_window();
        if hwnd.is_null() {
            return;
        }

        let dark_mode: i32 = if THEME_DARK.load(Ordering::Relaxed) { 1 } else { 0 };
        winapi::DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_mode as *const _ as *const c_void,
            4,
        );

        let corner = DWMWCP_ROUND;
        winapi::DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const c_void,
            4,
        );

        let border = DWMWA_COLOR_NONE;
        winapi::DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border as *const _ as *const c_void,
            4,
        );

        set_blur(hwnd, true);
        install_drag_hook(hwnd);
    }
}

#[cfg(not(windows))]
fn apply_window_effects() {}

pub(crate) fn show_download_window(ui: &MainWindow) -> bool {
    let was_visible = ui.window().is_visible();
    ui.window().set_minimized(false);
    let _ = ui.show();
    apply_window_effects();
    let raised = bring_to_front();
    !was_visible || raised
}

fn parse_hhmm(s: Option<&str>) -> Option<u32> {
    let mut parts = s?.trim().split(':');
    let h = parts.next()?.parse::<u32>().ok()?;
    let m = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

fn fmt_hhmm(mins: u32) -> String {
    format!("{:02}:{:02}", mins / 60, mins % 60)
}

pub(crate) fn shutdown_computer() {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("shutdown").args(["/s", "/t", "60"]).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("shutdown").args(["-h", "+1"]).spawn();
    }
}

fn open_external(url: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn main() -> anyhow::Result<()> {
    let data_dir = config::data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    let token = config::load_or_create_token(&data_dir);

    let mut start_hidden = std::env::args().any(|a| a == "--startup");
    let _ = autostart::enable();

    // First run (or the old folder no longer exists): show the welcome screen
    // where the user picks a folder and a language before reaching the main UI.
    let settings = config::load_settings(&data_dir);
    let configured_dir = settings.download_dir.clone().filter(|p| p.is_dir());
    let onboarding = configured_dir.is_none();
    if onboarding {
        start_hidden = false;
    }
    let download_dir = configured_dir.unwrap_or_else(config::default_download_dir);
    let _ = std::fs::create_dir_all(&download_dir);

    // Tokio runtime lives in the background; the Slint UI runs on the main thread.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let ui = MainWindow::new()?;

    let lang_code = settings
        .language
        .clone()
        .filter(|c| i18n::is_supported(c))
        .unwrap_or_else(|| i18n::DEFAULT_CODE.to_string());
    i18n::set_current(&lang_code);
    i18n::apply(&ui, &lang_code);
    ui.set_language(lang_code.clone().into());
    ui.set_languages(ModelRc::from(Rc::new(VecModel::from(i18n::options()))));

    let dark = settings.theme.as_deref() != Some("light");
    set_theme_dark(dark);
    ui.global::<Theme>().set_dark(dark);

    ui.set_download_dir(download_dir.display().to_string().into());
    ui.set_onboarding(onboarding);

    let schedule = Rc::new(Cell::new(Schedule {
        start: parse_hhmm(settings.schedule_start.as_deref()),
        stop: parse_hhmm(settings.schedule_stop.as_deref()),
        start_done: false,
        stop_done: false,
    }));
    ui.set_schedule_start(settings.schedule_start.clone().unwrap_or_default().into());
    ui.set_schedule_stop(settings.schedule_stop.clone().unwrap_or_default().into());
    ui.set_schedule_enabled(schedule.get().start.is_some() || schedule.get().stop.is_some());
    ui.set_queue_shutdown(settings.queue_shutdown);

    // The master model contains ALL downloads. The UI shows a filtered view:
    // 0 = All, 1 = Unfinished, 2 = Queue, 3 = Completed.
    let master = Rc::new(VecModel::<DownloadItem>::default());
    manager::set_master(master.clone());

    let filter_mode = Rc::new(Cell::new(0i32));
    // File category filter ("" = all), applied to every tab.
    let cat_filter = Rc::new(RefCell::new(String::new()));
    let filtered = Rc::new(ModelRc::from(master.clone()).filter({
        let mode = filter_mode.clone();
        let cat = cat_filter.clone();
        move |it: &DownloadItem| {
            let status_ok = match mode.get() {
                1 => !it.finished,
                2 => it.queued,
                3 => it.finished,
                _ => true,
            };
            let cat = cat.borrow();
            status_ok && (cat.is_empty() || it.category.as_str() == cat.as_str())
        }
    }));
    ui.set_downloads(ModelRc::from(filtered.clone()));

    ui.on_filter_changed({
        let mode = filter_mode.clone();
        let filtered = filtered.clone();
        move |v| {
            mode.set(v);
            filtered.reset(); // hitung ulang baris mana yang tampil
        }
    });

    ui.on_category_changed({
        let cat = cat_filter.clone();
        let filtered = filtered.clone();
        move |c| {
            *cat.borrow_mut() = c.to_string();
            filtered.reset();
        }
    });

    // History (SQLite)
    let db_path = data_dir.join("droven.db");
    let legacy_db = data_dir.join("rustdm.db");
    if !db_path.exists() && legacy_db.exists() {
        let _ = std::fs::rename(&legacy_db, &db_path);
    }
    let database = Arc::new(db::Db::open(&db_path));

    let manager = manager::Manager::new(
        rt.handle().clone(),
        ui.as_weak(),
        download_dir,
        database,
        settings.max_parallel.unwrap_or(3),
    );
    manager.restore(); // show history from the previous session
    manager.set_queue_shutdown(settings.queue_shutdown);

    // One-time queue schedule, checked from the UI thread every 5 seconds.
    let _schedule_timer = slint::Timer::default();
    _schedule_timer.start(slint::TimerMode::Repeated, Duration::from_secs(5), {
        let state = schedule.clone();
        let m = manager.clone();
        let dir = data_dir.clone();
        let weak = ui.as_weak();
        move || {
            let before = state.get();
            if before.start_done && before.stop_done {
                return;
            }
            let now = chrono::Local::now();
            let mins = now.hour() * 60 + now.minute();
            let mut next = before;

            if !before.start_done && before.start.is_some_and(|t| mins >= t) {
                next.start_done = true;
                if !m.queue_is_running() {
                    m.toggle_queue();
                }
                if let Some(ui) = weak.upgrade() {
                    ui.set_status_text(i18n::t().notify_schedule_started.into());
                }
            }
            if !before.stop_done
                && before.stop.is_some_and(|t| {
                    mins >= t
                        && match before.start {
                            Some(s) => next.start_done || t > s,
                            None => true,
                        }
                })
            {
                next.stop_done = true;
                if m.queue_is_running() {
                    m.stop_queue();
                }
                if let Some(ui) = weak.upgrade() {
                    ui.set_status_text(i18n::t().notify_schedule_stopped.into());
                }
            }

            if next.start_done != before.start_done || next.stop_done != before.stop_done {
                state.set(next);
                config::update_settings(&dir, |s| {
                    if next.start_done {
                        s.schedule_start = None;
                    }
                    if next.stop_done {
                        s.schedule_stop = None;
                    }
                });
                if let Some(ui) = weak.upgrade() {
                    if next.start_done {
                        ui.set_schedule_start("".into());
                    }
                    if next.stop_done {
                        ui.set_schedule_stop("".into());
                    }
                    ui.set_schedule_enabled(!next.start_done || !next.stop_done);
                }
            }
        }
    });

    // Local server that receives downloads from the browser extension (downloaded directly).
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<server::NewDownload>();
    rt.spawn(server::run(token.clone(), tx));
    {
        let m = manager.clone();
        rt.spawn(async move {
            while let Some(d) = rx.recv().await {
                m.start(d.url, d.headers, false);
            }
        });
    }

    ui.on_add_download({
        let m = manager.clone();
        move |url| {
            let url = url.trim().to_string();
            if !url.is_empty() {
                m.start(url, vec![], false);
            }
        }
    });

    ui.on_add_to_queue({
        let m = manager.clone();
        move |url| {
            let url = url.trim().to_string();
            if !url.is_empty() {
                m.start(url, vec![], true);
            }
        }
    });

    ui.on_toggle_queue({
        let m = manager.clone();
        move || m.toggle_queue()
    });

    ui.on_set_max_parallel({
        let m = manager.clone();
        let data_dir = data_dir.clone();
        move |v| {
            let v = m.set_max_parallel(v.max(1) as usize);
            config::update_settings(&data_dir, |s| s.max_parallel = Some(v));
        }
    });

    ui.on_pause_download({
        let m = manager.clone();
        move |id| m.pause(id)
    });

    ui.on_resume_download({
        let m = manager.clone();
        move |id| m.resume(id)
    });

    ui.on_cancel_download({
        let m = manager.clone();
        move |id| m.cancel(id)
    });

    ui.on_open_file({
        let m = manager.clone();
        move |id| m.open_file(id)
    });

    ui.on_show_folder({
        let m = manager.clone();
        move |id| m.show_in_folder(id)
    });

    ui.on_remove_download({
        let m = manager.clone();
        move |id| m.remove(id)
    });

    ui.on_clear_finished({
        let m = manager.clone();
        move || m.clear_finished()
    });

    ui.on_show_details({
        let m = manager.clone();
        let weak = ui.as_weak();
        move |id| {
            if let Some((info, limit)) = m.detail(id) {
                if let Some(ui) = weak.upgrade() {
                    ui.set_detail_shutdown(info.shutdown);
                    ui.set_detail(info);
                    ui.set_detail_limit(limit.into());
                    ui.set_show_detail(true);
                }
            }
        }
    });

    ui.on_save_limit({
        let m = manager.clone();
        move |id, text| m.set_limit(id, text.as_str())
    });

    ui.on_set_item_shutdown({
        let m = manager.clone();
        move |id, on| m.set_item_shutdown(id, on)
    });

    ui.on_save_queue_schedule({
        let weak = ui.as_weak();
        let m = manager.clone();
        let dir = data_dir.clone();
        let state = schedule.clone();
        move |enabled, start_text, stop_text, shutdown| {
            let start = if enabled { parse_hhmm(Some(start_text.as_str())) } else { None };
            let stop = if enabled && !stop_text.trim().is_empty() {
                parse_hhmm(Some(stop_text.as_str()))
            } else {
                None
            };
            let valid = !enabled
                || (start.is_some() && (stop_text.trim().is_empty() || stop.is_some()));
            let l = i18n::t();
            if !valid {
                if let Some(ui) = weak.upgrade() {
                    ui.set_status_text(l.notify_schedule_invalid.into());
                }
                return;
            }

            config::update_settings(&dir, |s| {
                s.schedule_start = start.map(fmt_hhmm);
                s.schedule_stop = stop.map(fmt_hhmm);
                s.queue_shutdown = shutdown;
            });
            m.set_queue_shutdown(shutdown);
            state.set(Schedule { start, stop, start_done: false, stop_done: false });
            if let Some(ui) = weak.upgrade() {
                ui.set_schedule_enabled(enabled);
                ui.set_queue_shutdown(shutdown);
                ui.set_status_text(l.notify_schedule_saved.into());
            }
        }
    });

    ui.on_change_folder({
        let m = manager.clone();
        let weak = ui.as_weak();
        let data_dir = data_dir.clone();
        move || {
            if let Some(p) = config::pick_folder(&m.dir()) {
                m.set_dir(p.clone());
                config::update_settings(&data_dir, |s| s.download_dir = Some(p.clone()));
                if let Some(ui) = weak.upgrade() {
                    ui.set_download_dir(p.display().to_string().into());
                }
            }
        }
    });

    ui.on_set_language({
        let weak = ui.as_weak();
        let data_dir = data_dir.clone();
        move |code| {
            let code = code.to_string();
            if !i18n::is_supported(&code) {
                return;
            }
            i18n::set_current(&code);
            config::update_settings(&data_dir, |s| s.language = Some(code.clone()));
            if let Some(ui) = weak.upgrade() {
                i18n::apply(&ui, &code);
                ui.set_language(code.into());
            }
        }
    });

    ui.on_set_theme({
        let weak = ui.as_weak();
        let data_dir = data_dir.clone();
        move |dark| {
            config::update_settings(&data_dir, |s| {
                s.theme = Some(if dark { "dark" } else { "light" }.to_string());
            });
            set_theme_dark(dark);
            if let Some(ui) = weak.upgrade() {
                ui.global::<Theme>().set_dark(dark);
            }
            let _ = slint::invoke_from_event_loop(apply_window_effects);
        }
    });

    ui.on_pick_onboarding_folder({
        let weak = ui.as_weak();
        move || {
            let start = config::default_download_dir();
            if let Some(p) = config::pick_folder(&start) {
                if let Some(ui) = weak.upgrade() {
                    ui.set_onboarding_dir(p.display().to_string().into());
                    ui.set_onboarding_folder_chosen(true);
                }
            }
        }
    });

    ui.on_finish_onboarding({
        let weak = ui.as_weak();
        let data_dir = data_dir.clone();
        let m = manager.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let dir = ui.get_onboarding_dir().to_string();
            if dir.is_empty() {
                return;
            }
            let p = PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&p);
            if !p.is_dir() {
                return;
            }
            config::update_settings(&data_dir, |s| {
                s.download_dir = Some(p.clone());
                s.onboarded = true;
            });
            m.set_dir(p.clone());
            ui.set_download_dir(p.display().to_string().into());
            ui.set_onboarding(false);
        }
    });

    ui.on_open_url(|url| open_external(url.as_str()));

    ui.on_install_extension({
        let weak = ui.as_weak();
        let data_dir = data_dir.clone();
        move || {
            let l = i18n::t();
            let text = match extension::install_chrome(&data_dir) {
                Ok(dir) => l.ext_chrome_body.replace("{path}", &dir.display().to_string()),
                Err(e) => l.ext_chrome_error.replace("{error}", &e.to_string()),
            };
            show_info(&weak, l.ext_chrome_title, text);
        }
    });

    ui.on_install_firefox({
        let weak = ui.as_weak();
        let data_dir = data_dir.clone();
        move || {
            let l = i18n::t();
            let text = match extension::install_firefox(&data_dir) {
                Ok(xpi) => l.ext_firefox_body.replace("{path}", &xpi.display().to_string()),
                Err(e) => l.ext_firefox_error.replace("{error}", &e.to_string()),
            };
            show_info(&weak, l.ext_firefox_title, text);
        }
    });

    let tray = tray::setup(&ui);

    if start_hidden && tray.is_some() {
        slint::run_event_loop()?;
    } else {
        ui.show()?;
        let _ = slint::invoke_from_event_loop(apply_window_effects);
        slint::run_event_loop()?;
        let _ = ui.hide();
    }

    // Window closed: pause all running downloads and save their progress to SQLite.
    drop(tray);
    manager.shutdown();
    Ok(())
}
