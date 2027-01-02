//! Platform-neutral intermediate representation of CI jobs.
//!
//! Rules describe their jobs once as [`Job`]s; the per-platform backends in
//! `crate::platforms` lower them into each platform's config model.

/// Pipeline phase; variant order is the GitLab stage order
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Test,
    Lint,
    Security,
    Build,
    Deploy,
}

impl Stage {
    /// Every stage, in pipeline order
    pub const ALL: [Stage; 5] = [
        Stage::Test,
        Stage::Lint,
        Stage::Security,
        Stage::Build,
        Stage::Deploy,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Stage::Test => "test",
            Stage::Lint => "lint",
            Stage::Security => "security",
            Stage::Build => "build",
            Stage::Deploy => "deploy",
        }
    }
}

/// Operating system of the runner a job needs. Anything but Linux is honored
/// only by GitHub/Gitea lowering (`runs-on: windows-latest`); the other
/// platforms refuse to generate such a job, unless it is [`Job::hosted_only`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunnerOs {
    #[default]
    Linux,
    MacOs,
    Windows,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cache {
    pub key: String,
    pub paths: Vec<String>,
}

/// The image the jobs with a [`Shell`] run in: nixos/nix plus the little a CI
/// runner needs from a job container (see `image/` in this repository). The
/// tag is the version of the contract between a generated pipeline and the
/// image, `CIBOX_SHELL` and `cibox-env`, not of what the image contains.
pub const CIBOX_IMAGE: &str = "cilki/cibox:1";

/// The variable a job with [`Job::diff_base`] finds its base in
pub const DIFF_BASE: &str = "CIBOX_DIFF_BASE";

/// The dev shell a job's steps run in: a `mkShell` the cibox image builds
/// from nixpkgs when the job starts. It reaches the job as the nix expression
/// in `CIBOX_SHELL`, which `cibox-env` turns into the environment of every
/// later step.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Shell {
    /// nixpkgs attributes to put on PATH, e.g. "rustup" or "python313"
    pub packages: Vec<String>,
    /// Variables set in every step
    pub env: Vec<(String, String)>,
    /// Shell code run at the start of every step
    pub hook: Option<String>,
    /// A nix expression for a shell of the user's own, which this one extends:
    /// its packages, variables and hook all stay in effect
    pub base: Option<String>,
    /// Put [`PREBUILT_LIBS`] on `LD_LIBRARY_PATH`
    pub prebuilt_libs: bool,
    /// Make [`FONTS`] known to fontconfig
    pub fonts: bool,
    /// Let nix-ld find [`BROWSER_LIBS`]
    pub browser_libs: bool,
    /// The job compiles C or C++ without optimization, see
    /// [`Shell::with_unoptimized_c`]
    pub unoptimized_c: bool,
}

/// The shared libraries prebuilt extension modules (wheels, Node-API addons)
/// expect any Linux system to have, as nixpkgs attributes. The image's nix-ld
/// only helps executables: a module is loaded by the interpreter's own
/// loader, and a nixpkgs interpreter's looks nowhere outside the nix store.
/// Kept to these two because `LD_LIBRARY_PATH` also reaches the image's own
/// programs (git, curl), which were built against another nixpkgs.
const PREBUILT_LIBS: [&str; 2] = ["stdenv.cc.cc", "zlib"];

/// The fonts for a job that draws text, as nixpkgs attributes: the image has
/// none. JetBrains Mono is what VHS uses unless a tape says otherwise, DejaVu
/// has the symbols it lacks, and Liberation stands in for Arial, Times and
/// Courier, whose widths a web page's tests may count on.
const FONTS: [&str; 3] = ["jetbrains-mono", "dejavu_fonts", "liberation_ttf"];

/// What the Chromium and the Firefox that Playwright downloads link against
/// beyond the libraries the image's nix-ld has, as nixpkgs attributes
const BROWSER_LIBS: [&str; 30] = [
    "alsa-lib",
    "at-spi2-core",
    "cairo",
    "cups",
    "dbus",
    "expat",
    "fontconfig",
    "freetype",
    "gdk-pixbuf",
    "glib",
    "gtk3",
    "libdrm",
    "libgbm",
    "libx11",
    "libxcb",
    "libxcomposite",
    "libxcursor",
    "libxdamage",
    "libxext",
    "libxfixes",
    "libxi",
    "libxkbcommon",
    "libxrandr",
    "libxrender",
    "libxtst",
    "nspr",
    "nss",
    "pango",
    "stdenv.cc.cc",
    "systemdLibs",
];

impl Shell {
    pub fn new(packages: &[&str]) -> Self {
        Self {
            packages: packages.iter().map(|p| p.to_string()).collect(),
            ..Self::default()
        }
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn with_hook(mut self, hook: impl Into<String>) -> Self {
        self.hook = Some(hook.into());
        self
    }

    /// For a runtime from nixpkgs that loads extension modules built
    /// elsewhere
    pub fn with_prebuilt_libs(mut self) -> Self {
        self.prebuilt_libs = true;
        self
    }

    /// For a program that draws text
    pub fn with_fonts(mut self) -> Self {
        self.fonts = true;
        self
    }

    /// For a job that runs a browser built elsewhere
    pub fn with_browser_libs(mut self) -> Self {
        self.browser_libs = true;
        self
    }

    /// For a job that compiles C or C++ without optimization, as every debug
    /// build does.
    ///
    /// The compilers of a dev shell define `_FORTIFY_SOURCE` unasked, and pass
    /// `-O2` with it. A build that says `-O0` turns the optimization off
    /// again, and glibc's headers warn that the macro needs it. Under
    /// `-Werror` the warning is an error, which fails a project's own build
    /// and misleads configure scripts: jemalloc's finds no usable
    /// `strerror_r`. A build that names no level is optimized behind its
    /// back. So the job goes without that one hardening flag.
    pub fn with_unoptimized_c(mut self) -> Self {
        self.unoptimized_c = true;
        self
    }

    /// Add everything `other` brings that this shell doesn't have yet. Of two
    /// hooks, this shell's stays.
    pub fn merge(&mut self, other: Shell) {
        for package in other.packages {
            if !self.packages.contains(&package) {
                self.packages.push(package);
            }
        }
        for variable in other.env {
            if !self.env.contains(&variable) {
                self.env.push(variable);
            }
        }
        self.hook = self.hook.take().or(other.hook);
        self.base = self.base.take().or(other.base);
        self.prebuilt_libs |= other.prebuilt_libs;
        self.fonts |= other.fonts;
        self.browser_libs |= other.browser_libs;
        self.unoptimized_c |= other.unoptimized_c;
    }

    /// The nix expression of this shell, evaluated by `cibox-env` with
    /// nixpkgs in scope
    pub fn expr(&self) -> String {
        if let Some(base) = &self.base {
            return self.extend(base);
        }
        let mut attrs = Vec::new();
        if !self.packages.is_empty() {
            attrs.push(format!("packages = [ {} ];", self.packages.join(" ")));
        }
        if self.unoptimized_c {
            attrs.push(r#"hardeningDisable = [ "fortify" ];"#.to_string());
        }
        if self.prebuilt_libs {
            attrs.push(format!(
                "LD_LIBRARY_PATH = lib.makeLibraryPath [ {} ];",
                PREBUILT_LIBS.join(" ")
            ));
        }
        if self.fonts {
            attrs.push(format!(
                "FONTCONFIG_FILE = makeFontsConf {{ fontDirectories = [ {} ]; }};",
                FONTS.join(" ")
            ));
        }
        for (key, value) in &self.env {
            attrs.push(format!("{key} = {};", nix_string(value)));
        }
        let hook = self.hook_exprs();
        if !hook.is_empty() {
            attrs.push(format!("shellHook = {};", hook.join(" + ")));
        }
        if attrs.is_empty() {
            "mkShell { }".to_string()
        } else {
            format!("mkShell {{ {} }}", attrs.join(" "))
        }
    }

    /// The shell `base` with this one's tools added. Overriding it, where
    /// `inputsFrom` would only copy its packages and hook, keeps the variables
    /// it sets (`LIBCLANG_PATH`, say) and the compiler it was written for.
    ///
    /// The job's tools go in front on PATH, since its steps are written for
    /// them: a cargo from `base` knows nothing of the toolchain rustup set up.
    /// The variables `base` may well set too are exported by the hook. As
    /// attributes they would replace its value, or fail the evaluation when
    /// `base` has them in `env`.
    ///
    /// The job's hook is appended to `shellHook` by `postHook`, the last thing
    /// stdenv's setup runs. Packages like `venvShellHook` bring a shell hook
    /// of their own, but only install it when `shellHook` is still empty as
    /// they are set up, so setting the attribute here would turn them off.
    fn extend(&self, base: &str) -> String {
        let mut attrs = Vec::new();
        if !self.packages.is_empty() {
            let packages: Vec<String> = self.packages.iter().map(|p| beside_another(p)).collect();
            attrs.push(format!(
                "nativeBuildInputs = [ {} ] ++ old.nativeBuildInputs or [ ];",
                packages.join(" ")
            ));
        }
        if self.unoptimized_c {
            attrs.push(
                r#"hardeningDisable = [ "fortify" ] ++ old.hardeningDisable or [ ];"#.to_string(),
            );
        }
        for (key, value) in &self.env {
            attrs.push(format!("{key} = {};", nix_string(value)));
        }
        let mut hook = Vec::new();
        if self.prebuilt_libs {
            hook.push(format!(
                r#""export LD_LIBRARY_PATH=\"\${{LD_LIBRARY_PATH:+$LD_LIBRARY_PATH:}}" + lib.makeLibraryPath [ {} ] + "\"\n""#,
                PREBUILT_LIBS.join(" ")
            ));
        }
        if self.fonts {
            hook.push(format!(
                r#""export FONTCONFIG_FILE=" + makeFontsConf {{ fontDirectories = [ {} ]; }} + "\n""#,
                FONTS.join(" ")
            ));
        }
        hook.extend(self.hook_exprs());
        if !hook.is_empty() {
            attrs.push(format!(
                r#"ciboxHook = {}; postHook = old.postHook or "" + "\nshellHook+=\"\n$ciboxHook\"";"#,
                hook.join(" + ")
            ));
        }
        format!("({base}).overrideAttrs (old: {{ {} }})", attrs.join(" "))
    }

    /// The parts of the job's own hook, as nix expressions. The image sets
    /// `NIX_LD_LIBRARY_PATH`, so an attribute would lose what it lists.
    fn hook_exprs(&self) -> Vec<String> {
        let browser_libs = self.browser_libs.then(|| {
            format!(
                r#""export NIX_LD_LIBRARY_PATH=" + lib.makeLibraryPath [ {} ] + "\${{NIX_LD_LIBRARY_PATH:+:$NIX_LD_LIBRARY_PATH}}\n""#,
                BROWSER_LIBS.join(" ")
            )
        });
        browser_libs.into_iter().chain(self.hook.as_deref().map(nix_string)).collect()
    }
}

/// The nix expression for `package` in a shell that may already hold another
/// version of it. The setup hook of nixpkgs' zig declares readonly variables,
/// so a shell with two zigs fails to build. The job's goes without its hook,
/// which only serves nix builds.
fn beside_another(package: &str) -> String {
    if package == "zig" || package.starts_with("zig_") {
        format!(r#"(runCommand "zig" {{ }} "mkdir $out && ln -s ${{{package}}}/bin $out/bin")"#)
    } else {
        package.to_string()
    }
}

/// `value` as a nix string literal. `${` would start an interpolation, so it
/// is escaped along with the quote and the backslash.
fn nix_string(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    format!("\"{escaped}\"")
}

/// One leg of a toolchain-version matrix: the user-facing version string and
/// the dev shell that provides it
#[derive(Debug, Clone, PartialEq)]
pub struct MatrixEntry {
    pub version: String,
    pub shell: Shell,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Fetch the repository. Implicit on GitLab; `full_history`
    /// disables shallow cloning where the platform defaults to it.
    /// `submodules` fetches those too, which no platform does by default;
    /// `rules::resolve` sets it on the jobs that need them.
    Checkout { full_history: bool, submodules: bool },
    /// Run a shell command
    Run { name: String, command: String },
    /// Run a shell command that pushes to the repository's `origin`. The only
    /// step whose git has the credentials to: a backend that keeps them out
    /// of the checkout hands them to this step alone.
    Push { name: String, command: String },
}

impl Step {
    pub fn checkout() -> Self {
        Step::Checkout {
            full_history: false,
            submodules: false,
        }
    }

    pub fn checkout_full_history() -> Self {
        Step::Checkout {
            full_history: true,
            submodules: false,
        }
    }

    pub fn run(name: impl Into<String>, command: impl Into<String>) -> Self {
        Step::Run {
            name: name.into(),
            command: command.into(),
        }
    }

    /// The job also needs the `contents: write` permission
    pub fn push(name: impl Into<String>, command: impl Into<String>) -> Self {
        Step::Push {
            name: name.into(),
            command: command.into(),
        }
    }
}

/// Platform-neutral description of one CI job
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    /// Unique job key, by convention the id of the rule that produced it
    /// (e.g. "rust-test")
    pub id: String,
    /// Human name used for step grouping
    pub name: String,
    pub stage: Stage,
    /// Container image to run in; None = the platform's default runner
    pub image: Option<String>,
    /// The dev shell the steps run in, built by [`CIBOX_IMAGE`]. None for a
    /// matrix job, whose legs each bring their own, and for a job that runs
    /// on the tools of its image or runner.
    pub shell: Option<Shell>,
    /// The steps only read the source and never build or run the project, so
    /// they need nothing from the dev shell the project itself has
    pub source_only: bool,
    /// Job invokes the docker CLI and needs a daemon: GitHub runs on the host
    /// runner, GitLab uses docker:latest, CircleCI adds setup_remote_docker
    pub needs_docker: bool,
    pub steps: Vec<Step>,
    pub timeout_minutes: Option<u32>,
    /// Only run for `v*` version tags. The backends gate it their own way:
    /// GitHub/Gitea move the job to `release.yml`, GitLab adds a
    /// `$CI_COMMIT_TAG` rule, CircleCI a tag filter.
    pub tags_only: bool,
    /// Toolchain versions to run this job against, lowered to the platform's
    /// native job matrix. Replaces `shell`; the backends substitute each
    /// entry's shell in their own interpolation syntax and suffix the cache
    /// key with the version. Incompatible with `needs_docker` and `artifacts`
    /// (artifact names would collide across matrix legs).
    pub matrix: Option<Vec<MatrixEntry>>,
    pub cache: Option<Cache>,
    /// Paths preserved as build artifacts
    pub artifacts: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Credential names the job reads as env vars — passwords, registry and
    /// publish tokens. GitHub/Gitea map each to `${{ secrets.NAME }}` and
    /// nothing else: a Secret is the only store that masks the value in the
    /// logs and cannot be read back, so a credential has to come from there.
    /// Other platforms expect CI-level variables.
    pub secrets: Vec<String>,
    /// Non-credential configuration the job reads as env vars (e.g. a
    /// registry username). Nothing here is sensitive, so GitHub/Gitea take it
    /// from either store — `${{ secrets.NAME || vars.NAME }}` — which is what
    /// lets a user keep such a value in plain repository Variables. Other
    /// platforms read it from a CI-level variable, same as [`Self::secrets`].
    pub variables: Vec<String>,
    /// The steps compare the commit with what it is based on, which every
    /// platform names differently. The backends put it in [`DIFF_BASE`]: the
    /// branch a pull request or branch goes into, or the commit the default
    /// branch was on before the push. It may name a commit that isn't there
    /// (all zeros, or one a force push dropped), and is unset on CircleCI,
    /// which knows neither.
    pub diff_base: bool,
    /// Extra scopes the job's ambient CI token needs, beyond reading the
    /// repository (e.g. `("packages", "write")` to push to ghcr.io). Honored
    /// by the GitHub/Gitea backends, which otherwise emit a read-only token;
    /// the other platforms have no per-job token scoping.
    pub permissions: Vec<(String, String)>,
    /// Ids of other jobs this one depends on
    pub needs: Vec<String>,
    /// Runner operating system; Linux unless the job can only run on another
    pub runs_on: RunnerOs,
    /// Leave the job out, and out of the `needs` of others, where the platform
    /// doesn't bring a runner for `runs_on`. Only GitHub does for macOS and
    /// Windows: a Gitea job waits forever for a runner nobody registered.
    pub hosted_only: bool,
}

impl Job {
    pub fn new(id: impl Into<String>, name: impl Into<String>, stage: Stage) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            stage,
            image: None,
            shell: None,
            source_only: false,
            needs_docker: false,
            steps: Vec::new(),
            timeout_minutes: None,
            tags_only: false,
            matrix: None,
            cache: None,
            artifacts: Vec::new(),
            env: Vec::new(),
            secrets: Vec::new(),
            variables: Vec::new(),
            diff_base: false,
            permissions: Vec::new(),
            needs: Vec::new(),
            runs_on: RunnerOs::default(),
            hosted_only: false,
        }
    }

    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(image.into());
        self
    }

    /// Run the steps in `shell`, in [`CIBOX_IMAGE`]
    pub fn with_shell(mut self, shell: Shell) -> Self {
        self.image = Some(CIBOX_IMAGE.to_string());
        self.shell = Some(shell);
        self
    }

    /// Leave the job out of the dev shell detected in the project
    pub fn source_only(mut self) -> Self {
        self.source_only = true;
        self
    }

    /// Whether the steps run in a dev shell `cibox-env` has to build first:
    /// the job's own, or one per matrix leg
    pub fn uses_shell(&self) -> bool {
        self.shell.is_some() || self.matrix.is_some()
    }

    /// Every dev shell of the job: its own, or its matrix legs'
    pub fn shells_mut(&mut self) -> impl Iterator<Item = &mut Shell> {
        self.shell
            .iter_mut()
            .chain(self.matrix.iter_mut().flatten().map(|entry| &mut entry.shell))
    }

    pub fn with_docker(mut self) -> Self {
        self.needs_docker = true;
        self
    }

    pub fn with_steps(mut self, steps: Vec<Step>) -> Self {
        self.steps = steps;
        self
    }

    pub fn with_timeout(mut self, minutes: u32) -> Self {
        self.timeout_minutes = Some(minutes);
        self
    }

    pub fn tags_only(mut self) -> Self {
        self.tags_only = true;
        self
    }

    /// Replaces the job's own shell: each leg brings its own.
    pub fn with_matrix(mut self, entries: Vec<MatrixEntry>) -> Self {
        debug_assert!(!self.needs_docker, "matrix jobs run in containers");
        self.image = Some(CIBOX_IMAGE.to_string());
        self.shell = None;
        self.matrix = Some(entries);
        self
    }

    pub fn with_cache(mut self, key: impl Into<String>, paths: Vec<String>) -> Self {
        self.cache = Some(Cache {
            key: key.into(),
            paths,
        });
        self
    }

    pub fn with_artifacts(mut self, paths: Vec<String>) -> Self {
        self.artifacts = paths;
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn with_secrets(mut self, secrets: Vec<String>) -> Self {
        self.secrets = secrets;
        self
    }

    /// Declare env vars that are configuration rather than credentials; see
    /// [`Job::variables`] for what that buys them.
    pub fn with_variables(mut self, variables: Vec<String>) -> Self {
        self.variables = variables;
        self
    }

    /// Needs a checkout with the full history, or the base isn't in it
    pub fn with_diff_base(mut self) -> Self {
        self.diff_base = true;
        self
    }

    pub fn with_permission(mut self, scope: impl Into<String>, level: impl Into<String>) -> Self {
        self.permissions.push((scope.into(), level.into()));
        self
    }

    pub fn with_needs(mut self, needs: Vec<String>) -> Self {
        self.needs = needs;
        self
    }

    pub fn on_windows(mut self) -> Self {
        self.runs_on = RunnerOs::Windows;
        self
    }

    /// Run on `os` where the platform has a runner for it, and nowhere else
    pub fn on_hosted(mut self, os: RunnerOs) -> Self {
        self.runs_on = os;
        self.hosted_only = true;
        self
    }
}

/// How the tests read what a job runs
#[cfg(test)]
impl Job {
    /// The name and command of every step that runs one, in order
    fn command_steps(&self) -> impl Iterator<Item = (&str, &str)> {
        self.steps.iter().filter_map(|step| match step {
            Step::Run { name, command } | Step::Push { name, command } => {
                Some((name.as_str(), command.as_str()))
            }
            Step::Checkout { .. } => None,
        })
    }

    pub fn step_names(&self) -> Vec<&str> {
        self.command_steps().map(|(name, _)| name).collect()
    }

    pub fn commands(&self) -> Vec<&str> {
        self.command_steps().map(|(_, command)| command).collect()
    }

    /// The command of the step called `name`, which has to be there
    pub fn command(&self, name: &str) -> &str {
        self.command_steps()
            .find_map(|(n, command)| (n == name).then_some(command))
            .unwrap_or_else(|| panic!("job {} has no step '{name}'", self.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stage_order() {
        assert!(Stage::Test < Stage::Lint);
        assert!(Stage::Security < Stage::Build);
        assert!(Stage::Build < Stage::Deploy);
        // The GitLab merge ranks stages by their place in `ALL`
        assert!(Stage::ALL.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn test_with_matrix_replaces_the_jobs_own_shell() {
        let job = Job::new("a", "A", Stage::Test).with_shell(Shell::new(&["go"]));
        assert_eq!(job.matrix, None);
        assert!(job.uses_shell());
        let entries = vec![MatrixEntry {
            version: "1.26".to_string(),
            shell: Shell::new(&["go_1_26"]),
        }];
        let mut job = job.with_matrix(entries.clone());
        assert_eq!(job.matrix, Some(entries));
        assert_eq!(job.shell, None);
        // Every leg runs in the same image and builds its own shell there
        assert_eq!(job.image.as_deref(), Some(CIBOX_IMAGE));
        assert!(job.uses_shell());
        assert_eq!(job.shells_mut().count(), 1);
    }

    #[test]
    fn test_shell_expression() {
        assert_eq!(Shell::default().expr(), "mkShell { }");
        assert_eq!(
            Shell::new(&["rustup", "pkg-config"]).expr(),
            "mkShell { packages = [ rustup pkg-config ]; }"
        );
        assert_eq!(
            Shell::new(&["bun"]).with_prebuilt_libs().expr(),
            "mkShell { packages = [ bun ]; \
             LD_LIBRARY_PATH = lib.makeLibraryPath [ stdenv.cc.cc zlib ]; }"
        );
        assert_eq!(
            Shell::new(&["vhs"]).with_fonts().expr(),
            "mkShell { packages = [ vhs ]; \
             FONTCONFIG_FILE = makeFontsConf { fontDirectories = [ jetbrains-mono dejavu_fonts liberation_ttf ]; }; }"
        );
        // The image has a NIX_LD_LIBRARY_PATH, which is extended
        let mut shell = Shell::new(&["nodejs"]).with_browser_libs().with_hook("x");
        let hook = format!(
            "\"export NIX_LD_LIBRARY_PATH=\" + lib.makeLibraryPath [ {} ] + \
             \"\\${{NIX_LD_LIBRARY_PATH:+:$NIX_LD_LIBRARY_PATH}}\\n\" + \"x\";",
            BROWSER_LIBS.join(" ")
        );
        assert_eq!(
            shell.expr(),
            format!("mkShell {{ packages = [ nodejs ]; shellHook = {hook} }}")
        );
        shell.base = Some("import ./shell.nix { }".to_string());
        assert!(shell.expr().contains(&format!("ciboxHook = {hook}")), "{}", shell.expr());
        let mut shell = Shell::new(&["cmake"]).with_unoptimized_c();
        assert_eq!(
            shell.expr(),
            "mkShell { packages = [ cmake ]; hardeningDisable = [ \"fortify\" ]; }"
        );
        // What the user's shell turns off stays off
        shell.base = Some("import ./shell.nix { }".to_string());
        assert_eq!(
            shell.expr(),
            "(import ./shell.nix { }).overrideAttrs (old: { \
             nativeBuildInputs = [ cmake ] ++ old.nativeBuildInputs or [ ]; \
             hardeningDisable = [ \"fortify\" ] ++ old.hardeningDisable or [ ]; })"
        );
        let mut shell = Shell::new(&["python313"])
            .with_env("RUSTUP_TOOLCHAIN", "1.85")
            .with_hook("echo \"${HOME}\\n\"");
        shell.base = Some("import ./shell.nix { }".to_string());
        // The user's shell is extended, not replaced; a value is a nix string,
        // so its quotes, backslashes and `${` are escaped
        assert_eq!(
            shell.expr(),
            "(import ./shell.nix { }).overrideAttrs (old: { \
             nativeBuildInputs = [ python313 ] ++ old.nativeBuildInputs or [ ]; \
             RUSTUP_TOOLCHAIN = \"1.85\"; ciboxHook = \"echo \\\"\\${HOME}\\\\n\\\"\"; \
             postHook = old.postHook or \"\" + \"\\nshellHook+=\\\"\\n$ciboxHook\\\"\"; })"
        );

        // Two zigs with their setup hooks can't share a shell. Alone it keeps
        // the hook.
        let mut shell = Shell::new(&["zig_0_17", "pkg-config"]);
        assert_eq!(shell.expr(), "mkShell { packages = [ zig_0_17 pkg-config ]; }");
        shell.base = Some("import ./shell.nix { }".to_string());
        assert_eq!(
            shell.expr(),
            "(import ./shell.nix { }).overrideAttrs (old: { nativeBuildInputs = [ \
             (runCommand \"zig\" { } \"mkdir $out && ln -s ${zig_0_17}/bin $out/bin\") pkg-config \
             ] ++ old.nativeBuildInputs or [ ]; })"
        );
    }

    #[test]
    fn test_a_job_without_a_shell_keeps_its_image() {
        let job = Job::new("a", "A", Stage::Deploy).with_image("archlinux:base-devel");
        assert!(!job.uses_shell());
        assert_eq!(job.image.as_deref(), Some("archlinux:base-devel"));
    }
}
