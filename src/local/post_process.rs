//! Pooled OpenAI-compatible HTTP client for local Splash transcript post-processing.
//!
//! Keeps loopback TCP connections warm across dictations, requests non-thinking output
//! (`reasoning_effort: "none"`) at `temperature: 0` for repeatable edits, with automatic
//! 400/422 retry (dropping both optional parameters) + rejection caching, and
//! strips any stray `<think>...</think>` or invisible Unicode characters from responses.

use crate::settings;
use crate::telemetry;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub const POST_PROCESS_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ERROR_BODY_CHARS: usize = 512;

#[derive(Debug, Clone)]
pub struct PostProcessResult {
    pub text: String,
    pub duration_ms: f64,
}

#[derive(Debug, Clone)]
pub(crate) enum PostProcessError {
    /// Failed to establish or complete the HTTP transport (e.g. Splash not running yet).
    Transport(String),
    /// Server responded with an error, timed out, or returned an invalid/empty completion.
    Other(String),
    /// Server is working, but this reply can't be used (e.g. empty because the transcript was
    /// only filler words, or cut off at the output limit).
    UnusableReply(String),
}

impl PostProcessError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::Transport(msg) | Self::Other(msg) | Self::UnusableReply(msg) => msg,
        }
    }
}

#[derive(Debug, Serialize)]
struct ChatMessage {
    role: &'static str,
    content: String,
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest {
    model: String,
    messages: Vec<ChatMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessageResponse,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatMessageResponse {
    content: Option<String>,
}

fn optional_param_rejections() -> &'static Mutex<HashSet<String>> {
    static REJECTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    REJECTED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn endpoint_key(base_url: &str, model: &str) -> String {
    format!("{}|{}", base_url.trim_end_matches('/'), model.trim())
}

fn optional_params_rejected(key: &str) -> bool {
    optional_param_rejections()
        .lock()
        .map(|set| set.contains(key))
        .unwrap_or(false)
}

fn remember_optional_params_rejection(key: String) {
    if let Ok(mut set) = optional_param_rejections().lock() {
        set.insert(key);
    }
}

pub(crate) fn is_loopback(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Pair of lazily-initialized pooled HTTP clients: one bypassing system proxies for
/// loopback endpoints and one honoring system proxies for remote endpoints.
pub(crate) struct HttpClientPair {
    direct: OnceLock<reqwest::Client>,
    proxied: OnceLock<reqwest::Client>,
}

impl HttpClientPair {
    pub(crate) const fn new() -> Self {
        Self {
            direct: OnceLock::new(),
            proxied: OnceLock::new(),
        }
    }

    pub(crate) fn get_or_build(
        &self,
        base_url: &str,
        configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<&reqwest::Client, String> {
        let direct = is_loopback(base_url);
        let slot = if direct { &self.direct } else { &self.proxied };
        if let Some(client) = slot.get() {
            return Ok(client);
        }
        let mut builder = configure(reqwest::Client::builder());
        if direct {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| format!("Failed to build Splash HTTP client: {e}"))?;
        Ok(slot.get_or_init(|| client))
    }
}

fn shared_client(base_url: &str) -> Result<&'static reqwest::Client, String> {
    static CLIENTS: HttpClientPair = HttpClientPair::new();
    CLIENTS.get_or_build(base_url, |b| {
        b.default_headers(default_headers())
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            .tcp_keepalive(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(10))
    })
}

fn default_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(concat!("Vibo/", env!("CARGO_PKG_VERSION"))),
    );
    headers
}

/// Strips invisible zero-width and BOM characters that some LLMs emit.
pub fn strip_invisible_chars(s: &str) -> String {
    s.replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], "")
}

/// Strips a leading `<think>...</think>` block if an endpoint leaves reasoning in `content`.
pub fn strip_think_block(s: &str) -> &str {
    if let Some(rest) = s.trim_start().strip_prefix("<think>")
        && let Some(end) = rest.find("</think>")
    {
        return rest[end + "</think>".len()..].trim_start();
    }
    s
}

/// Sends `raw_transcript` wrapped in `<transcript>...</transcript>` to Splash using
/// `system_prompt` verbatim, returning the cleaned text and wall-clock latency in ms.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn post_process(
    base_url: &str,
    model: &str,
    system_prompt: &str,
    raw_transcript: &str,
) -> Result<PostProcessResult, String> {
    post_process_checked(base_url, model, system_prompt, raw_transcript)
        .await
        .map_err(PostProcessError::into_message)
}

/// Variant of [`post_process`] that distinguishes connection/transport failures from
/// HTTP/completion errors so Local Mode can lazily recover Splash only when unreachable.
pub(crate) async fn post_process_checked(
    base_url: &str,
    model: &str,
    system_prompt: &str,
    raw_transcript: &str,
) -> Result<PostProcessResult, PostProcessError> {
    let trimmed_input = raw_transcript.trim();
    if trimmed_input.is_empty() {
        return Ok(PostProcessResult {
            text: String::new(),
            duration_ms: 0.0,
        });
    }

    let started_at = Instant::now();
    let result = tokio::time::timeout(
        POST_PROCESS_TIMEOUT,
        send_request(base_url, model, system_prompt, trimmed_input),
    )
    .await
    .map_err(|_| {
        PostProcessError::Other(format!(
            "Splash post-processing timed out after {}s",
            POST_PROCESS_TIMEOUT.as_secs()
        ))
    })??;

    let without_invisible = strip_invisible_chars(&result);
    let cleaned = strip_think_block(&without_invisible).trim().to_string();
    if cleaned.is_empty() {
        return Err(PostProcessError::UnusableReply(
            "Splash post-processing returned an empty response".to_string(),
        ));
    }

    Ok(PostProcessResult {
        text: cleaned,
        duration_ms: telemetry::ms(started_at.elapsed()),
    })
}

async fn send_request(
    base_url: &str,
    model: &str,
    system_prompt: &str,
    raw_transcript: &str,
) -> Result<String, PostProcessError> {
    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/chat/completions");
    let client = shared_client(base).map_err(PostProcessError::Other)?;

    let key = endpoint_key(base, model);
    let send_optional = !optional_params_rejected(&key);
    let mut request_body = ChatCompletionRequest {
        model: model.trim().to_string(),
        messages: vec![
            ChatMessage {
                role: "system",
                content: system_prompt.trim().to_string(),
            },
            ChatMessage {
                role: "user",
                content: settings::format_post_process_user_message(raw_transcript),
            },
        ],
        stream: false,
        reasoning_effort: send_optional.then(|| "none".to_string()),
        temperature: send_optional.then_some(0.0),
    };

    let mut response = client
        .post(&url)
        .json(&request_body)
        .send()
        .await
        .map_err(|e| PostProcessError::Transport(format!("Splash HTTP request failed: {e}")))?;
    let mut status = response.status();

    if !status.is_success() && matches!(status.as_u16(), 400 | 422) && send_optional {
        let err_body = response.text().await.unwrap_or_default();
        tracing::info!(
            status = %status,
            error = %err_body,
            "Splash rejected the request; retrying without reasoning_effort and temperature"
        );
        request_body.reasoning_effort = None;
        request_body.temperature = None;
        response = client
            .post(&url)
            .json(&request_body)
            .send()
            .await
            .map_err(|e| PostProcessError::Transport(format!("Splash HTTP retry failed: {e}")))?;
        status = response.status();
        if status.is_success() {
            remember_optional_params_rejection(key);
        }
    }

    if !status.is_success() {
        let raw_error = response.text().await.unwrap_or_default();
        let truncated: String = raw_error
            .trim()
            .chars()
            .take(MAX_ERROR_BODY_CHARS)
            .collect();
        return Err(PostProcessError::Other(format!(
            "Splash request failed ({status}): {truncated}"
        )));
    }

    let completion: ChatCompletionResponse = response.json().await.map_err(|e| {
        PostProcessError::Other(format!("Failed to parse Splash response JSON: {e}"))
    })?;

    let Some(choice) = completion.choices.into_iter().next() else {
        return Err(PostProcessError::Other(
            "Splash response contained no choices".to_string(),
        ));
    };

    if choice.finish_reason.as_deref() == Some("length") {
        return Err(PostProcessError::UnusableReply(
            "Splash response was truncated at output token limit".to_string(),
        ));
    }

    choice.message.content.ok_or_else(|| {
        PostProcessError::UnusableReply("Splash response choice contained no content".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_mock_server(
        responses: Vec<(&'static str, String)>,
    ) -> (String, tokio::sync::mpsc::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(8);

        tokio::spawn(async move {
            for (status, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16_384];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = tx.send(req).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        (format!("http://{addr}/v1"), rx)
    }

    #[test]
    fn strips_think_blocks_and_invisible_chars() {
        assert_eq!(
            strip_think_block("<think>pondering...</think>Cleaned text."),
            "Cleaned text."
        );
        assert_eq!(
            strip_think_block("  \n<think>multi\nline</think>\n  Cleaned text."),
            "Cleaned text."
        );
        assert_eq!(strip_think_block("Cleaned text."), "Cleaned text.");
        assert_eq!(
            strip_invisible_chars("Hello\u{200B} \u{FEFF}world\u{200D}!"),
            "Hello world!"
        );
        let bom_think = strip_invisible_chars("\u{FEFF}<think>hidden</think>Visible.");
        assert_eq!(strip_think_block(&bom_think), "Visible.");
    }

    #[tokio::test]
    async fn sends_verbatim_system_prompt_and_wrapped_transcript() {
        let body = serde_json::json!({
            "choices": [{
                "message": {"content": "<think>ignored</think>Hello\u{200B}, world!"},
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let (base_url, mut rx) = spawn_mock_server(vec![("200 OK", body)]).await;

        let res = post_process(
            &base_url,
            "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M",
            "System prompt verbatim",
            "um hello world",
        )
        .await
        .unwrap();
        assert_eq!(res.text, "Hello, world!");

        let raw_req = rx.recv().await.unwrap();
        let json_body = raw_req.split("\r\n\r\n").nth(1).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(json_body).unwrap();
        assert_eq!(parsed["model"], "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M");
        assert_eq!(parsed["reasoning_effort"], "none");
        assert_eq!(parsed["temperature"], 0.0);
        assert_eq!(parsed["messages"][0]["role"], "system");
        assert_eq!(parsed["messages"][0]["content"], "System prompt verbatim");
        assert_eq!(parsed["messages"][1]["role"], "user");
        assert_eq!(
            parsed["messages"][1]["content"],
            "<transcript>\num hello world\n</transcript>"
        );
    }

    #[tokio::test]
    async fn retries_without_optional_params_on_400() {
        let ok_body = serde_json::json!({
            "choices": [{
                "message": {"content": "Polished sentence."},
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let (base_url, mut rx) = spawn_mock_server(vec![
            (
                "400 Bad Request",
                r#"{"error":"unknown field reasoning_effort"}"#.to_string(),
            ),
            ("200 OK", ok_body),
        ])
        .await;

        let res = post_process(&base_url, "test-retry-model", "sys", "raw text")
            .await
            .unwrap();
        assert_eq!(res.text, "Polished sentence.");

        let req1 = rx.recv().await.unwrap();
        let req2 = rx.recv().await.unwrap();
        assert!(req1.contains("reasoning_effort"));
        assert!(!req2.contains("reasoning_effort"));
        assert!(req1.contains("temperature"));
        assert!(!req2.contains("temperature"));
    }

    #[tokio::test]
    async fn rejects_truncated_length_response() {
        let body = serde_json::json!({
            "choices": [{
                "message": {"content": "Cut off"},
                "finish_reason": "length"
            }]
        })
        .to_string();
        let (base_url, _rx) = spawn_mock_server(vec![("200 OK", body)]).await;

        let err = post_process(
            &base_url,
            "unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M",
            "sys",
            "raw",
        )
        .await
        .unwrap_err();
        assert!(err.contains("truncated"));
    }
}
