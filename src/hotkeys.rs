//! Global keyboard shortcuts via `handy-keys::KeyboardListener` (event-driven macOS
//! `CGEventTap` on a `CFRunLoop` with zero periodic polling wakeups, supporting side-specific
//! modifier-only combos like `"option_right+command_right"`, dynamic Escape cancel, and
//! interactive live capture).

use handy_keys::{BlockingHotkeys, Hotkey, KeyEvent, KeyboardListener, Modifiers};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Longest press that still counts as a tap of a modifier-only submit shortcut.
const SUBMIT_TAP_MAX: Duration = Duration::from_millis(500);

/// Which of the two global shortcuts a binding belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutSlot {
    /// Dictate and paste.
    Dictate,
    /// Dictate, paste, and press Enter. An empty binding turns it off.
    Submit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    DictatePressed,
    DictateReleased,
    SubmitToggled,
    CancelPressed,
}

#[derive(Default)]
struct HotkeyState {
    dictate: Option<Hotkey>,
    submit: Option<Hotkey>,
    cancel: Option<Hotkey>,
    dictate_pressed: bool,
    submit_pressed: bool,
    /// When a modifier-only submit shortcut went down, while it can still become a clean tap.
    submit_tap_started: Option<Instant>,
    cancel_pressed: bool,
    suspended: bool,
}

impl HotkeyState {
    fn clear_pressed(&mut self) {
        self.dictate_pressed = false;
        self.cancel_pressed = false;
        self.clear_submit_pressed();
    }

    fn clear_submit_pressed(&mut self) {
        self.submit_pressed = false;
        self.submit_tap_started = None;
    }

    fn process_event(&mut self, event: &KeyEvent) -> Vec<HotkeyAction> {
        self.process_event_at(event, Instant::now())
    }

    /// Returns true when `event` completes a press of the submit shortcut.
    ///
    /// Keyed shortcuts fire on press. Modifier-only ones fire on release of a clean tap, so
    /// Right ⌘ alone can be a shortcut without triggering on Right ⌘ + C or a ⌘-click.
    fn submit_fired(&mut self, event: &KeyEvent, now: Instant) -> bool {
        let Some(hk) = self.submit else {
            return false;
        };
        let matches = hk.modifiers.matches(event.modifiers) && hk.key == event.key;
        if hk.key.is_some() {
            if event.is_key_down {
                return matches && !std::mem::replace(&mut self.submit_pressed, true);
            }
            if self.submit_pressed && is_hotkey_released(&hk, event) {
                self.submit_pressed = false;
            }
            return false;
        }
        if event.is_key_down {
            // Any other key, click, or extra modifier makes this a combo rather than a tap.
            self.submit_tap_started = matches.then_some(now);
            return false;
        }
        event.key.is_none()
            && self
                .submit_tap_started
                .take()
                .is_some_and(|at| now.saturating_duration_since(at) <= SUBMIT_TAP_MAX)
    }

    fn process_event_at(&mut self, event: &KeyEvent, now: Instant) -> Vec<HotkeyAction> {
        let mut actions = Vec::new();
        if self.suspended {
            return actions;
        }
        if self.submit_fired(event, now) {
            actions.push(HotkeyAction::SubmitToggled);
        }
        if event.is_key_down {
            if let Some(hk) = self.dictate
                && !self.dictate_pressed
                && hk.modifiers.matches(event.modifiers)
                && hk.key == event.key
            {
                self.dictate_pressed = true;
                actions.push(HotkeyAction::DictatePressed);
            }
            if let Some(hk) = self.cancel
                && !self.cancel_pressed
                && hk.modifiers.matches(event.modifiers)
                && hk.key == event.key
            {
                self.cancel_pressed = true;
                actions.push(HotkeyAction::CancelPressed);
            }
        } else {
            if self.dictate_pressed
                && let Some(hk) = self.dictate
                && is_hotkey_released(&hk, event)
            {
                self.dictate_pressed = false;
                actions.push(HotkeyAction::DictateReleased);
            }
            if self.cancel_pressed
                && let Some(hk) = self.cancel
                && is_hotkey_released(&hk, event)
            {
                self.cancel_pressed = false;
            }
        }
        actions
    }
}

fn is_hotkey_released(hotkey: &Hotkey, event: &KeyEvent) -> bool {
    (event.key.is_some() && hotkey.key == event.key)
        || (event.key.is_none() && !hotkey.modifiers.matches(event.modifiers))
}

fn sync_blocking_set(state: &HotkeyState, blocking: &BlockingHotkeys) {
    let mut set = blocking.lock().unwrap_or_else(|e| e.into_inner());
    set.clear();
    if !state.suspended {
        if let Some(hk) = state.dictate {
            set.insert(hk);
        }
        // Never swallow a lone modifier here: other apps still need it for combos like ⌘C.
        if let Some(hk) = state.submit.filter(|hk| hk.key.is_some()) {
            set.insert(hk);
        }
        if let Some(hk) = state.cancel {
            set.insert(hk);
        }
    }
}

pub struct HotkeyService {
    state: Arc<Mutex<HotkeyState>>,
    blocking: BlockingHotkeys,
    shutdown: Arc<AtomicBool>,
}

impl HotkeyService {
    pub fn start(
        initial_binding: &str,
        submit_binding: &str,
        on_action: Arc<dyn Fn(HotkeyAction) + Send + Sync + 'static>,
    ) -> Result<Self, String> {
        let initial_hotkey = match validate_shortcut(initial_binding) {
            Ok(hk) => Some(hk),
            Err(err) => {
                tracing::error!(binding = %initial_binding, error = %err, "Failed to parse initial hotkey");
                None
            }
        };

        let submit = parse_binding(ShortcutSlot::Submit, submit_binding).unwrap_or_else(|err| {
            tracing::error!(binding = %submit_binding, error = %err, "Failed to parse submit hotkey");
            None
        });

        let blocking: BlockingHotkeys = Arc::new(Mutex::new(HashSet::new()));
        let state = Arc::new(Mutex::new(HotkeyState {
            dictate: initial_hotkey,
            submit,
            ..Default::default()
        }));
        {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            sync_blocking_set(&st, &blocking);
        }

        let listener = KeyboardListener::new_with_blocking(Arc::clone(&blocking))
            .map_err(|e| format!("Failed to initialize global hotkey listener: {e}"))?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_shutdown = Arc::clone(&shutdown);
        let binding_log = initial_binding.to_string();

        thread::Builder::new()
            .name("vibo-hotkeys".into())
            .spawn(move || {
                tracing::info!(binding = %binding_log, "Event-driven hotkey listener thread started");
                while let Ok(event) = listener.recv() {
                    if thread_shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let actions = {
                        let mut st = thread_state.lock().unwrap_or_else(|e| e.into_inner());
                        st.process_event(&event)
                    };
                    for action in actions {
                        on_action(action);
                    }
                }
                tracing::info!("Event-driven hotkey listener thread stopped");
            })
            .map_err(|e| format!("Failed to spawn hotkey listener thread: {e}"))?;

        Ok(Self {
            state,
            blocking,
            shutdown,
        })
    }

    pub fn set_binding(&self, slot: ShortcutSlot, binding: &str) -> Result<(), String> {
        let hk = parse_binding(slot, binding)?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match slot {
            ShortcutSlot::Dictate => {
                st.dictate = hk;
                st.dictate_pressed = false;
            }
            ShortcutSlot::Submit => {
                st.submit = hk;
                st.clear_submit_pressed();
            }
        }
        sync_blocking_set(&st, &self.blocking);
        tracing::info!(binding, ?slot, "Updated shortcut");
        Ok(())
    }

    pub fn set_cancel_enabled(&self, enabled: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let next_cancel = if enabled {
            "escape".parse::<Hotkey>().ok()
        } else {
            None
        };
        if st.cancel == next_cancel {
            return;
        }
        st.cancel = next_cancel;
        st.cancel_pressed = false;
        sync_blocking_set(&st, &self.blocking);
    }

    pub fn set_suspended(&self, suspended: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.suspended == suspended {
            return;
        }
        st.suspended = suspended;
        st.clear_pressed();
        sync_blocking_set(&st, &self.blocking);
    }
}

impl Drop for HotkeyService {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.suspended = true;
        st.dictate = None;
        st.submit = None;
        st.cancel = None;
        sync_blocking_set(&st, &self.blocking);
    }
}

pub fn validate_shortcut(raw: &str) -> Result<Hotkey, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Shortcut cannot be empty".into());
    }
    trimmed
        .parse::<Hotkey>()
        .map_err(|e| format!("Invalid shortcut '{trimmed}': {e}"))
}

/// Parses a binding for `slot`; an empty submit binding means "off".
pub fn parse_binding(slot: ShortcutSlot, raw: &str) -> Result<Option<Hotkey>, String> {
    if slot == ShortcutSlot::Submit && raw.trim().is_empty() {
        return Ok(None);
    }
    validate_shortcut(raw).map(Some)
}

/// True if the dictate and submit shortcuts can't be told apart: either both match the same
/// press, or a modifier-only dictate shortcut fires while the submit shortcut is being pressed.
/// Empty or invalid bindings never conflict.
pub fn shortcuts_conflict(dictate: &str, submit: &str) -> bool {
    let (Ok(dictate), Ok(submit)) = (validate_shortcut(dictate), validate_shortcut(submit)) else {
        return false;
    };
    let mut same_modifiers = true;
    let mut dictate_within_submit = true;
    for group in [
        Modifiers::CTRL,
        Modifiers::OPT,
        Modifiers::SHIFT,
        Modifiers::CMD,
        Modifiers::FN,
    ] {
        let d = dictate.modifiers & group;
        let s = submit.modifiers & group;
        let overlaps = !(d & s).is_empty();
        same_modifiers &= overlaps || (d.is_empty() && s.is_empty());
        dictate_within_submit &= overlaps || d.is_empty();
    }
    (same_modifiers && dictate.key == submit.key)
        || (dictate.key.is_none() && dictate_within_submit)
}

/// True if either shortcut includes a regular key, which macOS Secure Input blocks.
pub fn needs_secure_input_watch(dictate: &str, submit: &str) -> bool {
    !is_modifier_only_shortcut(dictate)
        || (!submit.trim().is_empty() && !is_modifier_only_shortcut(submit))
}

/// True if the shortcut uses only modifier keys (immune to macOS Secure Input).
pub fn is_modifier_only_shortcut(raw: &str) -> bool {
    raw.trim()
        .parse::<Hotkey>()
        .map(|h| h.key.is_none())
        .unwrap_or(false)
}

/// Captures a single shortcut press interactively (supports side-specific modifiers like
/// `option_right+command_right` as well as modifier+key combos). Blocks until a combo is
/// committed (all keys released after pressing) or cancelled (`Esc` alone) or `stop_rx` fires.
pub fn capture_shortcut_blocking(
    stop_rx: Receiver<()>,
    on_preview: impl Fn(&str),
) -> Result<Option<String>, String> {
    let listener = KeyboardListener::new()
        .map_err(|e| format!("Failed to start keyboard capture listener: {e}"))?;

    let mut peak_modifiers = Modifiers::empty();
    let mut peak_key: Option<handy_keys::Key> = None;
    let mut saw_press = false;

    loop {
        if !matches!(
            stop_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ) {
            return Ok(None);
        }

        match listener.recv_timeout(Duration::from_millis(50)) {
            Ok(event) => {
                if event.is_key_down {
                    // Pressing Escape alone cancels capture.
                    if event.key == Some(handy_keys::Key::Escape) && event.modifiers.is_empty() {
                        return Ok(None);
                    }
                    saw_press = true;
                    peak_modifiers |= event.modifiers;
                    if let Some(k) = event.key {
                        peak_key = Some(k);
                    }
                    let preview = format_captured_binding(peak_modifiers, peak_key);
                    if !preview.is_empty() {
                        on_preview(&preview);
                    }
                } else if saw_press && event.modifiers.is_empty() {
                    let captured = format_captured_binding(peak_modifiers, peak_key);
                    if !captured.is_empty() && validate_shortcut(&captured).is_ok() {
                        return Ok(Some(captured));
                    }
                    peak_modifiers = Modifiers::empty();
                    peak_key = None;
                    saw_press = false;
                }
            }
            Err(handy_keys::Error::Timeout) => {}
            Err(_) => return Ok(None),
        }
    }
}

fn format_captured_binding(modifiers: Modifiers, key: Option<handy_keys::Key>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if modifiers.contains(Modifiers::CTRL_LEFT) {
        parts.push("ctrl_left".into());
    } else if modifiers.contains(Modifiers::CTRL_RIGHT) {
        parts.push("ctrl_right".into());
    } else if modifiers.contains(Modifiers::CTRL) {
        parts.push("ctrl".into());
    }

    if modifiers.contains(Modifiers::OPT_LEFT) {
        parts.push("option_left".into());
    } else if modifiers.contains(Modifiers::OPT_RIGHT) {
        parts.push("option_right".into());
    } else if modifiers.contains(Modifiers::OPT) {
        parts.push("option".into());
    }

    if modifiers.contains(Modifiers::SHIFT_LEFT) {
        parts.push("shift_left".into());
    } else if modifiers.contains(Modifiers::SHIFT_RIGHT) {
        parts.push("shift_right".into());
    } else if modifiers.contains(Modifiers::SHIFT) {
        parts.push("shift".into());
    }

    if modifiers.contains(Modifiers::CMD_LEFT) {
        parts.push("command_left".into());
    } else if modifiers.contains(Modifiers::CMD_RIGHT) {
        parts.push("command_right".into());
    } else if modifiers.contains(Modifiers::CMD) {
        parts.push("command".into());
    }

    if modifiers.contains(Modifiers::FN) {
        parts.push("fn".into());
    }

    if let Some(k) = key {
        parts.push(k.to_string().to_lowercase());
    }

    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_right_option_command_modifier_only() {
        let hk = validate_shortcut("option_right+command_right").unwrap();
        assert!(hk.key.is_none());
        assert!(hk.modifiers.contains(Modifiers::OPT_RIGHT));
        assert!(hk.modifiers.contains(Modifiers::CMD_RIGHT));
        assert!(is_modifier_only_shortcut("option_right+command_right"));
    }

    #[test]
    fn parses_keyed_shortcut() {
        let hk = validate_shortcut("option+space").unwrap();
        assert!(hk.key.is_some());
        assert!(!is_modifier_only_shortcut("option+space"));
    }

    #[test]
    fn formats_side_specific_capture() {
        let s = format_captured_binding(Modifiers::OPT_RIGHT | Modifiers::CMD_RIGHT, None);
        assert_eq!(s, "option_right+command_right");
        assert!(validate_shortcut(&s).is_ok());
    }

    #[test]
    fn state_processes_modifier_only_and_cancel_events() {
        let mut st = HotkeyState {
            dictate: Some(validate_shortcut("option_right").unwrap()),
            cancel: Some(validate_shortcut("escape").unwrap()),
            ..Default::default()
        };

        let down = KeyEvent {
            modifiers: Modifiers::OPT_RIGHT,
            key: None,
            is_key_down: true,
            changed_modifier: Some(Modifiers::OPT_RIGHT),
        };
        assert_eq!(st.process_event(&down), vec![HotkeyAction::DictatePressed]);
        // Duplicate down while held does not re-trigger.
        assert!(st.process_event(&down).is_empty());

        let up = KeyEvent {
            modifiers: Modifiers::empty(),
            key: None,
            is_key_down: false,
            changed_modifier: Some(Modifiers::OPT_RIGHT),
        };
        assert_eq!(st.process_event(&up), vec![HotkeyAction::DictateReleased]);

        let esc = KeyEvent {
            modifiers: Modifiers::empty(),
            key: Some(handy_keys::Key::Escape),
            is_key_down: true,
            changed_modifier: None,
        };
        assert_eq!(st.process_event(&esc), vec![HotkeyAction::CancelPressed]);
    }

    fn event(modifiers: Modifiers, key: Option<handy_keys::Key>, is_key_down: bool) -> KeyEvent {
        KeyEvent {
            modifiers,
            key,
            is_key_down,
            changed_modifier: None,
        }
    }

    fn submit_state(binding: &str) -> HotkeyState {
        HotkeyState {
            dictate: Some(validate_shortcut("option_right").unwrap()),
            submit: Some(validate_shortcut(binding).unwrap()),
            ..Default::default()
        }
    }

    #[test]
    fn modifier_only_submit_fires_once_on_clean_tap_release() {
        let mut st = submit_state("command_right");
        let down = event(Modifiers::CMD_RIGHT, None, true);
        let up = event(Modifiers::empty(), None, false);
        for _ in 0..2 {
            assert!(st.process_event(&down).is_empty());
            assert_eq!(st.process_event(&up), vec![HotkeyAction::SubmitToggled]);
            assert!(st.process_event(&up).is_empty());
        }
    }

    #[test]
    fn modifier_only_submit_ignores_combos_clicks_and_holds() {
        let cmd = Modifiers::CMD_RIGHT;
        let both = Modifiers::CMD_RIGHT | Modifiers::OPT_RIGHT;
        let up = event(Modifiers::empty(), None, false);
        for key in [handy_keys::Key::C, handy_keys::Key::MouseLeft] {
            let mut st = submit_state("command_right");
            assert!(st.process_event(&event(cmd, None, true)).is_empty());
            assert!(st.process_event(&event(cmd, Some(key), true)).is_empty());
            assert!(st.process_event(&event(cmd, Some(key), false)).is_empty());
            assert!(st.process_event(&up).is_empty());
        }

        let mut st = submit_state("command_right");
        assert!(st.process_event(&event(cmd, None, true)).is_empty());
        assert!(st.process_event(&event(both, None, true)).is_empty());
        assert!(st.process_event(&event(cmd, None, false)).is_empty());
        assert!(st.process_event(&up).is_empty());

        let start = Instant::now();
        let late = start + SUBMIT_TAP_MAX + Duration::from_millis(1);
        assert!(
            st.process_event_at(&event(cmd, None, true), start)
                .is_empty()
        );
        assert!(st.process_event_at(&up, late).is_empty());

        // Suspending mid-tap forgets it.
        assert!(st.process_event(&event(cmd, None, true)).is_empty());
        st.clear_pressed();
        assert!(st.process_event(&up).is_empty());
    }

    #[test]
    fn keyed_submit_fires_on_press_and_ignores_autorepeat() {
        let mut st = submit_state("ctrl+space");
        let space = Some(handy_keys::Key::Space);
        let down = event(Modifiers::CTRL_LEFT, space, true);
        assert_eq!(st.process_event(&down), vec![HotkeyAction::SubmitToggled]);
        assert!(st.process_event(&down).is_empty());
        assert!(
            st.process_event(&event(Modifiers::CTRL_LEFT, space, false))
                .is_empty()
        );
        let other = event(Modifiers::empty(), Some(handy_keys::Key::A), true);
        assert!(st.process_event(&other).is_empty());
        assert_eq!(st.process_event(&down), vec![HotkeyAction::SubmitToggled]);
    }

    #[test]
    fn blocks_keyed_submit_but_not_a_lone_modifier() {
        let blocking: BlockingHotkeys = Arc::new(Mutex::new(HashSet::new()));
        sync_blocking_set(&submit_state("command_right"), &blocking);
        assert_eq!(blocking.lock().unwrap().len(), 1);
        sync_blocking_set(&submit_state("ctrl+space"), &blocking);
        assert_eq!(blocking.lock().unwrap().len(), 2);
    }

    #[test]
    fn detects_conflicting_shortcuts() {
        for (dictate, submit) in [
            ("command_right", "command_right"),
            ("command", "command_right"),
            ("option+space", "option_right+space"),
            ("option_right", "option_right+command_right"),
            ("option_right", "option_right+space"),
        ] {
            assert!(shortcuts_conflict(dictate, submit), "{dictate} / {submit}");
        }
        for (dictate, submit) in [
            ("option_right", "command_right"),
            ("option_right+command_right", "command_right"),
            ("command_right+space", "command_right"),
            ("option_left", "option_right"),
            ("option+space", "ctrl+space"),
            ("option_right", ""),
        ] {
            assert!(!shortcuts_conflict(dictate, submit), "{dictate} / {submit}");
        }
    }

    #[test]
    fn watches_secure_input_when_either_shortcut_has_a_key() {
        assert!(!needs_secure_input_watch("option_right", "command_right"));
        assert!(!needs_secure_input_watch("option_right", ""));
        assert!(needs_secure_input_watch("option_right", "ctrl+space"));
        assert!(needs_secure_input_watch("option+space", ""));
    }
}
