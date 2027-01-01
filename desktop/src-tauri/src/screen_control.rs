//! A narrow, authenticated screen-control endpoint owned by the signed desktop process.
//!
//! The provider host can request only the fixed actions in [`ScreenAction`]. A connection owns
//! one short lease. The visible observer must acknowledge `show` before an action can be admitted,
//! and every end or uncertainty revokes admission before synchronously clearing the observer.

use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone, Debug)]
pub struct LeaseNotice {
    pub lease_id: String,
    pub expires_at_unix_ms: u64,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseLossReason {
    PresentationLost,
    CleanupCompleted,
    CleanupUncertain,
}

pub type LeaseLoss = Arc<dyn Fn(&str, u64, LeaseLossReason) -> Result<(), String> + Send + Sync>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseClear {
    Completed,
    Deferred,
    Uncertain,
}

pub enum LeasePresentationError {
    Failed(String),
    Uncertain(String),
}

pub trait LeaseObserver: Send + Sync {
    fn show(&self, notice: &LeaseNotice) -> Result<(), LeasePresentationError>;
    fn clear(&self, lease_id: &str, generation: u64) -> Result<LeaseClear, String>;
    fn on_loss(&self, handler: LeaseLoss) -> Result<(), String>;
}

pub struct ScreenControl {
    inner: Arc<Mutex<Lifecycle>>,
    drop_cleanup: DropCleanup,
}

struct Lifecycle {
    controller: Option<platform::Controller>,
    stopping: bool,
}

struct DropCleanup {
    shared: Arc<DropCleanupShared>,
}

struct DropCleanupShared {
    state: Mutex<DropCleanupState>,
    changed: Condvar,
}

struct DropCleanupState {
    controllers: Vec<platform::Controller>,
    closing: bool,
}

impl DropCleanup {
    fn start() -> Result<Self, String> {
        let shared = Arc::new(DropCleanupShared {
            state: Mutex::new(DropCleanupState {
                controllers: Vec::new(),
                closing: false,
            }),
            changed: Condvar::new(),
        });
        let run_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("lastcorp-screen-control-drop".into())
            .spawn(move || loop {
                let controllers = {
                    let mut state = run_shared
                        .state
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    while state.controllers.is_empty() && !state.closing {
                        state = run_shared
                            .changed
                            .wait(state)
                            .unwrap_or_else(|error| error.into_inner());
                    }
                    if state.controllers.is_empty() && state.closing {
                        return;
                    }
                    std::mem::take(&mut state.controllers)
                };
                for controller in controllers {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        controller.stop();
                    }));
                }
            })
            .map_err(|_| "Cannot start the screen-control cleanup owner")?;
        Ok(Self { shared })
    }

    fn retain(&self, controller: platform::Controller) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .controllers
            .push(controller);
        self.shared.changed.notify_one();
    }
}

impl Drop for DropCleanup {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .closing = true;
        self.shared.changed.notify_one();
    }
}

impl ScreenControl {
    pub fn stop(&self, finished: impl FnOnce() + Send + 'static) -> bool {
        let mut lifecycle = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if lifecycle.controller.is_none() {
            return lifecycle.stopping;
        }
        if lifecycle.stopping {
            return true;
        }
        lifecycle.stopping = true;
        drop(lifecycle);

        let inner = Arc::clone(&self.inner);
        if std::thread::Builder::new()
            .name("lastcorp-screen-control-stop".into())
            .spawn(move || {
                let controller = inner
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .controller
                    .take();
                if let Some(controller) = controller {
                    controller.stop();
                }
                inner
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .stopping = false;
                finished();
            })
            .is_err()
        {
            self.inner
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .stopping = false;
            return false;
        }
        true
    }
}

impl Drop for ScreenControl {
    fn drop(&mut self) {
        let controller = {
            let mut lifecycle = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if lifecycle.stopping {
                None
            } else {
                lifecycle.controller.take()
            }
        };
        if let Some(controller) = controller {
            // Owner drop can happen on the AppKit thread, including from a nested run-loop turn.
            // The cleanup owner was created before this controller, so drop only transfers
            // ownership and cannot synchronously re-enter AppKit or lose a failed spawn race.
            self.drop_cleanup.retain(controller);
        }
    }
}

pub fn begin(
    observer: impl FnOnce() -> Result<Arc<dyn LeaseObserver>, String>,
) -> Result<Option<ScreenControl>, String> {
    let drop_cleanup = DropCleanup::start()?;
    Ok(platform::begin(observer)?.map(|controller| ScreenControl {
        inner: Arc::new(Mutex::new(Lifecycle {
            controller: Some(controller),
            stopping: false,
        })),
        drop_cleanup,
    }))
}

#[cfg(target_os = "macos")]
pub(crate) fn signed_lastcorp_process(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .filter(|p| *p > 0)
        .and_then(|p| platform::signed_process_matches(p, platform::PROVIDER_REQUIREMENT).ok())
        .unwrap_or(false)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn signed_lastcorp_process(_pid: u32) -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::LeaseObserver;
    use std::sync::Arc;

    pub struct Controller;

    pub fn begin(
        _observer: impl FnOnce() -> Result<Arc<dyn LeaseObserver>, String>,
    ) -> Result<Option<Controller>, String> {
        Ok(None)
    }

    impl Controller {
        pub fn stop(self) {}
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{
        LeaseClear, LeaseLoss, LeaseLossReason, LeaseNotice, LeaseObserver, LeasePresentationError,
    };
    use serde::{Deserialize, Serialize};
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::ffi::{c_void, CString};
    use std::fs::OpenOptions;
    use std::io::{ErrorKind, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use uuid::Uuid;

    const PROTOCOL: u32 = 1;
    const WIRE_LIMIT: usize = 4 * 1024;
    const MAX_LEASE: Duration = Duration::from_secs(10);
    const MAX_COMPLETED_RECEIPTS: usize = 64;
    const IDLE_READ: Duration = Duration::from_secs(5);
    const REPLY_WRITE: Duration = Duration::from_secs(2);
    const IO_POLL: Duration = Duration::from_millis(100);
    pub(super) const PROVIDER_REQUIREMENT: &str = "identifier \"com.edgevector.lastcorp\" and anchor apple generic and certificate leaf[subject.OU] = \"AMF33YZX7Z\"";
    const DESKTOP_REQUIREMENT: &str = "identifier \"com.edgevector.lastcorp.desktop\" and anchor apple generic and certificate leaf[subject.OU] = \"AMF33YZX7Z\"";

    #[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    enum ScreenAction {
        MovePointer { x: i32, y: i32 },
        LeftClick { x: i32, y: i32 },
        KeyPress { key_code: u16, modifiers: u8 },
        Scroll { delta_y: i32 },
    }

    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    enum Request {
        Acquire {
            auth: String,
            lease_id: String,
            expires_at_unix_ms: u64,
        },
        Action {
            auth: String,
            lease_id: String,
            receipt: String,
            action: ScreenAction,
        },
        Status {
            auth: String,
            receipt: String,
            action: ScreenAction,
        },
        Release {
            auth: String,
            lease_id: String,
        },
    }

    impl Request {
        fn auth(&self) -> &str {
            match self {
                Self::Acquire { auth, .. }
                | Self::Action { auth, .. }
                | Self::Status { auth, .. }
                | Self::Release { auth, .. } => auth,
            }
        }
    }

    #[derive(Serialize)]
    struct Reply {
        ok: bool,
        #[serde(skip_serializing_if = "String::is_empty")]
        error: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        receipt: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        status: String,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct EndpointState {
        protocol: u32,
        pid: u32,
        socket: String,
        auth: String,
    }

    struct Lease {
        id: String,
        generation: u64,
        deadline: Instant,
        ready: bool,
        actions: u8,
    }

    struct Admission {
        accepting: bool,
        poisoned: bool,
        generation: u64,
        lease: Option<Lease>,
        deferred_clears: HashSet<(String, u64)>,
        uncertain_clears: HashSet<(String, u64)>,
        receipts: HashMap<String, ScreenAction>,
        receipt_order: VecDeque<String>,
    }

    struct Shared {
        observer: Arc<dyn LeaseObserver>,
        admission: Mutex<Admission>,
        cleanup_changed: Condvar,
    }

    impl Shared {
        fn acquire(self: &Arc<Self>, notice: &LeaseNotice) -> Result<(Instant, u64), String> {
            let now = Instant::now();
            let now_ms = unix_ms()?;
            let remaining_ms = notice
                .expires_at_unix_ms
                .checked_sub(now_ms)
                .filter(|value| *value > 0 && *value <= MAX_LEASE.as_millis() as u64)
                .ok_or("Screen-control lease expiry is invalid")?;
            if Uuid::parse_str(&notice.lease_id).is_err() {
                return Err("Screen-control lease identity is invalid".into());
            }
            let deadline = now + Duration::from_millis(remaining_ms);
            let generation = {
                let mut admission = self
                    .admission
                    .lock()
                    .map_err(|_| "Screen-control admission is unavailable")?;
                if !admission.accepting || admission.poisoned || admission.lease.is_some() {
                    return Err("Screen control is not admitting another lease".into());
                }
                admission.generation = admission
                    .generation
                    .checked_add(1)
                    .ok_or("Screen-control lease generation is exhausted")?;
                let generation = admission.generation;
                admission.lease = Some(Lease {
                    id: notice.lease_id.clone(),
                    generation,
                    deadline,
                    ready: false,
                    actions: 0,
                });
                generation
            };

            let weak_shared = Arc::downgrade(self);
            let lease_id = notice.lease_id.clone();
            if std::thread::Builder::new()
                .name("lastcorp-screen-lease-expiry".into())
                .spawn(move || {
                    if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                        std::thread::sleep(remaining);
                    }
                    if let Some(shared) = weak_shared.upgrade() {
                        let _ = shared.revoke_generation(&lease_id, generation);
                    }
                })
                .is_err()
            {
                self.revoke_generation(&notice.lease_id, generation)?;
                return Err("Cannot start the screen-control lease revoker".into());
            }

            let mut presentation = notice.clone();
            presentation.generation = generation;
            if let Err(error) = self.observer.show(&presentation) {
                return Err(match error {
                    LeasePresentationError::Failed(error) => {
                        let clear = self.revoke_generation(&notice.lease_id, generation);
                        match clear {
                            Ok(()) => error,
                            Err(clear) => format!("{error}; {clear}"),
                        }
                    }
                    LeasePresentationError::Uncertain(error) => {
                        self.record_presentation_uncertainty(&notice.lease_id, generation);
                        error
                    }
                });
            }

            let expired = {
                let mut admission = self
                    .admission
                    .lock()
                    .map_err(|_| "Screen-control admission is unavailable")?;
                let permitted = admission.accepting && !admission.poisoned;
                match admission.lease.as_mut() {
                    Some(lease)
                        if lease.id == notice.lease_id
                            && lease.generation == generation
                            && permitted
                            && Instant::now() < lease.deadline =>
                    {
                        lease.ready = true;
                        false
                    }
                    _ => true,
                }
            };
            if expired {
                self.revoke_generation(&notice.lease_id, generation)?;
                return Err("Screen-control lease ended before its visible acknowledgement".into());
            }
            Ok((deadline, generation))
        }

        fn action(
            &self,
            lease_id: &str,
            generation: u64,
            receipt: &str,
            action: &ScreenAction,
        ) -> Result<(), String> {
            if Uuid::parse_str(receipt).is_err() {
                return Err("Screen-control action receipt is invalid".into());
            }
            let failure = {
                let mut admission = self
                    .admission
                    .lock()
                    .map_err(|_| "Screen-control admission is unavailable")?;
                if let Some(recorded) = admission.receipts.get(receipt) {
                    return if recorded == action {
                        Ok(())
                    } else {
                        Err("Screen-control action receipt was reused".into())
                    };
                }
                let permitted = admission.accepting && !admission.poisoned;
                let lease = admission
                    .lease
                    .as_mut()
                    .filter(|lease| {
                        lease.id == lease_id
                            && lease.generation == generation
                            && lease.ready
                            && permitted
                    })
                    .ok_or("Screen-control lease is not active")?;
                if Instant::now() >= lease.deadline {
                    Some("Screen-control lease expired".to_string())
                } else if lease.actions >= 32 {
                    Some("Screen-control lease reached its action bound".to_string())
                } else {
                    match native_action(action) {
                        Ok(()) => {
                            lease.actions += 1;
                            admission.receipts.insert(receipt.into(), action.clone());
                            admission.receipt_order.push_back(receipt.into());
                            if admission.receipt_order.len() > MAX_COMPLETED_RECEIPTS {
                                if let Some(expired) = admission.receipt_order.pop_front() {
                                    admission.receipts.remove(&expired);
                                }
                            }
                            return Ok(());
                        }
                        Err(error) => Some(error),
                    }
                }
            };
            let clear = self.revoke_generation(lease_id, generation);
            Err(match clear {
                Ok(()) => failure.unwrap_or_else(|| "Screen control was revoked".into()),
                Err(clear) => format!(
                    "{}; {clear}",
                    failure.unwrap_or_else(|| "Screen control was revoked".into())
                ),
            })
        }

        fn status(&self, receipt: &str, action: &ScreenAction) -> Result<bool, String> {
            if Uuid::parse_str(receipt).is_err() {
                return Err("Screen-control action receipt is invalid".into());
            }
            let admission = self
                .admission
                .lock()
                .map_err(|_| "Screen-control admission is unavailable")?;
            match admission.receipts.get(receipt) {
                Some(recorded) if recorded == action => Ok(true),
                Some(_) => Err("Screen-control action receipt was reused".into()),
                None => Ok(false),
            }
        }

        fn revoke_generation(&self, lease_id: &str, generation: u64) -> Result<(), String> {
            self.revoke_matching(lease_id, generation)
        }

        fn record_presentation_uncertainty(&self, lease_id: &str, generation: u64) {
            let key = (lease_id.to_owned(), generation);
            let mut admission = self
                .admission
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if admission
                .lease
                .as_ref()
                .is_some_and(|lease| lease.id == lease_id && lease.generation == generation)
            {
                admission.lease = None;
            }
            admission.deferred_clears.remove(&key);
            admission.uncertain_clears.insert(key);
            admission.poisoned = true;
            drop(admission);
            self.cleanup_changed.notify_all();
        }

        fn revoke_matching(&self, lease_id: &str, generation: u64) -> Result<(), String> {
            let should_clear = {
                let mut admission = self
                    .admission
                    .lock()
                    .map_err(|_| "Screen-control admission is unavailable")?;
                if admission
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.id == lease_id && lease.generation == generation)
                {
                    admission.lease = None;
                    // Register the exact obligation before `clear` can enter the main run loop.
                    // A nested outer presentation may finish cleanup immediately after returning
                    // `Deferred`, before this caller resumes on its broker thread.
                    admission
                        .deferred_clears
                        .insert((lease_id.to_owned(), generation));
                    true
                } else {
                    false
                }
            };
            if !should_clear {
                return Ok(());
            }
            self.record_clear_result(
                lease_id,
                generation,
                self.clear_observer(lease_id, generation),
            )
        }

        fn clear_observer(&self, lease_id: &str, generation: u64) -> Result<LeaseClear, String> {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.observer.clear(lease_id, generation)
            })) {
                Ok(result) => result,
                Err(_) => {
                    // Contain a presenter panic before a consuming Controller::stop can unwind
                    // into Controller::drop and re-enter this exact outstanding cleanup. The
                    // durable cleanup owner can then keep retrying without losing the controller.
                    let key = (lease_id.to_owned(), generation);
                    let mut admission = self
                        .admission
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    admission.deferred_clears.insert(key.clone());
                    admission.uncertain_clears.insert(key);
                    admission.poisoned = true;
                    drop(admission);
                    self.cleanup_changed.notify_all();
                    Err("Visible screen-control lease cleanup panicked".into())
                }
            }
        }

        fn record_clear_result(
            &self,
            lease_id: &str,
            generation: u64,
            result: Result<LeaseClear, String>,
        ) -> Result<(), String> {
            let key = (lease_id.to_owned(), generation);
            match result {
                Ok(LeaseClear::Completed) => {
                    let mut admission = self
                        .admission
                        .lock()
                        .map_err(|_| "Screen-control admission is unavailable")?;
                    admission.deferred_clears.remove(&key);
                    admission.uncertain_clears.remove(&key);
                    drop(admission);
                    self.cleanup_changed.notify_all();
                    Ok(())
                }
                Ok(LeaseClear::Deferred) => Ok(()),
                Ok(LeaseClear::Uncertain) => {
                    let mut admission = self
                        .admission
                        .lock()
                        .map_err(|_| "Screen-control admission is unavailable")?;
                    admission.deferred_clears.remove(&key);
                    admission.uncertain_clears.insert(key);
                    admission.poisoned = true;
                    drop(admission);
                    self.cleanup_changed.notify_all();
                    Err("Visible screen-control lease cleanup is permanently uncertain".into())
                }
                Err(error) => {
                    if let Ok(mut admission) = self.admission.lock() {
                        admission.deferred_clears.insert(key.clone());
                        admission.uncertain_clears.insert(key);
                        admission.poisoned = true;
                    }
                    self.cleanup_changed.notify_all();
                    Err(format!(
                        "Visible screen-control lease could not be cleared: {error}"
                    ))
                }
            }
        }

        fn lose(
            &self,
            lease_id: &str,
            generation: u64,
            reason: LeaseLossReason,
        ) -> Result<(), String> {
            let should_clear = {
                let mut admission = self
                    .admission
                    .lock()
                    .map_err(|_| "Screen-control admission is unavailable")?;
                if reason == LeaseLossReason::CleanupCompleted {
                    if admission
                        .deferred_clears
                        .remove(&(lease_id.to_owned(), generation))
                    {
                        admission
                            .uncertain_clears
                            .remove(&(lease_id.to_owned(), generation));
                        drop(admission);
                        self.cleanup_changed.notify_all();
                        return Ok(());
                    }
                    return Err(
                        "Screen-control presenter completed an unknown deferred clear".into(),
                    );
                }
                if admission
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.id == lease_id && lease.generation == generation)
                {
                    admission.lease = None;
                    admission
                        .deferred_clears
                        .insert((lease_id.to_owned(), generation));
                    if reason == LeaseLossReason::CleanupUncertain {
                        admission.poisoned = true;
                        admission
                            .uncertain_clears
                            .insert((lease_id.to_owned(), generation));
                    }
                    true
                } else if reason == LeaseLossReason::CleanupUncertain
                    && admission
                        .deferred_clears
                        .contains(&(lease_id.to_owned(), generation))
                {
                    // A clear accepted during a nested run-loop turn can finish after the broker
                    // removed the lease. Retain and retry only that exact obligation after the
                    // outer owner has released the presenter state; a reused ID or unrelated
                    // generation cannot poison or clear it.
                    admission.poisoned = true;
                    admission
                        .uncertain_clears
                        .insert((lease_id.to_owned(), generation));
                    drop(admission);
                    self.cleanup_changed.notify_all();
                    true
                } else {
                    return Err("Screen-control presenter reported an inactive lease".into());
                }
            };
            if !should_clear {
                return Ok(());
            }
            self.record_clear_result(
                lease_id,
                generation,
                self.clear_observer(lease_id, generation),
            )
            .map_err(|error| {
                format!("Lost screen-control presentation could not be cleared: {error}")
            })
        }

        fn stop(&self) {
            let lease = {
                let mut admission = self
                    .admission
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                admission.accepting = false;
                admission.lease.take().map(|lease| {
                    let key = (lease.id, lease.generation);
                    admission.deferred_clears.insert(key.clone());
                    key
                })
            };
            if let Some((lease_id, generation)) = lease {
                let _ = self.record_clear_result(
                    &lease_id,
                    generation,
                    self.clear_observer(&lease_id, generation),
                );
            }

            loop {
                let retry = {
                    let admission = self
                        .admission
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if admission.deferred_clears.is_empty() {
                        break;
                    }
                    // Do not release the controller, listener, or loss callback while an exact
                    // cleanup is pending. The short wait lets a nested main-loop owner complete;
                    // uncertain cleanup is then retried without spinning.
                    let (admission, _) = self
                        .cleanup_changed
                        .wait_timeout(admission, Duration::from_millis(10))
                        .unwrap_or_else(|error| error.into_inner());
                    if admission.deferred_clears.is_empty() {
                        break;
                    }
                    admission
                        .uncertain_clears
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                };
                for (lease_id, generation) in retry {
                    let _ = self.record_clear_result(
                        &lease_id,
                        generation,
                        self.clear_observer(&lease_id, generation),
                    );
                }
            }
        }

        fn deadline(&self, lease_id: &str, generation: u64) -> Option<Instant> {
            self.admission.lock().ok().and_then(|admission| {
                let permitted = admission.accepting && !admission.poisoned;
                admission
                    .lease
                    .as_ref()
                    .filter(|lease| {
                        lease.id == lease_id
                            && lease.generation == generation
                            && lease.ready
                            && permitted
                    })
                    .map(|lease| lease.deadline)
            })
        }
    }

    struct ConnectionLease {
        shared: Arc<Shared>,
        key: Option<(String, u64)>,
    }

    impl Drop for ConnectionLease {
        fn drop(&mut self) {
            if let Some((id, generation)) = self.key.take() {
                let _ = self.shared.revoke_generation(&id, generation);
            }
        }
    }

    pub struct Controller {
        shutdown: Arc<AtomicBool>,
        socket: PathBuf,
        shared: Arc<Shared>,
        thread: Option<JoinHandle<()>>,
    }

    impl Controller {
        pub fn stop(mut self) {
            self.shutdown();
        }

        fn shutdown(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            self.shared.stop();
            let _ = UnixStream::connect(&self.socket);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for Controller {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    pub fn begin(
        observer: impl FnOnce() -> Result<Arc<dyn LeaseObserver>, String>,
    ) -> Result<Option<Controller>, String> {
        if !signed_process_matches(std::process::id() as libc::pid_t, DESKTOP_REQUIREMENT)? {
            return Ok(None);
        }
        request_screen_control_access()?;
        let observer = observer()?;
        let data = app_data()?;
        let state_path = data.join("screen-control.json");
        let socket_dir =
            PathBuf::from("/tmp").join(format!("lastcorp-screen-{}", Uuid::new_v4().simple()));
        let auth = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&socket_dir)
            .map_err(|_| "Cannot create private screen-control socket directory")?;
        let cleanup = Cleanup {
            state: state_path.clone(),
            socket_dir: socket_dir.clone(),
            auth: auth.clone(),
        };
        let socket = socket_dir.join("broker.sock");
        let listener =
            UnixListener::bind(&socket).map_err(|_| "Cannot bind private screen-control socket")?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| "Cannot protect private screen-control socket")?;
        let state = EndpointState {
            protocol: PROTOCOL,
            pid: std::process::id(),
            socket: socket.to_string_lossy().into_owned(),
            auth: auth.clone(),
        };
        write_private(
            &state_path,
            &serde_json::to_vec(&state).map_err(|_| "Cannot encode screen-control state")?,
        )?;
        let shared = Arc::new(Shared {
            observer,
            admission: Mutex::new(Admission {
                accepting: true,
                poisoned: false,
                generation: 0,
                lease: None,
                deferred_clears: HashSet::new(),
                uncertain_clears: HashSet::new(),
                receipts: HashMap::new(),
                receipt_order: VecDeque::new(),
            }),
            cleanup_changed: Condvar::new(),
        });
        let weak_shared = Arc::downgrade(&shared);
        let loss: LeaseLoss = Arc::new(move |lease_id, generation, reason| {
            weak_shared
                .upgrade()
                .ok_or_else(|| "Screen-control broker has stopped".to_string())?
                .lose(lease_id, generation, reason)
        });
        if let Err(error) = shared.observer.on_loss(loss) {
            return Err(format!(
                "Cannot register screen-control presentation loss: {error}"
            ));
        }
        let shutdown = Arc::new(AtomicBool::new(false));
        let run_shared = shared.clone();
        let run_shutdown = shutdown.clone();
        let run_auth = auth.clone();
        let thread = std::thread::Builder::new()
            .name("lastcorp-screen-control".into())
            .spawn(move || {
                let _cleanup = cleanup;
                while !run_shutdown.load(Ordering::SeqCst) {
                    let Ok((stream, _)) = listener.accept() else {
                        break;
                    };
                    if run_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = connection(stream, &run_auth, run_shared.clone(), &run_shutdown);
                }
                run_shared.stop();
            })
            .map_err(|_| "Cannot start screen-control endpoint")?;
        Ok(Some(Controller {
            shutdown,
            socket,
            shared,
            thread: Some(thread),
        }))
    }

    struct Cleanup {
        state: PathBuf,
        socket_dir: PathBuf,
        auth: String,
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            if read_state(&self.state).is_ok_and(|state| state.auth == self.auth) {
                let _ = std::fs::remove_file(&self.state);
            }
            let _ = std::fs::remove_file(self.socket_dir.join("broker.sock"));
            let _ = std::fs::remove_dir(&self.socket_dir);
        }
    }

    fn connection(
        mut stream: UnixStream,
        auth: &str,
        shared: Arc<Shared>,
        shutdown: &AtomicBool,
    ) -> Result<(), String> {
        owner_peer(&stream)?;
        let pid = peer_pid(&stream)?;
        signed_process(pid, PROVIDER_REQUIREMENT)?;
        let mut lease = ConnectionLease { shared, key: None };
        loop {
            let lease_deadline = match lease.key.as_ref() {
                Some((id, generation)) => Some(
                    lease
                        .shared
                        .deadline(id, *generation)
                        .ok_or("Screen-control lease is no longer admitted")?,
                ),
                None => None,
            };
            let frame_deadline = lease_deadline
                .map(|deadline| deadline.min(Instant::now() + IDLE_READ))
                .unwrap_or_else(|| Instant::now() + IDLE_READ);
            let request = read_frame::<Request>(&mut stream, frame_deadline, shutdown)?;
            // Cancellation or expiry observed here prevents dispatch.
            // Once dispatched, a lost reply leaves its outcome uncertain.
            io_timeout(frame_deadline, shutdown)?;
            if let Some((id, generation)) = lease.key.as_ref() {
                let deadline = lease
                    .shared
                    .deadline(id, *generation)
                    .ok_or("Screen-control lease is no longer admitted")?;
                if Instant::now() >= deadline {
                    let _ = lease.shared.revoke_generation(id, *generation);
                    return Err("Screen-control lease expired".into());
                }
            }
            if !constant_time_equal(request.auth().as_bytes(), auth.as_bytes()) {
                return Err("Screen-control authentication was lost".into());
            }
            let mut reply_receipt = String::new();
            let mut reply_status = String::new();
            let mut reply_lease_deadline = lease_deadline;
            let result = match request {
                Request::Acquire {
                    lease_id,
                    expires_at_unix_ms,
                    ..
                } if lease.key.is_none() => {
                    let notice = LeaseNotice {
                        lease_id: lease_id.clone(),
                        expires_at_unix_ms,
                        generation: 0,
                    };
                    lease.shared.acquire(&notice).map(|(deadline, generation)| {
                        reply_lease_deadline = Some(deadline);
                        lease.key = Some((lease_id, generation));
                    })
                }
                Request::Action {
                    lease_id,
                    receipt,
                    action,
                    ..
                } if lease.key.as_ref().map(|(id, _)| id.as_str()) == Some(lease_id.as_str()) => {
                    let generation = lease.key.as_ref().expect("lease was just matched").1;
                    reply_receipt = receipt.clone();
                    lease
                        .shared
                        .action(&lease_id, generation, &receipt, &action)
                        .map(|()| reply_status = "completed".into())
                }
                Request::Status {
                    receipt, action, ..
                } if lease.key.is_none() => {
                    reply_receipt = receipt.clone();
                    lease.shared.status(&receipt, &action).map(|completed| {
                        reply_status = if completed { "completed" } else { "absent" }.into();
                    })
                }
                Request::Release { lease_id, .. }
                    if lease.key.as_ref().map(|(id, _)| id.as_str()) == Some(lease_id.as_str()) =>
                {
                    let (_, generation) = lease.key.take().expect("lease was just matched");
                    lease.shared.revoke_generation(&lease_id, generation)
                }
                _ => Err("Screen-control request does not match its connection lease".into()),
            };
            let reply_deadline = reply_lease_deadline
                .map(|deadline| deadline.min(Instant::now() + REPLY_WRITE))
                .unwrap_or_else(|| Instant::now() + REPLY_WRITE);
            match result {
                Ok(()) => write_frame(
                    &mut stream,
                    &Reply {
                        ok: true,
                        error: String::new(),
                        receipt: reply_receipt,
                        status: reply_status,
                    },
                    reply_deadline,
                    shutdown,
                )?,
                Err(error) => {
                    let _ = write_frame(
                        &mut stream,
                        &Reply {
                            ok: false,
                            error: error.clone(),
                            receipt: reply_receipt,
                            status: reply_status,
                        },
                        reply_deadline,
                        shutdown,
                    );
                    return Err(error);
                }
            }
            if lease.key.is_none() {
                return Ok(());
            }
        }
    }

    fn unix_ms() -> Result<u64, String> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "Cannot establish screen-control lease time")?
            .as_millis()
            .try_into()
            .map_err(|_| "Cannot establish screen-control lease time".into())
    }

    fn app_data() -> Result<PathBuf, String> {
        let value = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let root = if let Some(root) = value("LASTDB_APPS_ROOT") {
            root
        } else if let Some(root) = value("XDG_DATA_HOME") {
            root.join("lastdb-apps")
        } else {
            value("HOME")
                .ok_or("This Mac reports no home folder")?
                .join(".local/share/lastdb-apps")
        };
        let data = root.join("lastcorp/data");
        std::fs::create_dir_all(&data)
            .map_err(|_| "Cannot create LastCorp screen-control state directory")?;
        let metadata = std::fs::symlink_metadata(&data)
            .map_err(|_| "Cannot inspect LastCorp screen-control state directory")?;
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err("LastCorp screen-control state directory ownership is invalid".into());
        }
        data.canonicalize()
            .map_err(|_| "Cannot resolve LastCorp screen-control state directory".into())
    }

    fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() || bytes.len() > WIRE_LIMIT {
            return Err("Screen-control state exceeds its bound".into());
        }
        let temporary = path.with_extension(format!("{}.tmp", Uuid::new_v4().simple()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)
            .map_err(|_| "Cannot create private screen-control state")?;
        let result = file
            .write_all(bytes)
            .and_then(|_| file.sync_all())
            .and_then(|_| std::fs::rename(&temporary, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.map_err(|_| "Cannot save private screen-control state".into())
    }

    fn read_state(path: &Path) -> Result<EndpointState, String> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|_| "Screen-control state is unavailable")?;
        let metadata = file
            .metadata()
            .map_err(|_| "Cannot inspect screen-control state")?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.len() == 0
            || metadata.len() > WIRE_LIMIT as u64
        {
            return Err("Screen-control state is not private".into());
        }
        serde_json::from_reader(file).map_err(|_| "Screen-control state is invalid".into())
    }

    // Polling lets shutdown interrupt stalled socket I/O. This does not bound
    // signature verification, native actions, presentation, or lease cleanup.
    fn io_timeout(deadline: Instant, shutdown: &AtomicBool) -> Result<Duration, String> {
        if shutdown.load(Ordering::SeqCst) {
            return Err("Screen-control broker is stopping".into());
        }
        deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .map(|remaining| remaining.min(IO_POLL))
            .ok_or_else(|| "Screen-control I/O deadline expired".into())
    }

    fn read_bytes(
        stream: &mut UnixStream,
        mut bytes: &mut [u8],
        deadline: Instant,
        shutdown: &AtomicBool,
    ) -> Result<(), String> {
        while !bytes.is_empty() {
            stream
                .set_read_timeout(Some(io_timeout(deadline, shutdown)?))
                .map_err(|_| "Cannot bound screen-control read")?;
            match stream.read(bytes) {
                Ok(0) => return Err("Screen-control connection ended".into()),
                Ok(count) => bytes = &mut bytes[count..],
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                Err(_) => return Err("Screen-control connection ended".into()),
            }
        }
        Ok(())
    }

    fn read_frame<T: for<'de> Deserialize<'de>>(
        stream: &mut UnixStream,
        deadline: Instant,
        shutdown: &AtomicBool,
    ) -> Result<T, String> {
        let mut length = [0u8; 4];
        read_bytes(stream, &mut length, deadline, shutdown)?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > WIRE_LIMIT {
            return Err("Screen-control request exceeds its bound".into());
        }
        let mut bytes = vec![0; length];
        read_bytes(stream, &mut bytes, deadline, shutdown)?;
        serde_json::from_slice(&bytes).map_err(|_| "Screen-control request is invalid".into())
    }

    fn write_bytes(
        stream: &mut UnixStream,
        mut bytes: &[u8],
        deadline: Instant,
        shutdown: &AtomicBool,
    ) -> Result<(), String> {
        while !bytes.is_empty() {
            stream
                .set_write_timeout(Some(io_timeout(deadline, shutdown)?))
                .map_err(|_| "Cannot bound screen-control write")?;
            match stream.write(bytes) {
                Ok(0) => return Err("Screen-control connection ended".into()),
                Ok(count) => bytes = &bytes[count..],
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                Err(_) => return Err("Screen-control connection ended".into()),
            }
        }
        Ok(())
    }

    fn write_frame<T: Serialize>(
        stream: &mut UnixStream,
        value: &T,
        deadline: Instant,
        shutdown: &AtomicBool,
    ) -> Result<(), String> {
        let bytes = serde_json::to_vec(value).map_err(|_| "Cannot encode screen-control reply")?;
        if bytes.is_empty() || bytes.len() > WIRE_LIMIT {
            return Err("Screen-control reply exceeds its bound".into());
        }
        write_bytes(
            stream,
            &(bytes.len() as u32).to_be_bytes(),
            deadline,
            shutdown,
        )?;
        write_bytes(stream, &bytes, deadline, shutdown)
    }

    fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
        if left.len() != right.len() {
            return false;
        }
        left.iter()
            .zip(right)
            .fold(0u8, |difference, (a, b)| difference | (a ^ b))
            == 0
    }

    fn owner_peer(stream: &UnixStream) -> Result<(), String> {
        let mut uid = 0 as libc::uid_t;
        let mut gid = 0 as libc::gid_t;
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0
            || uid != unsafe { libc::geteuid() }
        {
            return Err("Screen-control peer is not the owner".into());
        }
        Ok(())
    }

    fn peer_pid(stream: &UnixStream) -> Result<libc::pid_t, String> {
        let mut pid = 0 as libc::pid_t;
        let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut length,
            )
        };
        if result != 0 || length as usize != std::mem::size_of::<libc::pid_t>() || pid <= 0 {
            return Err("Cannot identify screen-control peer process".into());
        }
        Ok(pid)
    }

    fn signed_process(pid: libc::pid_t, requirement: &str) -> Result<(), String> {
        if signed_process_matches(pid, requirement)? {
            Ok(())
        } else {
            Err("Screen control refused an unsigned or unexpected process identity".into())
        }
    }

    pub(super) fn signed_process_matches(
        pid: libc::pid_t,
        requirement: &str,
    ) -> Result<bool, String> {
        type Cf = *const c_void;
        type MutableCf = *mut c_void;
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFStringCreateWithCString(
                allocator: Cf,
                text: *const libc::c_char,
                encoding: u32,
            ) -> Cf;
            fn CFNumberCreate(allocator: Cf, number_type: i32, value: *const c_void) -> Cf;
            fn CFDictionaryCreate(
                allocator: Cf,
                keys: *const Cf,
                values: *const Cf,
                count: libc::c_long,
                key_callbacks: Cf,
                value_callbacks: Cf,
            ) -> Cf;
            fn CFRelease(value: Cf);
        }
        #[link(name = "Security", kind = "framework")]
        unsafe extern "C" {
            static kSecGuestAttributePid: Cf;
            fn SecCodeCopyGuestWithAttributes(
                host: Cf,
                attributes: Cf,
                flags: u32,
                guest: *mut MutableCf,
            ) -> i32;
            fn SecRequirementCreateWithString(
                text: Cf,
                flags: u32,
                requirement: *mut MutableCf,
            ) -> i32;
            fn SecCodeCheckValidity(code: Cf, flags: u32, requirement: Cf) -> i32;
        }

        let requirement = CString::new(requirement).map_err(|_| "Invalid code requirement")?;
        const UTF8: u32 = 0x0800_0100;
        const SINT32: i32 = 3;
        unsafe {
            let number = CFNumberCreate(
                std::ptr::null(),
                SINT32,
                (&pid as *const libc::pid_t).cast(),
            );
            let text = CFStringCreateWithCString(std::ptr::null(), requirement.as_ptr(), UTF8);
            if number.is_null() || text.is_null() {
                if !number.is_null() {
                    CFRelease(number);
                }
                if !text.is_null() {
                    CFRelease(text);
                }
                return Err("Cannot construct screen-control identity requirement".into());
            }
            let key = kSecGuestAttributePid;
            let attributes = CFDictionaryCreate(
                std::ptr::null(),
                &key,
                &number,
                1,
                std::ptr::null(),
                std::ptr::null(),
            );
            let mut code: MutableCf = std::ptr::null_mut();
            let mut rule: MutableCf = std::ptr::null_mut();
            if attributes.is_null() {
                CFRelease(number);
                CFRelease(text);
                return Err("Cannot construct screen-control identity attributes".into());
            }
            let copy_status =
                SecCodeCopyGuestWithAttributes(std::ptr::null(), attributes, 0, &mut code);
            let requirement_status = SecRequirementCreateWithString(text, 0, &mut rule);
            let validity_status = if copy_status == 0 && requirement_status == 0 {
                Some(SecCodeCheckValidity(
                    code.cast_const(),
                    0,
                    rule.cast_const(),
                ))
            } else {
                None
            };
            if !attributes.is_null() {
                CFRelease(attributes);
            }
            if !code.is_null() {
                CFRelease(code.cast_const());
            }
            if !rule.is_null() {
                CFRelease(rule.cast_const());
            }
            CFRelease(number);
            CFRelease(text);
            if copy_status != 0 {
                Err("Cannot inspect screen-control process identity".into())
            } else if requirement_status != 0 {
                Err("Cannot construct screen-control identity requirement".into())
            } else {
                // An unsigned/ad-hoc process, or a signed process with a different identity,
                // leaves the rest of the desktop usable but does not get screen control. Other
                // Security.framework failures remain startup failures for a matching build.
                const REQUIREMENT_FAILED: i32 = -67050;
                const UNSIGNED: i32 = -67062;
                match validity_status {
                    Some(0) => Ok(true),
                    Some(REQUIREMENT_FAILED) | Some(UNSIGNED) => Ok(false),
                    _ => Err("Cannot validate screen-control process identity".into()),
                }
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Point {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Size {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Rect {
        origin: Point,
        size: Size,
    }

    type Cf = *const c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: Cf;
        fn CFDictionaryCreate(
            allocator: Cf,
            keys: *const Cf,
            values: *const Cf,
            count: libc::c_long,
            key_callbacks: Cf,
            value_callbacks: Cf,
        ) -> Cf;
        fn CFRelease(value: Cf);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: Cf;
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: Cf) -> bool;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightPostEventAccess() -> bool;
        fn CGRequestPostEventAccess() -> bool;
        fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
        fn CGDisplayBounds(display: u32) -> Rect;
        fn CGEventCreateMouseEvent(source: Cf, kind: u32, point: Point, button: u32) -> Cf;
        fn CGEventCreateKeyboardEvent(source: Cf, key_code: u16, key_down: bool) -> Cf;
        fn CGEventCreateScrollWheelEvent2(
            source: Cf,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> Cf;
        fn CGEventSetFlags(event: Cf, flags: u64);
        fn CGEventPost(location: u32, event: Cf);
    }

    fn request_screen_control_access() -> Result<(), String> {
        unsafe {
            let key = kAXTrustedCheckOptionPrompt;
            let value = kCFBooleanTrue;
            let options = CFDictionaryCreate(
                std::ptr::null(),
                &key,
                &value,
                1,
                std::ptr::null(),
                std::ptr::null(),
            );
            if options.is_null() {
                return Err("Cannot request LastCorp Accessibility access".into());
            }
            let _ = AXIsProcessTrustedWithOptions(options);
            CFRelease(options);
        }
        let _ = unsafe { CGRequestPostEventAccess() };
        Ok(())
    }

    fn native_action(action: &ScreenAction) -> Result<(), String> {
        if !unsafe { AXIsProcessTrusted() } || !unsafe { CGPreflightPostEventAccess() } {
            return Err("LastCorp does not have current Accessibility trust".into());
        }
        match *action {
            ScreenAction::MovePointer { x, y } => {
                let point = checked_point(x, y)?;
                let event = unsafe { CGEventCreateMouseEvent(std::ptr::null(), 5, point, 0) };
                post(&[event])
            }
            ScreenAction::LeftClick { x, y } => {
                let point = checked_point(x, y)?;
                let down = unsafe { CGEventCreateMouseEvent(std::ptr::null(), 1, point, 0) };
                let up = unsafe { CGEventCreateMouseEvent(std::ptr::null(), 2, point, 0) };
                post(&[down, up])
            }
            ScreenAction::KeyPress {
                key_code,
                modifiers,
            } if key_code <= 127 && modifiers & !0x0f == 0 => {
                let down = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), key_code, true) };
                let up = unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), key_code, false) };
                let flags = modifier_flags(modifiers);
                if !down.is_null() {
                    unsafe { CGEventSetFlags(down, flags) };
                }
                if !up.is_null() {
                    unsafe { CGEventSetFlags(up, flags) };
                }
                post(&[down, up])
            }
            ScreenAction::Scroll { delta_y } if (1..=10).contains(&delta_y.abs()) => {
                let event = unsafe {
                    CGEventCreateScrollWheelEvent2(std::ptr::null(), 1, 1, delta_y, 0, 0)
                };
                post(&[event])
            }
            _ => Err("Screen-control action is outside its fixed bounds".into()),
        }
    }

    fn modifier_flags(bits: u8) -> u64 {
        (if bits & 1 != 0 { 0x0002_0000 } else { 0 })
            | (if bits & 2 != 0 { 0x0004_0000 } else { 0 })
            | (if bits & 4 != 0 { 0x0008_0000 } else { 0 })
            | (if bits & 8 != 0 { 0x0010_0000 } else { 0 })
    }

    fn checked_point(x: i32, y: i32) -> Result<Point, String> {
        if !(-32_768..=32_768).contains(&x) || !(-32_768..=32_768).contains(&y) {
            return Err("Screen-control coordinate is outside its fixed bound".into());
        }
        let mut displays = [0u32; 32];
        let mut count = 0u32;
        if unsafe {
            CGGetActiveDisplayList(displays.len() as u32, displays.as_mut_ptr(), &mut count)
        } != 0
            || count == 0
            || count as usize > displays.len()
        {
            return Err("Cannot establish the active display bounds".into());
        }
        let point = Point {
            x: x as f64,
            y: y as f64,
        };
        let inside = displays[..count as usize].iter().any(|display| {
            let bounds = unsafe { CGDisplayBounds(*display) };
            point.x >= bounds.origin.x
                && point.y >= bounds.origin.y
                && point.x < bounds.origin.x + bounds.size.width
                && point.y < bounds.origin.y + bounds.size.height
        });
        if inside {
            Ok(point)
        } else {
            Err("Screen-control coordinate is outside every active display".into())
        }
    }

    fn post(events: &[Cf]) -> Result<(), String> {
        if events.iter().any(|event| event.is_null()) {
            for event in events.iter().copied().filter(|event| !event.is_null()) {
                unsafe { CFRelease(event) };
            }
            return Err("Cannot create a bounded screen-control event".into());
        }
        for event in events {
            unsafe {
                CGEventPost(0, *event);
                CFRelease(*event);
            }
        }
        Ok(())
    }
}
