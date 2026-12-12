//! Native process identity: a PID plus its birth marker, so a reused PID is never
//! mistaken for the process that started a provider turn.
use crate::lastdb::LastDbError;
#[cfg(target_os = "linux")]
use std::io::Read;
#[cfg(target_os = "linux")]
use uuid::Uuid;

fn error(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 409,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

#[cfg(target_os = "macos")]
pub(crate) async fn process_marker(pid: u32) -> Result<Option<String>, LastDbError> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the native API receives a correctly sized/aligned output buffer.
    // No field is read unless it reports that the entire structure was written.
    let returned = unsafe {
        *libc::__error() = 0;
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    let os_error = std::io::Error::last_os_error();
    if returned <= 0 && os_error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(None);
    }
    if returned != size {
        return Err(error(
            "coordinator_identity_unknown",
            format!(
                "proc_pidinfo(PROC_PIDTBSDINFO, pid={pid}) returned {returned}/{size} bytes (errno={}): {os_error}",
                os_error.raw_os_error().unwrap_or(0)
            ),
        ));
    }
    // SAFETY: proc_pidinfo reported initialization of all bytes above.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid || info.pbi_start_tvsec == 0 || info.pbi_start_tvusec >= 1_000_000 {
        return Err(error(
            "coordinator_identity_unknown",
            format!(
                "proc_pidinfo(PROC_PIDTBSDINFO, pid={pid}) returned an invalid process identity"
            ),
        ));
    }
    Ok(Some(format!(
        "macos-bsd-v1:{}:{}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    )))
}

#[cfg(target_os = "linux")]
fn process_file(path: &str, maximum: usize) -> Result<String, std::io::Error> {
    let file = std::fs::File::open(path)?;
    let mut text = String::new();
    file.take(maximum as u64 + 1).read_to_string(&mut text)?;
    if text.len() > maximum {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Process identity exceeds its bounded size",
        ));
    }
    Ok(text)
}

#[cfg(target_os = "linux")]
pub(crate) async fn process_marker(pid: u32) -> Result<Option<String>, LastDbError> {
    let path = format!("/proc/{pid}/stat");
    let stat = match process_file(&path, 8192) {
        Ok(stat) => stat,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(error(
                "coordinator_identity_unknown",
                format!(
                    "read({path}) failed (errno={}): {e}",
                    e.raw_os_error().unwrap_or(0)
                ),
            ));
        }
    };
    // comm may contain spaces and parentheses. Fields after its last ')' start
    // at field 3 (state), so starttime (field 22) is offset 19 from there.
    let close = stat.rfind(')').ok_or_else(|| {
        error(
            "coordinator_identity_unknown",
            format!("read({path}) has no process command boundary"),
        )
    })?;
    let identity = stat
        .split_once('(')
        .and_then(|(id, _)| id.trim().parse::<u32>().ok());
    let start = stat[close + 1..]
        .split_ascii_whitespace()
        .nth(19)
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| {
            error(
                "coordinator_identity_unknown",
                format!("read({path}) has no valid starttime"),
            )
        })?;
    if identity != Some(pid) {
        return Err(error(
            "coordinator_identity_unknown",
            format!("read({path}) returned a different process identity"),
        ));
    }
    let boot_path = "/proc/sys/kernel/random/boot_id";
    let boot = process_file(boot_path, 80).map_err(|e| {
        error(
            "coordinator_identity_unknown",
            format!(
                "read({boot_path}) failed (errno={}): {e}",
                e.raw_os_error().unwrap_or(0)
            ),
        )
    })?;
    let boot = Uuid::parse_str(boot.trim()).map_err(|_| {
        error(
            "coordinator_identity_unknown",
            format!("read({boot_path}) returned an invalid boot identity"),
        )
    })?;
    Ok(Some(format!("linux-proc-v1:{boot}:{start}")))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) async fn process_marker(_pid: u32) -> Result<Option<String>, LastDbError> {
    Err(error(
        "coordinator_identity_unknown",
        "Native process identity is unsupported on this platform",
    ))
}
