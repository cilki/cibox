use super::{python, rust, GoBuild, Rule, RustBuild, ZigBuild};
use crate::detection::{Installer, ProjectFacts};
use crate::ir::{Job, Shell, Stage, Step};

/// Finds the `Output` lines of the project's tapes. A tape without one
/// records nothing: it only holds settings for others to `Source`.
const OUTPUT_LINE: &str = "^[[:space:]]*Output[[:space:]]";

/// The build rules whose executables a tape may run, and where their job
/// leaves them
const BUILDS: [(&dyn Rule, &str); 3] = [
    (&RustBuild, "artifacts"),
    (&GoBuild, "bin"),
    (&ZigBuild, "zig-out/bin"),
];

/// Whether installing the project puts its commands on PATH
fn is_python_package(facts: &ProjectFacts) -> bool {
    facts.python.as_ref().is_some_and(|py| py.installable)
}

/// Record every tape, from the root of the repository, with `bin_dirs` in
/// front of PATH. One failing tape fails the step.
fn record_command(bin_dirs: &[&str]) -> String {
    let path = match bin_dirs {
        [] => String::new(),
        dirs => {
            let dirs: String = dirs.iter().map(|dir| format!("$PWD/{dir}:")).collect();
            format!("PATH=\"{dirs}$PATH\" ")
        }
    };
    format!(
        "{{ git grep -lzE '{OUTPUT_LINE}' -- '*.tape' || :; }} | {path}xargs -0 -r -n 1 vhs"
    )
}

/// Commit the recordings the tapes name to the default branch.
///
/// The job has the tag checked out, and the default branch may have moved on
/// since. So the commit is put together in the index, from the tip of the
/// branch plus the recordings in the work tree: nothing is merged, and a push
/// that loses a race against another one starts over from the new tip.
///
/// A tag that isn't part of the default branch (a fix for an older release)
/// leaves the recordings there alone, since they show something newer. A
/// recording the project ignores is not committed either.
fn commit_command() -> String {
    format!(
        "mapfile -t outputs < <(git grep -hE '{OUTPUT_LINE}' -- '*.tape' \
         | sed -nE \"s/^[[:space:]]*Output[[:space:]]+[\\\"'\\`]?([^\\\"'\\`/][^\\\"'\\`]*\\.(gif|webm|mp4))[\\\"'\\`]?([[:space:]].*)?$/\\1/p\" \
         | sort -u); \
         demos=(); \
         for output in \"${{outputs[@]}}\"; do git check-ignore -q -- \"$output\" || demos+=(\"$output\"); done; \
         branch=\"$(git ls-remote --symref origin HEAD | sed -nE 's|^ref: refs/heads/(.*)[[:space:]]HEAD$|\\1|p')\"; \
         for attempt in 1 2 3; do \
         if [ \"${{#demos[@]}}\" -eq 0 ]; then echo \"No recordings to commit\"; break; fi; \
         git fetch origin \"refs/heads/$branch\"; \
         if ! git merge-base --is-ancestor HEAD FETCH_HEAD; then echo \"This tag is not part of $branch, whose recordings stay as they are\"; break; fi; \
         git read-tree FETCH_HEAD; \
         git add -- \"${{demos[@]}}\"; \
         if git diff --cached --quiet FETCH_HEAD; then echo \"The recordings are up to date\"; break; fi; \
         tree=\"$(git write-tree)\"; \
         commit=\"$(git -c user.name=cibox -c user.email=cibox@localhost commit-tree \"$tree\" -p FETCH_HEAD -m \"docs: record the demos of $(git describe --tags --always)\")\"; \
         if git push origin \"$commit:refs/heads/$branch\"; then break; fi; \
         if [ \"$attempt\" -eq 3 ]; then exit 1; fi; \
         done"
    )
}

/// Record the project's VHS tapes with the released software and commit the
/// results
///
/// On version tags rather than on every push: two recordings of the same tape
/// are never the same file (the frames are captured on a timer), so there is
/// no telling whether anything changed, and every push would be answered with
/// a commit.
pub struct Vhs;

impl Rule for Vhs {
    fn id(&self) -> &'static str {
        "vhs"
    }

    fn name(&self) -> &'static str {
        "VHS"
    }

    fn description(&self) -> &'static str {
        "Record the VHS tapes on version tags and commit the GIFs"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        // A tape that can't find the software records "command not found"
        // and succeeds, so only a project the job knows how to build
        facts.first_tape.is_some()
            && (is_python_package(facts) || BUILDS.iter().any(|(rule, _)| rule.detect(facts)))
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        // The shell a tape types into is the first `bash` on PATH, and the
        // one every dev shell has is built without line editing. ncurses has
        // `clear`, which many tapes run and nothing else here brings.
        let mut shell = Shell::new(&["vhs", "bashInteractive", "ncurses"])
            // Chromium, which draws the terminal, refuses to run as root
            // with its sandbox on
            .with_env("VHS_NO_SANDBOX", "true")
            .with_fonts();
        let mut job = Job::new(self.id(), self.name(), Stage::Deploy)
            .with_timeout(30)
            .tags_only()
            .with_permission("contents", "write");
        // The commit needs to know whether the tag is on the default branch
        let mut steps = vec![Step::checkout_full_history()];
        let mut bin_dirs = Vec::new();

        for (rule, bin_dir) in BUILDS.iter().filter(|(rule, _)| rule.detect(facts)) {
            for build in rule.jobs(facts) {
                let build_shell = build.shell.unwrap_or_default();
                shell.packages.extend(build_shell.packages);
                shell.env.extend(build_shell.env);
                shell.unoptimized_c |= build_shell.unoptimized_c;
                job.env.extend(build.env);
                steps.extend(
                    build
                        .steps
                        .into_iter()
                        .filter(|step| !matches!(step, Step::Checkout { .. })),
                );
            }
            bin_dirs.push(*bin_dir);
        }
        if let Some(py) = facts.python.as_ref().filter(|py| py.installable) {
            let python = python::install_shell(facts, python::package(facts));
            // rust-build has brought the same toolchain already
            if python::has_rust_extension(facts) && !RustBuild.detect(facts) {
                shell.env.extend(python.env);
                steps.push(rust::install_toolchain(&[]));
            }
            shell.packages.extend(python.packages);
            shell.hook = python.hook;
            shell.prebuilt_libs = python.prebuilt_libs;
            // Activating the virtualenv would put its name in the prompt
            shell = shell.with_env("VIRTUAL_ENV_DISABLE_PROMPT", "1");
            let uv = py.installer == Some(Installer::Uv);
            let install = if uv { python::UV_SYNC } else { "pip install ." };
            steps.push(Step::run("Install project", install));
        }

        steps.push(Step::run("Record the tapes", record_command(&bin_dirs)));
        steps.push(Step::push("Commit the recordings", commit_command()));
        vec![job.with_shell(shell).with_steps(steps)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use tempfile::{tempdir, TempDir};

    const TAPE: &str = "Output demo.gif\nType \"app\"\n";

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn facts(files: &[(&str, &str)]) -> ProjectFacts {
        let dir = tempdir().unwrap();
        for (name, contents) in files {
            write(dir.path(), name, contents);
        }
        crate::detection::gather_facts(dir.path())
    }

    const CARGO: (&str, &str) = (
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    );
    const PYPROJECT: (&str, &str) = (
        "pyproject.toml",
        "[build-system]\nrequires = [\"hatchling\"]\n[project]\nname = \"app\"\nversion = \"1\"\n",
    );

    #[test]
    fn test_detected_from_a_tape_and_something_to_build() {
        let tape = ("docs/demo.tape", TAPE);
        assert!(Vhs.detect(&facts(&[tape, CARGO])));
        assert!(Vhs.detect(&facts(&[tape, ("go.mod", "module app\n")])));
        assert!(Vhs.detect(&facts(&[tape, ("build.zig", "")])));
        assert!(Vhs.detect(&facts(&[tape, PYPROJECT])));

        assert!(!Vhs.detect(&facts(&[CARGO])));
        // Nothing the job could put on PATH for the tape to run
        assert!(!Vhs.detect(&facts(&[tape])));
        assert!(!Vhs.detect(&facts(&[tape, ("package.json", "{}")])));
    }

    #[test]
    fn test_job_builds_the_software_before_recording() {
        let facts = facts(&[("demo.tape", TAPE), CARGO, ("go.mod", "module app\n")]);
        let job = &Vhs.jobs(&facts)[0];
        assert!(job.tags_only);
        assert_eq!(job.permissions, [("contents".to_string(), "write".to_string())]);
        assert_eq!(job.steps[0], Step::checkout_full_history());
        assert!(matches!(job.steps.last(), Some(Step::Push { .. })));

        // Each build rule's own steps, less its checkout
        let builds: Vec<Step> = [&RustBuild as &dyn Rule, &GoBuild]
            .iter()
            .flat_map(|rule| rule.jobs(&facts).remove(0).steps.split_off(1))
            .collect();
        assert_eq!(job.steps[1..=builds.len()], builds);
        assert!(job
            .command("Record the tapes")
            .contains("PATH=\"$PWD/artifacts:$PWD/bin:$PATH\" xargs"));

        let shell = job.shell.as_ref().unwrap();
        assert_eq!(
            shell.packages,
            ["vhs", "bashInteractive", "ncurses", "rustup", "pkg-config", "go"]
        );
        assert!(shell.fonts);
    }

    #[test]
    fn test_python_package_is_installed() {
        let job = &Vhs.jobs(&facts(&[("demo.tape", TAPE), PYPROJECT]))[0];
        assert_eq!(job.command("Install project"), "pip install .");
        let shell = job.shell.as_ref().unwrap();
        assert!(shell.hook.is_some());
        // or every recording shows the name of the job's virtualenv
        assert!(shell
            .env
            .contains(&("VIRTUAL_ENV_DISABLE_PROMPT".to_string(), "1".to_string())));
    }

    /// The toolchain comes from the job of rust-build when there is one. Two
    /// variables of one name would fail the evaluation of the shell.
    #[test]
    fn test_python_package_with_a_rust_extension_gets_rust_once() {
        let maturin = PYPROJECT.1.replace("hatchling", "maturin");
        let files = [("demo.tape", TAPE), ("pyproject.toml", maturin.as_str()), CARGO];
        for files in [&files[..2], &files] {
            let job = &Vhs.jobs(&facts(files))[0];
            let installs = job.commands().iter().filter(|c| c.contains("rustup default")).count();
            assert_eq!(installs, 1, "{files:?}");
            let env = &job.shell.as_ref().unwrap().env;
            let toolchains = env.iter().filter(|(k, _)| k == "CIBOX_RUST_TOOLCHAIN").count();
            assert_eq!(toolchains, 1, "{files:?}");
        }
    }

    #[test]
    fn test_python_package_with_uv_sources_is_installed_with_uv() {
        let pyproject = format!("{}[tool.uv.sources]\nlib = {{ path = \"lib\" }}\n", PYPROJECT.1);
        let job = &Vhs.jobs(&facts(&[("demo.tape", TAPE), ("pyproject.toml", &pyproject)]))[0];
        assert_eq!(job.command("Install project"), python::UV_SYNC);
        assert_eq!(job.shell.as_ref().unwrap().packages.last().unwrap(), "uv");
    }

    /// A repository with a bare `origin`, and a `vhs` stub that records what
    /// `app` prints into the tape's output
    struct Repo {
        _dir: TempDir,
        root: PathBuf,
        path: String,
    }

    impl Repo {
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = tempdir().unwrap();
            let root = dir.path().join("repo");
            let bin = dir.path().join("bin");
            fs::create_dir_all(&bin).unwrap();
            let stub = bin.join("vhs");
            fs::write(
                &stub,
                "#!/bin/sh\necho \"$1\" >> ../recorded\n\
                 out=$(sed -n 's/^Output \"*\\([^\"]*\\)\"*$/\\1/p' \"$1\")\n\
                 app > \"$out\"\n",
            )
            .unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            for (name, contents) in files {
                write(&root, name, contents);
            }
            let repo = Repo {
                root,
                path: format!(
                    "{}:{}",
                    bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
                _dir: dir,
            };
            repo.git(&["init", "-q", "--bare", "-b", "trunk", "../origin.git"]);
            repo.git(&["init", "-q", "-b", "trunk"]);
            repo.git(&["remote", "add", "origin", "../origin.git"]);
            repo.commit("first");
            repo.git(&["push", "-q", "origin", "trunk"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let output = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
                .args(args)
                .current_dir(&self.root)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        }

        fn commit(&self, message: &str) {
            self.git(&["add", "."]);
            self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        }

        /// Run a step the way a job with a dev shell does
        fn step(&self, command: &str) -> Output {
            Command::new("bash")
                .args(["-eo", "pipefail", "-c", command])
                .env("PATH", &self.path)
                .current_dir(&self.root)
                .output()
                .unwrap()
        }

        /// Put an `app` printing `version` where rust-build leaves it
        fn build(&self, version: &str) {
            write(&self.root, "artifacts/app", &format!("#!/bin/sh\necho {version}\n"));
            let app = self.root.join("artifacts/app");
            fs::set_permissions(app, fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// Record and commit, as the job does
        fn release(&self, version: &str) {
            self.build(version);
            for command in [record_command(&["artifacts"]), commit_command()] {
                let output = self.step(&command);
                assert!(output.status.success(), "{output:?}");
            }
        }

        /// `git show` in origin
        fn origin(&self, args: &[&str]) -> String {
            self.git(&[&["--git-dir=../origin.git"], args].concat())
        }
    }

    #[test]
    fn test_recordings_land_on_the_default_branch() {
        let repo = Repo::new(&[
            ("docs/demo.tape", "Output docs/demo.gif\n"),
            ("my demo.tape", "Output \"my demo.gif\"\n"),
            // Settings for others to source: nothing to record
            ("common.tape", "Set FontSize 20\n# Output no.gif\n"),
            // Recorded, but not a file the project wants committed
            ("ignored.tape", "Output ignored.gif\n"),
            ("golden.tape", "Output golden.txt\n"),
            (".gitignore", "ignored.gif\n"),
        ]);
        repo.git(&["tag", "v1.0.0"]);
        // The branch moves on after the tag, and the job runs on the tag
        write(&repo.root, "later", "later\n");
        repo.commit("later");
        repo.git(&["push", "-q", "origin", "trunk"]);
        repo.git(&["checkout", "-q", "v1.0.0"]);

        repo.release("one");
        assert_eq!(
            repo.origin(&["show", "--format=%s", "--name-only", "trunk"]),
            "docs: record the demos of v1.0.0\n\ndocs/demo.gif\nmy demo.gif"
        );
        assert_eq!(repo.origin(&["log", "--format=%s", "-1", "trunk^"]), "later");
        assert_eq!(repo.origin(&["show", "trunk:docs/demo.gif"]), "one");
        let recorded = fs::read_to_string(repo.root.join("../recorded")).unwrap();
        assert!(!recorded.contains("common.tape"), "{recorded}");

        // The same recordings again: no empty commit
        let tip = repo.origin(&["rev-parse", "trunk"]);
        repo.release("one");
        assert_eq!(repo.origin(&["rev-parse", "trunk"]), tip);
        // And an update once they differ
        repo.release("two");
        assert_eq!(repo.origin(&["show", "trunk:docs/demo.gif"]), "two");
        assert_eq!(repo.origin(&["rev-parse", "trunk^"]), tip);
    }

    /// A fix for an older release must not replace what the default branch
    /// shows of a newer one
    #[test]
    fn test_tag_off_the_default_branch_commits_nothing() {
        let repo = Repo::new(&[("demo.tape", TAPE)]);
        let tip = repo.origin(&["rev-parse", "trunk"]);
        repo.git(&["checkout", "-q", "-b", "1.x"]);
        repo.commit("backport");
        repo.git(&["tag", "v1.0.1"]);
        repo.release("old");
        assert_eq!(repo.origin(&["rev-parse", "trunk"]), tip);
    }

    #[test]
    fn test_refused_push_fails_the_step() {
        let repo = Repo::new(&[("demo.tape", TAPE)]);
        let hook = repo.root.join("../origin.git/hooks/pre-receive");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        repo.build("one");
        assert!(repo.step(&record_command(&["artifacts"])).status.success());
        assert!(!repo.step(&commit_command()).status.success());
    }

    #[test]
    fn test_failing_tape_fails_the_step() {
        let repo = Repo::new(&[("demo.tape", TAPE)]);
        // No `app` was built
        assert!(!repo.step(&record_command(&["artifacts"])).status.success());
    }

    /// Force-enabled without a tape, the job passes and commits nothing
    #[test]
    fn test_steps_pass_without_tapes() {
        let repo = Repo::new(&[("README", "hi\n")]);
        let tip = repo.origin(&["rev-parse", "trunk"]);
        repo.release("one");
        assert_eq!(repo.origin(&["rev-parse", "trunk"]), tip);
    }
}
