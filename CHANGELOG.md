# Changelog

All notable changes to Vibo are documented in this file.

## [1.7.3] - 2026-12-27

### Added

- **Keep permissions between builds** — `scripts/install-macos.sh` signs with a code signing certificate named `Vibo Local Signing` when there is one (or the one named in `VIBO_SIGN_IDENTITY`), so macOS keeps Microphone and Accessibility permissions from one build to the next. If there is no certificate, the script offers to create one; `--create-certificate` creates it without asking.

### Fixed

- **`--keep-permissions` no longer leaves permissions that don't work** — macOS ignores the old permissions when an ad-hoc signed build changes, but they could still look switched on. The install script now keeps permissions only when the new build has the same signing requirement as the installed one. Otherwise it resets them, with a warning if you passed the flag.

## [1.7.2] - 2026-12-27

### Changed

- **Dependency updates** — Updated `cohere-metal` to `7751b76`. Local Mode no longer risks adding a leftover word from an earlier dictation when the decoder runs to its length limit on a short clip.

## [1.7.1] - 2026-12-27

### Changed

- **The shortcut that ends a recording decides whether Enter is pressed** — Either shortcut can now end a recording, whichever one started it: `Right ⌥` only pastes, `Right ⌘` pastes and presses Enter. Previously the shortcut that started it decided, and the other was ignored.

## [1.7.0] - 2026-12-27

### Added

- **Paste + Enter shortcut** — Tap `Right ⌘` to start dictating and tap it again to paste the transcript and press Enter. Only a quick tap on its own counts, so combos like `⌘C` still work. Change it or turn it off under **Paste + Enter Shortcut** in the menu (`submit_shortcut` in `settings.json`).
- **Enter waits for the paste** — Enter is pressed only after the target app reads the pasted text. If it doesn't within 1.5 s, or you switch apps first, Vibo leaves the text unsent and says so.
- **`enter_sent` in `transcriptions.jsonl`** — Records whether Enter was pressed.

### Changed

- **New default shortcut** — `Right ⌥` replaces `Right ⌥ + Right ⌘`, which is no longer a preset. Saved shortcuts are kept.

## [1.6.0] - 2026-12-23

### Added

- **Polishing status in the menu bar (Local Mode)** — When Splash can't be installed, exits, takes over 60 s to load, or fails a request, the menu bar icon turns amber and the menu shows the reason with **Retry Polishing Model**. A popup announces each failure once, and the warning clears by itself when polishing works again. Previously, raw transcripts were pasted with only a log entry.
- **Model download progress** — The menu shows the download percentage while Splash fetches a model.
- **`post_process_skipped` in `transcriptions.jsonl`** — Records why a Local Mode transcript was pasted unpolished.

### Changed

- **Dictate while Splash loads** — The hotkey works as soon as Cohere is ready (about 0.1 s) instead of after Splash finishes loading (8 s or more). Until then, the raw transcript is pasted immediately, and dictation no longer waits up to 45 s for Splash to recover.
- **Quieter launches** — "Setting up Local Mode…" and "Local Mode ready" now appear only for real installs and downloads. Popups wait until the current dictation finishes.
- **No fixed limit on model downloads** — Setup no longer gives up after 30 minutes while a download is still making progress.

### Fixed

- **Setup cancel race** — A cancelled setup run can no longer stop a Splash server started after it.

## [1.5.1] - 2026-12-22

### Added

- **Raw transcript logging (Local Mode)** — `transcriptions.jsonl` now records `raw_transcript` (Cohere output before post-processing) next to the final `transcript`, so misheard words can be traced to either step. Controlled by the existing `log_transcript_text` setting.

### Changed

- **Repeatable post-processing** — Local Mode post-processing requests now use `temperature: 0`, so the same raw transcript gets consistent edits. Endpoints that reject the parameter are retried without it.

## [1.5.0] - 2026-12-22

### Added

- **Local Mode support check** — Vibo now checks chip (Apple M3+), unified memory (32 GB minimum, 48 GB+ still recommended), and macOS version (26.4+) before offering Local Mode. On unsupported Macs, Local appears greyed out in the **Engine** menu as "Not supported" with the reason, and Vibo never downloads or loads local models. The RAM minimum is skipped when `local_splash_base_url` is set.

### Changed

- **Unsupported Macs already set to Local Mode** — Vibo keeps the saved engine instead of silently switching to Cloud (which would send audio off-device), shows why Local Mode can't run in the menu and when the hotkey is pressed, and leaves the choice to switch with the user.

## [1.4.1] - 2026-12-20

### Changed

- **Migrated Local Mode post-processing from Kapitsa to Splash** — Replaced `KapitsaManager` (`src/local/kapitsa.rs`) with `SplashManager` (`src/local/splash.rs`), targeting Splash's default loopback port (`8000`) and fast all-rounder model (`unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M`).
- **Low-latency Splash sidecar defaults & lifecycle** — Launches `splash serve` with `--language-only --no-webui --max-context 8K --max-concurrent-requests 1 --max-cache-disk 0 --idle-release off --shutdown-timeout 0`, probes `GET /ready` for readiness (falling back to `/v1/models` on HTTP 404), parses model IDs/aliases, hides the Splash model selector and active model name from the menu bar UI (configurable via `local_splash_model` in `settings.json`), and matches all three Splash process shapes (`splash serve`, `launcher.py`, and post-`execve` `-m server.server --binary .../splash`) in orphan reaping.
- **Clean teardown on external quits (`NSApplicationDelegate`)** — Added `ViboAppDelegate` implementing `applicationShouldTerminate:` and `applicationWillTerminate:` so AppleEvent quits (`osascript -e 'quit app "Vibo"'`), macOS logout/restart, and Dock quits run sidecar shutdown before Vibo exits instead of leaving Splash or `vibo-cohere-helper` orphaned.
- **Auto-setup & platform requirements** — Updated `LocalSetupManager` to install `incoai/tap/splash` via Homebrew, enforce Apple M3+ and macOS 26.4+, and wait on Splash's first-run download/preparation/warmup with immediate cancellation support.
- **Settings migration** — Replaced `local_kapitsa_{port,base_url,model}` with `local_splash_{port,base_url,model}` (existing `settings.json` files with legacy `local_kapitsa_*` keys ignore them cleanly while preserving `engine: "local"`).

## [1.3.1] - 2026-12-16

### Added

- **Microphone telemetry logging** — Recorded the resolved CoreAudio input device name (`microphone`) in `~/Library/Logs/Vibo/transcriptions.jsonl` and in the `dictation completed` summary in `vibo.log`.

### Fixed & Updated

- **Signable CohereMetal resource bundle layout** — Structured the bundled `CohereMetal` resources for clean macOS code signing.
- **Dependency updates** — Updated `cohere-metal` to `640c718`, `reqwest` to `0.13.5`, and Cargo patch dependencies.

## [1.3.0] - 2026-12-13

### Added

- **Structured 3-component custom vocabulary (`VocabularyEntry`)** — Upgraded `custom_vocabulary` in `settings.json` from plain strings to structured entries with three fields: canonical `word`, optional `misspellings` (common ASR mishearings/variations), and optional `description` (definition/context). Legacy string arrays deserialize seamlessly for backwards compatibility.
- **Local Mode `{{vocabulary}}` prompt injection** — Added an explicit `{{vocabulary}}` placeholder to `DEFAULT_POST_PROCESS_PROMPT` (auto-upgrading unmodified legacy default prompts on load while leaving customized prompts untouched). In Local Mode, `CohereMetalProvider` expands `{{vocabulary}}` into a structured `<vocabulary>…</vocabulary>` block for Kapitsa post-processing and collapses it cleanly when empty; Cloud Mode continues sending each entry's canonical `word` to Gemini Live's `customVocabulary`.
- **Native macOS Custom Vocabulary editor window** — Replaced the single text-area alert with a dedicated native `NSWindow` editor (`src/macos/vocab_editor.rs`) featuring a 3-column `NSTableView` (**Correct Word**, **Common Misspellings**, **Description / Definition**), inline Add/Update/New/Remove controls, keyboard shortcuts (`↵` to apply, `⌘↵` to save, `Esc` to cancel), and auto-commit of pending form edits on Save, accessible from the menu bar in both Local and Cloud modes.

## [1.2.0] - 2026-12-13

### Performance & Efficiency

- **Local Mode critical-path IPC & health-check elimination** — Removed the serial `GET /v1/models` health round-trip between Cohere Metal ASR and Kapitsa post-processing (verifying managed Kapitsa asynchronously during recording and only running `ensure_ready()` lazily on transport errors), moved default HTTP headers onto the pooled `reqwest::Client`, cached the loaded Cohere model directory to skip redundant per-run `stat()` syscalls, enlarged PCM pipe writes to 64 KiB chunks, rewrote `vibo-cohere-helper`'s `StdinReader` to read raw `f32` PCM directly into an uninitialized `[Float]` buffer (zero intermediate `Data` copies or zero-fill), and relaxed GPU `keepWarm` cadence from 200 ms to 500 ms to cut recording GPU power and actor contention.
- **Tuned Kapitsa sidecar footprint & `--profile fast`** — Updated Vibo-managed Kapitsa launch args to pass `--slots 1 --context 8192 --profile fast`, saving ~1.29 GB of unified memory (23.16 GB → 21.87 GB on M3 Max) and cutting warm prefill latency roughly in half (87 ms → 41–44 ms; median LLM latency ~118 ms → ~96 ms in A/B benchmarks).
- **Pre-quantized zero-copy Cohere Metal export** — Updated automatic Local Mode provisioning (`src/local/setup.rs`) and `scripts/setup-cohere-metal-model.sh` to export Cohere Transcribe 2.0 Nano with `--encoder-quant q8 --decoder-quant q8 --skip-alignment`, halving encoder/decoder GPU memory footprint, eliminating runtime int8 repacking at load, and omitting unused word-timestamp alignment heads (fully backwards-compatible with existing fp16 bundles).
- **Faster Cloud Mode flushing & sleep-aware standby pool** — Batched trailing coalesced PCM audio + `activityEnd` into a single `SinkExt::feed`/`flush` TLS write (skipping pacer wait on finish), replaced per-frame `serde_json::Value` trees with direct pre-sized JSON/base64 string serialization and static control strings, replenished standby sockets immediately on claim for back-to-back dictations, and added `NSWorkspace` system/display sleep observers to pause standby socket rotation while asleep.
- **Audio, visualizer, UI & clipboard pipeline efficiency** — Fixed the 32 ms FFT window vs. 33 ms emit-interval mismatch so all 512-sample FFT windows emit smoothly (~31 Hz instead of discarding ~50%), switched `AudioVisualiser` to `norm_sqr()`, cached FFT plans/Hann windows, stack-allocated `[f32; 9]` levels, matched consumer `park_timeout` to CoreAudio's 10 ms cadence, and replaced per-dictation teardown threads with a persistent worker. Offloaded CoreAudio stream open off `vibo-hotkeys` for instant overlay display, cached `NSColor`/`NSGradient` objects in overlay views and `NSImage` status icons in the tray, deferred `NSMenu` rebuilds to `menuWillOpen:`, moved clipboard pre-snapshotting to dictation start (clearing `PRE_SNAPSHOT` on empty/silent/cancelled/failed runs to prevent retaining up to 64 MiB), and replaced per-paste OS waiter threads + `spawn_blocking` with async `oneshot` + `tokio::sync::Notify` + GCD timers.

## [1.1.0] - 2026-12-13

### Changed

- **8-bit Cohere Metal decoder precision** — Switched `vibo-cohere-helper` from `cohere-metal`'s default 4-bit decoder quantization to full 8-bit (`Engine.DecoderPrecision.int8`) in both eager and lazy model loads, improving accuracy on rare terms, proper nouns, and non-English speech at ~2 ms extra median latency.

## [1.0.2] - 2026-12-13

### Security, Safety & Correctness Hardening

- **FFI soundness & macOS permissions** — Fixed `AXIsProcessTrusted` / `AXIsProcessTrustedWithOptions` extern return types from `bool` to `u8` (`!= 0`), enforced `Send + Sync` on `request_microphone` completion callbacks invoked from AVFoundation background queues, and replaced `open` subprocess spawns with `NSWorkspace::openURL` to eliminate zombie processes.
- **Secret handling & transport security** — Created `settings.json` temp files atomically with `0600` permissions (eliminating the `0644` TOCTOU window) and `sync_all()`, avoided overwriting `settings.json` on non-`NotFound` read errors, redacted secrets in `Debug` impls (`Settings`, `GeminiLiveProvider`, `StandbyKey`) and URL query parameters (`key=`, `access_token=`), and restricted cleartext `ws://` Gemini Live endpoints to loopback hosts only.
- **Reliable clipboard paste & full representation preservation** — Restored the previous clipboard immediately if `Cmd+V` event injection fails, upgraded clipboard snapshotting/restoration to full `NSPasteboardItem` multi-representation fidelity (preserving Finder files, RTF, HTML, and images up to 64 MiB), switched synthetic `Cmd+V` to `CGEventSourceStateID::Private` to avoid modifier collisions, eliminated `unsafe impl Send for MacPending`, and guarded `paste_on_main_sync` against main-thread deadlocks.
- **Dictation state machine & shutdown lifecycle** — Added a `Starting` session phase to close the `HoldOrToggle` startup lock-gap and early-`on_error` races, replaced `Span::enter()` across `.await` with `.instrument(span)`, added warmup epochs and early `spawn_gen` checks to prevent `Local` → `Cloud` Kapitsa leaks, and explicitly flushed `tracing` `WorkerGuard` logs before `NSApplication::terminate:`.
- **UI, audio & local helper hardening** — Fixed the 16-vs-9 FFT waveform bucket mismatch so all 9 bars span 400–4,000 Hz, wired up CoreAudio disconnect detection and resampler error recovery, cached `NSSound` chimes, fixed live shortcut capture preview/modal races and channel disconnect handling, deferred tray menu rebuilds while open, offloaded `transcriptions.jsonl` stats loading off the macOS main thread with a persistent telemetry writer, replaced sleeping overlay threads with GCD `DispatchQueue::after`, capped local PCM buffers and sidecar log sizes (`0600`, 5 MiB), added PID bounds checks and `kapitsa list` timeouts, sanitized non-finite floats and framing errors in `HelperMain.swift`, and removed dead state (`VerifiedConnection`, `noise_floor`, `TranscriptionMode`).
- **Build & setup scripts** — Replaced deprecated `codesign --deep` with explicit helper signing, added `--keep-permissions` to `scripts/install-macos.sh`, and staged `scripts/setup-cohere-metal-model.sh` exports atomically.
- **Seamless Local Mode auto-setup & automated `cohere-metal` bumps** — Embedded the pinned `cohere-metal` commit SHA from `Package.swift` via `build.rs`, added cancellable in-app Local Mode provisioning (`src/local/setup.rs`) that automatically exports Cohere Metal weights, installs Kapitsa via Homebrew, and pulls the configured Kapitsa model when Local Mode is selected, and added a weekly GitHub Actions workflow (`.github/workflows/update-cohere-metal.yml`) plus CI pin/Swift build verification.

## [1.0.1] - 2026-12-13

### Reliability & Bug Fixes

- **Cohere Metal IPC timeout & hang recovery** — Extracted `vibo-cohere-helper` management into `src/local/cohere_helper.rs` with atomic PID tracking, load/transcribe timeouts, and automatic force-kill + respawn if the helper ever hangs; fixed Swift helper truncated-PCM EOF exit (`break readLoop`) and sample-count bounds checks.
- **Custom OpenAI-compatible post-processing endpoints** — Honored custom `local_kapitsa_base_url` overrides without starting or requiring a local Kapitsa binary, and enabled model discovery against custom `/models` endpoints.
- **Sidecar & Kapitsa lifecycle hardening** — Added startup orphan Kapitsa reaping (even in Cloud Mode), graceful `SIGTERM`/`SIGINT` handling, off-main-thread sidecar teardown on quit, exact `--port` token matching, PID-file race protection, shared HTTP health pooling, pure-Rust `PATH` lookup, `spawn_blocking` isolation, strict `:variant` model matching, and fast failure when Kapitsa exits during startup.
- **Telemetry & UI polish** — Measured wall-clock `eos_to_final_ms` in Local Mode for accurate cold-start timelines, updated the **Kapitsa Model** submenu in-place while open, cancelled in-flight dictations on engine switch, and deduplicated native `NSTextView` alert dialogs.

## [1.0.0] - 2026-12-13

### Added

- **Local Mode (Cohere Transcribe 2.0 Nano on Metal + Kapitsa Post-Processing)** — Added a full offline Apple Silicon dictation mode selectable from the menu bar (**Engine → Local — Cohere Metal + Kapitsa**):
  - **Metal GPU ASR (`vibo-cohere-helper`)** — Bundles a resident Swift helper built on [`BradleyFarquharson/cohere-metal`](https://github.com/BradleyFarquharson/cohere-metal) running **Cohere Transcribe 2.0 Nano** directly on Metal kernels (~16 ms median inference once warm) over raw 16 kHz `f32` PCM stdin/stdout IPC with GPU clock keep-warm while recording.
  - **Managed Kapitsa Post-Processing** — Automatically connects to or starts the local **Kapitsa** OpenAI-compatible server (`http://127.0.0.1:13122/v1`, defaulting to `qwen3.6-35b-a3b`), reusing an already-running Kapitsa instance (such as Handy's) without duplicating GPU memory, with connection pooling, `reasoning_effort: "none"` fallback, `<think>` stripping, and raw-transcript fallback on failure.
  - **Post-Processing Prompt Editor & Kapitsa Model Selector** — Added a native **Post-Processing Prompt…** dialog (defaulting to Handy's *"Handy Optimized 200T"* system prompt, with **Reset to Default** and fixed `<transcript>…</transcript>` user framing) and a **Kapitsa Model** submenu populated from local Kapitsa models.
  - **One-Time Model Export Script** — Added `scripts/setup-cohere-metal-model.sh` to export `CohereLabs/cohere-transcribe-2.0-nano` to `~/.cache/cohere-metal/nano`.
  - **Local Latency Telemetry** — Records `asr_ms`, `post_process_ms`, and `post_process_model` in `transcriptions.jsonl` and displays `Last: XXX ms (ASR XX ms · LLM XXX ms)` in the menu bar.

### Changed

- **Smart Mode Always On (Breaking)** — Smart Mode is now permanently enabled in both Cloud Mode (Gemini `SMART`) and Local Mode (Cohere Clean → Kapitsa post-processing). Removed the Smart Mode toggle from the menu bar and `Settings` (existing `settings.json` files remain compatible).

## [0.2.1] - 2026-12-12

### Reliability & Bug Fixes

- **Finalize on `ACTIVITY_END` with interim fallback** — Handled top-level `voiceActivity.type == "ACTIVITY_END"` frames after `activityEnd` so sessions resolve immediately (~100 ms) instead of hanging in **Polishing…** for 15 s when Gemini Smart Mode omits `inputTranscription`/`generationComplete` (for example on edit-like phrases such as *"Delete it."* or *"Scratch that."*), falling back to the last interim transcript when no final transcript was committed.
- **ASR callback deadlock fix & escalating connect timeout** — Replaced the session callback mutex with a re-entrant `CallbackGate` so mid-recording `on_error` handlers can cancel their own session without deadlocking a Tokio worker, and escalated per-attempt WebSocket connect timeouts (2 s, 4 s, 8 s) within the 10 s overall deadline.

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
