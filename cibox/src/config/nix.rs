//! The `nix` section of cibox.ron and the `versions` knobs, as far as they
//! end up in a job's dev shell.
//!
//! A job's shell is a nix expression handed to the cibox image in the
//! `CIBOX_SHELL` variable. Package names and toolchain versions become
//! identifiers inside that expression, so both are checked here before they
//! get there. Only the shape is checked: whether nixpkgs has the package, or
//! still carries that version of a toolchain, is settled when the job builds
//! its shell, against the nixpkgs baked into the image.

/// Whether `name` is a nixpkgs attribute as `nix.packages` takes it: dotted
/// identifiers of alphanumerics, `_` and `-`, each starting with a letter or
/// `_`, e.g. "openssl" or "python313Packages.numpy"
pub fn is_valid_package(name: &str) -> bool {
    !name.is_empty()
        && name.split('.').all(|part| {
            part.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

/// Whether `shell` can be handed to every platform as a job's base shell.
/// It is passed along as data, never run through a shell, so anything nix
/// accepts is fine, with one exception: GitHub and Gitea evaluate `${{ }}`
/// wherever it appears in a workflow, and have no way to write it literally.
pub fn is_valid_shell(shell: &str) -> bool {
    !shell.trim().is_empty() && !shell.contains("${{")
}

/// The nixpkgs attribute of Go `version`: "1.26" is `go_1_26`
pub fn go_package(version: &str) -> Option<String> {
    let minor = version.strip_prefix("1.")?;
    is_number(minor).then(|| format!("go_1_{minor}"))
}

/// The nixpkgs attribute of Python `version`: "3.13" is `python313`
pub fn python_package(version: &str) -> Option<String> {
    let minor = version.strip_prefix("3.")?;
    is_number(minor).then(|| format!("python3{minor}"))
}

/// The nixpkgs attribute of Node.js `version`: "22" is `nodejs_22`
pub fn node_package(version: &str) -> Option<String> {
    is_number(version).then(|| format!("nodejs_{version}"))
}

/// Whether `version` is a toolchain rustup installs by that name: a channel,
/// or a release as "x.y" or "x.y.z"
pub fn is_valid_rust_toolchain(version: &str) -> bool {
    matches!(version, "stable" | "beta" | "nightly") || {
        let parts: Vec<&str> = version.split('.').collect();
        matches!(parts.len(), 2 | 3) && parts.iter().all(|part| is_number(part))
    }
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.len() <= 4 && text.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_packages() {
        for name in ["openssl", "pkg-config", "python313Packages.numpy", "_7zz", "go_1_26"] {
            assert!(is_valid_package(name), "{name}");
        }
        for name in [
            "",
            "openssl zlib",
            "openssl;",
            ".openssl",
            "openssl.",
            "a..b",
            "-x",
            "7zz",
            "(import ./evil.nix)",
            "a\"b",
        ] {
            assert!(!is_valid_package(name), "{name:?}");
        }
    }

    #[test]
    fn test_valid_shells() {
        assert!(is_valid_shell("import ./shell.nix { }"));
        assert!(is_valid_shell("mkShell { shellHook = \"echo ${toString 1}\"; }"));
        assert!(!is_valid_shell(""));
        assert!(!is_valid_shell("  \n"));
        // A workflow expression would be evaluated by the runner
        assert!(!is_valid_shell("mkShell { X = \"${{ secrets.TOKEN }}\"; }"));
    }

    #[test]
    fn test_versions_map_to_nixpkgs_attributes() {
        assert_eq!(go_package("1.26").as_deref(), Some("go_1_26"));
        assert_eq!(python_package("3.13").as_deref(), Some("python313"));
        assert_eq!(node_package("22").as_deref(), Some("nodejs_22"));
        // Anything else would become part of a nix identifier as written
        for version in ["", "1", "1.26.1", "2.0", "1.x", "1.26-alpine", "1.26 ]; x = [", "1.99999"] {
            assert_eq!(go_package(version), None, "{version:?}");
        }
        for version in ["3", "3.13.2", "3.13-slim", "2.7", "313"] {
            assert_eq!(python_package(version), None, "{version:?}");
        }
        for version in ["22.1", "lts", "lts-alpine", "v22", "-22"] {
            assert_eq!(node_package(version), None, "{version:?}");
        }
    }

    #[test]
    fn test_rust_toolchains() {
        for version in ["stable", "beta", "nightly", "1.85", "1.85.1"] {
            assert!(is_valid_rust_toolchain(version), "{version}");
        }
        for version in ["", "1", "1.85-alpine", "nightly-2026-01-01", "stable; rm -rf /", "1.85.1.2"] {
            assert!(!is_valid_rust_toolchain(version), "{version:?}");
        }
    }
}
