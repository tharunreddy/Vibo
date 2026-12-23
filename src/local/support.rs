//! Decides whether this Mac can run Local Mode at all (chip, unified memory, macOS version).
//!
//! Hardware and OS facts are read once and cached, so [`unsupported_reason`] is cheap enough
//! to call on every tray refresh. Any fact that can't be read is treated as satisfied.

use crate::settings::Settings;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

const GIB: u64 = 1 << 30;
/// Below this, the default Splash model can't fit alongside macOS and other apps.
const MIN_LOCAL_RAM_BYTES: u64 = 32 * GIB;
const MIN_MACOS_VERSION_FOR_SPLASH: (u32, u32) = (26, 4);

/// Why Local Mode can't run on this Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalUnsupported {
    NotAppleSilicon,
    ChipTooOld,
    NotEnoughRam,
    MacosTooOld,
}

impl LocalUnsupported {
    /// Short requirement phrase, e.g. `"needs 32 GB+ RAM"`.
    pub fn requirement(self) -> String {
        match self {
            Self::NotAppleSilicon => "needs Apple Silicon".to_string(),
            Self::ChipTooOld => "needs M3 or newer".to_string(),
            Self::NotEnoughRam => format!("needs {} GB+ RAM", MIN_LOCAL_RAM_BYTES / GIB),
            Self::MacosTooOld => format!(
                "needs macOS {}.{}+",
                MIN_MACOS_VERSION_FOR_SPLASH.0, MIN_MACOS_VERSION_FOR_SPLASH.1
            ),
        }
    }

    /// Full sentence for the menu warning line and logs.
    pub fn message(self) -> String {
        format!("Local Mode not supported ({})", self.requirement())
    }

    /// Shorter wording that fits the fixed-width overlay pill without being clipped.
    pub fn notice(self) -> String {
        format!("Local Mode {}", self.requirement())
    }
}

#[derive(Debug, Clone)]
struct SystemFacts {
    apple_silicon: bool,
    cpu_brand: Option<String>,
    macos: Option<(u32, u32)>,
    ram_bytes: Option<u64>,
}

impl SystemFacts {
    fn cached() -> &'static Self {
        static FACTS: OnceLock<SystemFacts> = OnceLock::new();
        FACTS.get_or_init(|| {
            let facts = Self {
                apple_silicon: cfg!(target_arch = "aarch64"),
                cpu_brand: cpu_brand_string(),
                macos: macos_version(),
                ram_bytes: total_ram_bytes(),
            };
            tracing::info!(?facts, "Detected Local Mode system facts");
            facts
        })
    }
}

/// Returns why Local Mode can't run on this Mac, or `None` when it is supported.
pub fn unsupported_reason(settings: &Settings) -> Option<LocalUnsupported> {
    evaluate(SystemFacts::cached(), settings.uses_managed_splash())
}

/// Reports the first unmet requirement, listing macOS last because it's the only one the user
/// can fix. The RAM minimum covers the LLM that Vibo runs itself, so it doesn't apply when a
/// custom Splash URL is configured (that server may be on another machine).
fn evaluate(facts: &SystemFacts, uses_managed_splash: bool) -> Option<LocalUnsupported> {
    if !facts.apple_silicon {
        return Some(LocalUnsupported::NotAppleSilicon);
    }
    if facts
        .cpu_brand
        .as_deref()
        .is_some_and(|brand| !is_supported_apple_silicon_brand(brand))
    {
        return Some(LocalUnsupported::ChipTooOld);
    }
    if uses_managed_splash && facts.ram_bytes.is_some_and(|b| b < MIN_LOCAL_RAM_BYTES) {
        return Some(LocalUnsupported::NotEnoughRam);
    }
    if facts
        .macos
        .is_some_and(|version| version < MIN_MACOS_VERSION_FOR_SPLASH)
    {
        return Some(LocalUnsupported::MacosTooOld);
    }
    None
}

fn total_ram_bytes() -> Option<u64> {
    // Debug builds only: lets the unsupported UI be exercised on a Mac with plenty of RAM.
    #[cfg(debug_assertions)]
    if let Some(gb) = std::env::var("VIBO_FAKE_RAM_GB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Some(gb * GIB);
    }

    let mut bytes: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `hw.memsize` is a 64-bit value; `bytes` and `len` describe a valid u64 buffer.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && bytes > 0).then_some(bytes)
}

fn macos_version() -> Option<(u32, u32)> {
    let output = Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_macos_version(&String::from_utf8_lossy(&output.stdout))
}

fn parse_macos_version(raw: &str) -> Option<(u32, u32)> {
    let mut parts = raw.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor))
}

fn cpu_brand_string() -> Option<String> {
    let output = Command::new("/usr/sbin/sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let brand = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!brand.is_empty()).then_some(brand)
}

/// Rejects Apple M1 and M2 chips (Splash requires M3+); allows M3+ and unknown future chips.
fn is_supported_apple_silicon_brand(brand: &str) -> bool {
    let trimmed = brand.trim();
    if let Some(rest) = trimmed.strip_prefix("Apple M")
        && let Some(digit) = rest.chars().next()
        && let Some(generation) = digit.to_digit(10)
    {
        return generation >= 3 || rest.chars().nth(1).is_some_and(|c| c.is_ascii_digit());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(brand: &str, ram_gb: u64, macos: (u32, u32)) -> SystemFacts {
        SystemFacts {
            apple_silicon: true,
            cpu_brand: Some(brand.to_string()),
            macos: Some(macos),
            ram_bytes: Some(ram_gb * GIB),
        }
    }

    #[test]
    fn requires_at_least_32_gb_of_ram() {
        for gb in [8, 16, 18, 24] {
            assert_eq!(
                evaluate(&facts("Apple M4", gb, (26, 4)), true),
                Some(LocalUnsupported::NotEnoughRam),
                "{gb} GB should be blocked"
            );
        }
        for gb in [32, 36, 48, 64] {
            assert_eq!(
                evaluate(&facts("Apple M4", gb, (26, 4)), true),
                None,
                "{gb} GB should be allowed"
            );
        }
    }

    #[test]
    fn requires_supported_chip_and_macos() {
        assert_eq!(
            evaluate(&facts("Apple M2 Max", 64, (26, 4)), true),
            Some(LocalUnsupported::ChipTooOld)
        );
        assert_eq!(
            evaluate(&facts("Apple M3 Max", 64, (26, 3)), true),
            Some(LocalUnsupported::MacosTooOld)
        );
        let intel = SystemFacts {
            apple_silicon: false,
            ..facts("Intel(R) Core(TM) i9", 64, (26, 4))
        };
        assert_eq!(
            evaluate(&intel, true),
            Some(LocalUnsupported::NotAppleSilicon)
        );
    }

    #[test]
    fn custom_splash_url_skips_only_the_ram_check() {
        assert_eq!(evaluate(&facts("Apple M4", 16, (26, 4)), false), None);
        assert_eq!(
            evaluate(&facts("Apple M1", 16, (26, 4)), false),
            Some(LocalUnsupported::ChipTooOld)
        );
    }

    #[test]
    fn reports_hardware_limits_before_macos_version() {
        assert_eq!(
            evaluate(&facts("Apple M1", 8, (15, 0)), true),
            Some(LocalUnsupported::ChipTooOld)
        );
        assert_eq!(
            evaluate(&facts("Apple M3", 16, (15, 0)), true),
            Some(LocalUnsupported::NotEnoughRam)
        );
    }

    #[test]
    fn unknown_facts_do_not_block_local_mode() {
        let unknown = SystemFacts {
            apple_silicon: true,
            cpu_brand: None,
            macos: None,
            ram_bytes: None,
        };
        assert_eq!(evaluate(&unknown, true), None);
    }

    #[test]
    fn reads_installed_ram_and_formats_messages() {
        assert!(total_ram_bytes().is_some_and(|b| b >= GIB));
        assert_eq!(
            LocalUnsupported::NotEnoughRam.message(),
            "Local Mode not supported (needs 32 GB+ RAM)"
        );
        assert_eq!(
            LocalUnsupported::NotEnoughRam.notice(),
            "Local Mode needs 32 GB+ RAM"
        );
        assert_eq!(
            LocalUnsupported::MacosTooOld.requirement(),
            "needs macOS 26.4+"
        );
    }

    #[test]
    fn parses_macos_versions_and_apple_silicon_chip_generations() {
        assert_eq!(parse_macos_version("26.0\n"), Some((26, 0)));
        assert_eq!(parse_macos_version("26.4"), Some((26, 4)));
        assert_eq!(parse_macos_version("27.2.1"), Some((27, 2)));
        assert_eq!(parse_macos_version("15"), Some((15, 0)));
        assert_eq!(parse_macos_version(""), None);

        assert!((26, 4) >= MIN_MACOS_VERSION_FOR_SPLASH);
        assert!((26, 3) < MIN_MACOS_VERSION_FOR_SPLASH);

        assert!(!is_supported_apple_silicon_brand("Apple M1"));
        assert!(!is_supported_apple_silicon_brand("Apple M1 Max"));
        assert!(!is_supported_apple_silicon_brand("Apple M2 Pro"));
        assert!(is_supported_apple_silicon_brand("Apple M3"));
        assert!(is_supported_apple_silicon_brand("Apple M3 Max"));
        assert!(is_supported_apple_silicon_brand("Apple M5 Pro"));
        assert!(is_supported_apple_silicon_brand("Apple M10"));
        assert!(is_supported_apple_silicon_brand("Unknown Apple Silicon"));
    }
}
