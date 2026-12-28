//! Android knob validation.
//!
//! The android-build rule interpolates these values straight into shell
//! commands in the generated pipeline: the project directory lands in
//! `cd ./<dir> && ./gradlew ...`, apt package names in `apt-get install -y
//! ... <packages>`, and the toolchain in the image reference of the job. The
//! values come from `cibox.ron` or from directory names found on disk —
//! neither is guaranteed to be shell-safe.
//!
//! So everything is checked before it can reach a command:
//! [`is_valid_project_dir`] and [`is_valid_apt_package`] guard values the
//! user wrote (a malformed one is a config error, reported by
//! `parse_config`), and [`is_safe_path_component`] guards the directory
//! names cibox discovered itself during detection. Unlike package or image
//! names there is no sensible coercion for a path — a rewritten path would
//! not exist on disk — so an invalid discovered path means the fact is
//! simply absent.

/// Whether a single path component is safe to interpolate into a shell
/// command: ASCII alphanumerics plus `._+-`, not starting with `-` or `.`
/// (no hidden directories, nothing that parses as a flag).
pub fn is_safe_path_component(name: &str) -> bool {
    matches_whole!("[[:alnum:]][[:alnum:]._+-]*", name)
}

/// Whether `path` is a valid relative project directory: `.` for the root,
/// or `/`-separated safe components. Absolute paths and `..` are rejected by
/// the component rule (a component may not start with `.`).
pub fn is_valid_project_dir(path: &str) -> bool {
    path == "." || path.split('/').all(is_safe_path_component)
}

/// Whether `name` is a valid Debian package name: lowercase alphanumerics
/// plus `+.-`, at least two characters, starting with an alphanumeric —
/// Debian policy §5.6.1.
pub fn is_valid_apt_package(name: &str) -> bool {
    matches_whole!("[a-z0-9][a-z0-9+.-]+", name)
}

/// The toolchain the cargo-ndk pre-build runs on unless the knob names
/// another. An override saying so is no override, so the editor collapses it
/// back to "unset".
pub const DEFAULT_TOOLCHAIN: &str = "stable";

/// Whether `version` is a bare `major[.minor[.patch]]` rust version: the only
/// shape cargo accepts for `rust-version`, and the one that maps onto an
/// official `rust:<version>` image tag. Digits and dots only, so a value
/// from a manifest or cibox.ron can be put in a shell command or an image
/// reference as it is.
pub fn is_toolchain_version(version: &str) -> bool {
    matches_whole!(r"[0-9]+(\.[0-9]+){0,2}", version)
}

/// Whether `version` is a valid rust toolchain selector for the cargo-ndk
/// pre-build: "stable", "nightly", or a bare version — the shapes that map
/// onto an official docker image tag.
pub fn is_valid_toolchain(version: &str) -> bool {
    matches!(version, DEFAULT_TOOLCHAIN | "nightly") || is_toolchain_version(version)
}
