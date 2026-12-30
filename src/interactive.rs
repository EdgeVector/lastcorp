//! Keep the owner's HTTP requests and their blocking LastDB reads on independent
//! threads. A launchd job must allow user-initiated work: ProcessType Background
//! would cap every thread, including those serving the window.

use libc::qos_class_t::{self, QOS_CLASS_BACKGROUND, QOS_CLASS_USER_INITIATED};
use std::io;
use std::sync::Once;
use tokio::net::TcpListener;
use tokio::runtime::Builder;

fn request_class(class: qos_class_t) {
    // SAFETY: this only affects the calling pthread. Zero is the normal offset
    // within the requested class. macOS can still apply a process-wide ceiling.
    let code = unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
    if code != 0 {
        static WARN: Once = Once::new();
        WARN.call_once(|| {
            let error = io::Error::from_raw_os_error(code);
            eprintln!("lastcorp: cannot set thread scheduling to {class:?}: {error}");
        });
    }
}

/// The supervised company's existing workers stay in the background even when
/// launchd permits higher priority work for the owner's page.
pub fn background_workers(builder: &mut Builder) {
    builder
        .thread_name("lastcorp-agent")
        .on_thread_start(|| request_class(QOS_CLASS_BACKGROUND));
}

pub async fn serve(listener: TcpListener, page: axum::Router) -> io::Result<()> {
    // Re-register the bound socket on the owner's I/O driver so even accepting a
    // connection does not wait for an agent thread. Keep the same port throughout.
    let socket = listener.into_std()?;
    let owner = Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("lastcorp-owner")
        .on_thread_start(|| request_class(QOS_CLASS_USER_INITIATED))
        .enable_all()
        .build()?;
    let result = owner
        .spawn(async move { axum::serve(TcpListener::from_std(socket)?, page).await })
        .await;
    // This function runs inside the company's runtime, where dropping a second
    // runtime synchronously would block the caller.
    owner.shutdown_background();
    result?
}
