//! Running a tool's command, for `rig tool run`.

use std::error::Error;
use std::path::Path;

/// Run `exe` with `args` and the extra environment `env`, passing stdin,
/// stdout and stderr through. Returns the command's exit code. CTRL+C goes
/// to the command, rig itself ignores it and waits.
pub fn run_command(
    exe: &Path,
    args: &[String],
    env: &[(String, String)],
) -> Result<i32, Box<dyn Error>> {
    log::debug!("Running {} {:?}", exe.display(), args);
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Cannot run {}: {}", exe.display(), err))?;
    if let Err(err) = ctrlc::set_handler(|| {}) {
        log::debug!("Cannot set up the CTRL+C handler: {}", err);
    }
    let status = child.wait()?;
    Ok(exit_code(status))
}

#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => code,
        (None, Some(sig)) => 128 + sig,
        _ => 1,
    }
}

#[cfg(not(unix))]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}
