//! What the window shows, and what the optional status file holds.

use std::path::PathBuf;

use serde::Serialize;

use crate::native::Native;
use crate::update::Update;

/// When set, every status change is also written to this file as JSON.
pub const STATUS_FILE_ENV: &str = "LASTCORP_DESKTOP_STATUS_FILE";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Checking,
    /// LastDB is not on this Mac. The window waits for the Install button.
    NeedsLastdb,
    /// Apple's developer tools are not on this Mac. The window waits for the button that
    /// opens Apple's installer.
    NeedsTools,
    Installing,
    SettingUp,
    /// The app installed LastDB. The window waits for the owner to read the notices.
    Notices,
    Starting,
    /// The server runs, and Codex is missing or has no sign-in. The window waits for the
    /// owner to sign in to ChatGPT or to say not now.
    NeedsAi,
    Ready,
    Failed,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub state: State,
    pub message: String,
    pub error: Option<String>,
    pub url: Option<String>,
    pub port: Option<u16>,
    /// The page is a LastCorp server that was already running. This app did not start it and
    /// does not stop it.
    pub attached: bool,
    /// The LastDB version this app installed, when it installed one.
    pub lastdb_version: Option<String>,
    pub lastdb_installed_by_app: bool,
    /// The Bun version this app installed, when the Mac had none.
    pub bun_installed: Option<String>,
    /// The helper that runs model turns, after the last start of the server: `running`,
    /// `installed` or `changing_versions`. Empty while this app started no server.
    pub helper: Option<String>,
    /// The AI program that does the employees' work: `signed_in`, `waiting` while the owner
    /// signs in in the browser, `skipped` when the owner said not now. Empty while this app
    /// started no server.
    pub ai: Option<String>,
    /// The AI programs the owner can sign in to, by LastCorp's names for them: the ones the
    /// installed LastCorp can run turns with.
    pub ai_programs: Vec<String>,
    /// The steps that finished, in order.
    pub steps: Vec<String>,
    /// The menu bar item, the Dock badge and what else surrounds the page.
    pub native: Native,
    /// Whether a newer build of this app is published, downloaded and ready.
    pub update: Update,
}

impl Status {
    /// Write the status file through a temporary file, so a reader never sees half of it.
    pub fn write_file(&self) {
        let Some(path) = std::env::var_os(STATUS_FILE_ENV).map(PathBuf::from) else {
            return;
        };
        let Ok(body) = serde_json::to_vec_pretty(self) else {
            return;
        };
        let partial = path.with_extension("partial");
        if std::fs::write(&partial, body).is_ok() {
            let _ = std::fs::rename(&partial, &path);
        }
    }
}
