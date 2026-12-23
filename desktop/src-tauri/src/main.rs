//! LastCorp in a window.
//!
//! The registry app (`lastcorp`, the root package of this repository) is unchanged. This program
//! makes sure LastDB and that app are on the Mac, starts `lastcorp serve` through the LastDB
//! launcher, and shows its page. Around the page it keeps a menu bar item, the Dock badge and a
//! notification for new mail (`native.rs`).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod flow;
mod installer;
mod lastdb;
mod native;
mod status;

use tauri::RunEvent;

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
        .setup(|app| {
            flow::begin(app.handle().clone());
            native::begin(app.handle())?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("the LastCorp window could not start");
    app.run(|handle, event| {
        if let RunEvent::Exit = event {
            flow::stop_company(handle);
        }
    });
}
