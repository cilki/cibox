//! Turn resolved rules into output files for a platform.

mod disabled;
mod merge;

pub(crate) use disabled::{header_key, uncomment_line};
pub use merge::{merge_file, Counts, MergeOutcome};

use crate::config::Platform;
use crate::error::Result;
use crate::ir::{Job, RunnerOs};
use crate::platforms::circleci::lower::lower_circleci;
use crate::platforms::github::lower::lower_github;
pub use crate::platforms::github::lower::WorkflowKind;
use crate::platforms::gitlab::lower::lower_gitlab;
use crate::rules::{enabled_jobs, ResolvedRule};
use anyhow::{bail, Context};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Which jobs `update` may touch: ownership (per [`crate::rules::Rule::owns_job_id`])
/// narrowed by an optional `--rule` selection.
pub struct JobFilter<'a> {
    pub resolved: &'a [ResolvedRule],
    /// Rule ids named with `--rule`; `None` means every rule is selected
    pub selection: Option<&'a BTreeSet<String>>,
}

impl JobFilter<'_> {
    /// cibox may touch this job: a rule owns it, and that rule is selected
    pub(crate) fn managed(&self, id: &str) -> bool {
        self.resolved.iter().any(|r| {
            r.rule.owns_job_id(id) && self.selection.is_none_or(|sel| sel.contains(r.rule.id()))
        })
    }
}

/// The planned jobs the filter lets `update` touch, with `needs` pruned to
/// jobs that are themselves included (a `--rule` selection may exclude a
/// dependency).
fn managed_jobs(file: &PlannedFile, filter: &JobFilter) -> Vec<Job> {
    let mut jobs: Vec<Job> = file
        .jobs
        .iter()
        .filter(|j| filter.managed(&j.id))
        .cloned()
        .collect();
    let ids: Vec<String> = jobs.iter().map(|j| j.id.clone()).collect();
    for job in &mut jobs {
        job.needs.retain(|n| ids.contains(n));
    }
    jobs
}

/// Reported when a resolution leaves no rule enabled, so there is nothing to
/// write anywhere.
pub const NOTHING_ENABLED: &str =
    "No rules enabled — nothing to generate. Run `cibox detect` to see why.";

/// One output file cibox manages: where it goes and the jobs it should hold.
///
/// `jobs` may be empty (e.g. a GitHub `release.yml` when no release rules are
/// enabled, or every file when no rule is enabled at all) so the update path
/// can strip stale cibox jobs from such a file.
#[derive(Debug, Clone)]
pub struct PlannedFile {
    pub path: PathBuf,
    pub jobs: Vec<Job>,
    pub kind: WorkflowKind,
}

/// Plan the output files for one platform without rendering them.
///
/// GitHub/Gitea get a `ci.yml` for branch/PR jobs and a separate `release.yml`
/// for tags-only jobs; the other platforms are single-file and gate release
/// jobs within the document.
///
/// Planning succeeds with no enabled rules: the resulting job-less files are
/// what lets `update` prune cibox's jobs out of an existing pipeline. The
/// command rejects a resolution that leaves nothing to write or prune itself.
pub fn plan(resolved: &[ResolvedRule], platform: Platform) -> Result<Vec<PlannedFile>> {
    let mut jobs = enabled_jobs(resolved);
    if platform != Platform::GitHub {
        leave_out_hosted(&mut jobs);
    }

    match platform {
        Platform::GitHub | Platform::Gitea => {
            let [ci_path, release_path]: [PathBuf; 2] = platform
                .managed_paths()
                .try_into()
                .expect("GitHub/Gitea manage ci.yml and release.yml");
            let (release, ci): (Vec<Job>, Vec<Job>) =
                jobs.into_iter().partition(|job| job.tags_only);

            Ok(vec![
                PlannedFile {
                    path: ci_path,
                    jobs: ci,
                    kind: WorkflowKind::Ci,
                },
                PlannedFile {
                    path: release_path,
                    jobs: release,
                    kind: WorkflowKind::Release,
                },
            ])
        }
        Platform::GitLab | Platform::CircleCI => {
            if let Some(job) = jobs.iter().find(|j| j.runs_on == RunnerOs::Windows) {
                bail!(
                    "job '{}' needs a Windows runner, which is only supported on GitHub/Gitea; \
                     remove \"windows/amd64\" from docker_release.platforms or switch platform",
                    job.id
                );
            }
            Ok(vec![PlannedFile {
                path: platform.output_path(),
                jobs,
                kind: WorkflowKind::Ci,
            }])
        }
    }
}

/// Drop the jobs that only run on a hosted runner the platform doesn't have
/// (see [`Job::hosted_only`]), and every reference to them
fn leave_out_hosted(jobs: &mut Vec<Job>) {
    let (left_out, kept): (Vec<Job>, Vec<Job>) =
        std::mem::take(jobs).into_iter().partition(|job| job.hosted_only);
    *jobs = kept;
    for job in jobs {
        job.needs.retain(|id| left_out.iter().all(|other| other.id != *id));
    }
}

/// Render the full canonical content of one planned file.
pub fn render_file(platform: Platform, file: &PlannedFile) -> Result<String> {
    // Gitea Actions uses the GitHub Actions workflow format
    let mut content = match platform {
        Platform::GitHub | Platform::Gitea => {
            serde_yaml::to_string(&lower_github(&file.jobs, file.kind, platform))?
        }
        Platform::GitLab => serde_yaml::to_string(&lower_gitlab(&file.jobs))?,
        Platform::CircleCI => serde_yaml::to_string(&lower_circleci(&file.jobs))?,
    };
    reconcile_required_variables(platform, &file.jobs, &mut content);
    Ok(content)
}

/// Prefix of the secrets header comment on ambient-variable platforms
const REQUIRED_VARIABLES_PREFIX: &str = "# Required CI variables: ";

/// The secrets header line the given jobs call for, newline included, or
/// `None` when no job wants any.
///
/// Credentials and plain configuration are one list here: both arrive as
/// project-level CI variables on these platforms, and the user has to define
/// either way. (Which of them to mark masked/protected is a GitLab setting,
/// not something the pipeline can state.)
fn required_variables_line(jobs: &[Job]) -> Option<String> {
    let secrets: BTreeSet<&str> = jobs
        .iter()
        .flat_map(|job| job.secrets.iter().chain(job.variables.iter()))
        .map(String::as_str)
        .collect();
    if secrets.is_empty() {
        return None;
    }
    let names = secrets.into_iter().collect::<Vec<_>>().join(", ");
    Some(format!("{REQUIRED_VARIABLES_PREFIX}{names}\n"))
}

/// Bring the secrets header of `content` in line with what the jobs require:
/// replace a stale one, drop an obsolete one, add a missing one at the top.
///
/// GitLab and CircleCI read secrets from ambient CI variables rather than
/// naming them in the pipeline, so what the jobs expect is listed in the file
/// to make setup discoverable. A no-op on the other platforms, whose lowered
/// jobs reference their secrets inline.
///
/// Freshly rendered output carries no header yet, so for [`render_file`] this
/// is a plain prepend. In a merged document the header may no longer be the
/// first line: the user can put a license comment or an `include:` above it.
/// It is updated where it stands, and any further copy is dropped.
pub(crate) fn reconcile_required_variables(platform: Platform, jobs: &[Job], content: &mut String) {
    if !matches!(platform, Platform::GitLab | Platform::CircleCI) {
        return;
    }
    let mut desired = required_variables_line(jobs);
    let mut reconciled = String::with_capacity(content.len());
    for line in content.split_inclusive('\n') {
        if line.starts_with(REQUIRED_VARIABLES_PREFIX) {
            reconciled.extend(desired.take());
        } else {
            reconciled.push_str(line);
        }
    }
    if let Some(line) = desired {
        reconciled.insert_str(0, &line);
    }
    *content = reconciled;
}

/// What `cibox update` would do to one managed file
#[derive(Debug)]
pub struct FileUpdate {
    /// Relative to the working directory
    pub path: PathBuf,
    /// The file's current content; `None` when it doesn't exist yet, or when
    /// `force` overwrites one that can't be read
    pub existing: Option<String>,
    pub change: FileChange,
}

#[derive(Debug)]
pub enum FileChange {
    /// Already matches byte for byte; left alone
    Unchanged,
    /// Merging would strip every job (see [`MergeOutcome::WouldEmpty`]).
    /// Every platform rejects a pipeline with no jobs, and nothing in the
    /// file would run anyway, so the file is deleted.
    Delete,
    /// Written with `content`. `counts` is `Some` for a merge into an
    /// existing file, `None` when the file gets the full canonical output
    /// (missing, empty, or `--force`).
    Write {
        content: String,
        counts: Option<Counts>,
    },
}

/// Decide what `cibox update` does to each file [`plan`] lists for
/// `platforms`, without writing anything — the one place that decision is
/// made, shared by the command and the editor's preview so the two can't
/// drift apart.
///
/// A missing or empty file gets the full canonical content (as does
/// `force`), narrowed to the jobs `filter` manages; a file with content is
/// merged, so cibox-managed jobs are conformed, re-added, or pruned and
/// everything the user did to it is kept. Files there is nothing to create
/// for are left out of the result.
pub fn pending_updates(
    working_dir: &Path,
    platforms: &[Platform],
    filter: &JobFilter,
    force: bool,
) -> Result<Vec<FileUpdate>> {
    // Every platform is planned before any file is read, so one refusing a
    // job (e.g. a Windows runner on GitLab) is reported ahead of whatever a
    // merge has to say
    let mut planned = Vec::new();
    for &platform in platforms {
        let files = plan(filter.resolved, platform).map_err(|e| {
            e.context(format!(
                "Failed to generate CI configuration for {}",
                platform.name()
            ))
        })?;
        planned.extend(files.into_iter().map(|file| (platform, file)));
    }

    let mut updates = Vec::new();
    for (platform, file) in &planned {
        let existing = match std::fs::read_to_string(working_dir.join(&file.path)) {
            Ok(text) => Some(text),
            Err(e) if force || e.kind() == std::io::ErrorKind::NotFound => None,
            // Not a missing file: writing a fresh one would discard the jobs
            // the user has in it
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "Failed to read {}; use --force to overwrite it",
                        file.path.display()
                    )
                })
            }
        };
        let change = match existing.as_deref() {
            Some(text) if !force && !text.trim().is_empty() => {
                match merge_file(*platform, file, filter, text)? {
                    MergeOutcome::Unchanged => FileChange::Unchanged,
                    MergeOutcome::WouldEmpty => FileChange::Delete,
                    MergeOutcome::Merged { content, counts } => FileChange::Write {
                        content,
                        counts: Some(counts),
                    },
                }
            }
            _ => {
                let fresh = PlannedFile {
                    jobs: managed_jobs(file, filter),
                    ..file.clone()
                };
                if fresh.jobs.is_empty() {
                    continue;
                }
                FileChange::Write {
                    content: render_file(*platform, &fresh)?,
                    counts: None,
                }
            }
        };
        updates.push(FileUpdate {
            path: file.path.clone(),
            existing,
            change,
        });
    }
    Ok(updates)
}

/// What `cibox update` would write into `working_dir` for one platform with
/// every rule selected: the files it would change, and their new content.
///
/// A test fixture. It goes through [`pending_updates`], so a pipeline a test
/// stands up is the one the command writes rather than one rendered a second
/// way — and a file update would leave alone is absent here too.
#[cfg(test)]
pub(crate) fn update_files(
    working_dir: &Path,
    resolved: &[ResolvedRule],
    platform: Platform,
) -> Result<Vec<(PathBuf, String)>> {
    let filter = JobFilter {
        resolved,
        selection: None,
    };
    Ok(
        pending_updates(working_dir, &[platform], &filter, false)?
            .into_iter()
            .filter_map(|update| match update.change {
                FileChange::Write { content, .. } => Some((update.path, content)),
                FileChange::Unchanged | FileChange::Delete => None,
            })
            .collect(),
    )
}

/// Put [`update_files`] on disk, where `cibox update` would have put them
#[cfg(test)]
pub(crate) fn write_update(
    working_dir: &Path,
    resolved: &[ResolvedRule],
    platform: Platform,
) -> Result<()> {
    for (path, content) in update_files(working_dir, resolved, platform)? {
        let path = working_dir.join(path);
        std::fs::create_dir_all(path.parent().expect("a pipeline file has a directory"))?;
        std::fs::write(path, content)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CiboxConfig;
    use crate::detection::ProjectFacts;
    use crate::rules::resolve;
    use std::fs;
    use tempfile::tempdir;

    /// Facts for a publishable Rust project with a Dockerfile, in a git repo
    fn full_facts() -> ProjectFacts {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(dir.path().join("Dockerfile"), "FROM rust:latest\n").unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        crate::detection::gather_facts(dir.path())
    }

    /// What `cibox update` would write for `platform` into a repository that
    /// has no pipeline on disk yet, so the only thing that can fail is
    /// planning
    fn outputs(resolved: &[ResolvedRule], platform: Platform) -> Result<Vec<(PathBuf, String)>> {
        let dir = tempdir().unwrap();
        update_files(dir.path(), resolved, platform)
    }

    #[test]
    fn test_plan_always_includes_release_file_for_github() {
        // Even with every release rule disabled, the release.yml entry is
        // planned (with no jobs) so `update` can prune stale jobs from it
        let facts = full_facts();
        let mut config = CiboxConfig::default();
        config.rust_release.enabled = Some(false);
        config.docker_release.enabled = Some(false);
        let resolved = resolve(&facts, &config);

        let planned = plan(&resolved, Platform::GitHub).unwrap();
        let release = planned
            .iter()
            .find(|f| f.path.ends_with("release.yml"))
            .expect("release.yml planned");
        assert!(release.jobs.is_empty());
        assert_eq!(release.kind, WorkflowKind::Release);

        // ...and update creates nothing for it
        let written = outputs(&resolved, Platform::GitHub).unwrap();
        assert!(written.iter().all(|(p, _)| !p.ends_with("release.yml")));
    }

    #[test]
    fn test_github_splits_ci_and_release() {
        let facts = full_facts();
        let resolved = resolve(&facts, &CiboxConfig::default());
        let outputs = outputs(&resolved, Platform::GitHub).unwrap();

        let paths: Vec<_> = outputs.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(
            paths,
            vec![
                PathBuf::from(".github/workflows/ci.yml"),
                PathBuf::from(".github/workflows/release.yml"),
            ]
        );

        let ci = &outputs[0].1;
        let release = &outputs[1].1;
        assert!(ci.contains("rust-test"), "{ci}");
        assert!(!ci.contains("rust-release"), "{ci}");
        assert!(release.contains("rust-release"), "{release}");
        assert!(release.contains("docker-release"), "{release}");
        assert!(release.contains("v*"), "{release}");
    }

    #[test]
    fn test_single_file_platforms_merge_everything() {
        let facts = full_facts();
        let resolved = resolve(&facts, &CiboxConfig::default());

        for platform in [Platform::GitLab, Platform::CircleCI] {
            let outputs = outputs(&resolved, platform).unwrap();
            assert_eq!(outputs.len(), 1, "{platform:?}");
            assert_eq!(outputs[0].0, platform.output_path());
            assert!(
                outputs[0].1.contains("Required CI variables"),
                "{platform:?} should list required secrets"
            );
        }
    }

    /// The user may put lines of their own above the secrets header. It stays
    /// the one header of the file, and follows the jobs where it stands
    #[test]
    fn test_required_variables_header_below_the_users_lines() {
        let facts = full_facts();
        let resolved = resolve(&facts, &CiboxConfig::default());
        let config = crate::config::ron_types::parse_config(
            "(docker_release: (enabled: false), rust_release: (enabled: false))",
        )
        .unwrap();
        let without_releases = resolve(&facts, &config);

        for platform in [Platform::GitLab, Platform::CircleCI] {
            let file = plan(&resolved, platform).unwrap().swap_remove(0);
            let header = required_variables_line(&file.jobs).unwrap();
            let canonical = render_file(platform, &file).unwrap();

            for above in ["# Copyright Example\n", "---\n", "# yaml-language-server: x\n\n"] {
                let edited = format!("{above}{canonical}");
                let update = |content: &str, header_is: &str| {
                    let mut content = content.to_string();
                    reconcile_required_variables(platform, &file.jobs, &mut content);
                    assert_eq!(content, edited, "{platform:?}: {header_is}");
                };
                update(&edited, "current");
                update(&edited.replace(&header, "# Required CI variables: OLD\n"), "stale");
                update(&edited.replace(&header, &header.repeat(2)), "doubled");

                let file = plan(&without_releases, platform).unwrap().swap_remove(0);
                let mut content = edited.clone();
                reconcile_required_variables(platform, &file.jobs, &mut content);
                assert_eq!(content, edited.replace(&header, ""), "{platform:?}: obsolete");

                // Not cibox's line on a platform that names secrets inline
                let mut content = edited.clone();
                reconcile_required_variables(Platform::GitHub, &file.jobs, &mut content);
                assert_eq!(content, edited);
            }
        }
    }

    #[test]
    fn test_gitlab_single_document_with_merged_stages() {
        let facts = full_facts();
        let resolved = resolve(&facts, &CiboxConfig::default());
        let outputs = outputs(&resolved, Platform::GitLab).unwrap();
        let yaml = &outputs[0].1;
        assert!(yaml.contains("rust-test"), "{yaml}");
        assert!(yaml.contains("docker-build"), "{yaml}");
        assert_eq!(yaml.matches("stages:").count(), 1, "{yaml}");
        // Strip the leading secrets comment and ensure valid YAML
        serde_yaml::from_str::<serde_yaml::Value>(yaml).unwrap();
    }

    /// Nothing enabled and nothing on disk leaves update with no file to
    /// write — which is the state the command reports as an error (covered
    /// end to end in `tests/update.rs`)
    #[test]
    fn test_no_rules_enabled_writes_nothing() {
        let facts = ProjectFacts::default();
        let resolved = resolve(&facts, &CiboxConfig::default());
        for platform in Platform::all() {
            assert!(
                outputs(&resolved, platform).unwrap().is_empty(),
                "{platform:?}"
            );
        }
    }

    #[test]
    fn test_plan_with_nothing_enabled_still_names_the_managed_files() {
        // `update` prunes through the planned files, so an empty resolution has
        // to plan them anyway — otherwise disabling every rule (or deleting the
        // last detected fact) would strand cibox's jobs in the pipeline
        let empty = ProjectFacts::default();
        let empty_resolved = resolve(&empty, &CiboxConfig::default());
        assert!(empty_resolved.iter().all(|r| !r.enabled), "fixture rot");

        let full = full_facts();
        let full_resolved = resolve(&full, &CiboxConfig::default());

        for platform in Platform::all() {
            let planned = plan(&empty_resolved, platform).unwrap();
            assert!(
                planned.iter().all(|file| file.jobs.is_empty()),
                "{platform:?} planned jobs out of nothing"
            );
            // ...and they are the same files a populated project would manage
            let paths: Vec<_> = planned.iter().map(|f| f.path.clone()).collect();
            let full_paths: Vec<_> = plan(&full_resolved, platform)
                .unwrap()
                .iter()
                .map(|f| f.path.clone())
                .collect();
            assert!(!full_paths.is_empty(), "{platform:?} manages no files");
            assert_eq!(paths, full_paths, "{platform:?}");
        }
    }

    #[test]
    fn test_all_platforms_render_valid_output() {
        let facts = full_facts();
        let resolved = resolve(&facts, &CiboxConfig::default());

        for platform in Platform::all() {
            let outputs = outputs(&resolved, platform).unwrap();
            assert!(!outputs.is_empty(), "{platform:?} produced no output");
            for (path, content) in outputs {
                serde_yaml::from_str::<serde_yaml::Value>(&content)
                    .unwrap_or_else(|e| panic!("{path:?} is not valid YAML: {e}"));
            }
        }
    }

    #[test]
    fn test_versioned_config_renders_valid_output_everywhere() {
        let facts = full_facts();
        let mut config = CiboxConfig::default();
        config.rust_test.versions = Some(vec!["1.85".to_string(), "nightly".to_string()]);
        let resolved = resolve(&facts, &config);

        for platform in Platform::all() {
            let marker = match platform {
                Platform::GitHub | Platform::Gitea => "matrix:",
                Platform::GitLab => "parallel:",
                Platform::CircleCI => "<< parameters.shell >>",
            };
            let outputs = outputs(&resolved, platform).unwrap();
            let ci = outputs
                .iter()
                .find(|(_, content)| content.contains("rust-test"))
                .unwrap_or_else(|| panic!("{platform:?} has no rust-test"));
            serde_yaml::from_str::<serde_yaml::Value>(&ci.1)
                .unwrap_or_else(|e| panic!("{platform:?} invalid YAML: {e}"));
            assert!(ci.1.contains(marker), "{platform:?}: {}", ci.1);
            // The job key stays the bare rule id
            assert!(ci.1.contains("rust-test"), "{platform:?}");
        }
    }

    #[test]
    fn test_mixed_docker_platforms_on_github() {
        let facts = full_facts();
        let mut config = CiboxConfig::default();
        config.docker_release.platforms = Some(vec![
            "linux/amd64".to_string(),
            "windows/amd64".to_string(),
        ]);
        let resolved = resolve(&facts, &config);

        let outputs = outputs(&resolved, Platform::GitHub).unwrap();
        let release = &outputs
            .iter()
            .find(|(p, _)| p.ends_with("release.yml"))
            .unwrap()
            .1;
        assert!(release.contains("docker-release-linux"), "{release}");
        assert!(release.contains("docker-release-windows"), "{release}");
        assert!(release.contains("windows-latest"), "{release}");
        assert!(release.contains("imagetools create"), "{release}");
        assert!(release.contains("needs:"), "{release}");
    }

    #[test]
    fn test_windows_platform_errors_outside_github() {
        let facts = full_facts();
        let mut config = CiboxConfig::default();
        config.docker_release.platforms =
            Some(vec!["windows/amd64".to_string()]);
        let resolved = resolve(&facts, &config);

        for platform in [Platform::GitLab, Platform::CircleCI] {
            // The whole chain: the refusal sits under the platform it is for
            let err = format!("{:#}", outputs(&resolved, platform).unwrap_err());
            assert!(err.contains(platform.name()), "{platform:?}: {err}");
            assert!(err.contains("Windows runner"), "{platform:?}: {err}");
        }
        // GitHub and Gitea are fine
        outputs(&resolved, Platform::GitHub).unwrap();
        outputs(&resolved, Platform::Gitea).unwrap();
    }

    /// A job for a runner only GitHub has would refuse to generate on GitLab
    /// and CircleCI, and wait forever on Gitea, along with the job needing it
    #[test]
    fn test_hosted_jobs_are_left_out_where_there_is_no_runner() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[build-system]\nrequires = [\"maturin\"]\n[project]\nname = \"p\"\n",
        )
        .unwrap();
        let facts = crate::detection::gather_facts(dir.path());
        let resolved = resolve(&facts, &CiboxConfig::default());

        for platform in Platform::all() {
            let release = plan(&resolved, platform).unwrap().pop().unwrap();
            let sdist = release.jobs.iter().find(|j| j.id == "python-release").unwrap();
            let expected: &[&str] = match platform {
                Platform::GitHub => {
                    &["python-release-linux", "python-release-macos", "python-release-windows"]
                }
                _ => &["python-release-linux"],
            };
            assert_eq!(sdist.needs, expected, "{platform:?}");
            let wheels: Vec<&str> = release
                .jobs
                .iter()
                .map(|j| j.id.as_str())
                .filter(|id| id.starts_with("python-release-"))
                .collect();
            assert_eq!(wheels, expected, "{platform:?}");

            let yaml = render_file(platform, &release).unwrap();
            assert_eq!(yaml.contains("macos-latest"), platform == Platform::GitHub, "{yaml}");
        }
    }

    #[test]
    fn test_aur_release_renders_valid_output_everywhere() {
        let facts = full_facts();
        let mut config = CiboxConfig::default();
        config.aur_release.enabled = Some(true);
        let resolved = resolve(&facts, &config);

        for platform in Platform::all() {
            let outputs = outputs(&resolved, platform).unwrap();
            let (path, content) = outputs
                .iter()
                .find(|(_, content)| content.contains("aur-release"))
                .unwrap_or_else(|| panic!("{platform:?} has no aur-release"));
            serde_yaml::from_str::<serde_yaml::Value>(content)
                .unwrap_or_else(|e| panic!("{platform:?} invalid YAML: {e}"));
            // Tag-gated, so GitHub/Gitea route it to release.yml; the secret
            // is referenced on GitHub/Gitea and documented on the others
            match platform {
                Platform::GitHub | Platform::Gitea => {
                    assert!(path.ends_with("release.yml"), "{platform:?}: {path:?}");
                    assert!(
                        content.contains("secrets.AUR_SSH_PRIVATE_KEY"),
                        "{platform:?}: {content}"
                    );
                }
                Platform::GitLab | Platform::CircleCI => {
                    assert!(
                        content.contains("Required CI variables")
                            && content.contains("AUR_SSH_PRIVATE_KEY"),
                        "{platform:?}: {content}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_repo_config_parses_and_generates() {
        // The repo's own cibox.ron should parse and generate everywhere
        let config =
            crate::config::ron_types::parse_config(include_str!("../../../cibox.ron")).unwrap();
        let facts = full_facts();
        let resolved = resolve(&facts, &config);
        for platform in Platform::all() {
            let outputs = outputs(&resolved, platform).unwrap();
            assert!(!outputs.is_empty(), "{platform:?} produced no output");
        }
    }
}
