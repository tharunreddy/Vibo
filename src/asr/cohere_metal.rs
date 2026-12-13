//! Local Apple Silicon ASR provider backed by `BradleyFarquharson/cohere-metal`
//! (Cohere Transcribe 2.0 Nano) followed by Kapitsa LLM post-processing.
//!
//! Architecture:
//! - Spawns a persistent `vibo-cohere-helper` Swift/Metal sidecar managed by a dedicated
//!   blocking IPC thread so raw 16 kHz `f32` PCM frames transfer in <0.2 ms with zero temp
//!   files and cancellation (`Esc`) never desynchronizes the stdin/stdout pipe framing.
//! - Uses `CohereTranscriber`'s GPU keep-warm loop while recording so Apple Silicon GPU
//!   clocks stay boosted and stop-to-ASR inference stays ~16 ms.
//! - Pipes the clean Cohere transcript into local Kapitsa post-processing with the user's
//!   system prompt (verbatim) and fixed `<transcript>...</transcript>` user framing,
//!   falling back to the raw Cohere transcript if Kapitsa fails or times out.

use crate::asr::{AsrProvider, AsrResult, AsrSession, AsrTimings, TextCallback};
use crate::local::kapitsa::KapitsaManager;
use crate::local::post_process;
use crate::settings::{self, Settings};
use crate::telemetry;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

pub const COHERE_MODEL_NAME: &str = "cohere-transcribe-2.0-nano";
const COHERE_DECODE_MODE: &str = "clean";
const KAPITSA_READY_TIMEOUT: Duration = Duration::from_secs(20);
const HELPER_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

static GLOBAL_COHERE_HELPER: OnceLock<Arc<CohereHelperManager>> = OnceLock::new();

#[derive(Debug, Serialize)]
struct HelperRequest<'a> {
    cmd: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_dir: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    samples: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct HelperResponse {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    loaded: Option<bool>,
    #[serde(default)]
    already_loaded: Option<bool>,
    #[serde(default)]
    load_ms: Option<f64>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    asr_ms: Option<f64>,
    #[serde(default)]
    mel_ms: Option<f64>,
    #[serde(default)]
    encoder_ms: Option<f64>,
    #[serde(default)]
    decoder_ms: Option<f64>,
    #[serde(default)]
    tokens: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct TranscribeOutcome {
    pub text: String,
    pub asr_ms: f64,
    pub already_loaded: bool,
}

enum HelperCmd {
    Load {
        model_dir: PathBuf,
        reply: Option<oneshot::Sender<Result<f64, String>>>,
    },
    KeepWarmStart,
    KeepWarmStop,
    Transcribe {
        model_dir: PathBuf,
        language: String,
        mode: String,
        samples: Vec<f32>,
        reply: oneshot::Sender<Result<TranscribeOutcome, String>>,
    },
    Shutdown {
        reply: Option<mpsc::Sender<()>>,
    },
}

struct RunningHelper {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl RunningHelper {
    fn spawn() -> Result<Self, String> {
        let bin = find_helper_binary().ok_or_else(|| {
            "vibo-cohere-helper binary not found. Rebuild with `./scripts/install-macos.sh`."
                .to_string()
        })?;

        let log_path = settings::logs_dir().join("cohere-helper.log");
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| format!("Failed to open cohere-helper.log: {e}"))?;

        let mut cmd = Command::new(&bin);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log_file));

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "Failed to spawn vibo-cohere-helper ({}): {e}",
                bin.display()
            )
        })?;
        tracing::info!(
            bin = %bin.display(),
            pid = child.id(),
            "Spawned vibo-cohere-helper"
        );

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to attach stdin to vibo-cohere-helper".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to attach stdout to vibo-cohere-helper".to_string())?;

        Ok(Self {
            child,
            stdin: BufWriter::new(stdin),
            stdout: BufReader::new(stdout),
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn send_json_and_read(
        &mut self,
        req: &HelperRequest<'_>,
        pcm: Option<&[f32]>,
    ) -> Result<HelperResponse, String> {
        let mut line = serde_json::to_string(req)
            .map_err(|e| format!("Failed to serialize helper request: {e}"))?;
        line.push('\n');

        self.stdin
            .write_all(line.as_bytes())
            .map_err(|e| format!("Failed to write request to vibo-cohere-helper: {e}"))?;

        if let Some(samples) = pcm {
            write_f32_le(&mut self.stdin, samples)
                .map_err(|e| format!("Failed to stream PCM to vibo-cohere-helper: {e}"))?;
        }

        self.stdin
            .flush()
            .map_err(|e| format!("Failed to flush vibo-cohere-helper stdin: {e}"))?;

        let mut resp_line = String::new();
        let bytes = self
            .stdout
            .read_line(&mut resp_line)
            .map_err(|e| format!("Failed to read response from vibo-cohere-helper: {e}"))?;
        if bytes == 0 {
            return Err("vibo-cohere-helper exited unexpectedly".to_string());
        }

        serde_json::from_str::<HelperResponse>(resp_line.trim())
            .map_err(|e| format!("Invalid JSON from vibo-cohere-helper: {e}"))
    }

    fn shutdown(mut self) {
        let quit_req = HelperRequest {
            cmd: "quit",
            model_dir: None,
            samples: None,
            mode: None,
            language: None,
        };
        if let Ok(line) = serde_json::to_string(&quit_req) {
            let _ = self.stdin.write_all(line.as_bytes());
            let _ = self.stdin.write_all(b"\n");
            let _ = self.stdin.flush();
        }
        drop(self.stdin);

        let deadline = Instant::now() + HELPER_SHUTDOWN_GRACE;
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                tracing::info!(pid = self.child.id(), "vibo-cohere-helper exited cleanly");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let _ = self.child.kill();
        let _ = self.child.wait();
        tracing::warn!(
            pid = self.child.id(),
            "Killed unresponsive vibo-cohere-helper"
        );
    }
}

fn write_f32_le(writer: &mut impl Write, samples: &[f32]) -> std::io::Result<()> {
    let mut chunk_buf = [0u8; 8192];
    let floats_per_chunk = chunk_buf.len() / 4;
    for chunk in samples.chunks(floats_per_chunk) {
        for (idx, sample) in chunk.iter().enumerate() {
            let bytes = sample.to_le_bytes();
            let off = idx * 4;
            chunk_buf[off..off + 4].copy_from_slice(&bytes);
        }
        writer.write_all(&chunk_buf[..chunk.len() * 4])?;
    }
    Ok(())
}

/// Manages the persistent `vibo-cohere-helper` Swift/Metal process via a dedicated worker thread.
pub struct CohereHelperManager {
    tx: mpsc::Sender<HelperCmd>,
}

impl CohereHelperManager {
    pub fn global() -> Arc<Self> {
        Arc::clone(GLOBAL_COHERE_HELPER.get_or_init(|| Arc::new(Self::spawn_worker())))
    }

    fn spawn_worker() -> Self {
        let (tx, rx) = mpsc::channel::<HelperCmd>();
        std::thread::Builder::new()
            .name("vibo-cohere-ipc".to_string())
            .spawn(move || run_ipc_worker(rx))
            .expect("Failed to spawn vibo-cohere-ipc worker thread");
        Self { tx }
    }

    pub fn warm(&self, model_dir: PathBuf) {
        let _ = self.tx.send(HelperCmd::Load {
            model_dir,
            reply: None,
        });
    }

    pub fn keep_warm_start(&self) {
        let _ = self.tx.send(HelperCmd::KeepWarmStart);
    }

    pub fn keep_warm_stop(&self) {
        let _ = self.tx.send(HelperCmd::KeepWarmStop);
    }

    pub async fn load(&self, model_dir: PathBuf) -> Result<f64, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(HelperCmd::Load {
                model_dir,
                reply: Some(reply_tx),
            })
            .map_err(|_| "Cohere IPC worker unavailable".to_string())?;
        reply_rx
            .await
            .map_err(|_| "Cohere IPC load channel closed".to_string())?
    }

    pub async fn transcribe(
        &self,
        model_dir: PathBuf,
        language: String,
        mode: String,
        samples: Vec<f32>,
    ) -> Result<TranscribeOutcome, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(HelperCmd::Transcribe {
                model_dir,
                language,
                mode,
                samples,
                reply: reply_tx,
            })
            .map_err(|_| "Cohere IPC worker unavailable".to_string())?;
        reply_rx
            .await
            .map_err(|_| "Cohere IPC transcribe channel closed".to_string())?
    }

    /// Stops the helper process synchronously so GPU memory is reclaimed on mode switch or quit.
    pub fn shutdown(&self) {
        let (done_tx, done_rx) = mpsc::channel();
        if self
            .tx
            .send(HelperCmd::Shutdown {
                reply: Some(done_tx),
            })
            .is_ok()
        {
            let _ = done_rx.recv_timeout(Duration::from_secs(3));
        }
    }
}

fn ensure_helper(slot: &mut Option<RunningHelper>) -> Result<&mut RunningHelper, String> {
    let needs_spawn = match slot.as_mut() {
        Some(helper) => !helper.is_alive(),
        None => true,
    };
    if needs_spawn {
        if let Some(dead) = slot.take() {
            dead.shutdown();
        }
        *slot = Some(RunningHelper::spawn()?);
    }
    slot.as_mut()
        .ok_or_else(|| "Failed to initialize vibo-cohere-helper".to_string())
}

fn run_ipc_worker(rx: mpsc::Receiver<HelperCmd>) {
    let mut helper: Option<RunningHelper> = None;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            HelperCmd::Load { model_dir, reply } => {
                let res = handle_load(&mut helper, &model_dir);
                if let Err(ref err) = res {
                    tracing::warn!(error = %err, dir = %model_dir.display(), "Cohere Metal load failed");
                }
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            HelperCmd::KeepWarmStart => {
                if let Some(h) = helper.as_mut()
                    && h.is_alive()
                {
                    let req = HelperRequest {
                        cmd: "keep_warm_start",
                        model_dir: None,
                        samples: None,
                        mode: None,
                        language: None,
                    };
                    if let Err(err) = h.send_json_and_read(&req, None) {
                        tracing::debug!(error = %err, "keep_warm_start failed");
                        if let Some(dead) = helper.take() {
                            dead.shutdown();
                        }
                    }
                }
            }
            HelperCmd::KeepWarmStop => {
                if let Some(h) = helper.as_mut()
                    && h.is_alive()
                {
                    let req = HelperRequest {
                        cmd: "keep_warm_stop",
                        model_dir: None,
                        samples: None,
                        mode: None,
                        language: None,
                    };
                    if let Err(err) = h.send_json_and_read(&req, None) {
                        tracing::debug!(error = %err, "keep_warm_stop failed");
                        if let Some(dead) = helper.take() {
                            dead.shutdown();
                        }
                    }
                }
            }
            HelperCmd::Transcribe {
                model_dir,
                language,
                mode,
                samples,
                reply,
            } => {
                let res = handle_transcribe(&mut helper, &model_dir, &language, &mode, &samples);
                let _ = reply.send(res);
            }
            HelperCmd::Shutdown { reply } => {
                if let Some(h) = helper.take() {
                    h.shutdown();
                }
                if let Some(tx) = reply {
                    let _ = tx.send(());
                }
            }
        }
    }

    if let Some(h) = helper.take() {
        h.shutdown();
    }
}

fn handle_load(slot: &mut Option<RunningHelper>, model_dir: &Path) -> Result<f64, String> {
    if !settings::cohere_model_dir_is_ready(model_dir) {
        return Err(format!(
            "Cohere Metal model not found at {}. Run ./scripts/setup-cohere-metal-model.sh",
            model_dir.display()
        ));
    }
    let dir_str = model_dir.to_string_lossy().to_string();
    let helper = ensure_helper(slot)?;
    let req = HelperRequest {
        cmd: "load",
        model_dir: Some(&dir_str),
        samples: None,
        mode: None,
        language: None,
    };
    let resp = match helper.send_json_and_read(&req, None) {
        Ok(r) => r,
        Err(err) => {
            if let Some(dead) = slot.take() {
                dead.shutdown();
            }
            return Err(err);
        }
    };
    if !resp.ok {
        return Err(resp
            .error
            .unwrap_or_else(|| "Cohere Metal load failed".to_string()));
    }
    let load_ms = resp.load_ms.unwrap_or(0.0);
    if resp.already_loaded != Some(true) {
        tracing::info!(
            load_ms,
            loaded = ?resp.loaded,
            dir = %model_dir.display(),
            "Cohere Metal model ready"
        );
    }
    Ok(load_ms)
}

fn handle_transcribe(
    slot: &mut Option<RunningHelper>,
    model_dir: &Path,
    language: &str,
    mode: &str,
    samples: &[f32],
) -> Result<TranscribeOutcome, String> {
    if !settings::cohere_model_dir_is_ready(model_dir) {
        return Err(format!(
            "Cohere Metal model not found at {}. Run ./scripts/setup-cohere-metal-model.sh",
            model_dir.display()
        ));
    }
    let dir_str = model_dir.to_string_lossy().to_string();
    let helper = ensure_helper(slot)?;
    let req = HelperRequest {
        cmd: "transcribe",
        model_dir: Some(&dir_str),
        samples: Some(samples.len()),
        mode: Some(mode),
        language: Some(language),
    };
    let started = Instant::now();
    let resp = match helper.send_json_and_read(&req, Some(samples)) {
        Ok(r) => r,
        Err(err) => {
            if let Some(dead) = slot.take() {
                dead.shutdown();
            }
            return Err(err);
        }
    };
    if !resp.ok {
        return Err(resp
            .error
            .unwrap_or_else(|| "Cohere Metal transcription failed".to_string()));
    }
    let wall_ms = telemetry::ms(started.elapsed());
    let asr_ms = resp
        .asr_ms
        .map(|v| (v * 10.0).round() / 10.0)
        .unwrap_or(wall_ms);

    tracing::debug!(
        asr_ms,
        mel_ms = ?resp.mel_ms,
        encoder_ms = ?resp.encoder_ms,
        decoder_ms = ?resp.decoder_ms,
        tokens = ?resp.tokens,
        already_loaded = ?resp.already_loaded,
        "Cohere Metal transcription finished"
    );

    Ok(TranscribeOutcome {
        text: resp.text.unwrap_or_default(),
        asr_ms,
        already_loaded: resp.already_loaded.unwrap_or(false),
    })
}

/// Locates the `vibo-cohere-helper` binary (env override → app bundle → sibling → dev build).
pub fn find_helper_binary() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("VIBO_COHERE_HELPER") {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Some(p);
        }
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let candidates = [
            exe_dir
                .join("..")
                .join("Helpers")
                .join("cohere-metal")
                .join("vibo-cohere-helper"),
            exe_dir.join("vibo-cohere-helper"),
        ];
        for candidate in candidates {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        let dev_candidates = [
            cwd.join("swift/vibo-cohere-helper/.build/out/Products/Release/vibo-cohere-helper"),
            cwd.join("swift/vibo-cohere-helper/.build/release/vibo-cohere-helper"),
            cwd.join("swift/vibo-cohere-helper/.build/out/Products/Debug/vibo-cohere-helper"),
            cwd.join("swift/vibo-cohere-helper/.build/debug/vibo-cohere-helper"),
        ];
        for candidate in dev_candidates {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Concrete [`AsrProvider`] backed by local Cohere Transcribe 2.0 Nano (`cohere-metal`)
/// + local Kapitsa LLM post-processing (always Smart Mode).
#[derive(Clone, Debug)]
pub struct CohereMetalProvider {
    model_dir: PathBuf,
    language: String,
    kapitsa_port: u16,
    kapitsa_base_url: String,
    kapitsa_model: String,
    post_process_prompt: String,
}

impl CohereMetalProvider {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            model_dir: settings.effective_local_asr_model_dir(),
            language: settings.effective_local_asr_language().to_string(),
            kapitsa_port: settings.effective_kapitsa_port(),
            kapitsa_base_url: settings.effective_kapitsa_base_url(),
            kapitsa_model: settings.effective_kapitsa_model().to_string(),
            post_process_prompt: settings.effective_post_process_prompt().to_string(),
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

    fn start_session(
        &self,
        _on_partial: TextCallback,
        _on_error: TextCallback,
    ) -> Result<Box<dyn AsrSession>, String> {
        if find_helper_binary().is_none() {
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

        // Spin up Apple Silicon GPU clocks while the user speaks.
        CohereHelperManager::global().keep_warm_start();

        Ok(Box::new(CohereMetalSession {
            model_dir: self.model_dir.clone(),
            language: self.language.clone(),
            kapitsa_port: self.kapitsa_port,
            kapitsa_base_url: self.kapitsa_base_url.clone(),
            kapitsa_model: self.kapitsa_model.clone(),
            post_process_prompt: self.post_process_prompt.clone(),
            pcm: Mutex::new(Vec::with_capacity(16_000 * 15)),
        }))
    }

    fn warm(&self) {
        if find_helper_binary().is_some() && settings::cohere_model_dir_is_ready(&self.model_dir) {
            CohereHelperManager::global().warm(self.model_dir.clone());
        }
        let port = self.kapitsa_port;
        let model = self.kapitsa_model.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(err) = KapitsaManager::global().ensure_running(port, &model).await {
                    tracing::warn!(error = %err, "Failed to warm Kapitsa server");
                }
            });
        }
    }

    fn clear_warm(&self) {
        CohereHelperManager::global().shutdown();
        KapitsaManager::global().shutdown();
    }

    fn test_connection(&self) -> Pin<Box<dyn Future<Output = Result<u64, String>> + Send + '_>> {
        let model_dir = self.model_dir.clone();
        let port = self.kapitsa_port;
        let model = self.kapitsa_model.clone();
        Box::pin(async move {
            let started = Instant::now();
            CohereHelperManager::global().load(model_dir).await?;
            KapitsaManager::global()
                .ensure_ready(port, &model, KAPITSA_READY_TIMEOUT)
                .await?;
            Ok(started.elapsed().as_millis() as u64)
        })
    }
}

struct CohereMetalSession {
    model_dir: PathBuf,
    language: String,
    kapitsa_port: u16,
    kapitsa_base_url: String,
    kapitsa_model: String,
    post_process_prompt: String,
    pcm: Mutex<Vec<f32>>,
}

impl AsrSession for CohereMetalSession {
    fn feed_pcm(&self, samples: &[f32]) -> Result<(), String> {
        let mut guard = self.pcm.lock().unwrap_or_else(|e| e.into_inner());
        guard.extend_from_slice(samples);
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
                CohereHelperManager::global().keep_warm_stop();
                return Ok(AsrResult {
                    text: String::new(),
                    timings: AsrTimings {
                        stop_to_eos_ms: Some(stop_to_eos_ms),
                        ..Default::default()
                    },
                });
            }

            let asr = CohereHelperManager::global()
                .transcribe(
                    self.model_dir,
                    self.language,
                    COHERE_DECODE_MODE.to_string(),
                    samples,
                )
                .await?;

            let raw_text = asr.text.trim().to_string();
            if raw_text.is_empty() {
                return Ok(AsrResult {
                    text: String::new(),
                    timings: AsrTimings {
                        standby_hit: asr.already_loaded,
                        stop_to_eos_ms: Some(stop_to_eos_ms),
                        eos_to_final_ms: Some(asr.asr_ms),
                        asr_ms: Some(asr.asr_ms),
                        ..Default::default()
                    },
                });
            }

            // Always run Kapitsa post-processing in Local Mode (Smart Mode is always on).
            // If Kapitsa is unavailable or fails, fall back gracefully to the raw Cohere text.
            let (final_text, post_process_ms, post_process_model) = match KapitsaManager::global()
                .ensure_ready(
                    self.kapitsa_port,
                    &self.kapitsa_model,
                    KAPITSA_READY_TIMEOUT,
                )
                .await
            {
                Ok(()) => match post_process::post_process(
                    &self.kapitsa_base_url,
                    &self.kapitsa_model,
                    &self.post_process_prompt,
                    &raw_text,
                )
                .await
                {
                    Ok(polished) => (
                        polished.text,
                        Some(polished.duration_ms),
                        Some(self.kapitsa_model.clone()),
                    ),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "Kapitsa post-processing failed; falling back to raw Cohere transcript"
                        );
                        (raw_text, None, None)
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Kapitsa server unavailable; falling back to raw Cohere transcript"
                    );
                    (raw_text, None, None)
                }
            };

            let eos_to_final_ms =
                (((asr.asr_ms + post_process_ms.unwrap_or(0.0)) * 10.0).round()) / 10.0;

            Ok(AsrResult {
                text: final_text,
                timings: AsrTimings {
                    standby_hit: asr.already_loaded,
                    connect_ms: None,
                    first_partial_ms: None,
                    stop_to_eos_ms: Some(stop_to_eos_ms),
                    eos_to_final_ms: Some(eos_to_final_ms),
                    asr_ms: Some(asr.asr_ms),
                    post_process_ms,
                    post_process_model,
                },
            })
        })
    }

    fn cancel(self: Box<Self>) {
        CohereHelperManager::global().keep_warm_stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_helper_request_and_parses_response() {
        let req = HelperRequest {
            cmd: "transcribe",
            model_dir: Some("/tmp/nano"),
            samples: Some(16_000),
            mode: Some("clean"),
            language: Some("en"),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["cmd"], "transcribe");
        assert_eq!(json["samples"], 16_000);
        assert_eq!(json["mode"], "clean");
        assert_eq!(json["language"], "en");

        let resp: HelperResponse = serde_json::from_str(
            r#"{"ok":true,"already_loaded":true,"text":"Hello world.","asr_ms":16.4,"mel_ms":1.1,"encoder_ms":7.2,"decoder_ms":8.1,"tokens":4}"#,
        )
        .unwrap();
        assert!(resp.ok);
        assert_eq!(resp.already_loaded, Some(true));
        assert_eq!(resp.text.as_deref(), Some("Hello world."));
        assert_eq!(resp.asr_ms, Some(16.4));
    }

    #[test]
    fn streams_little_endian_f32_samples_accurately() {
        let samples = vec![0.0_f32, -0.5_f32, 0.25_f32, 1.0_f32];
        let mut out = Vec::new();
        write_f32_le(&mut out, &samples).unwrap();
        assert_eq!(out.len(), 16);
        let (chunks, remainder) = out.as_chunks::<4>();
        assert!(remainder.is_empty());
        let decoded: Vec<f32> = chunks.iter().map(|c| f32::from_le_bytes(*c)).collect();
        assert_eq!(decoded, samples);
    }
}
