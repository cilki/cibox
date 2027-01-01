use super::search::{find_file, Dir};
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// How much of an extensionless file is read to find its shebang
const SHEBANG_BYTES: usize = 128;

/// Facts about the shell scripts in the repository
#[derive(Debug, Clone, Default)]
pub struct ShellFacts {
    /// The first script the walk came across, relative to the project root
    pub first_script: String,
}

/// Whether the repository has a shell script within reach: a `.sh` or
/// `.bash` file, or an extensionless file with a sh/bash/dash/ksh shebang —
/// the same files the shellcheck job lints.
pub(super) fn gather(dirs: &[Dir]) -> Option<ShellFacts> {
    find_file(dirs, is_script).map(|first_script| ShellFacts { first_script })
}

/// Whether the file `name` at `path` is a shell script shellcheck can lint
fn is_script(path: &Path, name: &str) -> bool {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => matches!(ext, "sh" | "bash") && path.is_file(),
        // A dotfile (`.envrc`) counts as having an extension, as it does for
        // the job's `case`, which skips any name with a dot in it
        Some(_) => false,
        None => has_shell_shebang(path),
    }
}

/// Whether the file starts with a shebang naming sh, bash, dash or ksh
fn has_shell_shebang(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut head = Vec::with_capacity(SHEBANG_BYTES);
    if file
        .take(SHEBANG_BYTES as u64)
        .read_to_end(&mut head)
        .is_err()
    {
        return false;
    }
    let line = head.split(|&b| b == b'\n').next().unwrap_or_default();
    let Ok(line) = std::str::from_utf8(line) else {
        return false;
    };
    is_shell_shebang(line)
}

/// The Rust side of the job's `grep -E '^#!.*[/ ](ba|da|k)?sh([[:space:]]|$)'`
fn is_shell_shebang(line: &str) -> bool {
    let Some(command) = line.strip_prefix("#!") else {
        return false;
    };
    command
        .split(|c: char| c == '/' || c.is_whitespace())
        .any(|word| matches!(word, "sh" | "bash" | "dash" | "ksh"))
}

#[cfg(test)]
mod tests {
    use super::super::search::directories;
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn gather(root: &Path) -> Option<ShellFacts> {
        super::gather(&directories(root))
    }

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn test_empty_project_has_no_scripts() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_script_by_extension() {
        for name in ["scripts/release.sh", "install.bash"] {
            let dir = tempdir().unwrap();
            write(dir.path(), name, "echo hi\n");
            assert_eq!(gather(dir.path()).unwrap().first_script, name);
        }
    }

    #[test]
    fn test_extensionless_script_by_shebang() {
        for shebang in [
            "#!/bin/sh",
            "#!/usr/bin/env bash",
            "#!/bin/bash -eu",
            "#!/usr/bin/env -S dash -e",
            "#!/bin/ksh",
        ] {
            let dir = tempdir().unwrap();
            write(dir.path(), "bin/tool", &format!("{shebang}\necho hi\n"));
            assert!(gather(dir.path()).is_some(), "{shebang}");
        }
    }

    #[test]
    fn test_other_interpreters_are_not_scripts() {
        for shebang in [
            "#!/usr/bin/env python3",
            "#!/usr/bin/env zsh",
            "#!/usr/bin/fish",
        ] {
            let dir = tempdir().unwrap();
            write(dir.path(), "bin/tool", &format!("{shebang}\n"));
            assert!(gather(dir.path()).is_none(), "{shebang}");
        }
    }

    /// The shebang only counts on the first line, and only for a file with
    /// no extension, matching what the job hands shellcheck
    #[test]
    fn test_shebang_elsewhere_does_not_count() {
        let dir = tempdir().unwrap();
        write(dir.path(), "notes", "some text\n#!/bin/sh\n");
        write(dir.path(), "tool.py", "#!/bin/sh\n");
        write(dir.path(), ".envrc", "#!/bin/sh\n");
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_dependency_and_build_trees_are_not_searched() {
        for skipped in ["node_modules", "target", "vendor", ".git", ".venv", "build"] {
            let dir = tempdir().unwrap();
            write(dir.path(), &format!("{skipped}/x/run.sh"), "echo hi\n");
            assert!(
                gather(dir.path()).is_none(),
                "a script under {skipped} counted"
            );
        }
    }

    #[test]
    fn test_ci_script_directories_are_searched() {
        let dir = tempdir().unwrap();
        write(dir.path(), ".github/scripts/check.sh", "echo hi\n");
        assert!(gather(dir.path()).is_some());
    }

    #[test]
    fn test_script_past_the_depth_limit_is_not_found() {
        let dir = tempdir().unwrap();
        write(dir.path(), "a/b/c/d/e/run.sh", "echo hi\n");
        assert!(gather(dir.path()).is_none());
        write(dir.path(), "a/b/c/d/run.sh", "echo hi\n");
        assert_eq!(gather(dir.path()).unwrap().first_script, "a/b/c/d/run.sh");
    }

    #[test]
    fn test_a_directory_named_like_a_script_is_not_one() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("deploy.sh")).unwrap();
        assert!(gather(dir.path()).is_none());
    }
}
