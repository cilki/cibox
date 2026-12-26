use super::Rule;
use crate::detection::ProjectFacts;
use crate::ir::{Job, Shell, Stage, Step};

/// The dev shell of a job that builds: cmake, beside the C/C++ toolchain
/// and make that every shell has. The libraries a project links against
/// come from `nix.packages` in cibox.ron.
fn build_shell() -> Shell {
    Shell::new(&["cmake"])
}

fn is_cmake(facts: &ProjectFacts) -> bool {
    facts.cmake.is_some()
}

/// Run the ctest suite
pub struct CmakeTest;

impl Rule for CmakeTest {
    fn id(&self) -> &'static str {
        "cmake-test"
    }

    fn name(&self) -> &'static str {
        "CTest"
    }

    fn description(&self) -> &'static str {
        "Configure, build, and run ctest"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        facts.cmake.as_ref().is_some_and(|c| c.has_tests)
    }

    fn jobs(&self, _facts: &ProjectFacts) -> Vec<Job> {
        vec![Job::new(self.id(), self.name(), Stage::Test)
            .with_shell(build_shell())
            .with_timeout(30)
            .with_steps(vec![
                Step::checkout(),
                Step::run("Configure", "cmake -B build -DCMAKE_BUILD_TYPE=Debug"),
                Step::run("Build", "cmake --build build -j$(nproc)"),
                Step::run("Run tests", "ctest --test-dir build --output-on-failure"),
            ])]
    }
}

/// Compile with CMake
pub struct CmakeBuild;

impl Rule for CmakeBuild {
    fn id(&self) -> &'static str {
        "cmake-build"
    }

    fn name(&self) -> &'static str {
        "CMake build"
    }

    fn description(&self) -> &'static str {
        "Configure and build with CMake in Release mode"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        is_cmake(facts)
    }

    fn jobs(&self, _facts: &ProjectFacts) -> Vec<Job> {
        vec![Job::new(self.id(), self.name(), Stage::Build)
            .with_shell(build_shell())
            .with_timeout(30)
            .with_steps(vec![
                Step::checkout(),
                Step::run("Configure", "cmake -B build -DCMAKE_BUILD_TYPE=Release"),
                Step::run("Build", "cmake --build build -j$(nproc)"),
            ])]
    }
}

const FMT_COMMAND: &str = "git ls-files -z '*.c' '*.cc' '*.cpp' '*.cxx' '*.h' '*.hh' '*.hpp' \
                           | xargs -0 -r clang-format --dry-run -Werror";

/// Check formatting with clang-format
pub struct CmakeFmt;

impl Rule for CmakeFmt {
    fn id(&self) -> &'static str {
        "cmake-fmt"
    }

    fn name(&self) -> &'static str {
        "clang-format"
    }

    fn description(&self) -> &'static str {
        "Check formatting with clang-format (requires .clang-format)"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        facts.cmake.as_ref().is_some_and(|c| c.has_clang_format)
    }

    fn jobs(&self, _facts: &ProjectFacts) -> Vec<Job> {
        vec![Job::new(self.id(), self.name(), Stage::Lint)
            .source_only()
            // clang-format is part of nixpkgs' clang-tools
            .with_shell(Shell::new(&["clang-tools"]))
            .with_timeout(10)
            .with_steps(vec![
                Step::checkout(),
                // NUL-delimited: newline-separated output gets split on spaces
                // by xargs, and git quotes non-ASCII names as octal escapes,
                // so clang-format would be handed paths that don't exist.
                Step::run("Check formatting", FMT_COMMAND),
            ])]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::CIBOX_IMAGE;
    use std::fs;
    use tempfile::tempdir;

    fn facts_with(files: &[(&str, &str)]) -> ProjectFacts {
        let dir = tempdir().unwrap();
        for (name, contents) in files {
            fs::write(dir.path().join(name), contents).unwrap();
        }
        crate::detection::gather_facts(dir.path())
    }

    #[test]
    fn test_detect_from_cmakelists() {
        let facts = facts_with(&[("CMakeLists.txt", "project(app)\n")]);
        assert!(CmakeBuild.detect(&facts));
        assert!(!CmakeTest.detect(&facts));
        assert!(!CmakeFmt.detect(&facts));
        assert!(!CmakeBuild.detect(&ProjectFacts::default()));
    }

    #[test]
    fn test_detect_tests_and_fmt() {
        let facts = facts_with(&[
            ("CMakeLists.txt", "project(app)\nenable_testing()\n"),
            (".clang-format", "BasedOnStyle: LLVM\n"),
        ]);
        assert!(CmakeTest.detect(&facts));
        assert!(CmakeFmt.detect(&facts));
    }

    #[test]
    fn test_job_shapes() {
        let jobs = CmakeTest.jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].id, "cmake-test");
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(jobs[0].shell, Some(Shell::new(&["cmake"])));
        assert!(jobs[0].steps.iter().any(|s| matches!(
            s,
            Step::Run { command, .. } if command.starts_with("ctest")
        )));
        assert_eq!(
            CmakeBuild.jobs(&ProjectFacts::default())[0].stage,
            Stage::Build
        );
        assert_eq!(
            CmakeFmt.jobs(&ProjectFacts::default())[0].stage,
            Stage::Lint
        );
    }

    /// Every shell has the compilers but not the tools the jobs call: those
    /// are packages of each job's shell (clang-format is part of
    /// clang-tools), so no step installs them
    #[test]
    fn test_jobs_run_their_tools_from_their_shell() {
        let facts = ProjectFacts::default();
        for (job, package, first) in [
            (&CmakeTest.jobs(&facts)[0], "cmake", "cmake -B build"),
            (&CmakeBuild.jobs(&facts)[0], "cmake", "cmake -B build"),
            (&CmakeFmt.jobs(&facts)[0], "clang-tools", "git ls-files"),
        ] {
            assert_eq!(job.image.as_deref(), Some(CIBOX_IMAGE), "{}", job.id);
            assert_eq!(job.shell, Some(Shell::new(&[package])), "{}", job.id);
            assert_eq!(job.steps[0], Step::checkout(), "{}", job.id);
            assert!(
                matches!(&job.steps[1], Step::Run { command, .. } if command.starts_with(first)),
                "{}: {:?}",
                job.id,
                job.steps[1]
            );
            for step in &job.steps {
                assert!(
                    !matches!(step, Step::Run { command, .. } if command.contains("install")),
                    "{}: {step:?}",
                    job.id
                );
            }
        }
    }

    /// Run the format step in a repo with awkward file names, against a
    /// clang-format stub that fails on any path that doesn't exist and
    /// prints the ones it was handed
    #[test]
    fn test_fmt_step_hands_clang_format_real_paths() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        let bin = dir.path().join("bin");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("clang-format");
        fs::write(
            &stub,
            "#!/bin/sh\nfor f; do case \"$f\" in -*) ;; *) [ -f \"$f\" ] || exit 1; echo \"$f\";; esac; done\n",
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let names = ["src/main.c", "src/my file.c", "src/café.h"];
        for name in names {
            fs::write(repo.join(name), "int x;\n").unwrap();
        }
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);

        let command = CmakeFmt.jobs(&ProjectFacts::default())[0]
            .steps
            .iter()
            .find_map(|step| match step {
                Step::Run { name, command } if name == "Check formatting" => Some(command.clone()),
                _ => None,
            })
            .unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = Command::new("bash")
            .args(["-eo", "pipefail", "-c", &command])
            .env("PATH", path)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success(), "format step failed: {output:?}");
        let mut seen: Vec<_> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        seen.sort();
        let mut expected: Vec<_> = names.iter().map(|n| n.to_string()).collect();
        expected.sort();
        assert_eq!(seen, expected);
    }
}
