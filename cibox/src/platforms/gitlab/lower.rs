use crate::ir::{Job, Stage, Step};
use crate::platforms::gitlab::models::{
    GitLabArtifacts, GitLabAutoCancel, GitLabCI, GitLabCache, GitLabJob, GitLabMatrixCell,
    GitLabParallel, GitLabRule, GitLabWorkflow, GitLabWorkflowRule,
};
use std::collections::BTreeMap;

/// Release jobs hold the registry credentials, so they must fire on the same
/// `v*` tags as every other backend — not on any tag that happens to be
/// pushed. Matched against `$CI_COMMIT_TAG`, which is only set in a tag
/// pipeline, so branch pushes can't satisfy it.
const TAG_CONDITION: &str = "$CI_COMMIT_TAG =~ /^v/";

/// The daemon a docker job talks to. The `docker` image the job runs in is
/// only the CLI, and unlike GitHub's hosted runners or CircleCI's
/// `setup_remote_docker`, a GitLab runner gives a job no daemon of its own:
/// without this service `docker build` has nothing to connect to.
const DIND_SERVICE: &str = "docker:dind";
const DIND_CERT_DIR: &str = "/certs";

/// What a job with a dev shell runs before anything else. `cibox-env` builds
/// the shell named by `CIBOX_SHELL`; the whole script is one bash process
/// on GitLab, so it loads the result itself from the file the cibox image
/// names in `BASH_ENV`.
const SHELL_SETUP: [&str; 2] = ["cibox-env", ". \"$BASH_ENV\""];

/// Sets [`crate::ir::DIFF_BASE`]. In the script, because `variables:` can't
/// choose between two values. A tag pipeline compares with the default branch
/// too, which normally has the tag, so nothing counts as changed.
const DIFF_BASE_SETUP: &str = "if [ \"${CI_COMMIT_BRANCH:-}\" = \"$CI_DEFAULT_BRANCH\" ]; then \
     export CIBOX_DIFF_BASE=\"$CI_COMMIT_BEFORE_SHA\"; else \
     export CIBOX_DIFF_BASE=\"origin/${CI_MERGE_REQUEST_TARGET_BRANCH_NAME:-$CI_DEFAULT_BRANCH}\"; fi";

/// A value for a `variables:` entry that GitLab passes on as written. It
/// expands `$name` in such values, and an unknown variable expands to
/// nothing, so the `$` of a shell hook would be gone before the job starts;
/// `$$` is its escape.
fn literal(value: &str) -> String {
    value.replace('$', "$$")
}

/// Pipelines a newer commit never cancels: a tag pipeline, because it
/// publishes, and the default branch's, so that every commit there keeps a
/// result of its own
const KEEP_CONDITION: &str = "$CI_COMMIT_TAG || $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH";

/// Lets a newer commit on a branch cancel the pipeline of the one it
/// replaces, which reports on a commit nobody will merge.
///
/// GitLab's "Auto-cancel redundant pipelines" project setting is on by
/// default, but on its own it cancels almost nothing: it leaves a pipeline
/// alone once a job that isn't `interruptible` has started, and no job is
/// unless it says so. The jobs say so themselves (see [`lower_job`]); this
/// block switches to cancelling exactly those jobs, so that a job of the
/// user's own which has started neither stops the cancelling nor is
/// cancelled, and exempts the pipelines of [`KEEP_CONDITION`].
///
/// The closing `when: always` is what `workflow:rules` needs to keep creating
/// every other pipeline: without a matching rule there is no pipeline at all.
fn supersede_branch_pipelines() -> GitLabWorkflow {
    let on_new_commit = |mode: &str| GitLabAutoCancel {
        on_new_commit: mode.to_string(),
    };
    GitLabWorkflow {
        auto_cancel: on_new_commit("interruptible"),
        rules: vec![
            GitLabWorkflowRule {
                if_expr: Some(KEEP_CONDITION.to_string()),
                auto_cancel: Some(on_new_commit("none")),
                when: None,
            },
            GitLabWorkflowRule {
                if_expr: None,
                auto_cancel: None,
                when: Some("always".to_string()),
            },
        ],
    }
}

pub fn lower_gitlab(jobs: &[Job]) -> GitLabCI {
    let mut lowered = BTreeMap::new();
    let mut stages: Vec<Stage> = Vec::new();

    for job in jobs {
        if !stages.contains(&job.stage) {
            stages.push(job.stage);
        }
        lowered.insert(job.id.clone(), lower_job(job));
    }

    stages.sort();
    GitLabCI {
        stages: (!stages.is_empty())
            .then(|| stages.iter().map(|s| s.as_str().to_string()).collect()),
        // Nothing to cancel in a pipeline of publishing jobs only
        workflow: jobs
            .iter()
            .any(|job| !job.tags_only)
            .then(supersede_branch_pipelines),
        jobs: lowered,
    }
}

fn lower_job(job: &Job) -> GitLabJob {
    // Each job's environment stays on the job. Hoisted to the top level it
    // would reach every other job: the nightly doc job's `RUSTDOCFLAGS=--cfg
    // docsrs` would then be in force while `rust-test` builds its doctests on
    // stable, and the full-history clone gitleaks needs would be paid by the
    // whole pipeline.
    let mut variables: BTreeMap<String, String> = job.env.iter().cloned().collect();
    for step in &job.steps {
        let Step::Checkout {
            full_history,
            submodules,
        } = step
        else {
            continue;
        };
        if *full_history {
            // GitLab clones shallowly by default
            variables.insert("GIT_DEPTH".to_string(), "0".to_string());
        }
        if *submodules {
            variables.insert("GIT_SUBMODULE_STRATEGY".to_string(), "recursive".to_string());
            // The job has no SSH key, only a token, so an SSH url of a
            // project on the same GitLab is cloned over https
            variables.insert("GIT_SUBMODULE_FORCE_HTTPS".to_string(), "true".to_string());
        }
    }
    if job.needs_docker {
        // GitLab's documented Docker-in-Docker setup: the dind service
        // writes its TLS client certs here, and the docker image's entrypoint
        // finds them and points the CLI at tcp://docker:2376
        variables.insert("DOCKER_TLS_CERTDIR".to_string(), DIND_CERT_DIR.to_string());
    }

    // A matrix leg takes its shell from the matrix variables
    if let Some(shell) = &job.shell {
        variables.insert("CIBOX_SHELL".to_string(), literal(&shell.expr()));
    }

    let setup = job.uses_shell().then_some(SHELL_SETUP).into_iter().flatten();
    let diff_base = job.diff_base.then_some(DIFF_BASE_SETUP);
    let script = setup
        .chain(diff_base)
        .map(str::to_string)
        .chain(job.steps.iter().filter_map(|step| match step {
            // Checkout is implicit on GitLab
            Step::Checkout { .. } => None,
            // The clone's `origin` carries the job token, so a push needs
            // nothing more here. The project has to allow it to push.
            Step::Run { command, .. } | Step::Push { command, .. } => Some(command.clone()),
        }))
        .collect();

    GitLabJob {
        stage: job.stage.as_str().to_string(),
        image: if job.needs_docker {
            Some("docker:latest".to_string())
        } else {
            job.image.clone()
        },
        services: job.needs_docker.then(|| vec![DIND_SERVICE.to_string()]),
        variables: (!variables.is_empty()).then_some(variables),
        script,
        needs: (!job.needs.is_empty()).then(|| job.needs.clone()),
        cache: job.cache.as_ref().map(|cache| GitLabCache {
            // Matrix legs run different toolchains; sharing one cache key
            // would make them overwrite each other
            key: match &job.matrix {
                Some(_) => format!("{}-$VERSION", cache.key),
                None => cache.key.clone(),
            },
            paths: cache.paths.clone(),
        }),
        artifacts: (!job.artifacts.is_empty()).then(|| GitLabArtifacts {
            paths: job.artifacts.clone(),
        }),
        rules: job.tags_only.then(|| {
            vec![GitLabRule {
                if_expr: TAG_CONDITION.to_string(),
            }]
        }),
        timeout: job.timeout_minutes.map(|minutes| format!("{minutes}m")),
        // Everything but a release job is a check, and a check on a commit
        // that has been replaced is safe to stop. A half-finished `cargo
        // publish` or `docker push` is not, so release jobs keep GitLab's
        // default and run to the end.
        interruptible: (!job.tags_only).then_some(true),
        parallel: job.matrix.as_ref().map(|entries| GitLabParallel {
            matrix: entries
                .iter()
                .map(|e| GitLabMatrixCell {
                    version: e.version.clone(),
                    shell: literal(&e.shell.expr()),
                })
                .collect(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Job, MatrixEntry, Shell, Stage, Step};

    #[test]
    fn test_stages_union_in_order() {
        let config = lower_gitlab(&[
            Job::new("docker-build", "Docker build", Stage::Build),
            Job::new("rust-test", "Cargo test", Stage::Test),
        ]);
        assert_eq!(
            config.stages,
            Some(vec!["test".to_string(), "build".to_string()])
        );
        assert!(config.jobs.contains_key("docker-build"));
        assert!(config.jobs.contains_key("rust-test"));
    }

    /// Run the line GitLab jobs get, with the variables of each pipeline kind
    #[test]
    fn test_diff_base_follows_the_pipeline() {
        let config = lower_gitlab(&[
            Job::new("a", "A", Stage::Lint)
                .with_diff_base()
                .with_steps(vec![Step::run("Print", "echo \"$CIBOX_DIFF_BASE\"")]),
            Job::new("b", "B", Stage::Lint).with_steps(vec![Step::run("Print", "true")]),
        ]);
        assert_eq!(config.jobs["b"].script, ["true"]);

        let script = config.jobs["a"].script.join("\n");
        for (vars, expected) in [
            (vec![("CI_COMMIT_BRANCH", "main")], "abc"),
            (vec![("CI_COMMIT_BRANCH", "feature")], "origin/main"),
            (vec![("CI_MERGE_REQUEST_TARGET_BRANCH_NAME", "v1")], "origin/v1"),
            (vec![("CI_COMMIT_TAG", "v1.0")], "origin/main"),
        ] {
            let output = std::process::Command::new("sh")
                .args(["-euc", &script])
                .env_remove("CI_COMMIT_BRANCH")
                .env_remove("CI_MERGE_REQUEST_TARGET_BRANCH_NAME")
                .env("CI_DEFAULT_BRANCH", "main")
                .env("CI_COMMIT_BEFORE_SHA", "abc")
                .envs(vars.clone())
                .output()
                .unwrap();
            let base = String::from_utf8(output.stdout).unwrap();
            assert_eq!(base.trim(), expected, "{vars:?}");
        }
    }

    #[test]
    fn test_full_history_sets_git_depth_on_that_job_only() {
        let config = lower_gitlab(&[
            Job::new("gitleaks", "Gitleaks", Stage::Security)
                .with_steps(vec![Step::checkout_full_history()]),
            Job::new("rust-test", "Cargo test", Stage::Test)
                .with_steps(vec![Step::checkout(), Step::run("Test", "cargo test")]),
        ]);
        assert_eq!(
            config.jobs["gitleaks"].variables.as_ref().unwrap()["GIT_DEPTH"],
            "0"
        );
        // Every other job keeps GitLab's shallow clone
        assert_eq!(config.jobs["rust-test"].variables, None);
    }

    #[test]
    fn test_checkout_submodules() {
        let checkout = Step::Checkout {
            full_history: false,
            submodules: true,
        };
        let config = lower_gitlab(&[
            Job::new("a", "A", Stage::Test).with_steps(vec![checkout, Step::run("Test", "true")]),
            Job::new("b", "B", Stage::Test).with_steps(vec![Step::checkout()]),
        ]);
        let variables = config.jobs["a"].variables.as_ref().unwrap();
        assert_eq!(variables["GIT_SUBMODULE_STRATEGY"], "recursive");
        assert_eq!(variables["GIT_SUBMODULE_FORCE_HTTPS"], "true");
        assert_eq!(config.jobs["a"].script, ["true"]);
        assert_eq!(config.jobs["b"].variables, None);
    }

    #[test]
    fn test_job_env_stays_on_its_own_job() {
        let config = lower_gitlab(&[
            Job::new("rust-doc", "Cargo doc", Stage::Lint)
                .with_env("RUSTDOCFLAGS", "--cfg docsrs")
                .with_env("CARGO_HOME", ".cargo"),
            Job::new("rust-test", "Cargo test", Stage::Test).with_env("CARGO_HOME", ".cargo"),
        ]);
        let doc = config.jobs["rust-doc"].variables.as_ref().unwrap();
        assert_eq!(doc["RUSTDOCFLAGS"], "--cfg docsrs");
        assert_eq!(doc["CARGO_HOME"], ".cargo");
        // rust-test builds its doctests on stable, where `--cfg docsrs` can
        // mean nightly-only attributes: it must not inherit the doc job's flags
        let test = config.jobs["rust-test"].variables.as_ref().unwrap();
        assert_eq!(test["CARGO_HOME"], ".cargo");
        assert!(!test.contains_key("RUSTDOCFLAGS"), "{test:?}");
    }

    #[test]
    fn test_docker_job_uses_docker_image() {
        let config =
            lower_gitlab(&[Job::new("docker-release", "Docker push", Stage::Deploy).with_docker()]);
        let job = &config.jobs["docker-release"];
        assert_eq!(job.image.as_deref(), Some("docker:latest"));
    }

    #[test]
    fn test_docker_job_gets_a_daemon_and_others_dont() {
        let config = lower_gitlab(&[
            Job::new("docker-build", "Docker build", Stage::Build)
                .with_docker()
                .with_steps(vec![Step::checkout(), Step::run("Build", "docker build .")]),
            Job::new("rust-test", "Cargo test", Stage::Test),
        ]);
        let docker = &config.jobs["docker-build"];
        // The docker image is only the CLI: the daemon is the dind service
        assert_eq!(docker.services, Some(vec!["docker:dind".to_string()]));
        assert_eq!(
            docker.variables.as_ref().unwrap()["DOCKER_TLS_CERTDIR"],
            "/certs"
        );
        // A privileged service is not something every job should start
        let test = &config.jobs["rust-test"];
        assert_eq!(test.services, None);
        assert_eq!(test.variables, None);
    }

    #[test]
    fn test_release_job_runs_on_version_tags_only() {
        let config = lower_gitlab(&[
            Job::new("rust-release", "Cargo publish", Stage::Deploy).tags_only(),
            Job::new("rust-test", "Cargo test", Stage::Test),
        ]);
        // A bare `tags` ref would publish on every tag pushed, not just the
        // `v*` releases the other backends gate on
        assert_eq!(
            config.jobs["rust-release"].rules.as_deref(),
            Some(
                [GitLabRule {
                    if_expr: "$CI_COMMIT_TAG =~ /^v/".to_string(),
                }]
                .as_slice()
            )
        );
        // Everything else keeps GitLab's default "run in every pipeline"
        assert_eq!(config.jobs["rust-test"].rules, None);
    }

    #[test]
    fn test_checks_are_interruptible_and_release_jobs_are_not() {
        let config = lower_gitlab(&[
            Job::new("rust-release", "Cargo publish", Stage::Deploy).tags_only(),
            Job::new("rust-test", "Cargo test", Stage::Test),
            Job::new("docker-build", "Docker build", Stage::Build).with_docker(),
        ]);
        assert_eq!(config.jobs["rust-test"].interruptible, Some(true));
        assert_eq!(config.jobs["docker-build"].interruptible, Some(true));
        // GitLab's default is false: a publish that has started runs to the end
        assert_eq!(config.jobs["rust-release"].interruptible, None);
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert_eq!(yaml.matches("interruptible: true").count(), 2, "{yaml}");
        assert!(!yaml.contains("interruptible: false"), "{yaml}");
    }

    #[test]
    fn test_workflow_cancels_superseded_branch_pipelines_only() {
        let config = lower_gitlab(&[
            Job::new("rust-release", "Cargo publish", Stage::Deploy).tags_only(),
            Job::new("rust-test", "Cargo test", Stage::Test),
        ]);
        let yaml = serde_yaml::to_string(&config).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let workflow = &doc["workflow"];
        // The default `conservative` mode gives up once any job that isn't
        // interruptible has started, which a job of the user's own would be
        assert_eq!(
            workflow["auto_cancel"]["on_new_commit"].as_str(),
            Some("interruptible")
        );
        let rules = workflow["rules"].as_sequence().unwrap();
        assert_eq!(rules.len(), 2, "{yaml}");
        // Tag pipelines publish, and every default-branch commit keeps its
        // own result
        assert_eq!(
            rules[0]["if"].as_str(),
            Some("$CI_COMMIT_TAG || $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH")
        );
        assert_eq!(
            rules[0]["auto_cancel"]["on_new_commit"].as_str(),
            Some("none")
        );
        // The exemption must not stop the pipeline from being created
        assert!(rules[0].get("when").is_none(), "{yaml}");
        // Without a catch-all, `workflow:rules` would create no pipeline for
        // any other branch
        assert_eq!(
            rules[1],
            serde_yaml::from_str::<serde_yaml::Value>("when: always").unwrap()
        );
        // `workflow` is configuration: it must not read back as a job
        assert!(!config.jobs.contains_key("workflow"));
        let back: GitLabCI = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back, config);
    }

    #[test]
    fn test_no_workflow_for_a_pipeline_with_nothing_to_cancel() {
        let config =
            lower_gitlab(&[Job::new("rust-release", "Cargo publish", Stage::Deploy).tags_only()]);
        assert_eq!(config.workflow, None);
        assert_eq!(lower_gitlab(&[]).workflow, None);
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
        let config = lower_gitlab(&[Job::new("rust-test", "Cargo test", Stage::Test)
            .with_cache("rust-cache", vec!["target/".to_string()])
            .with_matrix(entries)]);
        let job = &config.jobs["rust-test"];
        // Every leg runs in the same image and takes its shell from the
        // matrix, not from a job variable that would be the same for all
        assert_eq!(job.image.as_deref(), Some(crate::ir::CIBOX_IMAGE));
        assert_eq!(job.variables, None);
        assert_eq!(job.script[..2], ["cibox-env", ". \"$BASH_ENV\""]);
        assert_eq!(job.cache.as_ref().unwrap().key, "rust-cache-$VERSION");
        let cells = &job.parallel.as_ref().unwrap().matrix;
        assert_eq!(cells.len(), 2);
        assert_eq!(cells[0].version, "1.85");
        assert_eq!(
            cells[1].shell,
            "mkShell { packages = [ rustup ]; RUSTUP_TOOLCHAIN = \"nightly\"; }"
        );
        // VERSION must serialize before CIBOX_SHELL: GitLab derives the leg
        // name from variable order
        let yaml = serde_yaml::to_string(&config).unwrap();
        let version_pos = yaml.find("VERSION: '1.85'").unwrap();
        let shell_pos = yaml.find("CIBOX_SHELL: mkShell").unwrap();
        assert!(version_pos < shell_pos, "{yaml}");
    }

    /// The whole script is one bash process, so a job with a dev shell
    /// builds it and loads it before its first command
    #[test]
    fn test_shell_job_loads_its_shell_first() {
        let config = lower_gitlab(&[
            Job::new("rust-test", "Cargo test", Stage::Test)
                .with_shell(Shell::new(&["rustup"]).with_env("RUSTUP_TOOLCHAIN", "stable"))
                .with_steps(vec![Step::checkout(), Step::run("Test", "cargo test")]),
            Job::new("aur-release", "AUR publish", Stage::Deploy)
                .with_image("archlinux:base-devel")
                .with_steps(vec![Step::checkout(), Step::run("Push", "git push")]),
        ]);
        let job = &config.jobs["rust-test"];
        assert_eq!(job.image.as_deref(), Some(crate::ir::CIBOX_IMAGE));
        assert_eq!(job.script, ["cibox-env", ". \"$BASH_ENV\"", "cargo test"]);
        assert_eq!(
            job.variables.as_ref().unwrap()["CIBOX_SHELL"],
            "mkShell { packages = [ rustup ]; RUSTUP_TOOLCHAIN = \"stable\"; }"
        );

        // A job on the tools of its image has no shell to build
        let job = &config.jobs["aur-release"];
        assert_eq!(job.image.as_deref(), Some("archlinux:base-devel"));
        assert_eq!(job.script, ["git push"]);
        assert_eq!(job.variables, None);
    }

    /// GitLab expands `$name` in a variable's value and drops what it
    /// doesn't know, which would cut the `$` references out of a shell hook
    /// before the job starts
    #[test]
    fn test_shell_expression_reaches_the_job_as_written() {
        let hook = "export PATH=\"$HOME/bin:$PATH\"";
        let matrix = vec![MatrixEntry {
            version: "22".to_string(),
            shell: Shell::new(&["nodejs_22"]).with_hook(hook),
        }];
        let config = lower_gitlab(&[
            Job::new("node-lint", "Node lint", Stage::Lint)
                .with_shell(Shell::new(&["nodejs_22"]).with_hook(hook)),
            Job::new("node-test", "Node test", Stage::Test).with_matrix(matrix),
        ]);
        let expected =
            "mkShell { packages = [ nodejs_22 ]; shellHook = \"export PATH=\\\"$$HOME/bin:$$PATH\\\"\"; }";
        assert_eq!(
            config.jobs["node-lint"].variables.as_ref().unwrap()["CIBOX_SHELL"],
            expected
        );
        let cells = &config.jobs["node-test"].parallel.as_ref().unwrap().matrix;
        assert_eq!(cells[0].shell, expected);
    }

    #[test]
    fn test_checkout_excluded_from_script() {
        let config = lower_gitlab(&[Job::new("rust-test", "Cargo test", Stage::Test)
            .with_steps(vec![Step::checkout(), Step::run("Test", "cargo test")])]);
        assert_eq!(config.jobs["rust-test"].script, vec!["cargo test"]);
    }
}
