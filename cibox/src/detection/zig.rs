use std::fs;
use std::path::Path;

/// Facts about a Zig project (build.zig)
#[derive(Debug, Clone, Default)]
pub struct ZigFacts {
    /// Whether build.zig declares a `test` step for `zig build test` to run
    pub has_test_step: bool,
    /// `.minimum_zig_version` from build.zig.zon, verbatim (e.g. "0.15.1"):
    /// the release the build script was written against. `zig init` writes
    /// the running zig's version there.
    pub minimum_version: Option<String>,
}

pub(super) fn gather(path: &Path) -> Option<ZigFacts> {
    let build = path.join("build.zig");
    if !build.is_file() {
        return None;
    }
    Some(ZigFacts {
        has_test_step: fs::read_to_string(&build).is_ok_and(|s| declares_test_step(&s)),
        minimum_version: fs::read_to_string(path.join("build.zig.zon"))
            .ok()
            .and_then(|zon| minimum_zig_version(&zon)),
    })
}

/// The string value of `.minimum_zig_version` in a build.zig.zon, ignoring
/// `//` comments (ZON has no other kind) and whitespace around the `=`
fn minimum_zig_version(zon: &str) -> Option<String> {
    zon.lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .find_map(|line| {
            let rest = line.split_once(".minimum_zig_version")?.1.trim_start();
            let rest = rest.strip_prefix('=')?.trim_start().strip_prefix('"')?;
            let (version, _) = rest.split_once('"')?;
            (!version.is_empty()).then(|| version.to_string())
        })
}

/// Whether a build script registers a top-level step named `test`.
///
/// `zig build test` only works when the script declares one — `zig init`'s
/// template does, but nothing makes a project keep it, and without it the
/// command fails with "no step named 'test'". Steps are declared with
/// `b.step("test", ...)`, whatever the builder is called and however the call
/// is wrapped, so whitespace is ignored when matching.
fn declares_test_step(build_zig: &str) -> bool {
    let compact: String = build_zig.split_whitespace().collect();
    compact.contains(".step(\"test\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_no_build_zig() {
        let dir = tempdir().unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_build_zig_detected() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("build.zig"), "pub fn build() void {}\n").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(!facts.has_test_step);
        assert_eq!(facts.minimum_version, None);
    }

    #[test]
    fn test_minimum_version_from_build_zig_zon() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("build.zig"), "pub fn build() void {}\n").unwrap();
        // As `zig init` writes it
        fs::write(
            dir.path().join("build.zig.zon"),
            ".{\n    .name = .app,\n    .version = \"0.0.0\",\n    \
             // .minimum_zig_version = \"0.11.0\",\n    \
             .minimum_zig_version = \"0.17.1\",\n    .paths = .{\"\"},\n}\n",
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.minimum_version.as_deref(), Some("0.17.1"));

        assert_eq!(
            minimum_zig_version(".{ .minimum_zig_version=\"0.16.0-dev.42+abc\" }"),
            Some("0.16.0-dev.42+abc".to_string())
        );
        assert_eq!(minimum_zig_version(".{ .version = \"1.0.0\" }"), None);
    }

    #[test]
    fn test_test_step_detected() {
        // As `zig init` writes it
        assert!(declares_test_step(
            "    const test_step = b.step(\"test\", \"Run unit tests\");\n"
        ));
        // A differently named builder, the call wrapped over lines
        assert!(declares_test_step(
            "const t = builder.step(\n    \"test\",\n    \"Run tests\",\n);\n"
        ));
        // Other steps, or a test artifact with no step to run it, don't count
        assert!(!declares_test_step(
            "const run_step = b.step(\"run\", \"Run the app\");\n\
             const tests = b.addTest(.{ .root_module = mod });\n\
             const s = b.step(\"test-integration\", \"\");\n"
        ));
    }
}
