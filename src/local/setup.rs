//! Automatic, cancellable Local Mode provisioning for Vibo.
//!
//! When the user selects **Local Mode** (or switches to a new Splash model),
//! [`LocalSetupManager`] checks all local prerequisites and installs anything missing
//! in the background without requiring manual terminal commands:
//!
//! 1. Builds `vibo-cohere-helper` from a dev checkout if missing (release installs already
//!    bundle it inside `Vibo.app/Contents/Helpers/cohere-metal/`).
//! 2. Exports **Cohere Transcribe 2.0 Nano** Metal weights (~871 MB) from the exact pinned
//!    `BradleyFarquharson/cohere-metal` revision embedded at compile time (`COHERE_METAL_REV`).
//! 3. Installs **Splash** via Homebrew (`brew install incoai/tap/splash`) when missing.
//! 4. Launches **Splash** with the configured model, which automatically downloads, prepares,
//!    and warms the weights on first run until `GET /ready` returns HTTP 200.
//!
//! Every child process runs in its own Unix process group and appends output to
//! `~/Library/Logs/Vibo/local-setup.log` (or `splash-server.log` for Splash), so switching
//! back to Cloud Mode or quitting Vibo terminates in-flight setup cleanly without leaving
//! orphaned background tasks.

use crate::local::cohere_helper;
use crate::local::sidecar::open_sidecar_log;
use crate::local::splash::SplashManager;
use crate::settings::{self, Settings};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const COHERE_METAL_REPO: &str = "https://github.com/BradleyFarquharson/cohere-metal.git";
pub const COHERE_METAL_REV: &str = env!("COHERE_METAL_REV");
const SPLASH_BREW_FORMULA: &str = "incoai/tap/splash";
const PYTHON_BREW_FORMULA: &str = "python@3.13";
const MIN_PYTHON_MINOR: u32 = 10;
const MAX_PYTHON_MINOR: u32 = 14;
const MIN_MACOS_VERSION_FOR_SPLASH: (u32, u32) = (26, 4);
const SPLASH_SETUP_READY_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const CANCEL_TERM_GRACE: Duration = Duration::from_secs(2);

static GLOBAL_LOCAL_SETUP: OnceLock<Arc<LocalSetupManager>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SetupStatus {
    #[default]
    Idle,
    Running(String),
    Failed(String),
}

impl SetupStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running(_))
    }

    pub fn running_label(&self) -> Option<&str> {
        match self {
            Self::Running(msg) => Some(msg.as_str()),
            _ => None,
        }
    }

    pub fn failed_label(&self) -> Option<&str> {
        match self {
            Self::Failed(msg) => Some(msg.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupEvent {
    AlreadyReady,
    Progress(String),
    Completed,
    Cancelled,
    Failed(String),
}

#[derive(Debug)]
enum SetupError {
    Cancelled,
    Failed(String),
}

struct ActiveRun {
    id: u64,
    cancel: Arc<AtomicBool>,
    active_pid: Arc<AtomicU32>,
}

struct ManagerState {
    status: SetupStatus,
    active: Option<ActiveRun>,
    next_id: u64,
}

impl Default for ManagerState {
    fn default() -> Self {
        Self {
            status: SetupStatus::Idle,
            active: None,
            next_id: 1,
        }
    }
}

pub struct LocalSetupManager {
    state: Mutex<ManagerState>,
}

impl LocalSetupManager {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ManagerState::default()),
        }
    }

    pub fn global() -> Arc<Self> {
        Arc::clone(GLOBAL_LOCAL_SETUP.get_or_init(|| Arc::new(Self::new())))
    }

    pub fn status(&self) -> SetupStatus {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    pub fn is_running(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .is_running()
    }

    pub fn log_file_path() -> PathBuf {
        settings::logs_dir().join("local-setup.log")
    }

    /// Starts background Local Mode provisioning if not already running.
    ///
    /// `splash_running_with_model` should be `true` when an external/existing Splash server
    /// on the configured port is already healthy with the requested model, allowing Splash
    /// CLI/model startup steps to be skipped.
    ///
    /// Returns `true` if a new background check/setup thread was spawned, or `false` if setup
    /// is already running.
    pub fn start_if_needed(
        self: &Arc<Self>,
        settings: Settings,
        splash_running_with_model: bool,
        on_event: Arc<dyn Fn(SetupEvent) + Send + Sync>,
    ) -> bool {
        let (run_id, cancel, active_pid) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.active.is_some() {
                return false;
            }
            let id = guard.next_id;
            guard.next_id = guard.next_id.wrapping_add(1).max(1);
            let cancel = Arc::new(AtomicBool::new(false));
            let active_pid = Arc::new(AtomicU32::new(0));
            guard.active = Some(ActiveRun {
                id,
                cancel: Arc::clone(&cancel),
                active_pid: Arc::clone(&active_pid),
            });
            guard.status = SetupStatus::Running("Checking Local Mode requirements…".to_string());
            (id, cancel, active_pid)
        };

        let mgr = Arc::clone(self);
        let spawn_res = std::thread::Builder::new()
            .name("vibo-local-setup".to_string())
            .spawn(move || {
                let outcome = run_setup_pipeline(
                    &mgr,
                    run_id,
                    &settings,
                    splash_running_with_model,
                    &cancel,
                    &active_pid,
                    &on_event,
                );

                let final_event = {
                    let mut guard = mgr.state.lock().unwrap_or_else(|e| e.into_inner());
                    let is_current = guard.active.as_ref().is_some_and(|r| r.id == run_id);
                    if is_current {
                        guard.active = None;
                    }
                    match outcome {
                        Ok(false) => {
                            if is_current {
                                guard.status = SetupStatus::Idle;
                            }
                            SetupEvent::AlreadyReady
                        }
                        Ok(true) => {
                            if is_current {
                                guard.status = SetupStatus::Idle;
                            }
                            SetupEvent::Completed
                        }
                        Err(SetupError::Cancelled) => {
                            if is_current {
                                guard.status = SetupStatus::Idle;
                            }
                            SetupEvent::Cancelled
                        }
                        Err(SetupError::Failed(msg)) => {
                            if is_current {
                                guard.status = SetupStatus::Failed(msg.clone());
                            }
                            SetupEvent::Failed(msg)
                        }
                    }
                };

                on_event(final_event);
            });

        if let Err(err) = spawn_res {
            tracing::error!(error = %err, "Failed to spawn vibo-local-setup thread");
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.active.as_ref().is_some_and(|r| r.id == run_id) {
                guard.active = None;
                guard.status = SetupStatus::Failed("Failed to start local setup".to_string());
            }
            return false;
        }

        true
    }

    /// Cancels any active setup run, killing its active child process group immediately,
    /// and clears any previous setup failure banner.
    pub fn cancel(&self) {
        let maybe_active = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.status = SetupStatus::Idle;
            guard.active.take()
        };

        if let Some(active) = maybe_active {
            active.cancel.store(true, Ordering::Release);
            let pid = active.active_pid.load(Ordering::Acquire);
            if pid != 0 {
                tracing::info!(pid, "Cancelling active Local Mode setup process");
                kill_process_group(pid, libc::SIGTERM);
            }
        }
    }

    fn set_progress(
        &self,
        run_id: u64,
        label: impl Into<String>,
        on_event: &Arc<dyn Fn(SetupEvent) + Send + Sync>,
    ) {
        let msg = label.into();
        let should_emit = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.active.as_ref().is_some_and(|r| r.id == run_id) {
                guard.status = SetupStatus::Running(msg.clone());
                true
            } else {
                false
            }
        };
        if should_emit {
            on_event(SetupEvent::Progress(msg));
        }
    }
}

impl Default for LocalSetupManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Executes missing Local Mode provisioning steps.
/// Returns `Ok(false)` if everything was already ready, or `Ok(true)` if setup performed work.
fn run_setup_pipeline(
    mgr: &LocalSetupManager,
    run_id: u64,
    settings: &Settings,
    splash_running_with_model: bool,
    cancel: &Arc<AtomicBool>,
    active_pid: &Arc<AtomicU32>,
    on_event: &Arc<dyn Fn(SetupEvent) + Send + Sync>,
) -> Result<bool, SetupError> {
    check_cancelled(cancel)?;

    let model_dir = settings.effective_local_asr_model_dir();
    let uses_managed_splash = settings.uses_managed_splash();
    let splash_port = settings.effective_splash_port();
    let splash_model = settings.effective_splash_model().to_string();

    let need_helper = cohere_helper::find_helper_binary().is_none();
    let need_cohere_weights = !settings::cohere_model_dir_is_ready(&model_dir);
    let need_python = need_cohere_weights && find_python_binary().is_none();
    let need_splash_cli = uses_managed_splash
        && !splash_running_with_model
        && SplashManager::find_splash_binary().is_none();
    let need_splash_start = uses_managed_splash && !splash_running_with_model;

    if !need_helper && !need_cohere_weights && !need_splash_cli && !need_splash_start {
        tracing::debug!("Local Mode prerequisites already satisfied");
        return Ok(false);
    }

    tracing::info!(
        need_helper,
        need_python,
        need_cohere_weights,
        need_splash_cli,
        need_splash_start,
        model_dir = %model_dir.display(),
        splash_port,
        splash_model = %splash_model,
        "Starting automatic Local Mode setup"
    );

    check_platform_requirements()?;

    let log_path = LocalSetupManager::log_file_path();
    let mut step_index = 0usize;
    let total_steps = usize::from(need_helper)
        + usize::from(need_python)
        + usize::from(need_cohere_weights)
        + usize::from(need_splash_cli)
        + usize::from(need_splash_start);

    if need_helper {
        step_index += 1;
        mgr.set_progress(
            run_id,
            format!("({step_index}/{total_steps}) Building Cohere Metal helper…"),
            on_event,
        );
        build_dev_cohere_helper(&log_path, cancel, active_pid)?;
    }

    if need_python {
        step_index += 1;
        mgr.set_progress(
            run_id,
            format!("({step_index}/{total_steps}) Installing Python 3.13 for Cohere export…"),
            on_event,
        );
        install_python_via_homebrew(&log_path, cancel, active_pid)?;
    }

    if need_cohere_weights {
        step_index += 1;
        mgr.set_progress(
            run_id,
            format!("({step_index}/{total_steps}) Downloading Cohere Metal weights (~550 MB)…"),
            on_event,
        );
        export_cohere_metal_weights(&model_dir, &log_path, cancel, active_pid)?;
    }

    if need_splash_cli {
        step_index += 1;
        mgr.set_progress(
            run_id,
            format!("({step_index}/{total_steps}) Installing Splash server…"),
            on_event,
        );
        install_splash_via_homebrew(&log_path, cancel, active_pid)?;
    }

    if need_splash_start {
        step_index += 1;
        mgr.set_progress(
            run_id,
            format!("({step_index}/{total_steps}) Preparing Splash model…"),
            on_event,
        );
        start_and_wait_splash(splash_port, &splash_model, cancel)?;
    }

    tracing::info!("Automatic Local Mode setup completed successfully");
    Ok(true)
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), SetupError> {
    if cancel.load(Ordering::Acquire) {
        Err(SetupError::Cancelled)
    } else {
        Ok(())
    }
}

fn check_platform_requirements() -> Result<(), SetupError> {
    if !cfg!(target_arch = "aarch64") {
        return Err(SetupError::Failed(
            "Local Mode requires Apple Silicon".to_string(),
        ));
    }
    if let Some((major, minor)) = macos_version()
        && (major, minor) < MIN_MACOS_VERSION_FOR_SPLASH
    {
        return Err(SetupError::Failed(format!(
            "Local Mode (Splash) requires macOS {}.{} or later (detected macOS {major}.{minor})",
            MIN_MACOS_VERSION_FOR_SPLASH.0, MIN_MACOS_VERSION_FOR_SPLASH.1
        )));
    }
    if let Some(brand) = cpu_brand_string()
        && !is_supported_apple_silicon_brand(&brand)
    {
        return Err(SetupError::Failed(format!(
            "Local Mode (Splash) requires Apple M3 or newer (detected {brand})"
        )));
    }
    Ok(())
}

fn build_dev_cohere_helper(
    log_path: &Path,
    cancel: &AtomicBool,
    active_pid: &AtomicU32,
) -> Result<(), SetupError> {
    let cwd_pkg = std::env::current_dir()
        .ok()
        .map(|d| d.join("swift/vibo-cohere-helper"))
        .filter(|p| p.join("Package.swift").is_file());

    let Some(pkg_dir) = cwd_pkg else {
        return Err(SetupError::Failed(
            "Cohere Metal helper missing (reinstall with ./scripts/install-macos.sh)".to_string(),
        ));
    };

    let swift = find_swift_binary().ok_or_else(|| {
        SetupError::Failed(
            "Xcode Command Line Tools (swift) required to build Cohere Metal helper".to_string(),
        )
    })?;

    let mut cmd = Command::new(&swift);
    cmd.args(["build", "--package-path"])
        .arg(&pkg_dir)
        .args(["-c", "release"]);
    run_cancellable_command(
        "build-cohere-helper",
        &mut cmd,
        log_path,
        cancel,
        active_pid,
    )
    .map_err(|e| match e {
        SetupError::Cancelled => SetupError::Cancelled,
        SetupError::Failed(_) => SetupError::Failed(
            "Failed to build Cohere Metal helper (check local-setup.log)".to_string(),
        ),
    })?;

    if cohere_helper::find_helper_binary().is_none() {
        return Err(SetupError::Failed(
            "Cohere Metal helper binary missing after build".to_string(),
        ));
    }
    Ok(())
}

fn export_cohere_metal_weights(
    model_dir: &Path,
    log_path: &Path,
    cancel: &AtomicBool,
    active_pid: &AtomicU32,
) -> Result<(), SetupError> {
    let git = find_git_binary().ok_or_else(|| {
        SetupError::Failed("git is required to export Cohere Metal weights".to_string())
    })?;
    let python = find_python_binary().ok_or_else(|| {
        SetupError::Failed(
            "Python 3.10–3.14 is required to export Cohere Metal weights (brew install python@3.13)"
                .to_string(),
        )
    })?;

    let work = TempDirGuard::new("vibo-cohere-export").map_err(|e| {
        SetupError::Failed(format!("Failed to create temporary setup directory: {e}"))
    })?;
    let repo_dir = work.path().join("cohere-metal");
    let venv_dir = work.path().join("venv");

    // 1. Clone and checkout exact pinned cohere-metal revision.
    let mut clone_cmd = Command::new(&git);
    clone_cmd
        .args(["clone", "--quiet", "--no-checkout", COHERE_METAL_REPO])
        .arg(&repo_dir);
    run_cancellable_command(
        "git-clone-cohere-metal",
        &mut clone_cmd,
        log_path,
        cancel,
        active_pid,
    )
    .map_err(|e| map_step_err(e, "Failed to download cohere-metal (check network / logs)"))?;

    let mut checkout_cmd = Command::new(&git);
    checkout_cmd
        .arg("-C")
        .arg(&repo_dir)
        .args(["checkout", "--quiet", COHERE_METAL_REV]);
    run_cancellable_command(
        "git-checkout-cohere-metal",
        &mut checkout_cmd,
        log_path,
        cancel,
        active_pid,
    )
    .map_err(|e| map_step_err(e, "Failed to checkout pinned cohere-metal revision"))?;

    // 2. Create isolated temporary Python venv and install exporter requirements.
    let mut venv_cmd = Command::new(&python);
    venv_cmd.args(["-m", "venv"]).arg(&venv_dir);
    run_cancellable_command(
        "create-python-venv",
        &mut venv_cmd,
        log_path,
        cancel,
        active_pid,
    )
    .map_err(|e| map_step_err(e, "Failed to create Python venv (check local-setup.log)"))?;

    let venv_pip = venv_dir.join("bin/pip");
    let venv_python = venv_dir.join("bin/python");

    let mut pip_upgrade = Command::new(&venv_pip);
    pip_upgrade.args(["install", "--quiet", "--upgrade", "pip"]);
    run_cancellable_command(
        "pip-upgrade",
        &mut pip_upgrade,
        log_path,
        cancel,
        active_pid,
    )
    .map_err(|e| {
        map_step_err(
            e,
            "Failed to prepare Python exporter (check local-setup.log)",
        )
    })?;

    let mut pip_install = Command::new(&venv_pip);
    pip_install
        .args(["install", "-r"])
        .arg(repo_dir.join("tools/requirements.txt"));
    run_cancellable_command(
        "pip-install-reqs",
        &mut pip_install,
        log_path,
        cancel,
        active_pid,
    )
    .map_err(|e| {
        map_step_err(
            e,
            "Failed to install Cohere export dependencies (check local-setup.log)",
        )
    })?;

    // 3. Export into a sibling staging dir, then move files into place so interrupted runs
    // never leave a partial weights.bin that looks ready.
    if let Some(parent) = model_dir.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            SetupError::Failed(format!("Failed to create {}: {e}", parent.display()))
        })?;
    }
    let staging = TempDirGuard::new_in(
        model_dir.parent().unwrap_or_else(|| Path::new("/tmp")),
        "cohere-metal-staging",
    )
    .map_err(|e| SetupError::Failed(format!("Failed to create staging dir: {e}")))?;

    let mut export_cmd = Command::new(&venv_python);
    export_cmd
        .arg(repo_dir.join("tools/export.py"))
        .args([
            "--encoder-quant",
            "q8",
            "--decoder-quant",
            "q8",
            "--skip-alignment",
        ])
        .arg("--out")
        .arg(staging.path());
    run_cancellable_command(
        "export-cohere-weights",
        &mut export_cmd,
        log_path,
        cancel,
        active_pid,
    )
    .map_err(|e| {
        map_step_err(
            e,
            "Failed to export Cohere Metal weights (check local-setup.log)",
        )
    })?;

    if !settings::cohere_model_dir_is_ready(staging.path()) {
        return Err(SetupError::Failed(
            "Cohere Metal export did not produce weights.bin/index.json/vocab.json".to_string(),
        ));
    }

    fs::create_dir_all(model_dir).map_err(|e| {
        SetupError::Failed(format!("Failed to create {}: {e}", model_dir.display()))
    })?;
    for entry in fs::read_dir(staging.path())
        .map_err(|e| SetupError::Failed(format!("Failed to read exported model files: {e}")))?
    {
        let entry = entry.map_err(|e| SetupError::Failed(format!("Staging entry error: {e}")))?;
        let dest = model_dir.join(entry.file_name());
        if dest.exists() {
            let _ = fs::remove_file(&dest);
        }
        fs::rename(entry.path(), &dest).map_err(|e| {
            SetupError::Failed(format!(
                "Failed to install exported file {}: {e}",
                dest.display()
            ))
        })?;
    }

    if !settings::cohere_model_dir_is_ready(model_dir) {
        return Err(SetupError::Failed(
            "Cohere Metal weights missing after export".to_string(),
        ));
    }

    Ok(())
}

fn install_python_via_homebrew(
    log_path: &Path,
    cancel: &AtomicBool,
    active_pid: &AtomicU32,
) -> Result<(), SetupError> {
    let brew = find_brew_binary().ok_or_else(|| {
        SetupError::Failed(
            "Python 3.10–3.14 (or Homebrew to auto-install python@3.13) is required to export Cohere Metal weights"
                .to_string(),
        )
    })?;

    let mut cmd = Command::new(&brew);
    cmd.args(["install", PYTHON_BREW_FORMULA])
        .env("HOMEBREW_NO_AUTO_UPDATE", "1")
        .env("HOMEBREW_NO_ENV_HINTS", "1")
        .env("NONINTERACTIVE", "1");

    run_cancellable_command(
        "brew-install-python",
        &mut cmd,
        log_path,
        cancel,
        active_pid,
    )
    .map_err(|e| {
        map_step_err(
            e,
            "Failed to install Python 3.13 via Homebrew (check local-setup.log)",
        )
    })?;

    if find_python_binary().is_none() {
        return Err(SetupError::Failed(
            "Compatible Python 3.10–3.14 not found after Homebrew install".to_string(),
        ));
    }
    Ok(())
}

fn install_splash_via_homebrew(
    log_path: &Path,
    cancel: &AtomicBool,
    active_pid: &AtomicU32,
) -> Result<(), SetupError> {
    let brew = find_brew_binary().ok_or_else(|| {
        SetupError::Failed(
            "Homebrew required to install Splash (install brew.sh, then retry)".to_string(),
        )
    })?;

    let mut cmd = Command::new(&brew);
    cmd.args(["install", SPLASH_BREW_FORMULA])
        .env("HOMEBREW_NO_AUTO_UPDATE", "1")
        .env("HOMEBREW_NO_ENV_HINTS", "1")
        .env("NONINTERACTIVE", "1");

    run_cancellable_command(
        "brew-install-splash",
        &mut cmd,
        log_path,
        cancel,
        active_pid,
    )
    .map_err(|e| {
        map_step_err(
            e,
            "Failed to install Splash via Homebrew (check local-setup.log)",
        )
    })?;

    if SplashManager::find_splash_binary().is_none() {
        return Err(SetupError::Failed(
            "Splash binary not found after Homebrew install".to_string(),
        ));
    }
    Ok(())
}

/// Starts the Vibo-managed Splash sidecar (which downloads, prepares, and warms the model on
/// first launch) and polls `GET /ready` until ready, exited, or cancelled.
fn start_and_wait_splash(port: u16, model: &str, cancel: &AtomicBool) -> Result<(), SetupError> {
    check_cancelled(cancel)?;
    let manager = SplashManager::global();
    manager.start_blocking(port, model).map_err(|e| {
        if cancel.load(Ordering::Acquire) {
            SetupError::Cancelled
        } else {
            SetupError::Failed(e)
        }
    })?;

    let start = Instant::now();
    while start.elapsed() < SPLASH_SETUP_READY_TIMEOUT {
        if cancel.load(Ordering::Acquire) {
            manager.shutdown();
            return Err(SetupError::Cancelled);
        }
        if matches!(manager.is_owned_alive(port), Some(false)) {
            return Err(SetupError::Failed(format!(
                "Failed to start Splash with '{model}' (check splash-server.log)"
            )));
        }
        if SplashManager::is_ready_blocking(port) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    Err(SetupError::Failed(format!(
        "Splash did not become ready with '{model}' in time (check splash-server.log)"
    )))
}

fn map_step_err(err: SetupError, message: &str) -> SetupError {
    match err {
        SetupError::Cancelled => SetupError::Cancelled,
        SetupError::Failed(_) => SetupError::Failed(message.to_string()),
    }
}

/// Runs `cmd` in its own Unix process group with stdout/stderr appended to `log_path`,
/// polling for exit or cancellation every 100 ms.
fn run_cancellable_command(
    step_name: &str,
    cmd: &mut Command,
    log_path: &Path,
    cancel: &AtomicBool,
    active_pid: &AtomicU32,
) -> Result<(), SetupError> {
    check_cancelled(cancel)?;

    let mut log_file = open_sidecar_log(log_path)
        .map_err(|e| SetupError::Failed(format!("Failed to open setup log: {e}")))?;
    let _ = writeln!(log_file, "\n=== [{step_name}] {cmd:?} ===");
    let log_err = log_file
        .try_clone()
        .map_err(|e| SetupError::Failed(format!("Failed to clone setup log handle: {e}")))?;

    cmd.env("PATH", enriched_path())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| SetupError::Failed(format!("Failed to launch {step_name}: {e}")))?;
    let pid = child.id();
    active_pid.store(pid, Ordering::Release);
    tracing::info!(step = step_name, pid, "Running Local Mode setup command");

    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if cancel.load(Ordering::Acquire) {
                    break Err(SetupError::Cancelled);
                } else if status.success() {
                    break Ok(());
                } else {
                    tracing::warn!(step = step_name, code = ?status.code(), "Setup command exited with error");
                    break Err(SetupError::Failed(format!(
                        "{step_name} exited with status {status}"
                    )));
                }
            }
            Ok(None) => {
                if cancel.load(Ordering::Acquire) {
                    tracing::info!(step = step_name, pid, "Stopping cancelled setup command");
                    kill_process_group(pid, libc::SIGTERM);
                    let deadline = Instant::now() + CANCEL_TERM_GRACE;
                    let mut exited = false;
                    while Instant::now() < deadline {
                        if matches!(child.try_wait(), Ok(Some(_))) {
                            exited = true;
                            break;
                        }
                        std::thread::sleep(POLL_INTERVAL);
                    }
                    if !exited {
                        kill_process_group(pid, libc::SIGKILL);
                        let _ = child.wait();
                    }
                    break Err(SetupError::Cancelled);
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(err) => {
                break Err(SetupError::Failed(format!(
                    "Failed waiting for {step_name}: {err}"
                )));
            }
        }
    };

    let _ = active_pid.compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Relaxed);
    result
}

#[cfg(unix)]
fn kill_process_group(pid: u32, signal: i32) {
    if pid <= 1 || pid > i32::MAX as u32 {
        return;
    }
    let pgid = -(pid as libc::pid_t);
    if unsafe { libc::kill(pgid, signal) } != 0 {
        unsafe { libc::kill(pid as libc::pid_t, signal) };
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32, _signal: i32) {}

fn enriched_path() -> String {
    let prefixes = [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/Library/Frameworks/Python.framework/Versions/Current/bin",
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
    ];
    let mut parts: Vec<String> = prefixes.into_iter().map(str::to_string).collect();
    if let Ok(existing) = std::env::var("PATH") {
        for dir in existing.split(':') {
            if !dir.is_empty() && !parts.iter().any(|p| p == dir) {
                parts.push(dir.to_string());
            }
        }
    }
    parts.join(":")
}

fn find_in_dirs_or_path(names: &[&str], priority_dirs: &[&str]) -> Option<PathBuf> {
    for name in names {
        for dir in priority_dirs {
            let candidate = Path::new(dir).join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if let Some(path_env) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn find_brew_binary() -> Option<PathBuf> {
    find_in_dirs_or_path(&["brew"], &["/opt/homebrew/bin", "/usr/local/bin"])
}

fn find_git_binary() -> Option<PathBuf> {
    find_in_dirs_or_path(
        &["git"],
        &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"],
    )
}

fn find_swift_binary() -> Option<PathBuf> {
    find_in_dirs_or_path(
        &["swift"],
        &["/usr/bin", "/opt/homebrew/bin", "/usr/local/bin"],
    )
}

fn find_python_binary() -> Option<PathBuf> {
    let names = [
        "python3.12",
        "python3.13",
        "python3.11",
        "python3.14",
        "python3.10",
        "python3",
    ];
    let dirs = [
        "/opt/homebrew/bin",
        "/opt/homebrew/opt/python@3.12/bin",
        "/opt/homebrew/opt/python@3.13/bin",
        "/opt/homebrew/opt/python@3.11/bin",
        "/opt/homebrew/opt/python@3.14/bin",
        "/opt/homebrew/opt/python@3.10/bin",
        "/usr/local/bin",
        "/usr/local/opt/python@3.12/bin",
        "/usr/local/opt/python@3.13/bin",
        "/usr/local/opt/python@3.11/bin",
        "/usr/local/opt/python@3.14/bin",
        "/usr/local/opt/python@3.10/bin",
        "/Library/Frameworks/Python.framework/Versions/3.12/bin",
        "/Library/Frameworks/Python.framework/Versions/3.13/bin",
        "/Library/Frameworks/Python.framework/Versions/3.11/bin",
        "/Library/Frameworks/Python.framework/Versions/3.14/bin",
        "/Library/Frameworks/Python.framework/Versions/3.10/bin",
        "/Library/Frameworks/Python.framework/Versions/Current/bin",
        "/usr/bin",
    ];
    for name in names {
        for dir in dirs {
            let candidate = Path::new(dir).join(name);
            if candidate.is_file() && python_supports_cohere_export(&candidate) {
                return Some(candidate);
            }
        }
        if let Some(path_env) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let candidate = dir.join(name);
                if candidate.is_file() && python_supports_cohere_export(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn python_supports_cohere_export(bin: &Path) -> bool {
    let Ok(output) = Command::new(bin)
        .args([
            "-c",
            "import sys, venv; print(f'{sys.version_info.major}.{sys.version_info.minor}')",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    parse_python_major_minor(&String::from_utf8_lossy(&output.stdout))
        .is_some_and(|(major, minor)| is_supported_python_version(major, minor))
}

fn parse_python_major_minor(raw: &str) -> Option<(u32, u32)> {
    let mut parts = raw.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    Some((major, minor))
}

fn is_supported_python_version(major: u32, minor: u32) -> bool {
    major == 3 && (MIN_PYTHON_MINOR..=MAX_PYTHON_MINOR).contains(&minor)
}

fn macos_version() -> Option<(u32, u32)> {
    let output = Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_macos_version(&String::from_utf8_lossy(&output.stdout))
}

fn parse_macos_version(raw: &str) -> Option<(u32, u32)> {
    let mut parts = raw.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor))
}

fn cpu_brand_string() -> Option<String> {
    let output = Command::new("/usr/sbin/sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let brand = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!brand.is_empty()).then_some(brand)
}

/// Rejects Apple M1 and M2 chips (Splash requires M3+); allows M3+ and unknown future chips.
fn is_supported_apple_silicon_brand(brand: &str) -> bool {
    let trimmed = brand.trim();
    if let Some(rest) = trimmed.strip_prefix("Apple M")
        && let Some(digit) = rest.chars().next()
        && let Some(generation) = digit.to_digit(10)
    {
        return generation >= 3 || rest.chars().nth(1).is_some_and(|c| c.is_ascii_digit());
    }
    true
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> std::io::Result<Self> {
        Self::new_in(&std::env::temp_dir(), prefix)
    }

    fn new_in(parent: &Path, prefix: &str) -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = parent.join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_cohere_metal_rev_is_valid_sha() {
        assert_eq!(COHERE_METAL_REV.len(), 40);
        assert!(COHERE_METAL_REV.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn parses_macos_versions_and_apple_silicon_chip_generations() {
        assert_eq!(parse_macos_version("26.0\n"), Some((26, 0)));
        assert_eq!(parse_macos_version("26.4"), Some((26, 4)));
        assert_eq!(parse_macos_version("27.2.1"), Some((27, 2)));
        assert_eq!(parse_macos_version("15"), Some((15, 0)));
        assert_eq!(parse_macos_version(""), None);

        assert!((26, 4) >= MIN_MACOS_VERSION_FOR_SPLASH);
        assert!((26, 3) < MIN_MACOS_VERSION_FOR_SPLASH);

        assert!(!is_supported_apple_silicon_brand("Apple M1"));
        assert!(!is_supported_apple_silicon_brand("Apple M1 Max"));
        assert!(!is_supported_apple_silicon_brand("Apple M2 Pro"));
        assert!(is_supported_apple_silicon_brand("Apple M3"));
        assert!(is_supported_apple_silicon_brand("Apple M3 Max"));
        assert!(is_supported_apple_silicon_brand("Apple M5 Pro"));
        assert!(is_supported_apple_silicon_brand("Apple M10"));
        assert!(is_supported_apple_silicon_brand("Unknown Apple Silicon"));
    }

    #[test]
    fn validates_supported_python_versions_for_cohere_export() {
        assert_eq!(parse_python_major_minor("3.13\n"), Some((3, 13)));
        assert_eq!(parse_python_major_minor("3.9.6"), Some((3, 9)));
        assert_eq!(parse_python_major_minor("invalid"), None);

        assert!(!is_supported_python_version(2, 7));
        assert!(!is_supported_python_version(3, 9));
        assert!(is_supported_python_version(3, 10));
        assert!(is_supported_python_version(3, 11));
        assert!(is_supported_python_version(3, 12));
        assert!(is_supported_python_version(3, 13));
        assert!(is_supported_python_version(3, 14));
        assert!(!is_supported_python_version(3, 15));
    }

    #[test]
    fn cancellable_command_succeeds_and_logs_output() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("setup.log");
        let cancel = AtomicBool::new(false);
        let active_pid = AtomicU32::new(0);

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo setup-ok"]);
        run_cancellable_command("echo-step", &mut cmd, &log, &cancel, &active_pid).unwrap();

        assert_eq!(active_pid.load(Ordering::Acquire), 0);
        let contents = fs::read_to_string(&log).unwrap();
        assert!(contents.contains("setup-ok"));
    }

    #[test]
    fn cancellable_command_kills_process_group_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("cancel.log");
        let cancel = Arc::new(AtomicBool::new(false));
        let active_pid = Arc::new(AtomicU32::new(0));

        let cancel_bg = Arc::clone(&cancel);
        let pid_bg = Arc::clone(&active_pid);
        let handle = std::thread::spawn(move || {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 300 & wait"]);
            run_cancellable_command("sleep-step", &mut cmd, &log, &cancel_bg, &pid_bg)
        });

        let wait_start = Instant::now();
        let mut observed_pid = 0;
        while wait_start.elapsed() < Duration::from_secs(2) {
            observed_pid = active_pid.load(Ordering::Acquire);
            if observed_pid != 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_ne!(observed_pid, 0);

        cancel.store(true, Ordering::Release);
        let res = handle.join().unwrap();
        assert!(matches!(res, Err(SetupError::Cancelled)));
        assert_eq!(active_pid.load(Ordering::Acquire), 0);
        assert_ne!(unsafe { libc::kill(observed_pid as libc::pid_t, 0) }, 0);
    }
}
