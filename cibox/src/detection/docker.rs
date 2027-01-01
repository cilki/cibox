use parse_dockerfile::{Flag, Instruction, Source, Stage};
use regex::{Captures, Regex};
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path};
use std::process::Command;
use std::sync::LazyLock;

/// Facts about a Docker build (a Dockerfile in the project root)
#[derive(Debug, Clone)]
pub struct DockerFacts {
    /// Filename of the Dockerfile found (e.g. "Dockerfile")
    pub dockerfile: String,
    /// A path its last stage is built from that a checkout of the project
    /// doesn't have, usually a binary that something else builds first
    /// (goreleaser, a Makefile). `docker build` fails on it.
    pub missing_source: Option<String>,
}

pub(super) fn gather(path: &Path, submodules: &[String]) -> Option<DockerFacts> {
    let name = ["Dockerfile", "dockerfile", "Containerfile"]
        .into_iter()
        .find(|name| path.join(name).is_file())?;
    let sources = fs::read_to_string(path.join(name))
        .map(|text| copied_paths(&text))
        .unwrap_or_default();
    Some(DockerFacts {
        dockerfile: name.to_string(),
        missing_source: missing_source(path, submodules, sources),
    })
}

/// The first of `sources` that isn't there or that git ignores. A submodule
/// may not be checked out here, but the job's is.
fn missing_source(path: &Path, submodules: &[String], sources: Vec<String>) -> Option<String> {
    let (present, absent): (Vec<String>, Vec<String>) = sources
        .into_iter()
        .filter(|source| !submodules.iter().any(|s| Path::new(source).starts_with(s)))
        .partition(|source| path.join(source).symlink_metadata().is_ok());
    absent.into_iter().next().or_else(|| ignored(path, &present))
}

/// The first of `paths` that git ignores and doesn't track all the same.
/// None when git can't say.
fn ignored(path: &Path, paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["check-ignore", "--"])
        .args(paths)
        .output()
        .ok()?;
    let listed = String::from_utf8(output.stdout).ok()?;
    listed.lines().next().map(str::to_string)
}

/// The paths a Dockerfile copies from the project, relative to its root, when
/// its last stage is built for linux/amd64 without build arguments.
///
/// Leaves out what can't be told from the file: a path with a variable it
/// doesn't set, and a wildcard, which may match nothing (`yarn.lock*`).
fn copied_paths(dockerfile: &str) -> Vec<String> {
    let Ok(dockerfile) = parse_dockerfile::parse(dockerfile) else {
        return Vec::new();
    };
    // What docker sets by itself
    let mut variables: HashMap<String, String> = ["BUILD", "TARGET"]
        .iter()
        .flat_map(|machine| {
            [("PLATFORM", "linux/amd64"), ("OS", "linux"), ("ARCH", "amd64"), ("VARIANT", "")]
                .map(|(name, value)| (format!("{machine}{name}"), value.to_string()))
        })
        .collect();
    for arg in dockerfile.global_args() {
        declare_args(&arg.arguments.value, &mut variables);
    }
    let stages: Vec<Stage> = dockerfile.stages().collect();
    let built = built_stages(&stages);
    let mut paths = Vec::new();

    for (stage, built) in stages.iter().zip(built) {
        for instruction in stage.instructions {
            match instruction {
                Instruction::Arg(arg) => declare_args(&arg.arguments.value, &mut variables),
                // Overrides an ARG, with a value that may come from the image
                Instruction::Env(env) => {
                    for word in env.arguments.value.split_whitespace() {
                        variables.remove(word.split('=').next().unwrap_or_default());
                    }
                }
                _ => {}
            }
            // With `--from` they are another stage's files, or another image's
            if let (true, Some((None, sources))) = (built, copy_sources(instruction)) {
                paths.extend(sources.iter().filter_map(|source| match source {
                    Source::Path(path) => project_path(&expand(&path.value, &variables)?),
                    _ => None,
                }));
            }
        }
    }
    paths
}

/// Which stages docker builds to get the last one: it skips those that no
/// `FROM` or `COPY --from` leads to
fn built_stages(stages: &[Stage]) -> Vec<bool> {
    let mut built = vec![false; stages.len()];
    if let Some(last) = built.last_mut() {
        *last = true;
    }
    // A stage can only refer to those before it
    for (i, stage) in stages.iter().enumerate().rev() {
        if !built[i] {
            continue;
        }
        let copied_from = stage.instructions.iter().filter_map(|step| copy_sources(step)?.0);
        for reference in copied_from.chain([&*stage.from.image.value]) {
            let named = stages[..i].iter().position(|stage| {
                let name = stage.from.as_.as_ref().map(|(_, name)| &name.value);
                name.is_some_and(|name| name.eq_ignore_ascii_case(reference))
            });
            if let Some(stage) = named.or(reference.parse().ok()).filter(|&stage| stage < i) {
                built[stage] = true;
            }
        }
    }
    built
}

/// The `--from` and the sources of a COPY or ADD
fn copy_sources<'a>(instruction: &'a Instruction) -> Option<(Option<&'a str>, &'a [Source<'a>])> {
    let (options, sources): (&[Flag], &[Source]) = match instruction {
        Instruction::Copy(copy) => (&copy.options, &copy.src),
        Instruction::Add(add) => (&add.options, &add.src),
        _ => return None,
    };
    let from = options.iter().find(|option| option.name.value == "from");
    Some((from.and_then(|from| from.value.as_ref()).map(|from| &*from.value), sources))
}

/// Record the variables of an `ARG` instruction. One without a default keeps
/// the value it has, and is empty if it has none.
fn declare_args(arguments: &str, variables: &mut HashMap<String, String>) {
    static ARG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"([[:word:]]+)(?:=("[^"]*"|'[^']*'|[^[:space:]]*))?"#).unwrap());
    for arg in ARG.captures_iter(arguments) {
        let name = arg[1].to_string();
        match arg.get(2) {
            None => {
                variables.entry(name).or_default();
            }
            Some(default) => {
                let default = default.as_str().trim_matches(['"', '\'']);
                match expand(default, variables) {
                    Some(value) => variables.insert(name, value),
                    None => variables.remove(&name),
                };
            }
        }
    }
}

/// `text` with its `$NAME` and `${NAME}` replaced, None when one has no known
/// value or is written in another form (`${NAME:-default}`)
fn expand(text: &str, variables: &HashMap<String, String>) -> Option<String> {
    static VARIABLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\$(?:([[:word:]]+)|\{([[:word:]]+)\})").unwrap());
    let expanded = VARIABLE.replace_all(text, |name: &Captures| {
        let name = name.get(1).or(name.get(2)).map_or("", |name| name.as_str());
        variables.get(name).map_or("$", String::as_str).to_string()
    });
    (!expanded.contains('$')).then(|| expanded.into_owned())
}

/// A source of a COPY or ADD as a path relative to the project root. None for
/// the root itself, a URL, a wildcard, and a path with `..` or an escape.
fn project_path(source: &str) -> Option<String> {
    if source.contains(['*', '?', '[', ':', '\\']) {
        return None;
    }
    let mut names = Vec::new();
    for component in Path::new(source).components() {
        match component {
            Component::Normal(name) => names.push(name.to_str()?),
            Component::CurDir | Component::RootDir => {}
            _ => return None,
        }
    }
    (!names.is_empty()).then(|| names.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{tempdir, TempDir};

    fn project(dockerfile: &str, files: &[&str]) -> TempDir {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("Dockerfile"), dockerfile).unwrap();
        for file in files {
            let file = dir.path().join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        dir
    }

    fn missing(dockerfile: &str, files: &[&str]) -> Option<String> {
        gather(project(dockerfile, files).path(), &[]).unwrap().missing_source
    }

    fn git(dir: &TempDir, args: &[&str]) {
        let status = Command::new("git").args(args).current_dir(dir.path()).status().unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn test_no_dockerfile() {
        let dir = tempdir().unwrap();
        assert!(gather(dir.path(), &[]).is_none());
    }

    #[test]
    fn test_dockerfile_found() {
        let facts = gather(project("FROM alpine\n", &[]).path(), &[]).unwrap();
        assert_eq!(facts.dockerfile, "Dockerfile");
        assert_eq!(facts.missing_source, None);
    }

    /// The Dockerfiles of charmbracelet/glow, aquasecurity/trivy,
    /// prometheus/node_exporter and traefik, cut down
    #[test]
    fn test_prebuilt_binary_is_missing() {
        for (dockerfile, expected) in [
            ("FROM scratch\nCOPY glow /usr/local/bin/glow\n", "glow"),
            (
                "FROM alpine\nARG TARGETPLATFORM\nCOPY ${TARGETPLATFORM}/trivy /usr/local/bin/trivy\n",
                "linux/amd64/trivy",
            ),
            (
                "ARG ARCH=\"amd64\"\nARG OS=\"linux\"\nFROM busybox-${OS}-${ARCH}\nARG ARCH\nARG OS\n\
                 COPY .build/${OS}-${ARCH}/node_exporter /bin/node_exporter\n",
                ".build/linux-amd64/node_exporter",
            ),
            (
                "FROM alpine\nARG TARGETPLATFORM\nCOPY ./dist/$TARGETPLATFORM/traefik /\n",
                "dist/linux/amd64/traefik",
            ),
            ("FROM scratch\nCOPY --chmod=755 [\"README.md\", \"app\", \"/\"]\n", "app"),
            // coredns, and the same with a base stage and a stage's number
            (
                "FROM debian AS build\nCOPY coredns /coredns\nFROM scratch\nCOPY --from=build /coredns /\n",
                "coredns",
            ),
            ("FROM debian AS Base\nCOPY app /\nFROM base\nRUN /app\n", "app"),
            ("FROM debian\nCOPY app /\nFROM scratch\nCOPY --from=0 /app /\n", "app"),
            ("FROM scratch\nADD \\\n  # the app\n  /app /app\n", "app"),
        ] {
            assert_eq!(
                missing(dockerfile, &["README.md"]).as_deref(),
                Some(expected),
                "{dockerfile}"
            );
        }
    }

    #[test]
    fn test_nothing_is_missing() {
        for dockerfile in [
            "FROM scratch\nCOPY . .\nCOPY ./ /src/\nCOPY src ./README.md /x/\nCOPY /src/main.c /\n",
            // Files of another stage or image
            "FROM alpine AS build\nRUN make\nFROM scratch\nCOPY --from=build /app /\n",
            // Nothing in the last stage comes from the first
            "FROM scratch AS prebuilt\nCOPY app /\nFROM scratch\nCOPY src /\n",
            // A wildcard may match nothing
            "FROM node\nCOPY package.json* yarn.lock* ./\n",
            "FROM scratch\nADD https://example.com/app /app\nADD git@example.com:a/b.git /b\n",
            "FROM scratch\nCOPY <<EOF /etc/motd\nCOPY app /\nEOF\n",
            "FROM scratch\nCOPY ../app /\n",
            // Nobody knows the value
            "FROM base\nCOPY $APP_DIR/app /\n",
            "FROM scratch\nARG APP=app\nENV APP=src\nCOPY $APP /\n",
            "FROM scratch\nARG APP=src\nCOPY ${APP:-app} ${APP} /\n",
            "not a Dockerfile\nCOPY app /\n",
        ] {
            assert_eq!(missing(dockerfile, &["README.md", "src/main.c"]), None, "{dockerfile}");
        }
    }

    /// Whoever built the binary has it, and git ignores it there. A file that
    /// was committed in spite of .gitignore is in every checkout.
    #[test]
    fn test_ignored_file_is_missing_unless_tracked() {
        let dir = project("FROM scratch\nCOPY src dist/app /\n", &["src/main.c", "dist/app"]);
        fs::write(dir.path().join(".gitignore"), "/dist\n").unwrap();
        // No repository: nobody knows
        assert_eq!(gather(dir.path(), &[]).unwrap().missing_source, None);

        git(&dir, &["init", "-q"]);
        let facts = gather(dir.path(), &[]).unwrap();
        assert_eq!(facts.missing_source.as_deref(), Some("dist/app"));

        git(&dir, &["add", "-f", "dist/app"]);
        assert_eq!(gather(dir.path(), &[]).unwrap().missing_source, None);
    }

    #[test]
    fn test_submodule_that_is_not_checked_out_is_not_missing() {
        let dir = project("FROM scratch\nCOPY third_party/lib/src third_party/library /\n", &[]);
        let facts = gather(dir.path(), &["third_party/lib".to_string()]).unwrap();
        assert_eq!(facts.missing_source.as_deref(), Some("third_party/library"));
    }
}
