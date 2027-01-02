use super::{nearest_package, submodules_to_skip, with_versions, Rule};
use crate::config::Platform;
use crate::detection::{NodeFacts, NodePackageManager, ProjectFacts};
use crate::ir::{Job, Shell, Stage, Step};
use nodejs_semver::Range;

/// The Node.js lines to choose from and their nixpkgs attributes, oldest
/// first: the long-term-support majors nixpkgs carries
const PACKAGES: [(u64, &str); 3] = [(22, "nodejs_22"), (24, "nodejs_24"), (26, "nodejs_26")];
/// The major used whenever the project doesn't rule it out
const DEFAULT_MAJOR: u64 = 22;
const BUN_PACKAGE: &str = "bun";

/// Where corepack puts the yarn and pnpm it manages. The Node.js of a dev
/// shell lives in the read-only nix store, so `corepack enable` can't write
/// its shims next to `node` the way it does in a node image.
const COREPACK_DIR: &str = "$HOME/.cibox-corepack";

/// Facts to build jobs from; force-enabled rules fall back to npm without a
/// lockfile
fn node(facts: &ProjectFacts) -> NodeFacts {
    facts.node.clone().unwrap_or_default()
}

/// The nixpkgs attribute of the runtime the node jobs use when no versions
/// are configured
pub(crate) fn default_package(facts: &ProjectFacts) -> &'static str {
    package(&node(facts))
}

/// The dev shell of a node job running on `package`. A yarn or pnpm project
/// also gets the directory [`enable_corepack`] fills on its PATH, and one that
/// may compile an addon the Python node-gyp runs on.
fn shell(n: &NodeFacts, package: &str) -> Shell {
    let mut shell = Shell::new(&[package]);
    if n.uses_node_gyp {
        shell.packages.push("python3".to_string());
    }
    match n.package_manager {
        NodePackageManager::Yarn | NodePackageManager::Pnpm => {
            shell.with_hook(format!("export PATH=\"{COREPACK_DIR}/bin:$PATH\""))
        }
        // Node links libstdc++ itself, so the addons it loads find it there.
        // bun has it built in, where they can't.
        NodePackageManager::Bun => shell.with_prebuilt_libs(),
        NodePackageManager::Npm => shell,
    }
}

/// The nixpkgs attribute of the runtime for a project's jobs.
///
/// pnpm and Yarn Classic refuse to install a project whose own
/// `engines.node` excludes the running Node (npm only warns, unless
/// `engine-strict` is set), so a fixed default fails every job's install step
/// for a project that needs a newer line (`"engines": {"node": ">=24"}`) or
/// names one exactly (`26.x`).
///
/// The major aimed for is the one `.nvmrc` or `.node-version` pins, else the
/// default. It stands whenever the project allows it; otherwise
/// [`nearest_package`] picks among the majors it does allow. A pin outside
/// the listed majors gets the nearest one listed.
fn package(n: &NodeFacts) -> &'static str {
    if n.package_manager == NodePackageManager::Bun {
        return BUN_PACKAGE;
    }
    let range = n.engines_node.as_deref();
    let target = n.pinned_major.unwrap_or(DEFAULT_MAJOR);
    nearest_package(&PACKAGES, target, |major| {
        range.is_none_or(|range| allows(range, major) == Some(true))
    })
}

/// Whether the node-semver range `range` admits some release of Node
/// `major`, or `None` when it can't be read. `nodejs_N` follows the major's
/// releases, so it stands for the whole `N.x` line.
fn allows(range: &str, major: u64) -> Option<bool> {
    let range = Range::parse(range).ok()?;
    let line = Range::parse(format!("{major}.x")).ok()?;
    Some(range.intersect(&line).is_some())
}

/// Put the project's yarn or pnpm on the PATH through corepack.
///
/// Node stopped distributing corepack with 25, so `nodejs_26` doesn't have
/// it. It is installed only where it's missing, so the lines up to 24 keep
/// the corepack they come with — a `versions` matrix can span both. Both
/// the install and the shims go to [`COREPACK_DIR`], which the job's shell
/// has on its PATH. The shims then run on the job's own node, which is the
/// one the package manager checks `engines.node` against.
///
/// What the shims run is the version package.json names, or else corepack's
/// global default: the newest, unless the lockfile needs an older pnpm.
fn enable_corepack(n: &NodeFacts) -> Step {
    let default = match n.pnpm_major {
        Some(major) => format!(" && corepack install --global pnpm@{major}"),
        None => String::new(),
    };
    Step::run(
        "Enable corepack",
        format!(
            "mkdir -p \"{COREPACK_DIR}/bin\" && \
             {{ command -v corepack >/dev/null || npm install --global --prefix \"{COREPACK_DIR}\" corepack; }} && \
             corepack enable --install-directory \"{COREPACK_DIR}/bin\"{default}"
        ),
    )
}

fn install_steps(n: &NodeFacts) -> Vec<Step> {
    match n.package_manager {
        NodePackageManager::Npm => vec![Step::run(
            "Install dependencies",
            if n.has_lockfile {
                "npm ci"
            } else {
                "npm install"
            },
        )],
        NodePackageManager::Yarn => vec![
            enable_corepack(n),
            Step::run(
                "Install dependencies",
                if n.yarn_berry {
                    // Modern renamed the flag and errors out on the old one
                    "yarn install --immutable"
                } else {
                    "yarn install --frozen-lockfile"
                },
            ),
        ],
        NodePackageManager::Pnpm => vec![
            enable_corepack(n),
            Step::run(
                "Install dependencies",
                format!("pnpm install --frozen-lockfile --store-dir {CACHE_DIR}"),
            ),
        ],
        NodePackageManager::Bun => vec![Step::run(
            "Install dependencies",
            "bun install --frozen-lockfile",
        )],
    }
}

/// Run a package.json script with the detected package manager
fn run_script(n: &NodeFacts, script: &str) -> String {
    match n.package_manager {
        NodePackageManager::Npm => format!("npm run {script}"),
        NodePackageManager::Yarn => format!("yarn run {script}"),
        NodePackageManager::Pnpm => format!("pnpm run {script}"),
        NodePackageManager::Bun => format!("bun run {script}"),
    }
}

/// Run a tool the install step installed as part of the project.
///
/// Spelled out rather than run through `npx`/`bunx` on purpose. Both of those
/// fall back to *downloading* a package of that name from the registry and
/// running it when the binary isn't there, which silently puts an unpinned,
/// unreviewed third party in the pipeline — and resolution is by binary name,
/// so `npx tsc` fetches the unrelated `tsc` package rather than `typescript`.
/// A missing binary means the project didn't declare the tool: the job should
/// fail saying so, not reach for the network.
///
/// Yarn Modern defaults to the Plug'n'Play linker, which installs no
/// `node_modules` directory at all, so there its binaries are reached through
/// `yarn exec` — which likewise resolves only within the project and never
/// fetches (that is `yarn dlx`). Everything else lays out `node_modules/.bin`.
fn tool(n: &NodeFacts, cmd: &str) -> String {
    if n.yarn_berry {
        format!("yarn exec {cmd}")
    } else {
        format!("./node_modules/.bin/{cmd}")
    }
}

/// Where the jobs keep the package manager's download cache. It lives inside
/// the checkout because GitLab caches must live inside the project directory.
///
/// There the project's own scripts come across it: `prettier --check .` and
/// `eslint .` walk into any directory they aren't told to skip, pnpm's store
/// has executables without an extension that prettier takes for scripts, and
/// bun's cache holds every package unpacked. On a developer's machine the
/// cache is under $HOME, so only CI would fail. A directory by the name of
/// `node_modules` is one that JavaScript tools skip at any depth.
const CACHE_DIR: &str = ".node-cache/node_modules";

/// The environment that points the package manager at [`CACHE_DIR`]
fn cache_env(n: &NodeFacts) -> Vec<(&'static str, &'static str)> {
    match n.package_manager {
        NodePackageManager::Npm => vec![("npm_config_cache", CACHE_DIR)],
        // Modern ignores cacheFolder entirely while enableGlobalCache is on
        // (its default), and puts the cache under $HOME instead — where no
        // backend can cache it. Turning that off makes YARN_CACHE_FOLDER
        // count again.
        NodePackageManager::Yarn if n.yarn_berry => vec![
            ("YARN_ENABLE_GLOBAL_CACHE", "false"),
            ("YARN_CACHE_FOLDER", CACHE_DIR),
        ],
        NodePackageManager::Yarn => vec![("YARN_CACHE_FOLDER", CACHE_DIR)],
        // Takes it as an option of the install command
        NodePackageManager::Pnpm => vec![],
        NodePackageManager::Bun => vec![("BUN_INSTALL_CACHE_DIR", CACHE_DIR)],
    }
}

/// Base job with the per-manager shell and the dependency cache
fn base_job(id: &str, name: &str, stage: Stage, timeout: u32, n: &NodeFacts) -> Job {
    let mut job = Job::new(id, name, stage)
        .with_shell(shell(n, package(n)))
        .with_timeout(timeout)
        .with_cache("node-cache", vec![format!("{CACHE_DIR}/")]);
    for (key, value) in cache_env(n) {
        job = job.with_env(key, value);
    }
    job
}

fn steps_with_install(n: &NodeFacts, final_step: Step) -> Vec<Step> {
    let mut steps = vec![Step::checkout()];
    steps.extend(install_steps(n));
    steps.push(final_step);
    steps
}

/// Chrome for the test script: nixpkgs' Chromium, which doesn't start as root
/// with its sandbox on, and crashes when it runs out of a container's 64 MB of
/// shared memory. Neither karma nor Puppeteer turns the sandbox off.
const CHROMIUM: &str = "(chromium.override { commandLineArgs = \
                        \"--no-sandbox --disable-dev-shm-usage\"; })";

/// Where karma, Web Test Runner and Puppeteer look for Chrome, unless the
/// project's own shell says. Puppeteer would otherwise download one.
const CHROME_HOOK: &str = "export CHROME_BIN=\"${CHROME_BIN:-$(command -v chromium)}\" \
                           PUPPETEER_SKIP_DOWNLOAD=true; \
                           export CHROME_PATH=\"${CHROME_PATH:-$CHROME_BIN}\" \
                           PUPPETEER_EXECUTABLE_PATH=\"${PUPPETEER_EXECUTABLE_PATH:-$CHROME_BIN}\"";

/// Playwright looks for its browser's libraries with the system's loader,
/// which knows nothing of those nix-ld finds
const PLAYWRIGHT_HOOK: &str = "export PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS=true";

/// The dev shell of the test job, with what the browsers its script runs need
fn test_shell(n: &NodeFacts, package: &str) -> Shell {
    let mut shell = shell(n, package);
    let mut hooks: Vec<String> = shell.hook.take().into_iter().collect();
    if n.tests_use_chrome {
        shell.packages.push(CHROMIUM.to_string());
        hooks.push(CHROME_HOOK.to_string());
    }
    if n.tests_use_playwright {
        shell = shell.with_browser_libs();
        hooks.push(PLAYWRIGHT_HOOK.to_string());
    }
    shell.fonts = n.tests_use_chrome || n.tests_use_playwright;
    shell.hook = (!hooks.is_empty()).then(|| hooks.join("; "));
    shell
}

/// Download the browsers the project's version of Playwright was made for. A
/// project whose own shell has them says so with the variable, and they are in
/// the nix store then, where nothing can be added.
///
/// Firefox doesn't start as root in another user's home, and on GitHub the
/// job's belongs to the user of the runner. WebKit is left out: it needs the
/// very library versions of the Ubuntu release it was built on.
fn install_playwright_browsers(n: &NodeFacts) -> Step {
    Step::run(
        "Install browsers",
        format!(
            "chown \"$(id -u)\" \"$HOME\" && \
             {{ [ -n \"${{PLAYWRIGHT_BROWSERS_PATH:-}}\" ] || {}; }}",
            tool(n, "playwright install chromium firefox")
        ),
    )
}

/// Run the package.json test script
#[derive(Default)]
pub struct NodeTest {
    /// Toolchain versions to matrix over; empty = the default runtime.
    /// Ignored for bun projects, which don't run on node.
    pub versions: Vec<String>,
}

impl Rule for NodeTest {
    fn id(&self) -> &'static str {
        "node-test"
    }

    fn name(&self) -> &'static str {
        "Node test"
    }

    fn description(&self) -> &'static str {
        "Install dependencies and run the package.json test script"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        facts.node.as_ref().is_some_and(|n| n.has_test_script)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        let n = node(facts);
        let mut steps = steps_with_install(&n, Step::run("Run tests", run_script(&n, "test")));
        if n.tests_use_playwright {
            steps.insert(steps.len() - 1, install_playwright_browsers(&n));
        }
        let job = base_job(self.id(), self.name(), Stage::Test, 30, &n)
            .with_shell(test_shell(&n, package(&n)))
            .with_steps(steps);
        // A bun project doesn't run on node, so the knob can't apply
        let versions: &[String] = match n.package_manager {
            NodePackageManager::Bun => &[],
            _ => &self.versions,
        };
        // A version that names no nixpkgs attribute was rejected by
        // `parse_config`; one that still gets here falls back to the default
        vec![with_versions(job, versions, |v| {
            let configured = crate::config::nix::node_package(v);
            test_shell(&n, configured.as_deref().unwrap_or(package(&n)))
        })]
    }
}

/// Run the package.json lint script
pub struct NodeLint;

impl Rule for NodeLint {
    fn id(&self) -> &'static str {
        "node-lint"
    }

    fn name(&self) -> &'static str {
        "Node lint"
    }

    fn description(&self) -> &'static str {
        "Run the package.json lint script"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        facts.node.as_ref().is_some_and(|n| n.has_lint_script)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        let n = node(facts);
        vec![
            base_job(self.id(), self.name(), Stage::Lint, 15, &n).with_steps(steps_with_install(
                &n,
                Step::run("Run lint", run_script(&n, "lint")),
            )),
        ]
    }
}

/// The command that type-checks the project: its own script, which knows about
/// file types and packages `tsc` alone doesn't, or else the compiler.
fn typecheck_command(n: &NodeFacts) -> String {
    if let Some(script) = n.typecheck_script {
        return run_script(n, script);
    }
    let compiler = if n.has_vue_tsc_dep { "vue-tsc" } else { "tsc" };
    // TypeScript before 5.6 refuses `--noEmit` with `--build`. What it writes
    // instead goes away with the job.
    let mode = if n.tsconfig_only_references { "--build" } else { "--noEmit" };
    tool(n, &format!("{compiler} {mode}"))
}

/// Type-check with the project's script or with tsc
pub struct NodeTypecheck;

impl Rule for NodeTypecheck {
    fn id(&self) -> &'static str {
        "node-typecheck"
    }

    fn name(&self) -> &'static str {
        "TypeScript check"
    }

    fn description(&self) -> &'static str {
        "Run the package.json type-check script, or tsc (requires a typescript dependency)"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        // A tsconfig.json on its own doesn't mean the project installs a
        // compiler — plenty are committed only for an editor, or for a
        // bundler that carries its own. Running `tsc` anyway would mean
        // fetching one, so leave the rule to be force-enabled instead.
        facts.node.as_ref().is_some_and(|n| {
            n.typecheck_script.is_some() || n.has_tsconfig && n.has_typescript_dep
        })
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        let n = node(facts);
        vec![
            base_job(self.id(), self.name(), Stage::Lint, 15, &n).with_steps(steps_with_install(
                &n,
                Step::run("Type-check", typecheck_command(&n)),
            )),
        ]
    }
}

/// `prettier --check` on the files the project's own script formats, or else
/// on all of them, minus the pipeline files cibox manages.
///
/// A project whose script formats `src/**/*.ts` has never formatted the rest,
/// so a check of everything would fail on files nobody means to change. The
/// script itself can't be run instead, because it can't be told which files to
/// leave out.
///
/// Prettier formats YAML, and its style (indented block sequences, double
/// quotes) is not the one cibox writes, so a fresh `cibox update` would
/// otherwise produce a pipeline whose own fmt job fails on it. Formatting them
/// with prettier wouldn't help either: the next `cibox update` rewrites the
/// managed jobs in cibox's style again. Every platform's files are listed,
/// since a rule doesn't know which platforms it is being generated for.
///
/// Nor does it check pnpm's lockfile, the only one prettier doesn't skip on
/// its own: pnpm writes it with single quotes and blank lines prettier wants
/// gone, and writes them back whenever a dependency changes.
///
/// And it skips the submodules, which the install step may need: their code
/// is formatted to the style of another project.
fn prettier_check(n: &NodeFacts, facts: &ProjectFacts) -> String {
    let mut command = format!("prettier --check {}", n.prettier_args.as_deref().unwrap_or("."));
    for path in Platform::all().iter().flat_map(Platform::managed_paths) {
        command.push_str(&format!(" '!{}'", path.display()));
    }
    if n.package_manager == NodePackageManager::Pnpm {
        command.push_str(" '!pnpm-lock.yaml'");
    }
    for path in submodules_to_skip(facts) {
        command.push_str(&format!(" '!{path}/**'"));
    }
    tool(n, &command)
}

/// Check formatting with prettier
pub struct NodeFmt;

impl Rule for NodeFmt {
    fn id(&self) -> &'static str {
        "node-fmt"
    }

    fn name(&self) -> &'static str {
        "Prettier"
    }

    fn description(&self) -> &'static str {
        "Check formatting with prettier (requires a prettier dependency)"
    }

    fn detect(&self, facts: &ProjectFacts) -> bool {
        // A config file alone says which style the project uses, not that it
        // installs the formatter; see NodeTypecheck's note above
        facts
            .node
            .as_ref()
            .is_some_and(|n| n.has_prettier_config && n.has_prettier_dep)
    }

    fn jobs(&self, facts: &ProjectFacts) -> Vec<Job> {
        let n = node(facts);
        vec![
            base_job(self.id(), self.name(), Stage::Lint, 10, &n).with_steps(steps_with_install(
                &n,
                Step::run("Check formatting", prettier_check(&n, facts)),
            )),
        ]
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
    fn test_detect_requires_scripts() {
        let facts = facts_with(&[(
            "package.json",
            r#"{"scripts": {"test": "vitest", "lint": "eslint ."}}"#,
        )]);
        assert!(NodeTest::default().detect(&facts));
        assert!(NodeLint.detect(&facts));
        assert!(!NodeTypecheck.detect(&facts));
        assert!(!NodeFmt.detect(&facts));
        assert!(!NodeTest::default().detect(&ProjectFacts::default()));
    }

    #[test]
    fn test_placeholder_test_script_not_detected() {
        let facts = facts_with(&[(
            "package.json",
            r#"{"scripts": {"test": "echo \"Error: no test specified\" && exit 1"}}"#,
        )]);
        assert!(!NodeTest::default().detect(&facts));
    }

    #[test]
    fn test_typecheck_and_fmt_detection() {
        let facts = facts_with(&[
            (
                "package.json",
                r#"{"devDependencies": {"typescript": "^5", "prettier": "^3"}}"#,
            ),
            ("tsconfig.json", "{}"),
            (".prettierrc", "{}"),
        ]);
        assert!(NodeTypecheck.detect(&facts));
        assert!(NodeFmt.detect(&facts));
    }

    #[test]
    fn test_typecheck_checks_what_the_project_checks() {
        const REFERENCES: &str = r#"{"files": [], "references": [{"path": "./tsconfig.app.json"}]}"#;
        const DEPS: &str = r#""devDependencies": {"typescript": "^5""#;
        let bin = |command: &str| format!("./node_modules/.bin/{command}");
        for (package, tsconfig, command) in [
            (format!("{{{DEPS}}}}}"), "{}", bin("tsc --noEmit")),
            (format!("{{{DEPS}}}}}"), REFERENCES, bin("tsc --build")),
            (format!("{{{DEPS}, \"vue-tsc\": \"^3\"}}}}"), "{}", bin("vue-tsc --noEmit")),
            (format!("{{{DEPS}, \"vue-tsc\": \"^3\"}}}}"), REFERENCES, bin("vue-tsc --build")),
            (
                format!("{{{DEPS}}}, \"scripts\": {{\"type-check\": \"vue-tsc -b\"}}}}"),
                REFERENCES,
                "npm run type-check".to_string(),
            ),
        ] {
            let facts = facts_with(&[("package.json", &package), ("tsconfig.json", tsconfig)]);
            assert!(NodeTypecheck.detect(&facts), "{package}");
            assert_eq!(NodeTypecheck.jobs(&facts)[0].command("Type-check"), command);
        }

        // The packages of a monorepo have the compiler and the configuration
        let monorepo = r#"{"scripts": {"typecheck": "turbo run typecheck"}}"#;
        assert!(NodeTypecheck.detect(&facts_with(&[("package.json", monorepo)])));
    }

    #[test]
    fn test_tool_rules_need_the_tool_installed() {
        // A config file says which style/compiler settings the project uses,
        // not that it installs the tool. Enabling the rule anyway would make
        // the job download one at an unpinned version nobody reviewed.
        let facts = facts_with(&[
            ("package.json", "{}"),
            ("tsconfig.json", "{}"),
            (".prettierrc", "{}"),
        ]);
        assert!(!NodeTypecheck.detect(&facts));
        assert!(!NodeFmt.detect(&facts));

        // One declared tool doesn't enable the other's rule
        let facts = facts_with(&[
            ("package.json", r#"{"dependencies": {"typescript": "^5"}}"#),
            ("tsconfig.json", "{}"),
            (".prettierrc", "{}"),
        ]);
        assert!(NodeTypecheck.detect(&facts));
        assert!(!NodeFmt.detect(&facts));
    }

    #[test]
    fn test_tools_run_from_node_modules_not_the_registry() {
        // `npx tsc` / `bunx prettier` download and run a package of that name
        // when the binary is missing — and `tsc` on npm is not the TypeScript
        // compiler. The install step is the only thing allowed to fetch.
        for (lockfile, pm) in [("package-lock.json", "npm"), ("bun.lockb", "bun")] {
            let facts = facts_with(&[
                (
                    "package.json",
                    r#"{"devDependencies": {"typescript": "^5", "prettier": "^3"}}"#,
                ),
                ("tsconfig.json", "{}"),
                (".prettierrc", "{}"),
                (lockfile, ""),
            ]);
            let commands = commands(&facts);

            assert!(
                commands.contains(&"./node_modules/.bin/tsc --noEmit".to_string()),
                "{pm}: {commands:?}"
            );
            assert!(
                commands
                    .iter()
                    .any(|c| c.starts_with("./node_modules/.bin/prettier --check . ")),
                "{pm}: {commands:?}"
            );
            for command in &commands {
                assert!(
                    !command.starts_with("npx ") && !command.starts_with("bunx "),
                    "{pm}: {command}"
                );
            }
        }
    }

    #[test]
    fn test_npm_without_lockfile_uses_npm_install() {
        let jobs = NodeTest::default().jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].id, "node-test");
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(jobs[0].shell, Some(Shell::new(&["nodejs_22"])));
        assert!(jobs[0].commands().contains(&"npm install"));
    }

    #[test]
    fn test_npm_with_lockfile_uses_npm_ci() {
        let facts = facts_with(&[
            ("package.json", r#"{"scripts": {"test": "vitest"}}"#),
            ("package-lock.json", "{}"),
        ]);
        let jobs = NodeTest::default().jobs(&facts);
        assert!(jobs[0].commands().contains(&"npm ci"));
    }

    /// `npm-shrinkwrap.json` is a lockfile too, and `npm ci` installs from it.
    /// Taking `npm install` instead would discard the pinned tree and resolve
    /// `package.json`'s ranges against the registry on every run.
    #[test]
    fn test_npm_shrinkwrap_is_a_lockfile_too() {
        let facts = facts_with(&[
            ("package.json", r#"{"scripts": {"test": "vitest"}}"#),
            ("npm-shrinkwrap.json", "{}"),
        ]);
        let jobs = NodeTest::default().jobs(&facts);
        let commands = jobs[0].commands();
        assert!(commands.contains(&"npm ci"), "{commands:?}");
        assert!(!commands.contains(&"npm install"), "{commands:?}");
    }

    /// node-gyp is written in Python, and the image has none
    #[test]
    fn test_a_project_with_an_addon_gets_a_python() {
        let facts = facts_with(&[("package.json", "{}"), ("binding.gyp", "{}")]);
        for rule in [&NodeTest::default() as &dyn Rule, &NodeLint, &NodeTypecheck, &NodeFmt] {
            let job = &rule.jobs(&facts)[0];
            assert_eq!(job.shell, Some(Shell::new(&["nodejs_22", "python3"])), "{}", rule.id());
        }
    }

    /// Playwright downloads its own browsers, which need their libraries.
    /// Everything else is told where nixpkgs' Chromium is.
    #[test]
    fn test_browsers_come_with_the_test_job_only() {
        let project = |dependency: &str| {
            let manifest =
                format!(r#"{{"scripts": {{"test": "x"}}, "devDependencies": {{"{dependency}": "1"}}}}"#);
            facts_with(&[("package.json", &manifest), ("yarn.lock", "")])
        };
        let versions = NodeTest {
            versions: vec!["22".to_string(), "24".to_string()],
        };

        let facts = project("playwright");
        let job = &mut NodeTest::default().jobs(&facts)[0];
        let names = job.step_names();
        assert_eq!(names[names.len() - 2..], ["Install browsers", "Run tests"]);
        let install = "./node_modules/.bin/playwright install chromium firefox";
        assert!(job.command("Install browsers").contains(install));
        for shell in job.shells_mut().chain(versions.jobs(&facts)[0].shells_mut()) {
            assert!(shell.browser_libs && shell.fonts);
            assert!(!shell.packages.contains(&CHROMIUM.to_string()));
            // corepack's directory stays on PATH
            let hook = shell.hook.as_ref().unwrap();
            assert!(hook.contains(COREPACK_DIR) && hook.contains(PLAYWRIGHT_HOOK), "{hook}");
        }

        let facts = project("puppeteer");
        let job = &mut NodeTest::default().jobs(&facts)[0];
        assert!(!job.step_names().contains(&"Install browsers"));
        for shell in job.shells_mut().chain(versions.jobs(&facts)[0].shells_mut()) {
            assert!(!shell.browser_libs && shell.fonts);
            assert!(shell.packages.contains(&CHROMIUM.to_string()));
            let hook = shell.hook.as_ref().unwrap();
            assert!(hook.contains(COREPACK_DIR) && hook.contains(CHROME_HOOK), "{hook}");
        }
        assert_eq!(NodeLint.jobs(&facts)[0].shell, Some(shell(&node(&facts), "nodejs_22")));
    }

    #[test]
    fn test_bun_switches_package() {
        let facts = facts_with(&[
            ("package.json", r#"{"scripts": {"test": "bun test"}}"#),
            ("bun.lockb", ""),
        ]);
        let jobs = NodeTest::default().jobs(&facts);
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(
            jobs[0].shell,
            Some(Shell::new(&["bun"]).with_prebuilt_libs())
        );
        assert!(jobs[0].commands().contains(&"bun install --frozen-lockfile"));
    }

    #[test]
    fn test_versions_pin_or_matrix() {
        let one = NodeTest {
            versions: vec!["24".to_string()],
        };
        let jobs = one.jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(jobs[0].shell, Some(Shell::new(&["nodejs_24"])));
        assert_eq!(jobs[0].matrix, None);

        let two = NodeTest {
            versions: vec!["22".to_string(), "24".to_string()],
        };
        let jobs = two.jobs(&ProjectFacts::default());
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(jobs[0].shell, None);
        let entries = jobs[0].matrix.as_ref().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].version, "22");
        assert_eq!(entries[0].shell, Shell::new(&["nodejs_22"]));
        assert_eq!(entries[1].version, "24");
        assert_eq!(entries[1].shell, Shell::new(&["nodejs_24"]));
    }

    /// `versions` end up as identifiers in the shell's nix expression. One
    /// that names no nixpkgs attribute is rejected by `parse_config`; if it
    /// reaches the rule anyway it gets the project's own package, not an
    /// attribute made up from the text.
    #[test]
    fn test_versions_naming_no_package_fall_back_to_the_default() {
        let facts = facts_with(&[
            ("package.json", r#"{"engines": {"node": ">=24"}}"#),
            ("package-lock.json", "{}"),
        ]);
        assert_eq!(default_package(&facts), "nodejs_24");
        for version in ["lts", "22.1"] {
            let rule = NodeTest {
                versions: vec![version.to_string()],
            };
            let jobs = rule.jobs(&facts);
            assert_eq!(
                jobs[0].shell,
                Some(Shell::new(&["nodejs_24"])),
                "{version}"
            );
            assert_eq!(jobs[0].matrix, None, "{version}");
        }

        // In a matrix only that leg falls back
        let rule = NodeTest {
            versions: vec!["lts".to_string(), "26".to_string()],
        };
        let jobs = rule.jobs(&facts);
        let entries = jobs[0].matrix.as_ref().unwrap();
        assert_eq!(entries[0].version, "lts");
        assert_eq!(entries[0].shell, Shell::new(&["nodejs_24"]));
        assert_eq!(entries[1].version, "26");
        assert_eq!(entries[1].shell, Shell::new(&["nodejs_26"]));
    }

    fn package_for(engines: &str) -> &'static str {
        let manifest = serde_json::json!({"engines": {"node": engines}}).to_string();
        default_package(&facts_with(&[
            ("package.json", &manifest),
            ("pnpm-lock.yaml", ""),
        ]))
    }

    /// pnpm and Yarn Classic refuse to install a project whose own
    /// `engines.node` excludes the running Node, so the package has to be
    /// one the project admits
    #[test]
    fn test_package_follows_engines_node() {
        // The default stands whenever it's allowed
        for range in [
            ">=18",
            ">= 18",
            "^22",
            "~22.1",
            "22.x",
            "22",
            "v22.3.0",
            ">=18 <23",
            "18 - 22",
            "^18 || ^20 || ^22 || ^24",
            "*",
            ">=16.14.0 <=22",
            "<24",
        ] {
            assert_eq!(package_for(range), "nodejs_22", "{range}");
        }
        // Needs a newer one: the oldest it allows
        assert_eq!(package_for(">=24"), "nodejs_24");
        assert_eq!(package_for(">22"), "nodejs_24");
        assert_eq!(package_for("24.x"), "nodejs_24");
        assert_eq!(package_for("^24 || ^26"), "nodejs_24");
        // Beyond 24, including the odd line no package is listed for
        assert_eq!(package_for(">=25"), "nodejs_26");
        assert_eq!(package_for("^26"), "nodejs_26");
        assert_eq!(package_for(">24"), "nodejs_26");
        // `>22.0.0` still admits later 22.x releases
        assert_eq!(package_for(">22.0.0"), "nodejs_22");
        // A union is satisfied by any one side, so a side naming a line
        // that isn't listed takes nothing away from the other
        assert_eq!(package_for("^20 || ^24"), "nodejs_24");
        assert_eq!(package_for("^16 || ^18 || 26.x"), "nodejs_26");
    }

    /// Anything unreadable or unsatisfiable keeps the default rather than
    /// guessing; the package manager then names the real problem
    #[test]
    fn test_package_falls_back_to_default() {
        for range in [
            ">=22.0.0-rc.1",
            "latest",
            ">=",
            ">=30",
            "<16",
            ">=22 <20",
            "22.0.0 - ",
        ] {
            assert_eq!(package_for(range), "nodejs_22", "{range:?}");
        }
        // Pinned to a line older than the oldest one listed: none of the
        // packages satisfies it
        for range in [
            "20.x",
            "^18",
            ">=18 <21",
            "<22",
            "<=20",
            "16 - 20.5",
            "~16.20.2",
            "^16 || ^18",
        ] {
            assert_eq!(package_for(range), "nodejs_22", "{range:?}");
        }
        assert_eq!(default_package(&ProjectFacts::default()), "nodejs_22");
    }

    /// A project written on Node 24 may use what 22 doesn't have, and
    /// `.nvmrc` is often the only place that says so
    #[test]
    fn test_package_follows_the_pinned_version() {
        let package_for = |engines: &str, pin: &str| {
            let manifest = serde_json::json!({"engines": {"node": engines}}).to_string();
            default_package(&facts_with(&[("package.json", &manifest), (".nvmrc", pin)]))
        };
        assert_eq!(package_for("*", "v24.1.0\n"), "nodejs_24");
        assert_eq!(package_for(">=20", "26"), "nodejs_26");
        // Not listed: the nearest that is
        assert_eq!(package_for("*", "18"), "nodejs_22");
        assert_eq!(package_for("*", "25"), "nodejs_26");
        // `engines` is a bound, the pin isn't
        assert_eq!(package_for("^22", "24"), "nodejs_22");
        assert_eq!(package_for(">=24", "22"), "nodejs_24");
        // bun projects don't run on node
        let bun = facts_with(&[("package.json", "{}"), ("bun.lock", ""), (".nvmrc", "24")]);
        assert_eq!(default_package(&bun), BUN_PACKAGE);
    }

    /// Every node job runs on the admitted package, and bun keeps its own
    #[test]
    fn test_jobs_use_the_admitted_package() {
        let facts = facts_with(&[
            (
                "package.json",
                r#"{"engines": {"node": "24.x"}, "scripts": {"test": "jest"}}"#,
            ),
            ("yarn.lock", "# yarn lockfile v1\n"),
        ]);
        let rules: [&dyn Rule; 4] = [&NodeTest::default(), &NodeLint, &NodeTypecheck, &NodeFmt];
        for rule in rules {
            for job in rule.jobs(&facts) {
                assert_eq!(job.image.as_deref(), Some(CIBOX_IMAGE), "{}", job.id);
                let shell = job.shell.as_ref().unwrap();
                assert_eq!(shell.packages, ["nodejs_24"], "{}", job.id);
            }
        }

        let facts = facts_with(&[
            ("package.json", r#"{"engines": {"node": "24.x"}}"#),
            ("bun.lock", ""),
        ]);
        assert_eq!(default_package(&facts), "bun");
        for rule in rules {
            for job in rule.jobs(&facts) {
                assert_eq!(job.image.as_deref(), Some(CIBOX_IMAGE), "{}", job.id);
                assert_eq!(
                    job.shell,
                    Some(Shell::new(&["bun"]).with_prebuilt_libs()),
                    "{}",
                    job.id
                );
            }
        }
    }

    #[test]
    fn test_versions_ignored_for_bun() {
        let facts = facts_with(&[
            ("package.json", r#"{"scripts": {"test": "bun test"}}"#),
            ("bun.lockb", ""),
        ]);
        let rule = NodeTest {
            versions: vec!["22".to_string(), "24".to_string()],
        };
        let jobs = rule.jobs(&facts);
        assert_eq!(jobs[0].image.as_deref(), Some(CIBOX_IMAGE));
        assert_eq!(
            jobs[0].shell,
            Some(Shell::new(&["bun"]).with_prebuilt_libs())
        );
        assert_eq!(jobs[0].matrix, None);
    }

    const BERRY_PACKAGE_JSON: &str = r#"{
        "packageManager": "yarn@4.6.0",
        "scripts": {"test": "vitest run"},
        "devDependencies": {"typescript": "^5", "prettier": "^3"}
    }"#;

    fn berry_facts() -> ProjectFacts {
        facts_with(&[
            ("package.json", BERRY_PACKAGE_JSON),
            ("yarn.lock", "__metadata:\n  version: 8\n"),
            (".yarnrc.yml", "nodeLinker: pnp\n"),
            ("tsconfig.json", "{}"),
            (".prettierrc", "{}"),
        ])
    }

    fn classic_facts() -> ProjectFacts {
        facts_with(&[
            (
                "package.json",
                r#"{"scripts": {"test": "jest"}, "devDependencies": {"typescript": "^5", "prettier": "^3"}}"#,
            ),
            ("yarn.lock", "# yarn lockfile v1\n"),
            ("tsconfig.json", "{}"),
            (".prettierrc", "{}"),
        ])
    }

    fn commands(facts: &ProjectFacts) -> Vec<String> {
        [
            NodeTest::default().jobs(facts),
            NodeTypecheck.jobs(facts),
            NodeFmt.jobs(facts),
        ]
        .concat()
        .iter()
        .flat_map(Job::commands)
        .map(str::to_string)
        .collect()
    }

    #[test]
    fn test_yarn_modern_installs_with_immutable() {
        // Modern renamed --frozen-lockfile to --immutable and rejects the old
        // name outright ("Unsupported option name"), so every job in the
        // pipeline died on its install step
        let commands = commands(&berry_facts());
        assert!(
            commands.contains(&"yarn install --immutable".to_string()),
            "{commands:?}"
        );
        assert!(
            !commands.iter().any(|c| c.contains("--frozen-lockfile")),
            "{commands:?}"
        );
    }

    #[test]
    fn test_yarn_classic_keeps_frozen_lockfile() {
        // Classic has no --immutable
        let commands = commands(&classic_facts());
        assert!(
            commands.contains(&"yarn install --frozen-lockfile".to_string()),
            "{commands:?}"
        );
        assert!(
            !commands.iter().any(|c| c.contains("--immutable")),
            "{commands:?}"
        );
    }

    #[test]
    fn test_yarn_modern_runs_tools_through_yarn_exec() {
        // Modern's default Plug'n'Play linker writes no node_modules at all,
        // so the ./node_modules/.bin path is simply not there. `yarn exec`
        // resolves within the project the same way, and still never fetches
        // (that is `yarn dlx`).
        let commands = commands(&berry_facts());
        assert!(
            commands.contains(&"yarn exec tsc --noEmit".to_string()),
            "{commands:?}"
        );
        assert!(
            commands
                .iter()
                .any(|c| c.starts_with("yarn exec prettier --check .")),
            "{commands:?}"
        );
        for command in &commands {
            assert!(!command.contains("node_modules/.bin"), "{command}");
            assert!(!command.starts_with("yarn dlx"), "{command}");
            assert!(!command.starts_with("npx "), "{command}");
        }
    }

    #[test]
    fn test_yarn_classic_runs_tools_from_node_modules() {
        let commands = commands(&classic_facts());
        assert!(
            commands.contains(&"./node_modules/.bin/tsc --noEmit".to_string()),
            "{commands:?}"
        );
        assert!(
            commands
                .iter()
                .any(|c| c.starts_with("./node_modules/.bin/prettier --check .")),
            "{commands:?}"
        );
    }

    #[test]
    fn test_dependency_cache_is_where_javascript_tools_do_not_look() {
        // The project's own scripts run beside the cache, and only the name
        // `node_modules` keeps `prettier --check .` and `eslint .` out of it
        let cache = ".node-cache/node_modules";
        for (lockfile, variable) in [
            ("package-lock.json", Some("npm_config_cache")),
            ("pnpm-lock.yaml", None),
            ("bun.lockb", Some("BUN_INSTALL_CACHE_DIR")),
            ("yarn.lock", Some("YARN_CACHE_FOLDER")),
        ] {
            let facts = facts_with(&[("package.json", "{}"), (lockfile, "")]);
            let job = &NodeLint.jobs(&facts)[0];
            assert_eq!(job.cache.as_ref().unwrap().paths, vec![format!("{cache}/")]);
            match variable {
                Some(variable) => {
                    let env = (variable.to_string(), cache.to_string());
                    assert!(job.env.contains(&env), "{lockfile}: {:?}", job.env);
                }
                None => {
                    let install = job.command("Install dependencies");
                    assert!(install.ends_with(&format!(" --store-dir {cache}")), "{install}");
                }
            }
        }
    }

    #[test]
    fn test_prettier_skips_pnpms_lockfile() {
        // Prettier skips the other managers' lockfiles by itself
        for lockfile in ["package-lock.json", "pnpm-lock.yaml", "bun.lockb", "yarn.lock"] {
            let facts = facts_with(&[("package.json", "{}"), (lockfile, "")]);
            let check = NodeFmt.jobs(&facts)[0].command("Check formatting").to_string();
            assert_eq!(
                check.contains(" '!pnpm-lock.yaml'"),
                lockfile == "pnpm-lock.yaml",
                "{check}"
            );
        }
    }

    #[test]
    fn test_prettier_skips_the_pipelines_cibox_writes() {
        // Prettier formats YAML in a style cibox doesn't write, so checking
        // the generated pipelines would fail the job on its first run — and
        // `cibox update` would undo any reformatting anyway
        let facts = facts_with(&[
            ("package.json", r#"{"devDependencies": {"prettier": "^3"}}"#),
            (".prettierrc", "{}"),
        ]);
        let commands = commands(&facts);
        let check = commands.iter().find(|c| c.contains("prettier")).unwrap();
        for path in Platform::all().iter().flat_map(Platform::managed_paths) {
            assert!(
                check.contains(&format!(" '!{}'", path.display())),
                "{} is checked: {check}",
                path.display()
            );
        }
    }

    #[test]
    fn test_prettier_checks_the_files_the_project_formats() {
        let facts = facts_with(&[(
            "package.json",
            r#"{"scripts": {"format": "prettier --write 'src/**/*.ts'"}}"#,
        )]);
        let check = NodeFmt.jobs(&facts)[0].command("Check formatting").to_string();
        assert!(
            check.starts_with("./node_modules/.bin/prettier --check 'src/**/*.ts' '!.github/"),
            "{check}"
        );
    }

    #[test]
    fn test_prettier_skips_submodules() {
        let facts = facts_with(&[
            ("package.json", r#"{"devDependencies": {"prettier": "^3"}}"#),
            (".prettierrc", "{}"),
            (".gitmodules", "[submodule \"greet\"]\n\tpath = vendor/greet\n"),
        ]);
        let commands = commands(&facts);
        let check = commands.iter().find(|c| c.contains("prettier")).unwrap();
        assert!(check.ends_with(" '!vendor/greet/**'"), "{check}");
    }

    #[test]
    fn test_yarn_modern_cache_is_not_left_under_home() {
        // Modern ignores cacheFolder while enableGlobalCache is on (its
        // default) and caches under $HOME, outside anything the backends
        // archive — so the cached path would stay empty forever
        let job = &NodeTest::default().jobs(&berry_facts())[0];
        assert_eq!(
            job.cache.as_ref().unwrap().paths,
            vec![format!("{CACHE_DIR}/")]
        );
        let env = |key: &str| {
            job.env
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(env("YARN_ENABLE_GLOBAL_CACHE"), Some("false"));
        assert_eq!(env("YARN_CACHE_FOLDER"), Some(CACHE_DIR));

        // Classic has no global cache to turn off
        let job = &NodeTest::default().jobs(&classic_facts())[0];
        let keys: Vec<&str> = job.env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["YARN_CACHE_FOLDER"]);
    }

    /// pnpm and yarn come from corepack, which Node stopped shipping with 25:
    /// the step installs it where the job's node has none before enabling
    /// it. Neither can be written next to a node in the nix store, so both
    /// go to a directory under $HOME.
    #[test]
    fn test_pnpm_and_yarn_enable_corepack() {
        for lockfile in ["pnpm-lock.yaml", "yarn.lock"] {
            let facts = facts_with(&[("package.json", "{}"), (lockfile, "")]);
            let jobs = NodeLint.jobs(&facts);
            let commands = jobs[0].commands();
            assert_eq!(
                commands[0],
                "mkdir -p \"$HOME/.cibox-corepack/bin\" && \
                 { command -v corepack >/dev/null || \
                 npm install --global --prefix \"$HOME/.cibox-corepack\" corepack; } && \
                 corepack enable --install-directory \"$HOME/.cibox-corepack/bin\"",
                "{lockfile}"
            );
        }
        let facts = facts_with(&[("package.json", "{}"), ("package-lock.json", "")]);
        let jobs = NodeLint.jobs(&facts);
        assert!(!jobs[0].commands().iter().any(|c| c.contains("corepack")));
    }

    /// Corepack's default is the newest pnpm, which rejects the lockfile of an
    /// old one. The major that reads it has to be in place before the install.
    #[test]
    fn test_old_pnpm_lockfile_is_installed_with_the_pnpm_that_reads_it() {
        for (lock, install) in [
            ("lockfileVersion: 5.4\n", Some("pnpm@7")),
            ("lockfileVersion: '6.0'\n", Some("pnpm@8")),
            ("lockfileVersion: '9.0'\n", None),
        ] {
            let facts = facts_with(&[("package.json", "{}"), ("pnpm-lock.yaml", lock)]);
            let steps = install_steps(facts.node.as_ref().unwrap());
            let Step::Run { command, .. } = &steps[0] else {
                panic!("{lock}: not a command");
            };
            match install {
                Some(spec) => assert!(
                    command.ends_with(&format!(" && corepack install --global {spec}")),
                    "{lock}: {command}"
                ),
                None => assert!(!command.contains("corepack install"), "{command}"),
            }
        }
    }

    /// The directory the corepack step fills is only of use on the PATH, and
    /// the shell hook is what puts it there for the steps that follow. The
    /// two have to name the same place: npm puts the programs of a
    /// `--prefix` install in its `bin`, which is also where the shims go.
    #[test]
    fn test_corepack_directory_is_on_the_path_of_yarn_and_pnpm_jobs() {
        let rules: [&dyn Rule; 4] = [&NodeTest::default(), &NodeLint, &NodeTypecheck, &NodeFmt];
        for lockfile in ["pnpm-lock.yaml", "yarn.lock"] {
            let facts = facts_with(&[("package.json", "{}"), (lockfile, "")]);
            for rule in rules {
                let job = &rule.jobs(&facts)[0];
                let hook = job.shell.as_ref().unwrap().hook.as_deref();
                assert_eq!(
                    hook,
                    Some("export PATH=\"$HOME/.cibox-corepack/bin:$PATH\""),
                    "{lockfile}: {}",
                    job.id
                );
                let bin = hook
                    .and_then(|hook| hook.strip_prefix("export PATH=\""))
                    .and_then(|hook| hook.strip_suffix(":$PATH\""))
                    .unwrap();
                let prefix = bin.strip_suffix("/bin").unwrap();
                let enable = job.command("Enable corepack");
                assert!(
                    enable.contains(&format!(
                        "npm install --global --prefix \"{prefix}\" corepack"
                    )),
                    "{lockfile}: {enable}"
                );
                assert!(
                    enable.ends_with(&format!("corepack enable --install-directory \"{bin}\"")),
                    "{lockfile}: {enable}"
                );
            }

            // A configured version swaps the node and keeps the hook
            let rule = NodeTest {
                versions: vec!["24".to_string()],
            };
            let pinned = rule.jobs(&facts)[0].shell.clone().unwrap();
            assert_eq!(pinned.packages, ["nodejs_24"], "{lockfile}");
            let rule = NodeTest {
                versions: vec!["22".to_string(), "lts".to_string()],
            };
            let legs = rule.jobs(&facts)[0].matrix.clone().unwrap();
            for shell in legs.iter().map(|leg| &leg.shell).chain([&pinned]) {
                assert_eq!(
                    shell.hook.as_deref(),
                    Some("export PATH=\"$HOME/.cibox-corepack/bin:$PATH\""),
                    "{lockfile}: {:?}",
                    shell.packages
                );
            }
        }

        // npm comes with node and bun is its own package manager: nothing
        // to enable, and nothing to add to the PATH
        for lockfile in ["package-lock.json", "bun.lockb"] {
            let facts = facts_with(&[("package.json", "{}"), (lockfile, "")]);
            for rule in rules {
                let job = &rule.jobs(&facts)[0];
                assert_eq!(
                    job.shell.as_ref().unwrap().hook,
                    None,
                    "{lockfile}: {}",
                    job.id
                );
                assert!(
                    !job.commands().iter().any(|c| c.contains("corepack")),
                    "{lockfile}: {}",
                    job.id
                );
            }
        }
    }

    #[test]
    fn test_job_stages() {
        assert_eq!(
            NodeTest::default().jobs(&ProjectFacts::default())[0].stage,
            Stage::Test
        );
        assert_eq!(
            NodeLint.jobs(&ProjectFacts::default())[0].stage,
            Stage::Lint
        );
        assert_eq!(
            NodeTypecheck.jobs(&ProjectFacts::default())[0].stage,
            Stage::Lint
        );
        assert_eq!(NodeFmt.jobs(&ProjectFacts::default())[0].stage, Stage::Lint);
    }
}
