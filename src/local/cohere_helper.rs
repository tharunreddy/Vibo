//! Persistent Swift/Metal IPC helper manager for `vibo-cohere-helper`.
//!
//! Spawns and communicates with `vibo-cohere-helper` over newline-delimited JSON headers
//! followed by raw little-endian 16 kHz `f32` PCM frames on stdin/stdout. Runs all pipe I/O
//! on a dedicated blocking worker thread (`vibo-cohere-ipc`) so async cancellations never
//! desynchronize pipe framing, and tracks the child PID atomically so IPC timeouts or shutdown
//! can force-kill and recover a wedged helper process.

use crate::settings;
use crate::telemetry;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const HELPER_LOAD_TIMEOUT: Duration = Duration::from_secs(30);
const HELPER_TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(45);
const HELPER_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// Maximum 16 kHz mono f32 samples accepted in a single local transcription (60 minutes),
/// matching `HelperMain.swift` so Rust never streams an oversized payload across stdin.
pub const MAX_COHERE_SAMPLES: usize = 16_000 * 3_600;

static GLOBAL_COHERE_HELPER: OnceLock<Arc<CohereHelperManager>> = OnceLock::new();

type BinaryFinder = Box<dyn Fn() -> Option<PathBuf> + Send + 'static>;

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
    active_pid: Arc<AtomicU32>,
    loaded_dir: Option<PathBuf>,
}

impl RunningHelper {
    fn spawn(bin: &Path, active_pid: Arc<AtomicU32>) -> Result<Self, String> {
        let log_path = settings::logs_dir().join("cohere-helper.log");
        let log_file = crate::local::sidecar::open_sidecar_log(&log_path)
            .map_err(|e| format!("Failed to open cohere-helper.log: {e}"))?;

        let mut cmd = Command::new(bin);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log_file));

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "Failed to spawn vibo-cohere-helper ({}): {e}",
                bin.display()
            )
        })?;
        let pid = child.id();
        active_pid.store(pid, Ordering::Release);
        tracing::info!(
            bin = %bin.display(),
            pid,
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
            stdin: BufWriter::with_capacity(64 * 1024, stdin),
            stdout: BufReader::new(stdout),
            active_pid,
            loaded_dir: None,
        })
    }

    fn is_alive(&mut self) -> bool {
        let alive = matches!(self.child.try_wait(), Ok(None));
        if !alive {
            let _ = self.active_pid.compare_exchange(
                self.child.id(),
                0,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
        alive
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
        let pid = self.child.id();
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
        let mut exited_cleanly = false;
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                tracing::info!(pid, "vibo-cohere-helper exited cleanly");
                exited_cleanly = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        if !exited_cleanly {
            kill_pid_force(pid);
            let _ = self.child.wait();
            tracing::warn!(pid, "Killed unresponsive vibo-cohere-helper");
        }

        let _ = self
            .active_pid
            .compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
}

#[cfg(unix)]
fn kill_pid_force(pid: u32) {
    if pid <= 1 || pid > i32::MAX as u32 {
        return;
    }
    let pgid = -(pid as libc::pid_t);
    if unsafe { libc::kill(pgid, libc::SIGKILL) } != 0 {
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
}

#[cfg(not(unix))]
fn kill_pid_force(_pid: u32) {}

pub(crate) fn write_f32_le(writer: &mut impl Write, samples: &[f32]) -> std::io::Result<()> {
    let mut chunk_buf = [0u8; 65_536];
    let floats_per_chunk = chunk_buf.len() / 4;
    for chunk in samples.chunks(floats_per_chunk) {
        let (slots, _) = chunk_buf.as_chunks_mut::<4>();
        for (dst, sample) in slots.iter_mut().zip(chunk.iter()) {
            *dst = sample.to_le_bytes();
        }
        writer.write_all(&chunk_buf[..chunk.len() * 4])?;
    }
    Ok(())
}

/// Manages the persistent `vibo-cohere-helper` Swift/Metal process via a dedicated worker thread.
pub struct CohereHelperManager {
    tx: mpsc::Sender<HelperCmd>,
    active_pid: Arc<AtomicU32>,
}

impl CohereHelperManager {
    pub fn global() -> Arc<Self> {
        Arc::clone(GLOBAL_COHERE_HELPER.get_or_init(|| Arc::new(Self::spawn_worker())))
    }

    fn spawn_worker() -> Self {
        Self::spawn_worker_with_finder(Box::new(find_helper_binary))
    }

    fn spawn_worker_with_finder(finder: BinaryFinder) -> Self {
        let (tx, rx) = mpsc::channel::<HelperCmd>();
        let active_pid = Arc::new(AtomicU32::new(0));
        let pid_for_worker = Arc::clone(&active_pid);
        std::thread::Builder::new()
            .name("vibo-cohere-ipc".to_string())
            .spawn(move || run_ipc_worker(rx, finder, pid_for_worker))
            .expect("Failed to spawn vibo-cohere-ipc worker thread");
        Self { tx, active_pid }
    }

    #[cfg(test)]
    pub(crate) fn with_binary_for_test(bin: PathBuf) -> Self {
        Self::spawn_worker_with_finder(Box::new(move || Some(bin.clone())))
    }

    fn kill_tracked_pid(&self) {
        let pid = self.active_pid.swap(0, Ordering::AcqRel);
        if pid != 0 {
            tracing::warn!(pid, "Force-killing wedged vibo-cohere-helper process");
            kill_pid_force(pid);
        }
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
        self.load_with_timeout(model_dir, HELPER_LOAD_TIMEOUT).await
    }

    async fn load_with_timeout(
        &self,
        model_dir: PathBuf,
        timeout: Duration,
    ) -> Result<f64, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(HelperCmd::Load {
                model_dir,
                reply: Some(reply_tx),
            })
            .map_err(|_| "Cohere IPC worker unavailable".to_string())?;
        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("Cohere IPC load channel closed".to_string()),
            Err(_) => {
                self.kill_tracked_pid();
                Err(format!(
                    "vibo-cohere-helper load timed out after {}s",
                    timeout.as_secs()
                ))
            }
        }
    }

    pub async fn transcribe(
        &self,
        model_dir: PathBuf,
        language: String,
        mode: String,
        samples: Vec<f32>,
    ) -> Result<TranscribeOutcome, String> {
        self.transcribe_with_timeout(
            model_dir,
            language,
            mode,
            samples,
            HELPER_TRANSCRIBE_TIMEOUT,
        )
        .await
    }

    async fn transcribe_with_timeout(
        &self,
        model_dir: PathBuf,
        language: String,
        mode: String,
        samples: Vec<f32>,
        timeout: Duration,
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
        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("Cohere IPC transcribe channel closed".to_string()),
            Err(_) => {
                self.kill_tracked_pid();
                Err(format!(
                    "vibo-cohere-helper transcription timed out after {}s",
                    timeout.as_secs()
                ))
            }
        }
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
            && done_rx.recv_timeout(Duration::from_secs(3)).is_err()
        {
            self.kill_tracked_pid();
            let _ = done_rx.recv_timeout(Duration::from_secs(1));
        }
    }
}

fn ensure_helper<'a>(
    slot: &'a mut Option<RunningHelper>,
    finder: &BinaryFinder,
    active_pid: &Arc<AtomicU32>,
) -> Result<&'a mut RunningHelper, String> {
    let needs_spawn = match slot.as_mut() {
        Some(helper) => !helper.is_alive(),
        None => true,
    };
    if needs_spawn {
        if let Some(dead) = slot.take() {
            dead.shutdown();
        }
        let bin = finder().ok_or_else(|| {
            "vibo-cohere-helper binary not found. Rebuild with `./scripts/install-macos.sh`."
                .to_string()
        })?;
        *slot = Some(RunningHelper::spawn(&bin, Arc::clone(active_pid))?);
    }
    slot.as_mut()
        .ok_or_else(|| "Failed to initialize vibo-cohere-helper".to_string())
}

fn run_ipc_worker(rx: mpsc::Receiver<HelperCmd>, finder: BinaryFinder, active_pid: Arc<AtomicU32>) {
    let mut helper: Option<RunningHelper> = None;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            HelperCmd::Load { model_dir, reply } => {
                if reply.as_ref().is_some_and(oneshot::Sender::is_closed) {
                    tracing::debug!("Skipping already-cancelled Cohere load command");
                    continue;
                }
                let res = handle_load(&mut helper, &finder, &active_pid, &model_dir);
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
                if reply.is_closed() {
                    tracing::debug!("Skipping already-cancelled Cohere transcribe command");
                    continue;
                }
                let res = handle_transcribe(
                    &mut helper,
                    &finder,
                    &active_pid,
                    &model_dir,
                    &language,
                    &mode,
                    &samples,
                );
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

fn handle_load(
    slot: &mut Option<RunningHelper>,
    finder: &BinaryFinder,
    active_pid: &Arc<AtomicU32>,
    model_dir: &Path,
) -> Result<f64, String> {
    if !settings::cohere_model_dir_is_ready(model_dir) {
        return Err(format!(
            "Cohere Metal model not found at {}. Run ./scripts/setup-cohere-metal-model.sh",
            model_dir.display()
        ));
    }
    let dir_str = model_dir.to_string_lossy().to_string();
    let helper = ensure_helper(slot, finder, active_pid)?;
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
    helper.loaded_dir = Some(model_dir.to_path_buf());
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
    finder: &BinaryFinder,
    active_pid: &Arc<AtomicU32>,
    model_dir: &Path,
    language: &str,
    mode: &str,
    samples: &[f32],
) -> Result<TranscribeOutcome, String> {
    if samples.len() > MAX_COHERE_SAMPLES {
        return Err(format!(
            "Audio recording exceeds maximum local length ({} samples)",
            MAX_COHERE_SAMPLES
        ));
    }
    let helper = ensure_helper(slot, finder, active_pid)?;
    // Skip redundant stat() syscalls when this live helper already has `model_dir` loaded.
    if helper.loaded_dir.as_deref() != Some(model_dir)
        && !settings::cohere_model_dir_is_ready(model_dir)
    {
        return Err(format!(
            "Cohere Metal model not found at {}. Run ./scripts/setup-cohere-metal-model.sh",
            model_dir.display()
        ));
    }
    let dir_str = model_dir.to_string_lossy().to_string();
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
    helper.loaded_dir = Some(model_dir.to_path_buf());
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

    #[cfg(debug_assertions)]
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn make_fake_model_dir(dir: &Path) {
        std::fs::write(dir.join("weights.bin"), b"w").unwrap();
        std::fs::write(dir.join("index.json"), b"{}").unwrap();
        std::fs::write(dir.join("vocab.json"), b"{}").unwrap();
    }

    fn write_mock_helper(dir: &Path, body: &str) -> PathBuf {
        let script = dir.join("mock-cohere-helper");
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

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

    #[tokio::test]
    async fn helper_roundtrips_pcm_and_recovers_from_crash_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let model_dir = dir.path().join("model");
        std::fs::create_dir_all(&model_dir).unwrap();
        make_fake_model_dir(&model_dir);

        let state_file = dir.path().join("state");
        let helper_bin = write_mock_helper(
            dir.path(),
            &format!(
                r#"#!/usr/bin/env python3
import json, struct, sys, time, os

state_path = {state:?}
def next_call():
    n = 0
    if os.path.exists(state_path):
        with open(state_path) as f:
            n = int(f.read().strip() or "0")
    n += 1
    with open(state_path, "w") as f:
        f.write(str(n))
    return n

stdin = sys.stdin.buffer
while True:
    line = stdin.readline()
    if not line:
        break
    req = json.loads(line.decode("utf-8"))
    cmd = req["cmd"]
    if cmd == "quit":
        print(json.dumps({{"ok": True, "loaded": False}}), flush=True)
        break
    elif cmd == "load":
        print(json.dumps({{"ok": True, "loaded": True, "already_loaded": False, "load_ms": 12.5}}), flush=True)
    elif cmd == "transcribe":
        n_samples = req["samples"]
        raw = stdin.read(n_samples * 4)
        floats = struct.unpack(f"<{{n_samples}}f", raw)
        call = next_call()
        if call == 1:
            print(json.dumps({{"ok": True, "already_loaded": True, "text": f"got {{len(floats)}} samples", "asr_ms": 14.2}}), flush=True)
        elif call == 2:
            # Simulate unexpected crash mid-request
            sys.exit(1)
        elif call == 3:
            # Simulate hung GPU kernel
            time.sleep(30)
        else:
            print(json.dumps({{"ok": True, "already_loaded": False, "text": "recovered", "asr_ms": 9.5}}), flush=True)
"#,
                state = state_file.to_string_lossy()
            ),
        );

        let mgr = CohereHelperManager::with_binary_for_test(helper_bin);
        let load_ms = mgr.load(model_dir.clone()).await.unwrap();
        assert_eq!(load_ms, 12.5);

        // 1) Normal PCM round-trip
        let out = mgr
            .transcribe(
                model_dir.clone(),
                "en".into(),
                "clean".into(),
                vec![0.25, -0.5, 0.75],
            )
            .await
            .unwrap();
        assert_eq!(out.text, "got 3 samples");
        assert_eq!(out.asr_ms, 14.2);

        // 2) Crash mid-request returns error cleanly
        let err = mgr
            .transcribe(model_dir.clone(), "en".into(), "clean".into(), vec![0.1])
            .await
            .unwrap_err();
        assert!(err.contains("exited unexpectedly"));

        // 3) Timeout force-kills wedged helper and unblocks the worker
        let err = mgr
            .transcribe_with_timeout(
                model_dir.clone(),
                "en".into(),
                "clean".into(),
                vec![0.1],
                Duration::from_millis(250),
            )
            .await
            .unwrap_err();
        assert!(err.contains("timed out"));

        // 4) Next request spawns a fresh helper and succeeds
        let recovered = mgr
            .transcribe(model_dir.clone(), "en".into(), "clean".into(), vec![0.1])
            .await
            .unwrap();
        assert_eq!(recovered.text, "recovered");

        mgr.shutdown();
    }
}
