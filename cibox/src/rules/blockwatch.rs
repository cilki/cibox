use super::Rule;
use crate::detection::ProjectFacts;
use crate::ir::{Job, Shell, Stage, Step, DIFF_BASE};

/// Check every block, handing blockwatch the changes since the job's diff
/// base: without a diff it skips `affects`, the check that linked blocks
/// change together.
///
/// There is nothing to compare with when the platform names no base, or one
/// that isn't in the clone or shares no history with the commit (the first
/// push of a branch, a force push). `git merge-base` fails for all of those,
/// and the other checks run alone. The diff goes through a file so that a
/// failing `git diff` fails the step in any shell.
fn check_command() -> String {
    format!(
        "if base=\"$(git merge-base \"${{{DIFF_BASE}:-}}\" HEAD 2>/dev/null)\"; then \
         diff=\"$(mktemp)\"; \
         git diff --patch --unified=0 \"$base\" HEAD > \"$diff\"; \
         blockwatch --diff --verbosity summary < \"$diff\"; \
         else \
         echo \"No commit to compare with; affects rules are not checked\"; \
         blockwatch --verbosity summary; \
         fi"
    )
}

/// Check the project's linked blocks with blockwatch
pub struct Blockwatch;

impl Rule for Blockwatch {
    fn id(&self) -> &'static str {
        "blockwatch"
    }

    fn name(&self) -> &'static str {
        "blockwatch"
    }

    fn description(&self) -> &'static str {
        "Check that linked blocks of code and docs stay in sync with blockwatch"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        facts.uses_blockwatch
    }

    fn jobs(&self, _facts: &ProjectFacts) -> Vec<Job> {
        vec![Job::new(self.id(), self.name(), Stage::Lint)
            .source_only()
            .with_shell(Shell::new(&["blockwatch"]))
            .with_timeout(10)
            .with_diff_base()
            .with_steps(vec![
                // The base of a pull request can be any number of commits back
                Step::checkout_full_history(),
                Step::run("Run blockwatch", check_command()),
            ])]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Command, Output};
    use tempfile::tempdir;

    #[test]
    fn test_follows_detection() {
        assert!(!Blockwatch.detect(&ProjectFacts::default()));
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("blockwatch.toml"), "").unwrap();
        assert!(Blockwatch.detect(&crate::detection::gather_facts(dir.path())));
    }

    #[test]
    fn test_job_shape() {
        let jobs = Blockwatch.jobs(&ProjectFacts::default());
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "blockwatch");
        assert_eq!(jobs[0].stage, Stage::Lint);
        assert_eq!(jobs[0].shell, Some(Shell::new(&["blockwatch"])));
        assert!(jobs[0].diff_base);
        assert_eq!(jobs[0].steps[0], Step::checkout_full_history());
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn commit(repo: &Path, file: &str) -> String {
        fs::write(repo.join(file), "x\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-qm", file]);
        git(repo, &["rev-parse", "HEAD"])
    }

    /// Run the step with a `blockwatch` that prints its arguments and, given
    /// `--diff`, its input
    fn run(shell: &[&str], scratch: &Path, repo: &Path, base: Option<&str>, exit: u8) -> Output {
        let bin = scratch.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("blockwatch");
        fs::write(
            &stub,
            format!("#!/bin/sh\necho \"args: $*\"\n[ \"$1\" != --diff ] || cat\nexit {exit}\n"),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        let mut command = Command::new(shell[0]);
        command
            .args(&shell[1..])
            .args(["-c", check_command().as_str()])
            .env("PATH", format!("{}:{path}", bin.display()))
            .env_remove(DIFF_BASE)
            .current_dir(repo);
        if let Some(base) = base {
            command.env(DIFF_BASE, base);
        }
        command.output().unwrap()
    }

    const SHELLS: [&[&str]; 2] = [&["bash", "-eo", "pipefail"], &["sh", "-e"]];

    /// Only what the branch changed is in the diff, not what the target
    /// branch gained since
    #[test]
    fn test_step_diffs_against_the_base() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "old");
        git(&repo, &["checkout", "-qb", "feature"]);
        commit(&repo, "one");
        commit(&repo, "two");
        git(&repo, &["checkout", "-q", "main"]);
        commit(&repo, "theirs");
        git(&repo, &["checkout", "-q", "feature"]);

        for shell in SHELLS {
            let output = run(shell, dir.path(), &repo, Some("main"), 0);
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.starts_with("args: --diff"), "{stdout}");
            assert!(stdout.contains("+++ b/one") && stdout.contains("+++ b/two"), "{stdout}");
            assert!(!stdout.contains("theirs") && !stdout.contains("b/old"), "{stdout}");
        }
    }

    #[test]
    fn test_step_runs_without_a_diff_when_there_is_no_base() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "old");

        let zeros = "0".repeat(40);
        let gone = "ab".repeat(20);
        for base in [None, Some(""), Some(zeros.as_str()), Some(gone.as_str()), Some("origin/x")] {
            for shell in SHELLS {
                let output = run(shell, dir.path(), &repo, base, 0);
                assert!(output.status.success(), "{base:?}: {output:?}");
                let stdout = String::from_utf8(output.stdout).unwrap();
                assert!(stdout.contains("args: --verbosity"), "{base:?}: {stdout}");
            }
        }
    }

    #[test]
    fn test_step_fails_when_blockwatch_does() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "old");
        for base in [None, Some("main")] {
            for shell in SHELLS {
                let output = run(shell, dir.path(), &repo, base, 1);
                assert!(!output.status.success(), "{base:?}: {output:?}");
            }
        }
    }
}
