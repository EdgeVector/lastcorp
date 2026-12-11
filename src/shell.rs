use std::env;
use std::time::Duration;
use tokio::process::Command;

fn standard_path_env() -> String {
    let home = crate::config_env::home_dir();
    let cur = env::var("PATH").unwrap_or_default();
    format!(
        "{}/.cargo/bin:{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:{}",
        home, home, cur
    )
}

/// Run one bounded CLI command (for example `gh`) and return `(success, stdout, stderr)`.
pub(crate) async fn run_shell_cmd(
    bin: &str,
    args: &[&str],
    scrub_gh_tokens: bool,
    timeout_ms: u64,
) -> Result<(bool, String, String), String> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    cmd.env("PATH", standard_path_env());
    crate::config_env::configure_github_subprocess_env(&mut cmd, scrub_gh_tokens);
    cmd.kill_on_drop(true);

    let out = tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .map_err(|_| format!("{} timed out after {}ms", bin, timeout_ms))?
        .map_err(|e| format!("failed to spawn {}: {}", bin, e))?;

    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}
