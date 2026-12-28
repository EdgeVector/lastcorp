//! LastCorp in a window.
//!
//! The registry app (`lastcorp`, the root package of this repository) is unchanged. This program
//! makes sure LastDB, that app and what its install needs are on the Mac (`tools.rs`), starts
//! `lastcorp serve` through the LastDB launcher, and shows its page. Around the page it keeps a menu bar item, the Dock badge and a
//! notification for new mail (`native.rs`). Closing the window leaves the app in the menu bar;
//! Quit ends it. The app replaces itself with a newer published build (`update.rs`).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai;
mod flow;
mod installer;
mod lastdb;
mod native;
mod screen_control;
mod screen_indicator;
mod status;
mod tools;
mod update;

use tauri::{Manager, RunEvent, WindowEvent};

fn main() {
    let app = tauri::Builder::default()
        .menu(native::app_menu)
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(flow::Shared::default())
        .invoke_handler(tauri::generate_handler![
            flow::get_status,
            flow::install_lastdb,
            flow::install_tools,
            flow::sign_in_ai,
            flow::skip_ai,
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
            if let Some(screen_control) =
                screen_control::begin(|| screen_indicator::observer(app.handle()))
                    .map_err(std::io::Error::other)?
            {
                app.manage(screen_control);
            }
            update::begin(app.handle());
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("the LastCorp window could not start");
    app.run(|handle, event| match event {
        RunEvent::ExitRequested { api, code, .. } => {
            if let Some(screen_control) = handle.try_state::<screen_control::ScreenControl>() {
                let handle = handle.clone();
                if screen_control.stop(move || handle.exit(code.unwrap_or_default())) {
                    api.prevent_exit();
                }
            }
        }
        RunEvent::Exit => {
            flow::stop_company(handle);
            // A newer build that is downloaded and checked takes this one's place now.
            update::finish(handle);
        }
        // A click on the Dock icon, or opening the app again, while the window is put away.
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => native::show_window(handle, false),
        _ => {}
    });
}
