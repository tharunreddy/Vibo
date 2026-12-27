//! Central dictation state machine coordinating hotkeys, audio capture, pluggable ASR,
//! reliable cursor paste, native overlay, menu bar tray, and latency telemetry.

use crate::asr::cohere_metal::CohereMetalProvider;
use crate::asr::gemini_live::GeminiLiveProvider;
use crate::asr::{AsrProvider, AsrSession};
use crate::audio::capture::{ActiveCapture, TARGET_SAMPLE_RATE};
use crate::audio::sound::{self, ChimeKind};
use crate::hotkeys::{self, HotkeyAction, HotkeyService, ShortcutSlot};
use crate::local::cohere_helper::CohereHelperManager;
use crate::local::polish_status::{PolishStatus, PolishStatusCell};
use crate::local::setup::{LocalSetupManager, SetupEvent, SetupStatus};
use crate::local::splash::SplashManager;
use crate::local::support;
use crate::macos::{autostart, overlay, permissions, tray};
use crate::paste;
use crate::secure_input;
use crate::settings::{self, DictationEngine, Settings, ShortcutActivation};
use crate::telemetry::{self, DictationOutcome, DictationRecord};
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::Instrument;

struct ActiveSession {
    run_seq: u64,
    /// Started by the submit shortcut: press Enter after pasting.
    submit: bool,
    started_at: Instant,
    capture: ActiveCapture,
    asr: Arc<Mutex<Option<Box<dyn AsrSession>>>>,
    provider_id: &'static str,
    model: String,
    mode: &'static str,
}

struct StartingSession {
    run_seq: u64,
    submit: bool,
    cancelled: bool,
    released_at: Option<Instant>,
}

struct PolishingTask {
    run_seq: u64,
    abort: Option<tokio::task::AbortHandle>,
}

#[derive(Default)]
struct State {
    starting: Option<StartingSession>,
    recording: Option<ActiveSession>,
    polishing: Option<PolishingTask>,
    press_started_at: Option<Instant>,
    toggled_on: bool,
    last_transcript: Option<String>,
    secure_input_active: bool,
    /// Notice held back during a dictation so it doesn't cover the recording overlay.
    deferred_notice: Option<(String, overlay::NoticeKind)>,
}

impl State {
    fn is_dictating(&self) -> bool {
        self.starting.is_some() || self.recording.is_some() || self.polishing.is_some()
    }
}

pub struct AppController {
    rt: tokio::runtime::Handle,
    settings: Mutex<Settings>,
    state: Mutex<State>,
    hotkeys: Mutex<Option<HotkeyService>>,
    log_guard: Mutex<Option<tracing_appender::non_blocking::WorkerGuard>>,
    monitor_notify: tokio::sync::Notify,
    warm_epoch: AtomicU64,
    shutting_down: AtomicBool,
    ready_to_terminate: Arc<AtomicBool>,
    reply_with_delegate: Arc<AtomicBool>,
}

impl AppController {
    pub fn new(
        rt: tokio::runtime::Handle,
        initial_settings: Settings,
        log_guard: Option<tracing_appender::non_blocking::WorkerGuard>,
    ) -> Arc<Self> {
        Arc::new(Self {
            rt,
            settings: Mutex::new(initial_settings),
            state: Mutex::new(State::default()),
            hotkeys: Mutex::new(None),
            log_guard: Mutex::new(log_guard),
            monitor_notify: tokio::sync::Notify::new(),
            warm_epoch: AtomicU64::new(0),
            shutting_down: AtomicBool::new(false),
            ready_to_terminate: Arc::new(AtomicBool::new(false)),
            reply_with_delegate: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Initializes hotkeys, autostart, orphan cleanup, StandbyPool/Local warmup, and tray UI.
    pub fn bootstrap(self: &Arc<Self>) {
        let s = self.settings_snapshot();
        autostart::set_launch_at_login(s.launch_at_login);

        // Reap any Splash server left orphaned by a prior crash or force-kill, and warm the
        // word-count cache off the macOS main thread.
        self.rt.spawn_blocking(|| {
            SplashManager::global().reap_orphan_blocking(None);
            telemetry::refresh_word_stats_blocking();
        });

        self.install_signal_handlers();
        self.try_init_hotkeys();
        if s.engine == DictationEngine::Local {
            self.ensure_local_setup(None);
        } else {
            self.warm_asr();
        }
        self.refresh_tray();
        self.start_background_monitors();
        self.start_polish_status_monitor();
    }

    fn install_signal_handlers(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        self.rt.spawn(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{SignalKind, signal};
                let mut sigterm = signal(SignalKind::terminate()).ok();
                let mut sigint = signal(SignalKind::interrupt()).ok();

                tokio::select! {
                    _ = async {
                        if let Some(s) = sigterm.as_mut() {
                            s.recv().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        tracing::info!("Received SIGTERM; shutting down cleanly");
                    }
                    _ = async {
                        if let Some(s) = sigint.as_mut() {
                            s.recv().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        tracing::info!("Received SIGINT; shutting down cleanly");
                    }
                }

                if let Some(ctrl) = weak.upgrade() {
                    ctrl.shutdown_and_terminate();
                }
            }
        });
    }

    /// Gracefully cancels any active dictation, releases sidecar GPU/unified memory off the
    /// main thread, and terminates the `NSApplication` run loop.
    pub fn shutdown_and_terminate(self: &Arc<Self>) {
        self.begin_shutdown(false);
    }

    /// Hook for `NSApplicationDelegate::applicationShouldTerminate:`.
    /// Returns `true` when teardown has already completed (allowing immediate exit), or `false`
    /// after kicking off off-main-thread cleanup that calls `replyToApplicationShouldTerminate:`.
    pub fn handle_app_should_terminate(self: &Arc<Self>) -> bool {
        if self.ready_to_terminate.load(Ordering::Acquire) {
            return true;
        }
        self.reply_with_delegate.store(true, Ordering::Release);
        self.begin_shutdown(true);
        self.ready_to_terminate.load(Ordering::Acquire)
    }

    /// Synchronous safety belt for `NSApplicationDelegate::applicationWillTerminate:`.
    pub fn ensure_sidecars_stopped_sync(self: &Arc<Self>) {
        if self.ready_to_terminate.load(Ordering::Acquire) {
            return;
        }
        self.shutting_down.store(true, Ordering::Release);
        self.warm_epoch.fetch_add(1, Ordering::AcqRel);
        self.cancel_current_inner(false);
        crate::asr::gemini_live::clear_standby();
        let _ = self
            .hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        LocalSetupManager::global().cancel();
        CohereHelperManager::global().shutdown();
        SplashManager::global().shutdown();
        let _ = self
            .log_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.ready_to_terminate.store(true, Ordering::Release);
    }

    fn begin_shutdown(self: &Arc<Self>, from_delegate: bool) {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            if from_delegate {
                self.reply_with_delegate.store(true, Ordering::Release);
            }
            return;
        }
        if from_delegate {
            self.reply_with_delegate.store(true, Ordering::Release);
        }
        self.warm_epoch.fetch_add(1, Ordering::AcqRel);
        self.cancel_current_inner(false);
        crate::asr::gemini_live::clear_standby();
        let _ = self
            .hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        // Shut down local sidecars off the macOS main thread so the UI doesn't freeze while
        // waiting for Splash/Cohere to exit cleanly, then flush logs and finish termination.
        let log_guard = self
            .log_guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let ready = Arc::clone(&self.ready_to_terminate);
        let reply_with_delegate = Arc::clone(&self.reply_with_delegate);
        let finish_teardown = move || {
            LocalSetupManager::global().cancel();
            CohereHelperManager::global().shutdown();
            SplashManager::global().shutdown();
            drop(log_guard);
            ready.store(true, Ordering::Release);
            let use_delegate = reply_with_delegate.load(Ordering::Acquire);
            DispatchQueue::main().exec_async(move || {
                if let Some(mtm) = MainThreadMarker::new() {
                    let app = NSApplication::sharedApplication(mtm);
                    if use_delegate {
                        app.replyToApplicationShouldTerminate(true);
                    } else {
                        app.terminate(None);
                    }
                }
            });
        };

        if std::thread::Builder::new()
            .name("vibo-shutdown".to_string())
            .spawn(finish_teardown)
            .is_err()
        {
            LocalSetupManager::global().cancel();
            CohereHelperManager::global().shutdown();
            SplashManager::global().shutdown();
            self.ready_to_terminate.store(true, Ordering::Release);
        }
    }

    pub fn settings_snapshot(&self) -> Settings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn update_settings(&self, mutate: impl FnOnce(&mut Settings)) -> Settings {
        let updated = {
            let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            mutate(&mut guard);
            guard.clone()
        };
        if let Err(err) = updated.save() {
            tracing::error!(error = %err, "Failed to persist settings.json");
        }
        updated
    }

    fn build_provider(&self, settings: &Settings) -> Arc<dyn AsrProvider> {
        match settings.engine {
            DictationEngine::Cloud => Arc::new(GeminiLiveProvider::from_settings(settings)),
            DictationEngine::Local => Arc::new(CohereMetalProvider::from_settings(settings)),
        }
    }

    fn warm_asr(self: &Arc<Self>) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let epoch = self.warm_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let s = self.settings_snapshot();
        let provider = self.build_provider(&s);
        let ctrl = Arc::clone(self);
        match s.engine {
            DictationEngine::Cloud => {
                let has_key = !s.effective_api_key().is_empty();
                self.rt.spawn(async move {
                    // Cancel any in-flight local setup and reclaim local GPU/unified memory.
                    let _ = tokio::task::spawn_blocking(|| {
                        LocalSetupManager::global().cancel();
                        CohereHelperManager::global().shutdown();
                        SplashManager::global().shutdown();
                    })
                    .await;
                    if ctrl.warm_epoch.load(Ordering::Acquire) != epoch {
                        return;
                    }
                    if has_key {
                        provider.warm();
                    } else {
                        provider.clear_warm();
                    }
                });
            }
            DictationEngine::Local => {
                crate::asr::gemini_live::clear_standby();
                if support::unsupported_reason(&s).is_some()
                    || LocalSetupManager::global().is_running()
                {
                    return;
                }
                self.rt.spawn(async move {
                    if ctrl.warm_epoch.load(Ordering::Acquire) != epoch {
                        return;
                    }
                    provider.warm();
                });
            }
        }
    }

    /// Keeps the menu bar in sync with polishing availability and announces each failure once.
    fn start_polish_status_monitor(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let mut rx = PolishStatusCell::global().subscribe();
        self.rt.spawn(async move {
            let mut announced_episode = 0;
            loop {
                let snapshot = rx.borrow_and_update().clone();
                let Some(ctrl) = weak.upgrade() else { break };
                if ctrl.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                ctrl.refresh_tray();
                if let PolishStatus::Unavailable(reason) = &snapshot.status
                    && snapshot.failure_episode != announced_episode
                    && ctrl.settings_snapshot().engine == DictationEngine::Local
                {
                    announced_episode = snapshot.failure_episode;
                    tracing::warn!(%reason, "Polishing unavailable; pasting raw transcripts");
                    ctrl.notify_when_idle(
                        "Polishing unavailable, pasting raw text",
                        overlay::NoticeKind::Warning,
                    );
                }
                drop(ctrl);
                if rx.changed().await.is_err() {
                    break;
                }
            }
        });
    }

    /// Shows a background notice now, or right after the current dictation if one is active.
    fn notify_when_idle(&self, message: impl Into<String>, kind: overlay::NoticeKind) {
        let message = message.into();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.is_dictating() {
                st.deferred_notice = Some((message, kind));
                return;
            }
        }
        overlay::show_notice(message, kind, self.settings_snapshot().overlay_position);
    }

    /// Closes the dictation overlay, replacing it with a held-back notice if there is one.
    fn dismiss_dictation_overlay(&self) {
        let deferred = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.deferred_notice.take()
        };
        match deferred {
            Some((message, kind)) => {
                overlay::show_notice(message, kind, self.settings_snapshot().overlay_position);
            }
            None => overlay::hide_dictation(),
        }
    }

    /// Checks Local Mode prerequisites and automatically downloads/installs any missing
    /// components (Cohere Metal weights, Splash server, and Splash LLM weights) in the
    /// background. Dictation works as soon as Cohere is available; polishing follows once
    /// Splash is ready. `ready_notice` is shown when everything finishes loading.
    fn ensure_local_setup(self: &Arc<Self>, ready_notice: Option<String>) {
        crate::asr::gemini_live::clear_standby();
        let s = self.settings_snapshot();
        if s.engine != DictationEngine::Local {
            return;
        }
        // Stay on Local rather than falling back to Cloud: that would start streaming audio
        // off-device for someone who chose the offline engine.
        if let Some(reason) = support::unsupported_reason(&s) {
            tracing::warn!(?reason, "Local Mode is not supported on this Mac");
            overlay::show_notice(
                reason.notice(),
                overlay::NoticeKind::Error,
                s.overlay_position,
            );
            self.refresh_tray();
            return;
        }

        let provider = CohereMetalProvider::from_settings(&s);
        let can_transcribe = provider.can_transcribe();
        provider.warm_asr_only();

        let ctrl = Arc::clone(self);
        self.rt.spawn(async move {
            let splash_running_with_model = if s.uses_managed_splash() {
                let port = s.effective_splash_port();
                let target = s.effective_splash_model();
                if SplashManager::is_healthy(port).await {
                    SplashManager::fetch_running_models(port)
                        .await
                        .is_some_and(|running| {
                            !running.is_empty()
                                && running
                                    .iter()
                                    .any(|m| SplashManager::model_matches(m, target))
                        })
                } else {
                    false
                }
            } else {
                false
            };

            let pos = s.overlay_position;
            let noticed_start = Arc::new(AtomicBool::new(false));
            let ctrl_cb = Arc::clone(&ctrl);
            let started = LocalSetupManager::global().start_if_needed(
                s,
                splash_running_with_model,
                Arc::new(move |event| match event {
                    SetupEvent::AlreadyReady => {
                        if ctrl_cb.settings_snapshot().engine == DictationEngine::Local {
                            ctrl_cb.warm_asr();
                            if let Some(msg) = &ready_notice {
                                ctrl_cb.notify_when_idle(msg.clone(), overlay::NoticeKind::Warning);
                            }
                        }
                        ctrl_cb.refresh_tray();
                    }
                    SetupEvent::Progress(_step) => {
                        // Only emitted for one-time installs and downloads, not ordinary loads.
                        if !noticed_start.swap(true, Ordering::AcqRel) {
                            ctrl_cb.notify_when_idle(
                                "Setting up Local Mode…",
                                overlay::NoticeKind::Warning,
                            );
                        }
                        ctrl_cb.refresh_tray();
                    }
                    SetupEvent::Completed => {
                        if ctrl_cb.settings_snapshot().engine == DictationEngine::Local {
                            ctrl_cb.warm_asr();
                            let notice = if noticed_start.load(Ordering::Acquire) {
                                Some("Local Mode ready".to_string())
                            } else {
                                ready_notice.clone()
                            };
                            if let Some(msg) = notice {
                                ctrl_cb.notify_when_idle(msg, overlay::NoticeKind::Warning);
                            }
                        }
                        ctrl_cb.refresh_tray();
                    }
                    SetupEvent::Cancelled => {
                        ctrl_cb.refresh_tray();
                    }
                    SetupEvent::PolishFailed(err) => {
                        // The polish status monitor announces this; dictation keeps working.
                        tracing::error!(error = %err, "Polishing model setup failed");
                        ctrl_cb.refresh_tray();
                    }
                    SetupEvent::Failed(err) => {
                        tracing::error!(error = %err, "Automatic Local Mode setup failed");
                        if ctrl_cb.settings_snapshot().engine == DictationEngine::Local {
                            overlay::show_notice(
                                short_error_label(&err),
                                overlay::NoticeKind::Error,
                                pos,
                            );
                        }
                        ctrl_cb.refresh_tray();
                    }
                }),
            );

            if !started && !can_transcribe {
                // Setup is already running; remind the user smoothly.
                overlay::show_notice(
                    "Setting up Local Mode…".into(),
                    overlay::NoticeKind::Warning,
                    pos,
                );
            }
            ctrl.refresh_tray();
        });
    }

    fn try_init_hotkeys(self: &Arc<Self>) {
        if self
            .hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return;
        }
        if !permissions::check_accessibility() {
            tracing::warn!("Accessibility permission not granted yet; deferring hotkey listener");
            return;
        }
        let s = self.settings_snapshot();
        let weak = Arc::downgrade(self);
        let on_action = Arc::new(move |action: HotkeyAction| {
            if let Some(ctrl) = weak.upgrade() {
                ctrl.handle_hotkey(action);
            }
        });
        match HotkeyService::start(&s.shortcut, &s.submit_shortcut, on_action) {
            Ok(service) => {
                *self.hotkeys.lock().unwrap_or_else(|e| e.into_inner()) = Some(service);
            }
            Err(err) => {
                tracing::error!(error = %err, "Failed to start HotkeyService");
            }
        }
    }

    fn start_background_monitors(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        self.rt.spawn(async move {
            loop {
                let Some(ctrl) = weak.upgrade() else { break };

                let needs_accessibility_poll = ctrl
                    .hotkeys
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none();
                let s = ctrl.settings_snapshot();
                let needs_secure_input_poll =
                    hotkeys::needs_secure_input_watch(&s.shortcut, &s.submit_shortcut);

                // When Accessibility is already granted and both shortcuts are modifier-only
                // (immune to Secure Input), park with zero periodic wakeups until notified.
                if !needs_accessibility_poll && !needs_secure_input_poll {
                    let cleared = {
                        let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                        std::mem::replace(&mut st.secure_input_active, false)
                    };
                    if cleared {
                        ctrl.refresh_tray();
                    }
                    ctrl.monitor_notify.notified().await;
                    continue;
                }

                // Auto-start hotkeys the moment the user grants Accessibility.
                if needs_accessibility_poll && permissions::check_accessibility() {
                    ctrl.try_init_hotkeys();
                    ctrl.refresh_tray();
                }

                // Monitor Secure Input for keyed shortcuts.
                if needs_secure_input_poll {
                    let sec = secure_input::is_secure_input_enabled();
                    let changed = {
                        let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                        if st.secure_input_active != sec {
                            st.secure_input_active = sec;
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        ctrl.refresh_tray();
                    }
                }

                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    _ = ctrl.monitor_notify.notified() => {}
                }
            }
        });
    }

    pub fn refresh_tray(&self) {
        let s = self.settings_snapshot();
        let perms = permissions::snapshot();
        let (icon_state, has_last, sec_active) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let icon_state = if st.recording.is_some() {
                tray::TrayIconState::Listening
            } else if st.polishing.is_some() {
                tray::TrayIconState::Polishing
            } else {
                tray::TrayIconState::Idle
            };
            (
                icon_state,
                st.last_transcript.is_some(),
                st.secure_input_active,
            )
        };
        let secure_input_warning =
            sec_active && hotkeys::needs_secure_input_watch(&s.shortcut, &s.submit_shortcut);
        let api_key_missing =
            s.engine == DictationEngine::Cloud && s.effective_api_key().is_empty();
        let local_setup_status = if s.engine == DictationEngine::Local {
            LocalSetupManager::global().status()
        } else {
            SetupStatus::Idle
        };
        let polish_status = if s.engine == DictationEngine::Local {
            PolishStatusCell::global().status()
        } else {
            PolishStatus::Unknown
        };
        let local_unsupported = support::unsupported_reason(&s);
        let local_warning = if local_setup_status == SetupStatus::Idle
            && local_unsupported.is_none()
            && !matches!(polish_status, PolishStatus::Loading(_))
        {
            self.build_provider(&s).readiness_warning()
        } else {
            None
        };

        tray::update(tray::TraySnapshot {
            icon_state,
            settings: s,
            has_last_transcript: has_last,
            permissions_ok: perms.all_granted(),
            secure_input_warning,
            api_key_missing,
            local_unsupported,
            local_warning,
            local_setup_status,
            polish_status,
        });
    }

    pub fn handle_hotkey(self: &Arc<Self>, action: HotkeyAction) {
        match action {
            HotkeyAction::CancelPressed => self.cancel_current(),
            HotkeyAction::SubmitToggled => {
                let start_run_seq = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.polishing.is_some() || st.starting.is_some() {
                        return;
                    }
                    match st.recording.as_ref() {
                        // The shortcut that started a recording is the only one that ends it.
                        Some(active) if !active.submit => return,
                        Some(_) => None,
                        None => {
                            let seq = telemetry::next_run_seq();
                            st.press_started_at = None;
                            st.toggled_on = true;
                            st.starting = Some(StartingSession {
                                run_seq: seq,
                                submit: true,
                                cancelled: false,
                                released_at: None,
                            });
                            Some(seq)
                        }
                    }
                };
                match start_run_seq {
                    Some(run_seq) => self.start_dictation(run_seq, true),
                    None => self.stop_and_transcribe(),
                }
            }
            HotkeyAction::DictatePressed => {
                let s = self.settings_snapshot();
                let mut start_run_seq = None;
                let mut should_stop = false;
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.polishing.is_some()
                        || st.starting.is_some()
                        || st.recording.as_ref().is_some_and(|r| r.submit)
                    {
                        return;
                    }
                    match s.shortcut_activation {
                        ShortcutActivation::PushToTalk => {
                            if st.recording.is_none() {
                                let seq = telemetry::next_run_seq();
                                st.press_started_at = Some(Instant::now());
                                st.starting = Some(StartingSession {
                                    run_seq: seq,
                                    submit: false,
                                    cancelled: false,
                                    released_at: None,
                                });
                                start_run_seq = Some(seq);
                            }
                        }
                        ShortcutActivation::Toggle => {
                            if st.recording.is_some() {
                                should_stop = true;
                            } else {
                                let seq = telemetry::next_run_seq();
                                st.toggled_on = true;
                                st.starting = Some(StartingSession {
                                    run_seq: seq,
                                    submit: false,
                                    cancelled: false,
                                    released_at: None,
                                });
                                start_run_seq = Some(seq);
                            }
                        }
                        ShortcutActivation::HoldOrToggle => {
                            if st.recording.is_some() && st.toggled_on {
                                st.toggled_on = false;
                                should_stop = true;
                            } else if st.recording.is_none() {
                                let seq = telemetry::next_run_seq();
                                st.press_started_at = Some(Instant::now());
                                st.toggled_on = false;
                                st.starting = Some(StartingSession {
                                    run_seq: seq,
                                    submit: false,
                                    cancelled: false,
                                    released_at: None,
                                });
                                start_run_seq = Some(seq);
                            }
                        }
                    }
                }
                if let Some(run_seq) = start_run_seq {
                    self.start_dictation(run_seq, false);
                } else if should_stop {
                    self.stop_and_transcribe();
                }
            }
            HotkeyAction::DictateReleased => {
                let s = self.settings_snapshot();
                let threshold = Duration::from_millis(s.hold_threshold_ms);
                let mut should_stop = false;
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.starting.as_ref().is_some_and(|s| s.submit)
                        || st.recording.as_ref().is_some_and(|r| r.submit)
                    {
                        return;
                    }
                    if let Some(starting) = st.starting.as_mut() {
                        // Record release while audio/ASR is still starting so `start_dictation`
                        // reconciles PushToTalk / HoldOrToggle without wedging the state machine.
                        starting.released_at.get_or_insert_with(Instant::now);
                        return;
                    }
                    if st.recording.is_none() {
                        st.press_started_at = None;
                        return;
                    }
                    match s.shortcut_activation {
                        ShortcutActivation::PushToTalk => {
                            st.press_started_at = None;
                            should_stop = true;
                        }
                        ShortcutActivation::Toggle => {}
                        ShortcutActivation::HoldOrToggle => {
                            if let Some(pressed_at) = st.press_started_at.take() {
                                if pressed_at.elapsed() >= threshold {
                                    should_stop = true;
                                } else {
                                    // Short tap: stay recording until next press!
                                    st.toggled_on = true;
                                }
                            }
                        }
                    }
                }
                if should_stop {
                    self.stop_and_transcribe();
                }
            }
        }
    }

    fn clear_starting_on_failure(&self, run_seq: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.starting.as_ref().is_some_and(|s| s.run_seq == run_seq) {
            st.starting = None;
            st.toggled_on = false;
            st.press_started_at = None;
        }
    }

    fn start_dictation(self: &Arc<Self>, run_seq: u64, submit: bool) {
        let s = self.settings_snapshot();
        if s.engine == DictationEngine::Local
            && let Some(reason) = support::unsupported_reason(&s)
        {
            self.clear_starting_on_failure(run_seq);
            overlay::show_notice(
                reason.notice(),
                overlay::NoticeKind::Error,
                s.overlay_position,
            );
            return;
        }
        // Only what transcription itself needs can block dictation; Splash may still be loading.
        if s.engine == DictationEngine::Local
            && LocalSetupManager::global().is_running()
            && !CohereMetalProvider::from_settings(&s).can_transcribe()
        {
            self.clear_starting_on_failure(run_seq);
            overlay::show_notice(
                "Setting up Local Mode…".into(),
                overlay::NoticeKind::Warning,
                s.overlay_position,
            );
            return;
        }
        if s.engine == DictationEngine::Cloud && s.effective_api_key().is_empty() {
            self.clear_starting_on_failure(run_seq);
            overlay::show_notice(
                "Set Gemini API Key in Vibo menu".into(),
                overlay::NoticeKind::Warning,
                s.overlay_position,
            );
            return;
        }
        if !permissions::check_microphone() {
            self.clear_starting_on_failure(run_seq);
            overlay::show_notice(
                "Microphone permission required".into(),
                overlay::NoticeKind::Error,
                s.overlay_position,
            );
            permissions::open_microphone_settings();
            return;
        }

        let started_at = Instant::now();
        let provider = self.build_provider(&s);
        let provider_id = provider.id();
        let model = provider.model().to_string();
        let mode = provider.mode_label();

        let _span =
            tracing::info_span!("dictation", run_id = run_seq, provider = provider_id, mode)
                .entered();

        let err_position = s.overlay_position;
        let weak_for_err = Arc::downgrade(self);
        let on_partial = Arc::new(|_text: String| {});
        let on_error = Arc::new(move |err: String| {
            tracing::error!(error = %err, "ASR session failed during recording");
            overlay::show_notice(
                short_error_label(&err),
                overlay::NoticeKind::Error,
                err_position,
            );
            if let Some(ctrl) = weak_for_err.upgrade() {
                ctrl.abort_failed_recording(run_seq);
            }
        });

        let session = {
            let _enter = self.rt.enter();
            match provider.start_session(on_partial, on_error) {
                Ok(sess) => sess,
                Err(err) => {
                    self.clear_starting_on_failure(run_seq);
                    tracing::error!(error = %err, "Failed to start ASR session");
                    overlay::show_notice(
                        short_error_label(&err),
                        overlay::NoticeKind::Error,
                        s.overlay_position,
                    );
                    return;
                }
            }
        };

        let asr_slot = Arc::new(Mutex::new(Some(session)));
        let asr_for_audio = Arc::clone(&asr_slot);
        let on_audio = Arc::new(move |frame: &[f32]| {
            if let Ok(guard) = asr_for_audio.lock()
                && let Some(sess) = guard.as_ref()
            {
                let _ = sess.feed_pcm(frame);
            }
        });
        let on_levels = Arc::new(|levels| {
            overlay::update_levels(levels);
        });
        let sound_enabled = s.sound_feedback;
        let sound_theme = s.sound_theme;
        let sound_vol = s.sound_volume;
        let on_ready = Arc::new(move |_elapsed: Duration| {
            overlay::mark_capture_ready();
            sound::play_chime(sound_enabled, sound_theme, sound_vol, ChimeKind::Start);
        });

        // Show visual feedback, enable Escape cancel, and pre-snapshot any heavy clipboard item
        // immediately so the user sees instant response while CoreAudio opens off the hotkey thread.
        if let Some(hk) = self
            .hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            hk.set_cancel_enabled(true);
        }
        let initial_mic_label = s
            .microphone
            .clone()
            .unwrap_or_else(|| "Default Microphone".to_string());
        overlay::show_listening(initial_mic_label.clone(), s.overlay_position);
        tray::set_icon_state(tray::TrayIconState::Listening, None);
        if s.preserve_clipboard {
            paste::presnapshot_clipboard_async();
        }

        let ctrl = Arc::clone(self);
        self.rt.spawn_blocking(move || {
            let capture = match ActiveCapture::start(
                s.microphone.as_deref(),
                started_at,
                on_audio,
                on_levels,
                on_ready,
            ) {
                Ok(cap) => cap,
                Err(err) => {
                    ctrl.clear_starting_on_failure(run_seq);
                    paste::clear_presnapshot();
                    tracing::error!(error = %err, "Failed to start microphone capture");
                    if let Some(sess) = asr_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        sess.cancel();
                    }
                    if let Some(hk) = ctrl
                        .hotkeys
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                    {
                        hk.set_cancel_enabled(false);
                    }
                    overlay::show_notice(
                        "Microphone unavailable".into(),
                        overlay::NoticeKind::Error,
                        s.overlay_position,
                    );
                    tray::set_icon_state(tray::TrayIconState::Idle, None);
                    return;
                }
            };

            let mic_name = capture.device_name.clone();
            let threshold = Duration::from_millis(s.hold_threshold_ms);
            let mut should_stop_immediately = false;
            let mut aborted_during_start = None;
            {
                let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                let starting = st.starting.take();
                match starting {
                    Some(entry) if entry.run_seq == run_seq && !entry.cancelled => {
                        st.recording = Some(ActiveSession {
                            run_seq,
                            submit,
                            started_at,
                            capture,
                            asr: asr_slot,
                            provider_id,
                            model,
                            mode,
                        });
                        if let Some(released_at) = entry.released_at {
                            match s.shortcut_activation {
                                ShortcutActivation::PushToTalk => {
                                    st.press_started_at = None;
                                    should_stop_immediately = true;
                                }
                                ShortcutActivation::Toggle => {}
                                ShortcutActivation::HoldOrToggle => {
                                    if let Some(pressed_at) = st.press_started_at.take() {
                                        if released_at.saturating_duration_since(pressed_at)
                                            >= threshold
                                        {
                                            should_stop_immediately = true;
                                        } else {
                                            st.toggled_on = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {
                        st.toggled_on = false;
                        st.press_started_at = None;
                        aborted_during_start = Some((asr_slot, capture));
                    }
                }
            }

            if let Some((asr_slot, capture)) = aborted_during_start {
                if let Some(sess) = asr_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    sess.cancel();
                }
                drop(capture);
                paste::clear_presnapshot();
                return;
            }

            if mic_name != initial_mic_label {
                overlay::update_mic_name(mic_name);
            }

            if should_stop_immediately {
                ctrl.stop_and_transcribe();
            }
        });
    }

    fn stop_and_transcribe(self: &Arc<Self>) {
        let stop_requested_at = Instant::now();
        let active = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = st.recording.take() else {
                return;
            };
            st.polishing = Some(PolishingTask {
                run_seq: active.run_seq,
                abort: None,
            });
            st.toggled_on = false;
            st.press_started_at = None;
            active
        };
        let run_seq = active.run_seq;
        // Enter must only reach the app the user was in when they stopped dictating.
        let submit_target = active.submit.then(paste::frontmost_app_pid).flatten();

        // Signal consumer immediately so audio draining & resampler flush start in parallel
        // with Tokio task scheduling (zero CoreAudio HAL teardown on the stop critical path).
        active.capture.signal_stop();

        let s = self.settings_snapshot();
        // Enqueue UI/chime updates before spawning the async finish task so main-queue
        // ordering (Polishing -> Idle/hide) is always deterministic even on empty audio.
        sound::play_chime(
            s.sound_feedback,
            s.sound_theme,
            s.sound_volume,
            ChimeKind::Stop,
        );
        let will_polish = s.engine == DictationEngine::Cloud
            || PolishStatusCell::global().status() == PolishStatus::Ready;
        overlay::show_polishing(if will_polish {
            "Polishing…"
        } else {
            "Transcribing…"
        });
        tray::set_icon_state(tray::TrayIconState::Polishing, None);

        let ctrl = Arc::clone(self);
        let span = tracing::info_span!(
            "dictation",
            run_id = active.run_seq,
            provider = active.provider_id,
            mode = active.mode
        );
        let handle = self.rt.spawn(
            async move {
                let mut record = DictationRecord::new(
                    active.run_seq,
                    active.provider_id,
                    &active.model,
                    active.mode,
                );
                record.microphone = Some(active.capture.device_name.clone());

                // Consumer was already unparked by `signal_stop()`; joining it drains the ring
                // buffer and flushes the resampler in <1 ms while CoreAudio teardown runs detached.
                let capture = active.capture;
                let cap_summary = tokio::task::spawn_blocking(move || capture.stop())
                    .await
                    .unwrap_or(crate::audio::capture::CaptureSummary {
                        samples_16k: 0,
                        input_silent: false,
                        stream_failed: false,
                        mic_ready_ms: None,
                    });

                record.audio_duration_ms =
                    ((cap_summary.samples_16k as f64 / TARGET_SAMPLE_RATE as f64) * 1_000.0 * 10.0)
                        .round()
                        / 10.0;
                record.mic_ready_ms = cap_summary.mic_ready_ms;

                let session = active.asr.lock().unwrap_or_else(|e| e.into_inner()).take();

                if !ctrl.is_polishing_run(active.run_seq) {
                    if let Some(sess) = session {
                        sess.cancel();
                    }
                    paste::clear_presnapshot();
                    return;
                }

                if cap_summary.stream_failed && cap_summary.samples_16k == 0 {
                    if let Some(sess) = session {
                        sess.cancel();
                    }
                    paste::clear_presnapshot();
                    if !ctrl.finish_polishing_state(active.run_seq) {
                        return;
                    }
                    record.outcome = DictationOutcome::Failed;
                    record.error = Some("Audio input stream failed".to_string());
                    overlay::show_notice(
                        "Microphone disconnected".into(),
                        overlay::NoticeKind::Error,
                        s.overlay_position,
                    );
                    record.log_and_persist();
                    ctrl.warm_asr();
                    tray::set_icon_state(tray::TrayIconState::Idle, None);
                    return;
                }

                if cap_summary.input_silent || cap_summary.samples_16k == 0 {
                    if let Some(sess) = session {
                        sess.cancel();
                    }
                    paste::clear_presnapshot();
                    if !ctrl.finish_polishing_state(active.run_seq) {
                        return;
                    }
                    if cap_summary.input_silent {
                        record.outcome = DictationOutcome::Silent;
                        overlay::show_notice(
                            "Microphone is silent".into(),
                            overlay::NoticeKind::Warning,
                            s.overlay_position,
                        );
                    } else {
                        record.outcome = DictationOutcome::Empty;
                        ctrl.dismiss_dictation_overlay();
                    }
                    record.log_and_persist();
                    ctrl.warm_asr();
                    tray::set_icon_state(tray::TrayIconState::Idle, None);
                    return;
                }

                let Some(sess) = session else {
                    paste::clear_presnapshot();
                    if !ctrl.finish_polishing_state(active.run_seq) {
                        return;
                    }
                    record.outcome = DictationOutcome::Cancelled;
                    ctrl.dismiss_dictation_overlay();
                    record.log_and_persist();
                    tray::set_icon_state(tray::TrayIconState::Idle, None);
                    return;
                };

                let asr_outcome = sess.finish(stop_requested_at).await;
                // Check if the user cancelled while polishing (guarded by `run_seq` so a stale
                // task can never interfere with a newer dictation).
                if !ctrl.is_polishing_run(active.run_seq) {
                    paste::clear_presnapshot();
                    record.outcome = DictationOutcome::Cancelled;
                    record.log_and_persist();
                    ctrl.warm_asr();
                    tray::set_icon_state(tray::TrayIconState::Idle, None);
                    return;
                }

                let mut has_last_transcript = None;
                match asr_outcome {
                    Ok(res) => {
                        record.apply_asr_timings(&res.timings);
                        let final_text = res.text.trim().to_string();
                        if final_text.is_empty() {
                            paste::clear_presnapshot();
                            if !ctrl.finish_polishing_state(active.run_seq) {
                                return;
                            }
                            record.outcome = DictationOutcome::Empty;
                            ctrl.dismiss_dictation_overlay();
                        } else {
                            record.set_transcript(&final_text, s.log_transcript_text);
                            record
                                .set_raw_transcript(res.raw_text.as_deref(), s.log_transcript_text);
                            {
                                let mut st = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                                st.last_transcript = Some(final_text.clone());
                            }
                            has_last_transcript = Some(true);
                            let paste_start = Instant::now();
                            let mut paste_text = final_text;
                            if s.append_trailing_space && !active.submit {
                                paste_text.push(' ');
                            }
                            let preserve = s.preserve_clipboard;
                            let paste_res = if active.submit {
                                paste::paste_for_submit_async(paste_text, preserve)
                                    .await
                                    .map(Some)
                            } else {
                                paste::paste_at_cursor_async(paste_text, preserve)
                                    .await
                                    .map(|()| None)
                            };

                            let paste_ms = telemetry::ms(paste_start.elapsed());
                            let total_ms = telemetry::ms(stop_requested_at.elapsed());
                            record.paste_ms = Some(paste_ms);
                            record.stop_to_paste_ms = Some(total_ms);

                            // Press Enter while Esc can still abort this task.
                            let paste_res = match paste_res {
                                Ok(Some(pending)) => {
                                    record.enter_sent =
                                        Some(pending.press_enter(submit_target).await);
                                    Ok(())
                                }
                                Ok(None) => Ok(()),
                                Err(err) => Err(err),
                            };

                            let owns_ui = ctrl.finish_polishing_state(active.run_seq);
                            match paste_res {
                                Ok(()) => {
                                    record.outcome = DictationOutcome::Success;
                                    if owns_ui && record.enter_sent == Some(false) {
                                        overlay::show_notice(
                                            "Pasted without pressing Enter".into(),
                                            overlay::NoticeKind::Warning,
                                            s.overlay_position,
                                        );
                                    } else if owns_ui {
                                        ctrl.dismiss_dictation_overlay();
                                    }
                                }
                                Err(err) => {
                                    record.outcome = DictationOutcome::Failed;
                                    record.error = Some(err.clone());
                                    tracing::error!(error = %err, "Failed to paste transcript");
                                    if owns_ui {
                                        overlay::show_notice(
                                            "Paste failed (check Accessibility)".into(),
                                            overlay::NoticeKind::Error,
                                            s.overlay_position,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        paste::clear_presnapshot();
                        if !ctrl.finish_polishing_state(active.run_seq) {
                            return;
                        }
                        record.outcome = DictationOutcome::Failed;
                        record.error = Some(err.clone());
                        tracing::error!(
                            elapsed_ms = active.started_at.elapsed().as_millis() as u64,
                            error = %err,
                            "Transcription failed"
                        );
                        overlay::show_notice(
                            short_error_label(&err),
                            overlay::NoticeKind::Error,
                            s.overlay_position,
                        );
                    }
                }

                record.log_and_persist();
                // Pre-warm next standby socket right after finishing so next dictation is instant.
                ctrl.warm_asr();
                tray::set_icon_state(tray::TrayIconState::Idle, has_last_transcript);
            }
            .instrument(span),
        );

        let abort_handle = handle.abort_handle();
        let cancelled_before_attach = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pol) = st.polishing.as_mut()
                && pol.run_seq == run_seq
            {
                pol.abort = Some(abort_handle.clone());
                false
            } else {
                true
            }
        };
        if cancelled_before_attach {
            abort_handle.abort();
        }
    }

    fn is_polishing_run(&self, run_seq: u64) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .polishing
            .as_ref()
            .is_some_and(|p| p.run_seq == run_seq)
    }

    fn finish_polishing_state(&self, run_seq: u64) -> bool {
        let cleared = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.polishing.as_ref().is_some_and(|p| p.run_seq == run_seq) {
                st.polishing = None;
                true
            } else {
                false
            }
        };
        if cleared
            && let Some(hk) = self
                .hotkeys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
        {
            hk.set_cancel_enabled(false);
        }
        cleared
    }

    fn abort_failed_recording(&self, run_seq: u64) {
        let (aborted_starting, active) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(starting) = st.starting.as_mut()
                && starting.run_seq == run_seq
            {
                starting.cancelled = true;
                st.toggled_on = false;
                st.press_started_at = None;
                (true, None)
            } else if st.recording.as_ref().is_some_and(|r| r.run_seq == run_seq) {
                st.toggled_on = false;
                st.press_started_at = None;
                (false, st.recording.take())
            } else {
                (false, None)
            }
        };
        if aborted_starting || active.is_some() {
            paste::clear_presnapshot();
            if let Some(active) = active {
                if let Some(sess) = active.asr.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    sess.cancel();
                }
                drop(active.capture);
            }
            if let Some(hk) = self
                .hotkeys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                hk.set_cancel_enabled(false);
            }
            tray::set_icon_state(tray::TrayIconState::Idle, None);
        }
    }

    pub fn cancel_current(self: &Arc<Self>) {
        self.cancel_current_inner(true);
    }

    fn cancel_current_inner(self: &Arc<Self>, rewarm: bool) {
        let (cancelled_starting, active, polishing) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.toggled_on = false;
            st.press_started_at = None;
            let cancelled_starting = if let Some(starting) = st.starting.as_mut() {
                starting.cancelled = true;
                true
            } else {
                false
            };
            (cancelled_starting, st.recording.take(), st.polishing.take())
        };
        if !cancelled_starting && active.is_none() && polishing.is_none() {
            return;
        }
        paste::clear_presnapshot();
        if let Some(active) = active {
            if let Some(sess) = active.asr.lock().unwrap_or_else(|e| e.into_inner()).take() {
                sess.cancel();
            }
            drop(active.capture);
            tracing::info!(run_id = active.run_seq, "Cancelled active recording");
        }
        if let Some(pol) = polishing {
            if let Some(abort) = pol.abort {
                abort.abort();
            }
            tracing::info!(run_id = pol.run_seq, "Cancelled polishing wait");
        }
        if let Some(hk) = self
            .hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            hk.set_cancel_enabled(false);
        }
        self.dismiss_dictation_overlay();
        if rewarm {
            self.warm_asr();
        }
        tray::set_icon_state(tray::TrayIconState::Idle, None);
    }

    pub fn handle_tray_action(self: &Arc<Self>, action: tray::TrayAction) {
        match action {
            tray::TrayAction::Cancel => self.cancel_current(),
            tray::TrayAction::CopyLastTranscript => {
                let text = self
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_transcript
                    .clone();
                if let Some(text) = text {
                    paste::copy_to_clipboard(&text);
                }
            }
            tray::TrayAction::SetEngine(engine) => {
                let current = self.settings_snapshot();
                if engine == DictationEngine::Local
                    && let Some(reason) = support::unsupported_reason(&current)
                {
                    overlay::show_notice(
                        reason.notice(),
                        overlay::NoticeKind::Error,
                        current.overlay_position,
                    );
                    return;
                }
                self.cancel_current_inner(false);
                let s = self.update_settings(|s| s.engine = engine);
                match engine {
                    DictationEngine::Cloud => {
                        self.warm_asr();
                        self.refresh_tray();
                        overlay::show_notice(
                            format!("Switched to {}", engine.label()),
                            overlay::NoticeKind::Warning,
                            s.overlay_position,
                        );
                    }
                    DictationEngine::Local => {
                        self.ensure_local_setup(None);
                        self.refresh_tray();
                        overlay::show_notice(
                            format!("Switched to {}", engine.label()),
                            overlay::NoticeKind::Warning,
                            s.overlay_position,
                        );
                    }
                }
            }
            tray::TrayAction::OpenPostProcessPromptDialog => {
                let current = self
                    .settings_snapshot()
                    .effective_post_process_prompt()
                    .to_string();
                let ctrl = Arc::clone(self);
                tray::prompt_post_process_prompt_on_main(current, move |new_prompt| {
                    let trimmed = new_prompt.trim().to_string();
                    let is_default =
                        trimmed.is_empty() || trimmed == settings::DEFAULT_POST_PROCESS_PROMPT;
                    let saved = if trimmed.is_empty() {
                        settings::DEFAULT_POST_PROCESS_PROMPT.to_string()
                    } else {
                        trimmed
                    };
                    let s = ctrl.update_settings(|s| s.post_process_prompt = saved);
                    ctrl.refresh_tray();
                    let notice = if is_default {
                        "Post-processing prompt reset to default".to_string()
                    } else {
                        "Saved post-processing prompt".to_string()
                    };
                    overlay::show_notice(notice, overlay::NoticeKind::Warning, s.overlay_position);
                });
            }
            tray::TrayAction::RetryLocalSetup => {
                let ctrl = Arc::clone(self);
                self.rt.spawn_blocking(move || {
                    // Stop a hung Splash first, or the retry would keep waiting on it.
                    LocalSetupManager::global().cancel();
                    SplashManager::global().shutdown();
                    let s = ctrl.settings_snapshot();
                    let endpoint = s.effective_splash_base_url();
                    if !s.uses_managed_splash()
                        && !ctrl
                            .rt
                            .block_on(SplashManager::is_endpoint_reachable(&endpoint))
                    {
                        // Vibo can't restart a custom server, so just report it again.
                        PolishStatusCell::global()
                            .set_unavailable("The polishing server isn't responding");
                        return;
                    }
                    ctrl.ensure_local_setup(Some("Local Mode ready".into()));
                    ctrl.refresh_tray();
                });
            }
            tray::TrayAction::CancelLocalSetup => {
                LocalSetupManager::global().cancel();
                PolishStatusCell::global().reset();
                self.refresh_tray();
            }
            tray::TrayAction::OpenCustomVocabularyDialog => {
                let current = self.settings_snapshot().custom_vocabulary;
                let ctrl = Arc::clone(self);
                crate::macos::vocab_editor::open_custom_vocabulary_editor_on_main(
                    current,
                    move |entries| {
                        let normalized = settings::normalize_custom_vocabulary(
                            &entries,
                            crate::asr::gemini_live::GEMINI_MAX_CUSTOM_VOCABULARY,
                        );
                        let count = normalized.len();
                        let s = ctrl.update_settings(|s| s.custom_vocabulary = normalized);
                        if s.engine == DictationEngine::Cloud {
                            ctrl.warm_asr();
                        }
                        ctrl.refresh_tray();
                        let notice = match count {
                            0 => "Cleared custom vocabulary".to_string(),
                            1 => "Saved 1 vocabulary entry".to_string(),
                            n => format!("Saved {n} vocabulary entries"),
                        };
                        overlay::show_notice(
                            notice,
                            overlay::NoticeKind::Warning,
                            s.overlay_position,
                        );
                    },
                );
            }
            tray::TrayAction::SelectMicrophone(mic) => {
                self.update_settings(|s| s.microphone = mic);
                self.refresh_tray();
            }
            tray::TrayAction::SetShortcut(slot, binding) => {
                self.apply_new_shortcut(slot, binding);
            }
            tray::TrayAction::RecordShortcutInteractive(slot) => {
                let s = self.settings_snapshot();
                let current = match slot {
                    ShortcutSlot::Dictate => s.shortcut,
                    ShortcutSlot::Submit => s.submit_shortcut,
                };
                if let Some(hk) = self
                    .hotkeys
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    hk.set_suspended(true);
                }
                let ctrl = Arc::clone(self);
                tray::prompt_record_shortcut_on_main(current, move |captured| {
                    if let Some(hk) = ctrl
                        .hotkeys
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                    {
                        hk.set_suspended(false);
                    }
                    if let Some(binding) = captured {
                        ctrl.apply_new_shortcut(slot, binding);
                    }
                });
            }
            tray::TrayAction::SetActivation(mode) => {
                self.update_settings(|s| s.shortcut_activation = mode);
                self.refresh_tray();
            }
            tray::TrayAction::SetOverlayPosition(pos) => {
                self.update_settings(|s| s.overlay_position = pos);
                self.refresh_tray();
            }
            tray::TrayAction::ToggleSoundFeedback => {
                self.update_settings(|s| s.sound_feedback = !s.sound_feedback);
                self.refresh_tray();
            }
            tray::TrayAction::SetSoundTheme(theme) => {
                let s = self.update_settings(|s| s.sound_theme = theme);
                sound::play_chime(
                    s.sound_feedback,
                    s.sound_theme,
                    s.sound_volume,
                    ChimeKind::Start,
                );
                self.refresh_tray();
            }
            tray::TrayAction::ToggleLaunchAtLogin => {
                let s = self.update_settings(|s| s.launch_at_login = !s.launch_at_login);
                autostart::set_launch_at_login(s.launch_at_login);
                self.refresh_tray();
            }
            tray::TrayAction::ToggleTrailingSpace => {
                self.update_settings(|s| s.append_trailing_space = !s.append_trailing_space);
                self.refresh_tray();
            }
            tray::TrayAction::OpenApiKeyDialog => {
                let current = self.settings_snapshot().gemini_api_key;
                let ctrl = Arc::clone(self);
                tray::prompt_api_key_on_main(current, move |new_key| {
                    let s = ctrl.update_settings(|s| s.gemini_api_key = new_key);
                    ctrl.refresh_tray();
                    if s.effective_api_key().is_empty() {
                        ctrl.warm_asr();
                        return;
                    }
                    let provider = GeminiLiveProvider::from_settings(&s);
                    let pos = s.overlay_position;
                    let ctrl_test = Arc::clone(&ctrl);
                    ctrl.rt.spawn(async move {
                        match provider.test_connection().await {
                            Ok(rtt_ms) => {
                                tracing::info!(rtt_ms, "Gemini Live API key verified");
                                overlay::show_notice(
                                    format!("Gemini Live connected ({rtt_ms} ms)"),
                                    overlay::NoticeKind::Warning,
                                    pos,
                                );
                                ctrl_test.warm_asr();
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "Gemini Live connection test failed");
                                overlay::show_notice(
                                    short_error_label(&err),
                                    overlay::NoticeKind::Error,
                                    pos,
                                );
                            }
                        }
                        ctrl_test.refresh_tray();
                    });
                });
            }
            tray::TrayAction::OpenPermissionsDialog => {
                let ctrl = Arc::clone(self);
                tray::prompt_permissions_on_main(move || {
                    ctrl.try_init_hotkeys();
                    ctrl.monitor_notify.notify_one();
                    ctrl.refresh_tray();
                });
            }
            tray::TrayAction::OpenSettingsFile => {
                let path = settings::settings_path();
                if !path.exists() {
                    let _ = self.settings_snapshot().save();
                }
                permissions::open_path(&path);
            }
            tray::TrayAction::OpenLogsFolder => {
                let dir = settings::logs_dir();
                let _ = std::fs::create_dir_all(&dir);
                permissions::open_path(&dir);
            }
            tray::TrayAction::Quit => {
                self.shutdown_and_terminate();
            }
        }
    }

    fn apply_new_shortcut(&self, slot: ShortcutSlot, binding: String) {
        if let Err(err) = hotkeys::parse_binding(slot, &binding) {
            tracing::warn!(binding = %binding, error = %err, "Rejected invalid shortcut");
            return;
        }
        if clashes_with_other_shortcut(&self.settings_snapshot(), slot, &binding) {
            tracing::warn!(binding = %binding, ?slot, "Rejected conflicting shortcut");
            self.notify_when_idle(
                "Clashes with your other shortcut",
                overlay::NoticeKind::Warning,
            );
            return;
        }
        if let Some(hk) = self
            .hotkeys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && let Err(err) = hk.set_binding(slot, &binding)
        {
            tracing::error!(binding = %binding, error = %err, "Failed to rebind shortcut");
            overlay::show_notice(
                "Shortcut registration failed".into(),
                overlay::NoticeKind::Error,
                self.settings_snapshot().overlay_position,
            );
            return;
        }
        self.update_settings(|s| match slot {
            ShortcutSlot::Dictate => s.shortcut = binding,
            ShortcutSlot::Submit => s.submit_shortcut = binding,
        });
        self.monitor_notify.notify_one();
        self.refresh_tray();
    }
}

fn clashes_with_other_shortcut(s: &Settings, slot: ShortcutSlot, binding: &str) -> bool {
    match slot {
        ShortcutSlot::Dictate => hotkeys::shortcuts_conflict(binding, &s.submit_shortcut),
        ShortcutSlot::Submit => hotkeys::shortcuts_conflict(&s.shortcut, binding),
    }
}

fn short_error_label(err: &str) -> String {
    let lower = err.to_lowercase();
    if lower.contains("api key")
        || lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthenticated")
    {
        "Invalid Gemini API Key".into()
    } else if lower.contains("macos 26") {
        "Local Mode requires macOS 26+".into()
    } else if lower.contains("apple m3") {
        "Splash requires Apple M3 or newer".into()
    } else if lower.contains("macos 26.4") {
        "Splash requires macOS 26.4+".into()
    } else if lower.contains("apple silicon") {
        "Local Mode requires Apple Silicon".into()
    } else if lower.contains("homebrew") {
        "Install Homebrew (brew.sh) for Splash".into()
    } else if lower.contains("python") {
        "Python 3 required for Cohere setup".into()
    } else if lower.contains("cohere") && (lower.contains("not found") || lower.contains("missing"))
    {
        "Cohere model or helper missing".into()
    } else if lower.contains("splash") && lower.contains("not found") {
        "Splash binary not found".into()
    } else if lower.contains("timed out") {
        if lower.contains("splash") {
            "Splash timed out".into()
        } else {
            "Transcription timed out".into()
        }
    } else if lower.contains("connect") || lower.contains("dns") || lower.contains("network") {
        if lower.contains("splash") {
            "Unable to reach Splash".into()
        } else {
            "Unable to reach Gemini Live".into()
        }
    } else {
        err.chars().take(44).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn polishing_cancel_aborts_inflight_task_and_guards_run_seq() {
        let rt = tokio::runtime::Handle::current();
        let ctrl = AppController::new(rt.clone(), Settings::default(), None);

        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_flag = DropFlag(Arc::clone(&dropped));
        let handle = rt.spawn(async move {
            let _guard = dropped_flag;
            std::future::pending::<()>().await;
        });

        {
            let mut st = ctrl.state.lock().unwrap();
            st.polishing = Some(PolishingTask {
                run_seq: 42,
                abort: Some(handle.abort_handle()),
            });
        }

        assert!(ctrl.is_polishing_run(42));
        assert!(!ctrl.is_polishing_run(43));
        // A stale run_seq must NOT clear the active polishing session.
        assert!(!ctrl.finish_polishing_state(41));
        assert!(ctrl.is_polishing_run(42));

        // Cancelling immediately aborts the in-flight polishing task.
        ctrl.cancel_current_inner(false);
        assert!(!ctrl.is_polishing_run(42));

        let joined = handle.await;
        assert!(joined.is_err() && joined.unwrap_err().is_cancelled());
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn background_notices_wait_for_the_active_dictation() {
        let rt = tokio::runtime::Handle::current();
        let ctrl = AppController::new(rt, Settings::default(), None);
        let deferred = || {
            let st = ctrl.state.lock().unwrap();
            st.deferred_notice.as_ref().map(|(msg, _)| msg.clone())
        };

        ctrl.notify_when_idle("shown now", overlay::NoticeKind::Warning);
        assert_eq!(deferred(), None);

        ctrl.state.lock().unwrap().polishing = Some(PolishingTask {
            run_seq: 1,
            abort: None,
        });
        ctrl.notify_when_idle("held back", overlay::NoticeKind::Warning);
        assert_eq!(deferred().as_deref(), Some("held back"));

        assert!(ctrl.finish_polishing_state(1));
        ctrl.dismiss_dictation_overlay();
        assert_eq!(deferred(), None);
    }

    #[tokio::test]
    async fn release_during_starting_is_recorded_instead_of_clearing_press_time() {
        let rt = tokio::runtime::Handle::current();
        let ctrl = AppController::new(rt, Settings::default(), None);
        let pressed_at = Instant::now();
        {
            let mut st = ctrl.state.lock().unwrap();
            st.press_started_at = Some(pressed_at);
            st.starting = Some(StartingSession {
                run_seq: 7,
                submit: false,
                cancelled: false,
                released_at: None,
            });
        }

        ctrl.handle_hotkey(HotkeyAction::DictateReleased);

        let st = ctrl.state.lock().unwrap();
        assert_eq!(st.press_started_at, Some(pressed_at));
        assert!(st.starting.as_ref().unwrap().released_at.is_some());
    }

    #[tokio::test]
    async fn other_shortcut_is_ignored_while_a_dictation_is_starting() {
        let rt = tokio::runtime::Handle::current();
        let settings = Settings {
            shortcut_activation: ShortcutActivation::PushToTalk,
            ..Default::default()
        };
        let ctrl = AppController::new(rt, settings, None);
        for (submit, actions) in [
            (
                true,
                vec![HotkeyAction::DictatePressed, HotkeyAction::DictateReleased],
            ),
            (false, vec![HotkeyAction::SubmitToggled]),
        ] {
            ctrl.state.lock().unwrap().starting = Some(StartingSession {
                run_seq: 7,
                submit,
                cancelled: false,
                released_at: None,
            });
            for action in actions {
                ctrl.handle_hotkey(action);
            }
            let st = ctrl.state.lock().unwrap();
            let starting = st.starting.as_ref().unwrap();
            assert_eq!((starting.run_seq, starting.submit), (7, submit));
            assert!(starting.released_at.is_none());
        }
    }

    #[test]
    fn new_bindings_are_checked_against_the_other_shortcut() {
        let s = Settings::default();
        let clashes = |slot, binding| clashes_with_other_shortcut(&s, slot, binding);
        assert!(clashes(ShortcutSlot::Submit, "option_right"));
        assert!(clashes(ShortcutSlot::Dictate, "command_right"));
        assert!(!clashes(ShortcutSlot::Submit, ""));
        assert!(!clashes(
            ShortcutSlot::Dictate,
            "option_right+command_right"
        ));
    }
}
