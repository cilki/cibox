use crate::ir::{Job, Step};
use crate::platforms::circleci::models::{
    CircleCICache, CircleCICacheSave, CircleCIConfig, CircleCIDocker, CircleCIFilterPattern,
    CircleCIFilters, CircleCIJob, CircleCIParameter, CircleCIRun, CircleCIStep,
    CircleCIStoreArtifacts, CircleCIWorkflow, CircleCIWorkflowJob, CircleCIWorkflowJobDetail,
};
use std::collections::BTreeMap;

const DEFAULT_IMAGE: &str = "cimg/base:stable";

/// Builds the job's dev shell from `CIBOX_SHELL`. CircleCI gives every job a
/// `BASH_ENV` file that bash loads at the start of each step, and
/// `cibox-env` adds the shell to it.
const SHELL_SETUP: &str = "cibox-env";

/// A value CircleCI passes on as written: `<<` anywhere in a config opens a
/// parameter expression unless it is escaped
fn literal(value: &str) -> String {
    value.replace("<<", "\\<<")
}

/// Fetches the submodules, nested ones included
const SUBMODULE_SETUP: &str = "git submodule update --init --recursive";

pub fn lower_circleci(jobs: &[Job]) -> CircleCIConfig {
    let mut lowered = BTreeMap::new();
    let mut workflow_jobs = Vec::new();

    for job in jobs {
        lowered.insert(job.id.clone(), lower_job(job));

        // CircleCI runs no job on tag pushes unless it has a tag filter, so
        // tags-only jobs need both the tag filter and a branch ignore
        let filters = job.tags_only.then(|| CircleCIFilters {
            tags: Some(CircleCIFilterPattern {
                only: Some("/^v.*/".to_string()),
                ignore: None,
            }),
            branches: Some(CircleCIFilterPattern {
                only: None,
                ignore: Some("/.*/".to_string()),
            }),
        });

        let invocation = |name, params| CircleCIWorkflowJob::Detailed {
            job: BTreeMap::from([(
                job.id.clone(),
                CircleCIWorkflowJobDetail {
                    name,
                    requires: (!job.needs.is_empty()).then(|| job.needs.clone()),
                    filters: filters.clone(),
                    params,
                },
            )]),
        };
        if let Some(entries) = &job.matrix {
            // One invocation per matrix leg: CircleCI's `matrix:` keyword
            // cross-products parameters, which is wrong for paired
            // version/image values
            workflow_jobs.extend(entries.iter().map(|entry| {
                invocation(
                    Some(format!("{}-{}", job.id, entry.version)),
                    BTreeMap::from([
                        ("version".to_string(), entry.version.clone()),
                        ("shell".to_string(), literal(&entry.shell.expr())),
                    ]),
                )
            }));
        } else if job.needs.is_empty() && filters.is_none() {
            workflow_jobs.push(CircleCIWorkflowJob::Simple(job.id.clone()));
        } else {
            workflow_jobs.push(invocation(None, BTreeMap::new()));
        }
    }

    CircleCIConfig {
        version: "2.1".to_string(),
        jobs: lowered,
        workflows: BTreeMap::from([(
            "main".to_string(),
            CircleCIWorkflow {
                jobs: workflow_jobs,
            },
        )]),
    }
}

fn lower_job(job: &Job) -> CircleCIJob {
    let image = if job.needs_docker {
        DEFAULT_IMAGE.to_string()
    } else {
        job.image.clone().unwrap_or_else(|| DEFAULT_IMAGE.to_string())
    };

    // Matrix legs run different toolchains; sharing one cache key would
    // make them overwrite each other
    //
    // A saved cache is immutable and `save_cache` skips a key that already
    // exists, so a constant key would keep the first build's contents forever.
    // Each build saves under its own number instead, and restores the newest
    // entry by prefix. The `-run` keeps a plain job's prefix from matching a
    // matrix leg's keys.
    let cache_prefix = |key: &str| match &job.matrix {
        Some(_) => format!("{key}-<< parameters.version >>-run"),
        None => format!("{key}-run"),
    };

    let mut steps = Vec::new();
    // Before the first command that needs the job's tools, and after the
    // checkout: a shell may read files from the repository
    let mut shell_pending = job.uses_shell();
    let run = |name: &str, command: &str| CircleCIStep::Command {
        run: CircleCIRun {
            name: name.to_string(),
            command: command.to_string(),
        },
    };
    let shell_setup = || run("Set up environment", SHELL_SETUP);
    for step in &job.steps {
        match step {
            // CircleCI clones full history by default
            Step::Checkout { submodules, .. } => {
                steps.push(CircleCIStep::Simple("checkout".to_string()));
                if *submodules {
                    // `checkout` has no option for them
                    steps.push(run("Check out submodules", SUBMODULE_SETUP));
                }
                if job.needs_docker {
                    steps.push(CircleCIStep::Simple("setup_remote_docker".to_string()));
                }
                if std::mem::take(&mut shell_pending) {
                    steps.push(shell_setup());
                }
                if let Some(cache) = &job.cache {
                    steps.push(CircleCIStep::Cache {
                        restore_cache: CircleCICache {
                            keys: vec![cache_prefix(&cache.key)],
                        },
                    });
                }
            }
            // The checkout's SSH key stays with the clone, so a push needs
            // nothing more here. The key has to be allowed to write.
            Step::Run { name, command } | Step::Push { name, command } => {
                if std::mem::take(&mut shell_pending) {
                    steps.push(shell_setup());
                }
                steps.push(run(name, command));
            }
        }
    }

    if let Some(cache) = &job.cache {
        steps.push(CircleCIStep::SaveCache {
            save_cache: CircleCICacheSave {
                key: format!("{}{{{{ .BuildNum }}}}", cache_prefix(&cache.key)),
                paths: cache.paths.clone(),
            },
        });
    }
    for path in &job.artifacts {
        steps.push(CircleCIStep::StoreArtifacts {
            store_artifacts: CircleCIStoreArtifacts { path: path.clone() },
        });
    }

    let mut env: BTreeMap<String, String> = job.env.iter().cloned().collect();
    if job.matrix.is_some() {
        env.insert("CIBOX_SHELL".to_string(), "<< parameters.shell >>".to_string());
    } else if let Some(shell) = &job.shell {
        env.insert("CIBOX_SHELL".to_string(), literal(&shell.expr()));
    }
    CircleCIJob {
        parameters: job.matrix.as_ref().map(|_| {
            let string = || CircleCIParameter {
                param_type: "string".to_string(),
            };
            BTreeMap::from([("version".to_string(), string()), ("shell".to_string(), string())])
        }),
        docker: vec![CircleCIDocker { image }],
        steps,
        environment: (!env.is_empty()).then_some(env),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Job, MatrixEntry, Shell, Stage, Step};

    #[test]
    fn test_single_main_workflow() {
        let config = lower_circleci(&[
            Job::new("rust-test", "Cargo test", Stage::Test),
            Job::new("docker-build", "Docker build", Stage::Build),
        ]);
        assert_eq!(config.workflows.len(), 1);
        assert_eq!(config.workflows["main"].jobs.len(), 2);
        assert!(config.jobs.contains_key("rust-test"));
        assert!(config.jobs.contains_key("docker-build"));
    }

    #[test]
    fn test_docker_job_gets_setup_remote_docker() {
        let config = lower_circleci(&[Job::new("docker-build", "Docker build", Stage::Build)
            .with_docker()
            .with_steps(vec![Step::checkout(), Step::run("Build", "docker build .")])]);
        let job = &config.jobs["docker-build"];
        assert_eq!(job.docker[0].image, DEFAULT_IMAGE);
        assert_eq!(
            job.steps[1],
            CircleCIStep::Simple("setup_remote_docker".to_string())
        );
    }

    #[test]
    fn test_cache_restore_and_save() {
        let config = lower_circleci(&[Job::new("rust-test", "Cargo test", Stage::Test)
            .with_steps(vec![Step::checkout(), Step::run("Test", "cargo test")])
            .with_cache("rust-cache", vec!["target/".to_string()])]);
        let steps = &config.jobs["rust-test"].steps;
        // save_cache never overwrites a key, so each build saves under its
        // own and the restore picks the newest by prefix
        assert!(matches!(
            &steps[1],
            CircleCIStep::Cache { restore_cache } if restore_cache.keys == vec!["rust-cache-run"]
        ));
        assert!(matches!(
            steps.last(),
            Some(CircleCIStep::SaveCache { save_cache })
                if save_cache.key == "rust-cache-run{{ .BuildNum }}"
        ));
    }

    #[test]
    fn test_matrix_job_enumerates_invocations() {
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
        let config = lower_circleci(&[Job::new("rust-test", "Cargo test", Stage::Test)
            .with_steps(vec![Step::checkout(), Step::run("Test", "cargo test")])
            .with_cache("rust-cache", vec!["target/".to_string()])
            .with_matrix(entries)]);

        let job = &config.jobs["rust-test"];
        // Every invocation runs in the same image and is handed its shell
        assert_eq!(job.docker[0].image, crate::ir::CIBOX_IMAGE);
        assert_eq!(
            job.environment.as_ref().unwrap()["CIBOX_SHELL"],
            "<< parameters.shell >>"
        );
        let params = job.parameters.as_ref().unwrap();
        assert_eq!(params["version"].param_type, "string");
        assert_eq!(params["shell"].param_type, "string");
        assert!(matches!(
            &job.steps[2],
            CircleCIStep::Cache { restore_cache }
                if restore_cache.keys == vec!["rust-cache-<< parameters.version >>-run"]
        ));

        let invocations: Vec<&CircleCIWorkflowJobDetail> = config.workflows["main"]
            .jobs
            .iter()
            .filter_map(|j| match j {
                CircleCIWorkflowJob::Detailed { job } => job.get("rust-test"),
                _ => None,
            })
            .collect();
        assert_eq!(invocations.len(), 2);
        assert_eq!(invocations[0].name.as_deref(), Some("rust-test-1.85"));
        assert_eq!(
            invocations[0].params["shell"],
            "mkShell { packages = [ rustup ]; RUSTUP_TOOLCHAIN = \"1.85\"; }"
        );
        assert_eq!(invocations[1].params["version"], "nightly");

        // The YAML round-trips through the typed model despite flatten +
        // the untagged workflow-job enum
        let yaml = serde_yaml::to_string(&config).unwrap();
        let reparsed: CircleCIConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(reparsed, config);
    }

    fn run_names(job: &CircleCIJob) -> Vec<&str> {
        job.steps
            .iter()
            .filter_map(|step| match step {
                CircleCIStep::Command { run } => Some(run.name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The dev shell may read files from a submodule, so they come first
    #[test]
    fn test_submodules_are_checked_out_before_the_shell() {
        let checkout = Step::Checkout {
            full_history: false,
            submodules: true,
        };
        let config = lower_circleci(&[Job::new("cmake-test", "CTest", Stage::Test)
            .with_shell(Shell::new(&["cmake"]))
            .with_steps(vec![checkout, Step::run("Test", "ctest")])]);
        let job = &config.jobs["cmake-test"];
        assert_eq!(job.steps[0], CircleCIStep::Simple("checkout".to_string()));
        assert_eq!(
            run_names(job),
            ["Check out submodules", "Set up environment", "Test"]
        );
    }

    /// A job with a dev shell builds it once, after the checkout (the shell
    /// may read files from the repository) and before its first command
    #[test]
    fn test_shell_job_builds_its_shell_after_the_checkout() {
        let config = lower_circleci(&[
            Job::new("rust-test", "Cargo test", Stage::Test)
                .with_shell(Shell::new(&["rustup"]).with_env("RUSTUP_TOOLCHAIN", "stable"))
                .with_cache("rust-cache", vec!["target/".to_string()])
                .with_steps(vec![
                    Step::checkout(),
                    Step::run("Install Rust", "rustup toolchain install"),
                    Step::run("Run tests", "cargo test"),
                ]),
            Job::new("lint", "Lint", Stage::Lint)
                .with_shell(Shell::new(&["shellcheck"]))
                .with_steps(vec![Step::run("Lint", "shellcheck a.sh")]),
            Job::new("aur-release", "AUR publish", Stage::Deploy)
                .with_image("archlinux:base-devel")
                .with_steps(vec![Step::checkout(), Step::run("Push", "git push")]),
        ]);

        let job = &config.jobs["rust-test"];
        assert_eq!(job.docker[0].image, crate::ir::CIBOX_IMAGE);
        assert_eq!(job.steps[0], CircleCIStep::Simple("checkout".to_string()));
        assert!(matches!(
            &job.steps[1],
            CircleCIStep::Command { run } if run.command == "cibox-env"
        ));
        assert_eq!(
            run_names(job),
            ["Set up environment", "Install Rust", "Run tests"]
        );
        assert_eq!(
            job.environment.as_ref().unwrap()["CIBOX_SHELL"],
            "mkShell { packages = [ rustup ]; RUSTUP_TOOLCHAIN = \"stable\"; }"
        );

        // Nothing to check out: still before the first command
        assert_eq!(run_names(&config.jobs["lint"]), ["Set up environment", "Lint"]);

        // A job on the tools of its image has no shell to build
        let job = &config.jobs["aur-release"];
        assert_eq!(job.docker[0].image, "archlinux:base-devel");
        assert_eq!(run_names(job), ["Push"]);
        assert_eq!(job.environment, None);
    }

    /// `<<` opens a parameter expression anywhere in a CircleCI config, so
    /// one inside a shell expression has to be escaped to reach the job
    #[test]
    fn test_shell_expression_reaches_the_job_as_written() {
        let config = lower_circleci(&[Job::new("lint", "Lint", Stage::Lint)
            .with_shell(Shell::new(&["jq"]).with_hook("cat <<EOF"))]);
        assert_eq!(
            config.jobs["lint"].environment.as_ref().unwrap()["CIBOX_SHELL"],
            "mkShell { packages = [ jq ]; shellHook = \"cat \\<<EOF\"; }"
        );
    }

    #[test]
    fn test_tags_only_job_gets_filters() {
        let config = lower_circleci(&[
            Job::new("rust-test", "Cargo test", Stage::Test),
            Job::new("rust-release", "Cargo publish", Stage::Deploy).tags_only(),
        ]);
        let detailed = config.workflows["main"]
            .jobs
            .iter()
            .find_map(|j| match j {
                CircleCIWorkflowJob::Detailed { job } => job.get("rust-release"),
                _ => None,
            })
            .expect("release job should be detailed");
        let filters = detailed.filters.as_ref().unwrap();
        assert_eq!(
            filters.tags.as_ref().unwrap().only.as_deref(),
            Some("/^v.*/")
        );
        assert_eq!(
            filters.branches.as_ref().unwrap().ignore.as_deref(),
            Some("/.*/")
        );

        // The YAML round-trips
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(yaml.contains("filters"), "{yaml}");
    }
}
