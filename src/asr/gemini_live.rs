//! Gemini Transcribe Live 1 (`gemini-transcribe-live-1`) streaming ASR provider.
//!
//! Features:
//! - Smart Mode (`mode: "SMART"`) cumulative transcript replacement
//! - Optional `languageCodes` (omitted when empty for automatic 88-language detection)
//! - Up to 1,000 `customVocabulary` biasing terms
//! - Manual VAD (`activityStart` → 100–200 ms coalesced PCM16LE frames → `activityEnd`)
//! - Pre-warmed `StandbyPool` with 45s overlapped TTL rotation, 20s pings, peer-close recovery & instant claim (`standby_hit`)

use crate::asr::ws_session::{
    ConnectError, ConnectedSession, ProtocolEvent, Socket, WsProtocol, WsStreamSession,
    connect_with_retry, is_retryable_ws_error, redact,
};
use crate::asr::{AsrProvider, AsrSession, TextCallback};
use crate::local::post_process::is_loopback;
use crate::settings::{self, DEFAULT_GEMINI_LIVE_ENDPOINT, Settings};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderName};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use url::Url;

pub const GEMINI_MODEL_NAME: &str = "gemini-transcribe-live-1";
pub const GEMINI_MAX_CUSTOM_VOCABULARY: usize = 1_000;

/// Coalesce 16 kHz mono PCM16LE mic frames to ~100 ms (3,200 bytes) per WebSocket frame.
const GEMINI_TARGET_AUDIO_FRAME_BYTES: usize = 3_200;
/// Cap each base64 JSON audio payload at 200 ms (6,400 raw bytes).
const GEMINI_MAX_AUDIO_FRAME_BYTES: usize = 6_400;
const GEMINI_MAX_COALESCE_WAIT: Duration = Duration::from_millis(120);
const GEMINI_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// After `activityEnd`, if Gemini has never emitted any partial or final transcript,
/// treat silence/no-speech as an empty transcript after 2.5 s instead of stalling for 15 s.
const GEMINI_NO_SPEECH_FINALIZE_TIMEOUT: Duration = Duration::from_millis(2_500);

/// Gemini Live closes idle pre-activity sockets at ~60s regardless of WebSocket Pings.
/// Rotate proactively at 45s (with overlap) and never hand out a socket past 54s so we
/// stay strictly clear of the 60s server cliff (`code 1008`).
const STANDBY_SOCKET_TTL: Duration = Duration::from_secs(45);
const STANDBY_MAX_CLAIM_AGE: Duration = Duration::from_secs(54);
const STANDBY_ACTIVE_WINDOW: Duration = Duration::from_secs(15 * 60);
const STANDBY_PING_INTERVAL: Duration = Duration::from_secs(20);
const STANDBY_MIN_ROTATE_AGE: Duration = Duration::from_secs(5);
const STANDBY_ROTATE_BACKOFF: Duration = Duration::from_secs(1);
const STANDBY_ACTIVITY_START_TIMEOUT: Duration = Duration::from_secs(2);
const STANDBY_CLAIM_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(test)]
const PCM_MIME_TYPE: &str = "audio/pcm;rate=16000";
const ACTIVITY_START_JSON: &str = r#"{"realtimeInput":{"activityStart":{}}}"#;
const ACTIVITY_END_JSON: &str = r#"{"realtimeInput":{"activityEnd":{}}}"#;
const AUDIO_CHUNK_PREFIX: &str = concat!(
    r#"{"realtimeInput":{"audio":{"mimeType":""#,
    "audio/pcm;rate=16000",
    r#"","data":""#
);
const AUDIO_CHUNK_SUFFIX: &str = r#""}}}"#;

static STANDBY: OnceLock<Arc<StandbyPool>> = OnceLock::new();

fn standby_pool() -> &'static Arc<StandbyPool> {
    STANDBY.get_or_init(|| Arc::new(StandbyPool::new()))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GeminiSessionConfig {
    /// Optional BCP-47 hints. Empty = automatic 88-language detection & code-switching.
    pub language_codes: Vec<String>,
    pub custom_vocabulary: Vec<String>,
}

/// Concrete [`AsrProvider`] backed by `gemini-transcribe-live-1`.
#[derive(Clone)]
pub struct GeminiLiveProvider {
    endpoint: String,
    api_key: String,
    config: GeminiSessionConfig,
}

impl fmt::Debug for GeminiLiveProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = if self.api_key.trim().is_empty() {
            ""
        } else {
            "[REDACTED]"
        };
        f.debug_struct("GeminiLiveProvider")
            .field("endpoint", &self.endpoint)
            .field("api_key", &redacted)
            .field("config", &self.config)
            .finish()
    }
}

impl GeminiLiveProvider {
    pub fn from_settings(settings: &Settings) -> Self {
        let custom_vocabulary = settings::custom_vocabulary_words(
            &settings.custom_vocabulary,
            GEMINI_MAX_CUSTOM_VOCABULARY,
        );
        let language_codes = settings
            .language_codes
            .iter()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();
        Self {
            endpoint: settings.effective_live_endpoint().to_string(),
            api_key: settings.effective_api_key(),
            config: GeminiSessionConfig {
                language_codes,
                custom_vocabulary,
            },
        }
    }
}

impl AsrProvider for GeminiLiveProvider {
    fn id(&self) -> &'static str {
        "gemini-live"
    }

    fn model(&self) -> &str {
        GEMINI_MODEL_NAME
    }

    fn mode_label(&self) -> &'static str {
        "smart"
    }

    fn start_session(
        &self,
        on_partial: TextCallback,
        on_error: TextCallback,
    ) -> Result<Box<dyn AsrSession>, String> {
        let session = start_session_with_pool(
            Arc::clone(standby_pool()),
            &self.endpoint,
            &self.api_key,
            &self.config,
            true,
            on_partial,
            on_error,
        )?;
        Ok(Box::new(session))
    }

    fn warm(&self) {
        warm_standby(&self.endpoint, &self.api_key, &self.config);
    }

    fn clear_warm(&self) {
        clear_standby();
    }

    fn test_connection(&self) -> Pin<Box<dyn Future<Output = Result<u64, String>> + Send + '_>> {
        Box::pin(test_gemini_connection(&self.endpoint, &self.api_key))
    }
}

fn normalize_endpoint(endpoint: &str) -> &str {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        DEFAULT_GEMINI_LIVE_ENDPOINT
    } else {
        trimmed
    }
}

fn validate_endpoint(endpoint: &str) -> Result<Url, String> {
    let url = Url::parse(endpoint).map_err(|e| format!("Invalid Gemini Live endpoint: {e}"))?;
    match url.scheme() {
        "wss" => Ok(url),
        "ws" if is_loopback(endpoint) => Ok(url),
        "ws" => Err(
            "Cleartext ws:// Gemini Live endpoints are only allowed for loopback hosts; use wss://"
                .to_string(),
        ),
        other => Err(format!(
            "Invalid Gemini Live endpoint scheme '{other}': expected wss (or ws for loopback)"
        )),
    }
}

fn setup_message(config: &GeminiSessionConfig) -> Value {
    let mut transcription = json!({
        "mode": "SMART",
    });
    if !config.language_codes.is_empty() {
        transcription["languageCodes"] = json!(config.language_codes);
    }
    if !config.custom_vocabulary.is_empty() {
        transcription["customVocabulary"] = json!(config.custom_vocabulary);
    }
    json!({
        "setup": {
            "model": format!("models/{GEMINI_MODEL_NAME}"),
            "generationConfig": {
                "responseModalities": ["TEXT"],
            },
            "realtimeInputConfig": {
                "automaticActivityDetection": {
                    "disabled": true,
                },
            },
            "inputAudioTranscription": transcription,
        }
    })
}

fn audio_chunk_json(pcm16_le: &[u8]) -> String {
    let b64_len = pcm16_le.len().div_ceil(3) * 4;
    let mut out =
        String::with_capacity(AUDIO_CHUNK_PREFIX.len() + b64_len + AUDIO_CHUNK_SUFFIX.len());
    out.push_str(AUDIO_CHUNK_PREFIX);
    BASE64.encode_string(pcm16_le, &mut out);
    out.push_str(AUDIO_CHUNK_SUFFIX);
    out
}

fn extract_json_error(value: &Value) -> Option<(Option<u64>, Option<&str>, String)> {
    let error = value.get("error").filter(|v| !v.is_null())?;
    let code = error.get("code").and_then(Value::as_u64);
    let status = error.get("status").and_then(Value::as_str);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or("Unknown server error")
        .to_string();
    Some((code, status, message))
}

fn format_json_error(code: Option<u64>, status: Option<&str>, message: &str) -> String {
    match (code, status) {
        (Some(code), Some(status)) => {
            format!("Gemini Live error {code} ({status}): {message}")
        }
        (Some(code), None) => format!("Gemini Live error {code}: {message}"),
        (None, Some(status)) => format!("Gemini Live error ({status}): {message}"),
        (None, None) => format!("Gemini Live error: {message}"),
    }
}

fn format_close_error(frame: Option<CloseFrame>) -> (String, bool) {
    let Some(frame) = frame else {
        return ("Gemini Live closed before setupComplete".into(), true);
    };
    let code = u16::from(frame.code);
    let message = if frame.reason.is_empty() {
        format!("Gemini Live closed with code {code}")
    } else {
        format!("Gemini Live closed with code {code}: {}", frame.reason)
    };
    let retryable = !matches!(
        frame.code,
        CloseCode::Protocol | CloseCode::Unsupported | CloseCode::Invalid | CloseCode::Policy
    );
    (message, retryable)
}

fn format_ws_connect_error(error: WsError) -> String {
    match error {
        WsError::Http(response) => {
            let status = response.status();
            let detail = response.body().as_deref().and_then(|body| {
                if let Ok(json) = serde_json::from_slice::<Value>(body) {
                    if let Some((_, _, msg)) = extract_json_error(&json) {
                        return Some(msg);
                    }
                    if let Some(msg) = json.get("message").and_then(Value::as_str) {
                        let trimmed = msg.trim();
                        if !trimmed.is_empty() {
                            return Some(trimmed.to_string());
                        }
                    }
                }
                let text = std::str::from_utf8(body).ok()?.trim();
                if text.is_empty() || text.starts_with('<') {
                    return None;
                }
                Some(text.chars().take(240).collect())
            });
            match detail {
                Some(reason) => format!("Gemini Live rejected connection ({status}): {reason}"),
                None => format!("Gemini Live rejected connection ({status})"),
            }
        }
        other => format!("Failed to connect to Gemini Live WebSocket: {other}"),
    }
}

fn decode_server_frame_text(message: &Message) -> Result<Option<&str>, String> {
    match message {
        Message::Text(text) => Ok(Some(text.as_str())),
        Message::Binary(bytes) => std::str::from_utf8(bytes)
            .map(Some)
            .map_err(|e| format!("Invalid UTF-8 in Gemini Live response frame: {e}")),
        _ => Ok(None),
    }
}

fn validate_setup_ack(text: &str) -> Result<bool, String> {
    let payload: Value = serde_json::from_str(text)
        .map_err(|e| format!("Invalid Gemini Live handshake JSON: {e}"))?;
    if let Some((code, status, message)) = extract_json_error(&payload) {
        return Err(format_json_error(code, status, &message));
    }
    Ok(payload
        .get("setupComplete")
        .is_some_and(|value| !value.is_null()))
}

async fn connect_and_setup(
    endpoint: &str,
    secret: &str,
    config: &GeminiSessionConfig,
    send_activity_start: bool,
) -> Result<Socket, String> {
    let trimmed_secret = secret.trim();
    if trimmed_secret.is_empty() {
        return Err("Gemini API key is not set. Configure it in the Vibo menu bar.".into());
    }
    let base_endpoint = normalize_endpoint(endpoint);
    let parsed_url = validate_endpoint(base_endpoint)?;
    let has_query_auth = parsed_url
        .query_pairs()
        .any(|(key, _)| key == "key" || key == "access_token");
    let setup_payload = setup_message(config).to_string();

    connect_with_retry(
        GeminiProtocol::NAME,
        trimmed_secret,
        "Gemini Live connection timed out after 10 seconds",
        || {
            let setup_payload = setup_payload.clone();
            async move {
                let mut request = base_endpoint.into_client_request().map_err(|e| {
                    ConnectError::Fatal(format!("Invalid Gemini Live endpoint: {e}"))
                })?;
                if !has_query_auth {
                    if trimmed_secret.starts_with("auth_tokens/") {
                        let authorization = HeaderValue::from_str(&format!(
                            "Token {trimmed_secret}"
                        ))
                        .map_err(|_| {
                            ConnectError::Fatal("Gemini API key contains invalid characters".into())
                        })?;
                        request.headers_mut().insert(AUTHORIZATION, authorization);
                    } else {
                        let api_key = HeaderValue::from_str(trimmed_secret).map_err(|_| {
                            ConnectError::Fatal("Gemini API key contains invalid characters".into())
                        })?;
                        request
                            .headers_mut()
                            .insert(HeaderName::from_static("x-goog-api-key"), api_key);
                    }
                }
                let (mut socket, _) = connect_async_with_config(request, None, true)
                    .await
                    .map_err(|e| {
                        let retryable = is_retryable_ws_error(&e);
                        let msg = format_ws_connect_error(e);
                        if retryable {
                            ConnectError::Retryable(msg)
                        } else {
                            ConnectError::Fatal(msg)
                        }
                    })?;

                socket
                    .send(Message::Text(setup_payload.into()))
                    .await
                    .map_err(|e| {
                        ConnectError::Retryable(format!("Failed to send Gemini Live setup: {e}"))
                    })?;

                loop {
                    match socket.next().await {
                        Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                            let text = decode_server_frame_text(&message)
                                .map_err(ConnectError::Fatal)?
                                .unwrap_or_default();
                            if validate_setup_ack(text).map_err(ConnectError::Fatal)? {
                                break;
                            }
                        }
                        Some(Ok(Message::Ping(data))) => {
                            socket.send(Message::Pong(data)).await.map_err(|e| {
                                ConnectError::Retryable(format!(
                                    "Gemini Live handshake ping failed: {e}"
                                ))
                            })?;
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Close(frame))) => {
                            let (message, retryable) = format_close_error(frame);
                            return Err(if retryable {
                                ConnectError::Retryable(message)
                            } else {
                                ConnectError::Fatal(message)
                            });
                        }
                        Some(Err(e)) => {
                            return Err(ConnectError::Retryable(format!(
                                "Gemini Live handshake failed: {e}"
                            )));
                        }
                        None => {
                            return Err(ConnectError::Retryable(
                                "Gemini Live closed before setupComplete".into(),
                            ));
                        }
                        _ => {}
                    }
                }

                if send_activity_start {
                    socket
                        .send(Message::Text(ACTIVITY_START_JSON.into()))
                        .await
                        .map_err(|e| {
                            ConnectError::Retryable(format!(
                                "Failed to send Gemini Live activityStart: {e}"
                            ))
                        })?;
                }
                Ok(socket)
            }
        },
    )
    .await
}

fn append_utterance(target: &mut String, utterance: &str) {
    let trimmed = utterance.trim();
    if trimmed.is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push(' ');
    }
    target.push_str(trimmed);
}

fn combine_utterances(final_text: &str, interim: &str) -> String {
    let mut combined = final_text.to_string();
    append_utterance(&mut combined, interim);
    combined
}

#[derive(Default)]
struct GeminiProtocol {
    final_text: String,
    received_final: bool,
    last_partial: String,
}

impl GeminiProtocol {
    fn new() -> Self {
        Self::default()
    }

    fn apply_final_transcription(&mut self, text: &str) {
        // In SMART mode, Gemini sends the cumulative rewritten session transcript.
        self.final_text = text.trim().to_string();
    }

    fn resolve_final_transcript(&mut self) -> String {
        let committed = self.final_text.trim();
        if !committed.is_empty() {
            return committed.to_string();
        }
        let fallback = self.last_partial.trim();
        if !fallback.is_empty() {
            let text = fallback.to_string();
            tracing::info!(
                fallback_chars = text.chars().count(),
                "Gemini Live ended activity without a final transcript; falling back to interim text"
            );
            self.final_text.clone_from(&text);
            return text;
        }
        String::new()
    }
}

impl WsProtocol for GeminiProtocol {
    const NAME: &'static str = "Gemini Live";
    const MAX_AUDIO_LEAD: Duration = Duration::from_secs(3);
    const CATCH_UP_RATE: f64 = 4.0;
    const IDLE_TIMEOUT: Duration = GEMINI_IDLE_TIMEOUT;
    const MAX_AUDIO_FRAME_BYTES: usize = GEMINI_MAX_AUDIO_FRAME_BYTES;
    const TARGET_AUDIO_FRAME_BYTES: usize = GEMINI_TARGET_AUDIO_FRAME_BYTES;
    const MAX_COALESCE_WAIT: Duration = GEMINI_MAX_COALESCE_WAIT;
    const CLIENT_CLOSES_AFTER_FINAL: bool = true;
    const BINARY_JSON_MESSAGES: bool = true;
    const NO_SPEECH_FINALIZE_TIMEOUT: Option<Duration> = Some(GEMINI_NO_SPEECH_FINALIZE_TIMEOUT);

    fn has_transcript(&self) -> bool {
        !self.final_text.trim().is_empty() || !self.last_partial.trim().is_empty()
    }

    fn audio_messages(&self, pcm16_le: Vec<u8>) -> Vec<Message> {
        if pcm16_le.is_empty() {
            return Vec::new();
        }
        pcm16_le
            .chunks(Self::MAX_AUDIO_FRAME_BYTES.max(1))
            .map(|chunk| Message::Text(audio_chunk_json(chunk).into()))
            .collect()
    }

    fn finish_messages(&self) -> Vec<Message> {
        vec![Message::Text(ACTIVITY_END_JSON.into())]
    }

    fn on_text(&mut self, text: &str, ended: bool) -> Result<ProtocolEvent, String> {
        let event: Value = serde_json::from_str(text)
            .map_err(|e| format!("Invalid Gemini Live response JSON: {e}"))?;
        if let Some((code, status, message)) = extract_json_error(&event) {
            return Err(format_json_error(code, status, &message));
        }
        if let Some(go_away) = event.get("goAway").filter(|v| !v.is_null()) {
            tracing::warn!(go_away = %go_away, "Gemini Live sent goAway");
        }
        let activity_ended = event
            .get("voiceActivity")
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            == Some("ACTIVITY_END");

        let Some(server_content) = event.get("serverContent").filter(|v| !v.is_null()) else {
            if activity_ended && ended {
                self.received_final = true;
                return Ok(ProtocolEvent::Final(self.resolve_final_transcript()));
            }
            if ended {
                let keys: Vec<&str> = event
                    .as_object()
                    .map(|m| m.keys().map(String::as_str).collect())
                    .unwrap_or_default();
                tracing::debug!(
                    event_keys = ?keys,
                    "Ignored Gemini Live frame after activityEnd"
                );
            }
            return Ok(ProtocolEvent::Ignore);
        };

        let mut committed_update = false;
        if let Some(input_transcription) = server_content
            .get("inputTranscription")
            .filter(|v| !v.is_null())
        {
            let transcript = input_transcription
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("");
            self.apply_final_transcription(transcript);
            committed_update = true;
            if ended {
                self.received_final = true;
                return Ok(ProtocolEvent::Final(self.final_text.trim().to_string()));
            }
        }

        let interim = server_content
            .get("interimInputTranscription")
            .filter(|v| !v.is_null())
            .and_then(|v| v.get("text"))
            .and_then(Value::as_str);

        let mut interim_changed = false;
        if let Some(interim) = interim {
            let partial = combine_utterances(&self.final_text, interim);
            if partial != self.last_partial {
                self.last_partial.clone_from(&partial);
                interim_changed = true;
            }
        }

        let turn_finished = server_content
            .get("generationComplete")
            .and_then(Value::as_bool)
            == Some(true)
            || server_content.get("turnComplete").and_then(Value::as_bool) == Some(true)
            || activity_ended;
        if turn_finished && ended {
            self.received_final = true;
            return Ok(ProtocolEvent::Final(self.resolve_final_transcript()));
        }

        if interim.is_some() {
            if !interim_changed {
                return Ok(ProtocolEvent::Ignore);
            }
            return Ok(ProtocolEvent::Partial(self.last_partial.clone()));
        }

        if committed_update {
            let partial = self.final_text.clone();
            if partial == self.last_partial {
                return Ok(ProtocolEvent::Ignore);
            }
            self.last_partial.clone_from(&partial);
            return Ok(ProtocolEvent::Partial(partial));
        }

        if ended {
            let keys: Vec<&str> = server_content
                .as_object()
                .map(|m| m.keys().map(String::as_str).collect())
                .unwrap_or_default();
            tracing::debug!(
                server_content_keys = ?keys,
                "Ignored Gemini Live serverContent after activityEnd"
            );
        }

        Ok(ProtocolEvent::Ignore)
    }

    fn on_close(&mut self, frame: Option<CloseFrame>, ended: bool) -> Result<String, String> {
        let frame =
            frame.ok_or_else(|| "Gemini Live closed without a completion status".to_string())?;
        if frame.code != CloseCode::Normal {
            return Err(if frame.reason.is_empty() {
                format!("Gemini Live closed with code {}", u16::from(frame.code))
            } else {
                format!(
                    "Gemini Live closed with code {}: {}",
                    u16::from(frame.code),
                    frame.reason
                )
            });
        }
        if !ended {
            return Err("Gemini Live closed before activityEnd".into());
        }
        if !self.received_final {
            return Err("Gemini Live closed without a final transcript".into());
        }
        Ok(self.final_text.trim().to_string())
    }
}

#[derive(Clone, PartialEq, Eq)]
struct StandbyKey {
    endpoint: String,
    secret: String,
    config: GeminiSessionConfig,
}

impl fmt::Debug for StandbyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StandbyKey")
            .field("endpoint", &self.endpoint)
            .field("secret", &"[REDACTED]")
            .field("config", &self.config)
            .finish()
    }
}

impl StandbyKey {
    fn new(endpoint: &str, secret: &str, config: &GeminiSessionConfig) -> Self {
        Self {
            endpoint: normalize_endpoint(endpoint).to_string(),
            secret: secret.trim().to_string(),
            config: config.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct StandbyTimings {
    socket_ttl: Duration,
    max_claim_age: Duration,
    active_window: Duration,
    ping_interval: Duration,
    min_rotate_age: Duration,
    rotate_backoff: Duration,
}

impl Default for StandbyTimings {
    fn default() -> Self {
        Self {
            socket_ttl: STANDBY_SOCKET_TTL,
            max_claim_age: STANDBY_MAX_CLAIM_AGE,
            active_window: STANDBY_ACTIVE_WINDOW,
            ping_interval: STANDBY_PING_INTERVAL,
            min_rotate_age: STANDBY_MIN_ROTATE_AGE,
            rotate_backoff: STANDBY_ROTATE_BACKOFF,
        }
    }
}

enum StandbyCommand {
    Claim(oneshot::Sender<Option<Socket>>),
    Close,
}

struct StandbyEntry {
    id: u64,
    key: StandbyKey,
    cmd_tx: mpsc::Sender<StandbyCommand>,
    warm_until: Arc<Mutex<Instant>>,
}

struct StandbyPool {
    entry: Mutex<Option<StandbyEntry>>,
    next_id: AtomicU64,
}

impl StandbyPool {
    fn new() -> Self {
        Self {
            entry: Mutex::new(None),
            next_id: AtomicU64::new(0),
        }
    }

    fn warm(self: &Arc<Self>, key: StandbyKey, timings: StandbyTimings) {
        if key.secret.is_empty() || validate_endpoint(&key.endpoint).is_err() {
            self.clear();
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let deadline = Instant::now() + timings.active_window;
        let previous = {
            let mut slot = self.entry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = slot.as_ref()
                && existing.key == key
                && !existing.cmd_tx.is_closed()
            {
                *existing
                    .warm_until
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = deadline;
                return;
            }
            let (cmd_tx, cmd_rx) = mpsc::channel(2);
            let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
            let warm_until = Arc::new(Mutex::new(deadline));
            let previous = slot.replace(StandbyEntry {
                id,
                key: key.clone(),
                cmd_tx,
                warm_until: Arc::clone(&warm_until),
            });
            let pool = Arc::clone(self);
            handle.spawn(async move {
                run_standby_keeper(pool, id, key, cmd_rx, warm_until, timings).await;
            });
            previous
        };
        if let Some(prev) = previous {
            let _ = prev.cmd_tx.try_send(StandbyCommand::Close);
        }
    }

    fn clear(&self) {
        let previous = self.entry.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(prev) = previous {
            let _ = prev.cmd_tx.try_send(StandbyCommand::Close);
        }
    }

    fn clear_if_matches_credentials(&self, endpoint: &str, secret: &str) {
        let endpoint = normalize_endpoint(endpoint);
        let secret = secret.trim();
        let previous = {
            let mut slot = self.entry.lock().unwrap_or_else(|e| e.into_inner());
            if slot
                .as_ref()
                .is_some_and(|e| e.key.endpoint == endpoint && e.key.secret == secret)
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(prev) = previous {
            let _ = prev.cmd_tx.try_send(StandbyCommand::Close);
        }
    }

    fn remove_if_id(&self, id: u64) {
        let mut slot = self.entry.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|e| e.id == id) {
            *slot = None;
        }
    }

    async fn claim(&self, key: &StandbyKey) -> Option<Socket> {
        let (matching, mismatched) = {
            let mut slot = self.entry.lock().unwrap_or_else(|e| e.into_inner());
            match slot.take() {
                Some(entry) if entry.key == *key => (Some(entry), None),
                Some(entry) => (None, Some(entry)),
                None => (None, None),
            }
        };
        if let Some(stale) = mismatched {
            let _ = stale.cmd_tx.try_send(StandbyCommand::Close);
        }
        let entry = matching?;
        let (reply_tx, reply_rx) = oneshot::channel();
        if entry
            .cmd_tx
            .send(StandbyCommand::Claim(reply_tx))
            .await
            .is_err()
        {
            return None;
        }
        match tokio::time::timeout(STANDBY_CLAIM_TIMEOUT, reply_rx).await {
            Ok(Ok(socket)) => socket,
            _ => None,
        }
    }
}

async fn close_socket_gracefully(socket: &mut Socket) {
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        socket.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "".into(),
        }))),
    )
    .await;
}

enum StandbyRotation {
    Overlap(Box<Socket>, Instant),
    ReconnectAfterBackoff,
    ReconnectNow,
    Stop,
}

fn spawn_graceful_close(mut socket: Socket) {
    tokio::spawn(async move {
        close_socket_gracefully(&mut socket).await;
    });
}

async fn run_standby_keeper(
    pool: Arc<StandbyPool>,
    id: u64,
    key: StandbyKey,
    mut cmd_rx: mpsc::Receiver<StandbyCommand>,
    warm_until: Arc<Mutex<Instant>>,
    timings: StandbyTimings,
) {
    let mut overlap: Option<(Socket, Instant)> = None;

    loop {
        let connect_start = Instant::now();
        let connect_fut = connect_and_setup(&key.endpoint, &key.secret, &key.config, false);
        tokio::pin!(connect_fut);
        let mut pending_claim: Option<oneshot::Sender<Option<Socket>>> = None;

        let socket_result = loop {
            tokio::select! {
                biased;
                cmd = cmd_rx.recv(), if pending_claim.is_none() => match cmd {
                    Some(StandbyCommand::Claim(reply_tx)) => {
                        if let Some((old_sock, old_est)) = overlap.take() {
                            if old_est.elapsed() < timings.max_claim_age {
                                pool.remove_if_id(id);
                                if let Err(Some(mut unclaimed)) = reply_tx.send(Some(old_sock)) {
                                    close_socket_gracefully(&mut unclaimed).await;
                                }
                                return;
                            }
                            spawn_graceful_close(old_sock);
                        }
                        pending_claim = Some(reply_tx);
                    }
                    Some(StandbyCommand::Close) | None => {
                        pool.remove_if_id(id);
                        if let Some((mut old_sock, _)) = overlap.take() {
                            close_socket_gracefully(&mut old_sock).await;
                        }
                        return;
                    }
                },
                result = &mut connect_fut => break result,
                msg = async {
                    match overlap.as_mut() {
                        Some((sock, _)) => sock.next().await,
                        None => std::future::pending().await,
                    }
                }, if overlap.is_some() => match msg {
                    Some(Ok(Message::Ping(data))) => {
                        if let Some((sock, _)) = overlap.as_mut()
                            && !matches!(
                                tokio::time::timeout(
                                    Duration::from_secs(5),
                                    sock.send(Message::Pong(data)),
                                )
                                .await,
                                Ok(Ok(()))
                            )
                        {
                            overlap = None;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    _ => {
                        // Overlapping socket closed/errored; keep waiting for fresh replacement.
                        overlap = None;
                    }
                },
            }
        };

        let mut socket = match socket_result {
            Ok(socket) => {
                if let Some((old_sock, _)) = overlap.take() {
                    spawn_graceful_close(old_sock);
                }
                tracing::debug!(
                    elapsed_ms = connect_start.elapsed().as_millis() as u64,
                    "Gemini Live standby socket ready"
                );
                socket
            }
            Err(error) => {
                tracing::debug!(
                    error = %redact(error, &key.secret),
                    "Gemini Live standby warmup failed"
                );
                if let Some((old_sock, _)) = overlap.take() {
                    spawn_graceful_close(old_sock);
                }
                if let Some(reply_tx) = pending_claim {
                    let _ = reply_tx.send(None);
                }
                pool.remove_if_id(id);
                return;
            }
        };

        if let Some(reply_tx) = pending_claim {
            pool.remove_if_id(id);
            if let Err(Some(mut unclaimed)) = reply_tx.send(Some(socket)) {
                close_socket_gracefully(&mut unclaimed).await;
            }
            return;
        }

        let established_at = Instant::now();
        let expires_at = tokio::time::Instant::now() + timings.socket_ttl;
        let mut ping_interval = tokio::time::interval(timings.ping_interval);
        ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping_interval.tick().await;

        let rotation = loop {
            tokio::select! {
                biased;
                cmd = cmd_rx.recv() => match cmd {
                    Some(StandbyCommand::Claim(reply_tx)) => {
                        pool.remove_if_id(id);
                        if established_at.elapsed() < timings.max_claim_age {
                            if let Err(Some(mut unclaimed)) = reply_tx.send(Some(socket)) {
                                close_socket_gracefully(&mut unclaimed).await;
                            }
                        } else {
                            let _ = reply_tx.send(None);
                            spawn_graceful_close(socket);
                        }
                        return;
                    }
                    Some(StandbyCommand::Close) | None => {
                        pool.remove_if_id(id);
                        close_socket_gracefully(&mut socket).await;
                        return;
                    }
                },
                message = socket.next() => match message {
                    Some(Ok(Message::Ping(data))) => {
                        let pong = tokio::time::timeout(
                            Duration::from_secs(5),
                            socket.send(Message::Pong(data)),
                        )
                        .await;
                        if !matches!(pong, Ok(Ok(()))) {
                            break if established_at.elapsed() >= timings.min_rotate_age {
                                StandbyRotation::ReconnectAfterBackoff
                            } else {
                                StandbyRotation::Stop
                            };
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(msg @ (Message::Text(_) | Message::Binary(_)))) => {
                        if let Ok(Some(text)) = decode_server_frame_text(&msg)
                            && let Ok(payload) = serde_json::from_str::<Value>(text)
                        {
                            if let Some((code, status, err_msg)) = extract_json_error(&payload) {
                                tracing::warn!(
                                    error = %redact(format_json_error(code, status, &err_msg), &key.secret),
                                    "Gemini Live standby received error"
                                );
                                pool.remove_if_id(id);
                                return;
                            }
                            if payload.get("goAway").is_some_and(|v| !v.is_null()) {
                                tracing::debug!("Gemini Live standby received goAway");
                                close_socket_gracefully(&mut socket).await;
                                break if established_at.elapsed() >= timings.min_rotate_age {
                                    StandbyRotation::ReconnectNow
                                } else {
                                    StandbyRotation::Stop
                                };
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        tracing::debug!(
                            age_ms = established_at.elapsed().as_millis() as u64,
                            "Gemini Live standby closed by peer"
                        );
                        break if established_at.elapsed() >= timings.min_rotate_age {
                            StandbyRotation::ReconnectAfterBackoff
                        } else {
                            StandbyRotation::Stop
                        };
                    }
                    _ => {}
                },
                _ = ping_interval.tick() => {
                    if !matches!(
                        tokio::time::timeout(
                            Duration::from_secs(5),
                            socket.send(Message::Ping(Vec::new().into())),
                        )
                        .await,
                        Ok(Ok(()))
                    ) {
                        tracing::debug!("Gemini Live standby ping failed");
                        break if established_at.elapsed() >= timings.min_rotate_age {
                            StandbyRotation::ReconnectAfterBackoff
                        } else {
                            StandbyRotation::Stop
                        };
                    }
                },
                _ = tokio::time::sleep_until(expires_at) => {
                    let still_active =
                        Instant::now() < *warm_until.lock().unwrap_or_else(|e| e.into_inner());
                    if still_active {
                        tracing::debug!("Gemini Live standby reached TTL; rotating with overlap");
                        break StandbyRotation::Overlap(Box::new(socket), established_at);
                    }
                    tracing::debug!("Gemini Live standby active window elapsed; going cold");
                    close_socket_gracefully(&mut socket).await;
                    pool.remove_if_id(id);
                    return;
                },
            }
        };

        let still_active = Instant::now() < *warm_until.lock().unwrap_or_else(|e| e.into_inner());
        match rotation {
            StandbyRotation::Overlap(old_sock, old_est) if still_active => {
                overlap = Some((*old_sock, old_est));
            }
            StandbyRotation::Overlap(old_sock, _) => {
                spawn_graceful_close(*old_sock);
                pool.remove_if_id(id);
                return;
            }
            StandbyRotation::ReconnectNow if still_active => {}
            StandbyRotation::ReconnectAfterBackoff if still_active => {
                if !timings.rotate_backoff.is_zero() {
                    let sleep = tokio::time::sleep(timings.rotate_backoff);
                    tokio::pin!(sleep);
                    tokio::select! {
                        biased;
                        cmd = cmd_rx.recv() => match cmd {
                            Some(StandbyCommand::Claim(reply_tx)) => {
                                pool.remove_if_id(id);
                                let _ = reply_tx.send(None);
                                return;
                            }
                            Some(StandbyCommand::Close) | None => {
                                pool.remove_if_id(id);
                                return;
                            }
                        },
                        _ = &mut sleep => {}
                    }
                }
            }
            _ => {
                tracing::debug!("Gemini Live standby stopped rotating; going cold");
                pool.remove_if_id(id);
                return;
            }
        }
    }
}

async fn claim_or_connect(
    pool: &Arc<StandbyPool>,
    endpoint: &str,
    secret: &str,
    config: &GeminiSessionConfig,
    replenish_on_claim: bool,
) -> Result<(Socket, bool), String> {
    let key = StandbyKey::new(endpoint, secret, config);
    if let Some(mut socket) = pool.claim(&key).await {
        match tokio::time::timeout(
            STANDBY_ACTIVITY_START_TIMEOUT,
            socket.send(Message::Text(ACTIVITY_START_JSON.into())),
        )
        .await
        {
            Ok(Ok(())) => {
                if replenish_on_claim {
                    pool.warm(key, StandbyTimings::default());
                }
                return Ok((socket, true));
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "Pre-warmed socket failed on activityStart; reconnecting fresh");
            }
            Err(_) => {
                tracing::warn!("Pre-warmed socket timed out on activityStart; reconnecting fresh");
            }
        }
    }
    let socket = connect_and_setup(endpoint, secret, config, true).await?;
    Ok((socket, false))
}

pub fn warm_standby(endpoint: &str, secret: &str, config: &GeminiSessionConfig) {
    standby_pool().warm(
        StandbyKey::new(endpoint, secret, config),
        StandbyTimings::default(),
    );
}

pub fn clear_standby() {
    standby_pool().clear();
}

fn start_session_with_pool(
    pool: Arc<StandbyPool>,
    endpoint: &str,
    secret: &str,
    config: &GeminiSessionConfig,
    replenish_on_claim: bool,
    on_partial: TextCallback,
    on_error: TextCallback,
) -> Result<WsStreamSession, String> {
    if secret.trim().is_empty() {
        return Err("Gemini API key is not set. Configure it in the Vibo menu bar.".into());
    }
    let endpoint = endpoint.to_string();
    let secret = secret.trim().to_string();
    let connect_secret = secret.clone();
    let config = config.clone();

    Ok(WsStreamSession::spawn(
        async move {
            let (socket, standby_hit) = claim_or_connect(
                &pool,
                &endpoint,
                &connect_secret,
                &config,
                replenish_on_claim,
            )
            .await?;
            Ok(ConnectedSession {
                socket,
                protocol: GeminiProtocol::new(),
                standby_hit,
            })
        },
        secret,
        on_partial,
        on_error,
    ))
}

pub async fn test_gemini_connection(endpoint: &str, secret: &str) -> Result<u64, String> {
    let start = Instant::now();
    let config = GeminiSessionConfig::default();
    let result = connect_and_setup(endpoint, secret, &config, false)
        .await
        .map_err(|error| redact(error, secret));
    if result.is_err() {
        standby_pool().clear_if_matches_credentials(endpoint, secret);
    }
    let mut socket = result?;
    let elapsed = start.elapsed().as_millis() as u64;
    close_socket_gracefully(&mut socket).await;
    Ok(elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    #[allow(clippy::result_large_err)]
    async fn mock_server<F, Fut>(handler: F) -> (String, JoinHandle<()>)
    where
        F: FnOnce(WebSocketStream<TcpStream>, Value) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_hdr_async(stream, |req: &Request, resp: Response| {
                assert_eq!(req.headers()["x-goog-api-key"], "test-key");
                Ok(resp)
            })
            .await
            .unwrap();
            let setup_frame = socket.next().await.unwrap().unwrap();
            let setup_json: Value = serde_json::from_str(setup_frame.to_text().unwrap()).unwrap();
            socket
                .send(Message::Text(
                    json!({"setupComplete": {}}).to_string().into(),
                ))
                .await
                .unwrap();
            handler(socket, setup_json).await;
        });
        (endpoint, task)
    }

    #[test]
    fn setup_message_omits_empty_language_codes_and_sets_smart_mode() {
        let payload = setup_message(&GeminiSessionConfig::default());
        let cfg = &payload["setup"]["inputAudioTranscription"];
        assert_eq!(cfg["mode"], "SMART");
        assert!(cfg.get("languageCodes").is_none());
        assert!(cfg.get("customVocabulary").is_none());

        let with_hints = setup_message(&GeminiSessionConfig {
            language_codes: vec!["en-US".into()],
            custom_vocabulary: vec!["Vibo".into()],
        });
        assert_eq!(
            with_hints["setup"]["inputAudioTranscription"]["languageCodes"],
            json!(["en-US"])
        );
        assert_eq!(
            with_hints["setup"]["inputAudioTranscription"]["customVocabulary"],
            json!(["Vibo"])
        );
    }

    #[test]
    fn from_settings_sends_only_canonical_words_to_gemini_live() {
        let settings = Settings {
            custom_vocabulary: vec![
                settings::VocabularyEntry::new(
                    "Kapitsa",
                    vec!["Capitsa".into(), "Kapitza".into()],
                    "Local MLX LLM server",
                ),
                settings::VocabularyEntry::word_only("Vibo"),
            ],
            ..Default::default()
        };
        let provider = GeminiLiveProvider::from_settings(&settings);
        assert_eq!(provider.config.custom_vocabulary, vec!["Kapitsa", "Vibo"]);
    }

    #[tokio::test]
    async fn smart_mode_replaces_cumulative_transcript_and_reports_timings() {
        let (endpoint, server_task) = mock_server(|mut socket, setup_json| async move {
            assert_eq!(
                setup_json["setup"]["model"],
                format!("models/{GEMINI_MODEL_NAME}")
            );
            // Expect activityStart
            let start = socket.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(start.to_text().unwrap()).unwrap(),
                json!({"realtimeInput": {"activityStart": {}}})
            );
            // Read until activityEnd, sending an interim after first audio chunk
            let mut sent_interim = false;
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let val: Value = serde_json::from_str(&text).unwrap();
                if val["realtimeInput"].get("activityEnd").is_some() {
                    break;
                }
                if !sent_interim {
                    sent_interim = true;
                    socket
                        .send(Message::Text(
                            json!({"serverContent": {"interimInputTranscription": {"text": "um hello"}}})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                }
            }
            socket
                .send(Message::Text(
                    json!({"serverContent": {"inputTranscription": {"text": "Hello."}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        })
        .await;

        let partials = Arc::new(Mutex::new(Vec::<String>::new()));
        let partials_clone = Arc::clone(&partials);
        let pool = Arc::new(StandbyPool::new());
        let session = Box::new(
            start_session_with_pool(
                pool,
                &endpoint,
                "test-key",
                &GeminiSessionConfig::default(),
                false,
                Arc::new(move |t| partials_clone.lock().unwrap().push(t)),
                Arc::new(|_| {}),
            )
            .unwrap(),
        );

        session.feed_pcm(&vec![0.1_f32; 2000]).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let result = session.finish(Instant::now()).await.unwrap();
        server_task.await.unwrap();

        assert_eq!(result.text, "Hello.");
        assert!(!result.timings.standby_hit);
        assert!(result.timings.connect_ms.is_some());
        assert!(result.timings.stop_to_eos_ms.is_some());
        assert!(result.timings.eos_to_final_ms.is_some());
        assert_eq!(partials.lock().unwrap().as_slice(), &["um hello"]);
    }

    #[tokio::test]
    async fn standby_pool_serves_warm_socket_with_standby_hit_true() {
        let (endpoint, server_task) = mock_server(|mut socket, _| async move {
            let start = socket.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(start.to_text().unwrap()).unwrap(),
                json!({"realtimeInput": {"activityStart": {}}})
            );
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let val: Value = serde_json::from_str(&text).unwrap();
                if val["realtimeInput"].get("activityEnd").is_some() {
                    break;
                }
            }
            socket
                .send(Message::Text(
                    json!({"serverContent": {"inputTranscription": {"text": "Warm hit!"}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        })
        .await;

        let pool = Arc::new(StandbyPool::new());
        let cfg = GeminiSessionConfig::default();
        pool.warm(
            StandbyKey::new(&endpoint, "test-key", &cfg),
            StandbyTimings::default(),
        );
        tokio::time::sleep(Duration::from_millis(80)).await;

        let session = Box::new(
            start_session_with_pool(
                Arc::clone(&pool),
                &endpoint,
                "test-key",
                &cfg,
                false,
                Arc::new(|_| {}),
                Arc::new(|_| {}),
            )
            .unwrap(),
        );
        session.feed_pcm(&vec![0.05_f32; 1600]).unwrap();
        let result = session.finish(Instant::now()).await.unwrap();
        server_task.await.unwrap();

        assert_eq!(result.text, "Warm hit!");
        assert!(result.timings.standby_hit);
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn standby_pool_rotates_on_ttl_and_recovers_from_peer_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            // Connection 1: server closes it cleanly after 25ms (simulating Gemini 60s idle timeout).
            let (s1, _) = listener.accept().await.unwrap();
            let mut ws1 = accept_hdr_async(s1, |_: &Request, resp: Response| Ok(resp))
                .await
                .unwrap();
            let _ = ws1.next().await;
            ws1.send(Message::Text(
                json!({"setupComplete": {}}).to_string().into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
            let _ = ws1
                .send(Message::Close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "idle".into(),
                })))
                .await;

            // Connection 2: held past TTL (60ms) so keeper proactively rotates with overlap.
            let (s2, _) = listener.accept().await.unwrap();
            let mut ws2 = accept_hdr_async(s2, |_: &Request, resp: Response| Ok(resp))
                .await
                .unwrap();
            let _ = ws2.next().await;
            ws2.send(Message::Text(
                json!({"setupComplete": {}}).to_string().into(),
            ))
            .await
            .unwrap();

            // Connection 3: fresh overlapped replacement that should be claimed warmly.
            let (s3, _) = listener.accept().await.unwrap();
            let mut ws3 = accept_hdr_async(s3, |_: &Request, resp: Response| Ok(resp))
                .await
                .unwrap();
            let _ = ws3.next().await;
            ws3.send(Message::Text(
                json!({"setupComplete": {}}).to_string().into(),
            ))
            .await
            .unwrap();
            let start = ws3.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(start.to_text().unwrap()).unwrap(),
                json!({"realtimeInput": {"activityStart": {}}})
            );
            while let Some(Ok(Message::Text(text))) = ws3.next().await {
                let val: Value = serde_json::from_str(&text).unwrap();
                if val["realtimeInput"].get("activityEnd").is_some() {
                    break;
                }
            }
            ws3.send(Message::Text(
                json!({"serverContent": {"inputTranscription": {"text": "Rotated warm!"}}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });

        let pool = Arc::new(StandbyPool::new());
        let cfg = GeminiSessionConfig::default();
        let fast_timings = StandbyTimings {
            socket_ttl: Duration::from_millis(60),
            max_claim_age: Duration::from_millis(120),
            active_window: Duration::from_secs(5),
            ping_interval: Duration::from_secs(10),
            min_rotate_age: Duration::from_millis(10),
            rotate_backoff: Duration::from_millis(5),
        };
        pool.warm(StandbyKey::new(&endpoint, "test-key", &cfg), fast_timings);

        // Wait for conn 1 peer close -> conn 2 -> TTL overlap rotation -> conn 3 ready.
        tokio::time::sleep(Duration::from_millis(160)).await;

        let session = Box::new(
            start_session_with_pool(
                Arc::clone(&pool),
                &endpoint,
                "test-key",
                &cfg,
                false,
                Arc::new(|_| {}),
                Arc::new(|_| {}),
            )
            .unwrap(),
        );
        session.feed_pcm(&vec![0.05_f32; 1600]).unwrap();
        let result = session.finish(Instant::now()).await.unwrap();
        server_task.await.unwrap();

        assert_eq!(result.text, "Rotated warm!");
        assert!(result.timings.standby_hit);
    }

    #[test]
    fn gemini_protocol_tracks_transcript_presence_and_has_no_speech_timeout() {
        assert_eq!(
            GeminiProtocol::NO_SPEECH_FINALIZE_TIMEOUT,
            Some(GEMINI_NO_SPEECH_FINALIZE_TIMEOUT)
        );
        let mut proto = GeminiProtocol::new();
        assert!(!proto.has_transcript());

        // Ignored frame after activityEnd keeps has_transcript == false.
        let ev = proto.on_text(r#"{"serverContent":{}}"#, true).unwrap();
        assert_eq!(ev, ProtocolEvent::Ignore);
        assert!(!proto.has_transcript());

        // Interim text marks speech observed.
        let ev = proto
            .on_text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"hello"}}}"#,
                false,
            )
            .unwrap();
        assert_eq!(ev, ProtocolEvent::Partial("hello".into()));
        assert!(proto.has_transcript());
    }

    #[test]
    fn activity_end_falls_back_to_interim_when_smart_mode_omits_final() {
        let mut proto = GeminiProtocol::new();

        let ev = proto
            .on_text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"Delete it."}}}"#,
                false,
            )
            .unwrap();
        assert_eq!(ev, ProtocolEvent::Partial("Delete it.".into()));

        // ACTIVITY_END before our activityEnd is sent must be ignored.
        let ev = proto
            .on_text(
                r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_END","audioOffset":"1s"}}"#,
                false,
            )
            .unwrap();
        assert_eq!(ev, ProtocolEvent::Ignore);

        // Once activityEnd has been sent, ACTIVITY_END resolves immediately with the interim text.
        let ev = proto
            .on_text(
                r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_END","audioOffset":"1.15s"}}"#,
                true,
            )
            .unwrap();
        assert_eq!(ev, ProtocolEvent::Final("Delete it.".into()));
    }

    #[test]
    fn activity_end_without_speech_or_server_content_resolves_empty() {
        let mut proto = GeminiProtocol::new();
        let ev = proto
            .on_text(
                r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_END","audioOffset":"1s"}}"#,
                true,
            )
            .unwrap();
        assert_eq!(ev, ProtocolEvent::Final(String::new()));

        let mut proto_no_sc = GeminiProtocol::new();
        proto_no_sc
            .on_text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"Scratch that."}}}"#,
                false,
            )
            .unwrap();
        let ev = proto_no_sc
            .on_text(
                r#"{"voiceActivity":{"type":"ACTIVITY_END","audioOffset":"1.2s"}}"#,
                true,
            )
            .unwrap();
        assert_eq!(ev, ProtocolEvent::Final("Scratch that.".into()));
    }

    #[tokio::test]
    async fn smart_mode_activity_end_without_final_resolves_interim_immediately() {
        let (endpoint, server_task) = mock_server(|mut socket, _| async move {
            let _ = socket.next().await; // activityStart
            let mut sent_interim = false;
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let val: Value = serde_json::from_str(&text).unwrap();
                if val["realtimeInput"].get("activityEnd").is_some() {
                    break;
                }
                if !sent_interim {
                    sent_interim = true;
                    socket
                        .send(Message::Text(
                            json!({"serverContent": {"interimInputTranscription": {"text": "Delete it."}}})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                }
            }
            // Simulate SMART mode erasing the edit command: no inputTranscription, only ACTIVITY_END.
            socket
                .send(Message::Text(
                    json!({
                        "serverContent": {},
                        "voiceActivity": {"type": "ACTIVITY_END", "audioOffset": "1.15s"}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        })
        .await;

        let pool = Arc::new(StandbyPool::new());
        let session = Box::new(
            start_session_with_pool(
                pool,
                &endpoint,
                "test-key",
                &GeminiSessionConfig::default(),
                false,
                Arc::new(|_| {}),
                Arc::new(|_| {}),
            )
            .unwrap(),
        );

        session.feed_pcm(&vec![0.1_f32; 2000]).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let stop_at = Instant::now();
        let result = session.finish(stop_at).await.unwrap();
        server_task.await.unwrap();

        assert_eq!(result.text, "Delete it.");
        assert!(
            stop_at.elapsed() < Duration::from_secs(2),
            "should resolve on ACTIVITY_END instead of hanging until finalize timeout"
        );
    }

    #[test]
    fn rejects_remote_cleartext_ws_and_redacts_query_keys() {
        assert!(validate_endpoint("wss://generativelanguage.googleapis.com/ws").is_ok());
        assert!(validate_endpoint("ws://127.0.0.1:8080/ws").is_ok());
        assert!(validate_endpoint("ws://localhost:9000/ws").is_ok());
        assert!(validate_endpoint("ws://example.com/ws").is_err());

        let msg = redact(
            "Failed connecting to wss://host/ws?key=AIzaSecret123&foo=bar".into(),
            "other-secret",
        );
        assert!(!msg.contains("AIzaSecret123"));
        assert!(msg.contains("key=[REDACTED]&foo=bar"));
    }

    #[test]
    fn direct_json_builders_match_expected_wire_format() {
        let pcm = [0x01_u8, 0x02, 0x03, 0x04, 0x05];
        let audio_val: Value = serde_json::from_str(&audio_chunk_json(&pcm)).unwrap();
        assert_eq!(
            audio_val,
            json!({
                "realtimeInput": {
                    "audio": {
                        "mimeType": PCM_MIME_TYPE,
                        "data": BASE64.encode(pcm),
                    }
                }
            })
        );
        let start_val: Value = serde_json::from_str(ACTIVITY_START_JSON).unwrap();
        assert_eq!(start_val, json!({"realtimeInput": {"activityStart": {}}}));
        let end_val: Value = serde_json::from_str(ACTIVITY_END_JSON).unwrap();
        assert_eq!(end_val, json!({"realtimeInput": {"activityEnd": {}}}));
    }
}
