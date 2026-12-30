use configparser::ini::Ini;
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
    /// somebody else's package.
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
    /// The `[project.optional-dependencies]` extra, or the one in setup.cfg's
    /// `[options.extras_require]`, holding the test requirements (pytest
    /// plugins and the like), see [`TEST_SETS`]
    pub test_extra: Option<String>,
    /// The PEP 735 `[dependency-groups]` group holding the test requirements,
    /// see [`TEST_SETS`]
    pub test_group: Option<String>,
    /// The Poetry group holding the test requirements, see [`TEST_SETS`]:
    /// a `[tool.poetry.group.<name>]`, or `dev` for the pre-1.2
    /// `[tool.poetry.dev-dependencies]` table Poetry still reads as one.
    /// Only Poetry can install these — pip knows nothing of them.
    pub poetry_test_group: Option<String>,
    /// The requirements file holding the test requirements, relative to the
    /// project root (`requirements-dev.txt`, `test-requirements.txt`,
    /// `requirements/test.txt`, …), see [`test_requirements_file`]. The
    /// usual home for pytest plugins in a project that keeps its
    /// dependencies in requirements files rather than in pyproject.toml.
    pub test_requirements: Option<String>,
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
    /// The options `[tool.cibuildwheel]` sets, as `archs`, or as `linux.archs`
    /// for one in the table of a single platform
    pub cibuildwheel_options: Vec<String>,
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
fn has_tests(path: &Path, pyproject: Option<&toml::Table>) -> bool {
    let tool_pytest = pyproject
        .and_then(|t| t.get("tool")?.get("pytest"))
        .is_some();
    let ini_section = |file: &str, section: &str| {
        fs::read_to_string(path.join(file))
            .is_ok_and(|ini| ini.lines().any(|line| line.trim() == section))
    };
    tool_pytest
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
/// first one a project declares is what the test job installs. `dev` comes
/// last since it is the catch-all that usually carries pytest when nothing
/// narrower exists.
const TEST_SETS: [&str; 4] = ["test", "tests", "testing", "dev"];

/// The first of [`TEST_SETS`] that is `declared`
fn first_test_set(declared: impl Fn(&str) -> bool) -> Option<String> {
    TEST_SETS
        .iter()
        .find(|name| declared(name))
        .map(|name| name.to_string())
}

/// The first of [`TEST_SETS`] that `table` has a key for
fn test_set(table: Option<&toml::Value>) -> Option<String> {
    let table = table?.as_table()?;
    first_test_set(|name| table.contains_key(name))
}

/// The sections of the setup.cfg in `path`, empty if there is none to read
fn setup_cfg(path: &Path) -> HashMap<String, HashMap<String, Option<String>>> {
    let mut ini = Ini::new();
    // An indented line continues the value above it. Without this, each
    // requirement listed under an extra would pass for an extra of its own.
    ini.set_multiline(true);
    fs::read_to_string(path.join("setup.cfg"))
        .ok()
        .and_then(|contents| ini.read(contents).ok())
        .unwrap_or_default()
}

/// The first test requirements file present in the project at `path`, by
/// [`TEST_SETS`] name first (narrowest wins, as for extras and groups) and
/// then by the spellings projects use for it: `requirements-dev.txt`,
/// `requirements_dev.txt`, `dev-requirements.txt`, `dev_requirements.txt`,
/// and `requirements/dev.txt`.
fn test_requirements_file(path: &Path) -> Option<String> {
    TEST_SETS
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
        .find(|file| path.join(file).is_file())
}

/// The CPython 3 minor `.python-version` in `path` pins, see
/// [`PythonFacts::pinned_minor`]. pyenv reads the first version listed (one
/// per line, `#` comments allowed); one that isn't a plain `3.N[.P]` —
/// `pypy3.10`, `system`, a virtualenv name, a pre-release — names no
/// CPython release the jobs could run on and is ignored.
fn pinned_minor(path: &Path) -> Option<u64> {
    let version = super::pinned_version(&path.join(".python-version"))?;
    let mut parts = version.split('.');
    let numeric = |part: Option<&str>| {
        part.filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|p| p.parse::<u64>().ok())
    };
    if numeric(parts.next())? != 3 {
        return None;
    }
    let minor = numeric(parts.next())?;
    match (parts.next(), parts.next()) {
        (None, None) => Some(minor),
        (patch @ Some(_), None) => numeric(patch).map(|_| minor),
        _ => None,
    }
}

/// pyproject.toml's `[tool.<name>]` table
fn tool<'a>(pyproject: &'a toml::Table, name: &str) -> Option<&'a toml::Value> {
    pyproject.get("tool")?.get(name)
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

/// Whether pyproject.toml's `[build-system]` requires one of `packages`, named
/// as PyPI normalizes them
fn build_requires(pyproject: Option<&toml::Table>, packages: &[&str]) -> bool {
    pyproject
        .and_then(|table| table.get("build-system")?.get("requires")?.as_array())
        .is_some_and(|requires| {
            requires.iter().filter_map(|r| r.as_str()).any(|requirement| {
                // The name ends where the extras, version or marker begin
                let name = requirement
                    .trim_start()
                    .split(|c: char| !c.is_ascii_alphanumeric() && !"-_.".contains(c))
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .replace(['_', '.'], "-");
                packages.contains(&name.as_str())
            })
        })
}

/// Whether building the project at `path` takes its version from the git
/// tags: with one of [`GIT_VERSIONERS`], with PDM's own `scm` source, or with
/// a call in a `setup.py` that may predate pyproject.toml.
fn version_from_git(path: &Path, pyproject: Option<&toml::Table>) -> bool {
    let pdm_scm = pyproject
        .and_then(|table| tool(table, "pdm")?.get("version")?.get("source")?.as_str())
        == Some("scm");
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
fn has_extension(path: &Path, pyproject: Option<&toml::Table>) -> bool {
    let configured = pyproject.is_some_and(|table| {
        tool(table, "cibuildwheel").is_some()
            || tool(table, "setuptools").is_some_and(|s| s.get("ext-modules").is_some())
    });
    configured
        || build_requires(pyproject, &RUST_BUILDERS)
        || build_requires(pyproject, &C_BUILDERS)
        || fs::read_to_string(path.join("setup.py")).is_ok_and(|setup| {
            ["ext_modules", "cffi_modules", "rust_extensions"]
                .iter()
                .any(|argument| setup.contains(argument))
        })
}

/// See [`PythonFacts::cibuildwheel_options`]
fn cibuildwheel_options(pyproject: Option<&toml::Table>) -> Vec<String> {
    let table = pyproject.and_then(|table| tool(table, "cibuildwheel")?.as_table());
    let mut options = Vec::new();
    for (key, value) in table.into_iter().flatten() {
        match value.as_table() {
            Some(platform) if matches!(key.as_str(), "linux" | "macos" | "windows") => {
                options.extend(platform.keys().map(|option| format!("{key}.{option}")));
            }
            _ => options.push(key.clone()),
        }
    }
    options
}

pub(super) fn gather(path: &Path) -> Option<PythonFacts> {
    let has_pyproject = path.join("pyproject.toml").is_file();
    let has_setup_py = path.join("setup.py").is_file();
    let has_requirements_txt = path.join("requirements.txt").is_file();

    if !has_pyproject && !has_setup_py && !has_requirements_txt {
        return None;
    }

    let pyproject = has_pyproject
        .then(|| fs::read_to_string(path.join("pyproject.toml")).ok())
        .flatten()
        .and_then(|contents| contents.parse::<toml::Table>().ok());

    let declares = |key: &str| pyproject.as_ref().is_some_and(|t| t.contains_key(key));
    // An unreadable or malformed pyproject.toml is treated as a build
    // definition we couldn't parse rather than as tool config: pip will make
    // its own attempt at it, and `pip install .` is the better guess for a
    // file that exists at all.
    let unparsed_pyproject = has_pyproject && pyproject.is_none();

    let poetry = pyproject.as_ref().and_then(|table| tool(table, "poetry"));
    // `[project]` alone describes an application as often as a library:
    // `uv init` writes one with no `[build-system]`, and uv (like PDM)
    // takes that as "not a package" — nothing is built or installed, only
    // its dependencies. Libraries declare a backend, as every packaging
    // tool's library template does; `tool.uv.package = true` is uv's way
    // to package one without, and `false` its way to opt one out.
    let package = pyproject.as_ref().is_some_and(|table| {
        let uv_package = tool(table, "uv").and_then(|uv| uv.get("package")?.as_bool());
        let pdm_distribution =
            tool(table, "pdm").and_then(|pdm| pdm.get("distribution")?.as_bool());
        uv_package
            .or(pdm_distribution)
            .unwrap_or_else(|| table.contains_key("build-system"))
    });
    let named = |section: Option<&toml::Value>| section.is_some_and(|s| s.get("name").is_some());
    // `package-mode = false` is Poetry's switch for a project that only
    // uses it to manage dependencies: there is no package to build or upload
    let package_mode = poetry
        .and_then(|poetry| poetry.get("package-mode")?.as_bool())
        .unwrap_or(true);
    let publishable = pyproject.as_ref().is_some_and(|table| {
        // Poetry before 2.0 keeps the metadata in `[tool.poetry]` rather
        // than `[project]`. poetry-core reads it from there, so `python -m
        // build` builds the distribution all the same — but only with
        // poetry-core as the backend: pip's setuptools fallback ignores it.
        let poetry_core = table
            .get("build-system")
            .and_then(|b| b.get("build-backend")?.as_str())
            .is_some_and(|backend| backend.starts_with("poetry.core"));
        // PyPI rejects any upload carrying this classifier: it is how a
        // project guards against being published by accident
        let private = table
            .get("project")
            .and_then(|project| project.get("classifiers")?.as_array())
            .is_some_and(|classifiers| {
                classifiers.iter().any(|c| {
                    c.as_str()
                        .is_some_and(|c| c.trim_start().starts_with("Private ::"))
                })
            });
        package_mode
            && !private
            && ((package && named(table.get("project"))) || (poetry_core && named(poetry)))
    });

    // setuptools takes the metadata from setup.cfg when there is no
    // `[project]` table, and Poetry never does
    let setup_cfg = if declares("project") || poetry.is_some() {
        HashMap::new()
    } else {
        setup_cfg(path)
    };

    let requires_python = pyproject
        .as_ref()
        .and_then(|table| table.get("project")?.get("requires-python")?.as_str())
        .map(str::to_string)
        .or_else(|| setup_cfg.get("options")?.get("python_requires")?.clone());

    let test_extra = test_set(
        pyproject
            .as_ref()
            .and_then(|table| table.get("project")?.get("optional-dependencies")),
    )
    .or_else(|| {
        let extras = setup_cfg.get("options.extras_require")?;
        first_test_set(|name| extras.contains_key(name))
    });
    let test_group = test_set(pyproject.as_ref().and_then(|table| table.get("dependency-groups")));
    let poetry_python = poetry
        .and_then(|poetry| poetry.get("dependencies")?.get("python")?.as_str())
        .map(str::to_string);
    let poetry_test_group = test_set(poetry.and_then(|poetry| poetry.get("group"))).or_else(|| {
        poetry
            .is_some_and(|poetry| poetry.get("dev-dependencies").is_some())
            .then(|| "dev".to_string())
    });
    let has_tests = has_tests(path, pyproject.as_ref());
    let version_from_git = version_from_git(path, pyproject.as_ref());
    let buildable =
        has_setup_py || unparsed_pyproject || declares("project") || declares("build-system");
    let application = declares("project") && !package && !has_setup_py;
    let installable = buildable && package_mode && !application;
    // uv needs a `[project]` to sync, or a workspace of them
    let uv_sources = poetry.is_none()
        && pyproject
            .as_ref()
            .and_then(|table| tool(table, "uv"))
            .is_some_and(|uv| {
                let has = |key: &str| uv.get(key).is_some();
                has("workspace") || declares("project") && (has("sources") || has("index"))
            });
    let installer = if !package_mode || poetry_test_group.is_some() || named(poetry) && !buildable {
        Some(Installer::Poetry)
    } else if uv_sources {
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
        poetry_python,
        pinned_minor: pinned_minor(path),
        test_extra,
        test_group,
        poetry_test_group,
        test_requirements: test_requirements_file(path),
        has_tests,
        version_from_git,
        has_rust_extension: build_requires(pyproject.as_ref(), &RUST_BUILDERS),
        has_extension: has_extension(path, pyproject.as_ref()),
        cibuildwheel_options: cibuildwheel_options(pyproject.as_ref()),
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
        assert_eq!(facts.test_extra.as_deref(), Some("tests"), "narrowest name wins");
        assert_eq!(facts.test_group, None);

        let facts = pyproject_facts("[dependency-groups]\ndev = [\"pytest\"]\n");
        assert_eq!(facts.test_group.as_deref(), Some("dev"));
        assert_eq!(facts.test_extra, None);

        // Extras nobody would run the tests with are left alone
        let facts = pyproject_facts(
            "[project]\nname = \"p\"\n[project.optional-dependencies]\ndocs = [\"sphinx\"]\n",
        );
        assert_eq!(facts.test_extra, None);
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
        (facts.requires_python, facts.test_extra)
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
            facts.poetry_test_group.as_deref(),
            Some("test"),
            "narrowest name wins"
        );
        assert_eq!(facts.test_group, None);

        // The pre-1.2 table is the `dev` group to Poetry
        let facts = pyproject_facts(
            "[tool.poetry]\nname = \"p\"\n[tool.poetry.dev-dependencies]\npytest = \"*\"\n",
        );
        assert_eq!(facts.poetry_test_group.as_deref(), Some("dev"));

        let facts = pyproject_facts(
            "[tool.poetry]\nname = \"p\"\n[tool.poetry.group.docs.dependencies]\nsphinx = \"*\"\n",
        );
        assert_eq!(facts.poetry_test_group, None);
    }

    fn test_requirements_with(files: &[&str]) -> Option<String> {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "requests\n").unwrap();
        for name in files {
            let file = dir.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "pytest-mock\n").unwrap();
        }
        gather(dir.path()).unwrap().test_requirements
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
