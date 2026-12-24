//! LastCorp in a window.
//!
//! The registry app (`lastcorp`, the root package of this repository) is unchanged. This program
//! makes sure LastDB and that app are on the Mac, starts `lastcorp serve` through the LastDB
//! launcher, and shows its page. Around the page it keeps a menu bar item, the Dock badge and a
//! notification for new mail (`native.rs`). Closing the window leaves the app in the menu bar;
//! Quit ends it.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod flow;
mod installer;
mod lastdb;
mod native;
mod status;

use tauri::{Manager, RunEvent, WindowEvent};

fn main() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(flow::Shared::default())
        .invoke_handler(tauri::generate_handler![
            flow::get_status,
            flow::install_lastdb,
            flow::acknowledge_notices,
            flow::retry
        ])
        .on_window_event(|window, event| {
            // The close button puts the window away. The app stays in the menu bar until Quit.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                native::close_window(window.app_handle());
            }
        })
        .setup(|app| {
            flow::begin(app.handle().clone());
            native::begin(app.handle())?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("the LastCorp window could not start");
    app.run(|handle, event| match event {
        RunEvent::Exit => flow::stop_company(handle),
        // A click on the Dock icon, or opening the app again, while the window is put away.
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => native::show_window(handle, false),
        _ => {}
    });
}
