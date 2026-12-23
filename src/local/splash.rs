//! Local Splash inference server lifecycle manager.
//!
//! Shares Splash's default loopback port (`8000`) so an already-running Splash CLI or desktop
//! server with a matching model is reused without loading a second 20+ GB model into unified
//! memory. When no compatible server is running, spawns and owns a Vibo-managed `splash serve`
//! sidecar using low-latency defaults tailored for dictation post-processing.

use crate::local::polish_status::{LoadTracker, PolishStatusCell};
use crate::local::post_process::HttpClientPair;
use crate::local::sidecar::Sidecar;
use crate::settings::{self, DEFAULT_SPLASH_MODEL};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static GLOBAL_SPLASH_MANAGER: OnceLock<Arc<SplashManager>> = OnceLock::new();

const HEALTH_POLL_TIMEOUT: Duration = Duration::from_millis(600);
/// Custom endpoints may be on another machine, so they get longer to answer than loopback.
const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub const LOAD_EXITED_REASON: &str = "Splash exited while starting (see splash-server.log)";

fn health_client(base_url: &str) -> Option<&'static reqwest::Client> {
    static CLIENTS: HttpClientPair = HttpClientPair::new();
    CLIENTS
        .get_or_build(base_url, |b| b.timeout(HEALTH_POLL_TIMEOUT))
        .ok()
}

#[derive(Default)]
struct ServerState {
    sidecar: Option<Sidecar>,
    model: Option<String>,
    port: Option<u16>,
    generation: u64,
}

#[derive(Default)]
pub struct SplashManager {
    state: Arc<Mutex<ServerState>>,
    spawn_lock: Arc<tokio::sync::Mutex<()>>,
    orphan_reaped: Arc<OnceLock<()>>,
    polish: Arc<PolishStatusCell>,
}

impl SplashManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn global() -> Arc<Self> {
        Arc::clone(GLOBAL_SPLASH_MANAGER.get_or_init(|| {
            Arc::new(Self {
                polish: PolishStatusCell::global(),
                ..Self::new()
            })
        }))
    }

    fn pid_file_path() -> PathBuf {
        settings::logs_dir().join("splash-server.pid")
    }

    pub fn log_file_path() -> PathBuf {
        settings::logs_dir().join("splash-server.log")
    }

    /// Reaps any Splash server left orphaned by a prior crashed or killed Vibo process.
    /// Safe to invoke at startup regardless of whether Vibo is currently in Cloud or Local Mode.
    pub fn reap_orphan_blocking(&self, port: Option<u16>) {
        if cfg!(test) {
            return;
        }
        self.orphan_reaped.get_or_init(|| {
            crate::local::sidecar::reap_orphan("Splash", "splash", &Self::pid_file_path(), port);
        });
    }

    /// Non-blocking wrapper around [`Self::reap_orphan_blocking`] for async callers.
    async fn reap_orphan_async(&self, port: Option<u16>) {
        if cfg!(test) || self.orphan_reaped.get().is_some() {
            return;
        }
        let flag = Arc::clone(&self.orphan_reaped);
        let pid_file = Self::pid_file_path();
        let _ = tokio::task::spawn_blocking(move || {
            flag.get_or_init(|| {
                crate::local::sidecar::reap_orphan("Splash", "splash", &pid_file, port);
            });
        })
        .await;
    }

    /// Locates the `splash` CLI binary on macOS without spawning a subprocess.
    pub fn find_splash_binary() -> Option<PathBuf> {
        let candidates = ["/opt/homebrew/bin/splash", "/usr/local/bin/splash"];
        for path in candidates {
            let p = Path::new(path);
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        }

        if let Some(path_env) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let candidate = dir.join("splash");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// Extracts model IDs (and aliases, when present) from Splash's `/v1/models` JSON response.
    fn parse_running_models(parsed: &serde_json::Value) -> Vec<String> {
        let Some(data) = parsed.get("data").and_then(|d| d.as_array()) else {
            return Vec::new();
        };

        let mut models = Vec::new();
        let mut push_unique = |id: &str| {
            let trimmed = id.trim();
            if !trimmed.is_empty()
                && !models
                    .iter()
                    .any(|m: &String| m.eq_ignore_ascii_case(trimmed))
            {
                models.push(trimmed.to_string());
            }
        };

        for entry in data {
            if let Some(id) = entry.get("id").and_then(|i| i.as_str()) {
                push_unique(id);
            } else if let Some(name) = entry.get("name").and_then(|n| n.as_str()) {
                push_unique(name);
            }
            if let Some(aliases) = entry.get("aliases").and_then(|a| a.as_array()) {
                for alias in aliases.iter().filter_map(|v| v.as_str()) {
                    push_unique(alias);
                }
            }
        }
        models
    }

    /// Queries `{base_url}/models` using a shared pooled HTTP client.
    /// Returns `None` if the server is unreachable or returns non-2xx, or `Some(parsed_json)`
    /// when HTTP 2xx is received (with `None` inside if the body wasn't valid JSON).
    async fn fetch_models_status(base_url: &str) -> Option<Option<serde_json::Value>> {
        let base = base_url.trim_end_matches('/');
        let url = format!("{base}/models");
        let client = health_client(base)?;
        let resp = client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        Some(resp.json::<serde_json::Value>().await.ok())
    }

    fn loopback_base_url(port: u16) -> String {
        format!("http://127.0.0.1:{port}/v1")
    }

    /// Queries `/v1/models` on the local Splash server. Returns `Some(active_models)` if reachable.
    pub async fn fetch_running_models(port: u16) -> Option<Vec<String>> {
        let base = Self::loopback_base_url(port);
        let parsed = Self::fetch_models_status(&base).await?;
        Some(
            parsed
                .as_ref()
                .map(Self::parse_running_models)
                .unwrap_or_default(),
        )
    }

    /// Checks whether the local Splash server is ready to accept inference requests.
    /// Uses `GET /ready` (Splash returns 503 while starting/recovering); falls back to
    /// `GET /v1/models` only if `/ready` returns 404 (e.g. a non-Splash OpenAI server).
    pub async fn is_healthy(port: u16) -> bool {
        let base = Self::loopback_base_url(port);
        let Some(client) = health_client(&base) else {
            return false;
        };
        let ready_url = format!("http://127.0.0.1:{port}/ready");
        if let Ok(resp) = client.get(&ready_url).send().await {
            if resp.status().is_success() {
                return true;
            }
            if resp.status().as_u16() != 404 {
                return false;
            }
        } else {
            return false;
        }
        Self::fetch_models_status(&base).await.is_some()
    }

    /// Synchronous loopback `GET /ready` probe for setup threads without a Tokio runtime.
    pub fn is_ready_blocking(port: u16) -> bool {
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, HEALTH_POLL_TIMEOUT) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(HEALTH_POLL_TIMEOUT));
        let _ = stream.set_write_timeout(Some(HEALTH_POLL_TIMEOUT));
        let req =
            format!("GET /ready HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        if stream.write_all(req.as_bytes()).is_err() {
            return false;
        }
        let mut buf = [0u8; 64];
        let Ok(n) = stream.read(&mut buf) else {
            return false;
        };
        let status_line = std::str::from_utf8(&buf[..n])
            .ok()
            .and_then(|s| s.lines().next())
            .unwrap_or("");
        status_line.contains(" 200 ") || status_line.ends_with(" 200")
    }

    /// Verifies that an OpenAI-compatible base URL responds to `GET {base_url}/models`.
    pub async fn is_endpoint_healthy(base_url: &str) -> bool {
        Self::fetch_models_status(base_url).await.is_some()
    }

    /// Quick check that something answers at `base_url`, whatever the HTTP status (not every
    /// OpenAI-compatible server implements `GET /models`).
    pub async fn is_endpoint_reachable(base_url: &str) -> bool {
        let base = base_url.trim_end_matches('/');
        let Some(client) = health_client(base) else {
            return false;
        };
        client
            .get(format!("{base}/models"))
            .timeout(REMOTE_PROBE_TIMEOUT)
            .send()
            .await
            .is_ok()
    }

    /// Compares a running model ID against a requested model ID.
    /// Allows `owner/repo` (no explicit variant) to match `owner/repo:variant`, while keeping
    /// distinct explicit variants (e.g. `:UD-Q4_K_M` vs `:UD-Q2_K_XL`) unequal.
    pub fn model_matches(running_model: &str, requested_model: &str) -> bool {
        let running = running_model.trim();
        let requested = requested_model.trim();
        if running.eq_ignore_ascii_case(requested) {
            return true;
        }
        let (running_base, running_var) = running
            .split_once(':')
            .map_or((running, None), |(b, v)| (b, Some(v)));
        let (requested_base, requested_var) = requested
            .split_once(':')
            .map_or((requested, None), |(b, v)| (b, Some(v)));
        if !running_base.eq_ignore_ascii_case(requested_base) {
            return false;
        }
        match (running_var, requested_var) {
            (Some(rv), Some(qv)) => rv.eq_ignore_ascii_case(qv),
            _ => true,
        }
    }

    fn resolve_model(model: &str) -> String {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            DEFAULT_SPLASH_MODEL.to_string()
        } else {
            trimmed.to_string()
        }
    }

    fn serve_args(port: u16, model: &str) -> Vec<String> {
        let model = Self::resolve_model(model);
        vec![
            "serve".to_string(),
            "--model".to_string(),
            model,
            "--host".to_string(),
            "127.0.0.1".to_string(),
            "--port".to_string(),
            port.to_string(),
            "--language-only".to_string(),
            "--no-webui".to_string(),
            "--max-context".to_string(),
            "8K".to_string(),
            "--max-concurrent-requests".to_string(),
            "1".to_string(),
            "--max-cache-disk".to_string(),
            "0".to_string(),
            "--idle-release".to_string(),
            "off".to_string(),
            "--shutdown-timeout".to_string(),
            "0".to_string(),
        ]
    }

    /// Checks whether the owned sidecar at `expected_gen` is still alive.
    /// Returns `None` if `expected_gen` was superseded/shut down, `Some(true)` if still running,
    /// and `Some(false)` if the child process exited prematurely.
    fn check_owned_sidecar_alive(state: &Mutex<ServerState>, expected_gen: u64) -> Option<bool> {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.generation != expected_gen {
            return None;
        }
        let alive = guard
            .sidecar
            .as_mut()
            .map(Sidecar::is_alive)
            .unwrap_or(false);
        if !alive {
            guard.sidecar = None;
            guard.model = None;
            guard.port = None;
        }
        Some(alive)
    }

    /// Checks whether the sidecar started as `generation` is still alive.
    /// Returns `None` once a newer launch or a shutdown has superseded it.
    pub fn is_generation_alive(&self, generation: u64) -> Option<bool> {
        Self::check_owned_sidecar_alive(&self.state, generation)
    }

    fn current_owned_generation(&self, port: u16) -> Option<u64> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.sidecar.is_some() && guard.port == Some(port)).then_some(guard.generation)
    }

    /// Synchronous entry point used by [`crate::local::setup::LocalSetupManager`] to spawn
    /// Splash (which automatically downloads, prepares, and warms `model` on first run).
    pub fn start_blocking(&self, port: u16, model: &str) -> Result<u64, String> {
        let target_model = Self::resolve_model(model);
        self.reap_orphan_blocking(Some(port));

        let (old_sidecar_to_stop, spawn_gen) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let is_alive = state
                .sidecar
                .as_mut()
                .map(Sidecar::is_alive)
                .unwrap_or(false);

            if is_alive
                && state.port == Some(port)
                && state
                    .model
                    .as_deref()
                    .is_some_and(|m| Self::model_matches(m, &target_model))
            {
                return Ok(state.generation);
            }

            state.generation = state.generation.wrapping_add(1);
            let gen_id = state.generation;
            state.model = None;
            state.port = None;
            (state.sidecar.take(), gen_id)
        };

        if let Some(mut sidecar) = old_sidecar_to_stop {
            sidecar.shutdown();
        }

        if self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
            != spawn_gen
        {
            return Err("Splash startup was superseded by shutdown".to_string());
        }

        let splash_bin = Self::find_splash_binary().ok_or_else(|| {
            "Splash binary not found. Install Splash via Homebrew (`brew install incoai/tap/splash`)."
                .to_string()
        })?;

        tracing::info!(
            bin = %splash_bin.display(),
            port,
            model = %target_model,
            "Starting Splash sidecar"
        );

        let args = Self::serve_args(port, &target_model);
        let log_path = Self::log_file_path();
        let pid_path = Self::pid_file_path();
        let mut command = Command::new(&splash_bin);
        command.args(&args);
        let sidecar = Sidecar::spawn("Splash", &mut command, &log_path, Some(pid_path))?;

        let superseded = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.generation != spawn_gen {
                Some(sidecar)
            } else {
                state.model = Some(target_model);
                state.port = Some(port);
                state.sidecar = Some(sidecar);
                None
            }
        };

        if let Some(mut sidecar) = superseded {
            sidecar.shutdown();
            return Err("Splash startup was superseded by shutdown".to_string());
        }

        Ok(spawn_gen)
    }

    /// Ensures Splash is running with `model` on `port`.
    /// Reuses an externally running Splash server if its active model matches; otherwise spawns
    /// a Vibo-owned sidecar.
    pub async fn ensure_running(&self, port: u16, model: &str) -> Result<(), String> {
        let target_model = Self::resolve_model(model);
        self.reap_orphan_async(Some(port)).await;

        let _guard = self.spawn_lock.lock().await;

        let (old_sidecar_to_stop, spawn_gen) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let is_alive = state
                .sidecar
                .as_mut()
                .map(Sidecar::is_alive)
                .unwrap_or(false);

            if is_alive {
                if state.port == Some(port)
                    && state
                        .model
                        .as_deref()
                        .is_some_and(|m| Self::model_matches(m, &target_model))
                {
                    tracing::debug!(
                        port,
                        model = %target_model,
                        "Splash server already running with requested model"
                    );
                    return Ok(());
                }

                tracing::info!(
                    old_model = ?state.model,
                    new_model = %target_model,
                    port,
                    "Restarting owned Splash server for new model/port"
                );
                state.generation = state.generation.wrapping_add(1);
                let gen_id = state.generation;
                state.model = None;
                state.port = None;
                (state.sidecar.take(), gen_id)
            } else {
                state.generation = state.generation.wrapping_add(1);
                let gen_id = state.generation;
                state.sidecar = None;
                state.model = None;
                state.port = None;
                (None, gen_id)
            }
        };

        if let Some(mut sidecar) = old_sidecar_to_stop {
            let _ = tokio::task::spawn_blocking(move || sidecar.shutdown()).await;
        }

        // Abort before probing/spawning if `shutdown()` ran concurrently.
        if self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
            != spawn_gen
        {
            return Err("Splash startup was superseded by shutdown".to_string());
        }

        // Reuse an already-running external Splash instance (CLI or desktop app) if compatible.
        if let Some(running_models) = Self::fetch_running_models(port).await {
            if running_models.is_empty()
                || running_models
                    .iter()
                    .any(|m| Self::model_matches(m, &target_model))
            {
                tracing::info!(
                    port,
                    model = %target_model,
                    running = ?running_models,
                    "Reusing healthy Splash server"
                );
                if Self::is_healthy(port).await {
                    self.polish.set_ready_unless_failed();
                }
                return Ok(());
            }

            let err = format!(
                "Another Splash server is running on port {port} with {running_models:?}; cannot start '{target_model}'"
            );
            tracing::warn!("{err}");
            self.polish.set_unavailable(format!(
                "Port {port} is in use by Splash with a different model"
            ));
            return Err(err);
        }

        // Re-check generation after the async health check so a concurrent shutdown is never bypassed.
        if self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
            != spawn_gen
        {
            return Err("Splash startup was superseded by shutdown".to_string());
        }

        let Some(splash_bin) = Self::find_splash_binary() else {
            self.polish.set_unavailable("Splash is not installed");
            return Err(
                "Splash binary not found. Install Splash via Homebrew (`brew install incoai/tap/splash`)."
                    .to_string(),
            );
        };

        tracing::info!(
            bin = %splash_bin.display(),
            port,
            model = %target_model,
            "Starting Splash sidecar"
        );

        let args = Self::serve_args(port, &target_model);
        let log_path = Self::log_file_path();
        let pid_path = Self::pid_file_path();
        let mut tracker = LoadTracker::start(&log_path);
        let spawned = tokio::task::spawn_blocking(move || {
            let mut command = Command::new(&splash_bin);
            command.args(&args);
            Sidecar::spawn("Splash", &mut command, &log_path, Some(pid_path))
        })
        .await
        .map_err(|e| format!("Failed to join Splash spawn task: {e}"))
        .and_then(|res| res);
        let sidecar = match spawned {
            Ok(sidecar) => sidecar,
            Err(err) => {
                self.polish.set_unavailable("Splash could not be started");
                return Err(err);
            }
        };

        let superseded = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.generation != spawn_gen {
                Some(sidecar)
            } else {
                state.model = Some(target_model.clone());
                state.port = Some(port);
                state.sidecar = Some(sidecar);
                self.polish.begin_auto_load();
                None
            }
        };

        if let Some(mut sidecar) = superseded {
            let _ = tokio::task::spawn_blocking(move || sidecar.shutdown()).await;
            return Err("Splash startup was superseded by shutdown".to_string());
        }

        let state_clone = Arc::clone(&self.state);
        let polish = Arc::clone(&self.polish);
        let model_for_log = target_model.clone();
        tokio::spawn(async move {
            let start = Instant::now();
            let mut stalled = false;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                match Self::check_owned_sidecar_alive(&state_clone, spawn_gen) {
                    None => return,
                    Some(false) => {
                        tracing::warn!(
                            port,
                            model = %model_for_log,
                            "Splash sidecar exited unexpectedly before becoming ready"
                        );
                        polish.set_unavailable(LOAD_EXITED_REASON);
                        return;
                    }
                    Some(true) => {}
                }
                if Self::is_healthy(port).await {
                    tracing::info!(
                        port,
                        model = %model_for_log,
                        ready_ms = start.elapsed().as_millis() as u64,
                        "Splash server became ready"
                    );
                    polish.set_ready();
                    return;
                }
                tracker.poll();
                polish.set_loading_detail(tracker.detail());
                // Keep polling after a stall: a slow load can still finish and clear the warning.
                if !stalled && let Some(reason) = tracker.stall_reason() {
                    stalled = true;
                    tracing::warn!(port, model = %model_for_log, reason, "Splash load stalled");
                    polish.set_unavailable(reason);
                }
            }
        });

        Ok(())
    }

    /// Ensures Splash is running and responding to `/ready` within `max_wait`.
    pub async fn ensure_ready(
        &self,
        port: u16,
        model: &str,
        max_wait: Duration,
    ) -> Result<(), String> {
        self.ensure_running(port, model).await?;

        if Self::is_healthy(port).await {
            return Ok(());
        }

        let owned_gen = self.current_owned_generation(port);
        let start = Instant::now();
        while start.elapsed() < max_wait {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Some(expected_gen) = owned_gen {
                match Self::check_owned_sidecar_alive(&self.state, expected_gen) {
                    Some(false) => {
                        return Err(
                            "Splash server exited unexpectedly during startup (check splash-server.log)"
                                .to_string(),
                        );
                    }
                    None => {
                        return Err("Splash server was stopped during startup".to_string());
                    }
                    Some(true) => {}
                }
            }
            if Self::is_healthy(port).await {
                return Ok(());
            }
        }

        if Self::is_healthy(port).await {
            Ok(())
        } else {
            Err(format!(
                "Splash server did not become ready within {max_wait:?}"
            ))
        }
    }

    /// Terminates Vibo's owned Splash sidecar (if any), reclaiming unified memory.
    pub fn shutdown(&self) {
        self.shutdown_if(None);
    }

    /// Like [`Self::shutdown`], but only if the launch identified by `generation` is still the
    /// current one, so a cancelled setup run can't stop a server started after it.
    pub fn shutdown_generation(&self, generation: u64) {
        self.shutdown_if(Some(generation));
    }

    fn shutdown_if(&self, expected_gen: Option<u64>) {
        let maybe_sidecar = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if expected_gen.is_some_and(|expected| expected != guard.generation) {
                return;
            }
            // Reset under the lock so it can't overwrite the status of a newer launch.
            self.polish.reset();
            guard.generation = guard.generation.wrapping_add(1);
            guard.model = None;
            guard.port = None;
            guard.sidecar.take()
        };

        if let Some(mut sidecar) = maybe_sidecar {
            sidecar.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::polish_status::PolishStatus;
    use crate::settings::DEFAULT_SPLASH_PORT;

    #[test]
    fn serve_args_bind_loopback_disable_disk_cache_and_cap_latency_settings() {
        let args = SplashManager::serve_args(DEFAULT_SPLASH_PORT, DEFAULT_SPLASH_MODEL);
        assert!(args.windows(2).any(|w| w == ["--host", "127.0.0.1"]));
        assert!(args.windows(2).any(|w| w == ["--port", "8000"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--model", "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M"])
        );
        assert!(args.contains(&"--language-only".to_string()));
        assert!(args.contains(&"--no-webui".to_string()));
        assert!(args.windows(2).any(|w| w == ["--max-context", "8K"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--max-concurrent-requests", "1"])
        );
        assert!(args.windows(2).any(|w| w == ["--max-cache-disk", "0"]));
        assert!(args.windows(2).any(|w| w == ["--idle-release", "off"]));
        assert!(args.windows(2).any(|w| w == ["--shutdown-timeout", "0"]));
    }

    #[test]
    fn parses_splash_models_and_aliases() {
        let payload = serde_json::json!({
            "object": "list",
            "data": [
                {
                    "id": "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M",
                    "aliases": ["qwen3.6-35b", "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M"]
                },
                {"id": "mlx-community/Qwen3.6-35B-A3B-4bit"}
            ]
        });

        assert_eq!(
            SplashManager::parse_running_models(&payload),
            vec![
                "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M",
                "qwen3.6-35b",
                "mlx-community/Qwen3.6-35B-A3B-4bit",
            ]
        );
    }

    #[test]
    fn model_matches_handles_case_and_variants() {
        assert!(SplashManager::model_matches(
            "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M",
            "unsloth/qwen3.6-35b-a3b-gguf:ud-q4_k_m"
        ));
        assert!(SplashManager::model_matches(
            "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M",
            "unsloth/Qwen3.6-35B-A3B-GGUF"
        ));
        assert!(!SplashManager::model_matches(
            "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M",
            "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q2_K_XL"
        ));
        assert!(!SplashManager::model_matches(
            "mlx-community/Qwen3.6-35B-A3B-4bit",
            "mlx-community/Qwen3.8-27B-4bit"
        ));
    }

    #[test]
    fn cancelled_run_cannot_stop_a_newer_launch() {
        let dir = tempfile::tempdir().unwrap();
        let sm = SplashManager::new();
        let mut cmd = Command::new("sleep");
        cmd.arg("300");
        let sidecar =
            Sidecar::spawn("test-splash", &mut cmd, &dir.path().join("log"), None).unwrap();
        {
            let mut state = sm.state.lock().unwrap();
            state.generation = 7;
            state.sidecar = Some(sidecar);
        }
        sm.polish.begin_load(None);

        sm.shutdown_generation(6);
        assert_eq!(sm.is_generation_alive(7), Some(true));
        assert!(sm.polish.is_loading());

        sm.shutdown_generation(7);
        assert_eq!(sm.is_generation_alive(7), None);
        assert_eq!(sm.polish.status(), PolishStatus::Unknown);
    }

    #[tokio::test]
    async fn shutdown_in_async_context_is_safe() {
        let sm = SplashManager::new();
        sm.shutdown();
        sm.shutdown();
    }
}
