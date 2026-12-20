//! Native macOS platform integration (AppKit overlay, menu bar, permissions, autostart).

pub mod autostart;
pub mod overlay;
pub mod permissions;
pub mod tray;
pub mod vocab_editor;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationDelegate, NSApplicationTerminateReply, NSWorkspace,
    NSWorkspaceScreensDidSleepNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{NSNotification, NSObject, NSObjectProtocol};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::Arc;

struct AppDelegateIvars {
    on_should_terminate: Arc<dyn Fn() -> bool + Send + Sync>,
    on_will_terminate: Arc<dyn Fn() + Send + Sync>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ViboAppDelegate"]
    #[ivars = AppDelegateIvars]
    struct ViboAppDelegate;

    unsafe impl NSObjectProtocol for ViboAppDelegate {}

    unsafe impl NSApplicationDelegate for ViboAppDelegate {
        #[unsafe(method(applicationShouldTerminate:))]
        fn application_should_terminate(
            &self,
            _sender: &NSApplication,
        ) -> NSApplicationTerminateReply {
            if (self.ivars().on_should_terminate)() {
                NSApplicationTerminateReply::TerminateNow
            } else {
                NSApplicationTerminateReply::TerminateLater
            }
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn application_will_terminate(&self, _notification: &NSNotification) {
            (self.ivars().on_will_terminate)();
        }
    }
);

impl ViboAppDelegate {
    fn new(
        mtm: MainThreadMarker,
        on_should_terminate: Arc<dyn Fn() -> bool + Send + Sync>,
        on_will_terminate: Arc<dyn Fn() + Send + Sync>,
    ) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(AppDelegateIvars {
            on_should_terminate,
            on_will_terminate,
        });
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    static SLEEP_OBSERVERS: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>> =
        const { RefCell::new(Vec::new()) };
    static APP_DELEGATE: RefCell<Option<Retained<ViboAppDelegate>>> = const { RefCell::new(None) };
}

/// Installs an `NSApplicationDelegate` so external quit paths (`osascript -e 'quit app "Vibo"'`,
/// macOS logout/restart, Dock quit) run sidecar teardown before the process exits instead of
/// leaving Splash or `vibo-cohere-helper` orphaned.
pub fn install_app_delegate_on_main(
    mtm: MainThreadMarker,
    app: &NSApplication,
    on_should_terminate: Arc<dyn Fn() -> bool + Send + Sync>,
    on_will_terminate: Arc<dyn Fn() + Send + Sync>,
) {
    APP_DELEGATE.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let delegate = ViboAppDelegate::new(mtm, on_should_terminate, on_will_terminate);
        app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        *slot.borrow_mut() = Some(delegate);
    });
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
