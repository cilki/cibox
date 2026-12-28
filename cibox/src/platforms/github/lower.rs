use crate::config::Platform;
use crate::ir::{Job, RunnerOs, Step, DIFF_BASE};
use crate::platforms::github::models::{
    GitHubConcurrency, GitHubContainer, GitHubDefaults, GitHubJob, GitHubMatrix,
    GitHubMatrixInclude, GitHubRunDefaults, GitHubStep, GitHubStrategy, GitHubTriggerConfig,
    GitHubWorkflow,
};
use std::collections::BTreeMap;

/// Which workflow file is being produced. CI runs on branch pushes and pull
/// requests; Release runs only on version tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowKind {
    Ci,
    Release,
}

/// What keeps a tags-only job — the ones holding the publish credentials —
/// from running on a branch push: the workflow's own triggers, or an `if:`
/// on each such job.
///
/// Rendering a file from scratch, the two are the same question: the release
/// workflow is written with `on: push: tags: [v*]` and nothing else. A merge
/// into a file that already exists is not, because `update` leaves the user's
/// triggers alone — see [`tag_gate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagGate {
    /// The workflow only runs on `v*` tag pushes, so its jobs need nothing
    Workflow,
    /// The workflow can run otherwise, so every tags-only job carries the gate
    Job,
}

impl TagGate {
    /// The gate implied by a file cibox writes whole
    pub fn of(kind: WorkflowKind) -> Self {
        match kind {
            WorkflowKind::Ci => TagGate::Job,
            WorkflowKind::Release => TagGate::Workflow,
        }
    }
}

/// Whether the triggers `on` restrict a workflow to `v*` tag pushes, which
/// is the only thing standing between a tags-only job and a branch push in a
/// release workflow: the jobs in that file carry no `if:` of their own.
///
/// `update` merges into an existing workflow and keeps whatever triggers it
/// finds there, so the file's `on:` is not cibox's to assume. The shape that
/// gates is the one cibox writes itself:
///
/// ```yaml
/// on:
///   push:
///     tags:
///     - v*
/// ```
///
/// Any other trigger beside it (`pull_request`, `workflow_dispatch`,
/// `schedule`), a `branches` filter sharing the push — GitHub ORs the two, so
/// branch pushes fire it — or a tag pattern that admits more than `v*` all
/// mean the workflow can run on something that is not a version tag, and the
/// gate has to move onto the jobs.
///
/// Narrow on purpose. A wrong [`TagGate::Job`] costs an `if:` that is true on
/// a `v*` tag push anyway; a wrong [`TagGate::Workflow`] takes the gate off a
/// job that publishes releases.
pub fn tag_gate(on: &serde_yaml::Value) -> TagGate {
    // The value under `key`, when that is all the mapping holds: an event
    // beside `push`, or a filter beside `tags` (`branches`, `paths`, anything
    // unrecognized), opens the workflow. So do `on: [push]` and `on: push`,
    // which aren't mappings and can't carry a tag filter.
    let only = |value: &serde_yaml::Value, key: &str| {
        let map = value.as_mapping().filter(|map| map.len() == 1)?;
        map.get(key).cloned()
    };
    let is_version = |pattern: &serde_yaml::Value| {
        pattern.as_str().is_some_and(|pattern| pattern.starts_with('v'))
    };
    let gated = match only(on, "push").and_then(|push| only(&push, "tags")) {
        Some(serde_yaml::Value::Sequence(patterns)) => {
            !patterns.is_empty() && patterns.iter().all(is_version)
        }
        // A lone pattern may be written as a string
        Some(pattern) => is_version(&pattern),
        None => false,
    };
    if gated {
        TagGate::Workflow
    } else {
        TagGate::Job
    }
}

/// Lower for GitHub Actions or Gitea Actions, which share the workflow
/// format but not the runner (see [`NODE_SETUP`]).
pub fn lower_github(jobs: &[Job], kind: WorkflowKind, platform: Platform) -> GitHubWorkflow {
    lower_github_gated(jobs, kind, TagGate::of(kind), platform)
}

/// Lower into a file whose triggers are already decided, which is what a
/// merge has: `gate` says whether they gate the tags-only jobs.
pub fn lower_github_gated(
    jobs: &[Job],
    kind: WorkflowKind,
    gate: TagGate,
    platform: Platform,
) -> GitHubWorkflow {
    debug_assert!(
        matches!(platform, Platform::GitHub | Platform::Gitea),
        "{platform:?} does not use the GitHub Actions format"
    );
    let lowered = jobs
        .iter()
        .map(|job| (job.id.clone(), lower_job(job, gate, platform)))
        .collect();

    let on = match kind {
        WorkflowKind::Ci => {
            let branches = Some(vec!["main".to_string(), "master".to_string()]);
            BTreeMap::from([
                (
                    "push".to_string(),
                    GitHubTriggerConfig {
                        branches: branches.clone(),
                        tags: None,
                    },
                ),
                (
                    "pull_request".to_string(),
                    GitHubTriggerConfig {
                        branches,
                        tags: None,
                    },
                ),
            ])
        }
        WorkflowKind::Release => BTreeMap::from([(
            "push".to_string(),
            GitHubTriggerConfig {
                branches: None,
                tags: Some(vec!["v*".to_string()]),
            },
        )]),
    };

    GitHubWorkflow {
        name: match kind {
            WorkflowKind::Ci => "CI".to_string(),
            WorkflowKind::Release => "Release".to_string(),
        },
        on,
        // Least privilege: checking out the code is all any job gets unless
        // it asks for more. Without this key the token inherits the
        // repository default, which on older repos and organizations is
        // write-all — handing every `run:` step push access.
        permissions: base_permissions(),
        // A file with none of cibox's jobs left in it is the user's again,
        // and gets nothing new from cibox
        concurrency: (kind == WorkflowKind::Ci && !jobs.is_empty()).then(supersede_pull_requests),
        jobs: lowered,
    }
}

/// The group a `ci.yml` run joins, written so that only pull request runs
/// ever share one.
///
/// Every job in `ci.yml` is a check, so a run for a pull request commit that
/// a newer push has replaced reports on something nobody will merge: the
/// newer run cancels it. `github.event.pull_request.number` exists only on
/// pull request events, so on anything else (a push to the default branch, a
/// trigger the user added) the group falls through to the run's own id,
/// which no other run has. Those runs are never cancelled and never queue
/// behind each other, and every commit on the default branch keeps a result
/// of its own.
///
/// Grouping on `github.ref` with `cancel-in-progress` switched off for
/// pushes would not do that: a group holds one running and one pending run,
/// so a third push would still evict the second one's pending run.
fn supersede_pull_requests() -> GitHubConcurrency {
    GitHubConcurrency {
        group: "${{ github.workflow }}-${{ github.event.pull_request.number || github.run_id }}"
            .to_string(),
        cancel_in_progress: true,
    }
}

/// The scopes every job needs: read the repository so checkout works
fn base_permissions() -> BTreeMap<String, String> {
    BTreeMap::from([("contents".to_string(), "read".to_string())])
}

/// What a run compares its commit with: the branch a pull request goes into,
/// or the commit a push replaced
const DIFF_BASE_EXPR: &str =
    "${{ github.base_ref && format('origin/{0}', github.base_ref) || github.event.before }}";

/// Marks the checkout as safe for the git inside a job container.
///
/// GitHub creates the workspace on the host as the runner user and mounts it
/// into the container, whose steps run as root. Git refuses to work in a
/// repository owned by someone else ("detected dubious ownership"), and the
/// exception actions/checkout adds for itself lives in a temporary global
/// config that is gone by the next step — so `go build` (which asks git for
/// the VCS stamp of every binary) and `git describe` in the release jobs fail.
/// `$GITHUB_WORKSPACE` is the container-side path; `${{ github.workspace }}`
/// would be the host's. Images without git (oven/bun) have no repository to
/// protect either: checkout fell back to a tarball there.
const SAFE_DIRECTORY: &str = "if command -v git >/dev/null; then git config --global --add safe.directory \"$GITHUB_WORKSPACE\"; fi";

/// Installs the latest Node.js LTS into a Gitea job container that has none.
///
/// actions/checkout, actions/cache and actions/upload-artifact are JavaScript
/// actions. GitHub's runner brings its own node into a job container to run
/// them; Gitea's act_runner execs the container's `node` instead, so a job in
/// a toolchain image (`rust:latest`, `golang:1`, ...) dies at the checkout
/// with `exec: "node": executable file not found in $PATH`.
///
/// The LTS is the newest release `index.tab` gives a codename in its `lts`
/// column. awk reads the whole index rather than exiting at the first match,
/// which would kill curl with SIGPIPE under `pipefail`. Each step is chained
/// with `&&` rather than relying on `-e`, which leaves failures in an `&&`
/// list alone, and the tarball is checked against the release's
/// SHASUMS256.txt. Every image cibox runs here is glibc-based and ships curl.
const NODE_SETUP: &str = "if ! command -v node >/dev/null; then \
    case \"$(uname -m)\" in x86_64) arch=x64 ;; aarch64) arch=arm64 ;; \
    *) echo \"No Node.js build for $(uname -m)\" >&2; exit 1 ;; esac; \
    version=$(curl -fsSL https://nodejs.org/dist/index.tab \
    | awk -F '\\t' 'NR > 1 && $10 != \"-\" && !v { v = $1 } END { print v }'); \
    tarball=\"node-$version-linux-$arch.tar.gz\"; \
    [ -n \"$version\" ] && \
    curl -fsSL \"https://nodejs.org/dist/$version/$tarball\" -o \"/tmp/$tarball\" && \
    (cd /tmp && curl -fsSL \"https://nodejs.org/dist/$version/SHASUMS256.txt\" \
    | grep \" $tarball\\$\" | sha256sum -c -) && \
    mkdir -p /usr/local/lib/nodejs && \
    tar -xzf \"/tmp/$tarball\" -C /usr/local/lib/nodejs --strip-components=1 && \
    ln -sf /usr/local/lib/nodejs/bin/node /usr/local/bin/node && \
    rm \"/tmp/$tarball\"; \
    fi";

/// The job container of a Gitea docker job.
///
/// act_runner runs even a docker job inside a job container, built from
/// whatever image the runner's label names, so the `docker` there may be
/// missing, may be podman, or may talk to the runner host's own daemon
/// through the socket act_runner mounts in by default. None of those is the
/// docker + buildx every other platform gets, so cibox picks the container
/// itself: the official image with the CLI, buildx and dockerd, which the job
/// starts for itself (see [`DOCKERD_START`]). Starting dockerd needs the
/// container privileged, which act_runner only grants when its config sets
/// `container.privileged`; without that the option is dropped with a warning.
const DIND_IMAGE: &str = "docker:dind";
const DIND_OPTIONS: &str = "--privileged";

/// What [`DIND_IMAGE`] lacks for the steps cibox puts in a docker job.
/// actions/checkout needs `node` (act_runner execs the container's own
/// unless it downloads one) and the release jobs read their version with
/// `git describe`. The image is Alpine, so the glibc tarball [`NODE_SETUP`]
/// installs wouldn't run there; Alpine packages its own. There is no bash
/// either, and act_runner settles on `sh` for the whole job before this
/// step could install it, so every generated command is POSIX shell.
const DIND_TOOLS: &str = "apk add --no-cache git nodejs";

/// Starts the job's own dockerd in [`DIND_IMAGE`] and points every later
/// docker command at it through `DOCKER_HOST` in `$GITHUB_ENV`.
///
/// The daemon listens on `/var/run/cibox-docker.sock`, not the default
/// `/var/run/docker.sock`: act_runner bind-mounts the host's daemon there
/// unless told not to, and a job must never build or push through the host.
/// `DOCKER_HOST` also overrides whatever daemon the runner points jobs at.
///
/// act_runner replaces the image's entrypoint with `sleep`, so the `dind`
/// script that would set the container up for a nested daemon never runs,
/// and the job does its one essential part itself. In a privileged container
/// on cgroup v2, `/sys/fs/cgroup` is the root of the container's own cgroup
/// namespace. It holds every process in the container (the `sleep`, each
/// step's shell) and delegates no controllers to its children, and the
/// kernel's no-internal-processes rule keeps it from delegating any while
/// processes sit in it. dockerd's containers would get no `pids`, `cpuset`
/// or `memory` controller, and runc refuses to start a container whose
/// limits it can't apply. So every process moves into a leaf `init` cgroup
/// first, and the root then enables all of its controllers for its
/// children. Processes that exit between the read and the move are skipped.
/// Later steps are still exec'd into the root cgroup, which now can't take
/// processes, and runc puts them into init's cgroup instead.
///
/// dockerd keeps its storage on `/var/lib/docker`, which the image declares
/// a volume, so it isn't an overlayfs on the container's own overlayfs root.
/// The job waits up to a minute for the daemon to answer, and fails with
/// the daemon's log if it doesn't, or exits first.
const DOCKERD_START: &str = "cg=/sys/fs/cgroup; \
    if [ -f \"$cg/cgroup.controllers\" ] && [ -w \"$cg/cgroup.subtree_control\" ] \
    && [ -z \"$(cat \"$cg/cgroup.subtree_control\")\" ]; then \
    mkdir -p \"$cg/init\"; \
    for pid in $(cat \"$cg/cgroup.procs\"); do \
    { echo \"$pid\" > \"$cg/init/cgroup.procs\"; } 2>/dev/null || :; \
    done; \
    sed -e 's/ / +/g' -e 's/^/+/' < \"$cg/cgroup.controllers\" > \"$cg/cgroup.subtree_control\" \
    || echo \"Could not delegate cgroup controllers\" >&2; \
    fi; \
    nohup dockerd --host=unix:///var/run/cibox-docker.sock \
    < /dev/null > /var/log/dockerd.log 2>&1 & \
    pid=$!; tries=0; \
    until docker --host=unix:///var/run/cibox-docker.sock version > /dev/null 2>&1; do \
    tries=$((tries + 1)); \
    if [ \"$tries\" -gt 60 ] || ! kill -0 \"$pid\" 2>/dev/null; then \
    cat /var/log/dockerd.log >&2; \
    echo \"dockerd did not start. It needs a privileged job container: \
    set container.privileged in the act_runner config.\" >&2; \
    exit 1; \
    fi; \
    sleep 1; \
    done; \
    echo \"DOCKER_HOST=unix:///var/run/cibox-docker.sock\" >> \"$GITHUB_ENV\"";

/// Whether the image the job runs in already ships node. The cibox image
/// does, which every job with a dev shell runs in; the upstream images the
/// remaining jobs use (Debian, Arch, rust) don't.
fn ships_node(job: &Job) -> bool {
    job.uses_shell()
}

/// Builds the job's dev shell from `CIBOX_SHELL` and writes its environment
/// where bash loads it at the start of every later step (`BASH_ENV`, which
/// the cibox image points there). It runs after the checkout, since a shell
/// may read files from the repository.
const SHELL_SETUP: &str = "cibox-env";

/// The environment of a step that pushes. The checkout doesn't keep the job's
/// token (see [`lower_job`]), so the step gets it, along with a credential
/// helper that answers git with it. The helper is configured through git's
/// own environment variables and reads the token from its environment, so
/// the token is never written to disk or put on a command line.
fn push_env() -> BTreeMap<String, String> {
    [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "credential.helper"),
        (
            "GIT_CONFIG_VALUE_0",
            "!f() { echo username=x-access-token; echo \"password=$GITHUB_TOKEN\"; }; f",
        ),
        ("GITHUB_TOKEN", "${{ secrets.GITHUB_TOKEN }}"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect()
}

fn lower_job(job: &Job, gate: TagGate, platform: Platform) -> GitHubJob {
    // Gitea runs these in a job container regardless, so cibox picks it
    let dind = platform == Platform::Gitea && job.needs_docker && job.runs_on == RunnerOs::Linux;
    let container = if dind {
        Some(GitHubContainer::Spec {
            image: DIND_IMAGE.to_string(),
            options: DIND_OPTIONS.to_string(),
        })
    } else if job.needs_docker {
        // Docker-daemon jobs run directly on the host runner
        None
    } else {
        job.image.clone().map(GitHubContainer::Image)
    };

    let mut steps = Vec::new();
    // Before the first command that needs the job's tools
    let mut shell_pending = job.uses_shell();
    let shell_setup = || GitHubStep::run("Set up environment", SHELL_SETUP);

    for step in &job.steps {
        match step {
            Step::Checkout {
                full_history,
                submodules,
            } => {
                // actions/checkout leaves the job's token in .git/config as an
                // auth header unless told not to, where every later `run:`
                // step — build scripts, test suites, any dependency code they
                // execute — can read it. The one step that talks to the remote
                // after the clone gets the token itself (see [`push_env`]), so
                // for the others the credential is pure exposure: at
                // minimum read access to a private repository, and whatever
                // the job's extra scopes grant (e.g. `packages: write` on a
                // ghcr.io push).
                let mut with = vec![("persist-credentials", false.into())];
                if *full_history {
                    with.push(("fetch-depth", 0.into()));
                }
                if *submodules {
                    // The action also turns a `git@github.com:` url into an
                    // https one, which the job's token can read
                    with.push(("submodules", "recursive".into()));
                }
                steps.push(GitHubStep::uses("Checkout code", "actions/checkout@v4", with));
                if container.is_some() {
                    steps.push(GitHubStep::run("Trust the checkout", SAFE_DIRECTORY));
                }
                if std::mem::take(&mut shell_pending) {
                    steps.push(shell_setup());
                }
                if let Some(cache) = &job.cache {
                    // Matrix legs run different toolchains; sharing one cache
                    // key would make them overwrite each other
                    let base = match &job.matrix {
                        Some(_) => format!("{}-${{{{ matrix.version }}}}", cache.key),
                        None => cache.key.clone(),
                    };
                    // A cache entry is immutable, and a hit on the exact key
                    // skips the save: with a constant key the first run's
                    // contents would be restored forever and nothing built
                    // since would ever be kept. A key unique to the run is
                    // always saved, and `restore-keys` hands the next run the
                    // newest one. The `-run` in the prefix keeps a plain
                    // job's `rust-cache-run` from matching a matrix leg's
                    // `rust-cache-1.85-run…`.
                    let prefix = format!("{base}-run");
                    steps.push(GitHubStep::uses(
                        "Cache",
                        "actions/cache@v4",
                        [
                            ("path", cache.paths.join("\n").into()),
                            ("key", format!("{prefix}${{{{ github.run_id }}}}").into()),
                            ("restore-keys", prefix.into()),
                        ],
                    ));
                }
            }
            Step::Run { name, command } => {
                if std::mem::take(&mut shell_pending) {
                    steps.push(shell_setup());
                }
                steps.push(GitHubStep::run(name, command));
            }
            Step::Push { name, command } => {
                if std::mem::take(&mut shell_pending) {
                    steps.push(shell_setup());
                }
                steps.push(GitHubStep {
                    env: Some(push_env()),
                    ..GitHubStep::run(name, command)
                });
            }
        }
    }

    for path in &job.artifacts {
        steps.push(GitHubStep::uses(
            "Upload artifacts",
            "actions/upload-artifact@v4",
            [
                ("name", format!("{}-artifacts", job.id).into()),
                ("path", path.as_str().into()),
            ],
        ));
    }

    // Before the first action, which on Gitea needs the container's own node
    if platform == Platform::Gitea
        && container.is_some()
        && !dind
        && !ships_node(job)
        && steps.iter().any(|s| s.uses.is_some())
    {
        steps.insert(0, GitHubStep::run("Set up Node", NODE_SETUP));
    }

    // Tools before the checkout that needs node; the daemon before any
    // docker command
    if dind {
        steps.splice(
            0..0,
            [
                GitHubStep::run("Set up job tools", DIND_TOOLS),
                GitHubStep::run("Start Docker", DOCKERD_START),
            ],
        );
    }

    let mut env: BTreeMap<String, String> = job.env.iter().cloned().collect();
    // The expression is data for cibox-env, which hands it to nix: nothing
    // in it is run by a shell. A matrix leg takes its own from the matrix.
    if job.matrix.is_some() {
        env.insert("CIBOX_SHELL".to_string(), "${{ matrix.shell }}".to_string());
    } else if let Some(shell) = &job.shell {
        env.insert("CIBOX_SHELL".to_string(), shell.expr());
    }
    if job.diff_base {
        env.insert(DIFF_BASE.to_string(), DIFF_BASE_EXPR.to_string());
    }
    // A credential reads from the secrets context and only from there. A
    // repository Variable is not a weaker secret, it is not a secret at all:
    // its value is shown in the settings UI, handed back in plaintext by the
    // variables API, and never registered for log masking — so a token that
    // lives there is printed verbatim the first time anything echoes its
    // environment. Offering `|| vars.NAME` for one would tell users that
    // keeping it there works, which is exactly the problem: it does work.
    for secret in &job.secrets {
        env.insert(secret.clone(), format!("${{{{ secrets.{secret} }}}}"));
    }
    // Configuration is different: nothing is exposed by keeping a registry
    // username in plain Variables, and plenty of users do, so `||` takes
    // whichever context has the value.
    for name in &job.variables {
        env.insert(
            name.clone(),
            format!("${{{{ secrets.{name} || vars.{name} }}}}"),
        );
    }

    // A job-level block replaces the workflow-level one rather than adding to
    // it, so the extra scopes have to be spelled out alongside the base ones
    let permissions = (!job.permissions.is_empty()).then(|| {
        let mut permissions = base_permissions();
        permissions.extend(job.permissions.iter().cloned());
        permissions
    });

    GitHubJob {
        name: job
            .matrix
            .as_ref()
            .map(|_| format!("{} (${{{{ matrix.version }}}})", job.name)),
        runs_on: match job.runs_on {
            RunnerOs::Linux => "ubuntu-latest",
            RunnerOs::Windows => "windows-latest",
        }
        .to_string(),
        strategy: job.matrix.as_ref().map(|entries| GitHubStrategy {
            fail_fast: false,
            matrix: GitHubMatrix {
                include: entries
                    .iter()
                    .map(|e| GitHubMatrixInclude {
                        version: e.version.clone(),
                        shell: e.shell.expr(),
                    })
                    .collect(),
            },
        }),
        // Generated commands are POSIX shell; windows-latest ships Git Bash.
        // A job with a dev shell needs bash by name: a step in a job
        // container runs under `sh` otherwise, on GitHub and act_runner
        // alike, and only bash reads the BASH_ENV file holding the shell.
        defaults: (job.runs_on == RunnerOs::Windows || job.uses_shell()).then(|| GitHubDefaults {
            run: GitHubRunDefaults {
                shell: "bash".to_string(),
            },
        }),
        container,
        permissions,
        env: (!env.is_empty()).then_some(env),
        steps,
        needs: (!job.needs.is_empty()).then(|| job.needs.clone()),
        timeout_minutes: job.timeout_minutes,
        // A tags-only job must not run on branch pushes or PRs, so unless
        // the workflow's own triggers already see to that, it says so itself
        if_expr: (job.tags_only && gate == TagGate::Job)
            .then(|| "startsWith(github.ref, 'refs/tags/v')".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Job, MatrixEntry, Shell, Stage, Step};

    #[test]
    fn test_job_keys_are_rule_ids() {
        let workflow = lower_github(
            &[Job::new("rust-test", "Cargo test", Stage::Test)],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        assert!(workflow.jobs.contains_key("rust-test"));
    }

    /// The token reaches the step that pushes and no other, and git gets it
    /// from the credential helper
    #[test]
    fn test_only_the_push_step_gets_the_token() {
        for platform in [Platform::GitHub, Platform::Gitea] {
            let job = Job::new("vhs", "VHS", Stage::Deploy)
                .with_shell(Shell::new(&["vhs"]))
                .with_permission("contents", "write")
                .with_steps(vec![
                    Step::checkout(),
                    Step::run("Record", "vhs demo.tape"),
                    Step::push("Commit", "git push"),
                ]);
            let workflow = lower_github(&[job], WorkflowKind::Release, platform);
            let job = &workflow.jobs["vhs"];
            assert_eq!(job.permissions.as_ref().unwrap()["contents"], "write");
            assert!(!job.env.as_ref().unwrap().contains_key("GITHUB_TOKEN"));
            let (push, others) = job.steps.split_last().unwrap();
            assert!(others.iter().all(|step| step.env.is_none()));
            let env = push.env.as_ref().unwrap();
            assert_eq!(env["GITHUB_TOKEN"], "${{ secrets.GITHUB_TOKEN }}");

            let output = std::process::Command::new("sh")
                .args(["-c", "printf 'protocol=https\nhost=example.com\n\n' | git credential fill"])
                .envs(env)
                .env("GITHUB_TOKEN", "t0ken")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            let filled = String::from_utf8(output.stdout).unwrap();
            assert!(filled.contains("username=x-access-token\npassword=t0ken\n"), "{filled}");
        }
    }

    #[test]
    fn test_diff_base_reaches_only_the_job_that_asks() {
        let workflow = lower_github(
            &[
                Job::new("a", "A", Stage::Lint).with_diff_base(),
                Job::new("b", "B", Stage::Lint),
            ],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        assert_eq!(
            workflow.jobs["a"].env.as_ref().unwrap()["CIBOX_DIFF_BASE"],
            "${{ github.base_ref && format('origin/{0}', github.base_ref) || github.event.before }}"
        );
        assert!(workflow.jobs["b"].env.is_none());
    }

    #[test]
    fn test_checkout_full_history() {
        let workflow = lower_github(
            &[Job::new("gitleaks", "Gitleaks", Stage::Security)
                .with_steps(vec![Step::checkout_full_history()])],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        let step = &workflow.jobs["gitleaks"].steps[0];
        assert_eq!(step.uses.as_deref(), Some("actions/checkout@v4"));
        assert_eq!(
            step.with.as_ref().unwrap()["fetch-depth"],
            serde_yaml::Value::Number(0.into())
        );
    }

    #[test]
    fn test_checkout_submodules() {
        for (submodules, expected) in [(false, None), (true, Some("recursive"))] {
            let checkout = Step::Checkout {
                full_history: false,
                submodules,
            };
            let workflow = lower_github(
                &[Job::new("a", "A", Stage::Test).with_steps(vec![checkout])],
                WorkflowKind::Ci,
                Platform::GitHub,
            );
            let with = workflow.jobs["a"].steps[0].with.as_ref().unwrap();
            assert_eq!(with.get("submodules").and_then(|v| v.as_str()), expected);
        }
    }

    /// What `ci.yml` says about superseded runs, as GitHub would read it
    fn concurrency_of(jobs: &[Job], kind: WorkflowKind, platform: Platform) -> serde_yaml::Value {
        let yaml = serde_yaml::to_string(&lower_github(jobs, kind, platform)).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        doc.get("concurrency")
            .cloned()
            .unwrap_or(serde_yaml::Value::Null)
    }

    #[test]
    fn test_ci_cancels_superseded_pull_request_runs_only() {
        let jobs = [Job::new("rust-test", "Cargo test", Stage::Test)];
        // Gitea reads the same key, so it gets the same block
        for platform in [Platform::GitHub, Platform::Gitea] {
            let concurrency = concurrency_of(&jobs, WorkflowKind::Ci, platform);
            assert_eq!(
                concurrency["cancel-in-progress"],
                serde_yaml::Value::Bool(true)
            );
            let group = concurrency["group"].as_str().unwrap();
            // One group per pull request, so a push to it replaces its run...
            assert!(
                group.contains("github.event.pull_request.number"),
                "{group}"
            );
            // ...and a group of its own for every other run: grouped by ref,
            // pushes to the default branch would cancel or queue each other
            assert!(
                group.ends_with("|| github.run_id }}"),
                "a run that is not a pull request's has to be alone in its group: {group}"
            );
            assert!(!group.contains("github.ref"), "{group}");
            // Two workflows in one repository must not share groups
            assert!(group.starts_with("${{ github.workflow }}-"), "{group}");
        }
    }

    #[test]
    fn test_release_runs_are_never_cancelled() {
        let jobs = [Job::new("rust-release", "Cargo publish", Stage::Deploy).tags_only()];
        for platform in [Platform::GitHub, Platform::Gitea] {
            // A cancelled `cargo publish` or `docker push` is worse than a
            // slow one, so release.yml joins no group at all
            assert_eq!(
                concurrency_of(&jobs, WorkflowKind::Release, platform),
                serde_yaml::Value::Null
            );
        }
    }

    #[test]
    fn test_checkout_does_not_persist_credentials() {
        let workflow = lower_github(
            &[
                Job::new("rust-test", "Cargo test", Stage::Test).with_steps(vec![Step::checkout()]),
                Job::new("gitleaks", "Gitleaks", Stage::Security)
                    .with_steps(vec![Step::checkout_full_history()]),
            ],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        for id in ["rust-test", "gitleaks"] {
            let with = workflow.jobs[id].steps[0].with.as_ref().unwrap();
            assert_eq!(
                with["persist-credentials"],
                serde_yaml::Value::Bool(false),
                "{id} keeps the token in .git/config"
            );
        }
    }

    #[test]
    fn test_container_and_docker() {
        let workflow = lower_github(
            &[
                Job::new("rust-test", "Cargo test", Stage::Test).with_image("rust:1.80"),
                Job::new("docker-build", "Docker build", Stage::Build)
                    .with_image("ignored")
                    .with_docker(),
            ],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        assert_eq!(
            workflow.jobs["rust-test"].container,
            Some(GitHubContainer::Image("rust:1.80".to_string()))
        );
        assert_eq!(workflow.jobs["docker-build"].container, None);
    }

    /// The workspace is the runner user's and container steps run as root,
    /// so without the exception git — and `go build`, which asks it for the
    /// VCS stamp — refuses the checkout as "dubious ownership"
    #[test]
    fn test_container_jobs_trust_the_checkout() {
        let entries = vec![MatrixEntry {
            version: "1.24".to_string(),
            shell: Shell::new(&["go_1_26"]),
        }];
        let workflow = lower_github(
            &[
                Job::new("go-build", "Go build", Stage::Build)
                    .with_image("golang:1")
                    .with_steps(vec![Step::checkout(), Step::run("Build", "go build ./...")]),
                Job::new("go-test", "Go test", Stage::Test)
                    .with_matrix(entries)
                    .with_steps(vec![Step::checkout(), Step::run("Test", "go test ./...")]),
                Job::new("docker-release", "Docker push", Stage::Deploy)
                    .with_image("ignored")
                    .with_docker()
                    .with_steps(vec![Step::checkout(), Step::run("Push", "docker push x")]),
            ],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        for id in ["go-build", "go-test"] {
            let steps = &workflow.jobs[id].steps;
            assert_eq!(
                steps[0].uses.as_deref(),
                Some("actions/checkout@v4"),
                "{id}"
            );
            // Straight after the checkout, before anything that runs git
            let run = steps[1].run.as_deref().unwrap();
            assert!(
                run.contains("git config --global --add safe.directory \"$GITHUB_WORKSPACE\""),
                "{id}: {run}"
            );
        }
        // On the host the runner user owns its own workspace
        let host_runs: Vec<&str> = workflow.jobs["docker-release"]
            .steps
            .iter()
            .filter_map(|s| s.run.as_deref())
            .collect();
        assert!(
            !host_runs.iter().any(|r| r.contains("safe.directory")),
            "{host_runs:?}"
        );
    }

    fn node_setup_count(workflow: &GitHubWorkflow, id: &str) -> usize {
        workflow.jobs[id]
            .steps
            .iter()
            .filter(|s| s.run.as_deref() == Some(NODE_SETUP))
            .count()
    }

    /// act_runner runs JavaScript actions with the job container's node, so
    /// a Gitea job in an upstream image, which has none, has to install it
    /// before the checkout
    #[test]
    fn test_gitea_jobs_in_upstream_images_set_up_node_before_checkout() {
        let jobs = [
            Job::new("aur-release", "AUR publish", Stage::Deploy)
                .with_image("archlinux:base-devel")
                .with_steps(vec![Step::checkout(), Step::run("Push", "git push")]),
            Job::new("android-build", "Android APK", Stage::Build)
                .with_image("buildpack-deps:stable")
                .with_cache("android-build-cache", vec![".gradle-home/".to_string()])
                .with_steps(vec![Step::checkout(), Step::run("Build", "./gradlew build")]),
        ];
        let gitea = lower_github(&jobs, WorkflowKind::Ci, Platform::Gitea);
        for id in ["aur-release", "android-build"] {
            let steps = &gitea.jobs[id].steps;
            assert_eq!(steps[0].run.as_deref(), Some(NODE_SETUP), "{id}");
            assert_eq!(
                steps[1].uses.as_deref(),
                Some("actions/checkout@v4"),
                "{id}"
            );
            assert_eq!(node_setup_count(&gitea, id), 1, "{id}");
        }

        // GitHub's runner brings its own node
        let github = lower_github(&jobs, WorkflowKind::Ci, Platform::GitHub);
        for id in ["aur-release", "android-build"] {
            assert_eq!(node_setup_count(&github, id), 0, "{id}");
        }
    }

    #[test]
    fn test_gitea_jobs_that_have_node_are_left_alone() {
        let matrix = vec![
            MatrixEntry {
                version: "22".to_string(),
                shell: Shell::new(&["nodejs_22"]),
            },
            MatrixEntry {
                version: "24".to_string(),
                shell: Shell::new(&["nodejs_24"]),
            },
        ];
        let gitea = lower_github(
            &[
                // The cibox image ships node, whatever the job's shell holds
                Job::new("rust-test", "Cargo test", Stage::Test)
                    .with_shell(Shell::new(&["rustup"]))
                    .with_steps(vec![Step::checkout()]),
                Job::new("node-test", "Node test", Stage::Test)
                    .with_matrix(matrix)
                    .with_steps(vec![Step::checkout()]),
                // docker:dind gets node from its own package manager
                Job::new("docker-release", "Docker push", Stage::Deploy)
                    .with_docker()
                    .with_steps(vec![Step::checkout()]),
                Job::new("docker-release-windows", "Docker push", Stage::Deploy)
                    .on_windows()
                    .with_steps(vec![Step::checkout()]),
                // No action to run
                Job::new("shell-only", "Shell", Stage::Test)
                    .with_image("archlinux:base-devel")
                    .with_steps(vec![Step::run("Hello", "echo hello")]),
            ],
            WorkflowKind::Ci,
            Platform::Gitea,
        );
        for id in [
            "rust-test",
            "node-test",
            "docker-release",
            "docker-release-windows",
            "shell-only",
        ] {
            assert_eq!(node_setup_count(&gitea, id), 0, "{id}");
        }
    }

    /// A job with a dev shell runs in the cibox image, names its shell in
    /// `CIBOX_SHELL`, and builds it once, after the checkout: the shell may
    /// read files from the repository. The same on GitHub and Gitea.
    #[test]
    fn test_shell_job_builds_its_shell_after_the_checkout() {
        let jobs = [Job::new("rust-test", "Cargo test", Stage::Test)
            .with_shell(Shell::new(&["rustup", "pkg-config"]).with_env("RUSTUP_TOOLCHAIN", "stable"))
            .with_cache("rust-cache", vec!["target/".to_string()])
            .with_env("CARGO_HOME", ".cargo-home")
            .with_steps(vec![
                Step::checkout(),
                Step::run("Install Rust", "rustup toolchain install"),
                Step::run("Run tests", "cargo test"),
            ])];
        for platform in [Platform::GitHub, Platform::Gitea] {
            let workflow = lower_github(&jobs, WorkflowKind::Ci, platform);
            let job = &workflow.jobs["rust-test"];
            assert_eq!(
                job.container,
                Some(GitHubContainer::Image(crate::ir::CIBOX_IMAGE.to_string())),
                "{platform:?}"
            );
            assert_eq!(
                step_names(&workflow, "rust-test"),
                [
                    "Checkout code",
                    "Trust the checkout",
                    "Set up environment",
                    "Cache",
                    "Install Rust",
                    "Run tests",
                ],
                "{platform:?}"
            );
            assert_eq!(job.steps[2].run.as_deref(), Some("cibox-env"));
            let env = job.env.as_ref().unwrap();
            assert_eq!(
                env["CIBOX_SHELL"],
                "mkShell { packages = [ rustup pkg-config ]; RUSTUP_TOOLCHAIN = \"stable\"; }"
            );
            assert_eq!(env["CARGO_HOME"], ".cargo-home");
        }
    }

    /// A step in a job container runs under `sh` unless the job says
    /// otherwise, and `sh` never reads the BASH_ENV file the shell is
    /// loaded from: without `shell: bash` every step would run outside it
    #[test]
    fn test_shell_jobs_run_their_steps_in_bash() {
        let matrix = vec![MatrixEntry {
            version: "1.26".to_string(),
            shell: Shell::new(&["go_1_26"]),
        }];
        let jobs = [
            Job::new("go-build", "Go build", Stage::Build)
                .with_shell(Shell::new(&["go"]))
                .with_steps(vec![Step::checkout()]),
            Job::new("go-test", "Go test", Stage::Test)
                .with_matrix(matrix)
                .with_steps(vec![Step::checkout()]),
            Job::new("aur-release", "AUR publish", Stage::Deploy)
                .with_image("archlinux:base-devel")
                .with_steps(vec![Step::checkout()]),
            Job::new("docker-build", "Docker build", Stage::Build)
                .with_docker()
                .with_steps(vec![Step::checkout()]),
        ];
        for platform in [Platform::GitHub, Platform::Gitea] {
            let workflow = lower_github(&jobs, WorkflowKind::Ci, platform);
            for id in ["go-build", "go-test"] {
                let defaults = workflow.jobs[id].defaults.as_ref();
                assert_eq!(
                    defaults.map(|d| d.run.shell.as_str()),
                    Some("bash"),
                    "{platform:?} {id}"
                );
            }
            // Jobs on the tools of their image have no shell to load
            for id in ["aur-release", "docker-build"] {
                let job = &workflow.jobs[id];
                assert_eq!(job.defaults, None, "{platform:?} {id}");
                assert!(
                    !step_names(&workflow, id).contains(&"Set up environment".to_string()),
                    "{platform:?} {id}"
                );
                let has_shell = job.env.as_ref().is_some_and(|e| e.contains_key("CIBOX_SHELL"));
                assert!(!has_shell, "{platform:?} {id}");
            }
        }
    }

    /// A job that checks nothing out still builds its shell before the
    /// first command that needs it, and only once
    #[test]
    fn test_shell_is_built_before_the_first_command() {
        let workflow = lower_github(
            &[Job::new("lint", "Lint", Stage::Lint)
                .with_shell(Shell::new(&["shellcheck"]))
                .with_steps(vec![
                    Step::run("First", "shellcheck a.sh"),
                    Step::checkout(),
                    Step::run("Second", "shellcheck b.sh"),
                ])],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        assert_eq!(
            step_names(&workflow, "lint"),
            [
                "Set up environment",
                "First",
                "Checkout code",
                "Trust the checkout",
                "Second",
            ]
        );
    }

    fn step_names(workflow: &GitHubWorkflow, id: &str) -> Vec<String> {
        workflow.jobs[id]
            .steps
            .iter()
            .map(|s| s.name.clone())
            .collect()
    }

    /// act_runner puts docker jobs in a job container too, of whatever image
    /// the runner's label names, so cibox picks one with docker and buildx
    /// and the job starts its own daemon there before anything else
    #[test]
    fn test_gitea_docker_jobs_run_their_own_daemon() {
        let jobs = [
            Job::new("docker-build", "Docker build", Stage::Build)
                .with_docker()
                .with_steps(vec![Step::checkout(), Step::run("Build", "docker build .")]),
            Job::new("docker-release-windows", "Docker push", Stage::Deploy)
                .with_docker()
                .on_windows()
                .with_steps(vec![Step::checkout()]),
            Job::new("rust-test", "Cargo test", Stage::Test)
                .with_image("rust:latest")
                .with_steps(vec![Step::checkout()]),
        ];
        let gitea = lower_github(&jobs, WorkflowKind::Ci, Platform::Gitea);
        let build = &gitea.jobs["docker-build"];
        assert_eq!(
            build.container,
            Some(GitHubContainer::Spec {
                image: "docker:dind".to_string(),
                options: "--privileged".to_string(),
            })
        );
        assert_eq!(
            step_names(&gitea, "docker-build"),
            [
                "Set up job tools",
                "Start Docker",
                "Checkout code",
                "Trust the checkout",
                "Build"
            ]
        );
        assert_eq!(build.steps[0].run.as_deref(), Some(DIND_TOOLS));
        assert_eq!(build.steps[1].run.as_deref(), Some(DOCKERD_START));
        // The glibc node tarball wouldn't run on Alpine
        assert_eq!(node_setup_count(&gitea, "docker-build"), 0);

        // A Windows runner has docker of its own, and a job that runs no
        // docker needs no daemon
        assert_eq!(gitea.jobs["docker-release-windows"].container, None);
        for id in ["docker-release-windows", "rust-test"] {
            assert!(
                !step_names(&gitea, id).iter().any(|s| s == "Start Docker"),
                "{id}"
            );
        }

        // GitHub runs docker jobs on the runner host itself
        let github = lower_github(&jobs, WorkflowKind::Ci, Platform::GitHub);
        assert_eq!(github.jobs["docker-build"].container, None);
        assert_eq!(
            step_names(&github, "docker-build"),
            ["Checkout code", "Build"]
        );
    }

    #[test]
    fn test_dind_container_serializes_in_the_long_form() {
        let gitea = lower_github(
            &[Job::new("docker-build", "Docker build", Stage::Build).with_docker()],
            WorkflowKind::Ci,
            Platform::Gitea,
        );
        let yaml = serde_yaml::to_string(&gitea.jobs["docker-build"]).unwrap();
        assert!(
            yaml.contains("container:\n  image: docker:dind\n  options: --privileged\n"),
            "{yaml}"
        );
        // And reads back the same, as merging does
        let job: GitHubJob = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(job, gitea.jobs["docker-build"]);
    }

    /// A stand-in for the job container: a cgroup root and a log path of the
    /// test's own, stub `dockerd` and `docker`, and the real tools the step
    /// needs
    struct DockerdStart {
        dir: tempfile::TempDir,
    }

    impl DockerdStart {
        fn new(dockerd: &str, docker: &str, subtree_control: &str) -> Self {
            use std::fs;
            use std::os::unix::fs::PermissionsExt;
            use std::process::Command;

            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            let cgroup = dir.path().join("cgroup");
            fs::create_dir_all(&bin).unwrap();
            fs::create_dir_all(&cgroup).unwrap();
            fs::write(cgroup.join("cgroup.controllers"), "cpuset cpu pids\n").unwrap();
            fs::write(cgroup.join("cgroup.subtree_control"), subtree_control).unwrap();
            fs::write(cgroup.join("cgroup.procs"), "1\n7\n").unwrap();
            fs::write(dir.path().join("github_env"), "").unwrap();
            for (name, script) in [("dockerd", dockerd), ("docker", docker)] {
                let path = bin.join(name);
                let script = script.replace("{dir}", dir.path().to_str().unwrap());
                fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            for tool in ["cat", "sed", "mkdir", "sleep", "nohup", "sh"] {
                let found = Command::new("sh")
                    .args(["-c", &format!("command -v {tool}")])
                    .output()
                    .unwrap();
                let target = String::from_utf8(found.stdout).unwrap();
                std::os::unix::fs::symlink(target.trim(), bin.join(tool)).unwrap();
            }
            DockerdStart { dir }
        }

        fn path(&self, name: &str) -> std::path::PathBuf {
            self.dir.path().join(name)
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.path(name)).unwrap_or_default()
        }

        /// Runs the step as act_runner does in an image without bash
        fn run(&self) -> std::process::Output {
            let script = DOCKERD_START
                .replace("/sys/fs/cgroup", self.path("cgroup").to_str().unwrap())
                .replace(
                    "/var/log/dockerd.log",
                    self.path("dockerd.log").to_str().unwrap(),
                );
            std::process::Command::new("sh")
                .args(["-ec", &script])
                .env("PATH", self.path("bin"))
                .env("GITHUB_ENV", self.path("github_env"))
                .output()
                .unwrap()
        }
    }

    #[test]
    fn test_dockerd_start_delegates_cgroups_and_waits_for_its_own_daemon() {
        // The daemon answers on the second try; it records its pid so the
        // test can stop it
        let start = DockerdStart::new(
            "echo \"$@\" > {dir}/dockerd.args; echo $$ > {dir}/dockerd.pid; exec sleep 30",
            "n=$(cat {dir}/docker.count 2>/dev/null || echo 0); echo $((n + 1)) > {dir}/docker.count; \
             echo \"$@\" >> {dir}/docker.log; [ \"$n\" -ge 1 ]",
            "",
        );
        let output = start.run();
        let _ = std::process::Command::new("kill")
            .arg(start.read("dockerd.pid").trim())
            .status();
        assert!(output.status.success(), "{output:?}");

        // Every process moved out of the root, which then delegates every
        // controller it has
        assert!(start.path("cgroup/init/cgroup.procs").is_file());
        assert_eq!(
            start.read("cgroup/cgroup.subtree_control"),
            "+cpuset +cpu +pids\n"
        );

        // Its own socket, never the host's, for the daemon and every client
        let socket = "--host=unix:///var/run/cibox-docker.sock";
        assert_eq!(start.read("dockerd.args").trim(), socket);
        let polls = start.read("docker.log");
        assert_eq!(polls.lines().count(), 2, "{polls}");
        assert!(polls.lines().all(|l| l.starts_with(socket)), "{polls}");
        assert_eq!(
            start.read("github_env"),
            "DOCKER_HOST=unix:///var/run/cibox-docker.sock\n"
        );
    }

    #[test]
    fn test_dockerd_start_fails_with_the_daemon_log_when_it_exits() {
        // An unprivileged container: dockerd gives up straight away. The
        // controllers are already delegated, so the cgroups are left alone.
        let start = DockerdStart::new(
            "echo \"failed to start daemon: operation not permitted\" >&2; exit 1",
            "exit 1",
            "+pids\n",
        );
        let output = start.run();
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("operation not permitted"), "{stderr}");
        assert!(stderr.contains("container.privileged"), "{stderr}");
        assert!(!start.path("cgroup/init").exists());
        assert_eq!(start.read("cgroup/cgroup.subtree_control"), "+pids\n");
        assert_eq!(start.read("github_env"), "");
    }

    /// Run the setup step with stub `curl`, `uname` and `node`-less PATH, and
    /// check the version it resolves and the tarball it verifies
    #[test]
    fn test_node_setup_picks_the_newest_lts_and_verifies_it() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let log = dir.path().join("curl.log");
        let index = "version\tdate\tfiles\tnpm\tv8\tuv\tzlib\topenssl\tmodules\tlts\tsecurity\n\
                     v27.0.0\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n\
                     v26.13.1\t-\t-\t-\t-\t-\t-\t-\t-\tLyra\t-\n\
                     v24.9.0\t-\t-\t-\t-\t-\t-\t-\t-\tKrypton\t-\n";
        fs::write(dir.path().join("index.tab"), index).unwrap();
        // curl serves index.tab and a SHASUMS256.txt that no tarball matches,
        // so the step has to stop at the checksum, before touching /usr/local
        let curl = format!(
            "#!/bin/sh\necho \"$@\" >> {log}\n\
             case \"$2\" in\n\
             */index.tab) cat {dir}/index.tab ;;\n\
             */SHASUMS256.txt) echo \"{zeros}  node-v26.13.1-linux-x64.tar.gz\" ;;\n\
             *) echo tarball > \"$4\" ;;\n\
             esac\n",
            log = log.display(),
            dir = dir.path().display(),
            zeros = "0".repeat(64),
        );
        let stubs = [
            ("curl", curl.as_str()),
            ("uname", "#!/bin/sh\necho x86_64\n"),
        ];
        for (name, script) in stubs {
            let path = bin.join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The real tools the step needs, without whatever node the host has
        for tool in ["awk", "grep", "sha256sum", "cat", "sh", "bash"] {
            let found = Command::new("sh")
                .args(["-c", &format!("command -v {tool}")])
                .output()
                .unwrap();
            let target = String::from_utf8(found.stdout).unwrap();
            std::os::unix::fs::symlink(target.trim(), bin.join(tool)).unwrap();
        }

        for shell in [&["-e"][..], &["-eo", "pipefail"][..]] {
            fs::write(&log, "").unwrap();
            let output = Command::new("bash")
                .args(shell)
                .args(["-c", NODE_SETUP])
                .env("PATH", &bin)
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "{shell:?}: a bad checksum must fail the step"
            );
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains("did NOT match"), "{shell:?}: {stderr}");
            let requested = fs::read_to_string(&log).unwrap();
            assert!(
                requested
                    .contains("https://nodejs.org/dist/v26.13.1/node-v26.13.1-linux-x64.tar.gz"),
                "{shell:?}: {requested}"
            );
        }
        let _ = fs::remove_file("/tmp/node-v26.13.1-linux-x64.tar.gz");
    }

    #[test]
    fn test_secrets_become_job_env() {
        let workflow = lower_github(
            &[Job::new("docker-release", "Docker push", Stage::Deploy)
                .with_secrets(vec![
                    "DOCKER_PASSWORD".to_string(),
                    "GITHUB_TOKEN".to_string(),
                ])
                .with_variables(vec!["DOCKER_USERNAME".to_string()])],
            WorkflowKind::Release,
            Platform::GitHub,
        );
        let env = workflow.jobs["docker-release"].env.as_ref().unwrap();
        // A credential comes from the secrets context and nowhere else
        assert_eq!(env["DOCKER_PASSWORD"], "${{ secrets.DOCKER_PASSWORD }}");
        assert_eq!(env["GITHUB_TOKEN"], "${{ secrets.GITHUB_TOKEN }}");
        // Configuration may come from either store
        assert_eq!(
            env["DOCKER_USERNAME"],
            "${{ secrets.DOCKER_USERNAME || vars.DOCKER_USERNAME }}"
        );
    }

    /// Nothing a rule declares as a credential may be given a `vars`
    /// fallback, on any workflow, for any rule: Variables are readable and
    /// unmasked, so the fallback would make storing a token there work.
    #[test]
    fn test_no_credential_reads_from_the_variables_context() {
        let facts = crate::detection::ProjectFacts::default();
        let config = crate::config::CiboxConfig::default();
        let jobs: Vec<Job> = crate::rules::resolve(&facts, &config)
            .into_iter()
            .flat_map(|r| r.jobs)
            .collect();

        let mut checked = 0;
        for kind in [WorkflowKind::Ci, WorkflowKind::Release] {
            for (id, lowered) in lower_github(&jobs, kind, Platform::GitHub).jobs {
                let job = jobs.iter().find(|j| j.id == id).unwrap();
                let env = lowered.env.unwrap_or_default();
                for secret in &job.secrets {
                    assert_eq!(
                        env[secret],
                        format!("${{{{ secrets.{secret} }}}}"),
                        "{id} reads the credential {secret} from somewhere other than Secrets"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 0, "no job declared a credential to check");
    }

    #[test]
    fn test_release_workflow_triggers_on_tags_only() {
        let workflow = lower_github(
            &[Job::new("rust-release", "Cargo publish", Stage::Deploy).tags_only()],
            WorkflowKind::Release,
            Platform::GitHub,
        );
        let triggers = &workflow.on;
        assert_eq!(workflow.name, "Release");
        assert_eq!(triggers["push"].tags, Some(vec!["v*".to_string()]));
        assert_eq!(triggers["push"].branches, None);
        assert!(!triggers.contains_key("pull_request"));
        // No per-job guard needed in a tag-gated workflow
        assert_eq!(workflow.jobs["rust-release"].if_expr, None);
    }

    #[test]
    fn test_tags_only_job_in_ci_workflow_gets_if_guard() {
        let workflow = lower_github(
            &[Job::new("rust-release", "Cargo publish", Stage::Deploy).tags_only()],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        assert_eq!(
            workflow.jobs["rust-release"].if_expr.as_deref(),
            Some("startsWith(github.ref, 'refs/tags/v')")
        );
    }

    /// The canonical release triggers, as `tag_gate` sees them coming back
    /// off disk
    fn triggers(yaml: &str) -> serde_yaml::Value {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn test_only_a_v_tag_push_gates_the_workflow() {
        // What cibox writes for a release workflow, in both tag spellings
        for gated in [
            "push:\n  tags:\n  - v*\n",
            "push:\n  tags: [v*]\n",
            "push:\n  tags: [v*, v?.?.?]\n",
            "push:\n  tags: v*\n",
        ] {
            assert_eq!(tag_gate(&triggers(gated)), TagGate::Workflow, "{gated}");
        }

        for open in [
            // Any trigger that is not a tag push can fire on a branch
            "pull_request:\n",
            "push: null\n",
            "[push]\n",
            "push\n",
            "workflow_dispatch:\n",
            "push:\n  branches: [main]\n",
            "schedule:\n- cron: 0 0 * * *\n",
            // ...including one sitting next to the tag push
            "push:\n  tags: [v*]\npull_request:\n",
            "workflow_dispatch:\npush:\n  tags: [v*]\n",
            // GitHub ORs the two filters, so branch pushes fire this too
            "push:\n  branches: [main]\n  tags: [v*]\n",
            // Tags that are not version tags
            "push:\n  tags: ['*']\n",
            "push:\n  tags: [v*, nightly]\n",
            "push:\n  tags: []\n",
            "push:\n  tags-ignore: [draft*]\n",
        ] {
            assert_eq!(tag_gate(&triggers(open)), TagGate::Job, "{open}");
        }
    }

    #[test]
    fn test_tags_only_job_gated_by_the_job_when_the_workflow_does_not() {
        // A release workflow whose triggers were changed: the file no longer
        // gates the job, so the job has to
        let workflow = lower_github_gated(
            &[Job::new("rust-release", "Cargo publish", Stage::Deploy).tags_only()],
            WorkflowKind::Release,
            TagGate::Job,
            Platform::GitHub,
        );
        assert_eq!(
            workflow.jobs["rust-release"].if_expr.as_deref(),
            Some("startsWith(github.ref, 'refs/tags/v')")
        );
        // Jobs that run on every push are not gated either way
        let workflow = lower_github_gated(
            &[Job::new("rust-test", "Cargo test", Stage::Test)],
            WorkflowKind::Ci,
            TagGate::Job,
            Platform::GitHub,
        );
        assert_eq!(workflow.jobs["rust-test"].if_expr, None);
    }

    #[test]
    fn test_windows_job_runs_on_windows_with_bash() {
        let workflow = lower_github(
            &[
                Job::new("docker-release-windows", "Docker push (windows)", Stage::Deploy)
                    .on_windows(),
                Job::new("docker-release-linux", "Docker push (linux)", Stage::Deploy),
            ],
            WorkflowKind::Release,
            Platform::GitHub,
        );
        let windows = &workflow.jobs["docker-release-windows"];
        assert_eq!(windows.runs_on, "windows-latest");
        assert_eq!(windows.defaults.as_ref().unwrap().run.shell, "bash");
        let linux = &workflow.jobs["docker-release-linux"];
        assert_eq!(linux.runs_on, "ubuntu-latest");
        assert_eq!(linux.defaults, None);
    }

    #[test]
    fn test_workflow_token_is_read_only_by_default() {
        for kind in [WorkflowKind::Ci, WorkflowKind::Release] {
            let workflow = lower_github(
                &[Job::new("rust-test", "Cargo test", Stage::Test)],
                kind,
                Platform::GitHub,
            );
            assert_eq!(workflow.permissions["contents"], "read", "{kind:?}");
            // Nothing declared, so the job inherits the workflow scopes
            assert_eq!(workflow.jobs["rust-test"].permissions, None, "{kind:?}");
        }
    }

    #[test]
    fn test_declared_permissions_are_added_to_the_base_scopes() {
        let workflow = lower_github(
            &[Job::new("docker-release", "Docker push", Stage::Deploy)
                .with_permission("packages", "write")],
            WorkflowKind::Release,
            Platform::GitHub,
        );
        let permissions = workflow.jobs["docker-release"]
            .permissions
            .as_ref()
            .unwrap();
        assert_eq!(permissions["packages"], "write");
        // A job-level block overrides the workflow one outright, so checkout
        // would break without the base scope repeated here
        assert_eq!(permissions["contents"], "read");
    }

    #[test]
    fn test_matrix_job() {
        let entries = vec![
            MatrixEntry {
                version: "1.85".to_string(),
                shell: Shell::new(&["rustup"]).with_env("RUSTUP_TOOLCHAIN", "1.85"),
            },
            MatrixEntry {
                version: "nightly".to_string(),
                shell: Shell::new(&["rustup"]).with_env("RUSTUP_TOOLCHAIN", "nightly"),
            },
        ];
        let workflow = lower_github(
            &[Job::new("rust-test", "Cargo test", Stage::Test)
                .with_steps(vec![Step::checkout(), Step::run("Run tests", "cargo test")])
                .with_cache("rust-cache", vec!["target/".to_string()])
                .with_matrix(entries)],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        let job = &workflow.jobs["rust-test"];
        assert_eq!(
            job.name.as_deref(),
            Some("Cargo test (${{ matrix.version }})")
        );
        // Every leg runs in the same image and takes its shell from the
        // matrix
        assert_eq!(
            job.container,
            Some(GitHubContainer::Image(crate::ir::CIBOX_IMAGE.to_string()))
        );
        assert_eq!(job.env.as_ref().unwrap()["CIBOX_SHELL"], "${{ matrix.shell }}");
        let strategy = job.strategy.as_ref().unwrap();
        assert!(!strategy.fail_fast);
        assert_eq!(strategy.matrix.include.len(), 2);
        assert_eq!(
            strategy.matrix.include[1].shell,
            "mkShell { packages = [ rustup ]; RUSTUP_TOOLCHAIN = \"nightly\"; }"
        );
        // Each leg caches under its own key
        let cache = job
            .steps
            .iter()
            .find(|s| s.uses.as_deref() == Some("actions/cache@v4"))
            .unwrap();
        let with = cache.with.as_ref().unwrap();
        assert_eq!(
            with["key"],
            serde_yaml::Value::String(
                "rust-cache-${{ matrix.version }}-run${{ github.run_id }}".to_string()
            )
        );
        assert_eq!(
            with["restore-keys"],
            serde_yaml::Value::String("rust-cache-${{ matrix.version }}-run".to_string())
        );
    }

    #[test]
    fn test_non_matrix_job_has_no_strategy_or_name() {
        let workflow = lower_github(
            &[Job::new("rust-test", "Cargo test", Stage::Test).with_image("rust:latest")],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        let yaml = serde_yaml::to_string(&workflow).unwrap();
        assert!(!yaml.contains("strategy"), "{yaml}");
        assert!(!yaml.contains("fail-fast"), "{yaml}");
        assert_eq!(workflow.jobs["rust-test"].name, None);
    }

    #[test]
    fn test_cache_lowered_after_checkout() {
        let workflow = lower_github(
            &[Job::new("rust-test", "Cargo test", Stage::Test)
                .with_steps(vec![Step::checkout(), Step::run("Run tests", "cargo test")])
                .with_cache("rust-cache", vec!["target/".to_string()])],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        let steps = &workflow.jobs["rust-test"].steps;
        assert_eq!(steps[1].uses.as_deref(), Some("actions/cache@v4"));
    }

    /// actions/cache never overwrites an entry and skips the save on an
    /// exact-key hit, so a constant key would freeze the cache at its first
    /// run. Every run has to save under its own key and restore by prefix.
    #[test]
    fn test_cache_saved_per_run_and_restored_by_prefix() {
        let workflow = lower_github(
            &[Job::new("rust-test", "Cargo test", Stage::Test)
                .with_steps(vec![Step::checkout(), Step::run("Run tests", "cargo test")])
                .with_cache("rust-cache", vec!["target/".to_string()])],
            WorkflowKind::Ci,
            Platform::GitHub,
        );
        let with = workflow.jobs["rust-test"].steps[1].with.as_ref().unwrap();
        let key = with["key"].as_str().unwrap();
        let restore = with["restore-keys"].as_str().unwrap();
        assert_eq!(key, "rust-cache-run${{ github.run_id }}");
        assert_eq!(restore, "rust-cache-run");
        assert!(key.starts_with(restore));
    }
}
