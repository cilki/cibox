//! End-to-end tests for `cibox update` merge semantics.

use assert_cmd::Command;
use predicates::prelude::*;
use serde_yaml::Value;
use std::fs;
use std::path::Path;

/// A publishable Rust project with a Dockerfile, in a git repo
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("Dockerfile"), "FROM rust:latest\n").unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    dir
}

fn update(dir: &Path) -> Command {
    let mut cmd = bare_update(dir);
    cmd.arg("--github");
    cmd
}

/// `cibox update` with no platform flag
fn bare_update(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("cibox").unwrap();
    cmd.current_dir(dir).arg("update");
    cmd
}

const CI_YML: &str = ".github/workflows/ci.yml";
const RELEASE_YML: &str = ".github/workflows/release.yml";
const GITLAB_YML: &str = ".gitlab-ci.yml";

fn read_yaml(path: &Path) -> Value {
    serde_yaml::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn write_yaml(path: &Path, doc: &Value) {
    fs::write(path, serde_yaml::to_string(doc).unwrap()).unwrap();
}

/// Comment one job's block out in place, the way a user would
fn comment_out_job(path: &Path, id: &str) {
    let content = fs::read_to_string(path).unwrap();
    let mut out = String::new();
    let mut in_block = false;
    let mut indent = 0;
    for line in content.split_inclusive('\n') {
        let this_indent = line.len() - line.trim_start().len();
        let is_key = line.trim_end() == format!("{}{id}:", " ".repeat(this_indent));
        if is_key {
            in_block = true;
            indent = this_indent;
            out.push_str(&format!("{}# {}", " ".repeat(indent), &line[indent..]));
            continue;
        }
        if in_block {
            if line.trim().is_empty() || this_indent > indent {
                out.push_str(&format!("{}# {}", " ".repeat(indent), &line[indent..]));
                continue;
            }
            in_block = false;
        }
        out.push_str(line);
    }
    assert!(out.contains(&format!("# {id}:")), "job {id} not found");
    fs::write(path, out).unwrap();
}

#[test]
fn test_update_lifecycle() {
    let dir = project();
    let ci_path = dir.path().join(".github/workflows/ci.yml");
    let release_path = dir.path().join(".github/workflows/release.yml");

    // Fresh run writes both workflow files
    update(dir.path()).assert().success();
    assert!(ci_path.is_file());
    assert!(release_path.is_file());

    // Re-running is a no-op and leaves the files byte-identical
    let before = fs::read_to_string(&ci_path).unwrap();
    update(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("unchanged"));
    assert_eq!(before, fs::read_to_string(&ci_path).unwrap());

    // Customize: break a managed job, add a custom job, delete another
    let mut doc = read_yaml(&ci_path);
    let jobs = doc["jobs"].as_mapping_mut().unwrap();
    jobs["rust-test"] =
        serde_yaml::from_str("runs-on: ubuntu-latest\nsteps:\n  - run: echo stale\n").unwrap();
    jobs.insert(
        "my-job".into(),
        serde_yaml::from_str("runs-on: ubuntu-latest\nsteps:\n  - run: echo mine\n").unwrap(),
    );
    jobs.shift_remove("rust-fmt").expect("rust-fmt generated");
    write_yaml(&ci_path, &doc);

    update(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("added"));
    let content = fs::read_to_string(&ci_path).unwrap();
    assert!(content.contains("cargo test"), "conformed: {content}");
    assert!(!content.contains("echo stale"), "{content}");
    assert!(content.contains("my-job"), "custom kept: {content}");
    assert!(content.contains("rust-fmt"), "deleted job re-added: {content}");

    // Commenting a job out keeps it disabled: a current block is left alone
    comment_out_job(&ci_path, "rust-fmt");
    update(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("unchanged"));
    let content = fs::read_to_string(&ci_path).unwrap();
    assert!(content.contains("# rust-fmt:"), "{content}");

    // ...while a stale one is regenerated, still commented
    let stale = content.replace("cargo fmt", "cargo fmt --old-flag");
    fs::write(&ci_path, stale).unwrap();
    update(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("1 disabled"));
    let content = fs::read_to_string(&ci_path).unwrap();
    assert!(content.contains("# rust-fmt:"), "{content}");
    assert!(!content.contains("--old-flag"), "{content}");
    let doc = read_yaml(&ci_path);
    assert!(
        doc["jobs"]["rust-fmt"].is_null(),
        "stays inactive: {content}"
    );

    // Disabling a rule removes its job from the existing file — active
    // (rust-clippy) and commented-out (rust-fmt) alike
    fs::write(
        dir.path().join("cibox.ron"),
        "(rust_clippy: (enabled: false), rust_fmt: (enabled: false))",
    )
    .unwrap();
    update(dir.path()).assert().success();
    let content = fs::read_to_string(&ci_path).unwrap();
    assert!(!content.contains("rust-clippy"), "{content}");
    assert!(!content.contains("rust-fmt"), "{content}");

    // --force restores the canonical pipeline
    update(dir.path()).arg("--force").assert().success();
    let content = fs::read_to_string(&ci_path).unwrap();
    assert!(content.contains("rust-test"), "{content}");
    assert!(!content.contains("my-job"), "{content}");
    assert!(
        !content.contains("rust-clippy"),
        "still disabled: {content}"
    );
}

#[test]
fn test_commented_job_tracks_config_changes() {
    let dir = project();
    let ci_path = dir.path().join(".github/workflows/ci.yml");

    update(dir.path()).assert().success();
    comment_out_job(&ci_path, "rust-test");
    update(dir.path()).assert().success();

    // The commented block keeps tracking configuration: a version matrix
    // shows up inside it, still commented
    fs::write(
        dir.path().join("cibox.ron"),
        r#"(rust_test: (versions: ["1.85", "nightly"]))"#,
    )
    .unwrap();
    update(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("1 disabled"));
    let content = fs::read_to_string(&ci_path).unwrap();
    assert!(content.contains("# rust-test:"), "{content}");
    assert!(content.contains("#   strategy:"), "{content}");
    assert!(
        read_yaml(&ci_path)["jobs"]["rust-test"].is_null(),
        "{content}"
    );
}

#[test]
fn test_rule_flag_limits_update_to_selected_rules() {
    let dir = project();
    let ci_path = dir.path().join(".github/workflows/ci.yml");

    update(dir.path()).assert().success();

    // Make two managed jobs stale, then update only one of them
    let mut doc = read_yaml(&ci_path);
    let jobs = doc["jobs"].as_mapping_mut().unwrap();
    jobs["rust-test"] =
        serde_yaml::from_str("runs-on: ubuntu-latest\nsteps:\n  - run: echo stale\n").unwrap();
    jobs["rust-fmt"] =
        serde_yaml::from_str("runs-on: ubuntu-latest\nsteps:\n  - run: echo stale too\n").unwrap();
    write_yaml(&ci_path, &doc);

    update(dir.path())
        .args(["--rule", "rust-test"])
        .assert()
        .success();
    let content = fs::read_to_string(&ci_path).unwrap();
    assert!(content.contains("cargo test"), "{content}");
    assert!(!content.contains("echo stale\n"), "{content}");
    assert!(content.contains("echo stale too"), "unselected kept: {content}");
}

#[test]
fn test_rule_flag_rejects_unknown_rules_and_force() {
    let dir = project();
    update(dir.path())
        .args(["--rule", "bogus"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("unknown rule 'bogus'")
                .and(predicate::str::contains("rust-test")),
        );
    update(dir.path())
        .args(["--rule", "rust-test", "--force"])
        .assert()
        .failure();
}

#[test]
fn test_rule_flag_creates_missing_file_with_selected_jobs_only() {
    let dir = project();
    let ci_path = dir.path().join(".github/workflows/ci.yml");
    let release_path = dir.path().join(".github/workflows/release.yml");

    update(dir.path())
        .args(["--rule", "rust-test"])
        .assert()
        .success();
    let doc = read_yaml(&ci_path);
    let jobs = doc["jobs"].as_mapping().unwrap();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert!(jobs.contains_key("rust-test"), "{jobs:?}");
    assert!(!release_path.exists(), "no selected release jobs");

    // A later plain update brings the rest back in
    update(dir.path()).assert().success();
    let doc = read_yaml(&ci_path);
    assert!(doc["jobs"].as_mapping().unwrap().len() > 1);
    assert!(release_path.is_file());
}

#[test]
fn test_version_matrix_lifecycle() {
    let dir = project();
    let ci_path = dir.path().join(".github/workflows/ci.yml");

    update(dir.path()).assert().success();
    let job_count = read_yaml(&ci_path)["jobs"].as_mapping().unwrap().len();

    // Configuring versions turns rust-test into a matrix job in place
    fs::write(
        dir.path().join("cibox.ron"),
        r#"(rust_test: (versions: ["1.85", "nightly"]))"#,
    )
    .unwrap();
    update(dir.path()).assert().success();
    let doc = read_yaml(&ci_path);
    let jobs = doc["jobs"].as_mapping().unwrap();
    assert_eq!(jobs.len(), job_count, "job keys unchanged");
    let rust_test = &jobs["rust-test"];
    assert_eq!(rust_test["strategy"]["fail-fast"], Value::Bool(false));
    // Each leg names the dev shell that provides its toolchain
    assert_eq!(
        rust_test["strategy"]["matrix"]["include"][1]["shell"],
        Value::String(
            "mkShell { packages = [ rustup pkg-config ]; CIBOX_RUST_TOOLCHAIN = \"nightly\"; }"
                .to_string()
        )
    );
    assert_eq!(rust_test["env"]["CIBOX_SHELL"], "${{ matrix.shell }}");

    // Idempotent on a second run
    update(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("unchanged"));

    // Reverting the config conforms the matrix away again
    fs::write(dir.path().join("cibox.ron"), "()").unwrap();
    update(dir.path()).assert().success();
    let content = fs::read_to_string(&ci_path).unwrap();
    assert!(!content.contains("strategy"), "{content}");
    assert_eq!(
        read_yaml(&ci_path)["jobs"]["rust-test"]["env"]["CIBOX_SHELL"],
        "mkShell { packages = [ rustup pkg-config ]; CIBOX_RUST_TOOLCHAIN = \"stable\"; }"
    );
}

/// Turning every rule off is the way to hand a pipeline back to its author, so
/// `update` has to prune cibox's jobs then rather than refusing to run.
#[test]
fn test_disabling_every_rule_prunes_instead_of_erroring() {
    let dir = project();
    let ci_path = dir.path().join(".github/workflows/ci.yml");

    update(dir.path()).assert().success();

    // The user keeps a job of their own alongside the generated ones
    let mut doc = read_yaml(&ci_path);
    doc["jobs"].as_mapping_mut().unwrap().insert(
        "my-job".into(),
        serde_yaml::from_str("runs-on: ubuntu-latest\nsteps:\n  - run: echo mine\n").unwrap(),
    );
    write_yaml(&ci_path, &doc);

    fs::write(
        dir.path().join("cibox.ron"),
        "(\n  rust_test: (enabled: false),\n  rust_fmt: (enabled: false),\n  \
         rust_clippy: (enabled: false),\n  rust_audit: (enabled: false),\n  \
         rust_doc: (enabled: false),\n  rust_minimal_versions: (enabled: false),\n  rust_build: (enabled: false),\n  \
         rust_release: (enabled: false),\n  docker_build: (enabled: false),\n  \
         docker_release: (enabled: false),\n)\n",
    )
    .unwrap();

    update(dir.path()).assert().success();
    let doc = read_yaml(&ci_path);
    let jobs = doc["jobs"].as_mapping().unwrap();
    assert_eq!(jobs.len(), 1, "only the custom job survives: {jobs:?}");
    assert!(jobs.contains_key("my-job"), "{jobs:?}");
}

/// A file that pruning would leave with no jobs is deleted rather than written
/// as a pipeline every platform rejects, on every platform alike.
#[test]
fn test_pruning_the_last_job_deletes_the_file() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("Dockerfile"), "FROM alpine\n").unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    let files = [
        CI_YML,
        ".gitea/workflows/ci.yml",
        GITLAB_YML,
        ".circleci/config.yml",
    ];

    bare_update(dir.path())
        .args(["--github", "--gitea", "--gitlab", "--circleci"])
        .assert()
        .success();
    for file in files {
        assert!(dir.path().join(file).is_file(), "{file} written");
    }

    fs::remove_file(dir.path().join("Dockerfile")).unwrap();
    bare_update(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("removed (no jobs left)"));
    for file in files {
        assert!(!dir.path().join(file).exists(), "{file} deleted");
    }
}

/// Removing what a rule detected on (here the Dockerfile) must take the rule's
/// jobs with it, not leave a pipeline that builds an image that is gone.
#[test]
fn test_removing_the_last_detected_fact_prunes_its_jobs() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("Dockerfile"), "FROM alpine\n").unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    let ci_path = dir.path().join(".github/workflows/ci.yml");

    update(dir.path()).assert().success();
    assert!(fs::read_to_string(&ci_path)
        .unwrap()
        .contains("docker-build"));

    // Keep a job of the user's own so the file stays valid once pruned
    let mut doc = read_yaml(&ci_path);
    doc["jobs"].as_mapping_mut().unwrap().insert(
        "my-job".into(),
        serde_yaml::from_str("runs-on: ubuntu-latest\nsteps:\n  - run: echo mine\n").unwrap(),
    );
    write_yaml(&ci_path, &doc);

    fs::remove_file(dir.path().join("Dockerfile")).unwrap();
    update(dir.path()).assert().success();
    let content = fs::read_to_string(&ci_path).unwrap();
    assert!(!content.contains("docker-build"), "{content}");
    assert!(content.contains("my-job"), "{content}");
}

/// With nothing enabled *and* nothing on disk to prune there is genuinely
/// nothing to do, and a silent success would just look like a broken tool.
#[test]
fn test_nothing_enabled_and_nothing_to_prune_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();

    update(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("No rules enabled"));

    // --force rewrites files wholesale, so an existing pipeline is no reason
    // to keep going either
    let project = project();
    update(project.path()).assert().success();
    fs::write(
        project.path().join("cibox.ron"),
        "(\n  rust_test: (enabled: false),\n  rust_fmt: (enabled: false),\n  \
         rust_clippy: (enabled: false),\n  rust_audit: (enabled: false),\n  \
         rust_doc: (enabled: false),\n  rust_minimal_versions: (enabled: false),\n  rust_build: (enabled: false),\n  \
         rust_release: (enabled: false),\n  docker_build: (enabled: false),\n  \
         docker_release: (enabled: false),\n)\n",
    )
    .unwrap();
    update(project.path())
        .arg("--force")
        .assert()
        .failure()
        .stderr(predicate::str::contains("No rules enabled"));
}

#[test]
fn test_generate_subcommand_is_gone() {
    let dir = project();
    Command::cargo_bin("cibox")
        .unwrap()
        .current_dir(dir.path())
        .arg("generate")
        .assert()
        .failure();
}

#[test]
fn test_platform_flag_is_gone() {
    let dir = project();
    bare_update(dir.path())
        .args(["--platform", "github"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--platform"));
    assert!(!dir.path().join(CI_YML).exists());
}

#[test]
fn test_platform_flags_combine() {
    let dir = project();
    bare_update(dir.path())
        .args(["--github", "--gitlab"])
        .assert()
        .success()
        .stdout(predicate::str::contains("GitHub Actions, GitLab CI"));
    assert!(dir.path().join(CI_YML).is_file());
    assert!(dir.path().join(RELEASE_YML).is_file());
    assert!(dir.path().join(GITLAB_YML).is_file());
    assert!(!dir.path().join(".circleci").exists());
    assert!(!dir.path().join(".gitea").exists());
}

/// Without flags, update refreshes every platform cibox already manages
/// and creates nothing for the others
#[test]
fn test_no_flags_updates_every_existing_pipeline() {
    let dir = project();
    bare_update(dir.path())
        .args(["--github", "--gitlab"])
        .assert()
        .success();

    // Both go stale: rust-test's command changes in each file
    let stale = |path: &Path| {
        let content = fs::read_to_string(path).unwrap();
        assert!(content.contains("cargo test"), "{content}");
        fs::write(path, content.replace("cargo test", "cargo stale")).unwrap();
    };
    stale(&dir.path().join(CI_YML));
    stale(&dir.path().join(GITLAB_YML));

    bare_update(dir.path()).assert().success();
    for path in [CI_YML, GITLAB_YML] {
        let content = fs::read_to_string(dir.path().join(path)).unwrap();
        assert!(!content.contains("cargo stale"), "{path}: {content}");
    }
    assert!(!dir.path().join(".circleci").exists());
    assert!(!dir.path().join(".gitea").exists());
}

/// Only one of a platform's managed files has to exist for it to count
#[test]
fn test_no_flags_completes_a_partially_present_platform() {
    let dir = project();
    fs::create_dir_all(dir.path().join(".gitea/workflows")).unwrap();
    fs::write(
        dir.path().join(".gitea/workflows/release.yml"),
        "on: push\njobs:\n  mine:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo mine\n",
    )
    .unwrap();

    bare_update(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("Gitea Actions"));
    assert!(dir.path().join(".gitea/workflows/ci.yml").is_file());
    assert!(!dir.path().join(".github").exists(), "nothing for GitHub");
}

/// The step names of one job, in order
fn step_names(path: &Path, job: &str) -> Vec<String> {
    read_yaml(path)["jobs"][job]["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect()
}

/// A Gitea release workflow generated when jobs ran on upstream images had
/// to install node in front of the checkout, because act_runner runs
/// actions/checkout with the job container's node and `rust:latest` has
/// none. `update` moves the job to the cibox image, which has, and the step
/// goes; the user's comment stays.
#[test]
fn test_gitea_job_on_an_upstream_image_moves_to_the_cibox_image() {
    let dir = project();
    let release = dir.path().join(".gitea/workflows/release.yml");
    fs::create_dir_all(release.parent().unwrap()).unwrap();
    fs::write(
        &release,
        "name: Release\non:\n  push:\n    tags:\n      - v*\npermissions:\n  contents: read\n\
         jobs:\n  # Publishes the crate\n  rust-release:\n    runs-on: ubuntu-latest\n    \
         container: rust:latest\n    env:\n      CARGO_REGISTRY_TOKEN: ${{ secrets.CARGO_REGISTRY_TOKEN }}\n    \
         steps:\n      - name: Set up Node\n        run: if ! command -v node >/dev/null; then echo install; fi\n      \
         - name: Checkout code\n        uses: actions/checkout@v4\n        with:\n          \
         persist-credentials: false\n      - name: Publish to crates.io\n        run: cargo publish\n    \
         timeout-minutes: 15\n",
    )
    .unwrap();

    bare_update(dir.path()).arg("--gitea").assert().success();
    let content = fs::read_to_string(&release).unwrap();
    assert!(content.contains("# Publishes the crate"), "{content}");
    assert_eq!(
        step_names(&release, "rust-release"),
        [
            "Checkout code",
            "Trust the checkout",
            "Set up environment",
            "Install Rust",
            "Publish to crates.io",
        ],
        "{content}"
    );
    let job = &read_yaml(&release)["jobs"]["rust-release"];
    assert_eq!(job["container"], "cilki/cibox:1");
    // The steps only run inside the shell under bash
    assert_eq!(job["defaults"]["run"]["shell"], "bash");
    assert_eq!(
        job["env"]["CIBOX_SHELL"],
        "mkShell { packages = [ rustup pkg-config ]; CIBOX_RUST_TOOLCHAIN = \"stable\"; }"
    );

    // Settled: a second run changes nothing
    bare_update(dir.path())
        .arg("--gitea")
        .assert()
        .success()
        .stdout(predicate::str::contains("unchanged"));
    assert_eq!(content, fs::read_to_string(&release).unwrap());

    // GitHub gets the same job
    update(dir.path()).assert().success();
    let github = dir.path().join(RELEASE_YML);
    assert_eq!(
        step_names(&github, "rust-release"),
        step_names(&release, "rust-release")
    );
    assert_eq!(read_yaml(&github)["jobs"]["rust-release"], *job);
}

/// A Gitea docker job runs in act_runner's job container, whose image is the
/// runner's choice: every docker job runs in docker:dind instead and starts
/// a daemon of its own before anything else
#[test]
fn test_gitea_docker_jobs_start_their_own_daemon() {
    let dir = project();
    bare_update(dir.path()).arg("--gitea").assert().success();
    let ci = dir.path().join(".gitea/workflows/ci.yml");
    let release = dir.path().join(".gitea/workflows/release.yml");
    for (path, job) in [(&ci, "docker-build"), (&release, "docker-release")] {
        let steps = step_names(path, job);
        assert_eq!(
            steps[..3],
            ["Set up job tools", "Start Docker", "Checkout code"],
            "{job}"
        );
        let doc = read_yaml(path);
        assert_eq!(
            doc["jobs"][job]["container"]["image"], "docker:dind",
            "{job}"
        );
        assert_eq!(
            doc["jobs"][job]["container"]["options"], "--privileged",
            "{job}"
        );
        let run = doc["jobs"][job]["steps"][1]["run"].clone();
        assert!(
            run.as_str().unwrap().contains(
                "echo \"DOCKER_HOST=unix:///var/run/cibox-docker.sock\" >> \"$GITHUB_ENV\""
            ),
            "{job}: {run:?}"
        );
    }

    // Settled: a second run changes nothing
    bare_update(dir.path())
        .arg("--gitea")
        .assert()
        .success()
        .stdout(predicate::str::contains("unchanged"));

    // GitHub's docker jobs run on the runner host
    update(dir.path()).assert().success();
    let steps = step_names(&dir.path().join(CI_YML), "docker-build");
    assert!(!steps.iter().any(|s| s == "Start Docker"), "{steps:?}");
    assert!(read_yaml(&dir.path().join(CI_YML))["jobs"]["docker-build"]
        .get("container")
        .is_none());
}

/// With nothing on disk, update falls back to the inferred platform
#[test]
fn test_no_flags_and_no_pipeline_falls_back_to_inference() {
    let dir = project();
    bare_update(dir.path()).assert().success();
    assert!(dir.path().join(CI_YML).is_file(), "GitHub is the default");
    assert!(!dir.path().join(GITLAB_YML).exists());
}

/// A workflow cibox doesn't manage is not a cibox pipeline: next to a real
/// one for GitLab, a hand-written GitHub deploy.yml doesn't make GitHub a
/// target too
#[test]
fn test_hand_written_workflow_is_not_a_managed_pipeline() {
    let dir = project();
    bare_update(dir.path()).arg("--gitlab").assert().success();
    fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
    let deploy = "on: push\njobs:\n  deploy:\n    runs-on: ubuntu-latest\n    steps:\n      \
                  - run: echo deploy\n";
    fs::write(dir.path().join(".github/workflows/deploy.yml"), deploy).unwrap();

    bare_update(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("GitHub").not());
    assert!(!dir.path().join(CI_YML).exists());
    assert_eq!(
        fs::read_to_string(dir.path().join(".github/workflows/deploy.yml")).unwrap(),
        deploy
    );
}

/// A platform that can't take the jobs stops the whole update before any
/// platform is written
#[test]
fn test_one_unplannable_platform_writes_nothing() {
    let dir = project();
    fs::write(
        dir.path().join("cibox.ron"),
        "(docker_release: (platforms: [\"windows/amd64\"]))",
    )
    .unwrap();

    bare_update(dir.path())
        .args(["--github", "--gitlab"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Windows runner"));
    assert!(!dir.path().join(".github").exists());
    assert!(!dir.path().join(GITLAB_YML).exists());
}

/// Run from a subdirectory, update writes the pipeline at the repository
/// root, where the platform reads it, from the root's facts and cibox.ron
#[test]
fn test_update_from_a_subdirectory_works_at_the_repository_root() {
    let dir = project();
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(dir.path().join("cibox.ron"), "(rust_fmt: (enabled: false))").unwrap();

    update(&src)
        .assert()
        .success()
        .stdout(predicate::str::contains("working in the repository root .."));
    assert!(!src.join(".github").exists());
    let ci = fs::read_to_string(dir.path().join(CI_YML)).unwrap();
    assert!(ci.contains("cargo test"), "root facts: {ci}");
    assert!(!ci.contains("rust-fmt"), "root cibox.ron: {ci}");
    assert!(dir.path().join(RELEASE_YML).is_file());
}

/// A pipeline that isn't UTF-8 used to count as a missing one, so update
/// replaced it with a fresh pipeline and the user's own jobs were gone
#[test]
fn test_unreadable_pipeline_is_refused_instead_of_replaced() {
    let dir = project();
    let ci = dir.path().join(CI_YML);
    fs::create_dir_all(ci.parent().unwrap()).unwrap();
    // "Déploiement" in Latin-1
    let existing = b"# D\xe9ploiement\non: push\njobs:\n  deploy:\n    runs-on: ubuntu-latest\n    steps:\n    - run: ./deploy.sh\n";
    fs::write(&ci, existing).unwrap();

    update(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains(CI_YML).and(predicate::str::contains("--force")));
    assert_eq!(fs::read(&ci).unwrap(), existing);
    assert!(!dir.path().join(RELEASE_YML).exists());

    update(dir.path()).arg("--force").assert().success();
    assert!(read_yaml(&ci)["jobs"]["rust-test"].is_mapping());
}

/// Every image of a multi-stage Dockerfile is built by the one docker job on
/// each platform, and dropping a stage drops its steps again
#[test]
fn test_docker_stages_add_steps_to_the_docker_jobs() {
    let dir = project();
    let ron = dir.path().join("cibox.ron");
    fs::write(
        &ron,
        "(docker_build: (images: {\"app\": \"a/app\", \"registry\": \"a/app-registry\"}))",
    )
    .unwrap();
    let files = [
        CI_YML,
        ".gitea/workflows/ci.yml",
        GITLAB_YML,
        ".circleci/config.yml",
    ];
    let command = "docker build --target registry -t a/app-registry .";

    bare_update(dir.path())
        .args(["--github", "--gitea", "--gitlab", "--circleci"])
        .assert()
        .success();
    for file in files {
        let content = fs::read_to_string(dir.path().join(file)).unwrap();
        assert!(content.contains(command), "{file}: {content}");
        assert!(content.contains("docker build --target app -t a/app ."), "{file}: {content}");
    }
    let jobs = &read_yaml(&dir.path().join(RELEASE_YML))["jobs"];
    let docker_jobs = jobs
        .as_mapping()
        .unwrap()
        .keys()
        .filter(|id| id.as_str().unwrap().starts_with("docker-"))
        .count();
    assert_eq!(docker_jobs, 1);

    fs::write(&ron, "(docker_build: (images: {\"app\": \"a/app\"}))").unwrap();
    bare_update(dir.path()).assert().success();
    for file in files {
        let content = fs::read_to_string(dir.path().join(file)).unwrap();
        assert!(!content.contains("registry -t"), "{file}: {content}");
        assert!(content.contains("docker build --target app -t a/app ."), "{file}: {content}");
    }
}

/// `ci.yml` filters its runs by branch, so a project that merges into
/// something other than `main` or `master` needs that branch in the list
#[test]
fn test_ci_runs_on_the_default_branch() {
    let dir = project();
    let branches = |file: &str, event: &str| {
        serde_yaml::to_string(&read_yaml(&dir.path().join(file))["on"][event]).unwrap()
    };
    let default = |branch: &str| {
        let origin = dir.path().join(".git/refs/remotes/origin");
        fs::create_dir_all(&origin).unwrap();
        fs::write(origin.join("HEAD"), format!("ref: refs/remotes/origin/{branch}\n")).unwrap();
    };

    default("master");
    update(dir.path()).assert().success();
    assert_eq!(branches(CI_YML, "push"), "branches:\n- main\n- master\n");

    default("develop");
    // The triggers in a file that has some are the user's
    update(dir.path()).assert().success();
    assert_eq!(branches(CI_YML, "push"), "branches:\n- main\n- master\n");

    let mut without_triggers = read_yaml(&dir.path().join(CI_YML));
    without_triggers.as_mapping_mut().unwrap().shift_remove("on").unwrap();
    write_yaml(&dir.path().join(CI_YML), &without_triggers);
    for flag in [None, Some("--force")] {
        update(dir.path()).args(flag).assert().success();
        for event in ["push", "pull_request"] {
            assert_eq!(
                branches(CI_YML, event),
                "branches:\n- main\n- master\n- develop\n",
                "{flag:?} {event}"
            );
        }
    }
    assert_eq!(branches(RELEASE_YML, "push"), "tags:\n- v*\n");
}
