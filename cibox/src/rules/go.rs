use super::{submodules_to_skip, with_versions, Rule};
use crate::detection::ProjectFacts;
use crate::ir::{Job, Shell, Stage, Step};

/// The nixpkgs attribute of the newest Go release, not a pinned minor. Go
/// builds modules targeting older releases unchanged, so the newest one
/// never rejects a project, while a pinned minor falls behind the `go` line
/// of the project's go.mod sooner or later.
pub(crate) const PACKAGE: &str = "go";

/// The dev shell of a go job: the toolchain and any `tools` the job runs
/// beside it. The C compiler cgo calls is part of every shell.
fn shell(go: &str, tools: &[&str]) -> Shell {
    let mut shell = Shell::new(&[go]);
    shell.packages.extend(tools.iter().map(|tool| tool.to_string()));
    shell
}

/// Workspace-local directory holding both Go caches
const CACHE_DIR: &str = ".go-cache";

fn is_go(facts: &ProjectFacts) -> bool {
    facts.go.is_some()
}

fn is_workspace(facts: &ProjectFacts) -> bool {
    facts.go.as_ref().is_some_and(|go| go.is_workspace)
}

/// The packages of the project. In a go.work workspace `./...` stops at the
/// module in the current directory, and fails when there is none. `work`
/// (Go 1.25 and later) is every package of every module go.work names.
fn packages(facts: &ProjectFacts) -> &'static str {
    if is_workspace(facts) {
        "work"
    } else {
        "./..."
    }
}

/// Declare the shared workspace-local cache. Paired with
/// [`redirect_caches`], which has to run before any other go command.
fn cached(job: Job) -> Job {
    job.with_cache("go-cache", vec![format!("{CACHE_DIR}/")])
}

/// Point the module and build caches into the workspace.
///
/// Go keeps GOMODCACHE under `~/go`, outside the checkout, and GitLab only
/// caches paths inside the project directory — so a cache entry for it never
/// survived a job there. The go tool rejects relative cache
/// directories, so the redirect goes through `go env -w` with an absolute
/// `$PWD` path instead of a plain job env var. The go tool's `./...` skips
/// dot-directories, so the cache stays invisible to the build itself — but
/// not to gosec, which walks the tree on its own (see [`GoAudit`]).
fn redirect_caches() -> Step {
    Step::run(
        "Redirect Go caches into the workspace",
        format!(
            "go env -w GOMODCACHE=\"$PWD/{CACHE_DIR}/mod\" \
             GOCACHE=\"$PWD/{CACHE_DIR}/build\""
        ),
    )
}

/// Run the test suite with `go test`
#[derive(Default)]
pub struct GoTest {
    /// Toolchain versions to matrix over; empty = the newest Go
    pub versions: Vec<String>,
}

impl Rule for GoTest {
    fn id(&self) -> &'static str {
        "go-test"
    }

    fn name(&self) -> &'static str {
        "Go test"
    }

    fn description(&self) -> &'static str {
        "Run go test on every push"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        is_go(facts)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        let job = cached(Job::new(self.id(), self.name(), Stage::Test))
            .with_shell(shell(PACKAGE, &[]))
            .with_timeout(30)
            .with_steps(vec![
                Step::checkout(),
                redirect_caches(),
                Step::run("Download dependencies", "go mod download"),
                Step::run("Run tests", format!("go test -v {}", packages(facts))),
            ]);
        // A version that names no nixpkgs attribute was rejected by
        // `parse_config`; one that still gets here falls back to the default
        vec![with_versions(job, &self.versions, |v| {
            let package = crate::config::nix::go_package(v);
            shell(package.as_deref().unwrap_or(PACKAGE), &[])
        })]
    }
}

/// Compile all packages
pub struct GoBuild;

impl Rule for GoBuild {
    fn id(&self) -> &'static str {
        "go-build"
    }

    fn name(&self) -> &'static str {
        "Go build"
    }

    fn description(&self) -> &'static str {
        "Compile all packages and upload the binaries as CI artifacts"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        is_go(facts)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        vec![cached(Job::new(self.id(), self.name(), Stage::Build))
            .with_shell(shell(PACKAGE, &[]))
            .with_timeout(15)
            // Non-main packages are compiled and discarded; only the
            // executables land in bin/. `go build -o bin/` does the same but
            // fails a library, which has no main package. Go has no debug
            // mode, so the binaries are already the release ones.
            .with_artifacts(vec!["bin/".to_string()])
            .with_steps(vec![
                Step::checkout(),
                redirect_caches(),
                Step::run(
                    "Build",
                    format!("GOBIN=\"$PWD/bin\" go install -v {}", packages(facts)),
                ),
            ])]
    }
}

/// Lint with golangci-lint
pub struct GoLint;

impl Rule for GoLint {
    fn id(&self) -> &'static str {
        "go-lint"
    }

    fn name(&self) -> &'static str {
        "golangci-lint"
    }

    fn description(&self) -> &'static str {
        "Lint with golangci-lint"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        is_go(facts)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        // It takes directories and doesn't know `work`, so a workspace's
        // modules are listed for it
        let command = if is_workspace(facts) {
            "golangci-lint run $(go list -m -f '{{.Dir}}/...')"
        } else {
            "golangci-lint run"
        };
        // golangci-lint comes built from nixpkgs, against the same Go
        vec![cached(Job::new(self.id(), self.name(), Stage::Lint))
            .with_shell(shell(PACKAGE, &["golangci-lint"]))
            .with_timeout(15)
            .with_steps(vec![
                Step::checkout(),
                redirect_caches(),
                Step::run("Run golangci-lint", command),
            ])]
    }
}

/// Scan for security problems with gosec
pub struct GoAudit;

impl Rule for GoAudit {
    fn id(&self) -> &'static str {
        "go-audit"
    }

    fn name(&self) -> &'static str {
        "Gosec"
    }

    fn description(&self) -> &'static str {
        "Scan for security problems with gosec"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        is_go(facts)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        // The code of a submodule is another project's to scan, though this
        // one may need it to type-check. gosec looks for the regex anywhere
        // in a directory's path, hence the anchors: `lib` is not `calib`.
        let submodules: String = submodules_to_skip(facts)
            .map(|path| format!(" -exclude-dir='^{}(/|$)'", path.replace('.', "\\.")))
            .collect();
        // gosec comes built from nixpkgs
        vec![cached(Job::new(self.id(), self.name(), Stage::Security))
            .with_shell(shell(PACKAGE, &["gosec"]))
            .with_timeout(10)
            .with_steps(vec![
                Step::checkout(),
                redirect_caches(),
                // gosec expands `./...` with its own directory walk, which
                // only skips vendor/ and .git/, so without the exclusion it
                // also scans every module in the redirected GOMODCACHE —
                // the project's dependencies, which it loads to type-check
                // the code — and fails a clean project on thousands of
                // third-party findings, long after the job's timeout. The
                // argument is a regex, hence the escaped dot. The walk
                // also reaches every module of a workspace.
                Step::run(
                    "Run gosec",
                    format!("gosec -exclude-dir='\\{CACHE_DIR}'{submodules} ./..."),
                ),
            ])]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::CIBOX_IMAGE;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_detect_from_go_mod() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("go.mod"), "module example.com/m\n\ngo 1.23\n").unwrap();
        let facts = crate::detection::gather_facts(dir.path());
        assert!(GoTest::default().detect(&facts));
        assert!(GoBuild.detect(&facts));
        assert!(GoLint.detect(&facts));
        assert!(GoAudit.detect(&facts));
        assert!(!GoTest::default().detect(&ProjectFacts::default()));
    }

    #[test]
    fn test_job_shapes() {
        let jobs = GoTest::default().jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].id, "go-test");
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(jobs[0].shell, Some(Shell::new(&["go"])));
        let build = &GoBuild.jobs(&ProjectFacts::default())[0];
        assert_eq!(build.stage, Stage::Build);
        // GOBIN is what makes the binaries collectible as artifacts. Not
        // `go build -o bin/`, which fails a library: "no main packages to
        // build"
        assert!(build.steps.iter().any(|s| matches!(
            s,
            Step::Run { command, .. } if command == "GOBIN=\"$PWD/bin\" go install -v ./..."
        )));
        assert_eq!(build.artifacts, vec!["bin/"]);
    }

    #[test]
    fn test_workspace_jobs_cover_every_module() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("go.work"), "go 1.24\n\nuse ./app\n").unwrap();
        let facts = crate::detection::gather_facts(dir.path());
        let rules: [(&dyn Rule, &str); 4] = [
            (&GoTest::default(), "go test -v work"),
            (&GoBuild, "GOBIN=\"$PWD/bin\" go install -v work"),
            (&GoLint, "golangci-lint run $(go list -m -f '{{.Dir}}/...')"),
            // gosec does its own walk, which doesn't stop at a module
            (&GoAudit, r"gosec -exclude-dir='\.go-cache' ./..."),
        ];
        for (rule, expected) in rules {
            assert!(rule.detect(&facts), "{}", rule.id());
            let jobs = rule.jobs(&facts);
            assert!(
                matches!(jobs[0].steps.last(), Some(Step::Run { command, .. }) if command == expected),
                "{}: {:?}",
                rule.id(),
                jobs[0].steps.last()
            );
        }
    }

    #[test]
    fn test_caches_live_in_the_workspace() {
        // GitLab drops cache entries outside the project directory, so every
        // go job has to redirect GOMODCACHE/GOCACHE before it runs anything
        // else and cache the workspace-local directory it redirected them to.
        let rules: Vec<Box<dyn Rule>> = vec![
            Box::new(GoTest::default()),
            Box::new(GoBuild),
            Box::new(GoLint),
            Box::new(GoAudit),
        ];
        for rule in rules {
            let jobs = rule.jobs(&ProjectFacts::default());
            let cache = jobs[0].cache.as_ref().unwrap_or_else(|| {
                panic!("{} has no cache", rule.id());
            });
            assert_eq!(cache.paths, vec![".go-cache/".to_string()], "{}", rule.id());

            let commands: Vec<&str> = jobs[0]
                .steps
                .iter()
                .filter_map(|s| match s {
                    Step::Run { command, .. } => Some(command.as_str()),
                    _ => None,
                })
                .collect();
            assert!(
                commands[0].starts_with("go env -w ")
                    && commands[0].contains("GOMODCACHE=\"$PWD/.go-cache/mod\"")
                    && commands[0].contains("GOCACHE=\"$PWD/.go-cache/build\""),
                "{} does not redirect its caches first: {commands:?}",
                rule.id()
            );
        }
    }

    #[test]
    fn test_jobs_float_with_the_newest_go() {
        // `go` is the newest release nixpkgs has, while a pinned minor
        // (`go_1_26`) falls behind the `go` line of a project's go.mod sooner
        // or later
        let rules: Vec<Box<dyn Rule>> = vec![
            Box::new(GoTest::default()),
            Box::new(GoBuild),
            Box::new(GoLint),
            Box::new(GoAudit),
        ];
        for rule in rules {
            let jobs = rule.jobs(&ProjectFacts::default());
            assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE), "{}", rule.id());
            let shell = jobs[0].shell.as_ref().unwrap_or_else(|| {
                panic!("{} has no shell", rule.id());
            });
            assert_eq!(shell.packages[0], "go", "{}", rule.id());
        }
    }

    #[test]
    fn test_lint_and_audit_take_their_tool_from_the_shell() {
        // golangci-lint and gosec come built from nixpkgs, beside the job's
        // Go, so no step downloads or compiles them
        let facts = ProjectFacts::default();
        for (job, packages) in [
            (&GoLint.jobs(&facts)[0], ["go", "golangci-lint"]),
            (&GoAudit.jobs(&facts)[0], ["go", "gosec"]),
        ] {
            assert_eq!(job.shell, Some(Shell::new(&packages)), "{}", job.id);
            let installs: Vec<&str> = job
                .steps
                .iter()
                .filter_map(|s| match s {
                    Step::Run { command, .. } if command.contains("go install") => {
                        Some(command.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(installs, Vec::<&str>::new(), "{}", job.id);
            // The tool is the first thing the job runs once the caches are
            // redirected
            assert!(
                matches!(&job.steps[2], Step::Run { command, .. } if command.starts_with(packages[1])),
                "{}: {:?}",
                job.id,
                job.steps[2]
            );
        }
    }

    #[test]
    fn test_audit_skips_the_workspace_cache() {
        // gosec walks dot-directories (only vendor/ and .git/ are excluded by
        // default), so `gosec ./...` alone scans the module cache too: every
        // dependency of the project, downloaded there to type-check the code
        let jobs = GoAudit.jobs(&ProjectFacts::default());
        let scans: Vec<&str> = jobs[0]
            .steps
            .iter()
            .filter_map(|s| match s {
                Step::Run { command, .. } if command.starts_with("gosec ") => {
                    Some(command.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(scans, vec![r"gosec -exclude-dir='\.go-cache' ./..."]);
    }

    #[test]
    fn test_audit_skips_submodules() {
        let facts = ProjectFacts {
            submodules: vec!["lib".to_string(), "third_party/greet.go".to_string()],
            ..ProjectFacts::default()
        };
        let expected = r"gosec -exclude-dir='\.go-cache' -exclude-dir='^lib(/|$)' -exclude-dir='^third_party/greet\.go(/|$)' ./...";
        assert!(matches!(
            GoAudit.jobs(&facts)[0].steps.last(),
            Some(Step::Run { command, .. }) if command == expected
        ));
    }

    #[test]
    fn test_versions_pin_or_matrix() {
        let one = GoTest {
            versions: vec!["1.24".to_string()],
        };
        let jobs = one.jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(jobs[0].shell, Some(Shell::new(&["go_1_24"])));
        assert_eq!(jobs[0].matrix, None);

        let two = GoTest {
            versions: vec!["1.26".to_string(), "1.27".to_string()],
        };
        let jobs = two.jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(jobs[0].shell, None);
        let entries = jobs[0].matrix.as_ref().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].version, "1.26");
        assert_eq!(entries[0].shell, Shell::new(&["go_1_26"]));
        assert_eq!(entries[1].shell, Shell::new(&["go_1_27"]));
    }

    /// A version becomes part of a nix identifier, so one that is not a Go
    /// minor never gets that far. `parse_config` rejects it; a rule built
    /// around that check runs the default Go instead.
    #[test]
    fn test_versions_naming_no_package_fall_back_to_the_default() {
        for version in ["1.26.3", "latest", "1", "1.26 ]; x = ["] {
            let one = GoTest {
                versions: vec![version.to_string()],
            };
            let jobs = one.jobs(&ProjectFacts::default());
            assert_eq!(jobs[0].shell, Some(Shell::new(&["go"])), "{version:?}");
            assert_eq!(jobs[0].matrix, None, "{version:?}");

            // In a matrix only that leg falls back
            let two = GoTest {
                versions: vec!["1.26".to_string(), version.to_string()],
            };
            let jobs = two.jobs(&ProjectFacts::default());
            let entries = jobs[0].matrix.as_ref().unwrap();
            assert_eq!(entries[0].shell, Shell::new(&["go_1_26"]), "{version:?}");
            assert_eq!(entries[1].version, version);
            assert_eq!(entries[1].shell, Shell::new(&["go"]), "{version:?}");
        }
    }
}
