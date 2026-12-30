use super::{docker, nearest_package, rust, with_versions, Rule};
use crate::detection::{Installer, ProjectFacts, RequirementSet, SetKind, TypeChecker};
use crate::ir::{Job, RunnerOs, Shell, Stage, Step};
use pep440_rs::{release_specifiers_to_ranges, VersionSpecifier, VersionSpecifiers};

/// The Python 3 minors to choose from and their nixpkgs attributes, oldest
/// first: the ones nixpkgs carries
const PACKAGES: [(u64, &str); 4] =
    [(11, "python311"), (12, "python312"), (13, "python313"), (14, "python314")];
/// The minor used whenever the project doesn't rule it out
const DEFAULT_MINOR: u64 = 12;

/// Gives every step a virtualenv to install into. The interpreter of a dev
/// shell lives in the read-only nix store, where `pip install` has nowhere
/// to put a package. The hook runs at the start of each step: the first one
/// creates the environment, and all of them activate it. It lives outside
/// the checkout, where a build backend that packages every file it finds
/// would put it into the sdist.
///
/// nixpkgs puts every Python package of a dev shell on `PYTHONPATH`, which
/// comes before the virtualenv. With `python3Packages.pytest` in the project's
/// own shell, pip would take pytest for installed and leave the job with one
/// that can't see the virtualenv, or that was built for another Python. So
/// the entries in the nix store go, and the project's own (`src`, say) stay.
///
/// The project's hook may have activated a virtualenv already, whose `python`
/// is then the first on PATH and whichever version the project made it with.
/// The job's own is the first one in the nix store.
const VENV_HOOK: &str = "[ -z \"${PYTHONPATH:-}\" ] || export PYTHONPATH=\"$(printf %s \"$PYTHONPATH\" | tr : '\\n' | sed '/^\\/nix\\/store\\//d' | paste -sd :)\"; \
                         [ -d \"$HOME/.cibox-venv\" ] || \"$(type -aP python | grep -m 1 ^/nix/store/)\" -m venv \"$HOME/.cibox-venv\"; \
                         . \"$HOME/.cibox-venv/bin/activate\"";

/// The dev shell of a job that installs with pip, on the interpreter
/// `package`. What pip installs is mostly prebuilt wheels, and numpy's (like
/// any with C++ in it) can't be imported without libstdc++.
pub(crate) fn shell(package: &str) -> Shell {
    Shell::new(&[package])
        .with_prebuilt_libs()
        .with_hook(VENV_HOOK)
}

/// What the project is installed with, if there is anything to install
fn installer(facts: &ProjectFacts) -> Option<Installer> {
    facts.python.as_ref()?.installer
}

/// Whether installing or building the project compiles Rust
fn has_rust_extension(facts: &ProjectFacts) -> bool {
    facts.python.as_ref().is_some_and(|py| py.has_rust_extension)
}

/// [`shell`] for a job that builds the project's distribution
fn build_shell(facts: &ProjectFacts, package: &str) -> Shell {
    let mut shell = shell(package);
    if has_rust_extension(facts) {
        shell.merge(rust::shell(rust::DEFAULT_TOOLCHAIN));
    }
    shell
}

/// The step that readies the Rust toolchain of a [`build_shell`], if it has one
pub(crate) fn install_rust(facts: &ProjectFacts) -> Option<Step> {
    has_rust_extension(facts).then(|| rust::install_toolchain(&[]))
}

/// [`build_shell`] with what else the project is installed with
pub(crate) fn install_shell(facts: &ProjectFacts, package: &str) -> Shell {
    let mut shell = build_shell(facts, package);
    if installer(facts) == Some(Installer::Uv) {
        shell.packages.push("uv".to_string());
    }
    shell
}

/// Installs the project, its dependencies and every other member of its
/// workspace with uv, at the versions uv.lock pins.
///
/// They go into the job's virtualenv, beside whatever is in there already
/// (`--inexact`; uv removes the rest otherwise, pip included). `--python`
/// holds uv to the virtualenv's interpreter: it would replace the virtualenv
/// with one of the version `.python-version` pins, and a leg of a `versions`
/// matrix would run on that one.
pub(crate) const UV_SYNC: &str =
    "uv sync --active --inexact --python \"$VIRTUAL_ENV/bin/python\" --all-packages";

/// The dev shell of the ruff jobs. ruff is a single program built by
/// nixpkgs and needs no interpreter. The one PyPI ships is prebuilt
/// for another loader.
fn ruff_shell() -> Shell {
    Shell::new(&["ruff"])
}

fn is_python(facts: &ProjectFacts) -> bool {
    facts.python.is_some()
}

/// The nixpkgs attribute of the interpreter the Python jobs run on when no
/// versions are configured.
///
/// pip refuses to install a project whose `requires-python` excludes the
/// running interpreter, so a fixed default fails `pip install .` outright for
/// a project that needs a newer Python (`>=3.13`) or hasn't caught up to it
/// yet (`<3.12`). A Poetry project declares the same thing as its `python`
/// dependency, and Poetry refuses to install under an interpreter outside it
/// before it reads a single other dependency.
///
/// The minor aimed for is the one `.python-version` pins, else the default.
/// It stands whenever the project allows it; otherwise [`nearest_package`]
/// picks among the minors it does allow. A pin outside the listed releases
/// gets the nearest one listed.
pub(crate) fn package(facts: &ProjectFacts) -> &'static str {
    let py = facts.python.as_ref();
    let requires_python = py.and_then(|py| py.requires_python.as_deref());
    let poetry_python = py.and_then(|py| py.poetry_python.as_deref());
    let target = py.and_then(|py| py.pinned_minor).unwrap_or(DEFAULT_MINOR);
    nearest_package(&PACKAGES, target, |minor| {
        // `[project] requires-python` first: Poetry 2 itself reads it before
        // the legacy dependency when a project carries both
        let admitted = match (requires_python, poetry_python) {
            (Some(spec), _) => allows(spec, minor),
            (None, Some(spec)) => poetry_allows(spec, minor),
            (None, None) => Some(true),
        };
        admitted == Some(true)
    })
}

/// Whether the PEP 440 specifier `spec` admits Python 3.<minor>, or `None`
/// when it can't be read. The package follows the minor's patch releases, so
/// it stands for the whole 3.<minor> series and is admitted when some release
/// in it is: `<=3.11` and `==3.11` admit 3.11, `>=3.12.4` admits 3.12.
fn allows(spec: &str, minor: u64) -> Option<bool> {
    let series = format!("==3.{minor}.*");
    let clauses = spec
        .split(',')
        // pip allows a trailing comma, which pep440_rs doesn't
        .filter(|clause| !clause.trim().is_empty())
        .chain([series.as_str()])
        .map(str::parse::<VersionSpecifier>)
        .collect::<Result<VersionSpecifiers, _>>()
        .ok()?;
    Some(!release_specifiers_to_ranges(clauses).is_empty())
}

/// Whether the Poetry constraint `spec` (`[tool.poetry.dependencies] python`)
/// admits Python 3.<minor>, or `None` when it can't be read.
///
/// Poetry's grammar is semver's rather than PEP 440's: `^3.11` and `~3.11`
/// ranges, `3.11.*` wildcards and bare versions, `||` unions, and clauses
/// joined by commas or whitespace, besides the PEP 440 comparison operators.
/// Each clause is rewritten as the PEP 440 clauses admitting the same
/// releases, so the series semantics of [`allows`] apply unchanged.
fn poetry_allows(spec: &str, minor: u64) -> Option<bool> {
    let mut admitted = false;
    for set in spec.split("||") {
        // `>= 3.8` is as valid as `>=3.8`: glue a bare operator to its version
        let mut clauses: Vec<String> = Vec::new();
        let mut pending = String::new();
        for token in set.split([',', ' ', '\t']).filter(|t| !t.is_empty()) {
            if token.chars().all(|c| "<>=!~^".contains(c)) {
                pending.push_str(token);
            } else {
                clauses.push(poetry_clause(&(std::mem::take(&mut pending) + token))?);
            }
        }
        if !pending.is_empty() {
            return None;
        }
        admitted |= allows(&clauses.join(","), minor)?;
    }
    Some(admitted)
}

/// One Poetry clause as the PEP 440 clause(s) admitting the same releases.
/// Comparison operators pass through; `^`, `~`, wildcards and bare versions
/// are desugared the way Poetry reads them.
fn poetry_clause(clause: &str) -> Option<String> {
    if ["~=", "==", "!=", ">=", "<=", ">", "<"]
        .iter()
        .any(|op| clause.starts_with(op))
    {
        return Some(clause.to_string());
    }
    let (op, version) = match clause.strip_prefix('^') {
        Some(v) => ("^", v),
        None => match clause.strip_prefix('~') {
            Some(v) => ("~", v),
            None => ("", clause),
        },
    };
    // The components before any trailing wildcard: `3.11.*` -> [3, 11]
    let mut parts: Vec<u64> = Vec::new();
    let mut wildcard = false;
    for part in version.split('.') {
        if matches!(part, "*" | "x" | "X") {
            wildcard = true;
        } else if wildcard {
            return None;
        } else {
            parts.push(part.parse().ok()?);
        }
    }
    if parts.len() > 3 || (wildcard && !op.is_empty()) {
        return None;
    }
    let dotted = |v: &[u64]| v.iter().map(u64::to_string).collect::<Vec<_>>().join(".");
    Some(match (op, parts.as_slice()) {
        // `*`, `^*`, `~*`: anything
        (_, []) => String::new(),
        ("", p) if wildcard => format!("=={}.*", dotted(p)),
        ("", p) => format!("=={}", dotted(p)),
        // `~3.11` is `>=3.11,<3.12`; `~3` is `>=3,<4`
        ("~", [major]) => format!(">={major},<{}", major + 1),
        ("~", [major, minor, ..]) => format!(">={},<{major}.{}", dotted(&parts), minor + 1),
        // `^` holds everything up to the next change of the first non-zero
        // part: `^3.11` is `>=3.11,<4`, `^0.2` is `>=0.2,<0.3`
        ("^", p) => {
            let upper = if p[0] > 0 || p.len() == 1 {
                dotted(&[p[0] + 1])
            } else if p[1] > 0 || p.len() == 2 {
                dotted(&[0, p[1] + 1])
            } else {
                dotted(&[0, 0, p[2] + 1])
            };
            format!(">={},<{upper}", dotted(p))
        }
        _ => return None,
    })
}

/// Installs `requirements`, a Python expression for a list in pyproject.toml's
/// `[table]`, which it sees as a variable (`build_system` for
/// `[build-system]`).
///
/// pip has no way to install a pyproject.toml's dependencies alone, so they
/// are read with `tomllib` at run time, keeping the pipeline in step with the
/// file. `tomllib` arrived in Python 3.11; an older interpreter gets its
/// backport, `tomli`, which the environment marker skips everywhere else.
fn install_from_pyproject(table: &str, requirements: &str) -> String {
    let variable = table.replace('-', "_");
    format!(
        "pip install \"tomli; python_version < '3.11'\" && python -c \"import sys; \
         toml = __import__('tomllib' if sys.version_info >= (3, 11) else 'tomli'); \
         {variable} = toml.load(open('pyproject.toml', 'rb'))['{table}']; \
         print('\\n'.join({requirements}))\" \
         | pip install -r /dev/stdin"
    )
}

/// Installs an application's `[project]` dependencies, and those of its
/// `extras`, without building the project — what `uv sync` does for it. The
/// detector only names extras that are safe to put in the command as is.
fn application_install_command(extras: &[&str]) -> String {
    let extra: String = extras
        .iter()
        .map(|extra| format!(" + project.get('optional-dependencies', {{}}).get('{extra}', [])"))
        .collect();
    install_from_pyproject("project", &format!("project.get('dependencies', []){extra}"))
}

/// Install steps appropriate for the project layout.
///
/// The two are not alternatives: a requirements file pins what the project
/// needs, and `pip install .` installs the project itself so the tests can
/// import it. Which ones are there decides which run — a project with only a
/// `setup.py` has no requirements file to read, and a pyproject.toml that
/// carries nothing but `[tool.*]` config is not something pip can build, so
/// naming either unconditionally puts a step in the pipeline that fails or
/// quietly installs nothing.
///
/// The requirements file goes first so its pins win: pip leaves a requirement
/// alone once it is satisfied, so the project's own looser constraints can't
/// pull a different version in over the top.
///
/// The project's test requirements — a requirements file, extra or
/// dependency group named like one of the detector's `TEST_SETS` (`test`,
/// `tests`, `testing`, `dev`) — come along: pytest plugins live there, and a suite written against
/// pytest-asyncio or a fixture plugin fails outright without them.
///
/// A project with a compiled extension is installed in place (`-e`). Many have
/// the Python package at the root of the checkout, and when the tests are in
/// it, or `tests/` is a package too, pytest puts the root first on `sys.path`:
/// the tests would import the package without its compiled module, which `pip
/// install .` leaves in site-packages alone.
///
/// meson-python's in-place install runs ninja again when the package is
/// imported. pip normally builds in an environment it deletes afterwards,
/// ninja and Cython included, so there the build requirements go into the
/// virtualenv and pip builds with those.
///
/// The `type_check` job also installs the set of requirements that lists the
/// checker, if the tests don't use it already: the version the project wants
/// is there, with the stubs it checks against. Its install is in place too.
/// setuptools leaves a copy of the package in `build/` otherwise, and mypy
/// gives up on a project that has a module twice.
fn install_steps(facts: &ProjectFacts, type_check: bool) -> Vec<Step> {
    let Some(py) = &facts.python else {
        return Vec::new();
    };
    // The test requirements, then the checker's
    let mut sets: Vec<&RequirementSet> = py.test_sets.iter().collect();
    if let Some(typing) = py.type_checking.as_ref().filter(|_| type_check) {
        sets.extend(typing.requirements.iter().filter(|set| !py.test_sets.contains(set)));
    }
    let named = |kind: SetKind| -> Vec<&str> {
        sets.iter().filter(|set| set.kind == kind).map(|set| set.name.as_str()).collect()
    };
    let extras = named(SetKind::Extra);
    let groups = named(SetKind::Group);
    let poetry_groups = named(SetKind::PoetryGroup);
    // Nothing else installs a Poetry group
    let installer = if poetry_groups.is_empty() { py.installer } else { Some(Installer::Poetry) };

    let mut steps = Vec::from_iter(install_rust(facts));
    if py.has_requirements_txt {
        steps.push(Step::run(
            "Install requirements",
            "pip install -r requirements.txt",
        ));
    }
    for file in sets.iter().filter(|set| set.kind == SetKind::File) {
        // Named by the detector from a fixed list, so safe to put in a shell
        // command as is
        let name = if py.test_sets.contains(file) {
            "Install test requirements"
        } else {
            "Install type checking requirements"
        };
        steps.push(Step::run(name, format!("pip install -r {}", file.name)));
    }
    let options = |flag: &str, values: &[&str]| -> String {
        values.iter().map(|value| format!(" {flag} {value}")).collect()
    };
    if let Some(installer) = installer {
        let (name, command) = match installer {
            // Poetry installs the project, its dependencies and its test
            // requirements, at the versions poetry.lock pins. It installs
            // into the job's virtualenv rather than one of its own, so the
            // plain `pytest` below sees all of it. Poetry also leaves the
            // project out by itself under `package-mode = false`.
            Installer::Poetry => (
                "Install project with Poetry",
                format!(
                    "pip install poetry && POETRY_VIRTUALENVS_CREATE=false poetry install{}{}",
                    options("--with", &poetry_groups),
                    options("--extras", &extras)
                ),
            ),
            Installer::Uv => (
                "Install project with uv",
                UV_SYNC.to_string()
                    + &options("--group", &groups)
                    + &options("--extra", &extras),
            ),
            Installer::PipDependencies => (
                "Install project dependencies",
                application_install_command(&extras),
            ),
            Installer::Pip => {
                let flags = if py.uses_meson {
                    steps.push(Step::run(
                        "Install build requirements",
                        install_from_pyproject(
                            "build-system",
                            "build_system['requires'] + ['ninja']",
                        ),
                    ));
                    "--no-build-isolation -e "
                } else if py.has_extension || type_check {
                    "-e "
                } else {
                    ""
                };
                (
                    "Install project",
                    if extras.is_empty() {
                        format!("pip install {flags}.")
                    } else {
                        // Quoted: the brackets are a glob pattern to the shell
                        format!("pip install {flags}'.[{}]'", extras.join(","))
                    },
                )
            }
        };
        steps.push(Step::run(name, command));
    }
    // uv has installed the groups already
    if !groups.is_empty() && installer != Some(Installer::Uv) {
        // `--group` arrived in pip 25.1, newer than the pip an interpreter
        // may put into its virtualenv
        let name = if type_check { "Install dependency groups" } else { "Install test dependency group" };
        let groups = options("--group", &groups);
        steps.push(Step::run(
            name,
            format!("pip install --upgrade 'pip>=25.1' && pip install{groups}"),
        ));
    }
    steps
}

/// The checkout of a job that installs test requirements. A project that takes its version from the git
/// tags needs them, and the commits since the last one. In the shallow clone
/// most platforms make by default it calls itself something like `0.1.dev1`.
/// When a test requirement depends on the project in turn (virtualenv on
/// filelock), that version is too old for it, so pip replaces the project with
/// the release on PyPI and the job tests or checks that.
fn test_checkout(facts: &ProjectFacts) -> Step {
    if facts.python.as_ref().is_some_and(|py| py.version_from_git) {
        Step::checkout_full_history()
    } else {
        Step::checkout()
    }
}

/// How the test job starts pytest.
///
/// `pytest` puts only the directory of a test file on `sys.path`, so in a
/// project the job doesn't install, `tests/test_app.py` can't import the
/// `app.py` beside `tests/`. `python -m pytest` adds the root of the checkout.
///
/// After `pip install .` the root stays off the path: the package in the
/// checkout would hide the installed one, which is what users get. Poetry and
/// uv install the project in place, or not at all if it isn't a package, so
/// there the root is right either way.
fn pytest_command(facts: &ProjectFacts) -> &'static str {
    if installer(facts) == Some(Installer::Pip) {
        "pytest"
    } else {
        "python -m pytest"
    }
}

/// Run the test suite with pytest
#[derive(Default)]
pub struct PythonTest {
    /// Toolchain versions to matrix over; empty = the default interpreter
    pub versions: Vec<String>,
}

impl Rule for PythonTest {
    fn id(&self) -> &'static str {
        "python-test"
    }

    fn name(&self) -> &'static str {
        "Pytest"
    }

    fn description(&self) -> &'static str {
        "Install the package and run pytest on every push"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        // pytest fails a run that collects nothing (exit 5), so a project
        // with no tests yet would get a job that fails every push
        facts.python.as_ref().is_some_and(|py| py.has_tests)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        let mut steps = vec![test_checkout(facts)];
        steps.extend(install_steps(facts, false));
        steps.push(Step::run("Install pytest", "pip install pytest"));
        steps.push(Step::run("Run tests", pytest_command(facts)));
        let job = Job::new(self.id(), self.name(), Stage::Test)
            .with_shell(install_shell(facts, package(facts)))
            .with_timeout(30)
            .with_steps(steps);
        // A version that names no nixpkgs attribute was rejected by
        // `parse_config`; one that still gets here falls back to the default
        vec![with_versions(job, &self.versions, |v| {
            let configured = crate::config::nix::python_package(v);
            install_shell(facts, configured.as_deref().unwrap_or(package(facts)))
        })]
    }
}

/// Lint with ruff
pub struct PythonLint;

impl Rule for PythonLint {
    fn id(&self) -> &'static str {
        "python-lint"
    }

    fn name(&self) -> &'static str {
        "Ruff check"
    }

    fn description(&self) -> &'static str {
        "Lint with ruff"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        is_python(facts)
    }

    fn jobs(&self, _facts: &ProjectFacts) -> Vec<Job> {
        vec![Job::new(self.id(), self.name(), Stage::Lint)
            .source_only()
            .with_shell(ruff_shell())
            .with_timeout(10)
            .with_steps(vec![
                Step::checkout(),
                Step::run("Run ruff", "ruff check ."),
            ])]
    }
}

/// Check formatting with ruff
pub struct PythonFmt;

impl Rule for PythonFmt {
    fn id(&self) -> &'static str {
        "python-fmt"
    }

    fn name(&self) -> &'static str {
        "Ruff format"
    }

    fn description(&self) -> &'static str {
        "Check code formatting with ruff"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        is_python(facts)
    }

    fn jobs(&self, _facts: &ProjectFacts) -> Vec<Job> {
        vec![Job::new(self.id(), self.name(), Stage::Lint)
            .source_only()
            .with_shell(ruff_shell())
            .with_timeout(10)
            .with_steps(vec![
                Step::checkout(),
                Step::run("Check formatting", "ruff format --check ."),
            ])]
    }
}

/// Type-check with the checker the project configures
pub struct PythonTypecheck;

impl Rule for PythonTypecheck {
    fn id(&self) -> &'static str {
        "python-typecheck"
    }

    fn name(&self) -> &'static str {
        "Python type check"
    }

    fn description(&self) -> &'static str {
        "Type-check with mypy or pyright, whichever the project configures"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        // Code nobody has type-checked yet would fail on every push
        facts.python.as_ref().is_some_and(|py| py.type_checking.is_some())
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        let typing = facts.python.as_ref().and_then(|py| py.type_checking.as_ref());
        let checker = typing.map_or(TypeChecker::Mypy, |typing| typing.checker);
        let name = checker.name();

        let (mut shell, steps) = if let Some(stage) = typing.and_then(|typing| typing.hook_stage) {
            // pre-commit installs the version and the stubs the hook names
            // into an environment of its own, and the hook has the files and
            // the arguments. Only this checks what the developers check.
            let mut command = format!("pre-commit run {name} --all-files");
            if stage != "pre-commit" {
                command += &format!(" --hook-stage {stage}");
            }
            let steps = vec![
                Step::checkout(),
                Step::run("Install pre-commit", "pip install pre-commit"),
                Step::run("Type-check", command),
            ];
            (shell(package(facts)), steps)
        } else {
            // A checker without the project's dependencies reports every import
            let mut steps = vec![test_checkout(facts)];
            steps.extend(install_steps(facts, true));
            // Leaves the version alone that the project's requirements installed
            steps.push(Step::run(format!("Install {name}"), format!("pip install {name}")));
            let targets = if typing.is_some_and(|typing| typing.has_targets) { "" } else { " ." };
            steps.push(Step::run("Type-check", format!("{name}{targets}")));
            (install_shell(facts, package(facts)), steps)
        };
        if checker == TypeChecker::Pyright {
            // The package on PyPI is a wrapper that runs on Node.js. Its older
            // versions also fetch pyright with npm, which the image doesn't have.
            shell.packages.push("nodejs".to_string());
        }
        vec![Job::new(self.id(), self.name(), Stage::Lint)
            .with_shell(shell)
            .with_timeout(30)
            .with_steps(steps)]
    }
}

/// Installs cibuildwheel and twine into a virtualenv of their own. The jobs
/// that build wheels run on a docker host or a macOS runner, whose `python3`
/// may refuse to install packages (PEP 668). The `docker` image GitLab and
/// Gitea jobs run in is Alpine without Python, and CircleCI's has Python
/// without `venv`.
///
/// The `uv` extra is for a project that has cibuildwheel build with uv, which
/// it takes from the host on macOS and Windows.
const INSTALL_WHEEL_TOOLS: &str = "if command -v apk >/dev/null; then apk add --no-cache python3; \
     elif ! python3 -c 'import ensurepip' 2>/dev/null; then \
     sudo apt-get update && sudo apt-get install -y python3-venv; fi && \
     python3 -m venv \"$HOME/.cibox-venv\" && \
     \"$HOME/.cibox-venv/bin/pip\" install 'cibuildwheel[uv]' twine";

/// Installs Rust in the container cibuildwheel builds Linux wheels in, which
/// has a C toolchain only. The links put cargo on PATH without setting
/// cibuildwheel's `environment`, which would replace the project's own.
const INSTALL_RUST_IN_CONTAINER: &str =
    "curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal \
     && ln -s \"$HOME\"/.cargo/bin/* /usr/local/bin/";

/// Publish to PyPI when a version tag is pushed.
///
/// A project with an extension module needs a wheel per platform, and PyPI
/// refuses one that `python -m build` made on Linux: its tag (`linux_x86_64`)
/// promises nothing about the libraries it was linked against. cibuildwheel
/// builds Linux wheels in the manylinux and musllinux containers, whose
/// libraries are old enough, and runs on macOS and Windows for theirs.
///
/// Each of those jobs uploads its own wheels, and the source distribution goes
/// last. pip prefers an older release with a wheel to a newer one without
/// anything it can install, so until then no user is left to compile the
/// project because their wheel wasn't there yet. When a job fails, running it
/// again completes the release: files PyPI already has are skipped.
pub struct PythonRelease;

impl PythonRelease {
    /// A job that uploads to PyPI
    fn release_job(&self, suffix: &str, name: &str, timeout: u32, steps: Vec<Step>) -> Job {
        Job::new(format!("{}{suffix}", self.id()), name, Stage::Deploy)
            .with_timeout(timeout)
            .tags_only()
            .with_env("TWINE_USERNAME", "__token__")
            .with_secrets(vec!["TWINE_PASSWORD".to_string()])
            .with_steps(steps)
    }

    /// The jobs that build and upload the wheels, one per operating system.
    ///
    /// What `[tool.cibuildwheel]` says stays in effect. Its environment
    /// variables override it, so a job sets none for an option that is there.
    fn wheel_jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        let rust = has_rust_extension(facts);
        let configured = |os: &str, option: &str| {
            facts.python.as_ref().is_some_and(|py| {
                let for_os = format!("{os}.{option}");
                py.cibuildwheel_options.iter().any(|o| *o == option || *o == for_os)
            })
        };
        // The architectures current machines have. By default cibuildwheel
        // builds for the runner's own, and for 32-bit Windows.
        let archs = |os: &str, archs: &str| {
            if configured(os, "archs") {
                String::new()
            } else {
                format!("CIBW_ARCHS='{archs}' ")
            }
        };
        let build = |variables: String, cibuildwheel: &str| {
            Step::run("Build wheels", format!("{variables}{cibuildwheel} --output-dir wheelhouse"))
        };
        let upload = |python: &str| {
            Step::run(
                "Upload to PyPI",
                format!("{python} -m twine upload --skip-existing wheelhouse/*"),
            )
        };
        const PYTHON: &str = "\"$HOME/.cibox-venv/bin/python\"";
        let cibuildwheel = format!("{PYTHON} -m cibuildwheel");

        let mut variables = archs("linux", "x86_64 aarch64");
        if rust && !configured("linux", "before-all") {
            variables += &format!("CIBW_BEFORE_ALL='{INSTALL_RUST_IN_CONTAINER}' ");
        }
        let linux = vec![
            Step::checkout(),
            docker::set_up_qemu(),
            Step::run("Install build tools", INSTALL_WHEEL_TOOLS),
            build(variables, &cibuildwheel),
            upload(PYTHON),
        ];

        // GitHub's macOS and Windows runners have rustup, with the target of
        // the machine itself
        let mut macos = vec![Step::checkout()];
        if rust {
            macos.push(Step::run(
                "Install Rust targets",
                "rustup target add x86_64-apple-darwin aarch64-apple-darwin",
            ));
        }
        macos.extend([
            Step::run("Install build tools", INSTALL_WHEEL_TOOLS),
            build(archs("macos", "x86_64 arm64"), &cibuildwheel),
            upload(PYTHON),
        ]);

        let windows = vec![
            Step::checkout(),
            Step::run("Install build tools", "python -m pip install 'cibuildwheel[uv]' twine"),
            build(archs("windows", "AMD64"), "python -m cibuildwheel"),
            upload("python"),
        ];

        // A wheel per Python version and libc, half of them under emulation,
        // takes hours for a large project. This is the most GitHub allows.
        let job = |suffix: &str, os: &str, steps| {
            self.release_job(suffix, &format!("PyPI wheels ({os})"), 360, steps)
        };
        vec![
            job("-linux", "Linux", linux).with_docker(),
            job("-macos", "macOS", macos).on_hosted(RunnerOs::MacOs),
            job("-windows", "Windows", windows).on_hosted(RunnerOs::Windows),
        ]
    }
}

impl Rule for PythonRelease {
    fn id(&self) -> &'static str {
        "python-release"
    }

    fn owns_job_id(&self, id: &str) -> bool {
        // The jobs that build the wheels of a compiled package
        id == self.id()
            || ["-linux", "-macos", "-windows"]
                .iter()
                .any(|os| id.strip_prefix(self.id()) == Some(os))
    }

    fn name(&self) -> &'static str {
        "PyPI publish"
    }

    fn description(&self) -> &'static str {
        "Build and upload to PyPI on version tags (requires TWINE_PASSWORD)"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        facts.python.as_ref().is_some_and(|p| p.publishable)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        let compiled = facts.python.as_ref().is_some_and(|py| py.has_extension);
        let mut jobs = if compiled { self.wheel_jobs(facts) } else { Vec::new() };
        let (build, upload) = if compiled {
            ("python -m build --sdist", "twine upload --skip-existing dist/*")
        } else {
            ("python -m build", "twine upload dist/*")
        };

        let mut steps = vec![Step::checkout()];
        steps.extend(install_rust(facts));
        steps.extend([
            Step::run("Install build tools", "pip install build twine"),
            Step::run("Build distribution", build),
            Step::run("Upload to PyPI", upload),
        ]);
        let release = self
            .release_job("", self.name(), 15, steps)
            .with_shell(build_shell(facts, package(facts)))
            .with_needs(jobs.iter().map(|job| job.id.clone()).collect());
        jobs.push(release);
        jobs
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
        for (name, content) in files {
            fs::write(dir.path().join(name), content).unwrap();
        }
        crate::detection::gather_facts(dir.path())
    }

    #[test]
    fn test_detect_from_requirements() {
        let facts = facts_with(&[("requirements.txt", "requests\n"), ("test_app.py", "")]);
        assert!(PythonTest::default().detect(&facts));
        assert!(PythonLint.detect(&facts));
        assert!(!PythonRelease.detect(&facts));
    }

    #[test]
    fn test_no_tests_means_no_test_job() {
        // `pytest` collecting nothing exits 5 and fails the job
        let facts = facts_with(&[("requirements.txt", "requests\n"), ("app.py", "")]);
        assert!(!PythonTest::default().detect(&facts));
        assert!(PythonLint.detect(&facts));
        assert!(PythonFmt.detect(&facts));
    }

    fn install_commands(facts: &ProjectFacts) -> Vec<String> {
        run_commands(install_steps(facts, false))
    }

    fn run_commands(steps: Vec<Step>) -> Vec<String> {
        steps
            .into_iter()
            .map(|step| match step {
                Step::Run { command, .. } => command,
                other => panic!("unexpected install step {other:?}"),
            })
            .collect()
    }

    const REQUIREMENTS: &str = "pip install -r requirements.txt";
    const PROJECT: &str = "pip install .";
    const PACKAGE: &str =
        "[build-system]\nrequires = [\"hatchling\"]\nbuild-backend = \"hatchling.build\"\n\
         [project]\nname = \"p\"\n";

    #[test]
    fn test_install_steps_follow_the_project_layout() {
        // A package pip can build is installed from the checkout
        let facts = facts_with(&[("pyproject.toml", PACKAGE)]);
        assert_eq!(install_commands(&facts), [PROJECT]);

        // A requirements file with no package to build is just read
        let facts = facts_with(&[("requirements.txt", "requests\n")]);
        assert_eq!(install_commands(&facts), [REQUIREMENTS]);

        // Both shapes present: the pins are installed, then the project, so
        // the tests can import it
        let facts = facts_with(&[
            ("pyproject.toml", PACKAGE),
            ("requirements.txt", "requests\n"),
        ]);
        assert_eq!(install_commands(&facts), [REQUIREMENTS, PROJECT]);
    }

    /// setuptools-rust fails without a Rust compiler
    #[test]
    fn test_rust_extension_is_built_with_the_jobs_toolchain() {
        let package = "[build-system]\nrequires = [\"maturin>=1,<2\"]\nbuild-backend = \"maturin\"\n\
                       [project]\nname = \"p\"\n";
        let with_extra = format!("{package}[project.optional-dependencies]\ntest = [\"six\"]\n");
        let rust = rust::install_toolchain(&[]);
        for (pyproject, install) in
            [(package, "pip install -e ."), (&with_extra, "pip install -e '.[test]'")]
        {
            let facts = facts_with(&[("pyproject.toml", pyproject)]);
            let jobs = [PythonTest::default().jobs(&facts), PythonRelease.jobs(&facts)].concat();
            for job in jobs.into_iter().filter(|job| job.uses_shell()) {
                assert_eq!(job.steps[1], rust, "{}", job.id);
                let shell = job.shell.unwrap();
                assert_eq!(shell.packages, ["python312", "rustup", "pkg-config"], "{}", job.id);
                assert_eq!(shell.env, rust::shell("stable").env, "{}", job.id);
            }
            assert_eq!(install_commands(&facts)[1], install);
        }
    }

    /// Tests that import the package from the checkout need its compiled module
    /// there, whatever language it is written in
    #[test]
    fn test_compiled_package_is_installed_in_place() {
        let extension = "from setuptools import setup, Extension\n\
                         setup(ext_modules=[Extension('p.c', ['p/c.c'])])\n";
        let facts = facts_with(&[("pyproject.toml", PACKAGE), ("setup.py", extension)]);
        assert_eq!(install_commands(&facts), ["pip install -e ."]);

        // Importing the package runs the build again, which needs the tools
        // the first one had
        let meson = "[build-system]\nrequires = [\"meson-python>=0.18\", \"Cython\"]\n\
                     build-backend = \"mesonpy\"\n[project]\nname = \"p\"\n\
                     [project.optional-dependencies]\ntest = [\"six\"]\n";
        let commands = install_commands(&facts_with(&[("pyproject.toml", meson)]));
        let [requirements, project] = commands.as_slice() else {
            panic!("{commands:?}");
        };
        assert!(
            requirements.contains(
                "build_system = toml.load(open('pyproject.toml', 'rb'))['build-system']; \
                 print('\\n'.join(build_system['requires'] + ['ninja']))"
            ),
            "{requirements}"
        );
        assert_eq!(project, "pip install --no-build-isolation -e '.[test]'");
    }

    /// `pip install .` builds an application (`[project]`, no
    /// `[build-system]`) with setuptools' fallback, which refuses a flat
    /// layout with several top-level packages — failing the job of a
    /// project uv would only ever install the dependencies of
    #[test]
    fn test_application_installs_only_its_dependencies() {
        let app = "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"six\"]\n";
        let commands = install_commands(&facts_with(&[("pyproject.toml", app)]));
        assert_eq!(commands, [application_install_command(&[])]);
        assert!(!commands[0].contains(PROJECT), "{}", commands[0]);
        assert!(commands[0].contains("project.get('dependencies', [])"));

        // Its test extra comes along in the same install
        let commands = install_commands(&facts_with(&[(
            "pyproject.toml",
            &format!("{app}[project.optional-dependencies]\ntest = [\"pytest-asyncio\"]\n"),
        )]));
        assert_eq!(commands, [application_install_command(&["test"])]);
        assert!(commands[0].contains("+ project.get('optional-dependencies', {}).get('test', [])"));

        // Packaged after all: uv's switch, or a setup.py beside it
        let facts = facts_with(&[(
            "pyproject.toml",
            &format!("{app}[tool.uv]\npackage = true\n"),
        )]);
        assert_eq!(install_commands(&facts), [PROJECT]);
        let facts = facts_with(&[
            ("pyproject.toml", app),
            ("setup.py", "from setuptools import setup\nsetup()\n"),
        ]);
        assert_eq!(install_commands(&facts), [PROJECT]);
    }

    /// Without the project installed, `tests/test_app.py` can import `app.py`
    /// from the root of the checkout only if the root is on `sys.path`. With
    /// it installed, the checkout must not hide the installed package.
    #[test]
    fn test_pytest_sees_the_checkout_unless_the_project_is_installed() {
        let app = "[project]\nname = \"app\"\nversion = \"0.1.0\"\n";
        let poetry = "[tool.poetry]\npackage-mode = false\n\
                      [tool.poetry.group.dev.dependencies]\npytest = \"*\"\n";
        let packaged_poetry = format!("{PACKAGE}[tool.poetry.group.dev.dependencies]\n");
        for (file, contents, expected) in [
            ("requirements.txt", "flask\n", "python -m pytest"),
            ("pyproject.toml", app, "python -m pytest"),
            ("pyproject.toml", poetry, "python -m pytest"),
            ("pyproject.toml", &packaged_poetry, "python -m pytest"),
            ("pyproject.toml", PACKAGE, "pytest"),
            ("setup.py", "from setuptools import setup\nsetup()\n", "pytest"),
        ] {
            let facts = facts_with(&[(file, contents)]);
            let jobs = PythonTest::default().jobs(&facts);
            assert_eq!(
                jobs[0].steps.last(),
                Some(&Step::run("Run tests", expected)),
                "{file}: {contents}"
            );
        }
    }

    /// Without the tags, pip takes a project versioned by them for an old
    /// release of itself
    #[test]
    fn test_test_job_fetches_the_tags_a_version_comes_from() {
        let scm = PACKAGE.replace("[\"hatchling\"]", "[\"hatchling\", \"hatch-vcs\"]");
        for (pyproject, checkout) in [
            (scm.as_str(), Step::checkout_full_history()),
            (PACKAGE, Step::checkout()),
        ] {
            let facts = facts_with(&[("pyproject.toml", pyproject)]);
            assert_eq!(PythonTest::default().jobs(&facts)[0].steps[0], checkout, "{pyproject}");
        }
    }

    /// `pip install -r requirements.txt` against a project that has no
    /// requirements file fails the job on its first step
    #[test]
    fn test_setup_py_project_installs_itself() {
        let facts = facts_with(&[("setup.py", "from setuptools import setup\nsetup()\n")]);
        assert_eq!(install_commands(&facts), [PROJECT]);
    }

    /// A pyproject.toml holding only tool config is not a distribution:
    /// `pip install .` there builds an empty `UNKNOWN-0.0.0` wheel and
    /// installs none of the dependencies the job needs
    #[test]
    fn test_tool_only_pyproject_is_not_installed_as_a_package() {
        let facts = facts_with(&[
            ("pyproject.toml", "[tool.ruff]\nline-length = 100\n"),
            ("requirements.txt", "requests\n"),
        ]);
        assert_eq!(install_commands(&facts), [REQUIREMENTS]);

        // Nothing to install at all is a shorter job, not a failing one
        let facts = facts_with(&[("pyproject.toml", "[tool.ruff]\nline-length = 100\n")]);
        assert!(install_commands(&facts).is_empty());

        // A build backend without `[project]` (setuptools reading setup.cfg,
        // poetry, pdm) still builds
        for backend in [
            "[build-system]\nrequires = [\"setuptools\"]\n",
            "[build-system]\nrequires = [\"poetry-core\"]\n[tool.poetry]\nname = \"p\"\n",
        ] {
            let facts = facts_with(&[("pyproject.toml", backend)]);
            assert_eq!(install_commands(&facts), [PROJECT], "{backend}");
        }
    }

    /// Test-only requirements (pytest plugins) live in an extra or a
    /// dependency group; leaving them out fails a suite that needs them
    #[test]
    fn test_test_requirements_are_installed() {
        let facts = facts_with(&[(
            "pyproject.toml",
            &format!("{PACKAGE}[project.optional-dependencies]\ntest = [\"pytest-asyncio\"]\n"),
        )]);
        assert_eq!(install_commands(&facts), ["pip install '.[test]'"]);

        let facts = facts_with(&[
            ("pyproject.toml", "[dependency-groups]\ntest = [\"pytest-asyncio\"]\n"),
            ("requirements.txt", "requests\n"),
        ]);
        assert_eq!(
            install_commands(&facts),
            [
                REQUIREMENTS,
                "pip install --upgrade 'pip>=25.1' && pip install --group test"
            ]
        );
    }

    /// A project that keeps its dependencies in requirements files keeps the
    /// test ones (pytest-mock, pytest-cov) in a second file; without it a
    /// suite using `mocker` or `--cov` errors out on every run
    #[test]
    fn test_test_requirements_file_is_installed() {
        let facts = facts_with(&[
            ("requirements.txt", "requests\n"),
            ("requirements-dev.txt", "-r requirements.txt\npytest-mock\n"),
        ]);
        assert_eq!(
            install_commands(&facts),
            [REQUIREMENTS, "pip install -r requirements-dev.txt"]
        );

        // Its pins go in ahead of the project, like the main file's
        let facts = facts_with(&[
            ("setup.py", "from setuptools import setup\nsetup()\n"),
            ("test-requirements.txt", "pytest-cov\n"),
        ]);
        assert_eq!(
            install_commands(&facts),
            ["pip install -r test-requirements.txt", PROJECT]
        );
    }

    /// `pip install .` builds a Poetry project but never installs its
    /// groups, so a suite needing a plugin from the dev group failed
    #[test]
    fn test_poetry_test_group_is_installed_by_poetry() {
        const POETRY: &str =
            "pip install poetry && POETRY_VIRTUALENVS_CREATE=false poetry install --with dev";
        let facts = facts_with(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"poetry-core\"]\n\
             [tool.poetry]\nname = \"p\"\n\
             [tool.poetry.group.dev.dependencies]\npytest-asyncio = \"*\"\n",
        )]);
        assert_eq!(
            install_commands(&facts),
            [POETRY],
            "Poetry installs the project too"
        );

        // `package-mode = false` has nothing for pip to build, but Poetry
        // still installs its dependencies
        let facts = facts_with(&[(
            "pyproject.toml",
            "[tool.poetry]\npackage-mode = false\n[tool.poetry.dev-dependencies]\npytest = \"*\"\n",
        )]);
        assert_eq!(install_commands(&facts), [POETRY]);
    }

    /// `pip install .` fails on a project out of Poetry's package mode, group
    /// or no group, so Poetry installs it along with its test extra. pip
    /// adds a PEP 735 group as for any other project.
    #[test]
    fn test_poetry_installs_what_pip_cannot() {
        const POETRY: &str =
            "pip install poetry && POETRY_VIRTUALENVS_CREATE=false poetry install";
        let app = format!("{PACKAGE}[tool.poetry]\npackage-mode = false\n");
        let facts = facts_with(&[("pyproject.toml", &app)]);
        assert_eq!(install_commands(&facts), [POETRY]);
        assert_eq!(pytest_command(&facts), "python -m pytest");

        let extra = format!("{app}[project.optional-dependencies]\ntest = [\"pytest-mock\"]\n");
        let facts = facts_with(&[("pyproject.toml", &extra)]);
        assert_eq!(install_commands(&facts), [format!("{POETRY} --extras test")]);

        let group = format!("{app}[dependency-groups]\ndev = [\"pytest-mock\"]\n");
        let facts = facts_with(&[("pyproject.toml", &group)]);
        let commands = install_commands(&facts);
        assert_eq!(commands[0], POETRY);
        assert!(commands[1].ends_with("pip install --group dev"), "{commands:?}");
    }

    /// pip knows nothing of `[tool.uv]` and asks PyPI for a dependency that is
    /// another member of the workspace
    #[test]
    fn test_uv_installs_what_pip_cannot_find() {
        const WORKSPACE: &str = "[tool.uv.sources]\nlib = { workspace = true }\n\
                                 [tool.uv.workspace]\nmembers = [\"packages/*\"]\n";
        let group = "[dependency-groups]\ndev = [\"pytest-mock\"]\n";
        let extra = "[project.optional-dependencies]\ntest = [\"pytest-mock\"]\n";
        for (pyproject, options) in [
            (format!("{PACKAGE}{WORKSPACE}"), ""),
            (format!("{PACKAGE}{WORKSPACE}{group}"), " --group dev"),
            (format!("{PACKAGE}{extra}{WORKSPACE}"), " --extra test"),
            (format!("[project]\nname = \"app\"\n{WORKSPACE}"), ""),
            (format!("{group}{WORKSPACE}"), " --group dev"),
        ] {
            let facts = facts_with(&[("pyproject.toml", &pyproject)]);
            assert_eq!(install_commands(&facts), [format!("{UV_SYNC}{options}")], "{pyproject}");
            assert_eq!(pytest_command(&facts), "python -m pytest");

            // Every leg of a matrix needs uv too
            let rule = PythonTest {
                versions: vec!["3.13".to_string(), "3.14".to_string()],
            };
            for leg in rule.jobs(&facts)[0].matrix.as_ref().unwrap() {
                assert_eq!(leg.shell.packages.last().unwrap(), "uv", "{}", leg.version);
            }
        }
    }

    fn typecheck_commands(files: &[(&str, &str)]) -> Vec<String> {
        let steps = PythonTypecheck.jobs(&facts_with(files)).remove(0).steps;
        run_commands(steps.into_iter().skip(1).collect())
    }

    #[test]
    fn test_typecheck_needs_a_configured_checker() {
        let configured = format!("{PACKAGE}[tool.mypy]\n");
        assert!(PythonTypecheck.detect(&facts_with(&[("pyproject.toml", &configured)])));
        assert!(!PythonTypecheck.detect(&facts_with(&[("pyproject.toml", PACKAGE)])));
        // Force-enabled without one
        assert_eq!(
            typecheck_commands(&[("pyproject.toml", PACKAGE)]),
            ["pip install -e .", "pip install mypy", "mypy ."]
        );
    }

    /// The checker, its plugins and the stubs often have a set of their own,
    /// beside what the tests need
    #[test]
    fn test_typecheck_installs_what_lists_the_checker() {
        const GROUPS: &str = "pip install --upgrade 'pip>=25.1' && pip install --group";
        const POETRY: &str = "pip install poetry && POETRY_VIRTUALENVS_CREATE=false poetry install";
        const MYPY: &str = "[tool.mypy]\nfiles = [\"src\"]\n";
        let extras = "[project.optional-dependencies]\ntest = [\"pytest\"]\ntyping = [\"mypy\"]\n";
        let groups = "[dependency-groups]\ntest = [\"pytest\"]\ntyping = [\"mypy\"]\n";
        let uv = "[tool.uv.sources]\nlib = { path = \"lib\" }\n";
        let poetry = "[tool.poetry.group.typing.dependencies]\nmypy = \"*\"\n";
        let test = "[dependency-groups]\ntest = [\"pytest\", \"mypy\"]\n";
        for (pyproject, install) in [
            (format!("{PACKAGE}{extras}"), vec!["pip install -e '.[test,typing]'".to_string()]),
            (
                format!("{PACKAGE}{groups}"),
                vec!["pip install -e .".to_string(), format!("{GROUPS} test --group typing")],
            ),
            (format!("{PACKAGE}{test}"), vec!["pip install -e .".to_string(), format!("{GROUPS} test")]),
            (format!("{PACKAGE}{groups}{uv}"), vec![format!("{UV_SYNC} --group test --group typing")]),
            (format!("{PACKAGE}{poetry}"), vec![format!("{POETRY} --with typing")]),
            (
                format!("[project]\nname = \"app\"\n{extras}"),
                vec![application_install_command(&["test", "typing"])],
            ),
        ] {
            let mut expected = install;
            expected.extend(["pip install mypy".to_string(), "mypy".to_string()]);
            let pyproject = format!("{pyproject}{MYPY}");
            assert_eq!(typecheck_commands(&[("pyproject.toml", &pyproject)]), expected, "{pyproject}");

            // The tests do without the checker
            let facts = facts_with(&[("pyproject.toml", &pyproject)]);
            assert!(!install_commands(&facts).concat().contains("typing"), "{pyproject}");
        }

        let files = [
            ("requirements.txt", "requests\n"),
            ("requirements-test.txt", "pytest\n"),
            ("requirements-mypy.txt", "mypy==1.8\n"),
            ("mypy.ini", "[mypy]\n"),
        ];
        assert_eq!(
            typecheck_commands(&files),
            [
                REQUIREMENTS,
                "pip install -r requirements-test.txt",
                "pip install -r requirements-mypy.txt",
                "pip install mypy",
                "mypy ."
            ]
        );
    }

    #[test]
    fn test_pyright_gets_the_node_it_runs_on() {
        let pyproject = format!("{PACKAGE}[tool.pyright]\n");
        let files = [("pyproject.toml", pyproject.as_str())];
        assert_eq!(typecheck_commands(&files), ["pip install -e .", "pip install pyright", "pyright"]);
        let shell = PythonTypecheck.jobs(&facts_with(&files)).remove(0).shell.unwrap();
        assert_eq!(shell.packages, ["python312", "nodejs"]);
    }

    #[test]
    fn test_typecheck_runs_the_projects_own_hook() {
        // Lists mypy and compiles Rust, neither of which the hook needs
        let pyproject = "[project]\nname = \"app\"\n\
                         [build-system]\nrequires = [\"maturin\"]\n\
                         [dependency-groups]\ndev = [\"mypy\"]\n\
                         [tool.mypy]\n";
        for (repo, id, options, command, packages) in [
            ("pre-commit/mirrors-mypy", "mypy", "", "pre-commit run mypy --all-files", vec!["python312"]),
            (
                "RobertCraigie/pyright-python",
                "pyright",
                ", stages: [manual]",
                "pre-commit run pyright --all-files --hook-stage manual",
                vec!["python312", "nodejs"],
            ),
        ] {
            let hook = format!(
                "repos:\n- repo: https://github.com/{repo}\n  rev: v1\n  hooks:\n  - {{id: {id}{options}}}\n"
            );
            let files = [("pyproject.toml", pyproject), (".pre-commit-config.yaml", hook.as_str())];
            assert_eq!(typecheck_commands(&files), ["pip install pre-commit", command]);
            let shell = PythonTypecheck.jobs(&facts_with(&files)).remove(0).shell.unwrap();
            assert_eq!(shell.packages, packages);
        }
    }

    /// Force-enabling the rule on a project with no Python at all leaves the
    /// install out rather than naming a file that isn't there
    #[test]
    fn test_no_python_facts_means_no_install_step() {
        assert!(install_commands(&ProjectFacts::default()).is_empty());

        let jobs = PythonTest::default().jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].commands(), ["pip install pytest", "python -m pytest"]);
    }

    fn package_for(requires_python: &str) -> &'static str {
        let pyproject =
            format!("[project]\nname = \"p\"\nrequires-python = \"{requires_python}\"\n");
        package(&facts_with(&[("pyproject.toml", &pyproject)]))
    }

    /// pip refuses `pip install .` on an interpreter the project's
    /// `requires-python` excludes, so the package has to be one it admits
    #[test]
    fn test_package_follows_requires_python() {
        // The default stands whenever it's allowed
        for spec in [
            ">=3.8",
            ">=3.12",
            "<4",
            ">=3.9,<3.14",
            "~=3.10",
            "==3.12.*",
            ">=3.12.4",
        ] {
            assert_eq!(package_for(spec), "python312", "{spec}");
        }
        // Too old for the project: the oldest one it allows
        assert_eq!(package_for(">=3.13"), "python313");
        assert_eq!(package_for(">3.13"), "python313");
        assert_eq!(package_for(">=3.14"), "python314");
        assert_eq!(package_for("~=3.13.1"), "python313");
        assert_eq!(package_for(">=3.13rc1"), "python313");
        assert_eq!(package_for("===3.13"), "python313");
        // Too new for it: the newest one it allows
        assert_eq!(package_for(">=3.8,<3.12"), "python311");
        assert_eq!(package_for("<=3.11"), "python311");
        assert_eq!(package_for("==3.11.*"), "python311");
        // Equidistant from the default: the newer one
        assert_eq!(package_for(">=3.8, !=3.12.*"), "python313");
        // Excluding one release leaves the rest of its series
        assert_eq!(package_for("!=3.12.0"), "python312");
        // A trailing comma is fine by pip
        assert_eq!(package_for(">=3.13,"), "python313");
    }

    fn poetry_package_for(python: &str) -> &'static str {
        let pyproject = format!(
            "[tool.poetry]\nname = \"p\"\n[tool.poetry.dependencies]\npython = \"{python}\"\n"
        );
        package(&facts_with(&[("pyproject.toml", &pyproject)]))
    }

    /// Poetry refuses to install under an interpreter its `python`
    /// dependency excludes, and the constraint is written in Poetry's own
    /// grammar rather than PEP 440's
    #[test]
    fn test_package_follows_poetry_python_dependency() {
        for spec in [
            "^3.8",
            "^3.12",
            "^3.12.4",
            "*",
            ">=3.9,<3.14",
            ">=3.9 <3.14",
            ">= 3.9, < 3.14",
            "3.12.*",
            "3.12",
            "~3.12",
            "^3.9 || ^3.12",
            "3.*",
        ] {
            assert_eq!(poetry_package_for(spec), "python312", "{spec}");
        }
        // Too old for the project: the oldest one it allows
        assert_eq!(poetry_package_for("^3.13"), "python313");
        assert_eq!(poetry_package_for("^3.13.1"), "python313");
        assert_eq!(poetry_package_for("~3.13"), "python313");
        assert_eq!(poetry_package_for(">=3.13"), "python313");
        assert_eq!(poetry_package_for("3.14.*"), "python314");
        // Too new for it: the newest one it allows
        assert_eq!(poetry_package_for("~3.11"), "python311");
        assert_eq!(poetry_package_for("~3.11.2"), "python311");
        assert_eq!(poetry_package_for(">=3.8,<3.12"), "python311");
        assert_eq!(poetry_package_for("^3.8,!=3.12.*"), "python313");
        assert_eq!(poetry_package_for("3.11.*"), "python311");
        assert_eq!(poetry_package_for("~3.10 || ^3.11, <3.12"), "python311");
        assert_eq!(poetry_package_for("3.9 || 3.13"), "python313");

        // Unreadable or unsatisfiable keeps the default, as for pip
        for spec in ["", "^3.12rc1", "^3.*", "^3.13,<3.13", ">=4", "3.8 - 3.11"] {
            assert_eq!(poetry_package_for(spec), "python312", "{spec:?}");
        }
        // So does a project held to a release older than the oldest listed
        for spec in ["3.10.*", "~3.9", "^3.8,<3.11", "~3.9 || ^3.10, <3.11"] {
            assert_eq!(poetry_package_for(spec), "python312", "{spec:?}");
        }

        // `[project] requires-python` is what Poetry 2 reads when both exist
        let facts = facts_with(&[(
            "pyproject.toml",
            "[project]\nname = \"p\"\nrequires-python = \">=3.13\"\n\
             [tool.poetry.dependencies]\npython = \"^3.11\"\n",
        )]);
        assert_eq!(package(&facts), "python313");
    }

    /// The jobs that run the project's Python get the admitted package,
    /// not the fixed default. The ruff jobs run none of it.
    #[test]
    fn test_jobs_use_the_admitted_package() {
        let facts = facts_with(&[(
            "pyproject.toml",
            "[project]\nname = \"p\"\nrequires-python = \">=3.13\"\n",
        )]);
        let rules: [&dyn Rule; 5] = [
            &PythonTest::default(),
            &PythonLint,
            &PythonFmt,
            &PythonTypecheck,
            &PythonRelease,
        ];
        for rule in rules {
            for job in rule.jobs(&facts) {
                assert_eq!(job.image.as_deref(), Some(CIBOX_IMAGE), "{}", job.id);
                let packages = &job.shell.as_ref().unwrap().packages;
                match job.id.as_str() {
                    "python-lint" | "python-fmt" => assert_eq!(packages, &["ruff"], "{}", job.id),
                    _ => assert_eq!(packages, &["python313"], "{}", job.id),
                }
            }
        }
    }

    /// The interpreter of a dev shell sits in the read-only nix store, so a
    /// bare `pip install` has nowhere to put a package. Every job that runs
    /// pip needs the hook that creates a virtualenv once and activates it in
    /// each step.
    #[test]
    fn test_pip_jobs_install_into_a_virtualenv() {
        let facts = facts_with(&[("pyproject.toml", PACKAGE), ("test_p.py", "")]);
        let pip_rules: [&dyn Rule; 3] = [&PythonTest::default(), &PythonTypecheck, &PythonRelease];
        for rule in pip_rules {
            let job = &rule.jobs(&facts)[0];
            assert!(
                job.commands().iter().any(|c| c.contains("pip install")),
                "{}",
                job.id
            );
            assert_eq!(
                job.shell,
                Some(
                    Shell::new(&["python312"])
                        .with_prebuilt_libs()
                        .with_hook(VENV_HOOK)
                ),
                "{}",
                job.id
            );
        }

        // A configured version swaps the interpreter and keeps the hook
        let rule = PythonTest {
            versions: vec!["3.13".to_string()],
        };
        assert_eq!(
            rule.jobs(&facts)[0].shell,
            Some(
                Shell::new(&["python313"])
                    .with_prebuilt_libs()
                    .with_hook(VENV_HOOK)
            )
        );
        let rule = PythonTest {
            versions: vec!["3.11".to_string(), "3.14".to_string()],
        };
        for leg in rule.jobs(&facts)[0].matrix.as_ref().unwrap() {
            assert_eq!(leg.shell.hook.as_deref(), Some(VENV_HOOK), "{}", leg.version);
        }
    }

    /// Runs the hook in a scratch home, whose `store` directory stands in for
    /// the nix store and has the job's `python`. It creates a virtualenv that
    /// says which `python` made it. Prints that and `PYTHONPATH`.
    fn run_venv_hook(setup: &str, pythonpath: Option<&str>) -> String {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        for bin in ["store/bin", ".venv/bin"] {
            let python = home.path().join(bin).join("python");
            fs::create_dir_all(python.parent().unwrap()).unwrap();
            let made = format!("mkdir -p \"$3/bin\"; echo MADE_BY={bin} > \"$3/bin/activate\"");
            fs::write(&python, format!("#!/bin/sh\n{made}\n")).unwrap();
            fs::set_permissions(&python, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let store = format!("^{}/store/", home.path().display());
        let hook = VENV_HOOK.replace("^/nix/store/", &store);
        let script = format!(
            "PATH=\"$HOME/store/bin:$PATH\"\n{setup}\n{hook}\necho \"$MADE_BY ${{PYTHONPATH-unset}}\""
        );
        let mut bash = std::process::Command::new("bash");
        bash.env("HOME", home.path()).env_remove("BASH_ENV").env_remove("PYTHONPATH");
        if let Some(value) = pythonpath {
            bash.env("PYTHONPATH", value);
        }
        let output = bash.args(["-euo", "pipefail", "-c", &script]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim_end_matches('\n').to_string()
    }

    #[test]
    fn test_venv_hook_drops_the_dev_shells_python_packages() {
        const PYTEST: &str = "/nix/store/x-pytest/lib/python3.14/site-packages";
        let run = |pythonpath| run_venv_hook("", pythonpath);
        assert_eq!(run(None), "store/bin unset");
        assert_eq!(run(Some(PYTEST)), "store/bin ");
        assert_eq!(
            run(Some(&format!("src:{PYTEST}:/a b/lib:{PYTEST}"))),
            "store/bin src:/a b/lib"
        );
    }

    /// A project's hook that activates a virtualenv puts its `python` first
    /// on PATH, which may be another version than the job is for
    #[test]
    fn test_venv_hook_uses_the_jobs_python_over_an_active_virtualenv() {
        assert_eq!(run_venv_hook("PATH=\"$HOME/.venv/bin:$PATH\"", None), "store/bin unset");
    }

    /// ruff is one program from nixpkgs: its jobs install nothing, so they
    /// need neither an interpreter nor a virtualenv to install into
    #[test]
    fn test_ruff_jobs_need_no_interpreter() {
        let facts = facts_with(&[("pyproject.toml", PACKAGE), (".python-version", "3.13\n")]);
        let lint = &PythonLint.jobs(&facts)[0];
        let fmt = &PythonFmt.jobs(&facts)[0];
        for job in [lint, fmt] {
            assert_eq!(job.image.as_deref(), Some(CIBOX_IMAGE), "{}", job.id);
            assert_eq!(job.shell, Some(Shell::new(&["ruff"])), "{}", job.id);
            assert_eq!(job.steps[0], Step::checkout(), "{}", job.id);
        }
        assert_eq!(lint.commands(), ["ruff check ."]);
        assert_eq!(fmt.commands(), ["ruff format --check ."]);
    }

    #[test]
    fn test_versions_pin_or_matrix() {
        let one = PythonTest {
            versions: vec!["3.13".to_string()],
        };
        let jobs = one.jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(jobs[0].shell, Some(shell("python313")));
        assert_eq!(jobs[0].matrix, None);

        let two = PythonTest {
            versions: vec!["3.12".to_string(), "3.13".to_string()],
        };
        let jobs = two.jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(jobs[0].shell, None);
        let entries = jobs[0].matrix.as_ref().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].version, "3.12");
        assert_eq!(entries[0].shell, shell("python312"));
        assert_eq!(entries[1].version, "3.13");
        assert_eq!(entries[1].shell, shell("python313"));
    }

    /// `versions` end up as identifiers in the shell's nix expression. One
    /// that names no nixpkgs attribute is rejected by `parse_config`; if it
    /// reaches the rule anyway it gets the project's own package, not an
    /// attribute made up from the text.
    #[test]
    fn test_versions_naming_no_package_fall_back_to_the_default() {
        let facts = facts_with(&[(
            "pyproject.toml",
            "[project]\nname = \"p\"\nrequires-python = \">=3.14\"\n",
        )]);
        assert_eq!(package(&facts), "python314");
        for version in ["3.13-slim", "3.13.2", "3"] {
            let rule = PythonTest {
                versions: vec![version.to_string()],
            };
            let jobs = rule.jobs(&facts);
            assert_eq!(jobs[0].shell, Some(shell("python314")), "{version}");
            assert_eq!(jobs[0].matrix, None, "{version}");
        }

        // In a matrix only that leg falls back
        let rule = PythonTest {
            versions: vec!["3.13-slim".to_string(), "3.13".to_string()],
        };
        let jobs = rule.jobs(&facts);
        let entries = jobs[0].matrix.as_ref().unwrap();
        assert_eq!(entries[0].version, "3.13-slim");
        assert_eq!(entries[0].shell, shell("python314"));
        assert_eq!(entries[1].version, "3.13");
        assert_eq!(entries[1].shell, shell("python313"));
    }

    /// Anything unreadable or unsatisfiable keeps the default rather than
    /// guessing; pip then names the real problem
    #[test]
    fn test_package_falls_back_to_default() {
        for spec in [
            "",
            "3.13",
            ">=3.13; os_name == 'posix'",
            ">=4",
            "<3.8",
            ">=3.13,<3.12",
        ] {
            assert_eq!(package_for(spec), "python312", "{spec:?}");
        }
        // A project held to a release older than the oldest one listed:
        // none of the packages satisfies it
        for spec in ["<3.11", "<=3.10", "==3.9.*", "~=3.10.4", ">=3.8,<3.11"] {
            assert_eq!(package_for(spec), "python312", "{spec:?}");
        }
        assert_eq!(package(&ProjectFacts::default()), "python312");
        assert_eq!(
            package(&facts_with(&[("requirements.txt", "requests\n")])),
            "python312"
        );
    }

    /// A requirements-only project pinned to an older interpreter by
    /// `.python-version` can pin dependencies that don't install on 3.12
    /// (no wheel for it, `distutils` gone); the jobs run on the pinned one
    #[test]
    fn test_package_follows_python_version_file() {
        let pinned = |version: &str, pyproject: Option<&str>| {
            let mut files = vec![
                ("requirements.txt", "numpy==1.24.4\n"),
                (".python-version", version),
            ];
            if let Some(pyproject) = pyproject {
                files.push(("pyproject.toml", pyproject));
            }
            package(&facts_with(&files))
        };
        assert_eq!(pinned("3.11\n", None), "python311");
        assert_eq!(pinned("3.11.9\n", None), "python311");
        assert_eq!(pinned("# pyenv\n\n3.11.9\n3.13\n", None), "python311");
        assert_eq!(pinned("3.13 # newest\n", None), "python313");
        // No package listed for the pin: the nearest one there is
        assert_eq!(pinned("3.7\n", None), "python311");
        assert_eq!(pinned("3.10\n", None), "python311");
        assert_eq!(pinned("3.15\n", None), "python314");
        // Nothing a python3N package stands for: the default
        for version in [
            "pypy3.10\n",
            "system\n",
            "myenv\n",
            "3.13t\n",
            "3.13.0rc1\n",
            "2.7\n",
            "3\n",
            "",
        ] {
            assert_eq!(pinned(version, None), "python312", "{version:?}");
        }

        // requires-python still bounds it: the pin within the bound wins, a
        // pin outside it gets the admitted minor nearest to it
        const AT_LEAST_311: &str = "[project]\nname = \"p\"\nrequires-python = \">=3.11\"\n";
        assert_eq!(pinned("3.13\n", Some(AT_LEAST_311)), "python313");
        assert_eq!(pinned("3.9\n", Some(AT_LEAST_311)), "python311");
        // The newer of the two when they are as near to the pin
        const NOT_313: &str = "[project]\nname = \"p\"\nrequires-python = \"!=3.13.*\"\n";
        assert_eq!(pinned("3.13\n", Some(NOT_313)), "python314");
        const POETRY: &str =
            "[tool.poetry]\nname = \"p\"\n[tool.poetry.dependencies]\npython = \"~3.11\"\n";
        assert_eq!(pinned("3.13\n", Some(POETRY)), "python311");
        // ...and a bound that can't be read, or that none of the packages
        // meets, leaves the pin in charge
        const UNREADABLE: &str = "[project]\nname = \"p\"\nrequires-python = \"3.11\"\n";
        assert_eq!(pinned("3.13\n", Some(UNREADABLE)), "python313");
        const TOO_OLD: &str = "[project]\nname = \"p\"\nrequires-python = \"<3.11\"\n";
        assert_eq!(pinned("3.13\n", Some(TOO_OLD)), "python313");
        assert_eq!(pinned("3.9\n", Some(TOO_OLD)), "python311");
    }

    #[test]
    fn test_release_detected_for_publishable_pyproject() {
        let facts = facts_with(&[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"hatchling\"]\nbuild-backend = \"hatchling.build\"\n\
             [project]\nname = \"p\"\nversion = \"0.1.0\"\n",
        )]);
        assert!(PythonRelease.detect(&facts));
        let jobs = PythonRelease.jobs(&facts);
        assert!(jobs[0].tags_only);
        assert_eq!(jobs[0].secrets, vec!["TWINE_PASSWORD"]);
        assert!(jobs[0]
            .env
            .contains(&("TWINE_USERNAME".to_string(), "__token__".to_string())));
    }

    const MATURIN: &str = "[build-system]\nrequires = [\"maturin>=1,<2\"]\n\
                           build-backend = \"maturin\"\n[project]\nname = \"p\"\n";
    const CYTHON: &str = "[build-system]\nrequires = [\"setuptools\", \"cython\"]\n\
                          [project]\nname = \"p\"\n";

    fn release_jobs(pyproject: &str) -> Vec<Job> {
        PythonRelease.jobs(&facts_with(&[("pyproject.toml", pyproject)]))
    }

    /// PyPI refuses the wheel `python -m build` makes of an extension module
    #[test]
    fn test_compiled_package_gets_a_wheel_job_per_system() {
        let jobs = release_jobs(CYTHON);
        let ids: Vec<&str> = jobs.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(
            ids,
            ["python-release-linux", "python-release-macos", "python-release-windows", "python-release"]
        );
        for job in &jobs {
            assert!(job.tags_only, "{}", job.id);
            assert_eq!(job.secrets, ["TWINE_PASSWORD"], "{}", job.id);
            // A job run again after a failure finds some of its files there
            assert!(job.command("Upload to PyPI").contains("--skip-existing"), "{}", job.id);
        }
        let [linux, macos, windows, sdist] = &jobs[..] else { unreachable!() };
        assert!(linux.needs_docker && !linux.hosted_only);
        assert_eq!((macos.runs_on, macos.hosted_only), (RunnerOs::MacOs, true));
        assert_eq!((windows.runs_on, windows.hosted_only), (RunnerOs::Windows, true));
        assert!(linux.command("Build wheels").starts_with("CIBW_ARCHS='x86_64 aarch64' "));
        assert!(!linux.command("Build wheels").contains("rustup"));

        // The source goes last: with it there and a wheel missing, pip
        // compiles the project on the user's machine
        assert_eq!(sdist.needs, ids[..3]);
        assert_eq!(sdist.command("Build distribution"), "python -m build --sdist");
    }

    #[test]
    fn test_pure_package_is_released_in_one_job() {
        let jobs = release_jobs(PACKAGE);
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].needs.is_empty());
        assert_eq!(jobs[0].command("Build distribution"), "python -m build");
        assert_eq!(jobs[0].command("Upload to PyPI"), "twine upload dist/*");
    }

    #[test]
    fn test_wheels_of_a_rust_extension_get_a_toolchain() {
        let jobs = release_jobs(MATURIN);
        assert!(jobs[0].command("Build wheels").contains("https://sh.rustup.rs"));
        assert!(jobs[1].command("Install Rust targets").contains("x86_64-apple-darwin"));
    }

    /// cibuildwheel's variables win over pyproject.toml, so a job that set
    /// one the project configures would undo it
    #[test]
    fn test_the_projects_cibuildwheel_options_are_left_alone() {
        let build = |config: &str| -> Vec<String> {
            release_jobs(&format!("{MATURIN}{config}"))[..3]
                .iter()
                .map(|job| job.command("Build wheels").to_string())
                .collect()
        };
        let all = build("[tool.cibuildwheel]\narchs = \"native\"\nbefore-all = \"make\"\n");
        assert!(all.iter().all(|command| !command.contains("CIBW_")), "{all:?}");

        let linux = build("[tool.cibuildwheel.linux]\narchs = \"native\"\n");
        assert!(!linux[0].contains("CIBW_ARCHS") && linux[0].contains("CIBW_BEFORE_ALL"));
        assert!(linux[1].contains("CIBW_ARCHS") && linux[2].contains("CIBW_ARCHS"));
    }

    /// A `uv init` application has nothing to publish: uploading it would
    /// claim its name on PyPI the first time a version is tagged
    #[test]
    fn test_release_not_detected_for_an_application() {
        let facts = facts_with(&[(
            "pyproject.toml",
            "[project]\nname = \"p\"\nversion = \"0.1.0\"\ndependencies = []\n",
        )]);
        assert!(!PythonRelease.detect(&facts));
    }
}
