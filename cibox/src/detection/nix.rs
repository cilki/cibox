use std::fs;
use std::path::Path;

/// Where a project defines its own dev shell
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevShell {
    /// A shell.nix at the root
    ShellNix,
    /// The `devShells` output of a flake.nix at the root
    Flake,
}

impl DevShell {
    pub fn file(self) -> &'static str {
        match self {
            DevShell::ShellNix => "shell.nix",
            DevShell::Flake => "flake.nix",
        }
    }

    /// The shell as a nix expression, evaluated by `cibox-env` at the root of
    /// the checkout with nixpkgs in scope
    pub fn expr(self) -> &'static str {
        match self {
            // The file holds either a shell or a function returning one, and
            // `nix-shell` takes both. One that wraps a flake with flake-compat
            // holds the flake's outputs instead, with its shell as `default`.
            DevShell::ShellNix => {
                "let shell = lib.toFunction (import ./shell.nix) { }; in shell.default or shell"
            }
            // A flake may define shells without making one the default, and
            // detection doesn't evaluate it to find out
            DevShell::Flake => {
                "(builtins.getFlake (toString ./.))\
                 .devShells.${stdenv.hostPlatform.system}.default or (mkShell { })"
            }
        }
    }
}

/// The dev shell of the project. shell.nix wins over a flake: next to one, it
/// is usually a wrapper that evaluates to the flake's shell.
pub(super) fn dev_shell(path: &Path) -> Option<DevShell> {
    if path.join("shell.nix").is_file() {
        return Some(DevShell::ShellNix);
    }
    fs::read_to_string(path.join("flake.nix"))
        .is_ok_and(|flake| {
            flake
                .lines()
                .any(|line| line.split('#').next().unwrap_or(line).contains("devShells"))
        })
        .then_some(DevShell::Flake)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_only_a_flake_with_a_dev_shell_counts() {
        for (flake, expected) in [
            ("{ outputs = _: { devShells.x86_64-linux.default = 1; }; }", Some(DevShell::Flake)),
            ("{ outputs = _: { packages = { }; }; }", None),
            ("{ outputs = _: {\n  # devShells = { };\n}; }", None),
        ] {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("flake.nix"), flake).unwrap();
            assert_eq!(dev_shell(dir.path()), expected, "{flake}");
        }
    }

    #[test]
    fn test_shell_nix_wins_over_a_flake() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("flake.nix"), "{ outputs = _: { devShells = { }; }; }").unwrap();
        fs::write(dir.path().join("shell.nix"), "{ }").unwrap();
        assert_eq!(dev_shell(dir.path()), Some(DevShell::ShellNix));
    }
}
