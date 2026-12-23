//! Local inference infrastructure for Vibo Local Mode:
//! - [`sidecar`]: process-group managed child processes with zombie-free reaping and orphan cleanup
//! - [`cohere_helper`]: persistent Swift/Metal `vibo-cohere-helper` IPC manager
//! - [`splash`]: local Splash LLM server lifecycle & model discovery
//! - [`polish_status`]: shared readiness state of the polishing model & launch progress tracking
//! - [`post_process`]: pooled HTTP client for OpenAI-compatible transcript polishing
//! - [`support`]: hardware/macOS requirement check deciding whether Local Mode can run on this Mac
//! - [`setup`]: zero-friction background Local Mode provisioning (Cohere Metal weights, Splash CLI & model)

pub mod cohere_helper;
pub mod polish_status;
pub mod post_process;
pub mod setup;
pub mod sidecar;
pub mod splash;
pub mod support;
