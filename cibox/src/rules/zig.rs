use super::Rule;
use crate::detection::ProjectFacts;
use crate::ir::{Job, Stage, Step};

fn is_zig(facts: &ProjectFacts) -> bool {
    facts.zig.is_some()
}

/// A zig release the jobs can install, with ziglang.org's checksums for its
/// two Linux tarballs
struct ZigRelease {
    version: &'static str,
    sha256_x86_64: &'static str,
    sha256_aarch64: &'static str,
    /// Releases before 0.14 name their tarballs `zig-linux-<arch>-<version>`
    /// rather than `zig-<arch>-linux-<version>`
    os_first: bool,
}

impl ZigRelease {
    fn minor(&self) -> Option<(u64, u64)> {
        major_minor(self.version)
    }
}

/// The releases the jobs pick from, oldest first: the newest patch release
/// of each minor. build.zig's API breaks between minor versions, so a
/// project is built with the minor its build.zig.zon names, not the newest.
const ZIG_RELEASES: &[ZigRelease] = &[
    ZigRelease {
        version: "0.12.1",
        sha256_x86_64: "8860fc9725c2d9297a63008f853e9b11e3c5a2441217f99c1e3104cc6fa4a443",
        sha256_aarch64: "27d4fef393e8d8b5f3b1d19f4dd43bfdb469b4ed17bbc4c2283c1b1fe650ef7f",
        os_first: true,
    },
    ZigRelease {
        version: "0.13.0",
        sha256_x86_64: "d45312e61ebcc48032b77bc4cf7fd6915c11fa16e4aad116b66c9468211230ea",
        sha256_aarch64: "041ac42323837eb5624068acd8b00cd5777dac4cf91179e8dad7a7e90dd0c556",
        os_first: true,
    },
    ZigRelease {
        version: "0.14.1",
        sha256_x86_64: "24aeeec8af16c381934a6cd7d95c807a8cb2cf7df9fa40d359aa884195c4716c",
        sha256_aarch64: "f7a654acc967864f7a050ddacfaa778c7504a0eca8d2b678839c21eea47c992b",
        os_first: false,
    },
    ZigRelease {
        version: "0.15.2",
        sha256_x86_64: "02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239",
        sha256_aarch64: "958ed7d1e00d0ea76590d27666efbf7a932281b3d7ba0c6b01b0ff26498f667f",
        os_first: false,
    },
    ZigRelease {
        version: "0.16.0",
        sha256_x86_64: "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00",
        sha256_aarch64: "ea4b09bfb22ec6f6c6ceac57ab63efb6b46e17ab08d21f69f3a48b38e1534f17",
        os_first: false,
    },
    ZigRelease {
        version: "0.17.1",
        sha256_x86_64: "3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a",
        sha256_aarch64: "a1546d5646eb184437918d6635ca6b762a0e889eac09cef720ee7a1ed3fe7795",
        os_first: false,
    },
];

/// `(major, minor)` of a version like "0.15.1" or "0.16.0-dev.42+abc"
fn major_minor(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.trim().split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The release for a project whose build.zig.zon declares `minimum`: the
/// newest patch of that minor. A project that declares nothing gets the
/// newest release; one older than every listed minor gets the oldest, and
/// one newer than all of them the newest, which is the closest there is.
fn release_for(facts: &ProjectFacts) -> &'static ZigRelease {
    let newest = ZIG_RELEASES.last().expect("at least one zig release");
    let Some(wanted) = facts
        .zig
        .as_ref()
        .and_then(|z| z.minimum_version.as_deref())
        .and_then(major_minor)
    else {
        return newest;
    };
    ZIG_RELEASES
        .iter()
        .find(|release| release.minor().is_some_and(|minor| minor >= wanted))
        .unwrap_or(newest)
}

/// Zig has no official image, so every job installs the release the project
/// asks for into DEBIAN_IMAGE
fn install_zig(facts: &ProjectFacts) -> Step {
    let release = release_for(facts);
    let version = release.version;
    let tarball = if release.os_first {
        format!("zig-linux-$arch-{version}.tar.xz")
    } else {
        format!("zig-$arch-linux-{version}.tar.xz")
    };
    Step::run(
        "Install zig",
        format!(
            "case \"$(uname -m)\" in \
             x86_64) arch=x86_64; sum={x86_64} ;; \
             aarch64) arch=aarch64; sum={aarch64} ;; \
             *) echo \"No zig build for $(uname -m)\" >&2; exit 1 ;; esac; \
             curl -fsSL \"https://ziglang.org/download/{version}/{tarball}\" -o /tmp/zig.tar.xz && \
             echo \"$sum  /tmp/zig.tar.xz\" | sha256sum -c - && \
             mkdir -p /usr/local/zig && \
             tar -xJf /tmp/zig.tar.xz -C /usr/local/zig --strip-components=1 && \
             ln -sf /usr/local/zig/zig /usr/local/bin/zig && \
             rm /tmp/zig.tar.xz",
            x86_64 = release.sha256_x86_64,
            aarch64 = release.sha256_aarch64,
        ),
    )
}

/// Compiling jobs share a project-relative cache; the global (package) cache
/// is redirected into the workspace so GitLab can cache it too
fn cached(job: Job) -> Job {
    job.with_env("ZIG_GLOBAL_CACHE_DIR", ".zig-global-cache")
        .with_cache(
            "zig-cache",
            vec![".zig-cache/".to_string(), ".zig-global-cache/".to_string()],
        )
}

/// Run the test suite with `zig build test`
pub struct ZigTest;

impl Rule for ZigTest {
    fn id(&self) -> &'static str {
        "zig-test"
    }

    fn name(&self) -> &'static str {
        "Zig test"
    }

    fn description(&self) -> &'static str {
        "Run zig build test on every push"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        // `zig build test` fails outright when build.zig declares no such step
        facts.zig.as_ref().is_some_and(|z| z.has_test_step)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        vec![cached(
            Job::new(self.id(), self.name(), Stage::Test)
                .with_image(super::DEBIAN_IMAGE)
                .with_timeout(30)
                .with_steps(vec![
                    Step::checkout(),
                    install_zig(facts),
                    Step::run("Run tests", "zig build test"),
                ]),
        )]
    }
}

/// Check formatting with zig fmt
pub struct ZigFmt;

impl Rule for ZigFmt {
    fn id(&self) -> &'static str {
        "zig-fmt"
    }

    fn name(&self) -> &'static str {
        "Zig fmt"
    }

    fn description(&self) -> &'static str {
        "Check formatting with zig fmt"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        is_zig(facts)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        vec![Job::new(self.id(), self.name(), Stage::Lint)
            .with_image(super::DEBIAN_IMAGE)
            .with_timeout(10)
            .with_steps(vec![
                Step::checkout(),
                install_zig(facts),
                Step::run("Check formatting", "zig fmt --check ."),
            ])]
    }
}

/// Compile the default build steps
pub struct ZigBuild;

impl Rule for ZigBuild {
    fn id(&self) -> &'static str {
        "zig-build"
    }

    fn name(&self) -> &'static str {
        "Zig build"
    }

    fn description(&self) -> &'static str {
        "Compile with zig build --release=safe and upload zig-out as CI artifacts"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        is_zig(facts)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        vec![cached(
            Job::new(self.id(), self.name(), Stage::Build)
                .with_image(super::DEBIAN_IMAGE)
                .with_timeout(15)
                // Everything the build script installs lands in zig-out
                .with_artifacts(vec!["zig-out/".to_string()])
                .with_steps(vec![
                    Step::checkout(),
                    install_zig(facts),
                    Step::run("Build", "zig build --release=safe"),
                ]),
        )]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_detect_from_build_zig() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("build.zig"), "pub fn build() void {}\n").unwrap();
        let facts = crate::detection::gather_facts(dir.path());
        // No test step: `zig build test` would fail with "no step named 'test'"
        assert!(!ZigTest.detect(&facts));
        assert!(ZigFmt.detect(&facts));
        assert!(ZigBuild.detect(&facts));
        assert!(!ZigTest.detect(&ProjectFacts::default()));

        fs::write(
            dir.path().join("build.zig"),
            "pub fn build(b: *std.Build) void {\n    \
             const test_step = b.step(\"test\", \"Run unit tests\");\n}\n",
        )
        .unwrap();
        let facts = crate::detection::gather_facts(dir.path());
        assert!(ZigTest.detect(&facts));
    }

    #[test]
    fn test_job_shapes() {
        let jobs = ZigTest.jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].id, "zig-test");
        assert_eq!(jobs[0].image.as_deref(), Some(super::super::DEBIAN_IMAGE));
        assert!(jobs[0]
            .env
            .contains(&("ZIG_GLOBAL_CACHE_DIR".into(), ".zig-global-cache".into())));
        assert_eq!(ZigFmt.jobs(&ProjectFacts::default())[0].stage, Stage::Lint);
        let build = &ZigBuild.jobs(&ProjectFacts::default())[0];
        assert_eq!(build.stage, Stage::Build);
        // Build jobs compile in release mode and upload their outputs
        assert!(build.steps.iter().any(|s| matches!(
            s,
            Step::Run { command, .. } if command == "zig build --release=safe"
        )));
        assert_eq!(build.artifacts, vec!["zig-out/"]);
    }

    /// DEBIAN_IMAGE has no zig: every job installs it before running it
    #[test]
    fn test_jobs_install_zig_first() {
        let facts = ProjectFacts::default();
        for job in [
            &ZigTest.jobs(&facts)[0],
            &ZigFmt.jobs(&facts)[0],
            &ZigBuild.jobs(&facts)[0],
        ] {
            let names: Vec<&str> = job
                .steps
                .iter()
                .filter_map(|s| match s {
                    Step::Run { name, .. } => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(names[0], "Install zig", "{}: {names:?}", job.id);
        }
        let Step::Run { command, .. } = install_zig(&facts) else {
            unreachable!()
        };
        let newest = ZIG_RELEASES.last().unwrap();
        assert!(command.contains(newest.sha256_x86_64) && command.contains(newest.sha256_aarch64));
        assert!(command.contains("sha256sum -c"));
    }

    fn requiring(minimum: Option<&str>) -> ProjectFacts {
        ProjectFacts {
            zig: Some(crate::detection::ZigFacts {
                has_test_step: true,
                minimum_version: minimum.map(str::to_string),
            }),
            ..ProjectFacts::default()
        }
    }

    /// A project written for one minor doesn't build with another: `zig
    /// init` on 0.17 calls `Run.addPassthruArgs`, which 0.15 doesn't have.
    /// Every job installs the minor build.zig.zon names, at its newest patch.
    #[test]
    fn test_jobs_install_the_minor_build_zig_zon_names() {
        for (minimum, installed) in [
            (Some("0.17.1"), "0.17.1"),
            (Some("0.15.1"), "0.15.2"),
            (Some("0.16.0-dev.1234+abcdef"), "0.16.0"),
            (Some("0.14.0"), "0.14.1"),
            // Older than anything listed: the oldest is the closest
            (Some("0.11.0"), "0.12.1"),
            // Newer than anything listed: the newest is the closest
            (Some("0.99.0"), "0.17.1"),
            (Some("garbage"), "0.17.1"),
            (None, "0.17.1"),
        ] {
            let facts = requiring(minimum);
            assert_eq!(release_for(&facts).version, installed, "{minimum:?}");
            for job in [
                &ZigTest.jobs(&facts)[0],
                &ZigFmt.jobs(&facts)[0],
                &ZigBuild.jobs(&facts)[0],
            ] {
                let Step::Run { command, .. } = &job.steps[1] else {
                    panic!("{}: {:?}", job.id, job.steps[1])
                };
                assert!(
                    command.contains(&format!("https://ziglang.org/download/{installed}/")),
                    "{}, {minimum:?}: {command}",
                    job.id
                );
            }
        }
    }

    /// ziglang.org swapped the os and arch in its tarball names with 0.14
    #[test]
    fn test_tarball_names_follow_the_release() {
        let command = |minimum| match install_zig(&requiring(Some(minimum))) {
            Step::Run { command, .. } => command,
            step => panic!("{step:?}"),
        };
        assert!(command("0.13.0")
            .contains("https://ziglang.org/download/0.13.0/zig-linux-$arch-0.13.0.tar.xz"));
        assert!(command("0.14.0")
            .contains("https://ziglang.org/download/0.14.1/zig-$arch-linux-0.14.1.tar.xz"));
    }

    /// One release per minor, oldest first, so `release_for` can take the
    /// first that is new enough
    #[test]
    fn test_releases_are_ordered_one_per_minor() {
        let minors: Vec<_> = ZIG_RELEASES.iter().map(|r| r.minor().unwrap()).collect();
        assert!(minors.windows(2).all(|w| w[0] < w[1]), "{minors:?}");
        for release in ZIG_RELEASES {
            for sum in [release.sha256_x86_64, release.sha256_aarch64] {
                assert!(
                    sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()),
                    "{}: {sum}",
                    release.version
                );
            }
        }
    }
}
