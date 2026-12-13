//! Local Kapitsa inference server lifecycle manager & model discovery.
//!
//! Shares Kapitsa's loopback port (`13122` by default) so an already-running Kapitsa
//! instance (for example started by Handy or manually) with a matching model is reused
//! without loading a duplicate 20+ GB model in Apple Silicon unified memory.

use crate::local::post_process::HttpClientPair;
use crate::local::sidecar::Sidecar;
use crate::settings::{self, DEFAULT_KAPITSA_MODEL};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

static GLOBAL_KAPITSA_MANAGER: OnceLock<Arc<KapitsaManager>> = OnceLock::new();

const FALLBACK_MODELS: &[&str] = &[DEFAULT_KAPITSA_MODEL, "qwen3.8-27b"];
const HEALTH_POLL_TIMEOUT: Duration = Duration::from_millis(600);
const CLI_LIST_TIMEOUT: Duration = Duration::from_secs(5);

fn health_client(base_url: &str) -> Option<&'static reqwest::Client> {
    static CLIENTS: HttpClientPair = HttpClientPair::new();
    CLIENTS
        .get_or_build(base_url, |b| b.timeout(HEALTH_POLL_TIMEOUT))
        .ok()
}

fn run_kapitsa_list_with_timeout(bin: &Path, timeout: Duration) -> Option<String> {
    let mut child = Command::new(bin)
        .arg("list")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                tracing::warn!(
                    timeout_s = timeout.as_secs(),
                    "`kapitsa list` timed out; killing"
                );
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = reader.join().ok()?;
    status
        .filter(|s| s.success())
        .map(|_| String::from_utf8_lossy(&output).into_owned())
}

#[derive(Default)]
struct ServerState {
    sidecar: Option<Sidecar>,
    model: Option<String>,
    port: Option<u16>,
    generation: u64,
}

#[derive(Default)]
pub struct KapitsaManager {
    state: Arc<Mutex<ServerState>>,
    spawn_lock: Arc<tokio::sync::Mutex<()>>,
    orphan_reaped: Arc<OnceLock<()>>,
}

impl KapitsaManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn global() -> Arc<Self> {
        Arc::clone(GLOBAL_KAPITSA_MANAGER.get_or_init(|| Arc::new(Self::new())))
    }

    fn pid_file_path() -> PathBuf {
        settings::logs_dir().join("kapitsa-server.pid")
    }

    fn log_file_path() -> PathBuf {
        settings::logs_dir().join("kapitsa-server.log")
    }

    /// Reaps any Kapitsa server left orphaned by a prior crashed or killed Vibo process.
    /// Safe to invoke at startup regardless of whether Vibo is currently in Cloud or Local Mode.
    pub fn reap_orphan_blocking(&self, port: Option<u16>) {
        if cfg!(test) {
            return;
        }
        self.orphan_reaped.get_or_init(|| {
            crate::local::sidecar::reap_orphan("Kapitsa", "kapitsa", &Self::pid_file_path(), port);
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
                crate::local::sidecar::reap_orphan("Kapitsa", "kapitsa", &pid_file, port);
            });
        })
        .await;
    }

    /// Locates the `kapitsa` CLI binary on macOS without spawning a subprocess.
    pub fn find_kapitsa_binary() -> Option<PathBuf> {
        let candidates = ["/opt/homebrew/bin/kapitsa", "/usr/local/bin/kapitsa"];
        for path in candidates {
            let p = Path::new(path);
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        }

        if let Some(path_env) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let candidate = dir.join("kapitsa");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// Extracts currently active model IDs from Kapitsa's `/v1/models` JSON response.
    fn parse_running_models(parsed: &serde_json::Value) -> Vec<String> {
        let Some(data) = parsed.get("data").and_then(|d| d.as_array()) else {
            return Vec::new();
        };

        let has_active_flag = data
            .iter()
            .any(|entry| entry.get("active").and_then(|v| v.as_bool()).is_some());

        let mut models = Vec::new();
        for entry in data {
            if has_active_flag && entry.get("active").and_then(|v| v.as_bool()) != Some(true) {
                continue;
            }
            if let Some(id) = entry.get("id").and_then(|i| i.as_str()) {
                models.push(id.to_string());
            } else if let Some(name) = entry.get("name").and_then(|n| n.as_str()) {
                models.push(name.to_string());
            }
        }
        models
    }

    /// Extracts downloaded and active model IDs from Kapitsa's `/v1/models` response.
    fn parse_downloaded_models(parsed: &serde_json::Value) -> Vec<String> {
        let Some(data) = parsed.get("data").and_then(|d| d.as_array()) else {
            return Vec::new();
        };

        let has_status_flags = data.iter().any(|entry| {
            entry.get("active").and_then(|v| v.as_bool()).is_some()
                || entry.get("downloaded").and_then(|v| v.as_bool()).is_some()
        });

        let mut active = Vec::new();
        let mut downloaded = Vec::new();
        for entry in data {
            let Some(id) = entry
                .get("id")
                .and_then(|i| i.as_str())
                .or_else(|| entry.get("name").and_then(|n| n.as_str()))
            else {
                continue;
            };
            if !has_status_flags {
                downloaded.push(id.to_string());
                continue;
            }
            let is_active = entry.get("active").and_then(|v| v.as_bool()) == Some(true);
            let is_downloaded = entry.get("downloaded").and_then(|v| v.as_bool()) == Some(true);
            if is_active {
                active.push(id.to_string());
            } else if is_downloaded {
                downloaded.push(id.to_string());
            }
        }

        let mut result = active;
        for id in downloaded {
            if !result
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&id))
            {
                result.push(id);
            }
        }
        result
    }

    /// Parses downloaded model IDs from `kapitsa list` stdout (ignoring incomplete downloads).
    fn parse_kapitsa_list_output(output: &str) -> Vec<String> {
        let mut in_local_section = false;
        let mut models = Vec::new();
        for line in output.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("Models in ") {
                in_local_section = true;
                continue;
            }
            if !in_local_section {
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with("Also available:") {
                break;
            }
            if trimmed.to_ascii_lowercase().contains("incomplete") {
                continue;
            }
            if let Some(first_token) = trimmed.split_whitespace().next()
                && !first_token.is_empty()
                && !models
                    .iter()
                    .any(|m: &String| m.eq_ignore_ascii_case(first_token))
            {
                models.push(first_token.to_string());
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

    /// Queries `/v1/models` on the local Kapitsa server. Returns `Some(active_models)` if healthy.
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

    pub async fn is_healthy(port: u16) -> bool {
        Self::fetch_running_models(port).await.is_some()
    }

    /// Verifies that an OpenAI-compatible base URL responds to `GET {base_url}/models`.
    pub async fn is_endpoint_healthy(base_url: &str) -> bool {
        Self::fetch_models_status(base_url).await.is_some()
    }

    /// Discovers available models from `{base_url}/models` (or `kapitsa list` when managing a
    /// local Kapitsa server), ensuring `configured_model` is always present in the list.
    pub async fn list_available_models(
        base_url: &str,
        managed_local: bool,
        configured_model: &str,
    ) -> Vec<String> {
        let mut models = if let Some(Some(json)) = Self::fetch_models_status(base_url).await {
            Self::parse_downloaded_models(&json)
        } else {
            Vec::new()
        };

        if models.is_empty()
            && managed_local
            && let Some(bin) = Self::find_kapitsa_binary()
            && let Ok(Some(stdout)) = tokio::task::spawn_blocking(move || {
                run_kapitsa_list_with_timeout(&bin, CLI_LIST_TIMEOUT)
            })
            .await
        {
            models = Self::parse_kapitsa_list_output(&stdout);
        }

        if models.is_empty() && managed_local {
            models = FALLBACK_MODELS.iter().map(|s| (*s).to_string()).collect();
        }

        let trimmed = configured_model.trim();
        if !trimmed.is_empty() && !models.iter().any(|m| Self::model_matches(m, trimmed)) {
            models.insert(0, trimmed.to_string());
        }

        models
    }

    /// Returns `true` if `kapitsa list` reports `model` as completely downloaded locally.
    pub fn is_model_downloaded_locally(model: &str) -> bool {
        let target = Self::resolve_model(model);
        let Some(bin) = Self::find_kapitsa_binary() else {
            return false;
        };
        let Some(stdout) = run_kapitsa_list_with_timeout(&bin, CLI_LIST_TIMEOUT) else {
            return false;
        };
        Self::parse_kapitsa_list_output(&stdout)
            .iter()
            .any(|downloaded| Self::model_matches(downloaded, &target))
    }

    /// Compares a running model ID against a requested model ID.
    /// Allows `<model>` (no explicit variant) to match `<model>:<variant>`, while keeping
    /// distinct explicit variants (e.g. `:4bit` vs `:8bit`) unequal.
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
            DEFAULT_KAPITSA_MODEL.to_string()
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
            "--slots".to_string(),
            "1".to_string(),
            "--context".to_string(),
            "8192".to_string(),
            "--profile".to_string(),
            "fast".to_string(),
            "--disk-cache".to_string(),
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

    fn current_owned_generation(&self, port: u16) -> Option<u64> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.sidecar.is_some() && guard.port == Some(port)).then_some(guard.generation)
    }

    /// Ensures Kapitsa is running with `model` on `port`.
    /// Reuses an externally running Kapitsa if its active model matches; otherwise spawns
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
                        "Kapitsa server already running with requested model"
                    );
                    return Ok(());
                }

                tracing::info!(
                    old_model = ?state.model,
                    new_model = %target_model,
                    port,
                    "Restarting owned Kapitsa server for new model/port"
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
            return Err("Kapitsa startup was superseded by shutdown".to_string());
        }

        // Reuse an already-running external Kapitsa instance (e.g. from Handy) if compatible.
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
                    "Reusing healthy Kapitsa server"
                );
                return Ok(());
            }

            let err = format!(
                "Another Kapitsa server is running on port {port} with {running_models:?}; cannot start '{target_model}'"
            );
            tracing::warn!("{err}");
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
            return Err("Kapitsa startup was superseded by shutdown".to_string());
        }

        let kapitsa_bin = Self::find_kapitsa_binary().ok_or_else(|| {
            "Kapitsa binary not found. Install Kapitsa via Homebrew (`brew install nace-ai/tap/kapitsa`)."
                .to_string()
        })?;

        tracing::info!(
            bin = %kapitsa_bin.display(),
            port,
            model = %target_model,
            "Starting Kapitsa sidecar"
        );

        let args = Self::serve_args(port, &target_model);
        let log_path = Self::log_file_path();
        let pid_path = Self::pid_file_path();
        let sidecar = tokio::task::spawn_blocking(move || {
            let mut command = Command::new(&kapitsa_bin);
            command.args(&args);
            Sidecar::spawn("Kapitsa", &mut command, &log_path, Some(pid_path))
        })
        .await
        .map_err(|e| format!("Failed to join Kapitsa spawn task: {e}"))??;

        let superseded = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.generation != spawn_gen {
                Some(sidecar)
            } else {
                state.model = Some(target_model.clone());
                state.port = Some(port);
                state.sidecar = Some(sidecar);
                None
            }
        };

        if let Some(mut sidecar) = superseded {
            let _ = tokio::task::spawn_blocking(move || sidecar.shutdown()).await;
            return Err("Kapitsa startup was superseded by shutdown".to_string());
        }

        let state_clone = Arc::clone(&self.state);
        let model_for_log = target_model.clone();
        tokio::spawn(async move {
            let start = std::time::Instant::now();
            let timeout = Duration::from_secs(60);
            while start.elapsed() < timeout {
                tokio::time::sleep(Duration::from_millis(500)).await;
                match Self::check_owned_sidecar_alive(&state_clone, spawn_gen) {
                    None => return,
                    Some(false) => {
                        tracing::warn!(
                            port,
                            model = %model_for_log,
                            "Kapitsa sidecar exited unexpectedly before becoming ready"
                        );
                        return;
                    }
                    Some(true) => {}
                }
                if Self::is_healthy(port).await {
                    tracing::info!(
                        port,
                        model = %model_for_log,
                        ready_ms = start.elapsed().as_millis() as u64,
                        "Kapitsa server became ready"
                    );
                    return;
                }
            }
            tracing::warn!(
                port,
                model = %model_for_log,
                "Kapitsa server did not become ready within 60s"
            );
        });

        Ok(())
    }

    /// Ensures Kapitsa is running and responding to `/v1/models` within `max_wait`.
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
        let start = std::time::Instant::now();
        while start.elapsed() < max_wait {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Some(expected_gen) = owned_gen {
                match Self::check_owned_sidecar_alive(&self.state, expected_gen) {
                    Some(false) => {
                        return Err(
                            "Kapitsa server exited unexpectedly during startup (check kapitsa-server.log)"
                                .to_string(),
                        );
                    }
                    None => {
                        return Err("Kapitsa server was stopped during startup".to_string());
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
                "Kapitsa server did not become ready within {max_wait:?}"
            ))
        }
    }

    /// Terminates Vibo's owned Kapitsa sidecar (if any), reclaiming unified memory.
    pub fn shutdown(&self) {
        let maybe_sidecar = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
    use crate::settings::DEFAULT_KAPITSA_PORT;

    #[test]
    fn serve_args_bind_loopback_and_disable_disk_cache() {
        let args = KapitsaManager::serve_args(DEFAULT_KAPITSA_PORT, "qwen3.6-35b-a3b");
        assert!(args.windows(2).any(|w| w == ["--host", "127.0.0.1"]));
        assert!(args.windows(2).any(|w| w == ["--port", "13122"]));
        assert!(args.windows(2).any(|w| w == ["--model", "qwen3.6-35b-a3b"]));
        assert!(args.windows(2).any(|w| w == ["--slots", "1"]));
        assert!(args.windows(2).any(|w| w == ["--context", "8192"]));
        assert!(args.windows(2).any(|w| w == ["--profile", "fast"]));
        assert!(args.windows(2).any(|w| w == ["--disk-cache", "0"]));
    }

    #[test]
    fn parses_active_and_downloaded_models_from_catalog() {
        let payload = serde_json::json!({
            "object": "list",
            "data": [
                {"id": "qwen3.6-35b-a3b", "active": true, "downloaded": true},
                {"id": "qwen3.8-27b:4bit", "active": false, "downloaded": true},
                {"id": "qwen3.5-4b:4bit", "active": false, "downloaded": false}
            ]
        });

        assert_eq!(
            KapitsaManager::parse_running_models(&payload),
            vec!["qwen3.6-35b-a3b"]
        );
        assert_eq!(
            KapitsaManager::parse_downloaded_models(&payload),
            vec!["qwen3.6-35b-a3b", "qwen3.8-27b:4bit"]
        );
    }

    #[test]
    fn parses_standard_openai_models_without_kapitsa_flags() {
        let payload = serde_json::json!({
            "object": "list",
            "data": [
                {"id": "llama-3.3-70b"},
                {"id": "qwen3-32b"}
            ]
        });
        assert_eq!(
            KapitsaManager::parse_downloaded_models(&payload),
            vec!["llama-3.3-70b", "qwen3-32b"]
        );
    }

    #[test]
    fn parses_kapitsa_list_output_and_skips_incomplete() {
        let sample = "\
Models in ~/.cache/kapitsa/models:
  qwen3.6-35b-a3b:4bit  22.07 GB  weights + MTP head + DFlash2 drafter
  qwen3.8-27b:4bit    20.17 GB  weights + MTP head + DFlash2 drafter
  qwen3.8-27b-q4       3.44 GB  incomplete: `kapitsa pull qwen3.8-27b-q4` continues it

Also available: qwen3.5-4b:4bit
";
        assert_eq!(
            KapitsaManager::parse_kapitsa_list_output(sample),
            vec!["qwen3.6-35b-a3b:4bit", "qwen3.8-27b:4bit"]
        );
    }

    #[test]
    fn model_matches_handles_case_and_variants() {
        assert!(KapitsaManager::model_matches(
            "qwen3.6-35b-a3b",
            "qwen3.6-35b-a3b"
        ));
        assert!(KapitsaManager::model_matches(
            "qwen3.6-35b-a3b",
            "qwen3.6-35b-a3b:4bit"
        ));
        assert!(KapitsaManager::model_matches(
            "qwen3.8-27b:4bit",
            "qwen3.8-27b"
        ));
        assert!(!KapitsaManager::model_matches(
            "qwen3.8-27b:4bit",
            "qwen3.8-27b:8bit"
        ));
        assert!(!KapitsaManager::model_matches(
            "qwen3.8-27b",
            "qwen3.6-35b-a3b"
        ));
    }

    #[tokio::test]
    async fn shutdown_in_async_context_is_safe() {
        let km = KapitsaManager::new();
        km.shutdown();
        km.shutdown();
    }
}
