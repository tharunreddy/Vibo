//! Local Apple Silicon ASR provider backed by `BradleyFarquharson/cohere-metal`
//! (Cohere Transcribe 2.0 Nano) followed by Splash LLM post-processing.
//!
//! Architecture:
//! - Delegates raw 16 kHz `f32` PCM IPC and GPU keep-warm to [`CohereHelperManager`].
//! - Pipes the clean Cohere transcript into local Splash (or a custom OpenAI-compatible
//!   endpoint when `local_splash_base_url` is configured) with the user's rendered system
//!   prompt (expanding `{{vocabulary}}` when present) and fixed `<transcript>...</transcript>`
//!   user framing.
//! - Never waits for polishing to become available: while Splash is loading, or if it fails, the
//!   raw Cohere transcript is returned and [`PolishStatusCell`] records why for the menu bar.

use crate::asr::{AsrProvider, AsrResult, AsrSession, AsrTimings, TextCallback};
use crate::local::cohere_helper::{self, CohereHelperManager};
use crate::local::polish_status::{PolishStatus, PolishStatusCell};
use crate::local::post_process::{self, PostProcessError, PostProcessResult};
use crate::local::splash::SplashManager;
use crate::settings::{self, Settings};
use crate::telemetry;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const COHERE_MODEL_NAME: &str = "cohere-transcribe-2.0-nano";
const COHERE_DECODE_MODE: &str = "clean";
const SPLASH_READY_TIMEOUT: Duration = Duration::from_secs(45);

/// Concrete [`AsrProvider`] backed by local Cohere Transcribe 2.0 Nano (`cohere-metal`)
/// + local Splash (or custom OpenAI-compatible) LLM post-processing (always Smart Mode).
#[derive(Clone, Debug)]
pub struct CohereMetalProvider {
    model_dir: PathBuf,
    language: String,
    uses_managed_splash: bool,
    splash_port: u16,
    splash_base_url: String,
    splash_model: String,
    post_process_prompt: String,
}

impl CohereMetalProvider {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            model_dir: settings.effective_local_asr_model_dir(),
            language: settings.effective_local_asr_language().to_string(),
            uses_managed_splash: settings.uses_managed_splash(),
            splash_port: settings.effective_splash_port(),
            splash_base_url: settings.effective_splash_base_url(),
            splash_model: settings.effective_splash_model().to_string(),
            post_process_prompt: settings.render_post_process_prompt(),
        }
    }

    /// Checks whether the Cohere Metal helper binary and exported model weights are available.
    fn check_asr_prerequisites(&self) -> Result<(), String> {
        if cohere_helper::find_helper_binary().is_none() {
            return Err(
                "vibo-cohere-helper not found. Build & install with ./scripts/install-macos.sh"
                    .to_string(),
            );
        }
        if !settings::cohere_model_dir_is_ready(&self.model_dir) {
            return Err(format!(
                "Cohere Metal model missing at {}. Run ./scripts/setup-cohere-metal-model.sh",
                self.model_dir.display()
            ));
        }
        Ok(())
    }

    /// Whether speech-to-text can run, regardless of the state of polishing.
    pub fn can_transcribe(&self) -> bool {
        cohere_helper::find_helper_binary().is_some()
            && settings::cohere_model_dir_is_ready(&self.model_dir)
    }

    /// Loads Cohere (~0.1 s) without touching Splash.
    pub fn warm_asr_only(&self) {
        if self.can_transcribe() {
            CohereHelperManager::global().warm(self.model_dir.clone());
        }
    }
}

impl AsrProvider for CohereMetalProvider {
    fn id(&self) -> &'static str {
        "cohere-metal"
    }

    fn model(&self) -> &str {
        COHERE_MODEL_NAME
    }

    fn mode_label(&self) -> &'static str {
        "local-smart"
    }

    fn readiness_warning(&self) -> Option<String> {
        if cohere_helper::find_helper_binary().is_none() {
            Some("Cohere Metal helper missing".to_string())
        } else if !settings::cohere_model_dir_is_ready(&self.model_dir) {
            Some("Cohere Metal weights not downloaded".to_string())
        } else if self.uses_managed_splash && SplashManager::find_splash_binary().is_none() {
            Some("Splash server not installed".to_string())
        } else {
            None
        }
    }

    fn start_session(
        &self,
        _on_partial: TextCallback,
        _on_error: TextCallback,
    ) -> Result<Box<dyn AsrSession>, String> {
        self.check_asr_prerequisites()?;

        let helper = CohereHelperManager::global();
        // Spin up Apple Silicon GPU clocks while the user speaks.
        helper.keep_warm_start();

        // Confirm managed Splash is alive in the background while the user speaks so the
        // stop-to-paste critical path can POST /v1/chat/completions directly without a serial
        // GET /v1/models health round-trip.
        // Skipped while a launch is already in progress so it isn't interrupted.
        let polish = PolishStatusCell::global();
        if self.uses_managed_splash
            && !polish.is_loading()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let port = self.splash_port;
            let model = self.splash_model.clone();
            handle.spawn(async move {
                if let Err(err) = SplashManager::global().ensure_running(port, &model).await {
                    tracing::debug!(error = %err, "Background Splash check during recording failed");
                }
            });
        }

        Ok(Box::new(CohereMetalSession {
            helper,
            polish,
            model_dir: self.model_dir.clone(),
            language: self.language.clone(),
            uses_managed_splash: self.uses_managed_splash,
            splash_port: self.splash_port,
            splash_base_url: self.splash_base_url.clone(),
            splash_model: self.splash_model.clone(),
            post_process_prompt: self.post_process_prompt.clone(),
            pcm: Mutex::new(Vec::with_capacity(16_000 * 15)),
            pcm_capped_logged: AtomicBool::new(false),
            keep_warm_stopped: AtomicBool::new(false),
        }))
    }

    fn warm(&self) {
        self.warm_asr_only();
        if !self.uses_managed_splash || PolishStatusCell::global().is_loading() {
            return;
        }
        let port = self.splash_port;
        let model = self.splash_model.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(err) = SplashManager::global().ensure_running(port, &model).await {
                    tracing::warn!(error = %err, "Failed to warm Splash server");
                }
            });
        }
    }

    fn clear_warm(&self) {
        CohereHelperManager::global().shutdown();
        SplashManager::global().shutdown();
    }

    fn test_connection(&self) -> Pin<Box<dyn Future<Output = Result<u64, String>> + Send + '_>> {
        let model_dir = self.model_dir.clone();
        let uses_managed_splash = self.uses_managed_splash;
        let port = self.splash_port;
        let base_url = self.splash_base_url.clone();
        let model = self.splash_model.clone();
        Box::pin(async move {
            let started = Instant::now();
            CohereHelperManager::global().load(model_dir).await?;
            if uses_managed_splash {
                SplashManager::global()
                    .ensure_ready(port, &model, SPLASH_READY_TIMEOUT)
                    .await?;
            } else if !SplashManager::is_endpoint_healthy(&base_url).await {
                return Err(format!("Custom Splash endpoint unreachable: {base_url}"));
            }
            Ok(started.elapsed().as_millis() as u64)
        })
    }
}

struct CohereMetalSession {
    helper: Arc<CohereHelperManager>,
    polish: Arc<PolishStatusCell>,
    model_dir: PathBuf,
    language: String,
    uses_managed_splash: bool,
    splash_port: u16,
    splash_base_url: String,
    splash_model: String,
    post_process_prompt: String,
    pcm: Mutex<Vec<f32>>,
    pcm_capped_logged: AtomicBool,
    keep_warm_stopped: AtomicBool,
}

impl CohereMetalSession {
    fn stop_keep_warm_once(&self) {
        if !self.keep_warm_stopped.swap(true, Ordering::AcqRel) {
            self.helper.keep_warm_stop();
        }
    }

    /// Returns why polishing should be skipped right now, without ever waiting for a model load.
    async fn polish_skip_reason(&self) -> Option<&'static str> {
        let reachable = match (self.polish.status(), self.uses_managed_splash) {
            (PolishStatus::Loading(_), _) => return Some("loading"),
            (PolishStatus::Ready, _) | (PolishStatus::Unknown, false) => true,
            (_, true) => SplashManager::is_healthy(self.splash_port).await,
            (_, false) => SplashManager::is_endpoint_reachable(&self.splash_base_url).await,
        };
        (!reachable).then_some("unavailable")
    }

    /// Polishes `raw_text`, or returns why the raw transcript should be used instead.
    async fn polish(&self, raw_text: &str) -> Result<PostProcessResult, &'static str> {
        if let Some(reason) = self.polish_skip_reason().await {
            tracing::info!(
                reason,
                "Skipping post-processing; using raw Cohere transcript"
            );
            // Keep a more specific reason (e.g. a crash or stalled load) if one is already shown.
            if reason == "unavailable" && self.polish.status() == PolishStatus::Unknown {
                self.polish
                    .set_unavailable("The polishing server isn't responding");
            }
            return Err(reason);
        }

        match post_process::post_process_checked(
            &self.splash_base_url,
            &self.splash_model,
            &self.post_process_prompt,
            raw_text,
        )
        .await
        {
            Ok(polished) => {
                self.polish.set_ready();
                Ok(polished)
            }
            Err(err) => {
                let (skipped, unavailable_reason) = match &err {
                    PostProcessError::UnusableReply(_) => ("unusable_reply", None),
                    PostProcessError::Transport(_) => {
                        ("failed", Some("The polishing server isn't responding"))
                    }
                    PostProcessError::Other(_) => {
                        ("failed", Some("The polishing server returned an error"))
                    }
                };
                tracing::warn!(
                    error = %err.into_message(),
                    "Splash post-processing failed; falling back to raw Cohere transcript"
                );
                match unavailable_reason {
                    Some(reason) => self.polish.set_unavailable(reason),
                    None => self.polish.set_ready(),
                }
                Err(skipped)
            }
        }
    }
}

impl Drop for CohereMetalSession {
    fn drop(&mut self) {
        self.stop_keep_warm_once();
    }
}

impl AsrSession for CohereMetalSession {
    fn feed_pcm(&self, samples: &[f32]) -> Result<(), String> {
        let mut guard = self.pcm.lock().unwrap_or_else(|e| e.into_inner());
        let remaining = cohere_helper::MAX_COHERE_SAMPLES.saturating_sub(guard.len());
        if remaining == 0 {
            if !self.pcm_capped_logged.swap(true, Ordering::AcqRel) {
                tracing::warn!(
                    max_samples = cohere_helper::MAX_COHERE_SAMPLES,
                    "Local audio buffer reached maximum recording limit; dropping excess samples"
                );
            }
            return Ok(());
        }
        let take = samples.len().min(remaining);
        guard.extend_from_slice(&samples[..take]);
        Ok(())
    }

    fn finish(
        self: Box<Self>,
        stop_requested_at: Instant,
    ) -> Pin<Box<dyn Future<Output = Result<AsrResult, String>> + Send>> {
        Box::pin(async move {
            let samples = {
                let mut guard = self.pcm.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *guard)
            };
            let stop_to_eos_ms = telemetry::ms(stop_requested_at.elapsed());

            if samples.is_empty() {
                self.stop_keep_warm_once();
                return Ok(AsrResult {
                    text: String::new(),
                    raw_text: None,
                    timings: AsrTimings {
                        stop_to_eos_ms: Some(stop_to_eos_ms),
                        ..Default::default()
                    },
                });
            }

            let eos_started_at = Instant::now();
            self.keep_warm_stopped.store(true, Ordering::Release);
            let asr = self
                .helper
                .transcribe(
                    self.model_dir.clone(),
                    self.language.clone(),
                    COHERE_DECODE_MODE.to_string(),
                    samples,
                )
                .await?;

            let raw_text = asr.text.trim().to_string();
            if raw_text.is_empty() {
                let eos_to_final_ms = telemetry::ms(eos_started_at.elapsed());
                return Ok(AsrResult {
                    text: String::new(),
                    raw_text: None,
                    timings: AsrTimings {
                        standby_hit: asr.already_loaded,
                        stop_to_eos_ms: Some(stop_to_eos_ms),
                        eos_to_final_ms: Some(eos_to_final_ms),
                        asr_ms: Some(asr.asr_ms),
                        ..Default::default()
                    },
                });
            }

            // Local Mode polishes every transcript, unless that would mean waiting for Splash.
            let (final_text, post_process_ms, post_process_model, post_process_skipped) =
                match self.polish(&raw_text).await {
                    Ok(polished) => (
                        polished.text,
                        Some(polished.duration_ms),
                        Some(self.splash_model.clone()),
                        None,
                    ),
                    Err(skipped) => (raw_text.clone(), None, None, Some(skipped)),
                };

            let eos_to_final_ms = telemetry::ms(eos_started_at.elapsed());

            Ok(AsrResult {
                text: final_text,
                raw_text: Some(raw_text),
                timings: AsrTimings {
                    standby_hit: asr.already_loaded,
                    connect_ms: None,
                    first_partial_ms: None,
                    stop_to_eos_ms: Some(stop_to_eos_ms),
                    eos_to_final_ms: Some(eos_to_final_ms),
                    asr_ms: Some(asr.asr_ms),
                    post_process_ms,
                    post_process_model,
                    post_process_skipped,
                },
            })
        })
    }

    fn cancel(self: Box<Self>) {
        self.stop_keep_warm_once();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn make_mock_cohere_env() -> (tempfile::TempDir, PathBuf, Arc<CohereHelperManager>) {
        let dir = tempfile::tempdir().unwrap();
        let model_dir = dir.path().join("model");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("weights.bin"), b"w").unwrap();
        std::fs::write(model_dir.join("index.json"), b"{}").unwrap();
        std::fs::write(model_dir.join("vocab.json"), b"{}").unwrap();

        let helper_bin = dir.path().join("mock-cohere-helper");
        std::fs::write(
            &helper_bin,
            r#"#!/usr/bin/env python3
import json, sys

stdin = sys.stdin.buffer
while True:
    line = stdin.readline()
    if not line:
        break
    req = json.loads(line.decode("utf-8"))
    cmd = req["cmd"]
    if cmd == "quit":
        print(json.dumps({"ok": True, "loaded": False}), flush=True)
        break
    elif cmd == "transcribe":
        stdin.read(req["samples"] * 4)
        print(json.dumps({"ok": True, "already_loaded": True, "text": "um raw transcript", "asr_ms": 15.0}), flush=True)
    else:
        print(json.dumps({"ok": True}), flush=True)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&helper_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mgr = Arc::new(CohereHelperManager::with_binary_for_test(helper_bin));
        (dir, model_dir, mgr)
    }

    async fn spawn_mock_llm(status: &'static str, body: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 16_384];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn custom_base_url_post_processes_without_managed_splash() {
        let (_dir, model_dir, helper) = make_mock_cohere_env();
        let body = serde_json::json!({
            "choices": [{
                "message": {"content": "Polished transcript."},
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let base_url = spawn_mock_llm("200 OK", body).await;

        let session = Box::new(CohereMetalSession {
            helper: Arc::clone(&helper),
            polish: Arc::default(),
            model_dir,
            language: "en".into(),
            uses_managed_splash: false,
            splash_port: 1, // unused when uses_managed_splash is false
            splash_base_url: base_url,
            splash_model: "custom-model".into(),
            post_process_prompt: "Polish.".into(),
            pcm: Mutex::new(vec![0.1, 0.2, 0.3]),
            pcm_capped_logged: AtomicBool::new(false),
            keep_warm_stopped: AtomicBool::new(false),
        });

        let result = session.finish(Instant::now()).await.unwrap();
        assert_eq!(result.text, "Polished transcript.");
        assert_eq!(result.raw_text.as_deref(), Some("um raw transcript"));
        assert_eq!(result.timings.asr_ms, Some(15.0));
        assert!(result.timings.post_process_ms.is_some());
        assert_eq!(
            result.timings.post_process_model.as_deref(),
            Some("custom-model")
        );
        assert!(result.timings.eos_to_final_ms.is_some());
        helper.shutdown();
    }

    async fn spawn_mock_llm_capturing(
        status: &'static str,
        body: String,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 32_768];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let raw_req = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = tx.send(raw_req);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}/v1"), rx)
    }

    #[tokio::test]
    async fn injects_structured_vocabulary_into_splash_system_prompt() {
        let (_dir, model_dir, helper) = make_mock_cohere_env();
        let body = serde_json::json!({
            "choices": [{
                "message": {"content": "Using Splash on Vibo."},
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let (base_url, req_rx) = spawn_mock_llm_capturing("200 OK", body).await;

        let settings = Settings {
            local_splash_base_url: base_url.clone(),
            local_splash_model: "custom-model".into(),
            custom_vocabulary: vec![settings::VocabularyEntry::new(
                "Splash",
                vec!["Splat".into()],
                "Local Metal LLM server",
            )],
            ..Default::default()
        };
        let provider = CohereMetalProvider::from_settings(&settings);
        let session = Box::new(CohereMetalSession {
            helper: Arc::clone(&helper),
            polish: Arc::default(),
            model_dir,
            language: provider.language,
            uses_managed_splash: false,
            splash_port: 1,
            splash_base_url: provider.splash_base_url,
            splash_model: provider.splash_model,
            post_process_prompt: provider.post_process_prompt,
            pcm: Mutex::new(vec![0.1, 0.2]),
            pcm_capped_logged: AtomicBool::new(false),
            keep_warm_stopped: AtomicBool::new(false),
        });

        let result = session.finish(Instant::now()).await.unwrap();
        assert_eq!(result.text, "Using Splash on Vibo.");

        let raw_http = req_rx.await.unwrap();
        let json_body = raw_http.split("\r\n\r\n").nth(1).unwrap();
        let payload: serde_json::Value = serde_json::from_str(json_body).unwrap();
        let system_content = payload["messages"][0]["content"].as_str().unwrap();
        assert!(system_content.contains("<vocabulary>"));
        assert!(
            system_content
                .contains("- Splash (commonly misheard as: Splat) — Local Metal LLM server")
        );
        assert!(!system_content.contains(settings::VOCABULARY_PLACEHOLDER));

        // Without the placeholder in post_process_prompt, vocabulary is not injected.
        let no_placeholder = Settings {
            post_process_prompt: "Polish only.".into(),
            ..settings
        };
        let provider_no_placeholder = CohereMetalProvider::from_settings(&no_placeholder);
        assert_eq!(provider_no_placeholder.post_process_prompt, "Polish only.");

        helper.shutdown();
    }

    #[tokio::test]
    async fn falls_back_to_raw_transcript_when_post_process_fails() {
        let (_dir, model_dir, helper) = make_mock_cohere_env();
        let base_url =
            spawn_mock_llm("500 Internal Server Error", r#"{"error":"boom"}"#.into()).await;

        let session = Box::new(CohereMetalSession {
            helper: Arc::clone(&helper),
            polish: Arc::default(),
            model_dir,
            language: "en".into(),
            uses_managed_splash: false,
            splash_port: 1,
            splash_base_url: base_url,
            splash_model: "custom-model".into(),
            post_process_prompt: "Polish.".into(),
            pcm: Mutex::new(vec![0.1, 0.2]),
            pcm_capped_logged: AtomicBool::new(false),
            keep_warm_stopped: AtomicBool::new(false),
        });

        let result = session.finish(Instant::now()).await.unwrap();
        assert_eq!(result.text, "um raw transcript");
        assert_eq!(result.raw_text.as_deref(), Some("um raw transcript"));
        assert_eq!(result.timings.asr_ms, Some(15.0));
        assert!(result.timings.post_process_ms.is_none());
        assert!(result.timings.post_process_model.is_none());
        helper.shutdown();
    }

    fn session_with(
        helper: &Arc<CohereHelperManager>,
        model_dir: PathBuf,
        base_url: String,
        polish: &Arc<PolishStatusCell>,
    ) -> Box<CohereMetalSession> {
        Box::new(CohereMetalSession {
            helper: Arc::clone(helper),
            polish: Arc::clone(polish),
            model_dir,
            language: "en".into(),
            uses_managed_splash: false,
            splash_port: 1,
            splash_base_url: base_url,
            splash_model: "custom-model".into(),
            post_process_prompt: "Polish.".into(),
            pcm: Mutex::new(vec![0.1, 0.2]),
            pcm_capped_logged: AtomicBool::new(false),
            keep_warm_stopped: AtomicBool::new(false),
        })
    }

    #[tokio::test]
    async fn pastes_raw_transcript_without_contacting_splash_while_loading() {
        let (_dir, model_dir, helper) = make_mock_cohere_env();
        let (base_url, mut request) = spawn_mock_llm_capturing("200 OK", "{}".into()).await;
        let polish = Arc::new(PolishStatusCell::default());
        polish.begin_load(None);

        let result = session_with(&helper, model_dir, base_url, &polish)
            .finish(Instant::now())
            .await
            .unwrap();
        assert_eq!(result.text, "um raw transcript");
        assert_eq!(result.timings.post_process_skipped, Some("loading"));
        assert!(request.try_recv().is_err(), "Splash must not be contacted");
        assert_eq!(polish.status(), PolishStatus::Loading(None));
        helper.shutdown();
    }

    #[tokio::test]
    async fn failed_polish_is_reported_and_clears_once_polishing_works() {
        let (_dir, model_dir, helper) = make_mock_cohere_env();
        let polish = Arc::new(PolishStatusCell::default());
        polish.set_ready();

        // Nothing listens on the discard port, so the request fails immediately.
        let dead = "http://127.0.0.1:9/v1".to_string();
        let result = session_with(&helper, model_dir.clone(), dead.clone(), &polish)
            .finish(Instant::now())
            .await
            .unwrap();
        assert_eq!(result.text, "um raw transcript");
        assert_eq!(result.timings.post_process_skipped, Some("failed"));
        assert!(matches!(polish.status(), PolishStatus::Unavailable(_)));

        let result = session_with(&helper, model_dir.clone(), dead, &polish)
            .finish(Instant::now())
            .await
            .unwrap();
        assert_eq!(result.timings.post_process_skipped, Some("unavailable"));

        // First connection answers the reachability probe (a 404 still counts), second polishes.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let polished =
                r#"{"choices":[{"message":{"content":"Polished."},"finish_reason":"stop"}]}"#;
            for (status, body) in [("404 Not Found", "{}"), ("200 OK", polished)] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16_384];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let result = session_with(&helper, model_dir, base_url, &polish)
            .finish(Instant::now())
            .await
            .unwrap();
        assert_eq!(result.text, "Polished.");
        assert_eq!(result.timings.post_process_skipped, None);
        assert_eq!(polish.status(), PolishStatus::Ready);
        helper.shutdown();
    }

    #[tokio::test]
    async fn empty_reply_from_a_working_server_is_not_a_failure() {
        let (_dir, model_dir, helper) = make_mock_cohere_env();
        let body = r#"{"choices":[{"message":{"content":""},"finish_reason":"stop"}]}"#;
        let base_url = spawn_mock_llm("200 OK", body.into()).await;
        let polish = Arc::new(PolishStatusCell::default());

        let result = session_with(&helper, model_dir, base_url, &polish)
            .finish(Instant::now())
            .await
            .unwrap();
        assert_eq!(result.text, "um raw transcript");
        assert_eq!(result.timings.post_process_skipped, Some("unusable_reply"));
        assert_eq!(polish.status(), PolishStatus::Ready);
        helper.shutdown();
    }
}
