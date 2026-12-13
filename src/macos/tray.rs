//! Native macOS `NSStatusItem` menu bar + native `NSAlert` dialogs for API key,
//! custom vocabulary, post-processing prompt, interactive shortcut capture, and permissions.

use crate::asr::gemini_live::GEMINI_MAX_CUSTOM_VOCABULARY;
use crate::audio::capture;
use crate::hotkeys;
use crate::local::kapitsa::KapitsaManager;
use crate::local::setup::SetupStatus;
use crate::macos::permissions;
use crate::settings::{
    self, DEFAULT_POST_PROCESS_PROMPT, DictationEngine, OverlayPosition, Settings,
    ShortcutActivation, SoundTheme,
};
use crate::telemetry;
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{Bool, ProtocolObject};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSApplication,
    NSAutoresizingMaskOptions, NSBezierPath, NSBorderType, NSColor, NSControlStateValueOff,
    NSControlStateValueOn, NSEventModifierFlags, NSFont, NSGradient, NSImage, NSMenu,
    NSMenuDelegate, NSMenuItem, NSScrollView, NSSecureTextField, NSStatusBar, NSStatusItem,
    NSTextAlignment, NSTextField, NSTextView, NSVariableStatusItemLength,
};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconState {
    Idle,
    Listening,
    Polishing,
}

#[derive(Debug, Clone)]
pub enum TrayAction {
    Cancel,
    CopyLastTranscript,
    SetEngine(DictationEngine),
    OpenCustomVocabularyDialog,
    OpenPostProcessPromptDialog,
    SelectKapitsaModel(String),
    RefreshKapitsaModels,
    RetryLocalSetup,
    CancelLocalSetup,
    SelectMicrophone(Option<String>),
    SetShortcut(String),
    RecordShortcutInteractive,
    SetActivation(ShortcutActivation),
    SetOverlayPosition(OverlayPosition),
    ToggleSoundFeedback,
    SetSoundTheme(SoundTheme),
    ToggleLaunchAtLogin,
    ToggleTrailingSpace,
    OpenApiKeyDialog,
    OpenPermissionsDialog,
    OpenSettingsFile,
    OpenLogsFolder,
    Quit,
}

pub struct TraySnapshot {
    pub icon_state: TrayIconState,
    pub settings: Settings,
    pub has_last_transcript: bool,
    pub permissions_ok: bool,
    pub secure_input_warning: bool,
    pub api_key_missing: bool,
    pub local_warning: Option<String>,
    pub local_setup_status: SetupStatus,
    pub kapitsa_models: Vec<String>,
}

struct MenuTargetIvars {
    on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
    mic_names: RefCell<Vec<String>>,
    selected_mic: RefCell<Option<String>>,
    kapitsa_models: RefCell<Vec<String>>,
    is_local_engine: Cell<bool>,
}

const TAG_CANCEL: isize = 1;
const TAG_COPY_LAST: isize = 2;
const TAG_ENGINE_CLOUD: isize = 3;
const TAG_ENGINE_LOCAL: isize = 4;
const TAG_MIC_DEFAULT: isize = 5;
const TAG_RECORD_SHORTCUT: isize = 6;
const TAG_PRESET_R_OPT_CMD: isize = 7;
const TAG_PRESET_OPT_SPACE: isize = 8;
const TAG_PRESET_R_OPT: isize = 9;
const TAG_PRESET_R_CMD: isize = 10;
const TAG_ACT_HOLD_OR_TOGGLE: isize = 11;
const TAG_ACT_PTT: isize = 12;
const TAG_ACT_TOGGLE: isize = 13;
const TAG_POS_BOTTOM: isize = 14;
const TAG_POS_TOP: isize = 15;
const TAG_TOGGLE_SOUND: isize = 16;
const TAG_THEME_POP: isize = 17;
const TAG_THEME_MARIMBA: isize = 18;
const TAG_TOGGLE_LOGIN: isize = 19;
const TAG_TOGGLE_TRAILING_SPACE: isize = 25;
const TAG_CUSTOM_VOCAB: isize = 26;
const TAG_WORD_STATS: isize = 27;
const TAG_MIC_SUBMENU: isize = 28;
const TAG_POST_PROCESS_PROMPT: isize = 29;
const TAG_RETRY_LOCAL_SETUP: isize = 30;
const TAG_CANCEL_LOCAL_SETUP: isize = 31;
const TAG_API_KEY: isize = 20;
const TAG_PERMISSIONS: isize = 21;
const TAG_OPEN_SETTINGS: isize = 22;
const TAG_OPEN_LOGS: isize = 23;
const TAG_QUIT: isize = 24;
const TAG_MIC_BASE: isize = 1000;
const TAG_KAPITSA_MODEL_BASE: isize = 2000;

define_class!(
    #[unsafe(super(objc2_foundation::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ViboMenuTarget"]
    #[ivars = MenuTargetIvars]
    struct ViboMenuTarget;

    unsafe impl NSObjectProtocol for ViboMenuTarget {}

    unsafe impl NSMenuDelegate for ViboMenuTarget {
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, menu: &NSMenu) {
            let devices = capture::list_input_devices();
            *self.ivars().mic_names.borrow_mut() = devices.clone();

            let rebuilt = TRAY.with(|slot| {
                let borrow = slot.borrow();
                let Some(inner) = borrow.as_ref() else {
                    return false;
                };
                inner.menu_open.set(true);
                if inner.menu_dirty.replace(false)
                    && let Some(mtm) = MainThreadMarker::new()
                    && let Some(snapshot) = inner.latest_snapshot.borrow().as_ref()
                {
                    populate_menu_items(mtm, inner, menu, snapshot, &devices);
                    return true;
                }
                false
            });

            if !rebuilt {
                if let Some(item) = menu.itemWithTag(TAG_WORD_STATS) {
                    let label = telemetry::word_stats().menu_label();
                    item.setTitle(&NSString::from_str(&label));
                }
                if let Some(mic_root) = menu.itemWithTag(TAG_MIC_SUBMENU)
                    && let Some(mtm) = MainThreadMarker::new()
                {
                    let selected = self.ivars().selected_mic.borrow().clone();
                    let mic_menu = build_mic_submenu(mtm, self, selected.as_deref(), &devices);
                    mic_root.setSubmenu(Some(&mic_menu));
                }
            }
            if self.ivars().is_local_engine.get() {
                (self.ivars().on_action)(TrayAction::RefreshKapitsaModels);
            }
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _menu: &NSMenu) {
            TRAY.with(|slot| {
                if let Some(inner) = slot.borrow().as_ref() {
                    inner.menu_open.set(false);
                }
            });
        }
    }

    impl ViboMenuTarget {
        #[unsafe(method(onMenuItem:))]
        fn on_menu_item(&self, sender: Option<&NSMenuItem>) {
            let Some(item) = sender else {
                return;
            };
            let tag = item.tag();
            let action = match tag {
                TAG_CANCEL => Some(TrayAction::Cancel),
                TAG_COPY_LAST => Some(TrayAction::CopyLastTranscript),
                TAG_ENGINE_CLOUD => Some(TrayAction::SetEngine(DictationEngine::Cloud)),
                TAG_ENGINE_LOCAL => Some(TrayAction::SetEngine(DictationEngine::Local)),
                TAG_CUSTOM_VOCAB => Some(TrayAction::OpenCustomVocabularyDialog),
                TAG_POST_PROCESS_PROMPT => Some(TrayAction::OpenPostProcessPromptDialog),
                TAG_RETRY_LOCAL_SETUP => Some(TrayAction::RetryLocalSetup),
                TAG_CANCEL_LOCAL_SETUP => Some(TrayAction::CancelLocalSetup),
                TAG_MIC_DEFAULT => Some(TrayAction::SelectMicrophone(None)),
                TAG_RECORD_SHORTCUT => Some(TrayAction::RecordShortcutInteractive),
                TAG_PRESET_R_OPT_CMD => Some(TrayAction::SetShortcut("option_right+command_right".into())),
                TAG_PRESET_OPT_SPACE => Some(TrayAction::SetShortcut("option+space".into())),
                TAG_PRESET_R_OPT => Some(TrayAction::SetShortcut("option_right".into())),
                TAG_PRESET_R_CMD => Some(TrayAction::SetShortcut("command_right".into())),
                TAG_ACT_HOLD_OR_TOGGLE => Some(TrayAction::SetActivation(ShortcutActivation::HoldOrToggle)),
                TAG_ACT_PTT => Some(TrayAction::SetActivation(ShortcutActivation::PushToTalk)),
                TAG_ACT_TOGGLE => Some(TrayAction::SetActivation(ShortcutActivation::Toggle)),
                TAG_POS_BOTTOM => Some(TrayAction::SetOverlayPosition(OverlayPosition::Bottom)),
                TAG_POS_TOP => Some(TrayAction::SetOverlayPosition(OverlayPosition::Top)),
                TAG_TOGGLE_SOUND => Some(TrayAction::ToggleSoundFeedback),
                TAG_THEME_POP => Some(TrayAction::SetSoundTheme(SoundTheme::Pop)),
                TAG_THEME_MARIMBA => Some(TrayAction::SetSoundTheme(SoundTheme::Marimba)),
                TAG_TOGGLE_LOGIN => Some(TrayAction::ToggleLaunchAtLogin),
                TAG_TOGGLE_TRAILING_SPACE => Some(TrayAction::ToggleTrailingSpace),
                TAG_API_KEY => Some(TrayAction::OpenApiKeyDialog),
                TAG_PERMISSIONS => Some(TrayAction::OpenPermissionsDialog),
                TAG_OPEN_SETTINGS => Some(TrayAction::OpenSettingsFile),
                TAG_OPEN_LOGS => Some(TrayAction::OpenLogsFolder),
                TAG_QUIT => Some(TrayAction::Quit),
                t if t >= TAG_KAPITSA_MODEL_BASE => {
                    let idx = (t - TAG_KAPITSA_MODEL_BASE) as usize;
                    self.ivars()
                        .kapitsa_models
                        .borrow()
                        .get(idx)
                        .cloned()
                        .map(TrayAction::SelectKapitsaModel)
                }
                t if t >= TAG_MIC_BASE => {
                    let idx = (t - TAG_MIC_BASE) as usize;
                    self.ivars()
                        .mic_names
                        .borrow()
                        .get(idx)
                        .cloned()
                        .map(|name| TrayAction::SelectMicrophone(Some(name)))
                }
                _ => None,
            };
            if let Some(action) = action {
                (self.ivars().on_action)(action);
            }
        }
    }
);

impl ViboMenuTarget {
    fn new(
        mtm: MainThreadMarker,
        on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
    ) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(MenuTargetIvars {
            on_action,
            mic_names: RefCell::new(Vec::new()),
            selected_mic: RefCell::new(None),
            kapitsa_models: RefCell::new(Vec::new()),
            is_local_engine: Cell::new(false),
        });
        unsafe { msg_send![super(this), init] }
    }
}

struct TrayInner {
    status_item: Retained<NSStatusItem>,
    _menu: Retained<NSMenu>,
    target: Retained<ViboMenuTarget>,
    icon_cache: [Retained<NSImage>; 4],
    last_icon_idx: Cell<Option<usize>>,
    last_warning: Cell<bool>,
    kapitsa_root: RefCell<Option<Retained<NSMenuItem>>>,
    menu_open: Cell<bool>,
    menu_dirty: Cell<bool>,
    latest_snapshot: RefCell<Option<TraySnapshot>>,
}

thread_local! {
    static TRAY: RefCell<Option<TrayInner>> = const { RefCell::new(None) };
    static CAPTURE_PREVIEW: RefCell<Option<Retained<NSTextField>>> = const { RefCell::new(None) };
}

fn make_item(
    mtm: MainThreadMarker,
    title: &str,
    key_equiv: &str,
    tag: isize,
    target: &ViboMenuTarget,
    enabled: bool,
    checked: bool,
) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(),
            &NSString::from_str(title),
            if enabled {
                Some(sel!(onMenuItem:))
            } else {
                None
            },
            &NSString::from_str(key_equiv),
        )
    };
    item.setTag(tag);
    item.setEnabled(enabled);
    if enabled {
        unsafe { item.setTarget(Some(target)) };
    }
    item.setState(if checked {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    item
}

fn make_header(mtm: MainThreadMarker, title: &str) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(),
            &NSString::from_str(title),
            None,
            &NSString::from_str(""),
        )
    };
    item.setEnabled(false);
    item
}

fn build_kapitsa_submenu(
    mtm: MainThreadMarker,
    t: &ViboMenuTarget,
    models: &[String],
    active_model: &str,
) -> Retained<NSMenu> {
    let has_exact_match = models.iter().any(|m| m.eq_ignore_ascii_case(active_model));
    let kap_menu = NSMenu::new(mtm);
    kap_menu.setAutoenablesItems(false);
    for (idx, model_id) in models.iter().enumerate() {
        let checked = if has_exact_match {
            model_id.eq_ignore_ascii_case(active_model)
        } else {
            KapitsaManager::model_matches(model_id, active_model)
        };
        kap_menu.addItem(&make_item(
            mtm,
            model_id,
            "",
            TAG_KAPITSA_MODEL_BASE + idx as isize,
            t,
            true,
            checked,
        ));
    }
    kap_menu
}

fn build_mic_submenu(
    mtm: MainThreadMarker,
    t: &ViboMenuTarget,
    selected_mic: Option<&str>,
    devices: &[String],
) -> Retained<NSMenu> {
    let mic_menu = NSMenu::new(mtm);
    mic_menu.setAutoenablesItems(false);
    mic_menu.addItem(&make_item(
        mtm,
        "System Default",
        "",
        TAG_MIC_DEFAULT,
        t,
        true,
        selected_mic.is_none(),
    ));
    if !devices.is_empty() {
        mic_menu.addItem(&NSMenuItem::separatorItem(mtm));
        for (idx, name) in devices.iter().enumerate() {
            let checked = selected_mic == Some(name.as_str());
            mic_menu.addItem(&make_item(
                mtm,
                name,
                "",
                TAG_MIC_BASE + idx as isize,
                t,
                true,
                checked,
            ));
        }
    }
    mic_menu
}

const STATUS_ICON_WIDTH: f64 = 22.0;
const STATUS_ICON_HEIGHT: f64 = 18.0;

fn gemini_sparkle_path(cx: f64, cy: f64, r: f64, waist: f64) -> Retained<NSBezierPath> {
    let path = NSBezierPath::bezierPath();
    let k = r * waist;
    path.moveToPoint(NSPoint::new(cx, cy - r));
    path.curveToPoint_controlPoint1_controlPoint2(
        NSPoint::new(cx + r, cy),
        NSPoint::new(cx + k, cy - k),
        NSPoint::new(cx + k, cy - k),
    );
    path.curveToPoint_controlPoint1_controlPoint2(
        NSPoint::new(cx, cy + r),
        NSPoint::new(cx + k, cy + k),
        NSPoint::new(cx + k, cy + k),
    );
    path.curveToPoint_controlPoint1_controlPoint2(
        NSPoint::new(cx - r, cy),
        NSPoint::new(cx - k, cy + k),
        NSPoint::new(cx - k, cy + k),
    );
    path.curveToPoint_controlPoint1_controlPoint2(
        NSPoint::new(cx, cy - r),
        NSPoint::new(cx - k, cy - k),
        NSPoint::new(cx - k, cy - k),
    );
    path.closePath();
    path
}

fn build_status_icon(state: TrayIconState, warning: bool) -> Retained<NSImage> {
    let is_template = matches!((state, warning), (TrayIconState::Idle, false));
    let handler = RcBlock::new(move |dst_rect: NSRect| -> Bool {
        let ox = dst_rect.origin.x;
        let oy = dst_rect.origin.y;

        // 4 sculpted soundwave bars cradling the upper-right accent jewel.
        let bar_w = 2.2;
        let bars: [(f64, f64, f64); 4] = match state {
            TrayIconState::Listening => [
                (1.8, 9.5, 8.0),
                (5.3, 9.2, 13.8),
                (8.8, 9.6, 10.6),
                (12.3, 12.1, 5.2),
            ],
            TrayIconState::Idle | TrayIconState::Polishing => [
                (1.8, 9.6, 5.8),
                (5.3, 9.2, 12.8),
                (8.8, 9.8, 9.0),
                (12.3, 12.3, 4.6),
            ],
        };

        let bar_color = if is_template {
            NSColor::blackColor()
        } else {
            NSColor::labelColor()
        };
        bar_color.setFill();
        for (x, cy, h) in bars {
            let rect = NSRect::new(
                NSPoint::new(ox + x, oy + cy - h / 2.0),
                NSSize::new(bar_w, h),
            );
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, bar_w / 2.0, bar_w / 2.0)
                .fill();
        }

        let jx = ox + 16.7;
        let jy = oy + 5.5;

        match (state, warning) {
            (TrayIconState::Idle, false) => {
                NSColor::blackColor().setFill();
                gemini_sparkle_path(jx, jy, 4.3, 0.16).fill();
            }
            (TrayIconState::Listening, _) => {
                // Coral-red live recording indicator with subtle glow halo.
                NSColor::colorWithSRGBRed_green_blue_alpha(0.98, 0.31, 0.34, 0.30).setFill();
                let halo_r = 3.9;
                NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                    NSPoint::new(jx - halo_r, jy - halo_r),
                    NSSize::new(halo_r * 2.0, halo_r * 2.0),
                ))
                .fill();

                NSColor::colorWithSRGBRed_green_blue_alpha(0.98, 0.30, 0.33, 1.0).setFill();
                let dot_r = 2.6;
                NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                    NSPoint::new(jx - dot_r, jy - dot_r),
                    NSSize::new(dot_r * 2.0, dot_r * 2.0),
                ))
                .fill();
            }
            (TrayIconState::Polishing, _) => {
                // Luminous cyan-to-violet Gemini sparkle matching Vibo branding.
                let star = gemini_sparkle_path(jx, jy, 4.6, 0.16);
                let start = NSColor::colorWithSRGBRed_green_blue_alpha(0.20, 0.78, 1.0, 1.0);
                let end = NSColor::colorWithSRGBRed_green_blue_alpha(0.56, 0.34, 1.0, 1.0);
                if let Some(grad) =
                    NSGradient::initWithStartingColor_endingColor(NSGradient::alloc(), &start, &end)
                {
                    grad.drawInBezierPath_angle(&star, -45.0);
                } else {
                    end.setFill();
                    star.fill();
                }
            }
            (TrayIconState::Idle, true) => {
                // Warm amber attention badge with subtle halo.
                NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.66, 0.14, 0.28).setFill();
                let halo_r = 3.9;
                NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                    NSPoint::new(jx - halo_r, jy - halo_r),
                    NSSize::new(halo_r * 2.0, halo_r * 2.0),
                ))
                .fill();

                NSColor::colorWithSRGBRed_green_blue_alpha(0.98, 0.62, 0.10, 1.0).setFill();
                let dot_r = 2.6;
                NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
                    NSPoint::new(jx - dot_r, jy - dot_r),
                    NSSize::new(dot_r * 2.0, dot_r * 2.0),
                ))
                .fill();
            }
        }

        Bool::YES
    });

    let img = NSImage::imageWithSize_flipped_drawingHandler(
        NSSize::new(STATUS_ICON_WIDTH, STATUS_ICON_HEIGHT),
        true,
        &handler,
    );
    img.setTemplate(is_template);
    let desc = match (state, warning) {
        (TrayIconState::Listening, _) => "Vibo — Listening",
        (TrayIconState::Polishing, _) => "Vibo — Polishing",
        (TrayIconState::Idle, true) => "Vibo — Attention Required",
        (TrayIconState::Idle, false) => "Vibo",
    };
    img.setAccessibilityDescription(Some(&NSString::from_str(desc)));
    img
}

fn icon_cache_index(state: TrayIconState, warning: bool) -> usize {
    match (state, warning) {
        (TrayIconState::Idle, false) => 0,
        (TrayIconState::Idle, true) => 1,
        (TrayIconState::Listening, _) => 2,
        (TrayIconState::Polishing, _) => 3,
    }
}

fn apply_cached_status_icon(
    mtm: MainThreadMarker,
    inner: &TrayInner,
    state: TrayIconState,
    warning: bool,
) {
    let idx = icon_cache_index(state, warning);
    if inner.last_icon_idx.get() == Some(idx) {
        return;
    }
    if let Some(button) = inner.status_item.button(mtm) {
        button.setImage(Some(&inner.icon_cache[idx]));
        button.setTitle(&NSString::from_str(""));
        inner.last_icon_idx.set(Some(idx));
    }
}

pub fn init_on_main(mtm: MainThreadMarker, on_action: Arc<dyn Fn(TrayAction) + Send + Sync>) {
    TRAY.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let bar = NSStatusBar::systemStatusBar();
        let status_item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let target = ViboMenuTarget::new(mtm, on_action);
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        status_item.setMenu(Some(&menu));

        let icon_cache = [
            build_status_icon(TrayIconState::Idle, false),
            build_status_icon(TrayIconState::Idle, true),
            build_status_icon(TrayIconState::Listening, false),
            build_status_icon(TrayIconState::Polishing, false),
        ];

        let inner = TrayInner {
            status_item,
            _menu: menu,
            target,
            icon_cache,
            last_icon_idx: Cell::new(None),
            last_warning: Cell::new(false),
            kapitsa_root: RefCell::new(None),
            menu_open: Cell::new(false),
            menu_dirty: Cell::new(true),
            latest_snapshot: RefCell::new(None),
        };
        apply_cached_status_icon(mtm, &inner, TrayIconState::Idle, false);
        *slot.borrow_mut() = Some(inner);
    });
}

/// Fast-path icon-only update for hot dictation state transitions (start / stop / finish).
/// Swaps the pre-cached menu bar icon without rebuilding `NSMenu` or running permission/stat checks.
pub fn set_icon_state(state: TrayIconState, has_last_transcript: Option<bool>) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        TRAY.with(|slot| {
            let borrow = slot.borrow();
            let Some(inner) = borrow.as_ref() else { return };
            if let Some(snap) = inner.latest_snapshot.borrow_mut().as_mut() {
                snap.icon_state = state;
                if let Some(has_last) = has_last_transcript {
                    snap.has_last_transcript = has_last;
                }
            }
            inner.menu_dirty.set(true);
            apply_cached_status_icon(mtm, inner, state, inner.last_warning.get());
        });
    });
}

/// Updates the Kapitsa Model submenu in-place on the main thread so newly discovered models
/// appear immediately even while the menu bar dropdown is currently open.
pub fn update_kapitsa_models(models: Vec<String>, active_model: String) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        TRAY.with(|slot| {
            let borrow = slot.borrow();
            let Some(inner) = borrow.as_ref() else { return };
            *inner.target.ivars().kapitsa_models.borrow_mut() = models.clone();
            if let Some(snap) = inner.latest_snapshot.borrow_mut().as_mut() {
                snap.kapitsa_models = models.clone();
            }
            if inner.menu_open.get() {
                if let Some(kap_root) = inner.kapitsa_root.borrow().as_ref() {
                    let kap_menu =
                        build_kapitsa_submenu(mtm, &inner.target, &models, &active_model);
                    kap_root.setSubmenu(Some(&kap_menu));
                }
            } else {
                inner.menu_dirty.set(true);
            }
        });
    });
}

pub fn update(snapshot: TraySnapshot) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        TRAY.with(|slot| {
            let borrow = slot.borrow();
            let Some(inner) = borrow.as_ref() else { return };
            let warning = !snapshot.permissions_ok
                || snapshot.secure_input_warning
                || snapshot.api_key_missing
                || snapshot.local_warning.is_some()
                || snapshot.local_setup_status.failed_label().is_some();
            inner.last_warning.set(warning);
            apply_cached_status_icon(mtm, inner, snapshot.icon_state, warning);
            inner
                .target
                .ivars()
                .is_local_engine
                .set(snapshot.settings.engine == DictationEngine::Local);
            *inner.latest_snapshot.borrow_mut() = Some(snapshot);
            inner.menu_dirty.set(true);
        });
    });
}

fn populate_menu_items(
    mtm: MainThreadMarker,
    inner: &TrayInner,
    menu: &NSMenu,
    snap: &TraySnapshot,
    devices: &[String],
) {
    menu.removeAllItems();
    menu.setAutoenablesItems(false);

    let t = &inner.target;
    let s = &snap.settings;
    t.ivars()
        .is_local_engine
        .set(s.engine == DictationEngine::Local);

    let header_title = match s.engine {
        DictationEngine::Cloud => format!(
            "Vibo v{} — Gemini Transcribe Live 1",
            env!("CARGO_PKG_VERSION")
        ),
        DictationEngine::Local => format!(
            "Vibo v{} — Local (Cohere + Kapitsa)",
            env!("CARGO_PKG_VERSION")
        ),
    };
    menu.addItem(&make_header(mtm, &header_title));
    let word_stats_item = make_header(mtm, &telemetry::word_stats().menu_label());
    word_stats_item.setTag(TAG_WORD_STATS);
    menu.addItem(&word_stats_item);
    if let Some(summary) = telemetry::last_latency_summary() {
        menu.addItem(&make_header(mtm, &summary.menu_label()));
    }

    if snap.api_key_missing {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&make_item(
            mtm,
            "⚠ Set Gemini API Key…",
            "",
            TAG_API_KEY,
            t,
            true,
            false,
        ));
    }
    if let Some(step) = snap.local_setup_status.running_label() {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&make_header(
            mtm,
            &format!("⏳ Setting up Local Mode: {step}"),
        ));
        menu.addItem(&make_item(
            mtm,
            "Cancel Local Setup",
            "",
            TAG_CANCEL_LOCAL_SETUP,
            t,
            true,
            false,
        ));
    } else if let Some(err) = snap.local_setup_status.failed_label() {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&make_header(mtm, &format!("⚠ {err}")));
        menu.addItem(&make_item(
            mtm,
            "Retry Local Mode Setup",
            "",
            TAG_RETRY_LOCAL_SETUP,
            t,
            true,
            false,
        ));
    } else if let Some(local_warn) = &snap.local_warning {
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&make_header(mtm, &format!("⚠ {local_warn}")));
        menu.addItem(&make_item(
            mtm,
            "Set Up Local Mode Now",
            "",
            TAG_RETRY_LOCAL_SETUP,
            t,
            true,
            false,
        ));
    }
    if !snap.permissions_ok {
        menu.addItem(&make_item(
            mtm,
            "⚠ Permissions Required…",
            "",
            TAG_PERMISSIONS,
            t,
            true,
            false,
        ));
    }
    if snap.secure_input_warning {
        menu.addItem(&make_header(
            mtm,
            "⚠ Secure Input active (keyed shortcuts paused)",
        ));
    }

    menu.addItem(&NSMenuItem::separatorItem(mtm));

    if snap.icon_state != TrayIconState::Idle {
        menu.addItem(&make_item(
            mtm,
            "Cancel Dictation (Esc)",
            "",
            TAG_CANCEL,
            t,
            true,
            false,
        ));
        menu.addItem(&NSMenuItem::separatorItem(mtm));
    }

    menu.addItem(&make_item(
        mtm,
        "Copy Last Transcript",
        "",
        TAG_COPY_LAST,
        t,
        snap.has_last_transcript,
        false,
    ));

    menu.addItem(&NSMenuItem::separatorItem(mtm));

    // Engine selector submenu (Cloud vs Local)
    let engine_menu = NSMenu::new(mtm);
    engine_menu.setAutoenablesItems(false);
    engine_menu.addItem(&make_item(
        mtm,
        "Cloud — Gemini Transcribe Live 1",
        "",
        TAG_ENGINE_CLOUD,
        t,
        true,
        s.engine == DictationEngine::Cloud,
    ));
    engine_menu.addItem(&make_item(
        mtm,
        "Local — Cohere Metal + Kapitsa",
        "",
        TAG_ENGINE_LOCAL,
        t,
        true,
        s.engine == DictationEngine::Local,
    ));
    let engine_root = make_header(mtm, &format!("Engine ({})", s.engine.label()));
    engine_root.setEnabled(true);
    engine_root.setSubmenu(Some(&engine_menu));
    menu.addItem(&engine_root);

    // Mode-specific controls
    *inner.kapitsa_root.borrow_mut() = None;
    match s.engine {
        DictationEngine::Cloud => {
            let vocab_count = settings::normalize_custom_vocabulary(
                &s.custom_vocabulary,
                GEMINI_MAX_CUSTOM_VOCABULARY,
            )
            .len();
            let vocab_title = if vocab_count == 0 {
                "Custom Vocabulary…".to_string()
            } else {
                format!("Custom Vocabulary ({vocab_count})…")
            };
            menu.addItem(&make_item(
                mtm,
                &vocab_title,
                "",
                TAG_CUSTOM_VOCAB,
                t,
                true,
                false,
            ));
        }
        DictationEngine::Local => {
            menu.addItem(&make_item(
                mtm,
                "Post-Processing Prompt…",
                "",
                TAG_POST_PROCESS_PROMPT,
                t,
                true,
                false,
            ));

            *t.ivars().kapitsa_models.borrow_mut() = snap.kapitsa_models.clone();
            let active_model = s.effective_kapitsa_model();
            let kap_menu = build_kapitsa_submenu(mtm, t, &snap.kapitsa_models, active_model);
            let kap_root = make_header(mtm, &format!("Kapitsa Model ({active_model})"));
            kap_root.setEnabled(true);
            kap_root.setSubmenu(Some(&kap_menu));
            menu.addItem(&kap_root);
            *inner.kapitsa_root.borrow_mut() = Some(kap_root);
        }
    }

    // Microphone submenu (populated lazily in menuWillOpen: from the live device list).
    *t.ivars().selected_mic.borrow_mut() = s.microphone.clone();
    let mic_menu = build_mic_submenu(mtm, t, s.microphone.as_deref(), devices);
    let mic_root = make_header(
        mtm,
        &format!(
            "Microphone ({})",
            s.microphone.as_deref().unwrap_or("Default")
        ),
    );
    mic_root.setTag(TAG_MIC_SUBMENU);
    mic_root.setEnabled(true);
    mic_root.setSubmenu(Some(&mic_menu));
    menu.addItem(&mic_root);

    // Shortcut submenu
    let sc_menu = NSMenu::new(mtm);
    sc_menu.setAutoenablesItems(false);
    sc_menu.addItem(&make_item(
        mtm,
        "Record New Shortcut…",
        "",
        TAG_RECORD_SHORTCUT,
        t,
        true,
        false,
    ));
    sc_menu.addItem(&NSMenuItem::separatorItem(mtm));
    sc_menu.addItem(&make_header(mtm, "Presets"));
    sc_menu.addItem(&make_item(
        mtm,
        "Right ⌥ + Right ⌘ (Default)",
        "",
        TAG_PRESET_R_OPT_CMD,
        t,
        true,
        s.shortcut
            .eq_ignore_ascii_case("option_right+command_right"),
    ));
    sc_menu.addItem(&make_item(
        mtm,
        "⌥ + Space",
        "",
        TAG_PRESET_OPT_SPACE,
        t,
        true,
        s.shortcut.eq_ignore_ascii_case("option+space"),
    ));
    sc_menu.addItem(&make_item(
        mtm,
        "Right ⌥",
        "",
        TAG_PRESET_R_OPT,
        t,
        true,
        s.shortcut.eq_ignore_ascii_case("option_right"),
    ));
    sc_menu.addItem(&make_item(
        mtm,
        "Right ⌘",
        "",
        TAG_PRESET_R_CMD,
        t,
        true,
        s.shortcut.eq_ignore_ascii_case("command_right"),
    ));
    sc_menu.addItem(&NSMenuItem::separatorItem(mtm));
    sc_menu.addItem(&make_header(mtm, "Activation"));
    sc_menu.addItem(&make_item(
        mtm,
        ShortcutActivation::HoldOrToggle.label(),
        "",
        TAG_ACT_HOLD_OR_TOGGLE,
        t,
        true,
        s.shortcut_activation == ShortcutActivation::HoldOrToggle,
    ));
    sc_menu.addItem(&make_item(
        mtm,
        ShortcutActivation::PushToTalk.label(),
        "",
        TAG_ACT_PTT,
        t,
        true,
        s.shortcut_activation == ShortcutActivation::PushToTalk,
    ));
    sc_menu.addItem(&make_item(
        mtm,
        ShortcutActivation::Toggle.label(),
        "",
        TAG_ACT_TOGGLE,
        t,
        true,
        s.shortcut_activation == ShortcutActivation::Toggle,
    ));
    let sc_root = make_header(
        mtm,
        &format!(
            "Shortcut ({})",
            settings::format_shortcut_display(&s.shortcut)
        ),
    );
    sc_root.setEnabled(true);
    sc_root.setSubmenu(Some(&sc_menu));
    menu.addItem(&sc_root);

    // Overlay & Sound submenu
    let prefs_menu = NSMenu::new(mtm);
    prefs_menu.setAutoenablesItems(false);
    prefs_menu.addItem(&make_header(mtm, "Overlay Position"));
    prefs_menu.addItem(&make_item(
        mtm,
        "Bottom",
        "",
        TAG_POS_BOTTOM,
        t,
        true,
        s.overlay_position == OverlayPosition::Bottom,
    ));
    prefs_menu.addItem(&make_item(
        mtm,
        "Top",
        "",
        TAG_POS_TOP,
        t,
        true,
        s.overlay_position == OverlayPosition::Top,
    ));
    prefs_menu.addItem(&NSMenuItem::separatorItem(mtm));
    prefs_menu.addItem(&make_item(
        mtm,
        "Sound Chimes",
        "",
        TAG_TOGGLE_SOUND,
        t,
        true,
        s.sound_feedback,
    ));
    prefs_menu.addItem(&make_item(
        mtm,
        "Chime: Pop",
        "",
        TAG_THEME_POP,
        t,
        s.sound_feedback,
        s.sound_theme == SoundTheme::Pop,
    ));
    prefs_menu.addItem(&make_item(
        mtm,
        "Chime: Marimba",
        "",
        TAG_THEME_MARIMBA,
        t,
        s.sound_feedback,
        s.sound_theme == SoundTheme::Marimba,
    ));
    prefs_menu.addItem(&NSMenuItem::separatorItem(mtm));
    prefs_menu.addItem(&make_item(
        mtm,
        "Add Space After Transcription",
        "",
        TAG_TOGGLE_TRAILING_SPACE,
        t,
        true,
        s.append_trailing_space,
    ));
    prefs_menu.addItem(&make_item(
        mtm,
        "Launch at Login",
        "",
        TAG_TOGGLE_LOGIN,
        t,
        true,
        s.launch_at_login,
    ));
    let prefs_root = make_header(mtm, "Preferences");
    prefs_root.setEnabled(true);
    prefs_root.setSubmenu(Some(&prefs_menu));
    menu.addItem(&prefs_root);

    menu.addItem(&NSMenuItem::separatorItem(mtm));
    if s.engine == DictationEngine::Cloud {
        menu.addItem(&make_item(
            mtm,
            "Set Gemini API Key…",
            "",
            TAG_API_KEY,
            t,
            true,
            false,
        ));
    }
    menu.addItem(&make_item(
        mtm,
        "Permissions…",
        "",
        TAG_PERMISSIONS,
        t,
        true,
        false,
    ));
    menu.addItem(&make_item(
        mtm,
        "Open settings.json",
        "",
        TAG_OPEN_SETTINGS,
        t,
        true,
        false,
    ));
    menu.addItem(&make_item(
        mtm,
        "Open Logs Folder",
        "",
        TAG_OPEN_LOGS,
        t,
        true,
        false,
    ));

    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&make_item(mtm, "Quit Vibo", "q", TAG_QUIT, t, true, false));
}

/// Shows a native modal alert to enter/update the Gemini API key.
pub fn prompt_api_key_on_main(current_key: String, on_save: impl FnOnce(String) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("Gemini API Key"));
        alert.setInformativeText(&NSString::from_str(
            "Enter your Google Gemini API key for Gemini Transcribe Live 1.\nStored locally in ~/Library/Application Support/Vibo/settings.json.",
        ));
        alert.addButtonWithTitle(&NSString::from_str("Save & Test"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));

        let field = NSSecureTextField::initWithFrame(
            mtm.alloc(),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(320.0, 24.0)),
        );
        field.setStringValue(&NSString::from_str(&current_key));
        alert.setAccessoryView(Some(&field));
        alert.layout();
        let _ = alert.window().makeFirstResponder(Some(&field));

        let response = alert.runModal();
        if response == NSAlertFirstButtonReturn {
            let new_key = field.stringValue().to_string().trim().to_string();
            on_save(new_key);
        }
    });
}

fn make_scrollable_text_view(
    mtm: MainThreadMarker,
    size: NSSize,
    font_size: f64,
    initial_text: &str,
) -> (Retained<NSScrollView>, Retained<NSTextView>) {
    let scroll =
        NSScrollView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::new(0.0, 0.0), size));
    scroll.setBorderType(NSBorderType::BezelBorder);
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setDrawsBackground(true);

    let content_size = scroll.contentSize();
    let text_view = NSTextView::initWithFrame(
        mtm.alloc(),
        NSRect::new(NSPoint::new(0.0, 0.0), content_size),
    );
    text_view.setEditable(true);
    text_view.setSelectable(true);
    text_view.setRichText(false);
    text_view.setImportsGraphics(false);
    text_view.setAllowsUndo(true);
    text_view.setAutomaticQuoteSubstitutionEnabled(false);
    text_view.setAutomaticDashSubstitutionEnabled(false);
    text_view.setAutomaticTextReplacementEnabled(false);
    text_view.setAutomaticSpellingCorrectionEnabled(false);
    text_view.setContinuousSpellCheckingEnabled(false);
    text_view.setDrawsBackground(true);
    text_view.setFont(Some(&NSFont::systemFontOfSize(font_size)));
    text_view.setTextContainerInset(NSSize::new(6.0, 6.0));
    text_view.setMinSize(NSSize::new(0.0, content_size.height));
    text_view.setMaxSize(NSSize::new(f64::MAX, f64::MAX));
    text_view.setVerticallyResizable(true);
    text_view.setHorizontallyResizable(false);
    text_view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
    if let Some(container) = unsafe { text_view.textContainer() } {
        container.setContainerSize(NSSize::new(content_size.width, f64::MAX));
        container.setWidthTracksTextView(true);
    }
    text_view.setString(&NSString::from_str(initial_text));
    scroll.setDocumentView(Some(&text_view));
    (scroll, text_view)
}

/// Shows a native modal alert to edit custom vocabulary phrases (one per line or comma-separated).
pub fn prompt_custom_vocabulary_on_main(
    current_words: Vec<String>,
    on_save: impl FnOnce(Vec<String>) + Send + 'static,
) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let normalized =
            settings::normalize_custom_vocabulary(&current_words, GEMINI_MAX_CUSTOM_VOCABULARY);
        let initial_text = settings::format_custom_vocabulary_input(&normalized);

        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("Custom Vocabulary"));
        alert.setInformativeText(&NSString::from_str(&format!(
            "Add words, names, or phrases to bias Gemini Transcribe Live 1 recognition ({} / {} saved).\nEnter one per line or comma-separated. Press ⌘↵ to save.",
            normalized.len(),
            GEMINI_MAX_CUSTOM_VOCABULARY,
        )));
        let save_btn = alert.addButtonWithTitle(&NSString::from_str("Save"));
        let _cancel_btn = alert.addButtonWithTitle(&NSString::from_str("Cancel"));

        let (scroll, text_view) =
            make_scrollable_text_view(mtm, NSSize::new(380.0, 180.0), 13.0, &initial_text);
        alert.setAccessoryView(Some(&scroll));
        alert.layout();
        // Require ⌘↵ to submit so bare Return inserts a new line inside NSTextView.
        save_btn.setKeyEquivalent(&NSString::from_str("\r"));
        save_btn.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
        let _ = alert.window().makeFirstResponder(Some(&text_view));

        let response = alert.runModal();
        if response == NSAlertFirstButtonReturn {
            let raw = text_view.string().to_string();
            let parsed =
                settings::parse_custom_vocabulary_input(&raw, GEMINI_MAX_CUSTOM_VOCABULARY);
            on_save(parsed);
        }
    });
}

/// Shows a native modal alert to view or edit the Kapitsa post-processing system prompt.
pub fn prompt_post_process_prompt_on_main(
    current_prompt: String,
    on_save: impl FnOnce(String) + Send + 'static,
) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("Post-Processing Prompt"));
        alert.setInformativeText(&NSString::from_str(
            "System prompt sent verbatim to Kapitsa to polish Cohere transcripts.\nTranscripts are always wrapped in <transcript>…</transcript>. Press ⌘↵ to save.",
        ));
        let save_btn = alert.addButtonWithTitle(&NSString::from_str("Save"));
        let _reset_btn = alert.addButtonWithTitle(&NSString::from_str("Reset to Default"));
        let _cancel_btn = alert.addButtonWithTitle(&NSString::from_str("Cancel"));

        let (scroll, text_view) =
            make_scrollable_text_view(mtm, NSSize::new(460.0, 260.0), 12.5, &current_prompt);
        alert.setAccessoryView(Some(&scroll));
        alert.layout();
        save_btn.setKeyEquivalent(&NSString::from_str("\r"));
        save_btn.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
        let _ = alert.window().makeFirstResponder(Some(&text_view));

        let response = alert.runModal();
        if response == NSAlertFirstButtonReturn {
            let raw = text_view.string().to_string();
            on_save(raw);
        } else if response == NSAlertSecondButtonReturn {
            on_save(DEFAULT_POST_PROCESS_PROMPT.to_string());
        }
    });
}

/// Shows a native modal alert explaining Microphone & Accessibility permissions with one-click setup.
pub fn prompt_permissions_on_main(on_refresh: impl Fn() + Send + Sync + 'static) {
    let on_refresh = Arc::new(on_refresh);
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let snap = permissions::snapshot();
        let mic_status = if snap.microphone {
            "✓ Granted"
        } else {
            "✗ Missing"
        };
        let acc_status = if snap.accessibility {
            "✓ Granted"
        } else {
            "✗ Missing"
        };

        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("Vibo Permissions"));
        alert.setInformativeText(&NSString::from_str(&format!(
            "Microphone: {mic_status}\nAccessibility: {acc_status}\n\nMicrophone is needed to record speech; Accessibility is needed for global shortcuts and pasting at your cursor."
        )));
        alert.addButtonWithTitle(&NSString::from_str("Grant Missing Permissions"));
        alert.addButtonWithTitle(&NSString::from_str("Close"));

        let response = alert.runModal();
        if response == NSAlertFirstButtonReturn {
            if !snap.microphone {
                let cb = Arc::clone(&on_refresh);
                permissions::request_microphone(move |_| cb());
            }
            if !snap.accessibility {
                let _ = permissions::prompt_accessibility();
                permissions::open_accessibility_settings();
            }
            on_refresh();
        }
    });
}

/// Shows a native modal dialog that listens via `handy-keys::KeyboardListener` to capture a
/// new shortcut live (including side-specific modifier combos like Right ⌥ + Right ⌘).
pub fn prompt_record_shortcut_on_main(
    current: String,
    on_captured: impl FnOnce(Option<String>) + Send + 'static,
) {
    DispatchQueue::main().exec_async(move || {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        if !permissions::check_accessibility() {
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str("Accessibility Permission Required"));
            alert.setInformativeText(&NSString::from_str(
                "Grant Accessibility permission to Vibo before recording a custom global shortcut.",
            ));
            alert.addButtonWithTitle(&NSString::from_str("OK"));
            let _ = alert.runModal();
            on_captured(None);
            return;
        }

        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("Record New Shortcut"));
        alert.setInformativeText(&NSString::from_str(&format!(
            "Press and release your desired key or modifier combination (e.g. Right ⌥ + Right ⌘).\nCurrent: {}\nPress Esc to cancel.",
            settings::format_shortcut_display(&current)
        )));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));

        let preview_label = NSTextField::initWithFrame(
            mtm.alloc(),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(280.0, 28.0)),
        );
        preview_label.setBezeled(true);
        preview_label.setEditable(false);
        preview_label.setSelectable(false);
        preview_label.setAlignment(NSTextAlignment::Center);
        preview_label.setFont(Some(&NSFont::boldSystemFontOfSize(14.0)));
        preview_label.setStringValue(&NSString::from_str("Listening for keys…"));
        alert.setAccessoryView(Some(&preview_label));

        CAPTURE_PREVIEW.with(|slot| *slot.borrow_mut() = Some(preview_label));

        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (result_tx, result_rx) = mpsc::channel::<Option<String>>();
        let modal_active = Arc::new(AtomicBool::new(true));
        let modal_active_bg = Arc::clone(&modal_active);

        // Capture in background thread; update live preview and stop the modal on commit/cancel.
        std::thread::spawn(move || {
            let captured = match hotkeys::capture_shortcut_blocking(stop_rx, |preview| {
                let formatted = settings::format_shortcut_display(preview);
                DispatchQueue::main().exec_async(move || {
                    CAPTURE_PREVIEW.with(|slot| {
                        if let Some(label) = slot.borrow().as_ref() {
                            label.setStringValue(&NSString::from_str(&formatted));
                        }
                    });
                });
            }) {
                Ok(cap) => cap,
                Err(err) => {
                    tracing::warn!(error = %err, "Shortcut capture failed");
                    None
                }
            };
            let _ = result_tx.send(captured);
            DispatchQueue::main().exec_async(move || {
                if modal_active_bg.swap(false, Ordering::AcqRel)
                    && let Some(mtm) = MainThreadMarker::new()
                {
                    NSApplication::sharedApplication(mtm).abortModal();
                }
            });
        });

        let _ = alert.runModal();
        modal_active.store(false, Ordering::Release);
        CAPTURE_PREVIEW.with(|slot| *slot.borrow_mut() = None);
        let _ = stop_tx.send(());
        let captured = result_rx.try_recv().ok().flatten();
        on_captured(captured);
    });
}
