//! docker-release target platform handling.
//!
//! A platform is the string `docker buildx build --platform` takes,
//! `os/arch[/variant]` (e.g. "linux/arm64", "linux/arm/v7"). The list is
//! interpolated straight into that command in the generated pipeline, so
//! every entry the user wrote is checked here: [`is_valid_platform`] accepts
//! the grammar without a list of known architectures, leaving buildx to
//! reject one it doesn't support, so a new architecture needs no cibox
//! release. The OS is limited to what cibox has runners for: any Linux
//! architecture (built under QEMU when foreign), and `windows/amd64` (built
//! on a Windows runner, since Windows images can't be emulated).

/// What docker-release builds when `platforms` is omitted
pub const DEFAULT_PLATFORMS: [&str; 2] = ["linux/amd64", "linux/arm64"];

/// The one Windows platform, built on a `windows-latest` runner
pub const WINDOWS_AMD64: &str = "windows/amd64";

/// Longest segment accepted; real ones are a handful of characters
const MAX_SEGMENT_LEN: usize = 32;

/// [`DEFAULT_PLATFORMS`] as the owned list the rule takes
pub fn default_platforms() -> Vec<String> {
    DEFAULT_PLATFORMS.map(String::from).to_vec()
}

/// Whether `platform` is one docker-release can build: `linux/<arch>` or
/// `linux/<arch>/<variant>` of lowercase alphanumerics and `_`, or
/// [`WINDOWS_AMD64`].
pub fn is_valid_platform(platform: &str) -> bool {
    let segments: Vec<&str> = platform.split('/').collect();
    let well_formed = (2..=3).contains(&segments.len())
        && segments.iter().all(|s| {
            !s.is_empty()
                && s.len() <= MAX_SEGMENT_LEN
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        });
    well_formed && (segments[0] == "linux" || platform == WINDOWS_AMD64)
}

pub fn is_windows(platform: &str) -> bool {
    platform.starts_with("windows/")
}

/// Whether building `platform` on an amd64 runner needs QEMU. Only amd64
/// itself (with or without a microarchitecture variant) runs natively.
pub fn needs_emulation(platform: &str) -> bool {
    platform.split('/').nth(1) != Some("amd64")
}

/// The platform closest to what was typed — trimmed and lowercased — or
/// `None` when that still isn't one cibox can build
pub fn coerce_platform(raw: &str) -> Option<String> {
    let platform = raw.trim().to_ascii_lowercase();
    is_valid_platform(&platform).then_some(platform)
}

/// `platforms` without duplicates, in the order first written
pub fn normalize(platforms: &[String]) -> Vec<String> {
    let mut seen = Vec::with_capacity(platforms.len());
    for platform in platforms {
        if !seen.contains(platform) {
            seen.push(platform.clone());
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_buildx_platforms_are_accepted() {
        for platform in [
            "linux/amd64",
            "linux/amd64/v3",
            "linux/arm64",
            "linux/arm64/v8",
            "linux/arm/v7",
            "linux/arm/v6",
            "linux/386",
            "linux/ppc64le",
            "linux/s390x",
            "linux/riscv64",
            "linux/mips64le",
            "linux/loong64",
            "windows/amd64",
        ] {
            assert!(is_valid_platform(platform), "{platform}");
        }
    }

    #[test]
    fn test_malformed_or_unbuildable_platforms_are_rejected() {
        for platform in [
            "",
            "linux",
            "amd64",
            "linux/",
            "/amd64",
            "linux//amd64",
            "linux/arm/v7/extra",
            "Linux/AMD64",
            "linux/amd64,linux/arm64",
            "linux/amd64 --push",
            "linux/$(curl evil)",
            "windows/arm64",
            "windows/amd64/v2",
            "darwin/arm64",
            "LinuxAmd64",
        ] {
            assert!(!is_valid_platform(platform), "{platform:?}");
        }
    }

    #[test]
    fn test_emulation_is_needed_off_amd64() {
        assert!(!needs_emulation("linux/amd64"));
        assert!(!needs_emulation("linux/amd64/v2"));
        assert!(needs_emulation("linux/arm64"));
        assert!(needs_emulation("linux/arm/v7"));
        assert!(needs_emulation("linux/386"));
    }

    #[test]
    fn test_coerce_and_normalize() {
        assert_eq!(
            coerce_platform(" Linux/ARM64 ").as_deref(),
            Some("linux/arm64")
        );
        assert_eq!(coerce_platform("linux arm64"), None);
        let list = ["linux/arm64", "linux/amd64", "linux/arm64"].map(String::from);
        assert_eq!(normalize(&list), ["linux/arm64", "linux/amd64"]);
    }
}
