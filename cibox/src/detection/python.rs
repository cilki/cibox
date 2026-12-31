use super::pre_commit::Hook;
use configparser::ini::Ini;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// What installs a project and its dependencies
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installer {
    /// Poetry, where pip can't do it: `package-mode = false` makes
    /// poetry-core refuse to build the project, a `[tool.poetry]` package
    /// without a `[build-system]` doesn't tell pip to use poetry-core, and
    /// pip knows nothing of the Poetry group the test requirements are in.
    Poetry,
    /// uv, because `[tool.uv]` says where dependencies come from: a
    /// workspace, `sources` or an `index`. pip reads none of it and looks for
    /// all of them on PyPI, where a workspace member's name is missing or
    /// somebody else's package. Also uv for a project with a `uv.lock`: pip
    /// would install the newest release of everything instead of the versions
    /// the project is developed with, and fail the job over one of those.
    Uv,
    /// pip, for the dependencies alone. pyproject.toml's `[project]` describes
    /// an application rather than a package: there is no `[build-system]` (or
    /// `tool.uv.package` / `tool.pdm.distribution` says it isn't one) and no
    /// `setup.py`. uv and PDM never install the project itself then. `pip
    /// install .` would build it anyway with setuptools' fallback, whose
    /// automatic discovery refuses a flat layout with more than one
    /// top-level package (`app/` beside `migrations/`, a Django project's
    /// site and its apps) and fails the job before a test runs.
    PipDependencies,
    /// `pip install .`
    Pip,
}

/// A static type checker
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeChecker {
    Mypy,
    Pyright,
}

impl TypeChecker {
    /// Its name on PyPI, which is also its command
    pub fn name(self) -> &'static str {
        match self {
            TypeChecker::Mypy => "mypy",
            TypeChecker::Pyright => "pyright",
        }
    }
}

/// Where a project can declare requirements apart from its own
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetKind {
    /// A `[project.optional-dependencies]` extra, or one in setup.cfg's
    /// `[options.extras_require]`
    Extra,
    /// A PEP 735 `[dependency-groups]` group
    Group,
    /// A `[tool.poetry.group.<name>]`, or `dev` for the pre-1.2
    /// `[tool.poetry.dev-dependencies]` table Poetry still reads as one. Only
    /// Poetry can install these: pip knows nothing of them.
    PoetryGroup,
    /// A requirements file, named by its path relative to the project root,
    /// see [`requirements_files`]
    File,
}

/// A named set of requirements
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequirementSet {
    pub kind: SetKind,
    pub name: String,
}

/// How a project is type-checked
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeChecking {
    pub checker: TypeChecker,
    /// The configuration says what to check. mypy refuses to run without a
    /// target there or on the command line. Pyright takes the whole project.
    pub has_targets: bool,
    /// Where the project lists the checker, usually beside its plugins and
    /// the stubs the code is checked against
    pub requirements: Option<RequirementSet>,
    /// The stage of the project's pre-commit hook that runs the checker, see
    /// [`hook_stage`]
    pub hook_stage: Option<&'static str>,
}

/// Facts about a Python project
#[derive(Debug, Clone, Default)]
pub struct PythonFacts {
    /// A requirements.txt is present, so the project's dependencies install
    /// with `pip install -r requirements.txt`
    pub has_requirements_txt: bool,
    /// The checkout is a distribution pip can build, so `pip install .`
    /// installs the project and its dependencies: a `setup.py`, or a
    /// pyproject.toml declaring `[project]` or a `[build-system]`. A
    /// pyproject.toml carrying nothing but tool config (`[tool.ruff]`, …) is
    /// not one — there `pip install .` builds an empty `UNKNOWN-0.0.0`
    /// distribution and installs none of the project's dependencies. Nor is
    /// an application ([`Installer::PipDependencies`]), or a project out of
    /// Poetry's package mode.
    pub installable: bool,
    /// What the test job installs the project with, or `None` if there is
    /// nothing to install beyond its requirements files
    pub installer: Option<Installer>,
    /// pyproject.toml names a package, so it can be built and uploaded to
    /// PyPI: in `[project]` alongside a `[build-system]`, or in
    /// `[tool.poetry]` when poetry-core is the build backend (Poetry before
    /// 2.0). uv's `tool.uv.package` and PDM's `tool.pdm.distribution`
    /// override the `[build-system]` test either way. Poetry's
    /// `package-mode = false` and a `Private ::` classifier opt out.
    pub publishable: bool,
    /// `[project] requires-python` from pyproject.toml, or setup.cfg's
    /// `python_requires`, verbatim: the interpreter versions pip will agree
    /// to install the project on
    pub requires_python: Option<String>,
    /// `[tool.poetry.dependencies] python` from pyproject.toml, verbatim, in
    /// Poetry's own constraint syntax (`^3.11`): the interpreter versions
    /// Poetry will agree to install the project on. Poetry checks the running
    /// interpreter against it before installing anything, and poetry-core
    /// writes it into the built distribution's `Requires-Python`, so pip
    /// enforces it too. Poetry 2 projects declare `[project] requires-python`
    /// instead, which Poetry reads first when both are present.
    pub poetry_python: Option<String>,
    /// The minor of the CPython 3 release `.python-version` pins (`10` for
    /// `3.10` or `3.10.12`): the interpreter the project is developed on, as
    /// written by pyenv, `uv python pin` and `uv init`. Unlike
    /// `requires-python` it is a preference, not a bound — but it is the only
    /// statement of a version a requirements-only project makes, and its
    /// pins (wheels built for that interpreter, packages since dropped from
    /// the standard library) may not install on any other.
    pub pinned_minor: Option<u64>,
    /// Where the test requirements are (pytest plugins and the like), see
    /// [`TEST_SETS`]: at most one set of each kind
    pub test_sets: Vec<RequirementSet>,
    /// pytest has something to run: the project configures pytest, or has a
    /// file pytest collects by default. Without either, `pytest` collects
    /// nothing and exits 5, failing the job on a project that has no tests.
    pub has_tests: bool,
    /// Building the project takes its version from the git tags, see
    /// [`version_from_git`]
    pub version_from_git: bool,
    /// Building the project compiles a Rust extension module, with maturin or
    /// setuptools-rust
    pub has_rust_extension: bool,
    /// Building the project compiles an extension module in any language, so
    /// its wheels are for one platform each, see [`has_extension`]
    pub has_extension: bool,
    /// Building the project runs Meson, with meson-python
    pub uses_meson: bool,
    /// The options `[tool.cibuildwheel]` sets, as `archs`, or as `linux.archs`
    /// for one in the table of a single platform
    pub cibuildwheel_options: Vec<String>,
    /// The type checker the project configures, see [`type_checking`]
    pub type_checking: Option<TypeChecking>,
}

/// Directories visited looking for a test file before giving up and
/// assuming there are tests. A project with tests usually has one within the
/// first few directories; this only bounds a tree with none.
const MAX_TEST_SEARCH_DIRS: usize = 2000;

/// Whether pytest would find tests to run in the project at `path`.
///
/// Configuring pytest counts by itself: a project that does may also have
/// changed `python_files` or `testpaths`, and either one moves what gets
/// collected out from under the default patterns.
fn has_tests(path: &Path, pyproject: &Value) -> bool {
    let ini_section = |file: &str, section: &str| {
        fs::read_to_string(path.join(file))
            .is_ok_and(|ini| ini.lines().any(|line| line.trim() == section))
    };
    pyproject.pointer("/tool/pytest").is_some()
        || path.join("pytest.ini").is_file()
        || path.join(".pytest.ini").is_file()
        || ini_section("setup.cfg", "[tool:pytest]")
        || ini_section("tox.ini", "[pytest]")
        || has_test_file(path)
}

/// Whether a file matching pytest's default `python_files` (`test_*.py`,
/// `*_test.py`) is somewhere pytest would look for it. The directories
/// pytest's default `norecursedirs` skips are skipped here too, as are
/// virtualenvs, which it doesn't collect from either. A tree too large to
/// search within [`MAX_TEST_SEARCH_DIRS`] counts as having tests, which keeps
/// the rule on when this can't tell.
fn has_test_file(path: &Path) -> bool {
    let mut stack = vec![path.to_path_buf()];
    let mut budget = MAX_TEST_SEARCH_DIRS;
    while let Some(dir) = stack.pop() {
        if budget == 0 {
            return true;
        }
        budget -= 1;
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                let skipped = name.starts_with('.')
                    || name.ends_with(".egg")
                    || matches!(
                        name,
                        "build" | "dist" | "node_modules" | "venv" | "CVS" | "_darcs" | "{arch}"
                    );
                if !skipped && !entry.path().join("pyvenv.cfg").is_file() {
                    stack.push(entry.path());
                }
            } else if name
                .strip_suffix(".py")
                .is_some_and(|stem| stem.starts_with("test_") || stem.ends_with("_test"))
            {
                return true;
            }
        }
    }
    false
}

/// The names a project's test requirements go by, most specific first: the
/// first one of each kind is what the test job installs. `dev` comes last
/// since it is the catch-all that usually carries pytest when nothing narrower
/// exists.
const TEST_SETS: [&str; 4] = ["test", "tests", "testing", "dev"];

/// The sections of an ini file
type Sections = HashMap<String, HashMap<String, Option<String>>>;

/// The sections of the ini file `name` in `path`, empty if there is none to
/// read
fn ini_file(path: &Path, name: &str) -> Sections {
    let mut ini = Ini::new();
    // An indented line continues the value above it. Without this, each
    // requirement listed under an extra would pass for an extra of its own.
    ini.set_multiline(true);
    fs::read_to_string(path.join(name))
        .ok()
        .and_then(|contents| ini.read(contents).ok())
        .unwrap_or_default()
}

/// The requirements files present in the project at `path` for the sets
/// `names`, by name first (narrowest wins, as for extras and groups) and
/// then by the spellings projects use for it: `requirements-dev.txt`,
/// `requirements_dev.txt`, `dev-requirements.txt`, `dev_requirements.txt`,
/// and `requirements/dev.txt`.
fn requirements_files<'a>(
    path: &'a Path,
    names: &'a [&'a str],
) -> impl Iterator<Item = String> + 'a {
    names
        .iter()
        .flat_map(|name| {
            [
                format!("requirements-{name}.txt"),
                format!("requirements_{name}.txt"),
                format!("{name}-requirements.txt"),
                format!("{name}_requirements.txt"),
                format!("requirements/{name}.txt"),
            ]
        })
        .filter(move |file| path.join(file).is_file())
}

/// The CPython 3 minor `.python-version` in `path` pins, see
/// [`PythonFacts::pinned_minor`]. pyenv reads the first version listed (one
/// per line, `#` comments allowed); one that isn't a plain `3.N[.P]` —
/// `pypy3.10`, `system`, a virtualenv name, a pre-release — names no
/// CPython release the jobs could run on and is ignored.
fn pinned_minor(path: &Path) -> Option<u64> {
    let version = super::pinned_version(&path.join(".python-version"))?;
    match super::release_numbers(&version)?[..] {
        [3, minor, ..] => Some(minor),
        _ => None,
    }
}

/// Build requirements that take a project's version from its git tags, as PyPI
/// normalizes their names
const GIT_VERSIONERS: [&str; 9] = [
    "flit-scm",
    "hatch-vcs",
    "pbr",
    "poetry-dynamic-versioning",
    "setuptools-git-versioning",
    "setuptools-scm",
    "uv-dynamic-versioning",
    "versioneer",
    "versioningit",
];

/// The name of the package `requirement` asks for, as PyPI normalizes it
fn requirement_name(requirement: &str) -> String {
    // It ends where the extras, version or marker begin
    requirement
        .trim_start()
        .split(|c: char| !c.is_ascii_alphanumeric() && !"-_.".contains(c))
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .replace(['_', '.'], "-")
}

/// Whether pyproject.toml's `[build-system]` requires one of `packages`, named
/// as PyPI normalizes them
fn build_requires(pyproject: &Value, packages: &[&str]) -> bool {
    pyproject
        .pointer("/build-system/requires")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|requirement| packages.contains(&requirement_name(requirement).as_str()))
}

/// Whether building the project at `path` takes its version from the git
/// tags: with one of [`GIT_VERSIONERS`], with PDM's own `scm` source, or with
/// a call in a `setup.py` that may predate pyproject.toml.
fn version_from_git(path: &Path, pyproject: &Value) -> bool {
    let pdm_scm =
        pyproject.pointer("/tool/pdm/version/source").and_then(Value::as_str) == Some("scm");
    build_requires(pyproject, &GIT_VERSIONERS)
        || pdm_scm
        || fs::read_to_string(path.join("setup.py")).is_ok_and(|setup| {
            ["use_scm_version", "pbr=True", "versioneer.get_version"]
                .iter()
                .any(|call| setup.contains(call))
        })
}

/// Build requirements that are only there to compile Rust
const RUST_BUILDERS: [&str; 2] = ["maturin", "setuptools-rust"];

/// Build requirements that are only there to compile C, C++ or Cython
const C_BUILDERS: [&str; 7] = [
    "cffi",
    "cython",
    "meson-python",
    "nanobind",
    "pybind11",
    "scikit-build",
    "scikit-build-core",
];

/// Whether building the project at `path` compiles an extension module: it
/// requires a tool for that, declares the module to setuptools, or configures
/// cibuildwheel, which refuses a project without one.
fn has_extension(path: &Path, pyproject: &Value) -> bool {
    pyproject.pointer("/tool/cibuildwheel").is_some()
        || pyproject.pointer("/tool/setuptools/ext-modules").is_some()
        || build_requires(pyproject, &RUST_BUILDERS)
        || build_requires(pyproject, &C_BUILDERS)
        || fs::read_to_string(path.join("setup.py")).is_ok_and(|setup| {
            ["ext_modules", "cffi_modules", "rust_extensions"]
                .iter()
                .any(|argument| setup.contains(argument))
        })
}

/// See [`PythonFacts::cibuildwheel_options`]
fn cibuildwheel_options(pyproject: &Value) -> Vec<String> {
    let table = pyproject.pointer("/tool/cibuildwheel").and_then(Value::as_object);
    let mut options = Vec::new();
    for (key, value) in table.into_iter().flatten() {
        match value.as_object() {
            Some(platform) if matches!(key.as_str(), "linux" | "macos" | "windows") => {
                options.extend(platform.keys().map(|option| format!("{key}.{option}")));
            }
            _ => options.push(key.clone()),
        }
    }
    options
}

/// Whether the mypy configuration of the project at `path` says what to
/// check, or `None` if there is none. mypy reads the first of these files
/// that configures it.
fn mypy_targets(path: &Path, pyproject: &Value) -> Option<bool> {
    const TARGETS: [&str; 3] = ["files", "packages", "modules"];
    let in_ini = |file: &str| {
        ini_file(path, file).get("mypy").map(|section| {
            TARGETS.iter().any(|key| {
                section.get(*key).is_some_and(|v| v.as_ref().is_some_and(|v| !v.trim().is_empty()))
            })
        })
    };
    ["mypy.ini", ".mypy.ini"]
        .into_iter()
        .find(|file| path.join(file).is_file())
        // The file may configure single modules only
        .map(|file| in_ini(file).unwrap_or(false))
        .or_else(|| {
            let mypy = pyproject.pointer("/tool/mypy")?;
            Some(TARGETS.iter().any(|key| match mypy.get(key) {
                Some(Value::Array(targets)) => !targets.is_empty(),
                Some(Value::String(targets)) => !targets.trim().is_empty(),
                _ => false,
            }))
        })
        .or_else(|| in_ini("setup.cfg"))
}

/// Names of requirements files that may list a type checker, besides
/// [`TEST_SETS`]
const TYPING_SETS: [&str; 6] = ["typing", "types", "typecheck", "mypy", "pyright", "lint"];

/// Every requirement set of the project at `path`, with the names of the
/// packages it lists. Those the test job installs come first.
fn requirement_sets(
    path: &Path,
    pyproject: &Value,
    setup_cfg: &Sections,
) -> Vec<(RequirementSet, Vec<String>)> {
    let table = |key: &str| pyproject.pointer(key).and_then(Value::as_object);
    let array = |requirements: &Value| -> Vec<String> {
        let requirements = requirements.as_array().into_iter().flatten();
        requirements.filter_map(Value::as_str).map(requirement_name).collect()
    };
    let lines = |text: &str| text.lines().map(requirement_name).collect::<Vec<_>>();

    let mut sets = Vec::new();
    let mut add = |kind, name: &str, packages: Vec<String>| {
        // The names end up in commands
        let plain = name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
        if plain {
            sets.push((RequirementSet { kind, name: name.to_string() }, packages));
        }
    };
    for (name, requirements) in table("/project/optional-dependencies").into_iter().flatten() {
        add(SetKind::Extra, name, array(requirements));
    }
    for (name, requirements) in setup_cfg.get("options.extras_require").into_iter().flatten() {
        let requirements = requirements.as_deref().unwrap_or_default();
        add(SetKind::Extra, name, lines(requirements));
    }
    for (name, requirements) in table("/dependency-groups").into_iter().flatten() {
        add(SetKind::Group, name, array(requirements));
    }
    let packages = |table: &Map<String, Value>| table.keys().map(|k| requirement_name(k)).collect();
    if let Some(dev) = table("/tool/poetry/dev-dependencies") {
        add(SetKind::PoetryGroup, "dev", packages(dev));
    }
    for (name, group) in table("/tool/poetry/group").into_iter().flatten() {
        let dependencies = group.get("dependencies").and_then(Value::as_object);
        add(SetKind::PoetryGroup, name, dependencies.map(packages).unwrap_or_default());
    }
    for file in requirements_files(path, &[&TEST_SETS[..], &TYPING_SETS].concat()) {
        let contents = fs::read_to_string(path.join(&file)).unwrap_or_default();
        add(SetKind::File, &file, lines(&contents));
    }

    // By name, since setup.cfg's extras come in no particular order. The files
    // are in order already.
    sets.sort_by_key(|(set, _)| {
        let rank = TEST_SETS.iter().position(|test| *test == set.name);
        let name = if set.kind == SetKind::File { String::new() } else { set.name.clone() };
        (rank.unwrap_or(TEST_SETS.len()), name)
    });
    sets
}

/// The stage of the pre-commit hook that runs `checker`, or `None` without a
/// hook that works on a CI runner. The ones published for mypy and pyright
/// bring the checker along. A local hook starts whatever the developer has
/// installed, and one that names a Python version fails where only another is.
fn hook_stage(hooks: &[Hook], checker: TypeChecker) -> Option<&'static str> {
    let published = match checker {
        TypeChecker::Mypy => "/mirrors-mypy",
        TypeChecker::Pyright => "/pyright-python",
    };
    let hook = hooks.iter().find(|hook| {
        hook.id == checker.name()
            && hook.repo.trim_end_matches('/').trim_end_matches(".git").ends_with(published)
            && hook.language.as_deref().is_none_or(|language| language == "python")
            && hook.python.as_deref().is_none_or(|python| ["python", "python3"].contains(&python))
    })?;
    let runs_in = |names: &[&str]| hook.stages.iter().any(|stage| names.contains(&stage.as_str()));
    // `commit` and `push` are what pre-commit called them before 3.2
    if hook.stages.is_empty() || runs_in(&["pre-commit", "commit"]) {
        Some("pre-commit")
    } else if runs_in(&["manual"]) {
        Some("manual")
    } else {
        runs_in(&["pre-push", "push"]).then_some("pre-push")
    }
}

/// The type checker the project at `path` configures, in a file of its own or
/// as a pre-commit hook. With both checkers, it is the one with a hook, then
/// the one the project lists among its requirements, or else mypy.
fn type_checking(
    path: &Path,
    pyproject: &Value,
    sets: &[(RequirementSet, Vec<String>)],
) -> Option<TypeChecking> {
    let mypy = mypy_targets(path, pyproject);
    let pyright = path.join("pyrightconfig.json").is_file()
        || pyproject.pointer("/tool/pyright").is_some();
    let hooks = super::pre_commit::hooks(path);

    let configured = [(TypeChecker::Mypy, mypy.is_some()), (TypeChecker::Pyright, pyright)]
        .into_iter()
        .map(|(checker, has_config)| {
            let mut listing =
                sets.iter().filter(|(_, names)| names.iter().any(|n| n == checker.name()));
            let typing = TypeChecking {
                checker,
                has_targets: checker == TypeChecker::Pyright || mypy == Some(true),
                requirements: listing.next().map(|(set, _)| set.clone()),
                hook_stage: hook_stage(&hooks, checker),
            };
            (typing, has_config)
        })
        .filter(|(typing, has_config)| *has_config || typing.hook_stage.is_some())
        .map(|(typing, _)| typing);
    // The first of equals, so mypy
    configured.min_by_key(|typing| (typing.hook_stage.is_none(), typing.requirements.is_none()))
}

pub(super) fn gather(path: &Path) -> Option<PythonFacts> {
    let has_pyproject = path.join("pyproject.toml").is_file();
    let has_setup_py = path.join("setup.py").is_file();
    let has_requirements_txt = path.join("requirements.txt").is_file();

    if !has_pyproject && !has_setup_py && !has_requirements_txt {
        return None;
    }

    let pyproject: Option<Value> = fs::read_to_string(path.join("pyproject.toml"))
        .ok()
        .and_then(|contents| toml::from_str(&contents).ok());
    // An unreadable or malformed pyproject.toml is treated as a build
    // definition we couldn't parse rather than as tool config: pip will make
    // its own attempt at it, and `pip install .` is the better guess for a
    // file that exists at all.
    let unparsed_pyproject = has_pyproject && pyproject.is_none();
    // Null without a readable file, and nothing is found in that
    let pyproject = pyproject.unwrap_or_default();
    let has = |key: &str| pyproject.pointer(key).is_some();
    let flag = |key: &str| pyproject.pointer(key).and_then(Value::as_bool);
    let text = |key: &str| pyproject.pointer(key).and_then(Value::as_str);

    // `[project]` alone describes an application as often as a library:
    // `uv init` writes one with no `[build-system]`, and uv (like PDM)
    // takes that as "not a package" — nothing is built or installed, only
    // its dependencies. Libraries declare a backend, as every packaging
    // tool's library template does; `tool.uv.package = true` is uv's way
    // to package one without, and `false` its way to opt one out.
    let package = flag("/tool/uv/package")
        .or(flag("/tool/pdm/distribution"))
        .unwrap_or(has("/build-system"));
    // `package-mode = false` is Poetry's switch for a project that only
    // uses it to manage dependencies: there is no package to build or upload
    let package_mode = flag("/tool/poetry/package-mode").unwrap_or(true);
    // Poetry before 2.0 keeps the metadata in `[tool.poetry]` rather than
    // `[project]`. poetry-core reads it from there, so `python -m build`
    // builds the distribution all the same — but only with poetry-core as
    // the backend: pip's setuptools fallback ignores it.
    let poetry_core =
        text("/build-system/build-backend").is_some_and(|b| b.starts_with("poetry.core"));
    // PyPI rejects any upload carrying this classifier: it is how a project
    // guards against being published by accident
    let private = pyproject
        .pointer("/project/classifiers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|classifier| classifier.trim_start().starts_with("Private ::"));
    let publishable = package_mode
        && !private
        && (package && has("/project/name") || poetry_core && has("/tool/poetry/name"));

    // setuptools takes the metadata from setup.cfg when there is no
    // `[project]` table, and Poetry never does
    let setup_cfg = if has("/project") || has("/tool/poetry") {
        HashMap::new()
    } else {
        ini_file(path, "setup.cfg")
    };

    let requires_python = text("/project/requires-python")
        .map(str::to_string)
        .or_else(|| setup_cfg.get("options")?.get("python_requires")?.clone());

    let sets = requirement_sets(path, &pyproject, &setup_cfg);
    let test_set = |kind| {
        let mut sets = sets.iter().map(|(set, _)| set);
        sets.find(|set| set.kind == kind && TEST_SETS.contains(&set.name.as_str())).cloned()
    };
    let test_file = requirements_files(path, &TEST_SETS).next();
    let test_sets: Vec<RequirementSet> = [SetKind::Extra, SetKind::Group, SetKind::PoetryGroup]
        .into_iter()
        .filter_map(test_set)
        .chain(test_file.map(|name| RequirementSet { kind: SetKind::File, name }))
        .collect();
    let buildable = has_setup_py || unparsed_pyproject || has("/project") || has("/build-system");
    let application = has("/project") && !package && !has_setup_py;
    let installable = buildable && package_mode && !application;
    let uses_meson = build_requires(&pyproject, &["meson-python"]);
    // uv, like pip, deletes the environment it builds a project in, which a
    // meson-python project installed in place still needs when it is imported.
    // The steps for pip deal with that.
    let locked = path.join("uv.lock").is_file() && !uses_meson;
    // uv needs a `[project]` to sync, or a workspace of them
    let uv = !has("/tool/poetry")
        && (has("/tool/uv/workspace")
            || has("/project") && (has("/tool/uv/sources") || has("/tool/uv/index") || locked));
    let installer = if !package_mode
        || test_sets.iter().any(|set| set.kind == SetKind::PoetryGroup)
        || has("/tool/poetry/name") && !buildable
    {
        Some(Installer::Poetry)
    } else if uv {
        Some(Installer::Uv)
    } else if application {
        Some(Installer::PipDependencies)
    } else {
        installable.then_some(Installer::Pip)
    };

    Some(PythonFacts {
        has_requirements_txt,
        installable,
        installer,
        publishable,
        requires_python,
        poetry_python: text("/tool/poetry/dependencies/python").map(str::to_string),
        pinned_minor: pinned_minor(path),
        test_sets,
        has_tests: has_tests(path, &pyproject),
        version_from_git: version_from_git(path, &pyproject),
        has_rust_extension: build_requires(&pyproject, &RUST_BUILDERS),
        has_extension: has_extension(path, &pyproject),
        uses_meson,
        cibuildwheel_options: cibuildwheel_options(&pyproject),
        type_checking: type_checking(path, &pyproject, &sets),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_no_python_files() {
        let dir = tempdir().unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_requirements_only_is_not_publishable() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "requests\n").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(facts.has_requirements_txt);
        assert!(!facts.installable);
        assert!(!facts.publishable);
    }

    #[test]
    fn test_setup_py_is_installable() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("setup.py"),
            "from setuptools import setup\nsetup()\n",
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(facts.installable);
        assert!(!facts.publishable);
    }

    #[test]
    fn test_installable_needs_a_build_definition_not_just_a_pyproject() {
        // Tool config alone: pip has nothing to build here
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.ruff]\nline-length = 100\n",
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.installer, None);
        assert!(!facts.installable && !facts.publishable);

        // A build backend without `[project]` — poetry, pdm, or setuptools
        // reading setup.cfg — builds all the same
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[build-system]\nrequires = [\"setuptools\"]\n",
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(facts.installable);
        assert!(!facts.publishable, "nothing names a package to publish");
    }

    const POETRY_CORE: &str =
        "[build-system]\nrequires = [\"poetry-core\"]\nbuild-backend = \"poetry.core.masonry.api\"\n";

    #[test]
    fn test_poetry_1_package_is_publishable() {
        // poetry-core builds from `[tool.poetry]` metadata, so `python -m
        // build` produces a real distribution without any `[project]`
        let facts = pyproject_facts(&format!(
            "{POETRY_CORE}[tool.poetry]\nname = \"p\"\nversion = \"0.1.0\"\n"
        ));
        assert!(facts.installable);
        assert!(facts.publishable);
    }

    #[test]
    fn test_poetry_metadata_needs_the_poetry_backend_to_publish() {
        // Without poetry-core pip falls back to setuptools, which ignores
        // `[tool.poetry]` and builds a 0.0.0 distribution with no dependencies
        let facts = pyproject_facts("[tool.poetry]\nname = \"p\"\nversion = \"0.1.0\"\n");
        assert!(!facts.publishable);
        let facts = pyproject_facts(
            "[build-system]\nrequires = [\"setuptools\"]\n\
             [tool.poetry]\nname = \"p\"\nversion = \"0.1.0\"\n",
        );
        assert!(!facts.publishable);
    }

    #[test]
    fn test_poetry_package_mode_false_is_not_publishable() {
        let facts = pyproject_facts(&format!(
            "{POETRY_CORE}[tool.poetry]\nname = \"p\"\npackage-mode = false\n"
        ));
        assert!(!facts.publishable);
        let facts = pyproject_facts(&format!(
            "{POETRY_CORE}[project]\nname = \"p\"\n[tool.poetry]\npackage-mode = false\n"
        ));
        assert!(!facts.publishable);
    }

    #[test]
    fn test_poetry_installs_what_pip_cannot() {
        // poetry-core refuses to build a project out of package mode
        for project in ["", "[project]\nname = \"p\"\n"] {
            for backend in ["", POETRY_CORE] {
                let facts = pyproject_facts(&format!(
                    "{project}{backend}[tool.poetry]\npackage-mode = false\n"
                ));
                assert_eq!(facts.installer, Some(Installer::Poetry), "{project}{backend}");
                assert!(!facts.installable, "{project}{backend}");
            }
        }

        // Without a backend, pip would use setuptools, which doesn't read
        // the dependencies in `[tool.poetry]`
        let named = "[tool.poetry]\nname = \"p\"\nversion = \"0.1.0\"\n";
        assert_eq!(pyproject_facts(named).installer, Some(Installer::Poetry));

        // pip builds a Poetry package that names its backend, and settings
        // for Poetry alone don't make a project one of Poetry's
        let packaged = pyproject_facts(&format!("{POETRY_CORE}{named}"));
        assert_eq!(packaged.installer, Some(Installer::Pip));
        let plugins = pyproject_facts("[tool.poetry.requires-plugins]\nx = \"*\"\n");
        assert_eq!(plugins.installer, None);
    }

    #[test]
    fn test_unparsable_pyproject_is_left_to_pip() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("pyproject.toml"), "[project\nname =").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(facts.installable);
        assert!(!facts.publishable);
    }

    const HATCHLING: &str =
        "[build-system]\nrequires = [\"hatchling\"]\nbuild-backend = \"hatchling.build\"\n";

    #[test]
    fn test_pyproject_with_project_name_is_publishable() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            format!("{HATCHLING}[project]\nname = \"mypkg\"\nversion = \"0.1.0\"\n"),
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(facts.installable);
        assert!(facts.publishable);
    }

    #[test]
    fn test_project_without_build_system_is_an_application() {
        // What `uv init` writes: uv builds and installs nothing of it
        let app = "[project]\nname = \"app\"\nversion = \"0.1.0\"\n\
                   requires-python = \">=3.12\"\ndependencies = []\n";
        let facts = pyproject_facts(app);
        assert_eq!(facts.installer, Some(Installer::PipDependencies));
        assert!(!facts.installable, "only its dependencies are installed");
        assert!(!facts.publishable);

        // ...unless the project asks to be packaged anyway
        for packaged in [
            format!("{app}[tool.uv]\npackage = true\n"),
            format!("{app}[tool.pdm]\ndistribution = true\n"),
        ] {
            let facts = pyproject_facts(&packaged);
            assert_eq!(facts.installer, Some(Installer::Pip));
            assert!(facts.installable && facts.publishable);
        }

        // A library is a package, not an application
        let facts = pyproject_facts(&format!("{HATCHLING}{app}"));
        assert_eq!(facts.installer, Some(Installer::Pip));
        assert!(facts.installable);
    }

    #[test]
    fn test_package_opt_outs_are_not_publishable() {
        let lib = format!("{HATCHLING}[project]\nname = \"p\"\nversion = \"0.1.0\"\n");
        assert!(!pyproject_facts(&format!("{lib}[tool.uv]\npackage = false\n")).publishable);
        assert!(!pyproject_facts(&format!("{lib}[tool.pdm]\ndistribution = false\n")).publishable);
        let private = lib.replace(
            "version",
            "classifiers = [\"Private :: Do Not Upload\"]\nversion",
        );
        let facts = pyproject_facts(&private);
        assert!(facts.installable);
        assert!(!facts.publishable);
    }

    #[test]
    fn test_requires_python_is_read_from_project_table() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"p\"\nrequires-python = \">=3.13\"\n",
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.requires_python.as_deref(), Some(">=3.13"));

        // Only `[project]` declares it; a tool table's key of the same name
        // says nothing about what pip will accept
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.x]\nrequires-python = \">=3.13\"\n",
        )
        .unwrap();
        assert_eq!(gather(dir.path()).unwrap().requires_python, None);
    }

    /// The name of the set of one kind the test job installs
    fn test_set(facts: &PythonFacts, kind: SetKind) -> Option<&str> {
        facts.test_sets.iter().find(|set| set.kind == kind).map(|set| set.name.as_str())
    }

    fn pyproject_facts(contents: &str) -> PythonFacts {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("pyproject.toml"), contents).unwrap();
        gather(dir.path()).unwrap()
    }

    /// A Poetry project declares its interpreters as a dependency on
    /// `python`, which is kept apart from `requires-python`: the syntax is
    /// Poetry's, not PEP 440's
    #[test]
    fn test_poetry_python_constraint_is_read_from_its_dependencies() {
        let facts = pyproject_facts(
            "[tool.poetry]\nname = \"p\"\n\
             [tool.poetry.dependencies]\npython = \"^3.11\"\nrequests = \"*\"\n",
        );
        assert_eq!(facts.poetry_python.as_deref(), Some("^3.11"));
        assert_eq!(facts.requires_python, None);

        // Both stay available as written; which one wins is the rule's call
        let facts = pyproject_facts(
            "[project]\nname = \"p\"\nrequires-python = \">=3.13\"\n\
             [tool.poetry.dependencies]\npython = \"^3.11\"\n",
        );
        assert_eq!(facts.requires_python.as_deref(), Some(">=3.13"));
        assert_eq!(facts.poetry_python.as_deref(), Some("^3.11"));

        // A Poetry project without the python dependency, or any other
        // dependency named python, declares nothing
        let facts = pyproject_facts("[tool.poetry]\nname = \"p\"\n");
        assert_eq!(facts.poetry_python, None);
        let facts = pyproject_facts("[tool.poetry.group.dev.dependencies]\npython = \"^3.11\"\n");
        assert_eq!(facts.poetry_python, None);
    }

    #[test]
    fn test_test_requirements_are_found_by_their_usual_names() {
        let facts = pyproject_facts(
            "[project]\nname = \"p\"\n[project.optional-dependencies]\n\
             docs = [\"sphinx\"]\ndev = [\"black\"]\ntests = [\"pytest-asyncio\"]\n",
        );
        assert_eq!(test_set(&facts, SetKind::Extra), Some("tests"), "narrowest name wins");
        assert_eq!(test_set(&facts, SetKind::Group), None);

        let facts = pyproject_facts("[dependency-groups]\ndev = [\"pytest\"]\n");
        assert_eq!(test_set(&facts, SetKind::Group), Some("dev"));
        assert_eq!(test_set(&facts, SetKind::Extra), None);

        // Extras nobody would run the tests with are left alone
        let facts = pyproject_facts(
            "[project]\nname = \"p\"\n[project.optional-dependencies]\ndocs = [\"sphinx\"]\n",
        );
        assert_eq!(test_set(&facts, SetKind::Extra), None);
    }

    const SETUP_CFG: &str = "[metadata]\nname = p\n\n\
        [options]\npackages = find:\ninstall_requires =\n    requests>=2.22.0\n\
        python_requires = >=3.13\n\n\
        [options.extras_require]\n# for CI\ndocs =\n    sphinx\n    test==1.0\n\
        dev =\n    pytest-mock\n    colorama; sys_platform==\"win32\"\n";

    fn setup_cfg_facts(files: &[(&str, &str)]) -> (Option<String>, Option<String>) {
        let dir = tempdir().unwrap();
        for (name, contents) in files {
            fs::write(dir.path().join(name), contents).unwrap();
        }
        let facts = gather(dir.path()).unwrap();
        let extra = test_set(&facts, SetKind::Extra).map(str::to_string);
        (facts.requires_python, extra)
    }

    /// setuptools reads the interpreters and extras from setup.cfg. `test`
    /// in there is a requirement of the `docs` extra, not an extra.
    #[test]
    fn test_setup_cfg_declares_the_interpreters_and_test_extra() {
        let declared = (Some(">=3.13".to_string()), Some("dev".to_string()));
        let setup_py = ("setup.py", "from setuptools import setup\nsetup()\n");
        let backend = ("pyproject.toml", "[build-system]\nrequires = [\"setuptools\"]\n");
        for build in [setup_py, backend] {
            assert_eq!(setup_cfg_facts(&[build, ("setup.cfg", SETUP_CFG)]), declared);
            assert_eq!(setup_cfg_facts(&[build]), (None, None));
            assert_eq!(setup_cfg_facts(&[build, ("setup.cfg", "[flake8]\n")]), (None, None));
        }
    }

    /// A `[project]` table replaces setup.cfg's metadata, and `poetry install
    /// --extras` fails on an extra that Poetry doesn't know
    #[test]
    fn test_setup_cfg_is_ignored_where_setuptools_does_not_read_it() {
        for pyproject in ["[project]\nname = \"p\"\n", "[tool.poetry]\nname = \"p\"\n"] {
            let files = [("pyproject.toml", pyproject), ("setup.cfg", SETUP_CFG)];
            assert_eq!(setup_cfg_facts(&files), (None, None), "{pyproject}");
        }
    }

    #[test]
    fn test_poetry_test_group_is_found() {
        let facts = pyproject_facts(
            "[tool.poetry]\nname = \"p\"\n\
             [tool.poetry.group.docs.dependencies]\nsphinx = \"*\"\n\
             [tool.poetry.group.dev.dependencies]\nblack = \"*\"\n\
             [tool.poetry.group.test.dependencies]\npytest-asyncio = \"*\"\n",
        );
        assert_eq!(
            test_set(&facts, SetKind::PoetryGroup),
            Some("test"),
            "narrowest name wins"
        );
        assert_eq!(test_set(&facts, SetKind::Group), None);

        // The pre-1.2 table is the `dev` group to Poetry
        let facts = pyproject_facts(
            "[tool.poetry]\nname = \"p\"\n[tool.poetry.dev-dependencies]\npytest = \"*\"\n",
        );
        assert_eq!(test_set(&facts, SetKind::PoetryGroup), Some("dev"));

        let facts = pyproject_facts(
            "[tool.poetry]\nname = \"p\"\n[tool.poetry.group.docs.dependencies]\nsphinx = \"*\"\n",
        );
        assert_eq!(test_set(&facts, SetKind::PoetryGroup), None);
    }

    fn test_requirements_with(files: &[&str]) -> Option<String> {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "requests\n").unwrap();
        for name in files {
            let file = dir.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "pytest-mock\n").unwrap();
        }
        test_set(&gather(dir.path()).unwrap(), SetKind::File).map(str::to_string)
    }

    #[test]
    fn test_test_requirements_file_is_found_by_its_usual_names() {
        for name in [
            "requirements-dev.txt",
            "requirements_test.txt",
            "test-requirements.txt",
            "dev_requirements.txt",
            "requirements/tests.txt",
        ] {
            assert_eq!(test_requirements_with(&[name]).as_deref(), Some(name));
        }
        // The narrowest name wins, as it does for extras and groups
        assert_eq!(
            test_requirements_with(&["requirements-dev.txt", "requirements-test.txt"]).as_deref(),
            Some("requirements-test.txt")
        );
        // Requirements for anything else are not the tests'
        assert_eq!(
            test_requirements_with(&["requirements-docs.txt", "requirements/prod.txt"]),
            None
        );
    }

    fn has_tests_with(files: &[(&str, &str)]) -> bool {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"p\"\n",
        )
        .unwrap();
        for (name, contents) in files {
            let file = dir.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
        }
        gather(dir.path()).unwrap().has_tests
    }

    /// Where `[tool.uv]` sends pip's search for a dependency is lost on pip
    #[test]
    fn test_uv_installs_what_pip_cannot_find() {
        let uv = |pyproject: &str| pyproject_facts(pyproject).installer == Some(Installer::Uv);
        const PROJECT: &str = "[project]\nname = \"p\"\n";
        const SOURCES: &str = "[tool.uv.sources]\nlib = { path = \"lib\" }\n";
        const INDEX: &str = "[[tool.uv.index]]\nurl = \"https://example.com/simple\"\n";
        assert!(uv(&format!("{PROJECT}{SOURCES}")));
        assert!(uv(&format!("{PROJECT}{INDEX}")));
        // The root of a workspace needs no project of its own
        assert!(uv("[tool.uv.workspace]\nmembers = [\"packages/*\"]\n"));

        // Other settings change nothing about where pip has to look
        assert!(!uv(PROJECT));
        assert!(!uv(&format!("{PROJECT}[tool.uv]\npackage = true\n")));
        // No project for uv to install, or one that is Poetry's
        assert!(!uv(SOURCES));
        assert!(!uv(&format!("{PROJECT}{SOURCES}[tool.poetry]\n")));
    }

    /// pip would install the newest releases instead of the locked ones
    #[test]
    fn test_uv_installs_a_project_with_a_uv_lock() {
        let installer = |pyproject: &str| {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("pyproject.toml"), pyproject).unwrap();
            fs::write(dir.path().join("uv.lock"), "version = 1\n").unwrap();
            gather(dir.path()).unwrap().installer
        };
        const PROJECT: &str = "[project]\nname = \"p\"\n";
        // An application and a package
        assert_eq!(installer(PROJECT), Some(Installer::Uv));
        assert_eq!(installer(&format!("{HATCHLING}{PROJECT}")), Some(Installer::Uv));

        // Without its build requirements, meson-python's in-place install
        // can't be imported
        let meson = HATCHLING.replace("hatchling", "meson-python");
        assert_eq!(installer(&format!("{meson}{PROJECT}")), Some(Installer::Pip));
        // Nothing for uv to install, or a project of Poetry's
        assert_eq!(installer("[tool.ruff]\n"), None);
        let poetry = format!("{POETRY_CORE}{PROJECT}[tool.poetry]\n");
        assert_eq!(installer(&poetry), Some(Installer::Pip));
    }

    #[test]
    fn test_version_from_git_is_found_in_the_build_definition() {
        let from_git = |file: &str, contents: &str| {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join(file), contents).unwrap();
            gather(dir.path()).unwrap().version_from_git
        };
        for requirement in ["hatch-vcs", "setuptools_scm[toml]>=6.2", "Setuptools-SCM >= 8", "pbr"] {
            let pyproject = format!("[build-system]\nrequires = [\"wheel\", \"{requirement}\"]\n");
            assert!(from_git("pyproject.toml", &pyproject), "{requirement}");
        }
        assert!(from_git("pyproject.toml", "[tool.pdm.version]\nsource = \"scm\"\n"));
        assert!(from_git("setup.py", "setup(use_scm_version=True)\n"));

        // A version in a file, and a requirement that only starts like one
        assert!(!from_git("pyproject.toml", HATCHLING));
        assert!(!from_git("pyproject.toml", "[build-system]\nrequires = [\"pbr-extras\"]\n"));
        assert!(!from_git("pyproject.toml", "[tool.pdm.version]\nsource = \"file\"\n"));
        assert!(!from_git("setup.py", "setup(version=\"1.0\")\n"));
    }

    #[test]
    fn test_rust_extension_is_found_in_the_build_requirements() {
        for (requirement, expected) in [
            ("maturin>=1.0,<2.0", true),
            ("setuptools_rust >= 1.7", true),
            ("setuptools", false),
        ] {
            let facts =
                pyproject_facts(&format!("[build-system]\nrequires = [\"wheel\", \"{requirement}\"]\n"));
            assert_eq!(facts.has_rust_extension, expected, "{requirement}");
        }
    }

    #[test]
    fn test_extension_is_found_in_the_build_definition() {
        let extension = |file: &str, contents: &str| {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join(file), contents).unwrap();
            gather(dir.path()).unwrap().has_extension
        };
        for requirement in ["maturin>=1", "Cython>=3", "scikit_build_core", "pybind11~=2.13"] {
            let pyproject = format!("[build-system]\nrequires = [\"wheel\", \"{requirement}\"]\n");
            assert!(extension("pyproject.toml", &pyproject), "{requirement}");
        }
        assert!(extension("pyproject.toml", "[tool.cibuildwheel]\nskip = \"pp*\"\n"));
        assert!(extension(
            "pyproject.toml",
            "[[tool.setuptools.ext-modules]]\nname = \"p._p\"\nsources = [\"p.c\"]\n"
        ));
        assert!(extension("setup.py", "setup(ext_modules=[Extension('p', ['p.c'])])\n"));

        assert!(!extension("pyproject.toml", HATCHLING));
        assert!(!extension("setup.py", "setup(packages=['p'])\n"));
        // Needed to run the project, not to build it
        assert!(!extension("pyproject.toml", "[project]\nname = \"p\"\ndependencies = [\"cffi\"]\n"));
    }

    #[test]
    fn test_cibuildwheel_options_are_listed_with_their_platform() {
        let facts = pyproject_facts(
            "[tool.cibuildwheel]\nskip = \"pp*\"\nenvironment = { A = \"1\" }\n\
             [tool.cibuildwheel.linux]\nbefore-all = \"make\"\n",
        );
        let mut options = facts.cibuildwheel_options;
        options.sort();
        assert_eq!(options, ["environment", "linux.before-all", "skip"]);
        assert!(pyproject_facts(HATCHLING).cibuildwheel_options.is_empty());
    }

    fn type_checking_with(files: &[(&str, &str)]) -> Option<TypeChecking> {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "requests\n").unwrap();
        for (name, contents) in files {
            let file = dir.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
        }
        gather(dir.path()).unwrap().type_checking
    }

    #[test]
    fn test_type_checker_is_found_by_its_configuration() {
        for (file, contents, checker, has_targets) in [
            ("pyproject.toml", "[tool.mypy]\nstrict = true\n", TypeChecker::Mypy, false),
            ("pyproject.toml", "[tool.mypy]\nfiles = [\"src\"]\n", TypeChecker::Mypy, true),
            ("pyproject.toml", "[tool.mypy]\nfiles = \"src\"\n", TypeChecker::Mypy, true),
            ("pyproject.toml", "[tool.mypy]\nfiles = []\n", TypeChecker::Mypy, false),
            ("mypy.ini", "[mypy]\npackages = p\n", TypeChecker::Mypy, true),
            ("mypy.ini", "[mypy-foo.*]\nignore_missing_imports = True\n", TypeChecker::Mypy, false),
            (".mypy.ini", "[mypy]\nmodules = p\n", TypeChecker::Mypy, true),
            ("setup.cfg", "[mypy]\nfiles =\n    src,\n    tests\n", TypeChecker::Mypy, true),
            ("pyproject.toml", "[tool.pyright]\n", TypeChecker::Pyright, true),
            ("pyrightconfig.json", "{}", TypeChecker::Pyright, true),
        ] {
            let expected = TypeChecking { checker, has_targets, requirements: None, hook_stage: None };
            assert_eq!(type_checking_with(&[(file, contents)]), Some(expected), "{file}: {contents}");
        }
        assert_eq!(type_checking_with(&[]), None);
        assert_eq!(type_checking_with(&[("setup.cfg", "[flake8]\n")]), None);
        // Listed, but not configured
        assert_eq!(type_checking_with(&[("requirements-dev.txt", "mypy\n")]), None);

        // mypy stops at the first file that configures it
        let files = [("mypy.ini", "[mypy]\n"), ("pyproject.toml", "[tool.mypy]\nfiles = \"src\"\n")];
        assert!(!type_checking_with(&files).unwrap().has_targets);
    }

    #[test]
    fn test_type_checker_is_looked_up_among_the_requirements() {
        let listed = |files: &[(&str, &str)]| {
            let mut files = files.to_vec();
            files.push(("mypy.ini", "[mypy]\n"));
            let set = type_checking_with(&files).unwrap().requirements?;
            Some((set.kind, set.name))
        };
        for (file, contents, kind, name) in [
            ("pyproject.toml", "[project.optional-dependencies]\ntyping = [\"mypy>=1\"]\n", SetKind::Extra, "typing"),
            ("setup.cfg", "[options.extras_require]\nlint =\n    ruff\n    mypy[reports]==1.8\n", SetKind::Extra, "lint"),
            ("pyproject.toml", "[dependency-groups]\ntypes = [\"MyPy ~= 1.8\"]\n", SetKind::Group, "types"),
            ("pyproject.toml", "[tool.poetry.group.lint.dependencies]\nmypy = \"*\"\n", SetKind::PoetryGroup, "lint"),
            ("pyproject.toml", "[tool.poetry.dev-dependencies]\nmypy = \"*\"\n", SetKind::PoetryGroup, "dev"),
            ("requirements/typing.txt", "# pinned\nmypy==1.8\n", SetKind::File, "requirements/typing.txt"),
        ] {
            assert_eq!(listed(&[(file, contents)]), Some((kind, name.to_string())), "{contents}");
        }
        // A set the tests use comes before one with an earlier name
        let both = "[dependency-groups]\nchecks = [\"mypy\"]\ndev = [\"mypy\"]\n";
        assert_eq!(listed(&[("pyproject.toml", both)]), Some((SetKind::Group, "dev".to_string())));
        // Another package, and a name that isn't safe in a command
        for other in ["checks = [\"mypy-extensions\"]", "\"x; id\" = [\"mypy\"]"] {
            let groups = format!("[dependency-groups]\n{other}\n");
            assert_eq!(listed(&[("pyproject.toml", &groups)]), None, "{other}");
        }
    }

    #[test]
    fn test_listed_type_checker_wins_when_both_are_configured() {
        let config = "[tool.mypy]\n[tool.pyright]\n";
        for (groups, expected) in [
            ("", TypeChecker::Mypy),
            ("dev = [\"pyright\"]\n", TypeChecker::Pyright),
            ("dev = [\"mypy\"]\n", TypeChecker::Mypy),
            ("dev = [\"mypy\", \"pyright\"]\n", TypeChecker::Mypy),
        ] {
            let facts = pyproject_facts(&format!("{config}[dependency-groups]\n{groups}"));
            assert_eq!(facts.type_checking.unwrap().checker, expected, "{groups}");
        }
    }

    #[test]
    fn test_type_checker_is_found_by_its_pre_commit_hook() {
        const MYPY: &str = "https://github.com/pre-commit/mirrors-mypy";
        const PYRIGHT: &str = "https://github.com/RobertCraigie/pyright-python";
        let found = |config: &str, repos: &[(&str, &str)]| {
            let hooks: String = repos
                .iter()
                .map(|(repo, hook)| format!("- repo: {repo}\n  hooks:\n  - {{{hook}}}\n"))
                .collect();
            let config = format!("{config}repos:\n{hooks}");
            let typing = type_checking_with(&[(".pre-commit-config.yaml", &config)])?;
            Some((typing.checker, typing.hook_stage.unwrap()))
        };

        // Without a configuration of the checker's own
        for (hook, stage) in [
            ("id: mypy", Some("pre-commit")),
            ("id: mypy, language: python, language_version: python3", Some("pre-commit")),
            ("id: mypy, stages: [manual, pre-commit]", Some("pre-commit")),
            ("id: mypy, stages: [commit]", Some("pre-commit")),
            ("id: mypy, stages: [manual]", Some("manual")),
            ("id: mypy, stages: [push]", Some("pre-push")),
            ("id: mypy, stages: [commit-msg]", None),
            // Whatever mypy or Python the developer has
            ("id: mypy, language: system", None),
            ("id: mypy, language_version: python3.9", None),
            ("id: other", None),
        ] {
            assert_eq!(found("", &[(MYPY, hook)]), stage.map(|s| (TypeChecker::Mypy, s)), "{hook}");
        }
        let git = format!("{MYPY}.git");
        assert!(found("", &[(&git, "id: mypy")]).is_some());
        assert_eq!(found("", &[("local", "id: mypy, language: system")]), None);

        // The defaults hold for a hook that says nothing else
        let manual = "default_stages: [manual]\n";
        assert_eq!(found(manual, &[(MYPY, "id: mypy")]), Some((TypeChecker::Mypy, "manual")));
        let pinned = "default_language_version: {python: python3.9}\n";
        assert_eq!(found(pinned, &[(MYPY, "id: mypy")]), None);

        let pyright = (PYRIGHT, "id: pyright");
        assert_eq!(found("", &[pyright]), Some((TypeChecker::Pyright, "pre-commit")));
        assert_eq!(
            found("", &[pyright, (MYPY, "id: mypy")]),
            Some((TypeChecker::Mypy, "pre-commit"))
        );
        // The checker with a hook goes before the one that is only configured
        let hook = format!("repos:\n- repo: {PYRIGHT}\n  hooks:\n  - id: pyright\n");
        let files = [("mypy.ini", "[mypy]\n"), (".pre-commit-config.yaml", &hook)];
        assert_eq!(type_checking_with(&files).unwrap().checker, TypeChecker::Pyright);
    }

    /// pytest exits 5 when it collects nothing, so a project without tests
    /// would get a test job that fails on every push
    #[test]
    fn test_project_without_tests_has_none() {
        assert!(!has_tests_with(&[]));
        assert!(!has_tests_with(&[
            ("src/p/__init__.py", ""),
            ("src/p/testing.py", ""),
            ("src/p/contest.py", ""),
        ]));
    }

    #[test]
    fn test_default_test_file_patterns_are_found_at_any_depth() {
        assert!(has_tests_with(&[("test_root.py", "")]));
        assert!(has_tests_with(&[("tests/unit/test_x.py", "")]));
        assert!(has_tests_with(&[("src/p/x_test.py", "")]));
    }

    /// pytest's default norecursedirs, and virtualenvs, are never collected
    /// from, so a test file in one doesn't make the project's suite non-empty
    #[test]
    fn test_test_files_where_pytest_does_not_look_are_ignored() {
        assert!(!has_tests_with(&[
            (".tox/py312/test_vendored.py", ""),
            ("build/lib/test_copy.py", ""),
            ("dist/test_x.py", ""),
            ("node_modules/x/test_x.py", ""),
            ("venv/lib/test_x.py", ""),
            ("p.egg/test_x.py", ""),
            ("env/pyvenv.cfg", ""),
            ("env/lib/site-packages/x/test_x.py", ""),
        ]));
    }

    /// Configuring pytest may move collection off the default patterns
    /// (`python_files = check_*.py`, `--doctest-modules`), so it counts
    #[test]
    fn test_pytest_configuration_counts_as_tests() {
        assert!(has_tests_with(&[("pytest.ini", "[pytest]\n")]));
        assert!(has_tests_with(&[(".pytest.ini", "[pytest]\n")]));
        assert!(has_tests_with(&[(
            "setup.cfg",
            "[metadata]\n[tool:pytest]\n"
        )]));
        assert!(has_tests_with(&[(
            "tox.ini",
            "[tox]\n[pytest]\naddopts = -q\n"
        )]));
        // A tox.ini or setup.cfg without a pytest section says nothing
        assert!(!has_tests_with(&[("tox.ini", "[tox]\nenvlist = py312\n")]));
        assert!(!has_tests_with(&[("setup.cfg", "[metadata]\nname = p\n")]));

        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"p\"\n[tool.pytest.ini_options]\naddopts = \"--doctest-modules\"\n",
        )
        .unwrap();
        assert!(gather(dir.path()).unwrap().has_tests);
    }
}
