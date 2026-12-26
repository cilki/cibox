use super::Rule;
use crate::detection::ProjectFacts;
use crate::ir::{Job, Shell, Stage, Step};

/// Lint every tracked shell script: `.sh`/`.bash` files, and extensionless
/// files whose first line is a sh/bash/dash/ksh shebang (`bin/tool`, git
/// hooks). The scripts are found when the job runs rather than listed by
/// detection, so a script added since the last `cibox update` is linted too.
///
/// NUL-delimited end to end, like cmake-fmt: names with spaces or non-ASCII
/// characters reach shellcheck as the paths they are. The inner `sh -c`
/// rebuilds its own argument list from the files that pass, so nothing is
/// split or re-quoted on the way. Settings (disabled checks, the severity)
/// come from the project's `.shellcheckrc`, which shellcheck reads itself;
/// the `exclude` knob's checks are added with `--exclude`.
fn lint_command(exclude: &[String]) -> String {
    // The codes are validated (`SC` and four digits) before they get here,
    // so nothing in them needs quoting inside the single-quoted script
    let exclude = match exclude {
        [] => String::new(),
        codes => format!("--exclude={} ", codes.join(",")),
    };
    format!(
        "git ls-files -z | xargs -0 -r sh -c '\
for f; do shift; \
case \"${{f##*/}}\" in \
*.sh|*.bash) ;; \
*.*) continue ;; \
*) head -n 1 -- \"$f\" 2>/dev/null | grep -Eq \"^#!.*[/[:space:]](ba|da|k)?sh([[:space:]]|$)\" || continue ;; \
esac; \
set -- \"$@\" \"$f\"; \
done; \
[ \"$#\" -eq 0 ] || exec shellcheck {exclude}-- \"$@\"' sh"
    )
}

/// Lint the project's shell scripts with shellcheck
#[derive(Default)]
pub struct Shellcheck {
    /// Check codes to ignore, resolved by [`super::shellcheck_exclude`]:
    /// always valid codes by the time they reach this struct, since they are
    /// interpolated into the lint command
    pub exclude: Vec<String>,
}

impl Rule for Shellcheck {
    fn id(&self) -> &'static str {
        "shellcheck"
    }

    fn name(&self) -> &'static str {
        "ShellCheck"
    }

    fn description(&self) -> &'static str {
        "Lint shell scripts with shellcheck"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        facts.shell.is_some()
    }

    fn jobs(&self, _facts: &ProjectFacts) -> Vec<Job> {
        vec![Job::new(self.id(), self.name(), Stage::Lint)
            .source_only()
            .with_shell(Shell::new(&["shellcheck"]))
            .with_timeout(10)
            .with_steps(vec![
                Step::checkout(),
                Step::run("Run shellcheck", lint_command(&self.exclude)),
            ])]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;
    use tempfile::tempdir;

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn test_detected_from_a_script() {
        assert!(!Shellcheck::default().detect(&ProjectFacts::default()));
        let dir = tempdir().unwrap();
        write(dir.path(), "scripts/release.sh", "echo hi\n");
        assert!(Shellcheck::default().detect(&crate::detection::gather_facts(dir.path())));
    }

    #[test]
    fn test_job_shape() {
        let jobs = Shellcheck::default().jobs(&ProjectFacts::default());
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "shellcheck");
        assert_eq!(jobs[0].stage, Stage::Lint);
        assert_eq!(jobs[0].image.as_deref(), Some(crate::ir::CIBOX_IMAGE));
        // shellcheck comes from the job's dev shell, so nothing installs it
        assert_eq!(jobs[0].shell, Some(Shell::new(&["shellcheck"])));
        assert_eq!(
            jobs[0].steps,
            [
                Step::checkout(),
                Step::run("Run shellcheck", lint_command(&[]))
            ]
        );
    }

    /// Run the lint step in a repo of scripts and non-scripts, against a
    /// shellcheck stub that fails on any path that doesn't exist and prints
    /// the ones it was handed. Run under bash with pipefail, as the steps of
    /// a job with a dev shell are, and under plain `sh -e`, since the command
    /// sticks to POSIX shell.
    #[test]
    fn test_lint_step_hands_shellcheck_exactly_the_scripts() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        let bin = dir.path().join("bin");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("shellcheck");
        fs::write(
            &stub,
            "#!/bin/sh\nfor f; do case \"$f\" in -*) ;; *) [ -f \"$f\" ] || exit 1; echo \"$f\";; esac; done\n",
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let scripts = [
            ("install.sh", "echo hi\n"),
            ("scripts/my release.bash", "echo hi\n"),
            ("scripts/café.sh", "echo hi\n"),
            ("bin/tool", "#!/usr/bin/env bash\necho hi\n"),
            ("bin/crlf", "#!/bin/sh\r\necho hi\r\n"),
            ("hooks/pre-commit", "#!/bin/dash -e\necho hi\n"),
        ];
        let others = [
            ("bin/py", "#!/usr/bin/env python3\nprint()\n"),
            ("bin/z", "#!/usr/bin/env zsh\necho hi\n"),
            ("README", "Scripts start with #!/bin/sh\n"),
            ("bin/shell-tool", "#!/usr/bin/env node\n"),
            ("NOTES", "text\n#!/bin/sh\n"),
            ("tool.py", "#!/bin/sh\n"),
            (".envrc", "#!/bin/sh\n"),
            ("src/main.rs", "fn main() {}\n"),
        ];
        for (name, contents) in scripts.iter().chain(&others) {
            write(&repo, name, contents);
        }
        // Untracked scripts are not the project's
        write(&repo, "scratch.sh", "echo hi\n");

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        for (name, _) in scripts.iter().chain(&others) {
            git(&["add", "--", name]);
        }

        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut expected: Vec<String> = scripts.iter().map(|(n, _)| n.to_string()).collect();
        expected.sort();
        for shell in [&["bash", "-eo", "pipefail"][..], &["sh", "-e"][..]] {
            let output = Command::new(shell[0])
                .args(&shell[1..])
                .args(["-c", lint_command(&[]).as_str()])
                .env("PATH", &path)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{shell:?}: lint step failed: {output:?}"
            );
            let mut seen: Vec<String> = String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect();
            seen.sort();
            assert_eq!(seen, expected, "{shell:?}");
        }
    }

    /// A repository with no scripts left (the rule was force-enabled, or the
    /// last one was deleted) passes rather than running shellcheck on nothing
    #[test]
    fn test_lint_step_passes_without_scripts() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        write(&repo, "src/main.rs", "fn main() {}\n");
        write(&repo, "bin/py", "#!/usr/bin/env python3\n");
        git_add_all(&repo);
        // shellcheck being called at all fails the step
        let output = run_with_stub(dir.path(), &repo, "#!/bin/sh\nexit 1\n", &[]);
        assert!(output.status.success(), "{output:?}");
    }

    /// A script shellcheck finds fault with fails the job
    #[test]
    fn test_lint_step_fails_when_shellcheck_does() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        write(&repo, "run.sh", "echo $1\n");
        git_add_all(&repo);
        let output = run_with_stub(dir.path(), &repo, "#!/bin/sh\nexit 1\n", &[]);
        assert!(!output.status.success(), "{output:?}");
    }

    fn git_add_all(repo: &Path) {
        for args in [&["init", "-q"][..], &["add", "."][..]] {
            let status = Command::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        }
    }

    /// The `exclude` knob reaches shellcheck as one `--exclude` option ahead
    /// of the scripts, and an empty list adds no option at all
    #[test]
    fn test_lint_step_passes_excluded_checks() {
        // The stub prints every argument it gets, one per line
        let stub = "#!/bin/sh\nfor a; do echo \"$a\"; done\n";
        for (exclude, expected) in [
            (
                vec!["SC2086".to_string(), "SC1091".to_string()],
                vec!["--exclude=SC2086,SC1091", "--", "run.sh"],
            ),
            (Vec::new(), vec!["--", "run.sh"]),
        ] {
            let dir = tempdir().unwrap();
            let repo = dir.path().join("repo");
            write(&repo, "run.sh", "echo $1\n");
            git_add_all(&repo);
            let output = run_with_stub(dir.path(), &repo, stub, &exclude);
            assert!(output.status.success(), "{output:?}");
            let args = String::from_utf8(output.stdout).unwrap();
            assert_eq!(args.lines().collect::<Vec<_>>(), expected);
        }

        let jobs = Shellcheck {
            exclude: vec!["SC2086".to_string()],
        }
        .jobs(&ProjectFacts::default());
        assert_eq!(
            jobs[0].steps[1],
            Step::run("Run shellcheck", lint_command(&["SC2086".to_string()]))
        );
    }

    /// Run the lint step under `sh -e` in `repo` with a `shellcheck` stub
    /// (written to `scratch/bin`) first on the PATH
    fn run_with_stub(
        scratch: &Path,
        repo: &Path,
        stub: &str,
        exclude: &[String],
    ) -> std::process::Output {
        let bin = scratch.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let path = bin.join("shellcheck");
        fs::write(&path, stub).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Command::new("sh")
            .args(["-e", "-c", lint_command(exclude).as_str()])
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .current_dir(repo)
            .output()
            .unwrap()
    }
}
