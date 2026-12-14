//! Native macOS platform integration (AppKit overlay, menu bar, permissions, autostart).

pub mod autostart;
pub mod overlay;
pub mod permissions;
pub mod tray;
pub mod vocab_editor;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceScreensDidSleepNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{NSNotification, NSObjectProtocol};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::Arc;

thread_local! {
    static SLEEP_OBSERVERS: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>> =
        const { RefCell::new(Vec::new()) };
}

/// Registers macOS workspace observers for system sleep and display sleep so idle
/// background tasks (such as Cloud Mode standby socket rotation) pause cleanly on sleep.
pub fn install_sleep_observer_on_main(
    _mtm: MainThreadMarker,
    on_sleep: Arc<dyn Fn() + Send + Sync>,
) {
    SLEEP_OBSERVERS.with(|slot| {
        let mut observers = slot.borrow_mut();
        if !observers.is_empty() {
            return;
        }
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let names = unsafe {
            [
                NSWorkspaceWillSleepNotification,
                NSWorkspaceScreensDidSleepNotification,
            ]
        };
        for name in names {
            let cb = Arc::clone(&on_sleep);
            let block = RcBlock::new(move |_notif: NonNull<NSNotification>| {
                cb();
            });
            let observer = unsafe {
                center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
            };
            observers.push(observer);
        }
    });
}
