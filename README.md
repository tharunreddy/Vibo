# Vibo

**Vibo** is a **low-latency, low-RAM** native macOS menu bar dictation app supporting both:

- **Cloud Mode** — **Gemini Transcribe Live 1** (`gemini-transcribe-live-1`, Smart Mode) over pre-warmed bidirectional WebSockets (~300 ms stop-to-paste, ~7 ms local overhead).
- **Local Mode** — **Cohere Transcribe 2.0 Nano** running natively on Apple Silicon GPU via [`BradleyFarquharson/cohere-metal`](https://github.com/BradleyFarquharson/cohere-metal) + local **Kapitsa** LLM post-processing (`qwen3.6-35b-a3b`) (~180 ms stop-to-paste: ~30 ms ASR + ~139 ms post-processing).

Built directly on AppKit, CoreGraphics, and CoreAudio with zero Electron or WebView overhead, Vibo keeps a ~31 MB RAM footprint in Cloud Mode, cleanly reclaims local GPU/unified memory when switching modes or quitting, and pastes finalized transcripts straight at your cursor while preserving your clipboard.

---

## Performance & Footprint

Designed from the ground up to stay fast and out of your way:

- **Low RAM Footprint**: **~31 MB** physical memory footprint (~44 MB RSS) in Activity Monitor — no Electron, WebView, or browser runtime.
- **Tiny App Bundle**: **~3.9 MB** `/Applications/Vibo.app` (**3.4 MB** native release binary).
- **Sub-Second Dictation (~7 ms Local Overhead)**: Pre-warmed standby WebSockets, a lock-free audio capture ring buffer with detached CoreAudio teardown, clipboard pre-snapshotting, and blocking event-driven hotkeys (zero idle wakeups) keep Vibo's local stop-to-paste overhead to **~7 ms**.

---

## Features

- **Cloud Mode (Gemini Transcribe Live 1)** — Connects to `gemini-transcribe-live-1` in **Smart Mode** over bidirectional WebSockets with manual VAD (`activityStart` / `activityEnd`), a pre-warmed **Standby Pool** (45 s overlapped socket rotation with 20 s keepalive pings), up to 1,000 custom vocabulary phrases, and automatic 88-language detection.
- **Local Mode (Cohere Metal + Kapitsa)** —
  - Runs **Cohere Transcribe 2.0 Nano** on Apple Silicon GPU via a bundled persistent Swift helper (`vibo-cohere-helper`) built on `cohere-metal`, streaming raw 16 kHz `f32` PCM over stdin/stdout with GPU clock keep-warm while recording.
  - Polishes clean transcripts via local **Kapitsa** (`http://127.0.0.1:13122/v1`, defaulting to `qwen3.6-35b-a3b`), automatically reusing an already-running Kapitsa instance or managing a sidecar with clean teardown on mode switch or quit.
  - Includes a native **Post-Processing Prompt…** editor (with **Reset to Default** and fixed `<transcript>…</transcript>` user framing) and a **Kapitsa Model** menu selector.
- **Native macOS UI (Zero WebView)** —
  - Menu bar accessory app (`LSUIElement`) with a dynamic vector status icon (idle sparkle, coral-red listening indicator, cyan-to-violet polishing sparkle, and amber attention badge).
  - Non-activating dark obsidian floating pill overlay (`NSPanel`, forced `DarkAqua`) with a live 9-bar Hann-window FFT waveform, polishing spinner, and auto-dismissing status notices—legible over both Light and Dark windows and positioned on the screen under your cursor.
  - Native `NSSound` start/stop chimes (`Pop` and `Marimba` themes).
- **Flexible Global Hotkeys** — Powered by `handy-keys`, supporting side-specific modifier-only shortcuts (immune to macOS Secure Event Input) as well as standard modifier + key combos:
  - **Default**: `Right ⌥ + Right ⌘` (`option_right+command_right`)
  - **Activation modes**: **Hold or Toggle** (default: hold > 300 ms for push-to-talk, tap to toggle), **Push to Talk**, or **Toggle**.
  - **Interactive Shortcut Recorder** and presets (`Right ⌥ + Right ⌘`, `⌥ + Space`, `Right ⌥`, `Right ⌘`) in the menu bar.
  - Press `Esc` while listening or polishing to cancel immediately.
- **Receipt-Sequenced Cursor Paste** — Publishes transcripts to `NSPasteboard` as a lazy promise tagged with transient/concealed markers (so clipboard managers like Maccy and Paste ignore them), injects a keyboard-layout-aware `Cmd+V` via Carbon TIS + `CGEvent`, waits for the target app's read receipt, and restores your previous clipboard (text, PNG, or TIFF) without clobbering newer copies.
- **Lock-Free Audio Pipeline** — Captures audio via `cpal` into a wait-free SPSC ring buffer (`rtrb`) with zero-allocation mono downmixing and `rubato` FFT resampling to 16 kHz mono PCM16LE.
- **Built-in Stats & Latency Telemetry** — Tracks daily and all-time dictated word counts plus last-run latency (`stop_to_paste_ms`, server latency, warm/cold standby) directly in the menu bar, with structured JSONL telemetry on disk.

---

## Requirements

- **macOS 13.0+** for Cloud Mode; **macOS 26+ on Apple Silicon** with Swift 6+ for Local Mode (`cohere-metal` uses Metal 4 tensor ops)
- **Rust** toolchain supporting **Edition 2024** (`rustc 1.85+`)
- **Xcode Command Line Tools** (`codesign`, `sips`, `iconutil`, `swift`) and `python3`
- **Cloud Mode**: A **Google Gemini API key** with access to `gemini-transcribe-live-1` ([how to create a Gemini API key](https://aistudio.google.com/docs/api-key))
  - **Tip:** **Google AI Pro** subscribers receive **$10/month** in Google Cloud & Gemini API credits via the [Google Developer Program](https://developers.google.com/program) — see [how to claim monthly AI plan credits in Google AI Studio](https://aistudio.google.com/docs/google-ai-plans#claim-api-credits).
- **Local Mode**:
  - [Kapitsa](https://github.com/nace-ai/kapitsa) installed via Homebrew (`brew install nace-ai/tap/kapitsa`) with a downloaded model (default `qwen3.6-35b-a3b`)
  - One-time Cohere Transcribe 2.0 Nano weight export via `./scripts/setup-cohere-metal-model.sh` (~871 MB in `~/.cache/cohere-metal/nano`)

---

## Observed Latencies

Live per-run latency is always visible in the Vibo menu bar and logged to `~/Library/Logs/Vibo/transcriptions.jsonl`.

### Local Mode (`cohere-metal` + Kapitsa `qwen3.6-35b-a3b`)

Measured across 19 warm real-world dictation sessions on Apple Silicon (1.3–18.1 s clips, after one-time model load and first prompt prefill):

| Stage | Metric | Median (p50) | p90 | Range (min–max) | What it measures |
| --- | --- | ---: | ---: | ---: | --- |
| **Stop → Paste (End-to-End)** | `stop_to_paste_ms` | **180 ms** | 240 ms | 106–335 ms | Releasing the hotkey to polished text pasted at your cursor |
| **Cohere Metal ASR** | `asr_ms` | **30.4 ms** | 36.3 ms | 15.7–69.1 ms | On-GPU Metal 4 transcription via `vibo-cohere-helper` |
| **Kapitsa Post-Processing** | `post_process_ms` | **139 ms** | 186 ms | 87–258 ms | Local `qwen3.6-35b-a3b` cleanup over pooled loopback HTTP |
| **Audio Stop & Drain** | `stop_to_eos_ms` | **0.4 ms** | 0.6 ms | 0.2–0.6 ms | Hotkey release through lock-free ring-buffer drain |
| **Cursor Paste** | `paste_ms` | **1.3 ms** | 1.7 ms | 0.6–1.7 ms | Pre-snapshotted `NSPasteboard` handoff and cached `Cmd+V` injection |
| **Local Overhead (Vibo)** | `stop_to_paste_ms − eos_to_final_ms` | **8.0 ms** | 9.8 ms | 3.9–18.5 ms | Total Vibo overhead outside ASR and LLM inference |

### Cloud Mode (`gemini-transcribe-live-1`)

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

## Installation & Quick Start

### 1. Build & Install `/Applications/Vibo.app`

```bash
git clone https://github.com/tharunreddy/Vibo.git
cd Vibo
./scripts/install-macos.sh
```

The install script builds the Rust release binary and (on Apple Silicon) the `vibo-cohere-helper` Swift Metal helper, generates `Vibo.icns`, assembles `/Applications/Vibo.app`, ad-hoc signs it with `macos/Entitlements.plist`, resets TCC permissions, and launches Vibo.

### 2. Optional: Export Cohere Metal Model (for Local Mode)

```bash
./scripts/setup-cohere-metal-model.sh
```

Then switch to **Engine → Local — Cohere Metal + Kapitsa** in the Vibo menu bar.

### 3. Configure API Key (for Cloud Mode) & Permissions

1. Click the **Vibo** icon in the macOS menu bar and select **Set Gemini API Key…** (Vibo immediately verifies the key and displays the connection RTT). If you don't have a key yet, see the [official Gemini API key documentation](https://aistudio.google.com/docs/api-key).
   - **Google AI Pro subscribers:** You get **$10/month** in Google Cloud & Gemini API credits through the [Google Developer Program](https://developers.google.com/program) that apply to your paid Gemini API key ([claim your monthly credits in AI Studio](https://aistudio.google.com/docs/google-ai-plans#claim-api-credits)).
   - Alternatively, set the `GEMINI_API_KEY` environment variable; Vibo falls back to it whenever `gemini_api_key` in `settings.json` is empty.
2. Select **Permissions…** in the menu bar and grant:
   - **Microphone** — required to capture voice input.
   - **Accessibility** — required for global hotkeys and `Cmd+V` paste injection. Vibo automatically starts its hotkey listener as soon as Accessibility is granted.

### 4. Dictate Anywhere

Focus any text field and press **`Right ⌥ + Right ⌘`**:

- **Hold** (> 300 ms) and speak, then **release** to transcribe and paste.
- **Tap** to start hands-free recording, then **tap again** to stop and paste.
- Press **`Esc`** (or click **`×`** on the pill) to cancel.

---

## Configuration

Settings are persisted atomically (with `0600` file permissions) at:

```text
~/Library/Application Support/Vibo/settings.json
```

Most options can be changed directly from the menu bar; advanced options can be edited by choosing **Open settings.json** from the menu bar.

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `engine` | `string` | `"cloud"` | Active dictation engine: `"cloud"` (Gemini Live) or `"local"` (Cohere Metal + Kapitsa). |
| `gemini_api_key` | `string` | `""` | Gemini API key (falls back to `$GEMINI_API_KEY` if empty). Also supports `auth_tokens/...` ephemeral tokens. |
| `gemini_live_endpoint` | `string` | `wss://generativelanguage.googleapis.com/.../BidiGenerateContent` | Custom `ws://` or `wss://` Gemini Live endpoint URL. |
| `language_codes` | `string[]` | `[]` | Optional BCP-47 language hints for Cloud mode (e.g. `["en-US"]`). Empty enables automatic 88-language detection. |
| `custom_vocabulary` | `string[]` | `[]` | Up to 1,000 recognition-biasing terms/phrases for Gemini Live (Cloud mode only). |
| `local_asr_model_dir` | `string` | `""` | Exported `cohere-metal` model directory. Empty uses `$COHERE_METAL_DIR` or `~/.cache/cohere-metal/nano`. |
| `local_asr_language` | `string` | `"en"` | Cohere Transcribe 2.0 Nano language (`ar`, `de`, `el`, `en`, `es`, `fr`, `it`, `ja`, `ko`, `nl`, `pl`, `pt`, `vi`, `zh`, or `auto`). |
| `local_kapitsa_port` | `number` | `13122` | Loopback port for local Kapitsa server (shared with Handy to reuse a loaded model). |
| `local_kapitsa_base_url` | `string` | `""` | Optional custom OpenAI-compatible base URL. Empty uses `http://127.0.0.1:<local_kapitsa_port>/v1`. |
| `local_kapitsa_model` | `string` | `"qwen3.6-35b-a3b"` | Kapitsa model ID used for local post-processing. |
| `post_process_prompt` | `string` | *(Handy Optimized 200T)* | System prompt sent verbatim to Kapitsa for local post-processing (editable from the menu bar). |
| `shortcut` | `string` | `"option_right+command_right"` | `handy-keys` binding string (e.g. `"option+space"`, `"option_right"`, `"command_right"`). |
| `shortcut_activation` | `string` | `"hold_or_toggle"` | `"hold_or_toggle"`, `"push_to_talk"`, or `"toggle"`. |
| `hold_threshold_ms` | `number` | `300` | Hold duration (ms) distinguishing hold vs. tap in `hold_or_toggle` mode. |
| `microphone` | `string \| null` | `null` | Exact input device name, or `null` for System Default. |
| `overlay_position` | `string` | `"bottom"` | Floating pill vertical position: `"bottom"` or `"top"`. |
| `sound_feedback` | `bool` | `true` | Enable/disable start and stop chimes. |
| `sound_theme` | `string` | `"pop"` | Chime sound theme: `"pop"` or `"marimba"`. |
| `sound_volume` | `number` | `0.7` | Chime playback volume (`0.0`–`1.0`). |
| `append_trailing_space` | `bool` | `true` | Append a trailing space after each pasted transcript. |
| `preserve_clipboard` | `bool` | `true` | Restore previous clipboard contents after target app reads the paste. |
| `launch_at_login` | `bool` | `false` | Register/unregister macOS Login Item via `SMAppService`. |
| `log_transcript_text` | `bool` | `true` | Include transcript text in `transcriptions.jsonl` (app logs never include transcript text). |
| `log_level` | `string` | `"info"` | Tracing log level (overridden by `RUST_LOG` when set). |

> **Note on Secure Event Input**: When macOS Secure Keyboard Entry is active (for example, in a password field or Terminal with Secure Keyboard Entry enabled), macOS blocks global shortcuts that include regular keys (like `⌥ + Space`). Modifier-only shortcuts such as the default `Right ⌥ + Right ⌘` continue working normally.

---

## Logs & Telemetry

Choose **Open Logs Folder** from the menu bar or inspect `~/Library/Logs/Vibo/`:

- **`vibo.log.YYYY-MM-DD`** — Daily-rotating structured logs via `tracing` (7-day retention). Transcript text is never written to application logs.
- **`transcriptions.jsonl`** — Append-only per-dictation latency records (`schema_version: 1`) containing:
  - `outcome` (`success`, `empty`, `silent`, `failed`, `cancelled`), `mode`, `model`, `standby_hit`
  - Latency milestones in ms: `audio_duration_ms`, `mic_ready_ms`, `connect_ms`, `first_partial_ms`, `stop_to_eos_ms`, `eos_to_final_ms`, `asr_ms`, `post_process_ms`, `post_process_model`, `stop_to_final_ms`, `paste_ms`, `stop_to_paste_ms`
  - `transcript_chars`, `transcript_words`, and (when `log_transcript_text` is `true`) `transcript`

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
- **[Kapitsa](https://github.com/nace-ai/kapitsa)** by **[Nace AI](https://github.com/nace-ai)** (Apache 2.0) — fast local Apple Silicon LLM inference server powering Vibo's local transcript post-processing.
- **[Handy](https://github.com/cjpais/Handy)** — `handy-keys` global shortcut library and local sidecar/post-processing design inspiration.

---

## License

MIT — see [LICENSE](LICENSE).

---

*Vibo is an independent open-source project and is not affiliated with or endorsed by Google, Cohere, or Nace AI. Gemini is a trademark of Google LLC.*
