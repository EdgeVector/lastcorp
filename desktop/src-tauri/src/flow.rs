//! First run, as one loop: look at the Mac, take the one step its state needs, look again.
//!
//! | State of the Mac | Step |
//! |---|---|
//! | LastDB is not installed | Wait for the Install button, then run the installer that LastDB publishes. |
//! | LastDB is installed and stopped, or the app's listing is not installed | `lastdb setup --app`. Before it: wait for the button that opens Apple's installer when the Mac has no developer tools, and install Bun when the Mac has none (`tools.rs`). |
//! | Ready | Start `lastcorp serve` through the launcher, make sure the helper that runs model turns is installed, and show the page. When LastCorp already runs, show that one and leave its helper alone. |
//! | The server runs, and Codex is missing or has no sign-in | Wait for **Sign in with ChatGPT** or **Not now** (`ai.rs`). After a sign-in the server starts again, so that LastCorp reads it. |

use std::fs::{self, File};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager, State as Managed};

use crate::ai;
use crate::installer;
use crate::lastdb::{self, Probe, APP_COMMAND, APP_ID};
use crate::native::Native;
use crate::status::{State, Status};
use crate::tools;
use crate::update::Update;

/// Set to `1` to press Install, Continue and Restart to update without a person. The same
/// functions run as for the buttons. It exists so that a machine can prove the first run. A
/// machine cannot sign in to ChatGPT: it presses that button, waits a short time, and then
/// presses Not now.
const AUTORUN_ENV: &str = "LASTCORP_DESKTOP_AUTORUN";
const NOTICES_MARKER: &str = "notices-pending";
const SERVE_WAIT: Duration = Duration::from_secs(120);
/// How long one request to a LastCorp page may take. A busy Mac answers slowly, and a server
/// that answers late is still a server. A port that nothing listens on refuses at once.
const ANSWER_WAIT: Duration = Duration::from_secs(10);
/// Apple's installer downloads the developer tools. On a slow line that takes a long time.
const TOOLS_WAIT: Duration = Duration::from_secs(2 * 60 * 60);
/// Give macOS a moment to show the installer process after `xcode-select --install` returns.
const TOOLS_LAUNCH_WAIT: Duration = Duration::from_secs(10);
/// How long Codex's sign-in page may stay open in the browser.
const SIGN_IN_WAIT: Duration = Duration::from_secs(15 * 60);
/// The same wait when no person is there (`LASTCORP_DESKTOP_AUTORUN`).
const SIGN_IN_WAIT_ALONE: Duration = Duration::from_secs(10);
/// LastCorp runs one server for a company and refuses a second one with this line. It is
/// printed by `serve` in `src/main.rs` of this repository.
const ALREADY_RUNS: &str = "lastcorp serve already runs as PID ";

#[derive(Default)]
pub struct Shared {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    status: Status,
    busy: bool,
    retry: Retry,
    company: Option<Child>,
    /// The owner said not now to the sign-in. It holds until the app quits.
    ai_skipped: bool,
    /// Codex's sign-in, while the browser shows ChatGPT's page.
    sign_in: Option<Child>,
}

#[derive(Clone, Copy, Default)]
enum Retry {
    #[default]
    Run,
    DeveloperTools,
}

pub fn autorun() -> bool {
    std::env::var_os(AUTORUN_ENV).is_some_and(|v| v == "1")
}

fn update(app: &AppHandle, change: impl FnOnce(&mut Status)) {
    let shared = app.state::<Shared>();
    let snapshot = {
        let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        change(&mut inner.status);
        inner.status.clone()
    };
    snapshot.write_file();
    let _ = app.emit("status", snapshot);
}

fn enter(app: &AppHandle, state: State, message: &str) {
    update(app, |s| {
        s.state = state;
        s.message = message.to_owned();
        s.error = None;
    });
}

fn fail_tools(app: &AppHandle, message: String) {
    let shared = app.state::<Shared>();
    shared.inner.lock().unwrap_or_else(|e| e.into_inner()).retry = Retry::DeveloperTools;
    update(app, |s| {
        s.state = State::Failed;
        s.message = "Apple's developer tools are not installed".to_owned();
        s.error = Some(message);
    });
}

fn step_done(app: &AppHandle, step: &str) {
    update(app, |s| s.steps.push(step.to_owned()));
}

fn current(app: &AppHandle) -> State {
    let shared = app.state::<Shared>();
    let inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
    inner.status.state
}

fn marker(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir.join(NOTICES_MARKER))
}

fn install_lastdb_now(app: &AppHandle) -> Result<(), String> {
    enter(app, State::Installing, "Installing LastDB");
    // The installer downloads and checks the current stable release and runs its
    // `lastdb setup`. Setup copies the two programs into the LastDB home, links the command
    // and starts the login service. From here on LastDB updates itself.
    let version = installer::install(&|message| enter(app, State::Installing, message))?;
    fs::write(marker(app)?, b"1\n").map_err(|e| e.to_string())?;
    update(app, |s| {
        s.lastdb_version = Some(version.clone());
        s.lastdb_installed_by_app = true;
        s.steps.push("lastdb_installed".to_owned());
    });
    Ok(())
}

fn drive(app: &AppHandle, mut may_install: bool) -> Result<(), String> {
    for _ in 0..4 {
        enter(app, State::Checking, "Looking for LastDB");
        match lastdb::probe() {
            Probe::NotInstalled if may_install => {
                install_lastdb_now(app)?;
                may_install = false;
            }
            Probe::NotInstalled => {
                enter(app, State::NeedsLastdb, "LastDB is not installed");
                return Ok(());
            }
            Probe::NeedsSetup(cli) => {
                // LastDB fetches each app's source with git, and the apps LastCorp depends on
                // call Bun when they install.
                if !tools::developer_tools() {
                    enter(
                        app,
                        State::NeedsTools,
                        "Apple's developer tools are not installed",
                    );
                    return Ok(());
                }
                if !tools::has_bun() {
                    enter(app, State::Installing, "Installing Bun");
                    tools::install_bun()?;
                    update(app, |s| {
                        s.bun_installed = Some(tools::BUN_VERSION.to_owned());
                        s.steps.push("bun_installed".to_owned());
                    });
                }
                enter(app, State::SettingUp, "Setting up LastCorp in LastDB");
                lastdb::setup(&cli, true)?;
                step_done(app, "app_set_up");
            }
            Probe::Ready(cli) => {
                if marker(app)?.exists() {
                    enter(app, State::Notices, "LastDB is installed");
                    return Ok(());
                }
                return start_company(app, &cli);
            }
        }
    }
    Err("LastDB did not become ready after setup".into())
}

/// One pass of the loop. Only one runs at a time.
fn run(app: &AppHandle, may_install: bool) {
    let shared = app.state::<Shared>();
    {
        let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.busy {
            return;
        }
        inner.busy = true;
    }
    let outcome = drive(app, may_install);
    shared.inner.lock().unwrap_or_else(|e| e.into_inner()).busy = false;
    if let Err(message) = outcome {
        shared.inner.lock().unwrap_or_else(|e| e.into_inner()).retry = Retry::Run;
        update(app, |s| {
            s.state = State::Failed;
            s.error = Some(message);
        });
        return;
    }
    if autorun() {
        match current(app) {
            State::NeedsLastdb => press_install(app),
            State::Notices => press_continue(app),
            // A machine cannot sign in. It presses the button, lets Codex's sign-in wait for
            // a short time, and then says not now.
            State::NeedsAi => press_sign_in(app, "codex"),
            _ => {}
        }
    }
}

fn in_background(app: &AppHandle, work: impl FnOnce(AppHandle) + Send + 'static) {
    let app = app.clone();
    std::thread::spawn(move || work(app));
}

/// What the Install button does.
fn press_install(app: &AppHandle) {
    in_background(app, |app| run(&app, true));
}

/// What the button for Apple's developer tools does: open Apple's installer, wait until the
/// tools are there, and go on.
fn press_tools(app: &AppHandle) {
    in_background(app, |app| {
        {
            let shared = app.state::<Shared>();
            let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.busy {
                return;
            }
            inner.busy = true;
            inner.retry = Retry::Run;
        }
        if let Err(message) = tools::ask_for_developer_tools() {
            app.state::<Shared>()
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .busy = false;
            fail_tools(&app, message);
            return;
        }
        enter(
            &app,
            State::Installing,
            "Apple's developer-tools installer is open. Choose Install in Apple's window. The download may take a while; LastCorp continues when it finishes",
        );
        let started = Instant::now();
        let mut installer_seen = false;
        let outcome = loop {
            if tools::developer_tools() {
                break Ok(());
            }
            let installer_open = tools::developer_tools_installer_open();
            installer_seen |= installer_open;
            if !installer_open && (installer_seen || started.elapsed() >= TOOLS_LAUNCH_WAIT) {
                break Err("Apple's developer tools are not installed. Try again.".to_owned());
            }
            if started.elapsed() >= TOOLS_WAIT {
                break Err("Apple's developer-tools installation timed out. Try again.".to_owned());
            }
            std::thread::sleep(Duration::from_secs(1));
        };
        app.state::<Shared>()
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .busy = false;
        match outcome {
            Ok(()) => {
                step_done(&app, "developer_tools_installed");
                run(&app, false);
            }
            Err(message) => fail_tools(&app, message),
        }
    });
}

fn stop_sign_in(app: &AppHandle) {
    let child = app
        .state::<Shared>()
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sign_in
        .take();
    if let Some(mut child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// The program on this Mac. When there is none, its maker's installer puts it there.
fn program_file(app: &AppHandle, program: &ai::Program) -> Result<PathBuf, String> {
    if let Some(file) = program.find() {
        return Ok(file);
    }
    update(app, |s| {
        s.ai = Some("installing".to_owned());
        s.message = format!(
            "Installing {} with {}'s installer",
            program.name, program.maker
        );
    });
    let file = program.install(&|line| update(app, |s| s.message = line.to_owned()))?;
    step_done(app, &format!("{}_installed", program.id));
    Ok(file)
}

fn sign_in(app: &AppHandle, program: &ai::Program) -> Result<bool, String> {
    let codex = program_file(app, program)?;
    if program.signed_in(&codex) {
        return Ok(true);
    }
    let log_dir = app.path().app_log_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&log_dir)
        .map_err(|e| format!("cannot create {}: {e}", log_dir.display()))?;
    let log = log_dir.join(format!("{}-login.log", program.id));
    stop_sign_in(app);
    let child = program.start_login(&codex, &log)?;
    let shared = app.state::<Shared>();
    shared
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sign_in = Some(child);
    step_done(app, "sign_in_started");
    let wait = if autorun() {
        SIGN_IN_WAIT_ALONE
    } else {
        SIGN_IN_WAIT
    };
    update(app, |s| {
        s.ai = Some("waiting".to_owned());
        s.message = format!(
            "Waiting for you to sign in to {} in your browser",
            program.account
        );
    });
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        if program.signed_in(&codex) {
            stop_sign_in(app);
            return Ok(true);
        }
        let ended = {
            let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            match inner.sign_in.as_mut() {
                // Not now, or a second press of the button, took it away.
                None => return Ok(false),
                Some(child) => child.try_wait().map_err(|e| e.to_string())?,
            }
        };
        if let Some(exit) = ended {
            stop_sign_in(app);
            // The program writes its sign-in a moment before it ends.
            if program.signed_in(&codex) {
                return Ok(true);
            }
            return Err(format!(
                "{} ended its sign-in without one ({exit}).\n{}",
                program.name,
                log_tail(&log)
            ));
        }
        if started.elapsed() > wait {
            stop_sign_in(app);
            return Ok(false);
        }
    }
}

/// The programs a machine presses, one after the other, before it says not now. A machine
/// may name programs that the page does not offer, to show that their installers work.
fn autorun_programs() -> Vec<&'static ai::Program> {
    std::env::var("LASTCORP_DESKTOP_AUTORUN_AI")
        .unwrap_or_else(|_| "codex".to_owned())
        .split(',')
        .filter_map(|id| ai::program(id.trim()))
        .collect()
}

/// What a **Sign in with …** button does.
fn press_sign_in(app: &AppHandle, id: &str) {
    let Some(program) = ai::program(id) else {
        return;
    };
    in_background(app, move |app| {
        if current(&app) != State::NeedsAi {
            return;
        }
        // A machine cannot sign in. It lets each sign-in wait for a short time.
        let programs = if autorun() {
            autorun_programs()
        } else {
            vec![program]
        };
        let mut result = Ok(false);
        for program in programs {
            result = sign_in(&app, program);
            if !matches!(result, Ok(false)) {
                break;
            }
        }
        match result {
            Ok(true) => {
                step_done(&app, "ai_signed_in");
                // Start the server again, so that LastCorp reads the sign-in.
                run(&app, false);
            }
            Ok(false) => {
                update(&app, |s| {
                    if s.state == State::NeedsAi {
                        s.ai = None;
                        s.message = "Nobody signed in".to_owned();
                    }
                });
                if autorun() {
                    press_skip_ai(&app);
                }
            }
            Err(message) => update(&app, |s| {
                s.state = State::Failed;
                s.error = Some(message);
            }),
        }
    });
}

/// What **Not now** does.
fn press_skip_ai(app: &AppHandle) {
    in_background(app, |app| {
        if current(&app) != State::NeedsAi {
            return;
        }
        stop_sign_in(&app);
        app.state::<Shared>()
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ai_skipped = true;
        step_done(&app, "ai_skipped");
        run(&app, false);
    });
}

/// What the Continue button under the notices does.
fn press_continue(app: &AppHandle) {
    in_background(app, |app| {
        if let Ok(path) = marker(&app) {
            let _ = fs::remove_file(path);
        }
        step_done(&app, "notices_acknowledged");
        run(&app, false);
    });
}

pub fn begin(app: AppHandle) {
    in_background(&app, |app| run(&app, false));
}

#[tauri::command]
pub fn get_status(shared: Managed<'_, Shared>) -> Status {
    shared
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .status
        .clone()
}

#[tauri::command]
pub fn install_lastdb(app: AppHandle) {
    press_install(&app);
}

#[tauri::command]
pub fn install_tools(app: AppHandle) {
    press_tools(&app);
}

#[tauri::command]
pub fn sign_in_ai(app: AppHandle, program: Option<String>) {
    press_sign_in(&app, program.as_deref().unwrap_or("codex"));
}

#[tauri::command]
pub fn skip_ai(app: AppHandle) {
    press_skip_ai(&app);
}

#[tauri::command]
pub fn acknowledge_notices(app: AppHandle) {
    press_continue(&app);
}

#[tauri::command]
pub fn retry(app: AppHandle) {
    let retry = app
        .state::<Shared>()
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retry;
    match retry {
        Retry::Run => in_background(&app, |app| run(&app, false)),
        Retry::DeveloperTools => press_tools(&app),
    }
}

/// The page's address while the window shows it, and whether another process serves it.
pub fn page(app: &AppHandle) -> Option<(String, bool)> {
    let shared = app.state::<Shared>();
    let inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
    let status = &inner.status;
    if status.state != State::Ready {
        return None;
    }
    status.url.clone().map(|url| (url, status.attached))
}

/// True when no server that this app started is running.
pub fn company_stopped(app: &AppHandle) -> bool {
    let shared = app.state::<Shared>();
    let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
    match inner.company.as_mut() {
        Some(child) => !matches!(child.try_wait(), Ok(None)),
        None => true,
    }
}

/// The server that this app started has stopped. Leave the ready state, so that the setup page
/// does not send the window back to an address that no longer answers.
pub fn stopped(app: &AppHandle) {
    enter(app, State::Starting, "LastCorp stopped. Starting it again");
}

pub fn set_native(app: &AppHandle, native: Native) {
    update(app, |s| s.native = native);
}

pub fn set_update(app: &AppHandle, state: Update) {
    update(app, |s| s.update = state);
}

fn free_port() -> Result<u16, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| format!("no free port: {e}"))?;
    listener
        .local_addr()
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

fn answers(url: &str) -> bool {
    ureq::AgentBuilder::new()
        .timeout(ANSWER_WAIT)
        .build()
        .get(url)
        .call()
        .is_ok()
}

fn log_tail(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(8)..].join("\n")
}

/// The process that serves LastCorp already, when our own `serve` was refused because of it.
///
/// `log` holds what our own `serve` printed. LastCorp's refusal names the process that serves.
fn refusing_server(log: &Path) -> Option<u32> {
    let text = fs::read_to_string(log).ok()?;
    text.lines()
        .find_map(|line| line.split_once(ALREADY_RUNS))?
        .1
        .trim()
        .parse()
        .ok()
}

fn alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// What became of the LastCorp server that refused ours.
enum Other {
    /// It answers on this port and address. That is the page.
    Serving(u16, String),
    /// It stopped, for example because an update replaced it. Nothing refuses a new start.
    Gone,
    /// It runs and did not answer in time.
    Silent,
}

/// Waits for the server `pid` to answer, for as long as a server of our own gets to start.
///
/// The other server may be starting, or the Mac may be busy, so one look is not enough.
fn other_server(pid: u32) -> Other {
    let started = Instant::now();
    loop {
        if let Some((port, url)) = serving(pid) {
            return Other::Serving(port, url);
        }
        if !alive(pid) {
            return Other::Gone;
        }
        if started.elapsed() > SERVE_WAIT {
            return Other::Silent;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The local port that the process listens on, and that answers.
fn serving(pid: u32) -> Option<(u16, String)> {
    let out = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-p", &pid.to_string()])
        .args(["-iTCP", "-sTCP:LISTEN", "-Fn"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("n127.0.0.1:"))
        .filter_map(|port| port.parse::<u16>().ok())
        .map(|port| (port, format!("http://127.0.0.1:{port}/")))
        .find(|(_, url)| answers(url))
}

fn start_company(app: &AppHandle, cli: &Path) -> Result<(), String> {
    let started = Instant::now();
    loop {
        match start_company_once(app, cli, true) {
            Err(error) if error == "lastcorp serve is already running" => {
                if started.elapsed() > SERVE_WAIT {
                    return Err("LastCorp could not connect to the running server in time.".into());
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            result => return result,
        }
    }
}

/// `again` allows one more start when the server that refused this one stops meanwhile.
fn start_company_once(app: &AppHandle, cli: &Path, again: bool) -> Result<(), String> {
    enter(app, State::Starting, "Starting LastCorp");
    stop_company(app);
    let port = free_port()?;
    let url = format!("http://127.0.0.1:{port}/");
    let log_dir = app.path().app_log_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&log_dir)
        .map_err(|e| format!("cannot create {}: {e}", log_dir.display()))?;
    let log_path = log_dir.join("company.log");
    let log =
        File::create(&log_path).map_err(|e| format!("cannot write {}: {e}", log_path.display()))?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;

    // The LastDB launcher starts the installed app command with its own socket and limits.
    // The child gets its own process group so that quitting stops the launcher and the server.
    let child = lastdb::command(cli)
        .args([
            "app",
            "run",
            APP_ID,
            APP_COMMAND,
            "serve",
            "--port",
            &port.to_string(),
        ])
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .process_group(0)
        .spawn()
        .map_err(|e| format!("could not start LastCorp: {e}"))?;
    // Hand the child over before waiting for it, so that quitting during the wait stops it.
    let shared = app.state::<Shared>();
    shared
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .company = Some(child);

    let started = Instant::now();
    loop {
        let exit = {
            let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            match inner.company.as_mut() {
                Some(child) => child.try_wait().map_err(|e| e.to_string())?,
                None => return Err("LastCorp was stopped while starting".into()),
            }
        };
        if let Some(exit) = exit {
            shared
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .company = None;
            let Some(pid) = refusing_server(&log_path) else {
                if log_tail(&log_path).contains("lastcorp serve is already running") {
                    return Err("lastcorp serve is already running".into());
                }
                return Err(format!(
                    "LastCorp stopped while starting ({exit}).\n{}",
                    log_tail(&log_path)
                ));
            };
            enter(app, State::Starting, "Connecting to the LastCorp that runs");
            return match other_server(pid) {
                Other::Serving(running_port, running_url) => {
                    // The owner already runs LastCorp. Show that page. This window started
                    // nothing, so quitting stops nothing.
                    update(app, |s| {
                        s.state = State::Ready;
                        s.message = "LastCorp was already running".to_owned();
                        s.error = None;
                        s.url = Some(running_url.clone());
                        s.port = Some(running_port);
                        s.attached = true;
                        s.steps.push("company_already_running".to_owned());
                    });
                    Ok(())
                }
                Other::Gone if again => start_company_once(app, cli, false),
                Other::Gone => Err(format!(
                    "LastCorp was already running as process {pid}, and that process stopped. Try again."
                )),
                Other::Silent => Err(format!(
                    "LastCorp already runs as process {pid}, and it did not answer in {} seconds.",
                    SERVE_WAIT.as_secs()
                )),
            };
        }
        if answers(&url) {
            break;
        }
        if started.elapsed() > SERVE_WAIT {
            stop_company(app);
            return Err(format!(
                "LastCorp did not answer on {url}.\n{}",
                log_tail(&log_path)
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // This app started the server, so it also looks after the helper that runs model turns.
    // A LastCorp that was already running keeps the helper its owner gave it.
    enter(app, State::Starting, "Starting the helper that runs the AI");
    let helper = match tools::ensure_helper() {
        Ok(helper) => helper,
        Err(message) => {
            stop_company(app);
            return Err(message);
        }
    };
    update(app, |s| {
        s.helper = Some(helper.word().to_owned());
        if helper != tools::Helper::Running {
            s.steps.push("helper_installed".to_owned());
        }
    });
    // Every turn of an employee runs in an AI program under the owner's sign-in to it.
    let offered = ai::offered(tools::lastcorp_version());
    let skipped = shared
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .ai_skipped;
    if ai::any_signed_in(&offered) {
        update(app, |s| s.ai = Some("signed_in".to_owned()));
    } else if skipped {
        update(app, |s| s.ai = Some("skipped".to_owned()));
    } else {
        // The server keeps running behind this screen. Both buttons end in another start.
        update(app, |s| {
            s.state = State::NeedsAi;
            s.message = "Your employees need a sign-in".to_owned();
            s.error = None;
            s.ai = None;
            s.ai_programs = offered.iter().map(|p| p.id.to_owned()).collect();
        });
        return Ok(());
    }
    update(app, |s| {
        s.state = State::Ready;
        s.message = "LastCorp is running".to_owned();
        s.error = None;
        s.url = Some(url.clone());
        s.port = Some(port);
        s.attached = false;
        s.steps.push("company_serving".to_owned());
    });
    Ok(())
}

fn signal_group(child: &Child, signal: &str) {
    let group = format!("-{}", child.id());
    let _ = Command::new("/bin/kill")
        .args([signal, "--", &group])
        .status();
}

/// Stop the server this window started, and a sign-in that still waits. LastDB itself keeps
/// running.
pub fn stop_company(app: &AppHandle) {
    stop_sign_in(app);
    let child = app
        .state::<Shared>()
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .company
        .take();
    let Some(mut child) = child else {
        return;
    };
    signal_group(&child, "-TERM");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    signal_group(&child, "-KILL");
    let _ = child.wait();
}
