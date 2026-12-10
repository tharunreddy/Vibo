# Changelog

All notable changes to Vibo are documented in this file.

## [0.2.0] - 2026-12-10

### Changed

- **Migrated to Gemini Transcribe Live 1 (`gemini-transcribe-live-1`)** — Replaced `gemini-3.5-transcribe-live` across the live WebSocket ASR provider, menu bar UI, prompts, telemetry tests, and documentation (including 88-language automatic detection).

## [0.1.2] - 2026-11-28

### Reliability & Bug Fixes

- **Fast no-speech finalization timeout (2.5 s)** — Prevents the overlay from getting stuck in **Polishing…** for 15 s when accidental silent/empty audio is sent to Gemini Live. Once `activityEnd` is sent, if no partial or committed transcript was ever received, the session resolves cleanly as `empty` after 2.5 s (anchored to `activityEnd` so cold connects never eat into the budget, and unaffected by keepalive pings).
- **Immediate polishing cancellation & `run_seq` isolation** — Pressing `Esc` or clicking `×` while polishing now immediately aborts the in-flight finalization task and WebSocket stream (re-warming the standby socket right away), and guards state/UI transitions by `run_seq` so a cancelled run can never interfere with a subsequent dictation.

## [0.1.1] - 2026-11-27

### Performance & Reliability

- **Overlapped 45 s Standby Pool rotation & peer-close recovery** — Proactively rotates pre-warmed Gemini Live sockets at 45 s (with overlap and a 54 s max claim age) and reconnects on peer close during the 15-minute active window, eliminating the 60 s server idle cliff (`code 1008`) and keeping standby warm hits near 100%.
- **~20 ms lower stop-to-EOS latency** — Gates CoreAudio capture atomically, unparks the audio consumer immediately to flush the resampler in <1 ms, detaches synchronous CoreAudio stream teardown to a background thread, and measures `stop_to_eos_ms` from the true stop request timestamp.
- **Zero idle polling wakeups** — Replaced the 10 ms hotkey polling loop with blocking event-driven `KeyboardListener::recv()`, and parked the background monitor on `tokio::sync::Notify` when Accessibility is granted and a modifier-only shortcut is active (`0.0%` idle CPU, `0` idle wakeups/s).
- **Faster pasting & lazy tray updates** — Pre-snapshots the clipboard in parallel while Gemini finalizes (eliminating 100+ ms paste tail spikes on heavy/promised clipboard items), caches Carbon TIS `Cmd+V` keycode resolution per keyboard layout, and defers CoreAudio input device enumeration to `menuWillOpen:`.

## [0.1.0] - 2026-11-26

### Added

- Initial pure-Rust native macOS menu bar dictation app powered by Gemini 3.5 Transcribe Live (`gemini-3.5-transcribe-live`).
- Smart Mode & Verbatim Mode, custom vocabulary biasing (up to 1,000 terms), and 85+ automatic language detection.
- Lock-free `cpal` + `rtrb` + `rubato` 16 kHz audio capture pipeline and 9-bar Hann-window FFT floating pill overlay (`NSPanel`).
- Global modifier-only and keyed shortcuts via `handy-keys`, receipt-sequenced `NSPasteboard` + `CGEvent` cursor pasting, daily/total word counts, and structured JSONL latency telemetry.
