//! The window, and the native pieces around the page: a menu bar item, the Dock badge, a
//! notification for new mail, and a reload when the server comes back or serves a newer page.
//! They keep working while
//! the window is closed: the close button only puts the window away, and the app runs until
//! Quit.
//!
//! One loop reads `/api/company`, the same address the page reads, and no more often than the
//! page does. Everything here but the window follows from that one answer.

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::webview::{DownloadEvent, PageLoadEvent, WebviewWindowBuilder};
use tauri::{AppHandle, Manager, Url, Wry};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;

use crate::{flow, update};

const TRAY_ID: &str = "status";
const WINDOW: &str = "main";
const POLL: Duration = Duration::from_secs(5);
/// Reads that fail in a row before the menu says that LastCorp does not answer.
const MISSES: u32 = 2;
/// The page's inbox button, in `src/ui.html` of this repository.
const OPEN_INBOX: &str = "document.getElementById('inboxBtn')?.click()";
/// The page's AI Settings button. A LastCorp older than 0.23.1 has none and opens its own page.
const OPEN_SETTINGS: &str =
    "(b => b ? b.click() : location.assign('/settings'))(document.getElementById('settingsBtn'))";

/// Load the page again, unless the owner has text or an unsent photo there, or a send still runs.
/// The names are those of `src/ui.html`; a page without one of them has nothing of that kind.
const RELOAD: &str = r#"(() => {
  const maps = [
    () => boardReplies, () => chatSends, () => replies,
  ].flatMap((get) => { try { return [...get().values()]; } catch { return []; } });
  let texts = [], charter = false;
  try {
    texts = Object.values(drafts);
    // An emptied charter is an edit too. The draft goes when the charter is saved.
    charter = drafts.charter !== undefined;
  } catch { /* no drafts on this page */ }
  const typed = [...document.querySelectorAll('textarea, input:not([type=checkbox]):not([type=radio]):not([type=file])')]
    .some((field) => field.id !== 'charter' && field.value !== field.defaultValue && field.value.trim());
  const kept = texts.concat(maps.map((state) => state?.text)).some((text) => text?.trim());
  const busy = maps.some((state) => state?.sending || state?.uploading || state?.attachments?.length);
  if (!charter && !typed && !kept && !busy) location.reload();
})()"#;
/// The server's page is compared with the window's once in this many reads of the company.
const COMPARE: u32 = 3;

/// What the native pieces show. It is part of the status file, so a machine can read it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Native {
    /// The page answered the last read.
    pub connected: bool,
    /// Agents that have not left the company.
    pub employees: usize,
    /// Agents in a turn now.
    pub working: usize,
    /// Unread mail to the owner.
    pub unread: usize,
    /// The text beside the menu bar icon.
    pub menu_bar: String,
    /// The Dock badge. Empty means no badge.
    pub dock_badge: String,
    /// Notifications sent for new mail.
    pub notifications: u32,
    /// Times the window loaded the page again, after the server came back or was updated.
    pub reloads: u32,
    /// The owner closed the window. The app still runs, and the menu bar item or the Dock icon
    /// opens the window again.
    pub window_closed: bool,
}

/// The window is put away. The close button sets it and opening the window clears it.
#[derive(Default)]
struct Closed(AtomicBool);

/// The Inbox menu command navigated from another page and is waiting for the owner's page to
/// finish loading before it presses that page's Inbox button.
#[derive(Default)]
struct PendingInbox(AtomicBool);

/// The page that the window loaded last, to see when an update of LastCorp serves another.
#[derive(Default)]
struct Loaded {
    /// The text of the page. None until it was read after the load.
    text: Mutex<Option<String>>,
    /// How many times the window finished loading a page of the server.
    times: AtomicU32,
}

impl Loaded {
    fn set(&self, text: Option<String>) {
        *self.text.lock().unwrap_or_else(|e| e.into_inner()) = text;
    }

    /// The server serves another page than the window shows. The first read after a load is what
    /// later ones are compared with.
    fn differs(&self, now: String) -> bool {
        let mut text = self.text.lock().unwrap_or_else(|e| e.into_inner());
        match text.as_ref() {
            Some(loaded) => *loaded != now,
            None => {
                *text = Some(now);
                false
            }
        }
    }
}

/// The menu lines that change.
struct Lines {
    working: MenuItem<Wry>,
    inbox: MenuItem<Wry>,
    update: MenuItem<Wry>,
    notes: MenuItem<Wry>,
    skip: MenuItem<Wry>,
    automatic: CheckMenuItem<Wry>,
}

/// The updater's part of the menu. The updater decides every text and what can be chosen.
pub struct UpdateMenu<'a> {
    /// The line that says where the updater is. While a build is ready it is the command.
    pub line: &'a str,
    pub can_restart: bool,
    pub notes: &'a str,
    pub has_notes: bool,
    pub skip: &'a str,
    pub can_skip: bool,
    pub automatic: bool,
    /// This copy can update itself, so the owner has something to turn off.
    pub can_choose: bool,
}

/// The setup page that ships inside the app. The window goes back to it when the server that
/// this app started has stopped.
struct Home(Url);

/// The owner is choosing where a file goes, or the file is being written.
#[derive(Default)]
struct Saving(AtomicBool);

/// Make the window that `tauri.conf.json` describes. That file says `"create": false`, because
/// only a window made here can save a file: without a download handler, WebKit opens a file
/// from the page's Download links in place of the page.
fn make_window(app: &AppHandle) -> tauri::Result<()> {
    app.manage(Saving::default());
    app.manage(PendingInbox::default());
    app.manage(Loaded::default());
    for config in &app.config().app.windows {
        WebviewWindowBuilder::from_config(app, config)?
            .disable_drag_drop_handler()
            .on_page_load(|window, payload| {
                if payload.event() == PageLoadEvent::Finished {
                    page_loaded(window.app_handle(), payload.url());
                }
                if payload.event() == PageLoadEvent::Finished
                    && payload.url().path() == "/"
                    && window
                        .app_handle()
                        .state::<PendingInbox>()
                        .0
                        .swap(false, Ordering::Relaxed)
                {
                    let _ = window.eval(OPEN_INBOX);
                }
            })
            .on_download(|webview, event| {
                if let DownloadEvent::Requested { url, destination } = event {
                    let name = destination
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    ask_where(webview.app_handle(), url, name);
                }
                // WebKit never saves the file. It would need the owner's permission for the
                // whole Downloads folder. A place chosen in a Save dialog needs none.
                false
            })
            .build()?;
    }
    Ok(())
}

/// The window finished loading `url`. When that is the server's page, read it now, so that an
/// update right after the load is seen too.
fn page_loaded(app: &AppHandle, url: &Url) {
    let Some((page, _)) = flow::page(app) else {
        return;
    };
    if !Url::parse(&page).is_ok_and(|page| page.origin() == url.origin()) {
        return;
    }
    let loaded = app.state::<Loaded>();
    loaded.set(None);
    loaded.times.fetch_add(1, Ordering::Relaxed);
    let app = app.clone();
    std::thread::spawn(move || app.state::<Loaded>().set(read(&page)));
}

/// Ask the owner where the file goes, and save it there. Cancel saves nothing.
fn ask_where(app: &AppHandle, url: Url, name: String) {
    // One dialog at a time: a double click on Download asks once.
    if app.state::<Saving>().0.swap(true, Ordering::Relaxed) {
        return;
    }
    let mut dialog = app.dialog().file().set_file_name(name);
    if let Some(window) = window(app) {
        dialog = dialog.set_parent(&window);
    }
    let app = app.clone();
    // The answer comes on a thread of its own, so the window does not wait for the file.
    dialog.save_file(move |place| {
        let result = match place {
            Some(place) => place
                .into_path()
                .map_err(|e| e.to_string())
                .and_then(|place| save(&app, &url, &place)),
            None => Ok(()),
        };
        app.state::<Saving>().0.store(false, Ordering::Relaxed);
        if let Err(why) = result {
            not_saved(&app, &why);
        }
    });
}

/// Read the file from the page's own server and write it to `place`. The write goes straight
/// to the chosen path: macOS allows that path, not its folder.
fn save(app: &AppHandle, url: &Url, place: &Path) -> Result<(), String> {
    let own = flow::page(app)
        .and_then(|(page, _)| Url::parse(&page).ok())
        .is_some_and(|page| page.origin() == url.origin());
    if !own {
        return Err("The file is not from this LastCorp.".to_owned());
    }
    let mut data = Vec::new();
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(120))
        .build()
        .get(url.as_str())
        .call()
        .map_err(|e| format!("LastCorp did not send the file: {e}"))?
        .into_reader()
        .read_to_end(&mut data)
        .map_err(|e| format!("LastCorp did not send the whole file: {e}"))?;
    std::fs::write(place, data).map_err(|e| format!("The file could not be written: {e}"))
}

/// Say on the window that a file was not saved, and why.
fn not_saved(app: &AppHandle, why: &str) {
    let mut dialog = app
        .dialog()
        .message(why)
        .title("The file was not saved")
        .kind(MessageDialogKind::Error);
    if let Some(window) = window(app) {
        dialog = dialog.parent(&window);
    }
    dialog.show(|_| {});
}

/// The menus at the top of the screen: the usual ones, with Settings… where Mac apps have it,
/// under About.
pub fn app_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let menu = Menu::default(app)?;
    let settings = MenuItem::with_id(app, "settings", "Settings…", true, Some("CmdOrCtrl+,"))?;
    if let Some(first) = menu.items()?.first().and_then(|item| item.as_submenu()) {
        first.insert_items(&[&settings, &PredefinedMenuItem::separator(app)?], 2)?;
    }
    Ok(menu)
}

/// Make the window and the menu bar item, and start the loop. Call it once, from the app's setup.
pub fn begin(app: &AppHandle) -> tauri::Result<()> {
    make_window(app)?;
    let working = MenuItem::with_id(app, "working", "Looking for LastCorp", false, None::<&str>)?;
    let inbox = MenuItem::with_id(app, "inbox", "Inbox", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open LastCorp", true, None::<&str>)?;
    let ai_settings = MenuItem::with_id(app, "ai-settings", "AI Settings…", true, None::<&str>)?;
    // The updater sets these four lines (`set_update_menu`). The first can be chosen only
    // while a newer build is ready.
    let update = MenuItem::with_id(app, "update", "Checking for updates", false, None::<&str>)?;
    let notes = MenuItem::with_id(app, "notes", "What's new", false, None::<&str>)?;
    let skip = MenuItem::with_id(app, "skip", "Skip this update", false, None::<&str>)?;
    let automatic = CheckMenuItem::with_id(
        app,
        "automatic",
        "Update automatically",
        false,
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(app, "quit", "Quit LastCorp", true, None::<&str>)?;
    let rules = [
        PredefinedMenuItem::separator(app)?,
        PredefinedMenuItem::separator(app)?,
        PredefinedMenuItem::separator(app)?,
    ];
    let menu = Menu::with_items(
        app,
        &[
            &working,
            &inbox,
            &rules[0],
            &open,
            &ai_settings,
            &rules[1],
            &update,
            &notes,
            &skip,
            &automatic,
            &rules[2],
            &quit,
        ],
    )?;
    TrayIconBuilder::with_id(TRAY_ID)
        .icon_templated(Image::from_bytes(include_bytes!("../icons/tray.png"))?)
        .tooltip("LastCorp")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_window(app, false),
            "inbox" => show_window(app, true),
            // This handler also gets what is chosen in the menus at the top of the screen.
            "ai-settings" | "settings" => show_settings(app),
            "update" => update::restart(app),
            "notes" => update::whats_new(app),
            "skip" => update::skip(app),
            "automatic" => update::toggle_automatic(app),
            // The same exit as Quit in the app menu, so a server this app started is stopped.
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;
    app.manage(Lines {
        working,
        inbox,
        update,
        notes,
        skip,
        automatic,
    });
    app.manage(Closed::default());
    // The app restarted itself for an update while its window was put away.
    if std::env::var_os(update::WINDOW_ENV).is_some_and(|v| v == update::WINDOW_AWAY) {
        close_window(app);
    }
    if let Some(home) = app.get_webview_window(WINDOW).and_then(|w| w.url().ok()) {
        app.manage(Home(home));
    }
    let app = app.clone();
    std::thread::spawn(move || watch(&app));
    Ok(())
}

/// The close button: put the window away and keep the app, its menu bar item and a server that
/// it started.
pub fn close_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window(WINDOW) else {
        return;
    };
    if window.hide().is_ok() {
        if let Some(closed) = app.try_state::<Closed>() {
            closed.0.store(true, Ordering::Relaxed);
        }
    }
}

/// The owner put the window away with the close button.
pub fn put_away(app: &AppHandle) -> bool {
    app.try_state::<Closed>()
        .is_some_and(|closed| closed.0.load(Ordering::Relaxed))
}

/// The owner is at the window: it is on screen and takes the keys, or it is saving a file for
/// them. A Save dialog takes the keys from the window, and an update must not close it.
pub fn in_front(app: &AppHandle) -> bool {
    if app.state::<Saving>().0.load(Ordering::Relaxed) {
        return true;
    }
    !put_away(app)
        && app.get_webview_window(WINDOW).is_some_and(|window| {
            window.is_visible().unwrap_or(false)
                && !window.is_minimized().unwrap_or(false)
                && window.is_focused().unwrap_or(false)
        })
}

/// The app's one window.
pub fn window(app: &AppHandle) -> Option<tauri::WebviewWindow> {
    app.get_webview_window(WINDOW)
}

/// Bring the window back, from the menu bar item or the Dock icon.
pub fn show_window(app: &AppHandle, inbox: bool) {
    let Some(window) = app.get_webview_window(WINDOW) else {
        return;
    };
    let at_root = window.url().is_ok_and(|url| url.path() == "/");
    let at_settings = window.url().is_ok_and(|url| url.path() == "/settings");
    app.state::<PendingInbox>()
        .0
        .store(inbox && !at_root, Ordering::Relaxed);
    if let Some(mut url) = flow::page(app)
        .and_then(|(page, _)| Url::parse(&page).ok())
        .filter(|_| !at_settings || inbox)
    {
        url.set_path("/");
        url.set_query(None);
        url.set_fragment(None);
        if !at_root {
            let _ = window.navigate(url);
        } else if inbox {
            let _ = window.eval(OPEN_INBOX);
        }
    }
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
    if let Some(closed) = app.try_state::<Closed>() {
        closed.0.store(false, Ordering::Relaxed);
    }
}

/// Open AI Settings in the owner's page on LastCorp's own loopback server. When the server is not
/// ready, leave the setup or unavailable page in place instead of opening a browser or claiming
/// that settings can be loaded.
fn show_settings(app: &AppHandle) {
    let Some(window) = app.get_webview_window(WINDOW) else {
        return;
    };
    let at = window.url().ok();
    app.state::<PendingInbox>()
        .0
        .store(false, Ordering::Relaxed);
    if let Some(mut url) = flow::page(app).and_then(|(page, _)| Url::parse(&page).ok()) {
        // The page is open already: turn to its settings and keep what the owner was writing.
        if at.is_some_and(|at| at.origin() == url.origin() && at.path() == "/") {
            let _ = window.eval(OPEN_SETTINGS);
        } else {
            url.set_path("/settings");
            url.set_query(None);
            url.set_fragment(None);
            let _ = window.navigate(url);
        }
    }
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
    if let Some(closed) = app.try_state::<Closed>() {
        closed.0.store(false, Ordering::Relaxed);
    }
}

/// The updater's lines: their texts, the tick, and which of them the owner can choose.
pub fn set_update_menu(app: &AppHandle, menu: &UpdateMenu) {
    let Some(lines) = app.try_state::<Lines>() else {
        return;
    };
    let _ = lines.update.set_text(menu.line);
    let _ = lines.update.set_enabled(menu.can_restart);
    let _ = lines.notes.set_text(menu.notes);
    let _ = lines.notes.set_enabled(menu.has_notes);
    let _ = lines.skip.set_text(menu.skip);
    let _ = lines.skip.set_enabled(menu.can_skip);
    let _ = lines.automatic.set_checked(menu.automatic);
    let _ = lines.automatic.set_enabled(menu.can_choose);
}

fn read(url: &str) -> Option<String> {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(3))
        .build()
        .get(url)
        .call()
        .ok()?
        .into_string()
        .ok()
}

fn get(url: &str) -> Option<Value> {
    serde_json::from_str(&read(url)?).ok()
}

/// Employees, employees in a turn, and the owner's unread mail.
fn counts(page: &str) -> Option<(usize, usize, usize)> {
    let company = get(&format!("{page}api/company"))?;
    let agents = company.get("agents")?.as_array()?;
    let employees = agents.iter().filter(|a| a["state"] != "left").count();
    let working = agents.iter().filter(|a| a["in_turn"] == true).count();
    let unread = company.get("owner_unread")?.as_u64()? as usize;
    Some((employees, working, unread))
}

/// The sender and subject of the newest unread mail to the owner.
fn newest_unread(page: &str) -> Option<(String, String)> {
    let mail = get(&format!("{page}api/owner/mail"))?;
    let newest = mail
        .get("mail")?
        .as_array()?
        .iter()
        .find(|m| m["unread"] == true)?;
    Some((
        newest.get("from")?.as_str()?.to_owned(),
        newest.get("subject")?.as_str()?.to_owned(),
    ))
}

fn notify(app: &AppHandle, page: &str, new: usize) -> bool {
    let (title, body) = match newest_unread(page) {
        Some((from, subject)) if new == 1 => (format!("Mail from {from}"), subject),
        _ => (
            "LastCorp".to_owned(),
            format!("{new} new messages in your inbox"),
        ),
    };
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .is_ok()
}

fn menu_bar(native: &Native) -> String {
    match (native.connected, native.unread) {
        (false, _) => "--".to_owned(),
        (true, 0) => native.working.to_string(),
        (true, unread) => format!("{} · {unread} new", native.working),
    }
}

fn working_line(native: &Native) -> String {
    match (native.connected, native.working) {
        (false, _) => "LastCorp is not answering".to_owned(),
        (true, 0) => format!("No one is working ({} employees)", native.employees),
        (true, working) => format!("{working} of {} employees working", native.employees),
    }
}

fn inbox_line(native: &Native) -> String {
    match native.unread {
        0 => "Inbox".to_owned(),
        unread => format!("Inbox ({unread} unread)"),
    }
}

/// Put `native` in the menu bar, on the Dock icon and in the status file.
fn show(app: &AppHandle, native: &Native) {
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_title(Some(&native.menu_bar));
    }
    if let Some(lines) = app.try_state::<Lines>() {
        let _ = lines.working.set_text(working_line(native));
        let _ = lines.inbox.set_text(inbox_line(native));
    }
    if let Some(window) = app.get_webview_window(WINDOW) {
        let badge = (native.unread > 0).then_some(native.unread as i64);
        let _ = window.set_badge_count(badge);
    }
    flow::set_native(app, native.clone());
}

/// Load the server's page again, so the window shows the server that runs now. A page with
/// text that is not sent stays, and the loop asks again.
fn reload(app: &AppHandle, page: &str) {
    let (Some(window), Ok(url)) = (app.get_webview_window(WINDOW), Url::parse(page)) else {
        return;
    };
    let there = window.url().is_ok_and(|at| at.origin() == url.origin());
    let _ = if there {
        window.eval(RELOAD)
    } else {
        window.navigate(url)
    };
}

/// The server that this app started has stopped. Show the setup page and start it again, once.
/// A server that this app did not start is never started here: its owner restarts it, and the
/// loop loads the page again when it answers.
fn start_again(app: &AppHandle) -> bool {
    let (Some(window), Some(home)) = (app.get_webview_window(WINDOW), app.try_state::<Home>())
    else {
        return false;
    };
    flow::stopped(app);
    if window.navigate(home.0.clone()).is_err() {
        return false;
    }
    flow::retry(app.clone());
    true
}

fn watch(app: &AppHandle) {
    let mut native = Native::default();
    let mut shown: Option<Native> = None;
    let mut misses = 0u32;
    // The server went away and its owner restarts it. Load the page again when it answers.
    let mut reload_on_return = false;
    // The server's page changed. Load it once the owner is not at the window.
    let mut changed = false;
    let mut reads = 0u32;
    let mut loads = app.state::<Loaded>().times.load(Ordering::Relaxed);
    // The unread count at the last read. A notification needs an earlier count to compare with.
    let mut unread_before: Option<usize> = None;
    loop {
        std::thread::sleep(POLL);
        let Some((page, attached)) = flow::page(app) else {
            continue;
        };
        match counts(&page) {
            Some((employees, working, unread)) => {
                let times = app.state::<Loaded>().times.load(Ordering::Relaxed);
                if times != loads {
                    if reload_on_return || changed {
                        native.reloads += 1;
                    }
                    (loads, reload_on_return, changed) = (times, false, false);
                }
                reads += 1;
                if !changed && reads.is_multiple_of(COMPARE) {
                    changed = read(&page).is_some_and(|now| app.state::<Loaded>().differs(now));
                }
                if (reload_on_return && attached) || (changed && !in_front(app)) {
                    reload(app, &page);
                }
                misses = 0;
                native.connected = true;
                native.employees = employees;
                native.working = working;
                native.unread = unread;
                if let Some(before) = unread_before {
                    if unread > before && notify(app, &page, unread - before) {
                        native.notifications += 1;
                    }
                }
                unread_before = Some(unread);
            }
            None => {
                misses += 1;
                if misses < MISSES {
                    continue;
                }
                native.connected = false;
                native.working = 0;
                if attached {
                    reload_on_return = true;
                } else if flow::company_stopped(app) && start_again(app) {
                    native.reloads += 1;
                }
            }
        }
        native.window_closed = app
            .try_state::<Closed>()
            .is_some_and(|closed| closed.0.load(Ordering::Relaxed));
        native.menu_bar = menu_bar(&native);
        native.dock_badge = match native.unread {
            0 => String::new(),
            unread => unread.to_string(),
        };
        if shown.as_ref() != Some(&native) {
            show(app, &native);
            shown = Some(native.clone());
        }
    }
}
