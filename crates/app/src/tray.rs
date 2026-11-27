use slint::ComponentHandle;

use crate::{Assets, DrovenTray, MainWindow};

pub fn setup(ui: &MainWindow) -> Option<DrovenTray> {
    let tray = DrovenTray::new().ok()?;

    tray.set_app_icon(ui.global::<Assets>().get_logo());

    let weak = ui.as_weak();
    tray.on_show_requested(move || {
        if let Some(ui) = weak.upgrade() {
            let _ = crate::show_download_window(&ui);
        }
    });
    tray.on_exit_requested(|| {
        let _ = slint::quit_event_loop();
    });

    tray.show().ok()?;
    Some(tray)
}
