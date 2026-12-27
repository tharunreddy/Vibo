//! Receipt-sequenced reliable cursor paste on macOS.
//!
//! Publishes the transcript to `NSPasteboard` as a lazy promise (`declareTypes:owner:`),
//! injects a layout-aware `Cmd+V` via `CGEvent`, observes the target app's read receipt
//! (`pasteboard:provideDataForType:`), and restores the user's previous clipboard once
//! reads go quiet (never clobbering a newer external copy).

pub mod input;
pub mod macos;

use std::time::{Duration, Instant};
use tokio::sync::oneshot;

pub const QUIET_PERIOD: Duration = Duration::from_millis(200);
pub const RESTORE_TIMEOUT: Duration = Duration::from_secs(8);
pub const CHORD_HOLD_MS: u64 = 60;
/// How long the target app has to read the pasted text before Enter is given up on.
const SUBMIT_RECEIPT_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Time for the target app to insert the text it just read before Enter arrives.
const SUBMIT_SETTLE: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub(crate) struct TxState {
    pub published_at: Instant,
    pub injected_at: Option<Instant>,
    pub receipts: Vec<Instant>,
    pub ownership_lost: bool,
    pub cancelled: bool,
    pub logged_receipt: bool,
    /// Fired on the first read after `Cmd+V`, when the caller waits to press Enter.
    pub on_receipt: Option<oneshot::Sender<()>>,
}

impl TxState {
    pub fn new() -> Self {
        Self {
            published_at: Instant::now(),
            injected_at: None,
            receipts: Vec::new(),
            ownership_lost: false,
            cancelled: false,
            logged_receipt: false,
            on_receipt: None,
        }
    }

    pub fn record_receipt(&mut self, at: Instant) {
        self.receipts.push(at);
        if self.injected_at.is_some_and(|injected| at >= injected)
            && let Some(tx) = self.on_receipt.take()
        {
            let _ = tx.send(());
        }
        if !self.logged_receipt
            && let Some(injected) = self.injected_at
            && at >= injected
        {
            self.logged_receipt = true;
            tracing::debug!(
                after_chord_ms = at.duration_since(injected).as_millis() as u64,
                "Target app read promised clipboard transcript"
            );
        }
    }

    pub fn last_receipt_after_injection(&self) -> Option<Instant> {
        let injected = self.injected_at?;
        self.receipts.iter().copied().rev().find(|t| *t >= injected)
    }

    #[cfg(test)]
    pub fn any_receipt_after_injection(&self) -> bool {
        self.last_receipt_after_injection().is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitDecision {
    WaitUntil(Instant),
    Finish,
}

pub(crate) fn evaluate(state: &TxState, now: Instant) -> WaitDecision {
    if state.ownership_lost || state.cancelled {
        return WaitDecision::Finish;
    }
    let hard_deadline = state.published_at + RESTORE_TIMEOUT;
    if now >= hard_deadline {
        return WaitDecision::Finish;
    }
    if let Some(last) = state.last_receipt_after_injection() {
        let quiet_deadline = (last + QUIET_PERIOD).min(hard_deadline);
        if now >= quiet_deadline {
            return WaitDecision::Finish;
        }
        return WaitDecision::WaitUntil(quiet_deadline);
    }
    WaitDecision::WaitUntil(hard_deadline)
}

/// Pre-snapshots the current clipboard asynchronously on the macOS main thread so
/// heavy clipboard items (e.g. PNG/TIFF screenshots or lazy promises) are materialized
/// while recording/waiting rather than on the paste critical path.
pub fn presnapshot_clipboard_async() {
    macos::presnapshot_clipboard_async();
}

/// Releases any cached pre-snapshot (e.g. up to 64 MiB of clipboard data) when a
/// dictation ends empty, silent, cancelled, or failed without pasting.
pub fn clear_presnapshot() {
    macos::clear_presnapshot();
}

/// Pastes `text` at the current cursor position on the macOS main thread without
/// occupying a Tokio blocking thread. Resolves as soon as the `Cmd+V` chord is posted;
/// clipboard restoration finishes asynchronously via event-driven receipt tracking.
pub async fn paste_at_cursor_async(text: String, preserve_clipboard: bool) -> Result<(), String> {
    macos::paste_on_main_async(text, preserve_clipboard, None).await
}

/// A posted paste whose text the target app may not have read yet.
pub struct PendingSubmit {
    receipt: oneshot::Receiver<()>,
    pasted_at: Instant,
}

/// Like [`paste_at_cursor_async`], but returns a token for pressing Enter afterwards.
pub async fn paste_for_submit_async(
    text: String,
    preserve_clipboard: bool,
) -> Result<PendingSubmit, String> {
    let (tx, receipt) = oneshot::channel();
    macos::paste_on_main_async(text, preserve_clipboard, Some(tx)).await?;
    Ok(PendingSubmit {
        receipt,
        pasted_at: Instant::now(),
    })
}

impl PendingSubmit {
    /// Presses Enter once the target app has read the pasted text. Returns `false` without
    /// pressing it if the text was never read or `target_pid` is no longer the frontmost app.
    /// Dropping the future cancels the key press.
    pub async fn press_enter(self, target_pid: Option<i32>) -> bool {
        let Some(target_pid) = target_pid else {
            return false;
        };
        match tokio::time::timeout(SUBMIT_RECEIPT_TIMEOUT, self.receipt).await {
            Ok(Ok(())) => {}
            _ => {
                tracing::warn!("Target app didn't read the pasted text; not pressing Enter");
                return false;
            }
        }
        let command_released_at = self.pasted_at + Duration::from_millis(CHORD_HOLD_MS);
        let ready_at = Instant::now().max(command_released_at) + SUBMIT_SETTLE;
        tokio::time::sleep_until(ready_at.into()).await;
        macos::press_return_if_frontmost(target_pid).await
    }
}

/// Process ID of the app that currently receives keyboard input.
pub fn frontmost_app_pid() -> Option<i32> {
    macos::frontmost_app_pid()
}

/// Copies `text` plainly to the general macOS pasteboard (for "Copy Last Transcript").
pub fn copy_to_clipboard(text: &str) {
    macos::copy_plain_text_async(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_after(ago: Duration) -> TxState {
        let mut s = TxState::new();
        s.published_at = Instant::now() - ago;
        s
    }

    #[test]
    fn waits_until_quiet_period_after_post_injection_receipt() {
        let mut s = state_after(Duration::from_millis(300));
        s.injected_at = Some(Instant::now() - Duration::from_millis(250));
        s.receipts.push(Instant::now() - Duration::from_millis(50));
        assert!(matches!(
            evaluate(&s, Instant::now()),
            WaitDecision::WaitUntil(_)
        ));

        s.receipts.clear();
        s.receipts.push(Instant::now() - QUIET_PERIOD);
        assert!(matches!(evaluate(&s, Instant::now()), WaitDecision::Finish));
    }

    #[test]
    fn ignores_pre_injection_receipt() {
        let mut s = state_after(Duration::from_millis(300));
        s.receipts.push(Instant::now() - Duration::from_millis(200));
        s.injected_at = Some(Instant::now() - Duration::from_millis(100));
        assert!(!s.any_receipt_after_injection());
        assert!(matches!(
            evaluate(&s, Instant::now()),
            WaitDecision::WaitUntil(_)
        ));
    }

    #[test]
    fn receipt_signal_fires_only_for_reads_after_injection() {
        let (tx, mut rx) = oneshot::channel();
        let mut s = TxState::new();
        s.on_receipt = Some(tx);
        let injected = Instant::now();
        s.record_receipt(injected);
        assert!(rx.try_recv().is_err());

        s.injected_at = Some(injected);
        s.record_receipt(injected - Duration::from_millis(1));
        assert!(rx.try_recv().is_err());

        s.record_receipt(injected + Duration::from_millis(1));
        assert!(rx.try_recv().is_ok());
    }

    #[tokio::test]
    async fn enter_is_not_pressed_without_a_target_or_a_read() {
        for target in [None, Some(1)] {
            let (tx, receipt) = oneshot::channel();
            drop(tx);
            let pending = PendingSubmit {
                receipt,
                pasted_at: Instant::now(),
            };
            assert!(!pending.press_enter(target).await);
        }
    }
}
