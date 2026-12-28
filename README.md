# Vibo

**A fast, lightweight, native macOS menu bar dictation app — with both Cloud and fully offline Local engines.**

[![macOS](https://img.shields.io/badge/macOS-13.0%2B%20%7C%20Apple%20Silicon-000000?logo=apple&logoColor=white)](#requirements)
[![Built with Rust & Swift](https://img.shields.io/badge/built%20with-Rust%20%2B%20Swift-DEA584?logo=rust&logoColor=white)](#development)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[Cloud vs. Local](#cloud-vs-local) · [Quick Start](#quick-start) · [Features](#features) · [Benchmarks](#performance--benchmarks) · [Configuration](#configuration) · [Development](#development)

---

Built directly on AppKit, CoreGraphics, and CoreAudio with **zero Electron or WebView overhead**, Vibo sits quietly in your menu bar (`0%` idle CPU, ~31 MB RAM in Cloud Mode), listens on a global shortcut, polishes your speech into clean prose, and pastes it right at your cursor while preserving your clipboard.

## Cloud vs. Local

Switch engines anytime from the menu bar (**Engine** submenu). Smart Mode post-processing is always enabled in both modes.

| | Cloud Mode (Default) | Local Mode (Fully Offline) |
| :--- | :--- | :--- |
| **Speech Recognition** | **Gemini Transcribe Live 1** (`gemini-transcribe-live-1`) over pre-warmed WebSockets | **Cohere Transcribe 2.0 Nano** on Apple Silicon GPU via [`cohere-metal`](https://github.com/BradleyFarquharson/cohere-metal) |
| **Text Polishing** | Built-in Gemini Smart Mode | Local [**Splash**](https://github.com/incoai/splash) LLM (`unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M` default) with customizable prompt |
| **Median Stop → Paste** | **~299 ms** (~6.7 ms local overhead) | **~175 ms** *(prior Kapitsa `qwen3.6-35b-a3b` baseline; see below)* |
| **Memory Requirement** | **~31 MB RAM** (~44 MB RSS) — runs on any Mac | **Apple Silicon (M3+) with at least 32 GB unified memory — 48 GB+ recommended** |
| **macOS Requirement** | macOS 13.0+ (Apple Silicon or Intel) | macOS 26.4+ on Apple Silicon M3+ (Metal 4 tensor ops + Splash) |
| **Languages & Vocabulary** | Auto-detects 88 languages + up to 1,000 custom vocabulary words | 14 languages (`ar`, `de`, `el`, `en`, `es`, `fr`, `it`, `ja`, `ko`, `nl`, `pl`, `pt`, `vi`, `zh`, or `auto`) + structured custom vocabulary (`word`, `misspellings`, `description`) injected via `{{vocabulary}}` |
| **Privacy / Network** | Streams audio to Gemini Live API | 100% on-device — zero audio or text leaves your Mac |

> [!IMPORTANT]
> **Local Mode RAM Requirement (32 GB Minimum, 48 GB+ Recommended):** Local Mode needs **at least 32 GB** of unified memory, and **preferably 48 GB or more** to run reliably. It keeps both **Cohere Transcribe 2.0 Nano** (~464 MB `q8`/`q8` on Metal GPU) and the local **Splash** post-processing model (`unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M`, ~24 GB download) resident alongside macOS and your everyday apps. On Macs that don't meet the chip, RAM, or macOS requirements, Local appears greyed out in the **Engine** menu as **Not supported** with the reason; use **Cloud Mode** instead (~31 MB RAM). Switching back to Cloud Mode or quitting Vibo immediately releases all local GPU/unified memory.

---

## Requirements

### Common (All Modes)
- **Rust** toolchain supporting **Edition 2024** (`rustc 1.85+`)
- **Xcode Command Line Tools** (`codesign`, `sips`, `iconutil`, `swift`) and `python3`

### Cloud Mode
- **macOS 13.0+** (Apple Silicon or Intel)
- A **Google Gemini API key** with access to `gemini-transcribe-live-1` ([how to create a Gemini API key](https://aistudio.google.com/docs/api-key))

### Local Mode
- **Apple Silicon M3 or newer** with at least 32 GB unified memory (48 GB+ recommended). The RAM minimum doesn't apply when `local_splash_base_url` points to your own server
- **macOS 26.4+** with Swift 6+ (`cohere-metal` uses Metal 4 tensor ops; Splash requires M3+ and macOS 26.4+)
- [**Homebrew**](https://brew.sh) and `python3` (Vibo automatically installs [**Splash**](https://github.com/incoai/splash), downloads and prepares the default LLM model on first start, and exports the Cohere Transcribe 2.0 Nano Metal weights the first time you select Local Mode)

---

## Quick Start

### 1. Build & Install `/Applications/Vibo.app`

```bash
git clone https://github.com/tharunreddy/Vibo.git
cd Vibo
./scripts/install-macos.sh
```

This builds the Rust release binary (and on Apple Silicon, the bundled `vibo-cohere-helper` Swift Metal helper), generates `Vibo.icns`, assembles and signs `/Applications/Vibo.app` with `macos/Entitlements.plist`, and launches Vibo in your menu bar.

#### Keep permissions between builds

macOS sees a changed build as a new app and drops its Microphone and Accessibility permissions, unless both builds are signed with the same certificate. If you don't have one yet, the installer offers to create it: a self-signed certificate named `Vibo Local Signing`, added to your keychain and valid for 10 years. If macOS asks whether `codesign` may use the key, choose **Always Allow**, then grant the permissions one more time. Later installs find the certificate and use it, so your permissions stay.

If you say no, the app is signed ad hoc and you grant the permissions again after each changed build. To create the certificate without being asked, for example from another script, pass `--create-certificate`.

> [!NOTE]
> With a certificate, macOS gives the permissions to any app signed with it as Vibo, not only to one exact build. After **Always Allow**, other software running under your account could use `codesign` to sign an app that way.

To sign with a certificate you already have, set `VIBO_SIGN_IDENTITY` to its name. If you delete or replace the certificate, you'll need to grant the permissions again.

### 2. Set Up Your Engine

#### Option A: Cloud Mode (Recommended for most Macs)
1. Click the **Vibo** icon in the menu bar and choose **Set Gemini API Key…**.
2. Paste your API key — Vibo verifies it immediately and displays the connection RTT.
   - You can also set the `GEMINI_API_KEY` environment variable; Vibo falls back to it whenever `gemini_api_key` in `settings.json` is empty.

> [!TIP]
> **Google AI Pro subscribers** receive **$10/month** in Google Cloud & Gemini API credits through the [Google Developer Program](https://developers.google.com/program), which apply to your paid Gemini API key. See [how to claim monthly AI plan credits in Google AI Studio](https://aistudio.google.com/docs/google-ai-plans#claim-api-credits).

#### Option B: Local Mode (Requires Apple Silicon M3+, macOS 26.4+ & 32 GB+ RAM)
1. Click the **Vibo** icon in the menu bar and select **Engine → Local — Cohere Metal + Splash**.
2. On first use, Vibo automatically handles the entire setup in the background (progress is shown in the menu bar, and switching back to Cloud Mode cancels it cleanly):
   - Exports **Cohere Transcribe 2.0 Nano** Metal weights (~464 MB pre-quantized `q8`/`q8` to `~/.cache/cohere-metal/nano`) from the pinned `cohere-metal` revision.
   - Installs **Splash** via Homebrew (`brew install incoai/tap/splash`) if not already installed.
   - Starts **Splash** with the default recommended model (`unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M`, ~24 GB download), which downloads, prepares, and warms the weights on first run.
   - Lets you dictate as soon as Cohere is ready. Until Splash finishes loading, transcripts are pasted without polishing.
   - Reuses an already-running Splash server on port `8000` when compatible, or manages its own sidecar with clean teardown on mode switch or quit.

### 3. Grant Permissions

Click the **Vibo** menu bar icon and select **Permissions…**, then grant:
- **Microphone** — required to capture voice input.
- **Accessibility** — required for global hotkeys and `Cmd+V` paste injection. Vibo starts listening for your hotkey as soon as Accessibility is granted.

### 4. Dictate Anywhere

Focus any text field and use **`Right ⌥`** (default):

- **Hold** (> 300 ms) and speak, then **release** to transcribe and paste.
- **Tap** to start hands-free recording, then **tap again** to stop and paste.
- Or tap **`Right ⌘`** to start and tap it again to stop, paste, and **press Enter** — for chat boxes and terminals. Only a quick tap on its own counts, so combos like `⌘C` still work.
- **The shortcut that ends a recording decides** whether Enter is pressed, whichever one started it: finish with `Right ⌥` to only paste, or `Right ⌘` to paste and press Enter.
- Press **`Esc`** (or click **`×`** on the floating pill) at any time to cancel.

---

## Features

### Dual-Engine Architecture
- **Pre-Warmed Cloud WebSockets** — Maintains a **Standby Pool** for `gemini-transcribe-live-1` with 45 s overlapped socket rotation and 20 s keepalive pings, manual VAD (`activityStart` / `activityEnd`), up to 1,000 custom vocabulary phrases, and automatic 88-language detection.
- **Native Metal 4 Local Pipeline** — Streams raw 16 kHz `f32` PCM to the resident `vibo-cohere-helper` process over stdin/stdout with GPU clock keep-warm while recording, then polishes the clean transcript through local Splash over pooled loopback HTTP.
- **Dictate While Polishing Loads** — Cohere is ready in about 0.1 s, so dictation works while Splash is still loading; those transcripts are pasted raw (without post-processing or custom vocabulary fixes). If polishing fails or stalls, the menu bar icon turns amber and the menu shows the reason with **Retry Polishing Model**.
- **Editable Local Post-Processing** — Includes a native **Post-Processing Prompt…** dialog (with **Reset to Default** and fixed `<transcript>…</transcript>` framing). The Splash model ID stays hidden in the UI and can be overridden via `local_splash_model` in `settings.json`.

### Native macOS Experience (Zero WebView)
- **Menu Bar Accessory App (`LSUIElement`)** — Dynamic vector status icon: idle sparkle, coral-red listening indicator, cyan-to-violet polishing sparkle, and amber attention badge.
- **Obsidian Floating Pill Overlay** — Non-activating `NSPanel` (forced `DarkAqua`, legible over both Light and Dark windows) positioned on the active display under your cursor, featuring a live 9-bar Hann-window FFT waveform, polishing spinner, and auto-dismissing status notices.
- **Native Audio Feedback** — Crisp `NSSound` start/stop chimes with `Pop` and `Marimba` themes.

### Reliable Hotkeys, Audio & Cursor Paste
- **Flexible Global Hotkeys (`handy-keys`)** — Supports side-specific modifier-only shortcuts (which keep working under macOS Secure Event Input) plus standard modifier + key combos. Includes an **Interactive Shortcut Recorder**, built-in presets (`Right ⌥`, `⌥ + Space`, `Right ⌘`), and three activation modes (**Hold or Toggle**, **Push to Talk**, **Toggle**).
- **Lock-Free Audio Pipeline** — Captures audio via `cpal` into a wait-free SPSC ring buffer (`rtrb`) with zero-allocation mono downmixing, `rubato` FFT resampling to 16 kHz PCM, and detached CoreAudio stream teardown.
- **Receipt-Sequenced Cursor Paste** — Publishes transcripts to `NSPasteboard` as a lazy promise tagged with transient/concealed markers (ignored by clipboard managers like Maccy and Paste), injects a keyboard-layout-aware `Cmd+V` via Carbon TIS + `CGEvent`, waits for the target app's read receipt, and restores your previous clipboard (text, PNG, or TIFF) without clobbering newer copies.
- **Built-in Telemetry & Word Counts** — Displays daily and all-time dictated word counts plus last-run latency breakdown directly in the menu bar, backed by structured JSONL logs on disk.

---

## Performance & Benchmarks

### Footprint
- **Cloud Mode Memory**: **~31 MB** physical memory footprint (~44 MB RSS) in Activity Monitor, `0.0%` idle CPU, and zero idle wakeups thanks to blocking event-driven hotkeys.
- **Compact App Bundle**: **~6.4 MB** `/Applications/Vibo.app` (`4.3 MB` Rust binary + `1.4 MB` Swift Metal helper + chimes/icon).
- **Minimal Local Overhead**: **~4.6–6.7 ms** end-to-end overhead inside Vibo (audio stop/drain, zero-copy PCM IPC, pre-snapshotted clipboard handoff, and cached `Cmd+V` injection).

### Observed Latencies

Live per-run latency is always shown in the Vibo menu bar and recorded in `~/Library/Logs/Vibo/transcriptions.jsonl`.

#### Local Mode (Historical Baseline: `cohere-metal` `q8`/`q8` + prior Kapitsa `qwen3.6-35b-a3b` backend)

Measured across 19 warm real-world dictation sessions on Apple Silicon (`v1.2.0`, 0.8–16.8 s clips, after one-time model load and first prompt prefill — not yet re-measured on Splash + `Qwen3.6-35B-A3B`):

| Stage | Metric | Median (p50) | p90 | Range (min–max) | What it measures |
| --- | --- | ---: | ---: | ---: | --- |
| **Stop → Paste (End-to-End)** | `stop_to_paste_ms` | **175 ms** | 288 ms | 100–289 ms | Releasing the hotkey to polished text pasted at your cursor |
| **Cohere Metal ASR** | `asr_ms` | **35.8 ms** | 55.7 ms | 8.2–71.1 ms | On-GPU Metal 4 8-bit transcription via `vibo-cohere-helper` |
| **Kapitsa Post-Processing** | `post_process_ms` | **135 ms** | 212 ms | 89–226 ms | Local `qwen3.6-35b-a3b` cleanup (`--profile fast`, pooled loopback HTTP) |
| **Audio Stop & Drain** | `stop_to_eos_ms` | **0.2 ms** | 0.3 ms | 0.1–0.6 ms | Hotkey release through lock-free ring-buffer drain |
| **Cursor Paste** | `paste_ms` | **2.8 ms** | 7.2 ms | 1.2–7.5 ms | Pre-snapshotted `NSPasteboard` handoff and cached `Cmd+V` injection |
| **Local Overhead (Vibo)** | `stop_to_paste_ms − (asr_ms + post_process_ms)` | **4.6 ms** | 8.6 ms | 2.3–9.4 ms | Total Vibo overhead outside ASR and LLM inference (drain, IPC, paste) |

#### Cloud Mode (`gemini-transcribe-live-1`)

Measured across 27 real-world **Smart Mode** dictation sessions on macOS with `gemini-transcribe-live-1` (**26/27 warm standby pool hits**, 1 cold connect):

| Stage | Metric | Median (p50) | p90 | Range (min–max) | What it measures |
| --- | --- | ---: | ---: | ---: | --- |
| **Stop → Paste (End-to-End)** | `stop_to_paste_ms` | **299 ms** | 376 ms | 149–500 ms | Releasing the hotkey to text pasted at your cursor |
| **Stop → Final Transcript** | `stop_to_final_ms` | **297 ms** | 373 ms | 146–498 ms | Hotkey release to finalized transcript received |
| **Server Finalization** | `eos_to_final_ms` | **294 ms** | 370 ms | 143–488 ms | `activityEnd` sent to final Gemini response |
| **Local Overhead (Vibo)** | `stop_to_paste_ms − eos_to_final_ms` | **6.7 ms** | 13.3 ms | 3.5–24.0 ms | Total local time in Vibo (stop, drain, flush, and paste) |
| **Audio Stop & Flush** | `stop_to_eos_ms` | **3.6 ms** | 11.1 ms | 1.8–21.1 ms | Hotkey release through ring-buffer drain, resampler flush, and `activityEnd` sent |
| **Cursor Paste** | `paste_ms` | **2.2 ms** | 2.7 ms | 0.9–7.6 ms | Pre-snapshotted `NSPasteboard` handoff and cached `Cmd+V` injection |
| **WebSocket Attach (Warm)** | `connect_ms` | **0.3 ms** | 0.3 ms | 0.1–0.5 ms | Claiming a pre-warmed socket from the Standby Pool |
| **WebSocket Attach (Cold)\*** | `connect_ms` | **312 ms** | 424 ms | 214–486 ms | Fresh TLS + WebSocket handshake + setup (when standby pool is cold) |
| **Microphone Startup** | `mic_ready_ms` | **81 ms** | 89 ms | 67–92 ms | Opening CoreAudio input stream (varies by audio device) |

> \*Cold connect stats are across 21 logged cold-start sessions (1 occurred in the 27-session `gemini-transcribe-live-1` sample, at 371 ms). Over 97% of Cloud Mode end-to-end latency is Gemini server finalization (`eos_to_final_ms`), which varies with network RTT and utterance length.

---

## Configuration

Settings are saved atomically (with `0600` file permissions) at:

```text
~/Library/Application Support/Vibo/settings.json
```

Most options can be configured directly from the menu bar; advanced options can be edited by choosing **Open settings.json** from the menu bar.

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `engine` | `string` | `"cloud"` | Active dictation engine: `"cloud"` (Gemini Live) or `"local"` (Cohere Metal + Splash). |
| `gemini_api_key` | `string` | `""` | Gemini API key (falls back to `$GEMINI_API_KEY` if empty). Also supports `auth_tokens/...` ephemeral tokens. |
| `gemini_live_endpoint` | `string` | `wss://generativelanguage.googleapis.com/.../BidiGenerateContent` | Custom `ws://` or `wss://` Gemini Live endpoint URL. |
| `language_codes` | `string[]` | `[]` | Optional BCP-47 language hints for Cloud Mode (e.g. `["en-US"]`). Empty enables automatic 88-language detection. |
| `custom_vocabulary` | `object[]` | `[]` | Up to 1,000 structured entries `{"word": "Splash", "misspellings": ["Splat"], "description": "Local Metal LLM server"}` (also accepts legacy plain strings). Cloud Mode biases Gemini Live on `word`; Local Mode expands all 3 fields at `{{vocabulary}}` in `post_process_prompt`. |
| `local_asr_model_dir` | `string` | `""` | Exported `cohere-metal` model directory. Empty uses `$COHERE_METAL_DIR` or `~/.cache/cohere-metal/nano`. |
| `local_asr_language` | `string` | `"en"` | Cohere Transcribe 2.0 Nano language (`ar`, `de`, `el`, `en`, `es`, `fr`, `it`, `ja`, `ko`, `nl`, `pl`, `pt`, `vi`, `zh`, or `auto`). |
| `local_splash_port` | `number` | `8000` | Loopback port for local Splash server (matches Splash's default to reuse an already-loaded model). |
| `local_splash_base_url` | `string` | `""` | Optional custom OpenAI-compatible base URL. Empty uses `http://127.0.0.1:<local_splash_port>/v1`. |
| `local_splash_model` | `string` | `"unsloth/Qwen3.6-35B-A3B-GGUF:UD-Q4_K_M"` | Splash model ID used for local post-processing (legacy `local_kapitsa_*` keys in `settings.json` are ignored in favor of Splash defaults). |
| `post_process_prompt` | `string` | *(Handy Optimized 200T + `{{vocabulary}}`)* | System prompt sent to Splash for local post-processing (editable from the menu bar). Include `{{vocabulary}}` where custom vocabulary entries should be injected (omitted cleanly when empty). |
| `shortcut` | `string` | `"option_right"` | `handy-keys` binding string (e.g. `"option+space"`, `"option_right"`, `"command_right"`). |
| `submit_shortcut` | `string` | `"command_right"` | Second shortcut that toggles recording. Ending a recording with it pastes and presses Enter, whichever shortcut started it. `""` turns it off; so does a binding that clashes with `shortcut`. |
| `shortcut_activation` | `string` | `"hold_or_toggle"` | `"hold_or_toggle"`, `"push_to_talk"`, or `"toggle"`. |
| `hold_threshold_ms` | `number` | `300` | Hold duration (ms) distinguishing hold vs. tap in `hold_or_toggle` mode. |
| `microphone` | `string \| null` | `null` | Exact input device name, or `null` for System Default. |
| `overlay_position` | `string` | `"bottom"` | Floating pill vertical position: `"bottom"` or `"top"`. |
| `sound_feedback` | `bool` | `true` | Enable/disable start and stop chimes. |
| `sound_theme` | `string` | `"pop"` | Chime sound theme: `"pop"` or `"marimba"`. |
| `sound_volume` | `number` | `0.7` | Chime playback volume (`0.0`–`1.0`). |
| `append_trailing_space` | `bool` | `true` | Append a trailing space after each pasted transcript (never when Enter follows). |
| `preserve_clipboard` | `bool` | `true` | Restore previous clipboard contents after the target app reads the paste. |
| `launch_at_login` | `bool` | `false` | Register/unregister macOS Login Item via `SMAppService`. |
| `log_transcript_text` | `bool` | `true` | Include transcript text (final and, in Local Mode, raw) in `transcriptions.jsonl` (application logs never include transcript text). |
| `log_level` | `string` | `"info"` | Tracing log level (overridden by `RUST_LOG` when set). |

> [!NOTE]
> **Secure Event Input:** When macOS Secure Keyboard Entry is active (for example, in a password field or Terminal with Secure Keyboard Entry enabled), macOS blocks global shortcuts that include regular keys (such as `⌥ + Space`). Modifier-only shortcuts like the default `Right ⌥` and `Right ⌘` continue working normally.

---

## Logs & Telemetry

Choose **Open Logs Folder** from the menu bar or inspect `~/Library/Logs/Vibo/`:

- **`vibo.log.YYYY-MM-DD`** — Daily-rotating structured logs via `tracing` (7-day retention). Transcript text is never written to application logs.
- **`transcriptions.jsonl`** — Append-only per-dictation latency records (`schema_version: 1`) containing:
  - `outcome` (`success`, `empty`, `silent`, `failed`, `cancelled`), `mode`, `model`, `microphone`, `standby_hit`
  - Latency milestones in ms: `audio_duration_ms`, `mic_ready_ms`, `connect_ms`, `first_partial_ms`, `stop_to_eos_ms`, `eos_to_final_ms`, `asr_ms`, `post_process_ms`, `post_process_model`, `stop_to_final_ms`, `paste_ms`, `stop_to_paste_ms`
  - `enter_sent` for the paste + Enter shortcut: `false` if the app didn't read the paste within 1.5 s or you switched apps
  - `post_process_skipped` when a Local Mode transcript was pasted unpolished: `loading`, `unavailable`, `failed` (the request failed), or `unusable_reply` (an empty or cut-off reply)
  - `transcript_chars`, `transcript_words`, and (when `log_transcript_text` is `true`) `transcript` plus, in Local Mode, `raw_transcript` (Cohere output before post-processing)

---

## Development

```bash
# Check formatting and lints (matches CI)
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings

# Run unit tests
cargo test

# Run locally in debug mode (logs also print to stderr when attached to a TTY)
RUST_LOG=debug cargo run
```

---

## Acknowledgments & Credits

Vibo's Local Mode and architecture build on outstanding open-source work:

- **[`cohere-metal`](https://github.com/BradleyFarquharson/cohere-metal)** by **[Bradley Farquharson](https://github.com/BradleyFarquharson)** (MIT License) — hand-written Metal 4 GPU kernels and Swift engine powering Vibo's local Cohere Transcribe 2.0 Nano ASR.
- **[Cohere Transcribe 2.0 Nano](https://huggingface.co/CohereLabs/cohere-transcribe-2.0-nano)** by **Cohere Labs** (Apache 2.0) — the speech recognition model behind Local Mode.
- **[Splash](https://github.com/incoai/splash)** by **[Inco AI](https://inco.ai)** (Apache 2.0) — fast local Apple Silicon LLM inference server powering Vibo's local transcript post-processing.
- **[Handy](https://github.com/cjpais/Handy)** — `handy-keys` global shortcut library and local sidecar/post-processing design inspiration.

---

## License

MIT — see [LICENSE](LICENSE).

---

*Vibo is an independent open-source project and is not affiliated with or endorsed by Google, Cohere, or Nace AI. Gemini is a trademark of Google LLC.*
