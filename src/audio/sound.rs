//! Native macOS feedback chimes via `NSSound` (zero external audio playback crates).

use crate::settings::SoundTheme;
use dispatch2::DispatchQueue;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_app_kit::NSSound;
use objc2_foundation::{NSBundle, NSString};
use std::cell::RefCell;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChimeKind {
    Start,
    Stop,
}

fn cache_slot(theme: SoundTheme, kind: ChimeKind) -> usize {
    match (theme, kind) {
        (SoundTheme::Pop, ChimeKind::Start) => 0,
        (SoundTheme::Pop, ChimeKind::Stop) => 1,
        (SoundTheme::Marimba, ChimeKind::Start) => 2,
        (SoundTheme::Marimba, ChimeKind::Stop) => 3,
    }
}

thread_local! {
    static CACHED_SOUNDS: RefCell<[Option<Retained<NSSound>>; 4]> =
        const { RefCell::new([None, None, None, None]) };
}

fn resolve_sound_path(theme: SoundTheme, kind: ChimeKind) -> Option<PathBuf> {
    let filename = match kind {
        ChimeKind::Start => theme.start_filename(),
        ChimeKind::Stop => theme.stop_filename(),
    };

    // 1. Installed app bundle: Vibo.app/Contents/Resources/<filename>
    if let Some(res_path) = NSBundle::mainBundle().resourcePath() {
        let candidate = PathBuf::from(res_path.to_string()).join(filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // 2. Local development fallback: ./resources/<filename> (debug builds only, so release
    //    binaries never embed the builder's local filesystem path).
    #[cfg(debug_assertions)]
    {
        let dev_candidate = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join(filename);
        if dev_candidate.is_file() {
            return Some(dev_candidate);
        }
    }

    None
}

/// Plays a start or stop chime asynchronously on the macOS main queue via `NSSound`.
pub fn play_chime(enabled: bool, theme: SoundTheme, volume: f32, kind: ChimeKind) {
    if !enabled {
        return;
    }
    let Some(path) = resolve_sound_path(theme, kind) else {
        tracing::debug!("Chime WAV not found for {:?}/{:?}", theme, kind);
        return;
    };
    let path_str = path.to_string_lossy().into_owned();
    let clamped_vol = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.7
    };
    let idx = cache_slot(theme, kind);

    DispatchQueue::main().exec_async(move || {
        CACHED_SOUNDS.with(|cache| {
            let mut slots = cache.borrow_mut();
            if slots[idx].is_none() {
                let ns_path = NSString::from_str(&path_str);
                slots[idx] =
                    NSSound::initWithContentsOfFile_byReference(NSSound::alloc(), &ns_path, true);
            }
            if let Some(sound) = slots[idx].as_ref() {
                let _ = sound.stop();
                sound.setCurrentTime(0.0);
                sound.setVolume(clamped_vol);
                let _ = sound.play();
            }
        });
    });
}
