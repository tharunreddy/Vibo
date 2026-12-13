//! Local inference infrastructure for Vibo Local Mode:
//! - [`sidecar`]: process-group managed child processes with zombie-free reaping and orphan cleanup
//! - [`kapitsa`]: local Kapitsa LLM server lifecycle & model discovery
//! - [`post_process`]: pooled HTTP client for OpenAI-compatible transcript polishing

pub mod kapitsa;
pub mod post_process;
pub mod sidecar;
