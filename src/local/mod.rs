//! Local inference infrastructure for Vibo Local Mode:
//! - [`sidecar`]: process-group managed child processes with zombie-free reaping and orphan cleanup
//! - [`cohere_helper`]: persistent Swift/Metal `vibo-cohere-helper` IPC manager
//! - [`kapitsa`]: local Kapitsa LLM server lifecycle & model discovery
//! - [`post_process`]: pooled HTTP client for OpenAI-compatible transcript polishing

pub mod cohere_helper;
pub mod kapitsa;
pub mod post_process;
pub mod sidecar;
