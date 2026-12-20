//! Lifecycle management for local sidecar processes (such as Splash).
//!
//! Owns the `std::process::Child` handle directly so liveness checks use `try_wait`
//! (preventing zombie false positives), isolates children in their own process group
//! (`process_group(0)`) so `SIGTERM`/`SIGKILL` reaches descendants cleanly, and mirrors
//! the PID to disk so a subsequent launch can reap any server orphaned by a crash.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Grace period after `SIGTERM` before escalating to `SIGKILL`.
const TERM_GRACE: Duration = Duration::from_millis(2_500);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Cap sidecar log files at 5 MiB (truncated on next spawn) so long-lived logs stay bounded.
pub(crate) const MAX_SIDECAR_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Opens a sidecar log file with `0600` permissions, truncating it on spawn if it exceeds
/// [`MAX_SIDECAR_LOG_BYTES`].
pub(crate) fn open_sidecar_log(log_path: &Path) -> std::io::Result<File> {
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let truncate = std::fs::metadata(log_path)
        .map(|m| m.len() >= MAX_SIDECAR_LOG_BYTES)
        .unwrap_or(false);

    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(log_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

#[cfg(unix)]
fn valid_pid(pid: u32) -> Option<libc::pid_t> {
    (pid > 1 && pid <= i32::MAX as u32).then_some(pid as libc::pid_t)
}

/// A child process owned by Vibo that must be stopped cleanly on teardown.
pub struct Sidecar {
    name: &'static str,
    child: Option<Child>,
    pid_file: Option<PathBuf>,
}

impl Sidecar {
    /// Spawns a sidecar process with stdout/stderr appended to `log_path` and optional PID file.
    pub fn spawn(
        name: &'static str,
        command: &mut Command,
        log_path: &Path,
        pid_file: Option<PathBuf>,
    ) -> Result<Self, String> {
        let log_file = open_sidecar_log(log_path)
            .map_err(|e| format!("Failed to open {name} log file: {e}"))?;
        let log_err = log_file
            .try_clone()
            .map_err(|e| format!("Failed to clone {name} log file handle: {e}"))?;

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        let child = command
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err))
            .stdin(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to spawn {name} process: {e}"))?;

        tracing::info!(sidecar = name, pid = child.id(), "Spawned sidecar process");

        if let Some(path) = &pid_file {
            write_pid_file(path, child.id());
        }

        Ok(Self {
            name,
            child: Some(child),
            pid_file,
        })
    }

    #[cfg(test)]
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Returns `true` if the process is still running, reaping it immediately if exited.
    pub fn is_alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(_)) => false,
                Ok(None) => true,
                Err(e) => {
                    tracing::warn!(sidecar = self.name, error = %e, "Failed to query sidecar state");
                    true
                }
            },
            None => false,
        }
    }

    /// Stops the sidecar: `SIGTERM` → grace wait → `SIGKILL` to the full process group.
    pub fn shutdown(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };

        let pid = child.id();
        if matches!(child.try_wait(), Ok(Some(_))) {
            tracing::info!(sidecar = self.name, pid, "Sidecar had already exited");
            self.remove_pid_file(pid);
            return;
        }

        tracing::info!(sidecar = self.name, pid, "Terminating sidecar process");
        if let Err(e) = send_signal(&child, libc::SIGTERM) {
            tracing::warn!(sidecar = self.name, pid, error = %e, "Failed to send SIGTERM");
        }

        if !wait_for_exit(&mut child, TERM_GRACE) {
            tracing::warn!(
                sidecar = self.name,
                pid,
                grace_ms = TERM_GRACE.as_millis() as u64,
                "Sidecar did not exit in time; sending SIGKILL"
            );
            if let Err(e) = send_signal(&child, libc::SIGKILL) {
                tracing::error!(sidecar = self.name, pid, error = %e, "Failed to send SIGKILL");
            }
            if !wait_for_exit(&mut child, TERM_GRACE) {
                tracing::error!(
                    sidecar = self.name,
                    pid,
                    "Sidecar still running after SIGKILL"
                );
            }
        } else {
            tracing::info!(sidecar = self.name, pid, "Sidecar terminated cleanly");
        }

        self.remove_pid_file(pid);
    }

    fn remove_pid_file(&self, expected_pid: u32) {
        let Some(path) = &self.pid_file else {
            return;
        };
        if let Ok(contents) = std::fs::read_to_string(path)
            && let Ok(file_pid) = contents.trim().parse::<u32>()
            && file_pid != expected_pid
        {
            tracing::debug!(
                path = %path.display(),
                expected_pid,
                file_pid,
                "Skipping PID file removal; owned by a newer sidecar"
            );
            return;
        }
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), error = %e, "Failed to remove PID file");
        }
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.shutdown();
        }
    }
}

fn wait_for_exit(child: &mut Child, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = %e, "Failed to poll child exit");
                return false;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(unix)]
fn send_signal(child: &Child, signal: i32) -> std::io::Result<()> {
    let Some(pid) = valid_pid(child.id()) else {
        return Ok(());
    };
    if unsafe { libc::kill(-pid, signal) } == 0 {
        return Ok(());
    }
    let group_err = std::io::Error::last_os_error();
    if unsafe { libc::kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(group_err)
    }
}

#[cfg(not(unix))]
fn send_signal(_child: &Child, _signal: i32) -> std::io::Result<()> {
    Ok(())
}

/// Verifies that a process command line matches an expected sidecar server invocation
/// using exact whitespace-separated tokens (preventing substring false positives like `800` vs `8000`).
/// Supports both `<binary> serve --port ...` and Splash's post-`execve` server process
/// (`python3 -u -P -m server.server ... --binary .../engine/splash --port ...`).
fn matches_orphan_command(cmd: &str, binary_hint: &str, port: Option<u16>) -> bool {
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }
    let hint = binary_hint.to_ascii_lowercase();
    let is_splash_execed_server = hint == "splash"
        && tokens.windows(2).any(|w| w == ["-m", "server.server"])
        && tokens.windows(2).any(|w| {
            w[0] == "--binary" && {
                let lower = w[1].to_ascii_lowercase();
                lower == "splash" || lower.ends_with("/splash")
            }
        });
    let matches_binary = hint.is_empty()
        || is_splash_execed_server
        || tokens.iter().any(|tok| {
            let lower = tok.to_ascii_lowercase();
            lower == hint
                || lower.ends_with(&format!("/{hint}"))
                || (hint == "splash"
                    && (lower.ends_with("/splash/libexec/install/launcher.py")
                        || lower.ends_with("/splash/install/launcher.py")))
        });
    if !matches_binary || (!is_splash_execed_server && !tokens.contains(&"serve")) {
        return false;
    }
    match port {
        Some(p) => {
            let port_str = p.to_string();
            tokens
                .windows(2)
                .any(|w| w[0] == "--port" && w[1] == port_str)
        }
        None => tokens.windows(2).any(|w| w[0] == "--port"),
    }
}

/// Reaps a sidecar left running by an earlier crashed Vibo instance, only if the PID
/// still matches a `<binary_hint> serve --port ...` command.
#[cfg(unix)]
pub fn reap_orphan(name: &str, binary_hint: &str, pid_file: &Path, port: Option<u16>) {
    let Ok(contents) = std::fs::read_to_string(pid_file) else {
        return;
    };
    let remove = || {
        if let Err(e) = std::fs::remove_file(pid_file)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %pid_file.display(), error = %e, "Failed to remove stale PID file");
        }
    };

    let Ok(pid) = contents.trim().parse::<u32>() else {
        remove();
        return;
    };
    if valid_pid(pid).is_none() {
        remove();
        return;
    }

    let command_line = process_command_line(pid);
    let is_our_server = command_line
        .as_deref()
        .is_some_and(|cmd| matches_orphan_command(cmd, binary_hint, port));
    if !is_our_server {
        remove();
        return;
    }

    let mut tree = vec![pid];
    tree.extend(descendants(pid));
    tracing::info!(
        sidecar = name,
        pids = ?tree,
        "Stopping orphaned sidecar left by an earlier run"
    );

    for &p in &tree {
        if let Some(raw) = valid_pid(p) {
            unsafe { libc::kill(raw, libc::SIGTERM) };
        }
    }
    if !wait_for_pids(&tree, TERM_GRACE) {
        tracing::warn!(
            sidecar = name,
            "Orphaned sidecar did not exit in time; sending SIGKILL"
        );
        for &p in &tree {
            if let Some(raw) = valid_pid(p) {
                unsafe { libc::kill(raw, libc::SIGKILL) };
            }
        }
        if !wait_for_pids(&tree, TERM_GRACE) {
            tracing::error!(
                sidecar = name,
                "Orphaned sidecar still running after SIGKILL"
            );
        }
    }

    remove();
}

#[cfg(not(unix))]
pub fn reap_orphan(_name: &str, _binary_hint: &str, _pid_file: &Path, _port: Option<u16>) {}

#[cfg(unix)]
fn process_command_line(pid: u32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !line.is_empty()).then_some(line)
}

#[cfg(unix)]
fn descendants(pid: u32) -> Vec<u32> {
    let mut found = Vec::new();
    let mut visited = HashSet::from([pid]);
    let mut queue = vec![pid];
    while let Some(parent) = queue.pop() {
        let Ok(output) = Command::new("pgrep")
            .args(["-P", &parent.to_string()])
            .output()
        else {
            continue;
        };
        for child in String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .filter_map(|s| s.parse::<u32>().ok())
        {
            if valid_pid(child).is_some() && visited.insert(child) {
                found.push(child);
                queue.push(child);
            }
        }
    }
    found
}

#[cfg(unix)]
fn wait_for_pids(pids: &[u32], budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        let any_alive = pids
            .iter()
            .filter_map(|&p| valid_pid(p))
            .any(|p| unsafe { libc::kill(p, 0) } == 0);
        if !any_alive {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn write_pid_file(path: &Path, pid: u32) {
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(path = %parent.display(), error = %e, "Failed to create PID dir");
        return;
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Err(e) = opts.open(path).and_then(|mut f| write!(f, "{pid}")) {
        tracing::warn!(path = %path.display(), error = %e, "Failed to write PID file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_exit_is_observed_immediately() {
        let child = Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn short-lived child");

        let mut sidecar = Sidecar {
            name: "test",
            child: Some(child),
            pid_file: None,
        };

        let start = Instant::now();
        while sidecar.is_alive() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(!sidecar.is_alive());
        assert!(start.elapsed() < TERM_GRACE);
    }

    #[test]
    fn shutdown_stops_the_whole_tree_and_removes_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("tree.log");
        let pid_file = dir.path().join("tree.pid");

        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 300 & wait");

        let mut sidecar =
            Sidecar::spawn("test-tree", &mut cmd, &log, Some(pid_file.clone())).unwrap();
        let pid = sidecar.pid().unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert!(sidecar.is_alive());
        assert!(pid_file.is_file());

        sidecar.shutdown();
        assert!(!sidecar.is_alive());
        assert!(!pid_file.exists());
        assert_ne!(unsafe { libc::kill(pid as libc::pid_t, 0) }, 0);
    }

    #[test]
    fn reap_orphan_leaves_unrelated_process_alone() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("unrelated.pid");
        let mut unrelated = Command::new("sleep").arg("300").spawn().unwrap();
        write_pid_file(&pid_file, unrelated.id());

        reap_orphan("test-unrelated", "splash", &pid_file, Some(54331));

        assert!(matches!(unrelated.try_wait(), Ok(None)));
        assert!(!pid_file.exists());
        let _ = unrelated.kill();
        let _ = unrelated.wait();
    }

    #[test]
    fn orphan_command_matcher_uses_exact_port_and_binary_tokens() {
        let wrapper_cmd = "/opt/homebrew/bin/splash serve --model unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M --host 127.0.0.1 --port 8000";
        let launcher_cmd = "/opt/homebrew/opt/splash/libexec/python/bin/python3 -s -u /opt/homebrew/opt/splash/libexec/install/launcher.py serve --model unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M --port 8000";
        let execed_cmd = "/opt/homebrew/opt/splash/libexec/python/bin/python3 -u -P -m server.server /tmp/model --model unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M --binary /opt/homebrew/opt/splash/libexec/engine/splash --port 8000 --serve-record /tmp/record.json";
        assert!(matches_orphan_command(wrapper_cmd, "splash", Some(8000)));
        assert!(matches_orphan_command(launcher_cmd, "splash", Some(8000)));
        assert!(matches_orphan_command(execed_cmd, "splash", Some(8000)));
        assert!(matches_orphan_command(execed_cmd, "splash", None));
        assert!(!matches_orphan_command(wrapper_cmd, "splash", Some(800)));
        assert!(!matches_orphan_command(execed_cmd, "splash", Some(800)));
        assert!(!matches_orphan_command(launcher_cmd, "other", Some(8000)));
        assert!(!matches_orphan_command(execed_cmd, "other", Some(8000)));
        assert!(!matches_orphan_command(
            "/usr/bin/python3 -m server.server --port 8000",
            "splash",
            Some(8000)
        ));
        assert!(!matches_orphan_command(
            "/usr/bin/python3 serve --port 8000",
            "splash",
            Some(8000)
        ));
    }

    #[test]
    fn shutdown_does_not_remove_pid_file_overwritten_by_newer_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("race.log");
        let pid_file = dir.path().join("race.pid");

        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 300");
        let mut sidecar =
            Sidecar::spawn("test-race", &mut cmd, &log, Some(pid_file.clone())).unwrap();

        // Simulate a newer sidecar overwriting the PID file concurrently.
        write_pid_file(&pid_file, 999_999);

        sidecar.shutdown();
        assert_eq!(std::fs::read_to_string(&pid_file).unwrap().trim(), "999999");
    }

    #[test]
    fn shutdown_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("idem.log");
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 300");

        let mut sidecar = Sidecar::spawn("test-idem", &mut cmd, &log, None).unwrap();
        sidecar.shutdown();
        sidecar.shutdown();
        assert!(!sidecar.is_alive());
    }
}
