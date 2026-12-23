//! Pluggable ASR provider boundary.
//!
//! Ships with:
//! - [`gemini_live::GeminiLiveProvider`] (`gemini-transcribe-live-1`, Cloud Smart Mode)
//! - [`cohere_metal::CohereMetalProvider`] (Cohere Transcribe 2.0 Nano via Metal + Splash post-processing)

pub mod cohere_metal;
pub mod gemini_live;
pub mod ws_session;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub type TextCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Per-session ASR latency milestones measured inside the provider/transport layer.
#[derive(Debug, Default, Clone)]
pub struct AsrTimings {
    /// True when a pre-warmed standby connection was claimed instead of opening a cold socket.
    pub standby_hit: bool,
    /// Session start → ready to accept audio (WebSocket `setupComplete` + `activityStart`).
    pub connect_ms: Option<f64>,
    /// First audio frame sent → first partial transcript received.
    pub first_partial_ms: Option<f64>,
    /// Caller requested finish → final queued audio flushed and end-of-stream sent.
    pub stop_to_eos_ms: Option<f64>,
    /// End-of-stream sent → server/local pipeline delivered the finalized transcript.
    pub eos_to_final_ms: Option<f64>,
    /// Local ASR inference time (Cohere Metal), if applicable.
    pub asr_ms: Option<f64>,
    /// Local LLM post-processing time (Splash), if applicable.
    pub post_process_ms: Option<f64>,
    /// Post-processing model ID used (e.g. `unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M`), if applicable.
    pub post_process_model: Option<String>,
    /// Why the raw transcript was used instead of a polished one: `loading`, `unavailable`,
    /// `failed`, or `unusable_reply`.
    pub post_process_skipped: Option<&'static str>,
}

/// Completed transcription output paired with its measured ASR timings.
#[derive(Debug, Clone)]
pub struct AsrResult {
    pub text: String,
    /// ASR output before local LLM post-processing, if the provider runs a separate step.
    pub raw_text: Option<String>,
    pub timings: AsrTimings,
}

/// One active transcription session (Cloud or Local).
pub trait AsrSession: Send {
    /// Feeds 16 kHz mono f32 samples (-1.0..=1.0) into the session.
    fn feed_pcm(&self, samples: &[f32]) -> Result<(), String>;
    /// Flushes remaining audio and awaits the final transcript and latency timings.
    fn finish(
        self: Box<Self>,
        stop_requested_at: std::time::Instant,
    ) -> Pin<Box<dyn Future<Output = Result<AsrResult, String>> + Send>>;
    /// Aborts immediately and suppresses any subsequent callbacks.
    fn cancel(self: Box<Self>);
}

/// Pluggable ASR backend (Cloud or Local).
pub trait AsrProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn model(&self) -> &str;
    fn mode_label(&self) -> &'static str;

    /// Returns a human-readable warning if this provider is missing local prerequisites.
    fn readiness_warning(&self) -> Option<String> {
        None
    }

    fn start_session(
        &self,
        on_partial: TextCallback,
        on_error: TextCallback,
    ) -> Result<Box<dyn AsrSession>, String>;

    /// Optionally pre-warms a standby connection for zero-latency start.
    fn warm(&self) {}

    /// Releases any idle pre-warmed resources.
    fn clear_warm(&self) {}

    /// Verifies credentials and endpoint reachability, returning handshake RTT in ms.
    fn test_connection(&self) -> Pin<Box<dyn Future<Output = Result<u64, String>> + Send + '_>>;
}
