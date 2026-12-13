//! Local Kapitsa inference server lifecycle manager & model discovery.
//!
//! Shares Kapitsa's loopback port (`13122` by default) so an already-running Kapitsa
//! instance (for example started by Handy or manually) with a matching model is reused
//! without loading a duplicate 20+ GB model in Apple Silicon unified memory.

use crate::local::sidecar::Sidecar;
use crate::settings::{self, DEFAULT_KAPITSA_MODEL};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

static GLOBAL_KAPITSA_MANAGER: OnceLock<Arc<KapitsaManager>> = OnceLock::new();

const FALLBACK_MODELS: &[&str] = &[DEFAULT_KAPITSA_MODEL, "qwen3.8-27b"];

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

    /// Reaps any Kapitsa server left orphaned by a prior crashed Vibo process.
    pub fn reap_orphan(&self, port: u16) {
        if cfg!(test) {
            return;
        }
        self.orphan_reaped.get_or_init(|| {
            crate::local::sidecar::reap_orphan("Kapitsa", &Self::pid_file_path(), port);
        });
    }

    /// Locates the `kapitsa` CLI binary on macOS.
    pub fn find_kapitsa_binary() -> Option<PathBuf> {
        let candidates = ["/opt/homebrew/bin/kapitsa", "/usr/local/bin/kapitsa"];
        for path in candidates {
            let p = Path::new(path);
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        }

        if let Ok(output) = Command::new("which").arg("kapitsa").output()
            && output.status.success()
        {
            let s = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !s.is_empty() {
                let p = PathBuf::from(s);
                if p.is_file() {
                    return Some(p);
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

    async fn fetch_models_json(port: u16) -> Option<serde_json::Value> {
        let url = format!("http://127.0.0.1:{port}/v1/models");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(600))
            .no_proxy()
            .build()
            .ok()?;

        let resp = client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<serde_json::Value>().await.ok()
    }

    /// Queries `/v1/models` on the local Kapitsa server. Returns `Some(active_models)` if healthy.
    pub async fn fetch_running_models(port: u16) -> Option<Vec<String>> {
        let url = format!("http://127.0.0.1:{port}/v1/models");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(600))
            .no_proxy()
            .build()
            .ok()?;

        let resp = client.get(&url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }

        let models = match resp.json::<serde_json::Value>().await {
            Ok(parsed) => Self::parse_running_models(&parsed),
            Err(_) => Vec::new(),
        };
        Some(models)
    }

    pub async fn is_healthy(port: u16) -> bool {
        Self::fetch_running_models(port).await.is_some()
    }

    /// Discovers locally available Kapitsa models (from running server, `kapitsa list`, or defaults),
    /// ensuring `configured_model` is always present in the returned list.
    pub async fn list_available_models(port: u16, configured_model: &str) -> Vec<String> {
        let mut models = if let Some(json) = Self::fetch_models_json(port).await {
            Self::parse_downloaded_models(&json)
        } else {
            Vec::new()
        };

        if models.is_empty()
            && let Some(bin) = Self::find_kapitsa_binary()
            && let Ok(Ok(output)) =
                tokio::task::spawn_blocking(move || Command::new(bin).arg("list").output()).await
            && output.status.success()
        {
            models = Self::parse_kapitsa_list_output(&String::from_utf8_lossy(&output.stdout));
        }

        if models.is_empty() {
            models = FALLBACK_MODELS.iter().map(|s| (*s).to_string()).collect();
        }

        let trimmed = configured_model.trim();
        if !trimmed.is_empty() && !models.iter().any(|m| Self::model_matches(m, trimmed)) {
            models.insert(0, trimmed.to_string());
        }

        models
    }

    /// Compares a running model ID against a requested model ID (allowing `<model>:<variant>`
    /// to match the base API model name).
    pub fn model_matches(running_model: &str, requested_model: &str) -> bool {
        let running = running_model.trim();
        let requested = requested_model.trim();
        if running.eq_ignore_ascii_case(requested) {
            return true;
        }
        let running_base = running.split(':').next().unwrap_or(running);
        let requested_base = requested.split(':').next().unwrap_or(requested);
        running_base.eq_ignore_ascii_case(requested_base)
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
            "--disk-cache".to_string(),
            "0".to_string(),
        ]
    }

    /// Ensures Kapitsa is running with `model` on `port`.
    /// Reuses an externally running Kapitsa if its active model matches; otherwise spawns
    /// a Vibo-owned sidecar.
    pub async fn ensure_running(&self, port: u16, model: &str) -> Result<(), String> {
        let target_model = Self::resolve_model(model);
        self.reap_orphan(port);

        let _guard = self.spawn_lock.lock().await;

        let old_sidecar_to_stop = {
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
                        .is_some_and(|m| m.eq_ignore_ascii_case(&target_model))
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
                state.model = None;
                state.port = None;
                state.sidecar.take()
            } else {
                state.sidecar = None;
                state.model = None;
                state.port = None;
                None
            }
        };

        if let Some(mut sidecar) = old_sidecar_to_stop {
            let _ = tokio::task::spawn_blocking(move || sidecar.shutdown()).await;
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

        let spawn_gen = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.generation = state.generation.wrapping_add(1);
            state.generation
        };

        let mut command = Command::new(&kapitsa_bin);
        command.args(Self::serve_args(port, &target_model));

        let sidecar = Sidecar::spawn(
            "Kapitsa",
            &mut command,
            &Self::log_file_path(),
            Some(Self::pid_file_path()),
        )?;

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
            return Ok(());
        }

        let state_clone = Arc::clone(&self.state);
        let model_for_log = target_model.clone();
        tokio::spawn(async move {
            let start = std::time::Instant::now();
            let timeout = Duration::from_secs(60);
            while start.elapsed() < timeout {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let still_current = state_clone
                    .lock()
                    .map(|s| s.generation == spawn_gen)
                    .unwrap_or(false);
                if !still_current {
                    return;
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

        let start = std::time::Instant::now();
        while start.elapsed() < max_wait {
            tokio::time::sleep(Duration::from_millis(250)).await;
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
        let maybe_sidecar = self
            .state
            .lock()
            .map(|mut guard| {
                guard.generation = guard.generation.wrapping_add(1);
                guard.model = None;
                guard.port = None;
                guard.sidecar.take()
            })
            .unwrap_or(None);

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
