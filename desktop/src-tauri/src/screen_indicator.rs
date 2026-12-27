//! The native, non-interactive acknowledgement that Screen Control is active.
//!
//! The broker is the sole authority for admission and lease lifetime. This module only presents
//! that state: `show` does not acknowledge until WindowServer reports every halo on screen, and
//! `clear` does not acknowledge until every halo is synchronously ordered out. No page, provider
//! turn, terminal activity, or captured screen content participates in this signal.

use std::sync::Arc;

use tauri::AppHandle;

use crate::screen_control::{
    LeaseClear, LeaseLoss, LeaseLossReason, LeaseNotice, LeaseObserver, LeasePresentationError,
};

/// Construct the broker's screen-use presenter.
pub fn observer(app: &AppHandle) -> Result<Arc<dyn LeaseObserver>, String> {
    platform::observer(app)
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    pub(super) fn observer(_app: &AppHandle) -> Result<Arc<dyn LeaseObserver>, String> {
        Err("the screen-use indicator requires macOS".to_owned())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::collections::HashSet;
    use std::ffi::{c_char, c_void};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock, TryLockError, Weak};
    use std::time::{Duration, Instant};

    use super::*;

    const MESSAGE: &[u8] = b"LastCorp is using your screen\0";
    const REFRESH_IVAR: &[u8] = b"_lastCorpContext\0";
    const SCREEN_PARAMETERS_CHANGED: &[u8] =
        b"NSApplicationDidChangeScreenParametersNotification\0";
    const ACTIVE_SPACE_CHANGED: &[u8] = b"NSWorkspaceActiveSpaceDidChangeNotification\0";

    // NSWindowCollectionBehaviorCanJoinAllSpaces | Stationary | IgnoresCycle |
    // FullScreenAuxiliary. The panel remains present without becoming part of the owner's work.
    const COLLECTION_BEHAVIOR: usize = (1 << 0) | (1 << 4) | (1 << 6) | (1 << 8);
    const NONACTIVATING_PANEL_MASK: usize = 1 << 7;
    const BACKING_STORE_BUFFERED: usize = 2;
    const ANIMATION_BEHAVIOR_NONE: isize = 2;
    const SCREEN_SAVER_WINDOW_LEVEL_KEY: i32 = 13;

    // kCGWindowListOptionOnScreenOnly | ExcludeDesktopElements.
    const WINDOW_LIST_OPTIONS: u32 = (1 << 0) | (1 << 4);
    const COMPOSITOR_ACKNOWLEDGEMENT_TIMEOUT: Duration = Duration::from_millis(250);
    const COMPOSITOR_POLL_INTERVAL: Duration = Duration::from_millis(10);

    #[repr(C)]
    struct Object {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct Class {
        _private: [u8; 0],
    }

    type Id = *mut Object;
    type Sel = *const c_void;
    type Imp = unsafe extern "C" fn();

    #[derive(Clone, Copy, Debug, PartialEq)]
    #[repr(C)]
    struct Point {
        x: f64,
        y: f64,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    #[repr(C)]
    struct Size {
        width: f64,
        height: f64,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    #[repr(C)]
    struct Rect {
        origin: Point,
        size: Size,
    }

    impl Rect {
        fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
            Self {
                origin: Point { x, y },
                size: Size { width, height },
            }
        }
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGWindowLevelForKey(key: i32) -> i32;
        fn CGWindowListCreate(option: u32, relative_to_window: u32) -> *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "kCFRunLoopDefaultMode"]
        static CF_RUN_LOOP_DEFAULT_MODE: *const c_void;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        fn CFRelease(value: *const c_void);
        fn CFRunLoopRunInMode(
            mode: *const c_void,
            seconds: f64,
            return_after_source_handled: u8,
        ) -> i32;
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut Class;
        fn objc_allocateClassPair(
            superclass: *const Class,
            name: *const c_char,
            extra_bytes: usize,
        ) -> *mut Class;
        fn objc_registerClassPair(class: *mut Class);
        fn class_addIvar(
            class: *mut Class,
            name: *const c_char,
            size: usize,
            alignment: u8,
            types: *const c_char,
        ) -> bool;
        fn class_addMethod(
            class: *mut Class,
            name: Sel,
            implementation: Imp,
            types: *const c_char,
        ) -> bool;
        fn object_setInstanceVariable(
            object: Id,
            name: *const c_char,
            value: *mut c_void,
        ) -> *mut c_void;
        fn object_getInstanceVariable(
            object: Id,
            name: *const c_char,
            value: *mut *mut c_void,
        ) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
    }

    struct ScreenIndicator {
        app: AppHandle,
        state: Arc<Mutex<State>>,
        presenting: Arc<Mutex<Option<PendingPresentation>>>,
        cancellation: Arc<Mutex<CancellationState>>,
    }

    #[derive(Default)]
    struct State {
        active: Option<Active>,
        loss_handler: Option<LeaseLoss>,
    }

    struct Active {
        lease_id: String,
        generation: u64,
        panels: Vec<Panel>,
        refresh: Option<RefreshRegistration>,
        loss_notified: bool,
    }

    struct PendingPresentation {
        lease_id: String,
        generation: u64,
        cancelled: bool,
    }

    #[derive(Clone, Eq, Hash, PartialEq)]
    struct LeaseKey {
        lease_id: String,
        generation: u64,
    }

    #[derive(Default)]
    struct CancellationState {
        owners: HashSet<LeaseKey>,
        requested: HashSet<LeaseKey>,
    }

    struct PresentationGuard {
        presenting: Arc<Mutex<Option<PendingPresentation>>>,
        cancellation: Arc<Mutex<CancellationState>>,
        key: LeaseKey,
    }

    struct CleanupOwnerGuard {
        cancellation: Arc<Mutex<CancellationState>>,
        key: LeaseKey,
    }

    #[derive(Clone, Copy)]
    struct Panel {
        object: usize,
        frame: Rect,
    }

    #[derive(PartialEq)]
    struct TopologySnapshot {
        frames: Vec<Rect>,
        space_revision: u64,
    }

    struct RefreshRegistration {
        observer: usize,
        default_center: usize,
        workspace_center: usize,
        context: usize,
        space_revision: Arc<AtomicU64>,
    }

    struct RefreshContext {
        state: Weak<Mutex<State>>,
        space_revision: Arc<AtomicU64>,
        cancellation: Arc<Mutex<CancellationState>>,
    }

    struct PresentationFailure {
        error: String,
        retained_panels: Vec<Panel>,
        cleanup_uncertain: bool,
    }

    struct PanelCleanupFailure {
        error: String,
        retained_panels: Vec<Panel>,
    }

    enum RefreshOutcome {
        Ready,
        Cancelled,
        Lost(LeaseLossReason),
    }

    pub(super) fn observer(app: &AppHandle) -> Result<Arc<dyn LeaseObserver>, String> {
        // Fail at construction if the process cannot reach AppKit. Acquisition must never discover
        // an unavailable presenter only after it has started to admit actions.
        run_on_main(app, || unsafe {
            required_class(b"NSPanel\0")?;
            required_class(b"NSScreen\0")?;
            required_class(b"NSTextField\0")?;
            refresh_observer_class()?;
            Ok(())
        })
        .map_err(MainThreadFailure::into_message)?;

        Ok(Arc::new(ScreenIndicator {
            app: app.clone(),
            state: Arc::new(Mutex::new(State::default())),
            presenting: Arc::new(Mutex::new(None)),
            cancellation: Arc::new(Mutex::new(CancellationState::default())),
        }))
    }

    impl LeaseObserver for ScreenIndicator {
        fn on_loss(&self, handler: LeaseLoss) -> Result<(), String> {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "screen-use indicator state is poisoned".to_owned())?;
            if state.loss_handler.is_some() {
                return Err(
                    "the screen-use indicator loss handler is already registered".to_owned(),
                );
            }
            if state.active.is_some() {
                return Err(
                    "the screen-use indicator loss handler must be registered before use"
                        .to_owned(),
                );
            }
            state.loss_handler = Some(handler);
            Ok(())
        }

        fn show(&self, lease: &LeaseNotice) -> Result<(), LeasePresentationError> {
            let lease_id = lease.lease_id.clone();
            let generation = lease.generation;
            // Expiry and every other loss path are broker-owned. Mirroring a timer here could hide
            // the acknowledgement while the broker still has admission disabled but is clearing.
            let _ = lease.expires_at_unix_ms;
            let state = Arc::clone(&self.state);
            let presenting = Arc::clone(&self.presenting);
            let cancellation = Arc::clone(&self.cancellation);
            let weak_state = Arc::downgrade(&state);
            run_on_main(&self.app, move || unsafe {
                let presentation = PresentationGuard::begin(
                    presenting,
                    cancellation,
                    lease_id.clone(),
                    generation,
                )?;
                let loss = 'prepare: {
                    let mut state = lock_state_for_main(&state)?;
                    let handler = state.loss_handler.clone().ok_or_else(|| {
                        "the screen-use indicator loss handler is not registered".to_owned()
                    })?;
                    if let Some(active) = state.active.as_ref() {
                        if active.lease_id != lease_id || active.generation != generation {
                            return Err(
                                "another screen-control lease is already presented".to_owned()
                            );
                        }
                        if active.loss_notified {
                            return Err(
                                "the screen-use indicator has reported lease loss".to_owned()
                            );
                        }
                        confirm_panels_visible(&active.panels)?;
                        return Ok(());
                    }

                    let refresh = match register_refresh_observer(
                        weak_state,
                        Arc::clone(&presentation.cancellation),
                    ) {
                        Ok(refresh) => refresh,
                        Err(error) => return Err(error),
                    };
                    let deadline = Instant::now() + COMPOSITOR_ACKNOWLEDGEMENT_TIMEOUT;
                    let panels = loop {
                        let topology = match topology_snapshot(&refresh) {
                            Ok(topology) if !topology.frames.is_empty() => topology,
                            Ok(_) => {
                                unregister_refresh_observer(refresh);
                                return Err("no display is available for the screen-use indicator"
                                    .to_owned());
                            }
                            Err(error) => {
                                unregister_refresh_observer(refresh);
                                return Err(error);
                            }
                        };
                        let panels = match make_visible_panels(&topology.frames, deadline) {
                            Ok(panels) => panels,
                            Err(failure) if !failure.cleanup_uncertain => {
                                unregister_refresh_observer(refresh);
                                if presentation.cancelled() {
                                    return cleanup_completed_error(
                                        &handler,
                                        &lease_id,
                                        generation,
                                        failure.error,
                                    );
                                }
                                return Err(failure.error);
                            }
                            Err(failure) => {
                                state.active = Some(Active {
                                    lease_id: lease_id.clone(),
                                    generation,
                                    panels: failure.retained_panels,
                                    refresh: Some(refresh),
                                    loss_notified: true,
                                });
                                break 'prepare Some((
                                    handler,
                                    lease_id.clone(),
                                    generation,
                                    failure.error,
                                ));
                            }
                        };
                        // The compositor wait advances the main run loop. A broker clear can
                        // therefore re-enter above, fail to acquire `state`, and leave this
                        // operation responsible for ordering out the panels before it returns.
                        if presentation.cancelled() {
                            let error = "screen-use indicator presentation was cancelled before compositor acknowledgement";
                            match remove_panels(panels) {
                                Ok(()) => {
                                    unregister_refresh_observer(refresh);
                                    return cleanup_completed_error(
                                        &handler,
                                        &lease_id,
                                        generation,
                                        error.to_owned(),
                                    );
                                }
                                Err(cleanup) => {
                                    state.active = Some(Active {
                                        lease_id: lease_id.clone(),
                                        generation,
                                        panels: cleanup.retained_panels,
                                        refresh: Some(refresh),
                                        loss_notified: true,
                                    });
                                    break 'prepare Some((
                                        handler,
                                        lease_id.clone(),
                                        generation,
                                        format!("{error}; {}", cleanup.error),
                                    ));
                                }
                            }
                        }
                        let final_topology = topology_snapshot(&refresh);
                        if final_topology.as_ref().is_ok_and(|final_topology| {
                            final_topology == &topology
                                && panels_match_topology(&panels, final_topology)
                        }) && !presentation.cancelled()
                        {
                            break panels;
                        }
                        match remove_panels(panels) {
                            Ok(()) if presentation.cancelled() => {
                                unregister_refresh_observer(refresh);
                                return cleanup_completed_error(
                                    &handler,
                                    &lease_id,
                                    generation,
                                    "screen-use indicator presentation was cancelled during topology acknowledgement".to_owned(),
                                );
                            }
                            Ok(()) if Instant::now() < deadline => continue,
                            Ok(()) => {
                                unregister_refresh_observer(refresh);
                                return Err(
                                    "display or space topology did not stabilize before the compositor acknowledgement deadline"
                                        .to_owned(),
                                );
                            }
                            Err(cleanup) => {
                                state.active = Some(Active {
                                    lease_id: lease_id.clone(),
                                    generation,
                                    panels: cleanup.retained_panels,
                                    refresh: Some(refresh),
                                    loss_notified: true,
                                });
                                break 'prepare Some((
                                    handler,
                                    lease_id.clone(),
                                    generation,
                                    format!(
                                        "display or space topology changed during compositor acknowledgement; {}",
                                        cleanup.error
                                    ),
                                ));
                            }
                        }
                    };
                    state.active = Some(Active {
                        lease_id,
                        generation,
                        panels,
                        refresh: Some(refresh),
                        loss_notified: false,
                    });
                    None
                };
                match loss {
                    Some((handler, lease_id, generation, error)) => {
                        let loss =
                            handler(&lease_id, generation, LeaseLossReason::CleanupUncertain);
                        Err(match loss {
                            Ok(()) => error,
                            Err(loss) => format!("{error}; {loss}"),
                        })
                    }
                    None => Ok(()),
                }
            })
            .map_err(|error| match error {
                MainThreadFailure::Panicked => LeasePresentationError::Uncertain(
                    "the screen-use indicator AppKit presentation panicked".to_owned(),
                ),
                error => LeasePresentationError::Failed(error.into_message()),
            })
        }

        fn clear(&self, lease_id: &str, generation: u64) -> Result<LeaseClear, String> {
            let lease_id = lease_id.to_owned();
            let state = Arc::clone(&self.state);
            let presenting = Arc::clone(&self.presenting);
            let cancellation = Arc::clone(&self.cancellation);
            match run_on_main(&self.app, move || unsafe {
                let outer_owns_cleanup =
                    request_presentation_cancel(&presenting, &cancellation, &lease_id, generation)?;
                let mut state = match state.try_lock() {
                    Ok(state) => state,
                    Err(TryLockError::WouldBlock) if outer_owns_cleanup => {
                        return Ok(LeaseClear::Deferred)
                    }
                    Err(TryLockError::WouldBlock) => return Ok(LeaseClear::Completed),
                    Err(TryLockError::Poisoned(_)) => {
                        return Err("screen-use indicator state is poisoned".to_owned())
                    }
                };
                let Some(active) = state.active.as_ref() else {
                    return Ok(LeaseClear::Completed);
                };
                if active.lease_id != lease_id || active.generation != generation {
                    return Ok(LeaseClear::Completed);
                }
                let mut active = state.active.take().expect("active lease was just checked");
                if let Some(refresh) = active.refresh.take() {
                    unregister_refresh_observer(refresh);
                }
                match remove_panels(active.panels) {
                    Ok(()) => Ok(LeaseClear::Completed),
                    Err(cleanup) => {
                        active.panels = cleanup.retained_panels;
                        active.loss_notified = true;
                        state.active = Some(active);
                        Err(cleanup.error)
                    }
                }
            }) {
                Ok(result) => Ok(result),
                Err(MainThreadFailure::Panicked) => Ok(LeaseClear::Uncertain),
                Err(error) => Err(error.into_message()),
            }
        }
    }

    enum MainThreadFailure {
        Dispatch(String),
        AcknowledgementLost,
        Operation(String),
        Panicked,
    }

    impl MainThreadFailure {
        fn into_message(self) -> String {
            match self {
                Self::Dispatch(error) => {
                    format!("could not dispatch the screen-use indicator: {error}")
                }
                Self::AcknowledgementLost => {
                    "the screen-use indicator main-thread acknowledgement was lost".to_owned()
                }
                Self::Operation(error) => error,
                Self::Panicked => "the screen-use indicator AppKit operation panicked".to_owned(),
            }
        }
    }

    fn run_on_main<T, F>(app: &AppHandle, operation: F) -> Result<T, MainThreadFailure>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, String> + Send + 'static,
    {
        let invoke = |operation: F| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation))
                .map_err(|_| MainThreadFailure::Panicked)?
                .map_err(MainThreadFailure::Operation)
        };
        if unsafe { is_main_thread() } {
            return invoke(operation);
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        app.run_on_main_thread(move || {
            let _ = sender.send(invoke(operation));
        })
        .map_err(|error| MainThreadFailure::Dispatch(error.to_string()))?;
        receiver
            .recv()
            .map_err(|_| MainThreadFailure::AcknowledgementLost)?
    }

    unsafe fn is_main_thread() -> bool {
        let thread = msg_id0(class(b"NSThread\0"), b"currentThread\0");
        msg_bool0(thread, b"isMainThread\0")
    }

    fn lock_state_for_main(state: &Mutex<State>) -> Result<MutexGuard<'_, State>, String> {
        state.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => {
                "the screen-use indicator state is busy during a run-loop turn".to_owned()
            }
            TryLockError::Poisoned(_) => "screen-use indicator state is poisoned".to_owned(),
        })
    }

    impl PresentationGuard {
        fn begin(
            presenting: Arc<Mutex<Option<PendingPresentation>>>,
            cancellation: Arc<Mutex<CancellationState>>,
            lease_id: String,
            generation: u64,
        ) -> Result<Self, String> {
            let mut pending = presenting
                .lock()
                .map_err(|_| "screen-use indicator presentation state is poisoned".to_owned())?;
            if pending.is_some() {
                return Err("another screen-use indicator presentation is pending".to_owned());
            }
            let key = LeaseKey {
                lease_id: lease_id.clone(),
                generation,
            };
            cancellation
                .lock()
                .map_err(|_| "screen-use indicator cancellation state is poisoned".to_owned())?
                .owners
                .insert(key.clone());
            *pending = Some(PendingPresentation {
                lease_id,
                generation,
                cancelled: false,
            });
            drop(pending);
            Ok(Self {
                presenting,
                cancellation,
                key,
            })
        }

        fn cancelled(&self) -> bool {
            if cancellation_matches(&self.cancellation, &self.key.lease_id, self.key.generation) {
                return true;
            }
            match self.presenting.lock() {
                Ok(pending) => pending.as_ref().is_some_and(|pending| {
                    pending.lease_id == self.key.lease_id
                        && pending.generation == self.key.generation
                        && pending.cancelled
                }),
                Err(_) => true,
            }
        }
    }

    impl Drop for PresentationGuard {
        fn drop(&mut self) {
            let mut pending = self
                .presenting
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if pending.as_ref().is_some_and(|pending| {
                pending.lease_id == self.key.lease_id && pending.generation == self.key.generation
            }) {
                *pending = None;
            }
            let mut cancellation = self
                .cancellation
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            cancellation.owners.remove(&self.key);
            cancellation.requested.remove(&self.key);
        }
    }

    impl CleanupOwnerGuard {
        fn begin(
            cancellation: Arc<Mutex<CancellationState>>,
            lease_id: String,
            generation: u64,
        ) -> Result<Self, String> {
            let key = LeaseKey {
                lease_id,
                generation,
            };
            cancellation
                .lock()
                .map_err(|_| "screen-use indicator cancellation state is poisoned".to_owned())?
                .owners
                .insert(key.clone());
            Ok(Self { cancellation, key })
        }
    }

    impl Drop for CleanupOwnerGuard {
        fn drop(&mut self) {
            let mut cancellation = self
                .cancellation
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            cancellation.owners.remove(&self.key);
            cancellation.requested.remove(&self.key);
        }
    }

    fn request_presentation_cancel(
        presenting: &Mutex<Option<PendingPresentation>>,
        cancellation: &Mutex<CancellationState>,
        lease_id: &str,
        generation: u64,
    ) -> Result<bool, String> {
        // `clear` can run inside the compositor wait's nested main-loop turn while `state` is
        // already borrowed by a refresh. Record the exact generation independently so the outer
        // operation must observe the clear even when its immediate state lock fails.
        let mut pending = presenting
            .lock()
            .map_err(|_| "screen-use indicator presentation state is poisoned".to_owned())?;
        if let Some(pending) = pending.as_mut() {
            if pending.lease_id == lease_id && pending.generation == generation {
                pending.cancelled = true;
            }
        }
        drop(pending);
        let key = LeaseKey {
            lease_id: lease_id.to_owned(),
            generation,
        };
        let mut cancellation = cancellation
            .lock()
            .map_err(|_| "screen-use indicator cancellation state is poisoned".to_owned())?;
        if !cancellation.owners.contains(&key) {
            return Ok(false);
        }
        cancellation.requested.insert(key);
        Ok(true)
    }

    fn cancellation_matches(
        cancellation: &Mutex<CancellationState>,
        lease_id: &str,
        generation: u64,
    ) -> bool {
        let key = LeaseKey {
            lease_id: lease_id.to_owned(),
            generation,
        };
        cancellation
            .lock()
            .map_or(true, |cancellation| cancellation.requested.contains(&key))
    }

    fn cleanup_completed_error(
        handler: &LeaseLoss,
        lease_id: &str,
        generation: u64,
        error: String,
    ) -> Result<(), String> {
        let completion = handler(lease_id, generation, LeaseLossReason::CleanupCompleted);
        Err(match completion {
            Ok(()) => error,
            Err(completion) => format!("{error}; {completion}"),
        })
    }

    unsafe fn screen_frames() -> Result<Vec<Rect>, String> {
        let screens = msg_id0(required_class(b"NSScreen\0")?, b"screens\0");
        if screens.is_null() {
            return Err("AppKit did not return the current displays".to_owned());
        }
        let count = msg_usize0(screens, b"count\0");
        let mut frames = Vec::with_capacity(count);
        for index in 0..count {
            let screen = msg_id_usize(screens, b"objectAtIndex:\0", index);
            if screen.is_null() {
                return Err("AppKit returned an invalid display".to_owned());
            }
            frames.push(msg_rect0(screen, b"frame\0"));
        }
        Ok(frames)
    }

    unsafe fn topology_snapshot(refresh: &RefreshRegistration) -> Result<TopologySnapshot, String> {
        // NSScreen is the authoritative display snapshot. AppKit does not expose an active-space
        // identifier, so the observer's monotonic revision is the space component. Reading it on
        // both sides makes a notification delivered during the snapshot fail closed as uncertain.
        let before = refresh.space_revision.load(Ordering::Acquire);
        let frames = screen_frames()?;
        let after = refresh.space_revision.load(Ordering::Acquire);
        if before != after {
            return Err("display or space topology changed while it was being read".to_owned());
        }
        Ok(TopologySnapshot {
            frames,
            space_revision: after,
        })
    }

    fn panels_match_topology(panels: &[Panel], topology: &TopologySnapshot) -> bool {
        panels
            .iter()
            .map(|panel| panel.frame)
            .eq(topology.frames.iter().copied())
    }

    unsafe fn make_visible_panels(
        frames: &[Rect],
        deadline: Instant,
    ) -> Result<Vec<Panel>, PresentationFailure> {
        let mut panels = Vec::with_capacity(frames.len());
        for frame in frames {
            match make_panel(*frame) {
                Ok(panel) => panels.push(panel),
                Err(mut failure) => {
                    if let Err(mut cleanup) = remove_panels(panels) {
                        failure.error = format!("{}; {}", failure.error, cleanup.error);
                        failure.retained_panels.append(&mut cleanup.retained_panels);
                        failure.cleanup_uncertain = true;
                    }
                    return Err(failure);
                }
            }
        }
        if let Err(error) = await_panels_visible(&panels, deadline) {
            return Err(cleanup_after_presentation_failure(error, panels));
        }
        Ok(panels)
    }

    unsafe fn make_panel(frame: Rect) -> Result<Panel, PresentationFailure> {
        let panel_class = required_class(b"NSPanel\0").map_err(|error| PresentationFailure {
            error,
            retained_panels: Vec::new(),
            cleanup_uncertain: false,
        })?;
        let panel = msg_id0(panel_class, b"alloc\0");
        let panel = msg_id_rect_usize_usize_bool(
            panel,
            b"initWithContentRect:styleMask:backing:defer:\0",
            frame,
            NONACTIVATING_PANEL_MASK,
            BACKING_STORE_BUFFERED,
            false,
        );
        if panel.is_null() {
            return Err(PresentationFailure {
                error: "AppKit could not create a screen-use panel".to_owned(),
                retained_panels: Vec::new(),
                cleanup_uncertain: false,
            });
        }

        // Retain ownership across every fallible configuration and cleanup operation.
        msg_void_bool(panel, b"setReleasedWhenClosed:\0", false);
        let owned = Panel {
            object: panel as usize,
            frame,
        };
        let result = configure_panel(panel, frame);
        if let Err(error) = result {
            return Err(cleanup_after_presentation_failure(error, vec![owned]));
        }
        Ok(owned)
    }

    unsafe fn cleanup_after_presentation_failure(
        error: String,
        panels: Vec<Panel>,
    ) -> PresentationFailure {
        match remove_panels(panels) {
            Ok(()) => PresentationFailure {
                error,
                retained_panels: Vec::new(),
                cleanup_uncertain: false,
            },
            Err(cleanup) => PresentationFailure {
                error: format!("{error}; {}", cleanup.error),
                retained_panels: cleanup.retained_panels,
                cleanup_uncertain: true,
            },
        }
    }

    unsafe fn configure_panel(panel: Id, frame: Rect) -> Result<(), String> {
        let clear = msg_id0(required_class(b"NSColor\0")?, b"clearColor\0");
        msg_void_bool(panel, b"setOpaque:\0", false);
        msg_void_id(panel, b"setBackgroundColor:\0", clear);
        msg_void_bool(panel, b"setHasShadow:\0", false);
        msg_void_bool(panel, b"setIgnoresMouseEvents:\0", true);
        msg_void_bool(panel, b"setHidesOnDeactivate:\0", false);
        msg_void_bool(panel, b"setCanHide:\0", false);
        msg_void_bool(panel, b"setExcludedFromWindowsMenu:\0", true);
        msg_void_bool(panel, b"setFloatingPanel:\0", true);
        msg_void_bool(panel, b"setBecomesKeyOnlyIfNeeded:\0", false);
        msg_void_isize(panel, b"setAnimationBehavior:\0", ANIMATION_BEHAVIOR_NONE);
        msg_void_usize(panel, b"setCollectionBehavior:\0", COLLECTION_BEHAVIOR);
        msg_void_isize(
            panel,
            b"setLevel:\0",
            CGWindowLevelForKey(SCREEN_SAVER_WINDOW_LEVEL_KEY) as isize,
        );

        let local = Rect::new(0.0, 0.0, frame.size.width, frame.size.height);
        let root = msg_id0(required_class(b"NSView\0")?, b"alloc\0");
        let root = msg_id_rect(root, b"initWithFrame:\0", local);
        if root.is_null() {
            return Err("AppKit could not create the screen-use panel content".to_owned());
        }
        // Give the panel ownership immediately so every later error is cleaned up by closing it.
        msg_void_id(panel, b"setContentView:\0", root);
        msg_void0(root, b"release\0");
        msg_void_bool(root, b"setAccessibilityElement:\0", false);

        let black = msg_id0(required_class(b"NSColor\0")?, b"blackColor\0");
        let yellow = msg_id4_f64(
            required_class(b"NSColor\0")?,
            b"colorWithSRGBRed:green:blue:alpha:\0",
            1.0,
            0.82,
            0.0,
            1.0,
        );
        add_border(root, local.size, 8.0, 0.0, black)?;
        add_border(root, local.size, 4.0, 4.0, yellow)?;
        add_label(root, local.size, yellow, black)?;

        msg_void0(panel, b"displayIfNeeded\0");
        msg_void0(panel, b"orderFrontRegardless\0");
        msg_void0(panel, b"displayIfNeeded\0");
        Ok(())
    }

    unsafe fn add_border(
        root: Id,
        size: Size,
        thickness: f64,
        inset: f64,
        color: Id,
    ) -> Result<(), String> {
        let width = (size.width - inset * 2.0).max(0.0);
        let height = (size.height - inset * 2.0).max(0.0);
        let strips = [
            Rect::new(inset, inset, width, thickness.min(height)),
            Rect::new(
                inset,
                (size.height - inset - thickness).max(inset),
                width,
                thickness.min(height),
            ),
            Rect::new(inset, inset, thickness.min(width), height),
            Rect::new(
                (size.width - inset - thickness).max(inset),
                inset,
                thickness.min(width),
                height,
            ),
        ];
        for strip in strips {
            add_colored_view(root, strip, color)?;
        }
        Ok(())
    }

    unsafe fn add_colored_view(root: Id, frame: Rect, color: Id) -> Result<(), String> {
        let view = msg_id0(required_class(b"NSView\0")?, b"alloc\0");
        let view = msg_id_rect(view, b"initWithFrame:\0", frame);
        if view.is_null() {
            return Err("AppKit could not create the screen-use halo".to_owned());
        }
        msg_void_bool(view, b"setWantsLayer:\0", true);
        let layer = msg_id0(view, b"layer\0");
        if layer.is_null() {
            msg_void0(view, b"release\0");
            return Err("AppKit could not create the screen-use halo layer".to_owned());
        }
        let cg_color = msg_id0(color, b"CGColor\0");
        msg_void_id(layer, b"setBackgroundColor:\0", cg_color);
        msg_void_id(root, b"addSubview:\0", view);
        msg_void0(view, b"release\0");
        Ok(())
    }

    unsafe fn add_label(
        root: Id,
        size: Size,
        background: Id,
        foreground: Id,
    ) -> Result<(), String> {
        let text = ns_string(MESSAGE)?;
        let label = msg_id_id(
            required_class(b"NSTextField\0")?,
            b"labelWithString:\0",
            text,
        );
        if label.is_null() {
            return Err("AppKit could not create the screen-use label".to_owned());
        }
        let label_width = 270.0_f64.min((size.width - 24.0).max(0.0));
        let label_height = 32.0_f64.min((size.height - 16.0).max(0.0));
        let label_frame = Rect::new(
            ((size.width - label_width) / 2.0).max(0.0),
            (size.height - label_height - 8.0).max(0.0),
            label_width,
            label_height,
        );
        msg_void_rect(label, b"setFrame:\0", label_frame);
        msg_void_bool(label, b"setDrawsBackground:\0", true);
        msg_void_id(label, b"setBackgroundColor:\0", background);
        msg_void_id(label, b"setTextColor:\0", foreground);
        msg_void_bool(label, b"setBezeled:\0", false);
        msg_void_bool(label, b"setEditable:\0", false);
        msg_void_bool(label, b"setSelectable:\0", false);
        msg_void_isize(label, b"setAlignment:\0", 1); // NSTextAlignmentCenter
        let font = msg_id_f64(
            required_class(b"NSFont\0")?,
            b"boldSystemFontOfSize:\0",
            16.0,
        );
        msg_void_id(label, b"setFont:\0", font);

        // The label is exposed as static text, but neither it nor its panel can become key or
        // first responder. Assistive technology can announce the use without moving focus.
        let role = ns_string(b"AXStaticText\0")?;
        msg_void_bool(label, b"setAccessibilityElement:\0", true);
        msg_void_id(label, b"setAccessibilityRole:\0", role);
        msg_void_id(label, b"setAccessibilityLabel:\0", text);
        msg_void_id(label, b"setAccessibilityValue:\0", text);
        msg_void_id(root, b"addSubview:\0", label);
        Ok(())
    }

    unsafe fn confirm_panels_visible(panels: &[Panel]) -> Result<(), String> {
        let windows = visible_panel_windows(panels)?;
        match window_server_missing_panel(&windows)? {
            None => Ok(()),
            Some(index) => Err(format!(
                "WindowServer has not composited screen-use halo panel {index}"
            )),
        }
    }

    unsafe fn visible_panel_windows(panels: &[Panel]) -> Result<Vec<(usize, u32)>, String> {
        if panels.is_empty() {
            return Err("no display is available for the screen-use indicator".to_owned());
        }
        let mut windows = Vec::with_capacity(panels.len());
        for (index, panel) in panels.iter().enumerate() {
            let object = panel.object as Id;
            msg_void0(object, b"displayIfNeeded\0");
            if !msg_bool0(object, b"isVisible\0") {
                return Err(format!(
                    "screen-use halo panel {index} is not AppKit-visible"
                ));
            }
            let number = msg_isize0(object, b"windowNumber\0");
            if number <= 0 || number > u32::MAX as isize {
                return Err(format!(
                    "screen-use halo panel {index} has an invalid window ID"
                ));
            }
            windows.push((index, number as u32));
        }
        Ok(windows)
    }

    unsafe fn await_panels_visible(panels: &[Panel], deadline: Instant) -> Result<(), String> {
        loop {
            let windows = visible_panel_windows(panels)?;
            match window_server_missing_panel(&windows)? {
                None => return Ok(()),
                Some(index) if Instant::now() >= deadline => {
                    return Err(format!(
                        "WindowServer did not composite screen-use halo panel {index} before the compositor acknowledgement deadline"
                    ));
                }
                Some(_) => {
                    let interval = deadline
                        .saturating_duration_since(Instant::now())
                        .min(COMPOSITOR_POLL_INTERVAL);
                    CFRunLoopRunInMode(CF_RUN_LOOP_DEFAULT_MODE, interval.as_secs_f64(), 0);
                }
            }
        }
    }

    unsafe fn window_server_missing_panel(
        windows: &[(usize, u32)],
    ) -> Result<Option<usize>, String> {
        let list = CGWindowListCreate(WINDOW_LIST_OPTIONS, 0);
        if list.is_null() {
            return Err("WindowServer did not return the on-screen window list".to_owned());
        }
        let count = CFArrayGetCount(list);
        let missing = windows.iter().find_map(|(panel_index, window)| {
            let present = (0..count)
                .any(|index| CFArrayGetValueAtIndex(list, index) as usize == *window as usize);
            (!present).then_some(*panel_index)
        });
        CFRelease(list);
        Ok(missing)
    }

    unsafe fn window_server_reports_on_screen(window: u32) -> Option<bool> {
        match window_server_missing_panel(&[(0, window)]) {
            Ok(None) => Some(true),
            Ok(Some(_)) => Some(false),
            Err(_) => None,
        }
    }

    unsafe fn remove_panels(panels: Vec<Panel>) -> Result<(), PanelCleanupFailure> {
        let mut retained_panels = Vec::new();
        for panel in panels {
            let object = panel.object as Id;
            let number = msg_isize0(object, b"windowNumber\0");
            msg_void_id(object, b"orderOut:\0", std::ptr::null_mut());
            msg_void0(object, b"close\0");
            if msg_bool0(object, b"isVisible\0")
                || (number > 0 && window_server_reports_on_screen(number as u32) != Some(false))
            {
                retained_panels.push(panel);
            } else {
                msg_void0(object, b"release\0");
            }
        }
        if retained_panels.is_empty() {
            Ok(())
        } else {
            Err(PanelCleanupFailure {
                error: "WindowServer did not remove a screen-use halo".to_owned(),
                retained_panels,
            })
        }
    }

    unsafe fn register_refresh_observer(
        state: Weak<Mutex<State>>,
        cancellation: Arc<Mutex<CancellationState>>,
    ) -> Result<RefreshRegistration, String> {
        let observer_class = refresh_observer_class()?;
        let default_center = msg_id0(
            required_class(b"NSNotificationCenter\0")?,
            b"defaultCenter\0",
        );
        let workspace = msg_id0(required_class(b"NSWorkspace\0")?, b"sharedWorkspace\0");
        let workspace_center = msg_id0(workspace, b"notificationCenter\0");
        if default_center.is_null() || workspace_center.is_null() {
            return Err("AppKit did not provide display-change notifications".to_owned());
        }
        let screen_name = ns_string(SCREEN_PARAMETERS_CHANGED)?;
        let space_name = ns_string(ACTIVE_SPACE_CHANGED)?;

        let observer = msg_id0(observer_class, b"alloc\0");
        let observer = msg_id0(observer, b"init\0");
        if observer.is_null() {
            return Err("AppKit could not create the display-change observer".to_owned());
        }
        let space_revision = Arc::new(AtomicU64::new(0));
        let context = Box::into_raw(Box::new(RefreshContext {
            state,
            space_revision: Arc::clone(&space_revision),
            cancellation,
        }));
        object_setInstanceVariable(
            observer,
            REFRESH_IVAR.as_ptr().cast(),
            context.cast::<c_void>(),
        );

        let selector = selector(b"refresh:\0");
        msg_void_id_id_id_id(
            default_center,
            b"addObserver:selector:name:object:\0",
            observer,
            selector as Id,
            screen_name,
            std::ptr::null_mut(),
        );
        msg_void_id_id_id_id(
            workspace_center,
            b"addObserver:selector:name:object:\0",
            observer,
            selector as Id,
            space_name,
            std::ptr::null_mut(),
        );
        Ok(RefreshRegistration {
            observer: observer as usize,
            default_center: default_center as usize,
            workspace_center: workspace_center as usize,
            context: context as usize,
            space_revision,
        })
    }

    unsafe fn unregister_refresh_observer(refresh: RefreshRegistration) {
        let observer = refresh.observer as Id;
        msg_void_id(refresh.default_center as Id, b"removeObserver:\0", observer);
        msg_void_id(
            refresh.workspace_center as Id,
            b"removeObserver:\0",
            observer,
        );
        object_setInstanceVariable(observer, REFRESH_IVAR.as_ptr().cast(), std::ptr::null_mut());
        drop(Box::from_raw(refresh.context as *mut RefreshContext));
        msg_void0(observer, b"release\0");
    }

    unsafe extern "C" fn refresh_callback(observer: Id, _command: Sel, _notification: Id) {
        let mut context = std::ptr::null_mut();
        object_getInstanceVariable(observer, REFRESH_IVAR.as_ptr().cast(), &mut context);
        let Some(context) = (context as *const RefreshContext).as_ref() else {
            return;
        };
        // This must happen before taking `state`: a nested run-loop turn can re-enter while the
        // current preparation or replacement owns that lock. The owner compares this revision and
        // a fresh NSScreen snapshot after compositor acknowledgement before admitting the panels.
        context.space_revision.fetch_add(1, Ordering::Release);
        let Some(state) = context.state.upgrade() else {
            return;
        };
        let loss = {
            let Ok(mut state) = lock_state_for_main(&state) else {
                return;
            };
            let handler = state.loss_handler.clone();
            let Some(active) = state.active.as_ref() else {
                return;
            };
            if active.loss_notified {
                return;
            }

            let lease_id = active.lease_id.clone();
            let generation = active.generation;
            let cleanup_owner = match CleanupOwnerGuard::begin(
                Arc::clone(&context.cancellation),
                lease_id.clone(),
                generation,
            ) {
                Ok(owner) => owner,
                Err(_) => {
                    let active = state
                        .active
                        .as_mut()
                        .expect("active presentation was just checked");
                    active.loss_notified = true;
                    drop(state);
                    if let Some(handler) = handler {
                        let _ = handler(&lease_id, generation, LeaseLossReason::PresentationLost);
                    }
                    return;
                }
            };

            let refresh_outcome = (|| {
                let active = state
                    .active
                    .as_mut()
                    .expect("active presentation was just checked");
                let deadline = Instant::now() + COMPOSITOR_ACKNOWLEDGEMENT_TIMEOUT;
                loop {
                    // The marker is checked around every nested wait and immediately before a
                    // candidate can replace the active panels. A stale generation never matches.
                    if cancellation_matches(&context.cancellation, &lease_id, generation) {
                        return RefreshOutcome::Cancelled;
                    }
                    let refresh = active
                        .refresh
                        .as_ref()
                        .expect("active presentation retains its refresh observer");
                    let topology = match topology_snapshot(refresh) {
                        Ok(topology) => topology,
                        Err(_) => return RefreshOutcome::Lost(LeaseLossReason::PresentationLost),
                    };
                    if topology.frames.is_empty() {
                        return RefreshOutcome::Lost(LeaseLossReason::PresentationLost);
                    }

                    if panels_match_topology(&active.panels, &topology) {
                        for panel in &active.panels {
                            let object = panel.object as Id;
                            msg_void0(object, b"orderFrontRegardless\0");
                            msg_void0(object, b"displayIfNeeded\0");
                        }
                        if await_panels_visible(&active.panels, deadline).is_err() {
                            return if cancellation_matches(
                                &context.cancellation,
                                &lease_id,
                                generation,
                            ) {
                                RefreshOutcome::Cancelled
                            } else {
                                RefreshOutcome::Lost(LeaseLossReason::PresentationLost)
                            };
                        }
                        if cancellation_matches(&context.cancellation, &lease_id, generation) {
                            return RefreshOutcome::Cancelled;
                        }
                        let final_topology = match topology_snapshot(refresh) {
                            Ok(topology) => topology,
                            Err(_) => {
                                return RefreshOutcome::Lost(LeaseLossReason::PresentationLost)
                            }
                        };
                        if final_topology == topology
                            && panels_match_topology(&active.panels, &final_topology)
                        {
                            return if cancellation_matches(
                                &context.cancellation,
                                &lease_id,
                                generation,
                            ) {
                                RefreshOutcome::Cancelled
                            } else {
                                RefreshOutcome::Ready
                            };
                        }
                        if Instant::now() < deadline {
                            continue;
                        }
                        return RefreshOutcome::Lost(LeaseLossReason::PresentationLost);
                    }

                    // Construct and confirm the replacement before disturbing the current panels.
                    let replacement = match make_visible_panels(&topology.frames, deadline) {
                        Ok(replacement) => replacement,
                        Err(mut failure) => {
                            if cancellation_matches(&context.cancellation, &lease_id, generation) {
                                active.panels.append(&mut failure.retained_panels);
                                return RefreshOutcome::Cancelled;
                            }
                            let reason = if failure.cleanup_uncertain {
                                active.panels.append(&mut failure.retained_panels);
                                LeaseLossReason::CleanupUncertain
                            } else {
                                LeaseLossReason::PresentationLost
                            };
                            return RefreshOutcome::Lost(reason);
                        }
                    };
                    if cancellation_matches(&context.cancellation, &lease_id, generation) {
                        match remove_panels(replacement) {
                            Ok(()) => return RefreshOutcome::Cancelled,
                            Err(mut cleanup) => {
                                active.panels.append(&mut cleanup.retained_panels);
                                return RefreshOutcome::Lost(LeaseLossReason::CleanupUncertain);
                            }
                        }
                    }
                    let final_topology = topology_snapshot(refresh);
                    if !final_topology.as_ref().is_ok_and(|final_topology| {
                        final_topology == &topology
                            && panels_match_topology(&replacement, final_topology)
                    }) {
                        match remove_panels(replacement) {
                            Ok(()) if Instant::now() < deadline => continue,
                            Ok(()) => {
                                return if cancellation_matches(
                                    &context.cancellation,
                                    &lease_id,
                                    generation,
                                ) {
                                    RefreshOutcome::Cancelled
                                } else {
                                    RefreshOutcome::Lost(LeaseLossReason::PresentationLost)
                                }
                            }
                            Err(mut cleanup) => {
                                active.panels.append(&mut cleanup.retained_panels);
                                return if cancellation_matches(
                                    &context.cancellation,
                                    &lease_id,
                                    generation,
                                ) {
                                    RefreshOutcome::Cancelled
                                } else {
                                    RefreshOutcome::Lost(LeaseLossReason::CleanupUncertain)
                                };
                            }
                        }
                    }
                    if cancellation_matches(&context.cancellation, &lease_id, generation) {
                        match remove_panels(replacement) {
                            Ok(()) => return RefreshOutcome::Cancelled,
                            Err(mut cleanup) => {
                                active.panels.append(&mut cleanup.retained_panels);
                                return RefreshOutcome::Lost(LeaseLossReason::CleanupUncertain);
                            }
                        }
                    }
                    let old = std::mem::replace(&mut active.panels, replacement);
                    let cleanup = remove_panels(old);
                    if cancellation_matches(&context.cancellation, &lease_id, generation) {
                        if let Err(mut cleanup) = cleanup {
                            active.panels.append(&mut cleanup.retained_panels);
                        }
                        return RefreshOutcome::Cancelled;
                    }
                    return match cleanup {
                        Ok(()) => RefreshOutcome::Ready,
                        Err(mut cleanup) => {
                            active.panels.append(&mut cleanup.retained_panels);
                            RefreshOutcome::Lost(LeaseLossReason::CleanupUncertain)
                        }
                    };
                }
            })();

            let outcome = match refresh_outcome {
                RefreshOutcome::Ready => return,
                RefreshOutcome::Cancelled => {
                    let mut active = state
                        .active
                        .take()
                        .expect("cancelled active presentation was just checked");
                    if let Some(refresh) = active.refresh.take() {
                        unregister_refresh_observer(refresh);
                    }
                    match remove_panels(active.panels) {
                        Ok(()) => handler.map(|handler| {
                            (
                                handler,
                                lease_id,
                                generation,
                                LeaseLossReason::CleanupCompleted,
                            )
                        }),
                        Err(cleanup) => {
                            active.panels = cleanup.retained_panels;
                            active.loss_notified = true;
                            state.active = Some(active);
                            handler.map(|handler| {
                                (
                                    handler,
                                    lease_id,
                                    generation,
                                    LeaseLossReason::CleanupUncertain,
                                )
                            })
                        }
                    }
                }
                RefreshOutcome::Lost(reason) => {
                    let active = state
                        .active
                        .as_mut()
                        .expect("lost active presentation was just checked");
                    active.loss_notified = true;
                    handler.map(|handler| (handler, lease_id, generation, reason))
                }
            };
            drop(cleanup_owner);
            outcome
        };

        if let Some((handler, lease_id, generation, reason)) = loss {
            let _ = handler(&lease_id, generation, reason);
        }
    }

    unsafe fn refresh_observer_class() -> Result<Id, String> {
        static OBSERVER_CLASS: OnceLock<usize> = OnceLock::new();
        let class = *OBSERVER_CLASS.get_or_init(|| {
            let name = b"LastCorpScreenIndicatorRefreshObserver\0";
            let existing = class(name);
            if !existing.is_null() {
                return existing as usize;
            }
            let superclass = class(b"NSObject\0");
            if superclass.is_null() {
                return 0;
            }
            let new_class = objc_allocateClassPair(superclass.cast(), name.as_ptr().cast(), 0);
            if new_class.is_null() {
                return 0;
            }
            let alignment = std::mem::align_of::<*mut c_void>().trailing_zeros() as u8;
            if !class_addIvar(
                new_class,
                REFRESH_IVAR.as_ptr().cast(),
                std::mem::size_of::<*mut c_void>(),
                alignment,
                c"^v".as_ptr(),
            ) {
                return 0;
            }
            let implementation: Imp =
                std::mem::transmute::<unsafe extern "C" fn(Id, Sel, Id), Imp>(refresh_callback);
            if !class_addMethod(
                new_class,
                selector(b"refresh:\0"),
                implementation,
                c"v@:@".as_ptr(),
            ) {
                return 0;
            }
            objc_registerClassPair(new_class);
            new_class as usize
        });
        if class == 0 {
            Err("the AppKit display-change observer could not be registered".to_owned())
        } else {
            Ok(class as Id)
        }
    }

    unsafe fn required_class(name: &'static [u8]) -> Result<Id, String> {
        let class = class(name);
        if class.is_null() {
            let readable = std::str::from_utf8(&name[..name.len().saturating_sub(1)])
                .unwrap_or("AppKit class");
            Err(format!("{readable} is unavailable"))
        } else {
            Ok(class)
        }
    }

    unsafe fn class(name: &'static [u8]) -> Id {
        objc_getClass(name.as_ptr().cast()).cast()
    }

    unsafe fn selector(name: &'static [u8]) -> Sel {
        sel_registerName(name.as_ptr().cast())
    }

    unsafe fn ns_string(bytes: &'static [u8]) -> Result<Id, String> {
        let string = msg_id_ptr(
            required_class(b"NSString\0")?,
            b"stringWithUTF8String:\0",
            bytes.as_ptr().cast(),
        );
        if string.is_null() {
            Err("AppKit could not encode the screen-use text".to_owned())
        } else {
            Ok(string)
        }
    }

    macro_rules! message_function {
        ($type:ty) => {
            std::mem::transmute::<*const (), $type>(objc_msgSend as *const ())
        };
    }

    unsafe fn msg_id0(receiver: Id, name: &'static [u8]) -> Id {
        message_function!(unsafe extern "C" fn(Id, Sel) -> Id)(receiver, selector(name))
    }

    unsafe fn msg_bool0(receiver: Id, name: &'static [u8]) -> bool {
        message_function!(unsafe extern "C" fn(Id, Sel) -> bool)(receiver, selector(name))
    }

    unsafe fn msg_isize0(receiver: Id, name: &'static [u8]) -> isize {
        message_function!(unsafe extern "C" fn(Id, Sel) -> isize)(receiver, selector(name))
    }

    unsafe fn msg_usize0(receiver: Id, name: &'static [u8]) -> usize {
        message_function!(unsafe extern "C" fn(Id, Sel) -> usize)(receiver, selector(name))
    }

    unsafe fn msg_id_id(receiver: Id, name: &'static [u8], value: Id) -> Id {
        message_function!(unsafe extern "C" fn(Id, Sel, Id) -> Id)(receiver, selector(name), value)
    }

    unsafe fn msg_id_ptr(receiver: Id, name: &'static [u8], value: *const c_char) -> Id {
        message_function!(unsafe extern "C" fn(Id, Sel, *const c_char) -> Id)(
            receiver,
            selector(name),
            value,
        )
    }

    unsafe fn msg_id_usize(receiver: Id, name: &'static [u8], value: usize) -> Id {
        message_function!(unsafe extern "C" fn(Id, Sel, usize) -> Id)(
            receiver,
            selector(name),
            value,
        )
    }

    unsafe fn msg_id_f64(receiver: Id, name: &'static [u8], value: f64) -> Id {
        message_function!(unsafe extern "C" fn(Id, Sel, f64) -> Id)(receiver, selector(name), value)
    }

    unsafe fn msg_id4_f64(
        receiver: Id,
        name: &'static [u8],
        first: f64,
        second: f64,
        third: f64,
        fourth: f64,
    ) -> Id {
        message_function!(unsafe extern "C" fn(Id, Sel, f64, f64, f64, f64) -> Id)(
            receiver,
            selector(name),
            first,
            second,
            third,
            fourth,
        )
    }

    unsafe fn msg_id_rect(receiver: Id, name: &'static [u8], rect: Rect) -> Id {
        message_function!(unsafe extern "C" fn(Id, Sel, Rect) -> Id)(receiver, selector(name), rect)
    }

    unsafe fn msg_id_rect_usize_usize_bool(
        receiver: Id,
        name: &'static [u8],
        rect: Rect,
        first: usize,
        second: usize,
        third: bool,
    ) -> Id {
        message_function!(unsafe extern "C" fn(Id, Sel, Rect, usize, usize, bool) -> Id)(
            receiver,
            selector(name),
            rect,
            first,
            second,
            third,
        )
    }

    #[cfg(target_arch = "x86_64")]
    unsafe fn msg_rect0(receiver: Id, name: &'static [u8]) -> Rect {
        unsafe extern "C" {
            fn objc_msgSend_stret();
        }
        let mut result = Rect::new(0.0, 0.0, 0.0, 0.0);
        let function = std::mem::transmute::<*const (), unsafe extern "C" fn(*mut Rect, Id, Sel)>(
            objc_msgSend_stret as *const (),
        );
        function(&mut result, receiver, selector(name));
        result
    }

    #[cfg(not(target_arch = "x86_64"))]
    unsafe fn msg_rect0(receiver: Id, name: &'static [u8]) -> Rect {
        message_function!(unsafe extern "C" fn(Id, Sel) -> Rect)(receiver, selector(name))
    }

    unsafe fn msg_void0(receiver: Id, name: &'static [u8]) {
        message_function!(unsafe extern "C" fn(Id, Sel))(receiver, selector(name));
    }

    unsafe fn msg_void_id(receiver: Id, name: &'static [u8], value: Id) {
        message_function!(unsafe extern "C" fn(Id, Sel, Id))(receiver, selector(name), value);
    }

    unsafe fn msg_void_bool(receiver: Id, name: &'static [u8], value: bool) {
        message_function!(unsafe extern "C" fn(Id, Sel, bool))(receiver, selector(name), value);
    }

    unsafe fn msg_void_isize(receiver: Id, name: &'static [u8], value: isize) {
        message_function!(unsafe extern "C" fn(Id, Sel, isize))(receiver, selector(name), value);
    }

    unsafe fn msg_void_usize(receiver: Id, name: &'static [u8], value: usize) {
        message_function!(unsafe extern "C" fn(Id, Sel, usize))(receiver, selector(name), value);
    }

    unsafe fn msg_void_rect(receiver: Id, name: &'static [u8], value: Rect) {
        message_function!(unsafe extern "C" fn(Id, Sel, Rect))(receiver, selector(name), value);
    }

    unsafe fn msg_void_id_id_id_id(
        receiver: Id,
        name: &'static [u8],
        first: Id,
        second: Id,
        third: Id,
        fourth: Id,
    ) {
        message_function!(unsafe extern "C" fn(Id, Sel, Id, Id, Id, Id))(
            receiver,
            selector(name),
            first,
            second,
            third,
            fourth,
        );
    }
}
