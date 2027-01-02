use regex::Regex;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

/// Package manager inferred from the lockfile present
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NodePackageManager {
    #[default]
    Npm,
    Yarn,
    Pnpm,
    Bun,
}

impl NodePackageManager {
    pub fn as_str(&self) -> &'static str {
        match self {
            NodePackageManager::Npm => "npm",
            NodePackageManager::Yarn => "yarn",
            NodePackageManager::Pnpm => "pnpm",
            NodePackageManager::Bun => "bun",
        }
    }
}

/// Facts about a Node.js project (package.json)
#[derive(Debug, Clone, Default)]
pub struct NodeFacts {
    pub package_manager: NodePackageManager,
    /// The project is on Yarn Modern (berry, v2+) rather than Yarn Classic.
    /// The two are different enough to need different commands: `--immutable`
    /// instead of `--frozen-lockfile`, and no `node_modules` at all under the
    /// default Plug'n'Play linker. Always false for the other managers.
    pub yarn_berry: bool,
    pub has_lockfile: bool,
    pub has_test_script: bool,
    pub has_lint_script: bool,
    /// The package.json script that type-checks the project, see
    /// [`typecheck_script`]
    pub typecheck_script: Option<&'static str>,
    pub has_tsconfig: bool,
    /// tsconfig.json lists no files, only `references` to the configurations
    /// that do, as in a new Vite or Vue project. `tsc` checks nothing then and
    /// succeeds, unless it is asked to build the references.
    pub tsconfig_only_references: bool,
    pub has_prettier_config: bool,
    /// `typescript` is a declared dependency, so the install step puts `tsc`
    /// in `node_modules/.bin` at the version the lockfile pins
    pub has_typescript_dep: bool,
    /// `vue-tsc` is a declared dependency: `tsc` for a project whose code
    /// imports `.vue` files, which `tsc` itself can't resolve
    pub has_vue_tsc_dep: bool,
    /// `prettier` is a declared dependency, as above
    pub has_prettier_dep: bool,
    /// What the project's own script passes to prettier, see
    /// [`prettier_args`]
    pub prettier_args: Option<String>,
    /// `engines.node` from package.json, verbatim: the Node versions the
    /// project declares it runs on. pnpm and Yarn Classic refuse to install a
    /// project whose own `engines` excludes the running Node.
    pub engines_node: Option<String>,
    /// The Node major `.nvmrc` or `.node-version` pins (`24` for `v24.1.0`):
    /// the one the project is developed on, as nvm, fnm and the like read it.
    /// Unlike `engines.node` it is a preference, not a bound.
    pub pinned_major: Option<u64>,
    /// The pnpm major to install the project with, when its lockfile needs
    /// one older than the newest and package.json doesn't name a version
    pub pnpm_major: Option<u32>,
    /// The install step may compile a native addon, see [`uses_node_gyp`]
    pub uses_node_gyp: bool,
    /// The test script runs a browser through Playwright, which only starts
    /// the builds it downloads itself
    pub tests_use_playwright: bool,
    /// The test script runs the Chrome it finds on the machine, or the one a
    /// variable names: karma, Puppeteer and Web Test Runner do
    pub tests_use_chrome: bool,
}

pub(super) fn gather(path: &Path) -> Option<NodeFacts> {
    let contents = fs::read_to_string(path.join("package.json")).ok()?;
    let manifest: Value = serde_json::from_str(&contents).ok()?;

    let text = |key: &str| manifest.pointer(key).and_then(Value::as_str);
    // `npm init` seeds a test script that just errors out; treat it as absent
    let has_test_script = text("/scripts/test").is_some_and(|s| !s.contains("no test specified"));

    let (package_manager, has_lockfile) = package_manager(path);
    let is_yarn = package_manager == NodePackageManager::Yarn;
    let test_words = test_words(&manifest);
    // A test runner shows up in the script. A library doesn't: what imports
    // it is a test, or the configuration of vitest.
    let depends_on = |names: &[&str]| names.iter().any(|name| has_dependency(&manifest, name));
    let runs = |commands: &[&str]| commands.iter().any(|command| test_words.contains(command));
    let web_test_runner = runs(&["web-test-runner", "wtr"]);
    let wtr_on_playwright = web_test_runner && depends_on(&["@web/test-runner-playwright"]);

    Some(NodeFacts {
        package_manager,
        yarn_berry: is_yarn && is_yarn_berry(path, &manifest),
        has_lockfile,
        has_test_script,
        has_lint_script: text("/scripts/lint").is_some(),
        typecheck_script: typecheck_script(&manifest),
        has_tsconfig: path.join("tsconfig.json").is_file(),
        tsconfig_only_references: tsconfig_only_references(path),
        has_prettier_config: has_prettier_config(path, &manifest),
        has_typescript_dep: has_dependency(&manifest, "typescript"),
        has_vue_tsc_dep: has_dependency(&manifest, "vue-tsc"),
        has_prettier_dep: has_dependency(&manifest, "prettier"),
        prettier_args: prettier_args(&manifest),
        engines_node: text("/engines/node").map(str::to_string),
        pinned_major: pinned_major(path),
        pnpm_major: (package_manager == NodePackageManager::Pnpm)
            .then(|| pnpm_major(path, &manifest))
            .flatten(),
        uses_node_gyp: uses_node_gyp(path, &manifest),
        tests_use_playwright: depends_on(&[
            "playwright",
            "playwright-chromium",
            "@vitest/browser-playwright",
        ]) || (depends_on(&["@playwright/test"]) && runs(&["playwright"]))
            || wtr_on_playwright,
        tests_use_chrome: depends_on(&["puppeteer"])
            || (depends_on(&["karma"]) && runs(&["karma"]))
            || (depends_on(&["@web/test-runner"]) && web_test_runner && !wtr_on_playwright),
    })
}

/// The words of the commands `npm test` runs, those of the other package.json
/// scripts it calls included.
///
/// A script is called by its name in any of a dozen ways (`npm run lint`,
/// `yarn lint`, `run-s lint unit`) or by a pattern (`test:*`, `"/^test:.*/"`),
/// so every word that is a name counts as a call, and one that ends like a
/// prefix calls all scripts that start with it.
fn test_words(manifest: &Value) -> Vec<&str> {
    let mut uncalled: Vec<(&str, &str)> = manifest
        .get("scripts")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, command)| Some((name.as_str(), command.as_str()?)))
        .collect();
    let mut words = vec!["test"];
    let mut next = 0;
    while let Some(&word) = words.get(next) {
        next += 1;
        let is_prefix = word.ends_with([':', '-']);
        uncalled.retain(|(name, command)| {
            let called = [Some(*name), name.strip_prefix("pre")]
                .into_iter()
                .flatten()
                .any(|name| name == word || (is_prefix && name.starts_with(word)));
            if called {
                words_of(command).for_each(|word| words.push(word));
            }
            !called
        });
    }
    words
}

/// The names in a shell command, without the `npm:` that `concurrently` wants
/// in front of a script's
fn words_of(command: &str) -> impl Iterator<Item = &str> {
    command
        .split(|c: char| !c.is_ascii_alphanumeric() && !"-_:.".contains(c))
        .map(|word| word.trim_end_matches('.'))
        .map(|word| {
            ["npm:", "pnpm:", "yarn:", "bun:"]
                .iter()
                .find_map(|manager| word.strip_prefix(manager))
                .unwrap_or(word)
        })
}

/// The package.json script that type-checks the project, by the names projects
/// use for it. Svelte's templates call theirs `check`, which elsewhere may be
/// anything.
fn typecheck_script(manifest: &Value) -> Option<&'static str> {
    let script = |name: &str| manifest.get("scripts")?.get(name)?.as_str();
    ["typecheck", "type-check", "check-types", "types:check", "check:types"]
        .into_iter()
        .find(|name| script(name).is_some())
        .or_else(|| script("check")?.contains("svelte-check").then_some("check"))
}

/// The files and options package.json's formatting script gives prettier
/// (`'src/**/*.ts' --ignore-path .gitignore`), without the options that say
/// whether to check the files or rewrite them. A script that checks is
/// preferred to one that rewrites.
///
/// The arguments stay as they are written, quotes included, since the shell
/// expands an unquoted pattern and prettier a quoted one. A command that needs
/// more of the shell than that (a variable, a pipe) is ignored.
fn prettier_args(manifest: &Value) -> Option<String> {
    const ARG: &str = r#"(?:[^[:space:]"'$`\\;|&<>()#]|"[^"$`\\<]*"|'[^'$<]*')+"#;
    static ARGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(ARG).unwrap());
    static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
        let space = "[[:space:]]";
        Regex::new(&format!("^{space}*(?:npx +)?prettier((?:{space}+{ARG})+){space}*$")).unwrap()
    });
    const CHECK: [&str; 4] = ["--check", "-c", "--list-different", "-l"];
    const WRITE: [&str; 2] = ["--write", "-w"];
    // Options followed by a value, which is not a file to format
    const VALUED: [&str; 9] = [
        "--cache-location",
        "--cache-strategy",
        "--config",
        "--ignore-path",
        "--log-level",
        "--loglevel",
        "--parser",
        "--plugin",
        "--print-width",
    ];
    // A command without files gets them from whoever runs the script
    let names_files = |args: &Vec<&str>| {
        args.iter().enumerate().any(|(i, arg)| {
            !arg.starts_with('-') && (i == 0 || !VALUED.contains(&args[i - 1]))
        })
    };

    let scripts = manifest.get("scripts")?.as_object()?;
    let commands: Vec<Vec<&str>> = scripts
        .iter()
        // Others run prettier on a few files they have just generated
        .filter(|(name, _)| {
            ["check", "fmt", "format", "lint", "prett"].iter().any(|word| name.contains(word))
        })
        .filter_map(|(_, script)| script.as_str())
        .flat_map(|script| script.split("&&"))
        .filter_map(|command| COMMAND.captures(command)?.get(1))
        .map(|args| ARGS.find_iter(args.as_str()).map(|arg| arg.as_str()).collect())
        .filter(names_files)
        .collect();
    let checks = |args: &&Vec<&str>| {
        args.iter().any(|arg| CHECK.contains(arg)) && !args.iter().any(|arg| WRITE.contains(arg))
    };
    let mut args = commands.iter().find(checks).or(commands.first())?.clone();
    args.retain(|arg| !CHECK.contains(arg) && !WRITE.contains(arg));
    Some(args.join(" "))
}

/// See [`NodeFacts::tsconfig_only_references`]
fn tsconfig_only_references(path: &Path) -> bool {
    // JSON with comments and trailing commas, which JSON5 has too
    let tsconfig: Value = fs::read_to_string(path.join("tsconfig.json"))
        .ok()
        .and_then(|contents| json5::from_str(&contents).ok())
        .unwrap_or_default();
    let list = |key: &str| tsconfig.get(key).and_then(Value::as_array);
    list("files").is_some_and(|files| files.is_empty())
        && list("references").is_some_and(|references| !references.is_empty())
        && list("include").is_none()
}

/// The Node major the project at `path` pins, see [`NodeFacts::pinned_major`].
/// A file that names no fixed release (`lts/*`, `node`, `system`) is ignored.
fn pinned_major(path: &Path) -> Option<u64> {
    [".nvmrc", ".node-version"].iter().find_map(|file| {
        let version = super::pinned_version(&path.join(file))?.to_ascii_lowercase();
        // The codenames of the LTS lines there is a package for, as far as
        // they differ from what a project without a pin gets
        if version == "lts/krypton" {
            return Some(24);
        }
        let version = version.strip_prefix('v').unwrap_or(&version);
        super::release_numbers(version)?.first().copied()
    })
}

/// Whether `package.json` declares `name` as a dependency of any kind.
///
/// A tool rule can only run a tool the install step actually installs. When
/// the package isn't declared, `npx`/`bunx` would fall back to downloading
/// whatever the registry has under that name — so the rules that run a tool
/// rather than a package.json script gate on this.
fn has_dependency(manifest: &Value, name: &str) -> bool {
    [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ]
    .iter()
    .any(|section| manifest.get(section).is_some_and(|deps| deps.get(name).is_some()))
}

/// Packages an addon depends on to be compiled, or to look for a prebuilt
/// binary first and be compiled when there is none for the platform
const ADDON_BUILDERS: [&str; 5] =
    ["nan", "node-addon-api", "node-gyp", "node-gyp-build", "prebuild-install"];

/// Whether installing the project at `path` may run node-gyp, which is written
/// in Python: the project is an addon itself (npm compiles a `binding.gyp` at
/// the root), or one of [`ADDON_BUILDERS`] is among its dependencies. Those of
/// its dependencies are in the lockfile only. Every format has a package's
/// name between characters that can't be part of one.
fn uses_node_gyp(path: &Path, manifest: &Value) -> bool {
    path.join("binding.gyp").is_file()
        || ADDON_BUILDERS.iter().any(|name| has_dependency(manifest, name))
        || LOCKFILES.iter().any(|(file, _)| {
            // bun.lockb is binary, with the names in it as text
            let lock = fs::read(path.join(file)).unwrap_or_default();
            String::from_utf8_lossy(&lock)
                .split(|c: char| !c.is_ascii_alphanumeric() && !"-_.".contains(c))
                .any(|word| ADDON_BUILDERS.contains(&word))
        })
}

/// Lockfile names and the package manager each belongs to, in the order they
/// are looked for
const LOCKFILES: [(&str, NodePackageManager); 6] = [
    ("bun.lockb", NodePackageManager::Bun),
    ("bun.lock", NodePackageManager::Bun),
    ("pnpm-lock.yaml", NodePackageManager::Pnpm),
    ("yarn.lock", NodePackageManager::Yarn),
    ("npm-shrinkwrap.json", NodePackageManager::Npm),
    ("package-lock.json", NodePackageManager::Npm),
];

/// The package manager to drive, and whether a lockfile was found.
///
/// The second half is not cosmetic: it is what decides between a lockfile
/// install (`npm ci`) and a resolving one (`npm install`). Missing a lockfile
/// that is there means CI resolves the dependency ranges in `package.json`
/// afresh against the registry instead of installing the tree the project
/// committed — and runs the install scripts of whatever that resolution
/// picked.
///
/// npm has *two* lockfile names, not one. `npm-shrinkwrap.json` is the same
/// format as `package-lock.json`, is equally honoured by `npm ci`, and takes
/// precedence over it when both exist; it is what a project publishing to the
/// registry commits, since npm strips `package-lock.json` from published
/// tarballs but ships a shrinkwrap.
fn package_manager(path: &Path) -> (NodePackageManager, bool) {
    for (file, pm) in LOCKFILES {
        if path.join(file).is_file() {
            return (pm, true);
        }
    }
    (NodePackageManager::Npm, false)
}

/// Whether a yarn project is on Yarn Modern (v2+, "berry").
///
/// Three independent signals, any of which settles it:
///
/// - `packageManager: "yarn@4.x"` in package.json, which is what
///   `yarn set version` writes and corepack reads to pick the binary;
/// - a `.yarnrc.yml`, which only Modern reads (Classic uses `.yarnrc`);
/// - a lockfile with Modern's `__metadata:` block. Classic's starts with
///   `# yarn lockfile v1` instead.
///
/// A project with none of them is Classic, which is also the safe guess: its
/// commands are what cibox emitted before this was detected at all.
fn is_yarn_berry(path: &Path, manifest: &Value) -> bool {
    if let Some(spec) = manifest.get("packageManager").and_then(|v| v.as_str()) {
        if let Some(version) = spec.strip_prefix("yarn@") {
            // "4.6.0", but also "4.6.0+sha224.abc" and ">=2.0.0"
            let major: String = version
                .trim_start_matches(['>', '=', '^', '~', 'v'])
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(major) = major.parse::<u32>() {
                return major >= 2;
            }
        }
    }

    if path.join(".yarnrc.yml").is_file() {
        return true;
    }

    fs::read_to_string(path.join("yarn.lock"))
        .is_ok_and(|lock| lock.lines().any(|line| line.trim_end() == "__metadata:"))
}

/// The pnpm major that reads the project's `pnpm-lock.yaml`, for a lockfile
/// the newest pnpm doesn't.
///
/// Corepack runs the version package.json names, and the newest pnpm for a
/// project that names none. pnpm 9 dropped the 5.x lockfiles of pnpm 7 and
/// older, and pnpm 10 the 6.x ones of pnpm 8, so there a frozen install fails.
/// Format 9.0 is what every pnpm since 9 writes: it doesn't tell them apart,
/// and the newest reads it.
fn pnpm_major(path: &Path, manifest: &Value) -> Option<u32> {
    let names_a_version = manifest.get("packageManager").is_some()
        || manifest.pointer("/devEngines/packageManager").is_some();
    if names_a_version {
        return None;
    }
    let lock = fs::read_to_string(path.join("pnpm-lock.yaml")).ok()?;
    // `lockfileVersion: 5.4`, or quoted (`'6.0'`) since pnpm 8
    let version = lock
        .lines()
        .find_map(|line| line.strip_prefix("lockfileVersion:"))?
        .trim()
        .trim_start_matches(['\'', '"']);
    match version.split('.').next()? {
        "5" => Some(7),
        "6" => Some(8),
        _ => None,
    }
}

/// Every config file name Prettier itself resolves (prettier.io/docs/configuration).
///
/// The TypeScript names (`.ts`, `.mts`, `.cts`) have been accepted since
/// Prettier 3.5, and the Node the jobs run on strips types natively, so they
/// load in CI as they do locally.
fn has_prettier_config(path: &Path, manifest: &Value) -> bool {
    if manifest.get("prettier").is_some() {
        return true;
    }
    [
        ".prettierrc",
        ".prettierrc.json",
        ".prettierrc.yml",
        ".prettierrc.yaml",
        ".prettierrc.json5",
        ".prettierrc.js",
        ".prettierrc.cjs",
        ".prettierrc.mjs",
        ".prettierrc.ts",
        ".prettierrc.cts",
        ".prettierrc.mts",
        ".prettierrc.toml",
        "prettier.config.js",
        "prettier.config.cjs",
        "prettier.config.mjs",
        "prettier.config.ts",
        "prettier.config.cts",
        "prettier.config.mts",
    ]
    .iter()
    .any(|f| path.join(f).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_no_package_json() {
        let dir = tempdir().unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_invalid_package_json_is_absent() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{ not json").unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_scripts_detected() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"scripts": {"test": "vitest", "lint": "eslint ."}}"#,
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(facts.has_test_script);
        assert!(facts.has_lint_script);
        assert!(!facts.has_tsconfig);
        assert!(!facts.has_prettier_config);
    }

    #[test]
    fn test_typecheck_script_is_found_by_its_usual_names() {
        let script = |scripts: &str| {
            typecheck_script(&serde_json::from_str(&format!(r#"{{"scripts": {scripts}}}"#)).unwrap())
        };
        assert_eq!(script(r#"{"type-check": "vue-tsc --build"}"#), Some("type-check"));
        assert_eq!(script(r#"{"check": "svelte-kit sync && svelte-check"}"#), Some("check"));
        assert_eq!(script(r#"{"check": "biome check"}"#), None);
        assert_eq!(script(r#"{"typecheck:docs": "tsc -p docs"}"#), None);
    }

    #[test]
    fn test_tsconfig_that_only_references_others() {
        let only_references = |tsconfig: &str| {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("tsconfig.json"), tsconfig).unwrap();
            tsconfig_only_references(dir.path())
        };
        // With the comments and trailing commas tsc accepts
        assert!(only_references(
            "{\n  // the app\n  \"files\": [],\n  \"references\": [{ \"path\": \"./tsconfig.app.json\" },],\n}"
        ));
        // Without `files`, tsc takes everything below the directory
        assert!(!only_references(r#"{"references": [{"path": "./tsconfig.node.json"}]}"#));
        assert!(!only_references(r#"{"files": [], "include": ["src"], "references": [{"path": "a"}]}"#));
        assert!(!only_references(r#"{"files": []}"#));
        assert!(!only_references("not json"));
    }

    #[test]
    fn test_placeholder_test_script_counts_as_absent() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"scripts": {"test": "echo \"Error: no test specified\" && exit 1"}}"#,
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(!facts.has_test_script);
    }

    #[test]
    fn test_addons_are_found_in_the_project_and_its_lockfile() {
        let uses_node_gyp = |manifest: &str, file: &str, contents: &str| {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("package.json"), manifest).unwrap();
            fs::write(dir.path().join(file), contents).unwrap();
            gather(dir.path()).unwrap().uses_node_gyp
        };
        assert!(uses_node_gyp("{}", "binding.gyp", "{}"));
        assert!(uses_node_gyp(r#"{"dependencies": {"node-addon-api": "^8"}}"#, "a.js", ""));
        // A dependency's own dependency, as each lockfile writes it
        for (file, entry) in [
            ("package-lock.json", r#""node_modules/node-gyp-build": {"#),
            ("pnpm-lock.yaml", "  node-gyp-build@4.8.4:\n"),
            ("yarn.lock", "node-gyp-build@^4.8.2:\n"),
            ("yarn.lock", "\"node-gyp-build@npm:^4.8.2\":\n"),
            ("bun.lock", r#""node-gyp-build": ["node-gyp-build@4.8.4""#),
        ] {
            assert!(uses_node_gyp("{}", file, entry), "{file}: {entry}");
        }
        // Only the whole name counts
        assert!(!uses_node_gyp("{}", "yarn.lock", "nanoid@^5:\nnode-gyp-build-optional@^5:\n"));
    }

    #[test]
    fn test_browsers_the_test_script_runs() {
        // Whether the tests use Playwright, and whether they use Chrome
        let browsers = |dependency: &str, scripts: &str| {
            let dir = tempdir().unwrap();
            let manifest = format!(
                r#"{{"devDependencies": {{"{dependency}": "*"}}, "scripts": {{{scripts}}}}}"#
            );
            fs::write(dir.path().join("package.json"), manifest).unwrap();
            let facts = gather(dir.path()).unwrap();
            (facts.tests_use_playwright, facts.tests_use_chrome)
        };

        // The script of a project that uses a library doesn't mention it
        for library in ["playwright", "playwright-chromium", "@vitest/browser-playwright"] {
            assert_eq!(browsers(library, r#""test": "vitest""#), (true, false), "{library}");
        }
        assert_eq!(browsers("puppeteer", r#""test": "jest""#), (false, true));
        assert_eq!(browsers("jsdom", r#""test": "jest""#), (false, false));

        // A test runner counts when `npm test` gets to it
        let wtr = r#""test": "wtr --coverage""#;
        assert_eq!(browsers("@web/test-runner", wtr), (false, true));
        assert_eq!(browsers("@web/test-runner-playwright", wtr), (true, false));
        for (scripts, called) in [
            (r#""test": "karma start""#, true),
            (r#""test": "./node_modules/.bin/karma start""#, true),
            (r#""test": "npm run lint && npm run unit", "unit": "karma start""#, true),
            (r#""test": "yarn a", "a": "yarn b", "b": "yarn a; karma start""#, true),
            (r#""test": "mocha", "pretest": "karma start""#, true),
            (r#""test": "run-s test:*", "test:web": "karma start""#, true),
            (r#""test": "pnpm run \"/^test:.*/\"", "test:web": "karma start""#, true),
            (r#""test": "concurrently 'npm:test-*'", "test-web": "karma start""#, true),
            (r#""test": "mocha", "test:web": "karma start""#, false),
            (r#""test": "mocha -- - .", "web": "karma start""#, false),
            (r#""test": "node karma-like.js""#, false),
        ] {
            assert_eq!(browsers("karma", scripts), (false, called), "{scripts}");
            let scripts = scripts.replace("karma start", "playwright test");
            if !scripts.contains("karma") {
                assert_eq!(browsers("@playwright/test", &scripts), (called, false), "{scripts}");
            }
        }
    }

    #[test]
    fn test_package_manager_from_lockfile() {
        let cases = [
            ("package-lock.json", NodePackageManager::Npm),
            // npm's other lockfile name, honoured by `npm ci` just the same
            ("npm-shrinkwrap.json", NodePackageManager::Npm),
            ("yarn.lock", NodePackageManager::Yarn),
            ("pnpm-lock.yaml", NodePackageManager::Pnpm),
            ("bun.lockb", NodePackageManager::Bun),
            ("bun.lock", NodePackageManager::Bun),
        ];
        for (lockfile, expected) in cases {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("package.json"), "{}").unwrap();
            fs::write(dir.path().join(lockfile), "").unwrap();
            let facts = gather(dir.path()).unwrap();
            assert_eq!(facts.package_manager, expected, "lockfile {lockfile}");
            assert!(facts.has_lockfile);
        }
    }

    #[test]
    fn test_no_lockfile_defaults_to_npm() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.package_manager, NodePackageManager::Npm);
        assert!(!facts.has_lockfile);
    }

    #[test]
    fn test_bun_wins_over_pnpm() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(dir.path().join("pnpm-lock.yaml"), "").unwrap();
        fs::write(dir.path().join("bun.lockb"), "").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.package_manager, NodePackageManager::Bun);
    }

    /// Yarn Classic: nothing marks the project as Modern
    #[test]
    fn test_yarn_classic_is_not_berry() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(
            dir.path().join("yarn.lock"),
            "# THIS IS AN AUTOGENERATED FILE\n# yarn lockfile v1\n\n\nacorn@^8.0.0:\n",
        )
        .unwrap();
        fs::write(dir.path().join(".yarnrc"), "registry \"https://x/\"\n").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.package_manager, NodePackageManager::Yarn);
        assert!(!facts.yarn_berry);
    }

    #[test]
    fn test_yarn_berry_from_package_manager_field() {
        for (spec, berry) in [
            (r#""yarn@4.6.0""#, true),
            (r#""yarn@4.6.0+sha224.abc123""#, true),
            (r#""yarn@2.0.0-rc.1""#, true),
            (r#""yarn@1.22.22""#, false),
            // Another manager's spec says nothing about yarn's major
            (r#""pnpm@9.0.0""#, false),
            (r#""garbage""#, false),
        ] {
            let dir = tempdir().unwrap();
            fs::write(
                dir.path().join("package.json"),
                format!(r#"{{"packageManager": {spec}}}"#),
            )
            .unwrap();
            fs::write(dir.path().join("yarn.lock"), "# yarn lockfile v1\n").unwrap();
            let facts = gather(dir.path()).unwrap();
            assert_eq!(facts.yarn_berry, berry, "packageManager: {spec}");
        }
    }

    #[test]
    fn test_yarn_berry_from_yarnrc_yml() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(dir.path().join("yarn.lock"), "").unwrap();
        // Only Modern reads this file; Classic uses .yarnrc
        fs::write(dir.path().join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
        assert!(gather(dir.path()).unwrap().yarn_berry);
    }

    #[test]
    fn test_yarn_berry_from_lockfile_metadata() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(
            dir.path().join("yarn.lock"),
            "# This file is generated by running \"yarn install\".\n\n__metadata:\n  version: 8\n",
        )
        .unwrap();
        assert!(gather(dir.path()).unwrap().yarn_berry);
    }

    /// The flag is about yarn, so it stays off for every other manager even
    /// when a stray berry marker is lying around
    #[test]
    fn test_berry_flag_is_yarn_only() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"packageManager": "yarn@4.6.0"}"#,
        )
        .unwrap();
        fs::write(dir.path().join(".yarnrc.yml"), "nodeLinker: pnp\n").unwrap();
        fs::write(dir.path().join("pnpm-lock.yaml"), "").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.package_manager, NodePackageManager::Pnpm);
        assert!(!facts.yarn_berry);
    }

    #[test]
    fn test_pnpm_major_from_lockfile_version() {
        let major = |manifest: &str, lock: &str| {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("package.json"), manifest).unwrap();
            fs::write(dir.path().join("pnpm-lock.yaml"), lock).unwrap();
            gather(dir.path()).unwrap().pnpm_major
        };
        for (lock, expected) in [
            ("lockfileVersion: 5.4\n\nspecifiers:\n", Some(7)),
            ("lockfileVersion: 5.4-inlineSpecifiers\n", Some(7)),
            ("lockfileVersion: '6.0'\n\nsettings:\n", Some(8)),
            ("lockfileVersion: \"6.1\"\r\n", Some(8)),
            // Written by 9 and everything after it
            ("lockfileVersion: '9.0'\n", None),
            ("", None),
        ] {
            assert_eq!(major("{}", lock), expected, "{lock:?}");
        }

        // A version the project names is the one corepack runs
        for manifest in [
            r#"{"packageManager": "pnpm@8.15.9"}"#,
            r#"{"devEngines": {"packageManager": {"name": "pnpm", "version": "8.15.9"}}}"#,
        ] {
            assert_eq!(major(manifest, "lockfileVersion: '6.0'\n"), None, "{manifest}");
        }
    }

    #[test]
    fn test_tsconfig_detected() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
        assert!(gather(dir.path()).unwrap().has_tsconfig);
    }

    fn prettier_args_of(scripts: Value) -> Option<String> {
        prettier_args(&serde_json::json!({ "scripts": scripts }))
    }

    #[test]
    fn test_prettier_args_come_from_the_formatting_script() {
        for (script, expected) in [
            ("prettier --check .", "."),
            ("prettier --write 'src/**/*.ts' 'test/**/*.ts'", "'src/**/*.ts' 'test/**/*.ts'"),
            ("prettier -l packages/**/*.ts", "packages/**/*.ts"),
            ("npx prettier \"{src,test}/**/*.@(js|ts)\" -w", "\"{src,test}/**/*.@(js|ts)\""),
            ("eslint . && prettier --check --ignore-path .gitignore '*.md'", "--ignore-path .gitignore '*.md'"),
            ("prettier docs --write && git status", "docs"),
        ] {
            let args = prettier_args_of(serde_json::json!({ "format": script }));
            assert_eq!(args.as_deref(), Some(expected), "{script}");
        }
    }

    #[test]
    fn test_prettier_args_prefer_the_script_that_checks() {
        let args = prettier_args_of(serde_json::json!({
            "format": "prettier --write .",
            "format:all": "prettier --write --list-different . website",
            "lint:format": "prettier --check src",
        }));
        assert_eq!(args.as_deref(), Some("src"));
    }

    #[test]
    fn test_prettier_args_of_other_commands_are_ignored() {
        for (name, script) in [
            // Formats what it generated
            ("postbuild", "prettier --write dist"),
            // Another program, or a script of this name
            ("format", "turbo run format"),
            ("format", "pnpm prettier --write"),
            // Names no files
            ("format", "prettier --write"),
            ("format", "prettier --config .prettierrc --write"),
            // Needs the shell, or would be read as an expression by a platform
            ("format", "prettier --write $(git ls-files)"),
            ("format", "prettier --write \"${{ github.token }}\""),
            ("format", "prettier --check src | tee log"),
            ("format", "prettier --check src; rm log"),
            ("format", "prettier --check '<< pipeline.id >>'"),
        ] {
            let args = prettier_args_of(serde_json::json!({ name: script }));
            assert_eq!(args, None, "{script}");
        }
    }

    #[test]
    fn test_prettier_config_detected() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(dir.path().join(".prettierrc"), "{}").unwrap();
        assert!(gather(dir.path()).unwrap().has_prettier_config);

        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"prettier": {"semi": false}}"#,
        )
        .unwrap();
        assert!(gather(dir.path()).unwrap().has_prettier_config);
    }

    /// Prettier 3.5+ reads TypeScript config files; a project configured
    /// that way must still get its node-fmt job
    #[test]
    fn test_typescript_prettier_config_detected() {
        for name in [
            "prettier.config.ts",
            "prettier.config.mts",
            "prettier.config.cts",
            ".prettierrc.ts",
            ".prettierrc.mts",
            ".prettierrc.cts",
        ] {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("package.json"), "{}").unwrap();
            fs::write(dir.path().join(name), "export default {};\n").unwrap();
            assert!(gather(dir.path()).unwrap().has_prettier_config, "{name}");
        }
    }

    #[test]
    fn test_tool_dependencies_detected_in_any_section() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(!facts.has_typescript_dep);
        assert!(!facts.has_prettier_dep);

        for section in [
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
        ] {
            let dir = tempdir().unwrap();
            fs::write(
                dir.path().join("package.json"),
                format!(r#"{{"{section}": {{"typescript": "^5", "prettier": "^3"}}}}"#),
            )
            .unwrap();
            let facts = gather(dir.path()).unwrap();
            assert!(facts.has_typescript_dep, "{section}");
            assert!(facts.has_prettier_dep, "{section}");
        }
    }

    #[test]
    fn test_config_presence_is_not_a_dependency() {
        // A tsconfig.json or .prettierrc is committed by plenty of projects
        // that never install the tool itself
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
        fs::write(dir.path().join(".prettierrc"), "{}").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(facts.has_tsconfig);
        assert!(facts.has_prettier_config);
        assert!(!facts.has_typescript_dep);
        assert!(!facts.has_prettier_dep);
    }

    #[test]
    fn test_engines_node_read_verbatim() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"engines": {"node": ">=18 <21", "npm": ">=9"}}"#,
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.engines_node.as_deref(), Some(">=18 <21"));

        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"engines": {"npm": ">=9"}}"#,
        )
        .unwrap();
        assert_eq!(gather(dir.path()).unwrap().engines_node, None);
    }

    #[test]
    fn test_pinned_major() {
        let pinned = |files: &[(&str, &str)]| {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("package.json"), "{}").unwrap();
            for (name, contents) in files {
                fs::write(dir.path().join(name), contents).unwrap();
            }
            gather(dir.path()).unwrap().pinned_major
        };
        for (contents, major) in [
            ("24", Some(24)),
            ("v24.1.0\n", Some(24)),
            ("24.1\r\n", Some(24)),
            ("# what production runs\n\n26 # current\n", Some(26)),
            ("lts/krypton\n", Some(24)),
            ("lts/Krypton\n", Some(24)),
            ("lts/*\n", None),
            ("node\n", None),
            ("24.x\n", None),
            ("24.1.0.2\n", None),
            ("v\n", None),
            ("", None),
        ] {
            assert_eq!(pinned(&[(".nvmrc", contents)]), major, "{contents:?}");
            assert_eq!(pinned(&[(".node-version", contents)]), major, "{contents:?}");
        }
        assert_eq!(pinned(&[]), None);
        // .nvmrc comes first, unless it names no release
        assert_eq!(pinned(&[(".nvmrc", "24"), (".node-version", "26")]), Some(24));
        assert_eq!(pinned(&[(".nvmrc", "lts/*"), (".node-version", "26")]), Some(26));
    }
}
