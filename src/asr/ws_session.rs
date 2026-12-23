//! Provider-neutral WebSocket streaming session for cloud speech-to-text.
//!
//! Owns one WebSocket task: uploads queued 16 kHz PCM16LE frames at a bounded rate,
//! coalesces small mic chunks, forwards partial text, instruments per-phase latency
//! milestones, and returns the finalized transcript as soon as the server delivers it.

use crate::asr::{AsrResult, AsrSession, AsrTimings, TextCallback};
use crate::telemetry::ms;
use futures_util::{SinkExt, StreamExt};
use std::cell::Cell;
use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::BuildHasher;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{AbortHandle, JoinError, JoinHandle};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT_RETRY_DELAY: Duration = Duration::from_millis(50);
const CONNECT_ERROR_RETRY_DELAY: Duration = Duration::from_millis(250);
const CONNECT_RETRY_JITTER_MS: u64 = 300;
const MAX_CONNECT_ATTEMPTS: usize = 5;
const MIN_ATTEMPT_WINDOW: Duration = Duration::from_millis(250);
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(15);
const CLOSE_AFTER_FINAL_TIMEOUT: Duration = Duration::from_secs(5);
const PCM_BYTES_PER_SECOND: f64 = 32_000.0;

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Converts 16 kHz mono f32 samples (-1.0..=1.0) into signed PCM16LE bytes.
pub fn f32_to_pcm16_le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clamped = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}

#[derive(Debug, PartialEq)]
pub enum ProtocolEvent {
    Ignore,
    Partial(String),
    Final(String),
}

pub trait WsProtocol: Send + 'static {
    const NAME: &'static str;
    const MAX_AUDIO_LEAD: Duration;
    const CATCH_UP_RATE: f64;
    const IDLE_TIMEOUT: Duration;
    const MAX_AUDIO_FRAME_BYTES: usize;
    const TARGET_AUDIO_FRAME_BYTES: usize = 0;
    const MAX_COALESCE_WAIT: Duration = Duration::from_millis(120);
    const CLIENT_CLOSES_AFTER_FINAL: bool;
    const BINARY_JSON_MESSAGES: bool = false;
    /// Optional shorter finalization timeout after end-of-stream when no speech
    /// (neither interim partial nor committed transcript) has been observed.
    /// When this fires, the session resolves cleanly with an empty transcript.
    const NO_SPEECH_FINALIZE_TIMEOUT: Option<Duration> = None;

    fn audio_messages(&self, pcm16_le: Vec<u8>) -> Vec<Message> {
        chunk_binary_audio(pcm16_le, Self::MAX_AUDIO_FRAME_BYTES)
    }

    fn finish_messages(&self) -> Vec<Message>;
    fn on_text(&mut self, text: &str, ended: bool) -> Result<ProtocolEvent, String>;
    fn on_close(&mut self, frame: Option<CloseFrame>, ended: bool) -> Result<String, String>;

    /// Returns true if the protocol has already observed any non-empty transcript text.
    fn has_transcript(&self) -> bool {
        false
    }
}

pub struct ConnectedSession<P> {
    pub socket: Socket,
    pub protocol: P,
    pub standby_hit: bool,
}

enum StreamCommand {
    Audio(Vec<u8>),
    Finish(tokio::time::Instant),
}

enum PendingWrite {
    Audio(Vec<u8>),
    Finish(tokio::time::Instant),
    /// Trailing coalesced audio + end-of-stream batched into a single WebSocket/TLS flush.
    AudioAndFinish(Vec<u8>, tokio::time::Instant),
}

struct Pacer {
    start: tokio::time::Instant,
    sent: Duration,
    free_at: tokio::time::Instant,
    max_lead: Duration,
    catch_up_rate: f64,
}

impl Pacer {
    fn new(start: tokio::time::Instant, max_lead: Duration, catch_up_rate: f64) -> Self {
        Self {
            start,
            sent: Duration::ZERO,
            free_at: start,
            max_lead,
            catch_up_rate,
        }
    }

    fn reserve(&mut self, now: tokio::time::Instant, audio: Duration) -> tokio::time::Instant {
        self.sent += audio;
        let at = (self.start + self.sent.saturating_sub(self.max_lead))
            .max(self.free_at)
            .max(now);
        self.free_at = at + audio.div_f64(self.catch_up_rate);
        at
    }
}

thread_local! {
    /// The [`CallbackGate`] whose callback is running on this thread, if any.
    static ACTIVE_GATE: Cell<*const CallbackGate> = const { Cell::new(std::ptr::null()) };
}

/// Serializes session callbacks against cancellation.
///
/// Once [`disable`](Self::disable) returns, no callback is running on another thread and
/// none will start. A callback may cancel its own session: `disable` called from inside
/// [`run`](Self::run) on the same thread returns immediately instead of deadlocking.
pub(crate) struct CallbackGate {
    enabled: AtomicBool,
    in_flight: Mutex<()>,
}

impl CallbackGate {
    pub(crate) fn new() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            in_flight: Mutex::new(()),
        }
    }

    /// Runs `callback` unless the gate has been disabled.
    pub(crate) fn run(&self, callback: impl FnOnce()) {
        let _in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        struct Restore(*const CallbackGate);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE_GATE.with(|active| active.set(self.0));
            }
        }
        let _restore = Restore(ACTIVE_GATE.with(|active| active.replace(self)));
        callback();
    }

    /// Stops future callbacks and waits for one running on another thread to finish.
    pub(crate) fn disable(&self) {
        self.enabled.store(false, Ordering::Release);
        if ACTIVE_GATE.with(|active| std::ptr::eq(active.get(), self)) {
            // Called from inside this gate's own callback: the lock is already held here.
            return;
        }
        drop(self.in_flight.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

#[derive(Clone)]
pub struct SessionControl {
    callbacks: Arc<CallbackGate>,
    abort: AbortHandle,
}

impl SessionControl {
    pub fn cancel(&self) {
        self.disable_callbacks();
        self.abort.abort();
    }

    fn disable_callbacks(&self) {
        self.callbacks.disable();
    }
}

pub struct WsStreamSession {
    name: &'static str,
    tx: mpsc::UnboundedSender<StreamCommand>,
    task: JoinHandle<Result<AsrResult, String>>,
    control: SessionControl,
    final_rx: oneshot::Receiver<AsrResult>,
    detached: bool,
}

enum Finished {
    Final(AsrResult),
    Task(Result<Result<AsrResult, String>, JoinError>),
}

impl WsStreamSession {
    pub fn spawn<P, F>(
        connect: F,
        secret: String,
        on_partial: TextCallback,
        on_error: TextCallback,
    ) -> Self
    where
        P: WsProtocol,
        F: Future<Output = Result<ConnectedSession<P>, String>> + Send + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let (final_tx, final_rx) = oneshot::channel();
        let callbacks = Arc::new(CallbackGate::new());
        let enabled = Arc::clone(&callbacks);
        let task = tokio::spawn(async move {
            let mut final_tx = Some(final_tx);
            let result = async {
                let connect_start = Instant::now();
                let connected = connect.await?;
                let connect_ms = ms(connect_start.elapsed());
                tracing::info!(
                    provider = P::NAME,
                    standby_hit = connected.standby_hit,
                    connect_ms,
                    "WebSocket ASR session ready"
                );
                let mut timings = AsrTimings {
                    standby_hit: connected.standby_hit,
                    connect_ms: Some(connect_ms),
                    ..Default::default()
                };
                run_stream(
                    connected.socket,
                    connected.protocol,
                    rx,
                    &enabled,
                    on_partial,
                    P::IDLE_TIMEOUT,
                    &mut timings,
                    &mut final_tx,
                )
                .await
            }
            .await
            .map_err(|e: String| redact(e, &secret));

            if final_tx.is_none() {
                if let Err(error) = &result {
                    tracing::warn!(
                        provider = P::NAME,
                        error = %error,
                        "Session failed after final transcript was already delivered"
                    );
                }
                return result;
            }
            if let Err(error) = &result {
                enabled.run(|| on_error(error.clone()));
            }
            result
        });
        let control = SessionControl {
            callbacks,
            abort: task.abort_handle(),
        };
        Self {
            name: P::NAME,
            tx,
            task,
            control,
            final_rx,
            detached: false,
        }
    }

    pub async fn finish_with_timeout(
        mut self,
        stop_requested_at: Instant,
        timeout: Duration,
    ) -> Result<AsrResult, String> {
        let _ = self
            .tx
            .send(StreamCommand::Finish(tokio::time::Instant::from_std(
                stop_requested_at,
            )));
        let finished = tokio::time::timeout(timeout, async {
            tokio::select! {
                biased;
                Ok(res) = &mut self.final_rx => Finished::Final(res),
                joined = &mut self.task => Finished::Task(joined),
            }
        })
        .await;

        let result = match finished {
            Ok(Finished::Final(res)) => {
                self.control.disable_callbacks();
                self.detached = true;
                return Ok(res);
            }
            Ok(Finished::Task(Ok(result))) => result,
            Ok(Finished::Task(Err(_))) => Err(format!(
                "{} stream was cancelled or terminated unexpectedly",
                self.name
            )),
            Err(_) => {
                self.control.cancel();
                let _ = (&mut self.task).await;
                Err(format!(
                    "Timed out waiting for {} final transcript",
                    self.name
                ))
            }
        };
        self.control.cancel();
        result
    }
}

impl AsrSession for WsStreamSession {
    fn feed_pcm(&self, samples: &[f32]) -> Result<(), String> {
        self.tx
            .send(StreamCommand::Audio(f32_to_pcm16_le(samples)))
            .map_err(|_| format!("{} stream is no longer accepting audio", self.name))
    }

    fn finish(
        self: Box<Self>,
        stop_requested_at: Instant,
    ) -> Pin<Box<dyn Future<Output = Result<AsrResult, String>> + Send>> {
        Box::pin(async move {
            self.finish_with_timeout(stop_requested_at, FINALIZE_TIMEOUT)
                .await
        })
    }

    fn cancel(self: Box<Self>) {
        self.control.cancel();
    }
}

impl Drop for WsStreamSession {
    fn drop(&mut self) {
        if !self.detached {
            self.control.cancel();
        }
    }
}

pub fn redact(error: String, secret: &str) -> String {
    let secret = secret.trim();
    let redacted = if secret.is_empty() {
        error
    } else {
        error.replace(secret, "[REDACTED]")
    };
    redact_query_credentials(&redacted)
}

fn redact_query_credentials(input: &str) -> String {
    let mut out = input.to_string();
    for param in ["key=", "access_token="] {
        let mut search_from = 0;
        while let Some(rel) = out[search_from..].find(param) {
            let param_start = search_from + rel;
            let preceded_by_query =
                param_start > 0 && matches!(out.as_bytes()[param_start - 1], b'?' | b'&');
            let val_start = param_start + param.len();
            if !preceded_by_query {
                search_from = val_start;
                continue;
            }
            let val_end = out[val_start..]
                .find(|c: char| {
                    matches!(c, '&' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ')' | '>')
                })
                .map_or(out.len(), |offset| val_start + offset);
            out.replace_range(val_start..val_end, "[REDACTED]");
            search_from = val_start + "[REDACTED]".len();
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ConnectError {
    Retryable(String),
    Fatal(String),
}

pub(crate) fn is_retryable_ws_error(error: &WsError) -> bool {
    match error {
        WsError::Http(response) => {
            response.status().is_server_error() || response.status() == StatusCode::REQUEST_TIMEOUT
        }
        WsError::Io(_)
        | WsError::Tls(_)
        | WsError::ConnectionClosed
        | WsError::AlreadyClosed
        | WsError::Protocol(_) => true,
        _ => false,
    }
}

fn jitter_duration(max_ms: u64) -> Duration {
    if max_ms == 0 {
        return Duration::ZERO;
    }
    let sample = RandomState::new().hash_one(Instant::now());
    Duration::from_millis(sample % (max_ms + 1))
}

/// Per-attempt connect budget: doubles from [`CONNECT_ATTEMPT_TIMEOUT`] (2 s, 4 s, 8 s, …)
/// so a link whose full handshake takes longer than 2 s still connects on a retry instead
/// of timing out on every attempt. Callers cap it by what remains of [`CONNECTION_TIMEOUT`].
fn attempt_timeout(attempt: usize) -> Duration {
    let doublings = attempt.saturating_sub(1).min(8) as u32;
    CONNECT_ATTEMPT_TIMEOUT
        .saturating_mul(1 << doublings)
        .min(CONNECTION_TIMEOUT)
}

pub(crate) async fn connect_with_retry<T, F, Fut>(
    name: &'static str,
    secret: &str,
    timeout_message: &str,
    mut attempt_fn: F,
) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ConnectError>>,
{
    let max_attempts = MAX_CONNECT_ATTEMPTS.max(1);
    let deadline = tokio::time::Instant::now() + CONNECTION_TIMEOUT;
    let min_window = MIN_ATTEMPT_WINDOW.min(CONNECT_ATTEMPT_TIMEOUT);
    let mut last_error: Option<String> = None;

    for attempt in 1..=max_attempts {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            break;
        };
        if attempt > 1 && remaining < min_window {
            break;
        }
        let budget = remaining.min(attempt_timeout(attempt));
        let retry_delay = match tokio::time::timeout(budget, attempt_fn()).await {
            Ok(Ok(value)) => {
                if attempt > 1 {
                    tracing::info!(provider = name, attempt, "Connected on retry");
                }
                return Ok(value);
            }
            Ok(Err(ConnectError::Fatal(error))) => return Err(redact(error, secret)),
            Ok(Err(ConnectError::Retryable(error))) => {
                let error = redact(error, secret);
                let backoff = CONNECT_ERROR_RETRY_DELAY
                    .saturating_mul(attempt as u32)
                    .min(CONNECT_ATTEMPT_TIMEOUT)
                    + jitter_duration(CONNECT_RETRY_JITTER_MS);
                if attempt < max_attempts {
                    tracing::warn!(
                        provider = name,
                        attempt,
                        max_attempts,
                        error = %error,
                        retry_ms = backoff.as_millis() as u64,
                        "Connect attempt failed; retrying"
                    );
                }
                last_error = Some(error);
                backoff
            }
            Err(_) => {
                let pause = CONNECT_TIMEOUT_RETRY_DELAY + jitter_duration(CONNECT_RETRY_JITTER_MS);
                if attempt < max_attempts {
                    tracing::warn!(
                        provider = name,
                        attempt,
                        max_attempts,
                        timeout_ms = budget.as_millis() as u64,
                        retry_ms = pause.as_millis() as u64,
                        "Connect attempt timed out; retrying"
                    );
                }
                last_error = None;
                pause
            }
        };

        if attempt == max_attempts {
            break;
        }
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            break;
        };
        if remaining <= retry_delay + min_window {
            break;
        }
        tokio::time::sleep(retry_delay).await;
    }

    Err(redact(
        last_error.unwrap_or_else(|| timeout_message.to_string()),
        secret,
    ))
}

fn chunk_binary_audio(bytes: Vec<u8>, max_bytes: usize) -> Vec<Message> {
    if bytes.is_empty() {
        return Vec::new();
    }
    if bytes.len() <= max_bytes {
        return vec![Message::Binary(bytes.into())];
    }
    bytes
        .chunks(max_bytes.max(1))
        .map(|chunk| Message::Binary(chunk.to_vec().into()))
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn handle_protocol_text<P: WsProtocol>(
    protocol: &mut P,
    text: &str,
    ended: bool,
    enabled: &CallbackGate,
    on_partial: &TextCallback,
    timings: &mut AsrTimings,
    first_audio_sent_at: Option<tokio::time::Instant>,
    saw_speech: &mut bool,
    final_tx: &mut Option<oneshot::Sender<AsrResult>>,
    delivered_at: &mut Option<tokio::time::Instant>,
    finish_timing: Option<(tokio::time::Instant, tokio::time::Instant)>,
    audio_sent: Duration,
    write: &mut futures_util::stream::SplitSink<Socket, Message>,
) -> Result<Option<AsrResult>, String> {
    let name = P::NAME;
    match protocol.on_text(text, ended)? {
        ProtocolEvent::Ignore => Ok(None),
        ProtocolEvent::Partial(text) => {
            if !text.trim().is_empty() {
                *saw_speech = true;
            }
            if timings.first_partial_ms.is_none()
                && let Some(sent_at) = first_audio_sent_at
            {
                timings.first_partial_ms = Some(ms(sent_at.elapsed()));
            }
            if delivered_at.is_none() {
                enabled.run(|| on_partial(text));
            }
            Ok(None)
        }
        ProtocolEvent::Final(text) => {
            if ended {
                let now = tokio::time::Instant::now();
                if let Some((requested, end_sent)) = finish_timing {
                    timings.stop_to_eos_ms =
                        Some(ms(end_sent.saturating_duration_since(requested)));
                    timings.eos_to_final_ms = Some(ms(now.saturating_duration_since(end_sent)));
                    tracing::debug!(
                        provider = name,
                        audio_secs = audio_sent.as_secs_f64(),
                        stop_to_eos_ms = ?timings.stop_to_eos_ms,
                        eos_to_final_ms = ?timings.eos_to_final_ms,
                        "Final transcript received"
                    );
                }
                let result = AsrResult {
                    text,
                    raw_text: None,
                    timings: timings.clone(),
                };
                if let Some(tx) = final_tx.take()
                    && tx.send(result.clone()).is_ok()
                {
                    *delivered_at = Some(now);
                }
                if P::CLIENT_CLOSES_AFTER_FINAL {
                    let _ = tokio::time::timeout(
                        CLOSE_AFTER_FINAL_TIMEOUT,
                        write.send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Normal,
                            reason: "".into(),
                        }))),
                    )
                    .await;
                    return Ok(Some(result));
                }
            }
            Ok(None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_stream<P: WsProtocol>(
    socket: Socket,
    mut protocol: P,
    mut rx: mpsc::UnboundedReceiver<StreamCommand>,
    enabled: &CallbackGate,
    on_partial: TextCallback,
    idle_timeout: Duration,
    timings: &mut AsrTimings,
    final_tx: &mut Option<oneshot::Sender<AsrResult>>,
) -> Result<AsrResult, String> {
    let name = P::NAME;
    let (mut write, mut read) = socket.split();
    let mut ended = false;
    let mut saw_speech = false;
    let mut pending: Option<(PendingWrite, tokio::time::Instant)> = None;
    let mut coalesce_buf: Vec<u8> = Vec::new();
    let mut coalesce_deadline: Option<tokio::time::Instant> = None;
    let mut first_audio_sent_at: Option<tokio::time::Instant> = None;
    let mut pacer = Pacer::new(
        tokio::time::Instant::now(),
        P::MAX_AUDIO_LEAD,
        P::CATCH_UP_RATE,
    );
    let mut finish_timing = None;
    let mut delivered_at: Option<tokio::time::Instant> = None;
    let mut last_received = tokio::time::Instant::now();

    loop {
        let send_at = pending
            .as_ref()
            .map_or_else(tokio::time::Instant::now, |(_, at)| *at);
        let flush_at = coalesce_deadline.unwrap_or_else(tokio::time::Instant::now);
        let receive_deadline = match delivered_at {
            Some(at) => (last_received + idle_timeout).min(at + CLOSE_AFTER_FINAL_TIMEOUT),
            None => last_received + idle_timeout,
        };
        let no_speech_deadline =
            if ended && delivered_at.is_none() && !saw_speech && !protocol.has_transcript() {
                match (P::NO_SPEECH_FINALIZE_TIMEOUT, finish_timing) {
                    (Some(timeout), Some((_, end_sent))) => Some(end_sent + timeout),
                    _ => None,
                }
            } else {
                None
            };
        let no_speech_at = no_speech_deadline.unwrap_or_else(tokio::time::Instant::now);

        tokio::select! {
            command = rx.recv(), if !ended && pending.is_none() => {
                let command = command.ok_or_else(|| format!("{name} audio queue closed unexpectedly"))?;
                let now = tokio::time::Instant::now();
                if P::TARGET_AUDIO_FRAME_BYTES == 0 {
                    let (write_item, at) = match command {
                        StreamCommand::Audio(bytes) => {
                            let at = pacer.reserve(
                                now,
                                Duration::from_secs_f64(bytes.len() as f64 / PCM_BYTES_PER_SECOND),
                            );
                            (PendingWrite::Audio(bytes), at)
                        }
                        StreamCommand::Finish(requested) => (PendingWrite::Finish(requested), now),
                    };
                    pending = Some((write_item, at));
                } else {
                    match command {
                        StreamCommand::Audio(bytes) => {
                            if !bytes.is_empty() {
                                if coalesce_buf.is_empty() {
                                    coalesce_deadline = Some(now + P::MAX_COALESCE_WAIT);
                                }
                                coalesce_buf.extend_from_slice(&bytes);
                            }
                            let mut finish_requested = None;
                            while coalesce_buf.len() < P::TARGET_AUDIO_FRAME_BYTES {
                                match rx.try_recv() {
                                    Ok(StreamCommand::Audio(more)) => {
                                        if !more.is_empty() {
                                            if coalesce_buf.is_empty() {
                                                coalesce_deadline = Some(now + P::MAX_COALESCE_WAIT);
                                            }
                                            coalesce_buf.extend_from_slice(&more);
                                        }
                                    }
                                    Ok(StreamCommand::Finish(requested)) => {
                                        finish_requested = Some(requested);
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if let Some(requested) = finish_requested {
                                coalesce_deadline = None;
                                if !coalesce_buf.is_empty() {
                                    let bytes = std::mem::take(&mut coalesce_buf);
                                    pacer.sent += Duration::from_secs_f64(
                                        bytes.len() as f64 / PCM_BYTES_PER_SECOND,
                                    );
                                    pending = Some((PendingWrite::AudioAndFinish(bytes, requested), now));
                                } else {
                                    pending = Some((PendingWrite::Finish(requested), now));
                                }
                            } else if coalesce_buf.len() >= P::TARGET_AUDIO_FRAME_BYTES {
                                coalesce_deadline = None;
                                let bytes = std::mem::take(&mut coalesce_buf);
                                let at = pacer.reserve(
                                    now,
                                    Duration::from_secs_f64(
                                        bytes.len() as f64 / PCM_BYTES_PER_SECOND,
                                    ),
                                );
                                pending = Some((PendingWrite::Audio(bytes), at));
                            }
                        }
                        StreamCommand::Finish(requested) => {
                            coalesce_deadline = None;
                            if !coalesce_buf.is_empty() {
                                let bytes = std::mem::take(&mut coalesce_buf);
                                pacer.sent += Duration::from_secs_f64(
                                    bytes.len() as f64 / PCM_BYTES_PER_SECOND,
                                );
                                pending = Some((PendingWrite::AudioAndFinish(bytes, requested), now));
                            } else {
                                pending = Some((PendingWrite::Finish(requested), now));
                            }
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(flush_at), if !ended && pending.is_none() && coalesce_deadline.is_some() => {
                coalesce_deadline = None;
                if !coalesce_buf.is_empty() {
                    let now = tokio::time::Instant::now();
                    let bytes = std::mem::take(&mut coalesce_buf);
                    let at = pacer.reserve(
                        now,
                        Duration::from_secs_f64(bytes.len() as f64 / PCM_BYTES_PER_SECOND),
                    );
                    pending = Some((PendingWrite::Audio(bytes), at));
                }
            }
            _ = tokio::time::sleep_until(send_at), if pending.is_some() => {
                let Some((write_item, _)) = pending.take() else { continue; };
                let (messages, requested, is_audio) = match write_item {
                    PendingWrite::Audio(bytes) => (protocol.audio_messages(bytes), None, true),
                    PendingWrite::Finish(requested) => (protocol.finish_messages(), Some(requested), false),
                    PendingWrite::AudioAndFinish(bytes, requested) => {
                        let mut msgs = protocol.audio_messages(bytes);
                        msgs.extend(protocol.finish_messages());
                        (msgs, Some(requested), true)
                    }
                };
                if !messages.is_empty() {
                    tokio::time::timeout(CONNECTION_TIMEOUT, async {
                        for message in messages {
                            write.feed(message).await?;
                        }
                        write.flush().await
                    })
                    .await
                    .map_err(|_| format!("Timed out sending audio/end of stream to {name}"))?
                    .map_err(|e| format!("Failed to send audio/end of stream to {name}: {e}"))?;
                }
                if is_audio && first_audio_sent_at.is_none() {
                    first_audio_sent_at = Some(tokio::time::Instant::now());
                }
                if let Some(requested) = requested {
                    ended = true;
                    finish_timing = Some((requested, tokio::time::Instant::now()));
                }
            }
            message = read.next() => {
                last_received = tokio::time::Instant::now();
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(result) = handle_protocol_text(
                            &mut protocol,
                            &text,
                            ended,
                            enabled,
                            &on_partial,
                            timings,
                            first_audio_sent_at,
                            &mut saw_speech,
                            final_tx,
                            &mut delivered_at,
                            finish_timing,
                            pacer.sent,
                            &mut write,
                        )
                        .await?
                        {
                            return Ok(result);
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) if P::BINARY_JSON_MESSAGES => {
                        let text = std::str::from_utf8(&bytes).map_err(|e| {
                            format!("Invalid UTF-8 in {name} response frame: {e}")
                        })?;
                        if let Some(result) = handle_protocol_text(
                            &mut protocol,
                            text,
                            ended,
                            enabled,
                            &on_partial,
                            timings,
                            first_audio_sent_at,
                            &mut saw_speech,
                            final_tx,
                            &mut delivered_at,
                            finish_timing,
                            pacer.sent,
                            &mut write,
                        )
                        .await?
                        {
                            return Ok(result);
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        let _ = tokio::time::timeout(CONNECTION_TIMEOUT, write.send(Message::Pong(data))).await;
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let text = protocol.on_close(frame, ended)?;
                        if let Some((requested, end_sent)) = finish_timing {
                            let now = tokio::time::Instant::now();
                            timings.stop_to_eos_ms.get_or_insert_with(|| ms(end_sent.saturating_duration_since(requested)));
                            timings.eos_to_final_ms.get_or_insert_with(|| ms(now.saturating_duration_since(end_sent)));
                        }
                        return Ok(AsrResult {
                            text,
                            raw_text: None,
                            timings: timings.clone(),
                        });
                    }
                    Some(Err(e)) => {
                        return Err(format!("{name} WebSocket receive error: {e}"));
                    }
                    None => {
                        let text = protocol.on_close(None, ended)?;
                        return Ok(AsrResult {
                            text,
                            raw_text: None,
                            timings: timings.clone(),
                        });
                    }
                    _ => {}
                }
            }
            _ = tokio::time::sleep_until(no_speech_at), if no_speech_deadline.is_some() => {
                let now = tokio::time::Instant::now();
                if let Some((requested, end_sent)) = finish_timing {
                    timings.stop_to_eos_ms =
                        Some(ms(end_sent.saturating_duration_since(requested)));
                    timings.eos_to_final_ms = Some(ms(now.saturating_duration_since(end_sent)));
                }
                tracing::info!(
                    provider = name,
                    audio_secs = pacer.sent.as_secs_f64(),
                    stop_to_eos_ms = ?timings.stop_to_eos_ms,
                    eos_to_final_ms = ?timings.eos_to_final_ms,
                    "No speech transcript received after end-of-stream; resolving empty"
                );
                let result = AsrResult {
                    text: String::new(),
                    raw_text: None,
                    timings: timings.clone(),
                };
                if let Some(tx) = final_tx.take() {
                    let _ = tx.send(result.clone());
                }
                let _ = tokio::time::timeout(
                    CLOSE_AFTER_FINAL_TIMEOUT,
                    write.send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Normal,
                        reason: "".into(),
                    }))),
                )
                .await;
                return Ok(result);
            }
            _ = tokio::time::sleep_until(receive_deadline) => {
                if delivered_at.is_some() {
                    return Ok(AsrResult {
                        text: String::new(),
                        raw_text: None,
                        timings: timings.clone(),
                    });
                }
                return Err(format!("{name} timed out waiting for server response"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::connect_async;

    struct FastNoSpeechProtocol {
        saw_transcript: bool,
    }

    impl WsProtocol for FastNoSpeechProtocol {
        const NAME: &'static str = "TestASR";
        const MAX_AUDIO_LEAD: Duration = Duration::from_secs(3);
        const CATCH_UP_RATE: f64 = 4.0;
        const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
        const MAX_AUDIO_FRAME_BYTES: usize = 3_200;
        const CLIENT_CLOSES_AFTER_FINAL: bool = true;
        const NO_SPEECH_FINALIZE_TIMEOUT: Option<Duration> = Some(Duration::from_millis(80));

        fn finish_messages(&self) -> Vec<Message> {
            vec![Message::Text("EOS".into())]
        }

        fn on_text(&mut self, text: &str, ended: bool) -> Result<ProtocolEvent, String> {
            if let Some(partial) = text.strip_prefix("PARTIAL:") {
                self.saw_transcript = true;
                return Ok(ProtocolEvent::Partial(partial.to_string()));
            }
            if let Some(final_text) = text.strip_prefix("FINAL:") {
                self.saw_transcript = true;
                if ended {
                    return Ok(ProtocolEvent::Final(final_text.to_string()));
                }
            }
            Ok(ProtocolEvent::Ignore)
        }

        fn on_close(&mut self, _frame: Option<CloseFrame>, _ended: bool) -> Result<String, String> {
            Err("unexpected close".into())
        }

        fn has_transcript(&self) -> bool {
            self.saw_transcript
        }
    }

    #[tokio::test]
    async fn no_speech_finalize_timeout_resolves_empty_despite_pings() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(&msg, Message::Text(t) if t.as_str() == "EOS") {
                    // Send a Ping after EOS to verify pings don't reset the no-speech timer.
                    let _ = ws.send(Message::Ping(vec![1, 2, 3].into())).await;
                    // Then stay silent until the client closes.
                    while let Some(Ok(m)) = ws.next().await {
                        if matches!(m, Message::Close(_)) {
                            break;
                        }
                    }
                    break;
                }
            }
        });

        let endpoint = format!("ws://{addr}");
        let session = WsStreamSession::spawn(
            async move {
                let (socket, _) = connect_async(&endpoint).await.unwrap();
                Ok(ConnectedSession {
                    socket,
                    protocol: FastNoSpeechProtocol {
                        saw_transcript: false,
                    },
                    standby_hit: true,
                })
            },
            String::new(),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        );

        session.feed_pcm(&vec![0.001_f32; 1600]).unwrap();
        let started = Instant::now();
        let result = session
            .finish_with_timeout(started, Duration::from_secs(5))
            .await
            .unwrap();
        server.await.unwrap();

        assert!(result.text.is_empty());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(result.timings.stop_to_eos_ms.is_some());
        assert!(result.timings.eos_to_final_ms.is_some());
    }

    #[tokio::test]
    async fn no_speech_timeout_does_not_fire_when_partial_speech_arrived() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            let mut sent_partial = false;
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(&msg, Message::Text(t) if t.as_str() == "EOS") {
                    break;
                }
                if !sent_partial {
                    sent_partial = true;
                    ws.send(Message::Text("PARTIAL:hello".into()))
                        .await
                        .unwrap();
                }
            }
            // Wait longer than NO_SPEECH_FINALIZE_TIMEOUT (80 ms) before finalizing.
            tokio::time::sleep(Duration::from_millis(160)).await;
            ws.send(Message::Text("FINAL:Hello.".into())).await.unwrap();
        });

        let endpoint = format!("ws://{addr}");
        let session = WsStreamSession::spawn(
            async move {
                let (socket, _) = connect_async(&endpoint).await.unwrap();
                Ok(ConnectedSession {
                    socket,
                    protocol: FastNoSpeechProtocol {
                        saw_transcript: false,
                    },
                    standby_hit: true,
                })
            },
            String::new(),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        );

        session.feed_pcm(&vec![0.1_f32; 1600]).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let result = session
            .finish_with_timeout(Instant::now(), Duration::from_secs(5))
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(result.text, "Hello.");
    }

    #[tokio::test]
    async fn no_speech_timeout_starts_after_eos_not_cold_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(&msg, Message::Text(t) if t.as_str() == "EOS") {
                    break;
                }
            }
            // Respond quickly (30 ms) after EOS — must succeed even though connect took 120 ms.
            tokio::time::sleep(Duration::from_millis(30)).await;
            ws.send(Message::Text("FINAL:Mac.".into())).await.unwrap();
        });

        let endpoint = format!("ws://{addr}");
        let session = WsStreamSession::spawn(
            async move {
                // Simulate a cold connect slower than NO_SPEECH_FINALIZE_TIMEOUT (80 ms).
                tokio::time::sleep(Duration::from_millis(120)).await;
                let (socket, _) = connect_async(&endpoint).await.unwrap();
                Ok(ConnectedSession {
                    socket,
                    protocol: FastNoSpeechProtocol {
                        saw_transcript: false,
                    },
                    standby_hit: false,
                })
            },
            String::new(),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        );

        session.feed_pcm(&vec![0.1_f32; 1600]).unwrap();
        let result = session
            .finish_with_timeout(Instant::now(), Duration::from_secs(5))
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(result.text, "Mac.");
    }

    /// Mirrors the controller: a session fails mid-recording, `on_error` runs, and the
    /// handler cancels that same session. This used to re-lock the callback mutex on the
    /// same thread and hang the Tokio worker forever.
    #[test]
    fn on_error_can_cancel_its_own_session_without_deadlock() {
        // Never dropped: if this regresses, dropping the runtime would block on the stuck worker.
        let rt = std::mem::ManuallyDrop::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
        );
        let slot: Arc<Mutex<Option<Box<dyn AsrSession>>>> = Arc::new(Mutex::new(None));
        let slot_for_err = Arc::clone(&slot);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<String>();
        let on_error: TextCallback = Arc::new(move |err| {
            if let Some(session) = slot_for_err.lock().unwrap().take() {
                session.cancel();
            }
            let _ = done_tx.send(err);
        });
        let (go_tx, go_rx) = oneshot::channel::<()>();
        let session = {
            let _enter = rt.enter();
            WsStreamSession::spawn::<FastNoSpeechProtocol, _>(
                async move {
                    let _ = go_rx.await;
                    Err("simulated network failure".to_string())
                },
                String::new(),
                Arc::new(|_| {}),
                on_error,
            )
        };
        *slot.lock().unwrap() = Some(Box::new(session));
        go_tx.send(()).unwrap();

        let err = done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("on_error never returned: cancelling from inside the callback deadlocked");
        assert_eq!(err, "simulated network failure");
    }

    #[test]
    fn callback_gate_disable_waits_for_in_flight_callback_and_blocks_later_ones() {
        let gate = Arc::new(CallbackGate::new());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));

        let worker = {
            let gate = Arc::clone(&gate);
            let finished = Arc::clone(&finished);
            std::thread::spawn(move || {
                gate.run(|| {
                    entered_tx.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(100));
                    finished.store(true, Ordering::SeqCst);
                });
            })
        };

        entered_rx.recv().unwrap();
        gate.disable();
        assert!(
            finished.load(Ordering::SeqCst),
            "disable() returned while a callback was still running on another thread"
        );
        worker.join().unwrap();

        let mut ran = false;
        gate.run(|| ran = true);
        assert!(!ran, "callback ran after disable()");
    }

    #[test]
    fn connect_attempt_budget_doubles_and_is_capped() {
        assert_eq!(attempt_timeout(1), Duration::from_secs(2));
        assert_eq!(attempt_timeout(2), Duration::from_secs(4));
        assert_eq!(attempt_timeout(3), Duration::from_secs(8));
        assert_eq!(attempt_timeout(4), CONNECTION_TIMEOUT);
        assert_eq!(attempt_timeout(usize::MAX), CONNECTION_TIMEOUT);
    }

    /// A handshake that always takes 2.5 s used to time out on all five 2 s attempts.
    #[tokio::test]
    async fn connect_succeeds_when_handshake_exceeds_first_attempt_budget() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let result = connect_with_retry("TestASR", "", "timed out", move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async {
                tokio::time::sleep(Duration::from_millis(2_500)).await;
                Ok::<_, ConnectError>("connected")
            }
        })
        .await;

        assert_eq!(result, Ok("connected"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
}
