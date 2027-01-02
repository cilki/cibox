`cibox` is a tool that generates CI/CD configurations for multiple platforms
(GitHub Actions, GitLab CI, CircleCI, Gitea) from detected project
facts. It is built around **rules**: opinionated units of CI configuration
(one per concern, e.g. `rust-test`, `rust-release`, `docker-build`) that are
auto-enabled by detection and individually overridable in `cibox.ron`.

## Architecture

- `cibox/src/detection/` gathers [`ProjectFacts`] infallibly — every gatherer
  runs, unreadable files just mean the fact is absent.
- `cibox/src/rules/` holds the `Rule` trait and one struct per rule. A rule
  `detect`s against the facts and emits jobs in the platform-neutral IR
  (`cibox/src/ir.rs`: `Job`, `Step`). Rules are opinionated; only a few carry
  knobs (e.g. the docker image names). `rules::resolve` combines detection
  with `cibox.ron` overrides (`enabled = override.unwrap_or(detected)`).
- Per-platform backends in `cibox/src/platforms/*/lower.rs` lower the IR.
  Steps are shell commands only — platform idioms (checkout actions, caching,
  artifacts, tag gating, triggers) are owned by the backends. Jobs with
  `tags_only` run on `v*` tags everywhere; GitHub/Gitea put them in a
  separate `release.yml` (see `cibox/src/generator/mod.rs`).
- `cibox/src/config/ron_types.rs` defines the `cibox.ron` schema: delta-only
  rule overrides at the top level, nix-services style
  (`rule_name: (enabled: bool, ...knobs)`), plus the `nix` section, which is
  not a rule and applies to every job's dev shell. The platform is not configured
  there — `config::target_platforms` takes the `--github`/`--gitea`/
  `--gitlab`/`--circleci` flags, else every platform with a cibox-managed
  file on disk (`Platform::managed_paths`), else inference. These types must stay
  hand-written literals — `build.rs` feeds this file to roniker for the RON
  LSP (`cibox lsp`).
- `cibox update` merges into existing files instead of overwriting:
  `generator::plan` lists the managed files and their jobs, and
  `generator::merge_file` rewrites each managed job's own lines in the text
  and takes everything else through a lossless `yaml-edit` syntax tree, so
  user comments and formatting survive — replacing a job on the tree instead
  pulls the blank lines and comment indentation that follow it into the
  value being replaced. Managed jobs (ownership via
  `Rule::owns_job_id`, narrowed by `--rule` through `generator::JobFilter`)
  are conformed, re-added when missing, or pruned when their rule is off;
  everything the user added is preserved. A commented-out managed job stays
  commented but gets its content regenerated ("disabled") —
  `generator::disabled` finds those blocks by uncommenting candidate comment
  runs and parsing them. Missing/empty files and `--force` get the full
  `generator::render_file` output. What happens to each file is decided by
  `generator::pending_updates`, which writes nothing.
- The editor TUI (`cibox/src/editor/`) only ever writes `cibox.ron`, and
  `config::ron_edit` rewrites only the top-level fields an edit changed, so
  the user's comments and layout survive a save. Its
  preview pane diffs `generator::pending_updates` against the files on disk.
  That is the same decision `cibox update` makes, so the preview can't
  drift from the command. Files update would create show as all-added, and
  files it would delete as all-removed; the pane is hidden only when nothing would change. Every preview line records
  the rule whose job it belongs to (via `Rule::owns_job_id`), so the pane
  scrolls to the selected rule's changed job and marks its lines in the
  gutter.

To add a rule:

1. Add a struct + `impl Rule` in the matching `cibox/src/rules/<env>.rs`
   (or a new file), and register it in `resolve()` in `rules/mod.rs`. Give
   its job the tools it runs with `Job::with_shell`, as nixpkgs packages.
2. Add a snake_case field for it to `CiboxConfig` in
   `cibox/src/config/ron_types.rs` (type `RuleToggle`, or a dedicated struct
   if the rule has knobs) and name the field in the `rule_overrides!` list
   below it — the id-keyed accessors are generated from that one list, and a
   rule's kebab-case id is just its field name. A unit test checks that every
   rule has an entry.
3. Give it a doc comment on the `CiboxConfig` field — roniker surfaces it in
   the LSP.

Jobs get their tools from nix. A rule gives its job a dev shell (`ir::Shell`:
nixpkgs packages, variables, a shell hook) and steps that are plain commands.
The backends run such a job in the cibox image (`ir::CIBOX_IMAGE`, built from
`image/`), hand it the shell as a nix expression in `CIBOX_SHELL`, and add
the step that builds it (`cibox-env`). No step installs a tool with apt-get
or downloads a release by hand: cmake, clang-tools, zig, gitleaks, shellcheck,
golangci-lint, gosec, cargo-audit, cargo-hack, blockwatch and ruff are nixpkgs
packages in the shell. `rules::resolve` applies the `nix` section of `cibox.ron`
(extra packages, a base shell, another image) to the jobs of every rule.
See "Dev shells and the cibox image" below.

Three kinds of job have not moved to the cibox image and still run on the
tools of an upstream image (`Job::with_image`, no shell). `aur-release` runs
on `archlinux:base-devel`, because makepkg only exists on Arch.
`android-build` runs on `buildpack-deps:stable` (`DEBIAN_IMAGE`) or, with a
Rust crate to build, on the official rust image, installs a JDK with apt-get,
and installs the Android SDK at job runtime into a cached directory inside
the checkout — it is multiple GB — the same reasoning that relocates
CARGO_HOME into the checkout in the rust rules. Docker jobs need a daemon,
not tools: see "Platform selection and managed files" below. The Linux wheel
job of `python-release` is one of them, and installs Python itself where the
docker host has none.

## Generated pipeline behavior

This is the user-visible contract of the generated pipelines. The README only
gives a high-level overview, so this section is the reference — keep it in
sync with the code.

### Rules and artifacts

Each rule is triggered by detection — a `Cargo.toml` enables the Rust rules, a
`Dockerfile` enables the Docker rules, a publishable package enables its
release rule — and contributes jobs to the generated pipeline. Release rules
run only on `v*` git tags (e.g. `rust-release` runs `cargo publish`,
`aur-release` pushes to the AUR). Build rules compile in release mode on every
push and upload what they produce as CI artifacts: `rust-build` collects the
`cargo build --release` binaries (also from `target/<triple>/release`, where a
`build.target` in `.cargo/config.toml` puts them, and never one an earlier run
left in the cached `target/`), `go-build` the `go install` binaries,
`zig-build` the `zig build --release=safe` install outputs, and `android-build`
the release APK.

In a Cargo workspace, `rust-test`, `rust-clippy` and `rust-doc` cover every
member. A root `Cargo.toml` that is a package too makes cargo leave the others
out, so the jobs pass `--workspace` there. A workspace that sets
`default-members` gets those members only: that is how a project keeps one that
can't build in CI out of the jobs.

`rust-feature-combos` checks a library with each of its features and each pair
of them (`cargo hack --feature-powerset --depth 2`). It doesn't check every
combination, because their number doubles with each feature: `uuid` has 86,000,
but 183 up to pairs.

### Linked blocks

`blockwatch` runs [blockwatch](https://blockwatch.sh) on every push. It checks
the rules a project writes into `<block>` tags in comments, such as two values
that have to match or a list that has to stay sorted. It is detected from a
`blockwatch.toml` at the root or a blockwatch hook in
`.pre-commit-config.yaml`. A project with nothing but tags has to enable it,
because finding them means reading every file. Settings go in
`blockwatch.toml`, not `cibox.ron`.

The `affects` rule (when this block changes, that one has to as well) only
works on a diff, so the job clones the full history and compares the commit
with `CIBOX_DIFF_BASE`, which the backends set (`Job::with_diff_base`):

- GitHub and Gitea: the branch a pull request goes into, or the commit before
  the push.
- GitLab: the merge request's target or else the default branch, and on the
  default branch the commit before the push.
- CircleCI: unset, since it knows neither, so `affects` is not checked there.

When the base isn't in the clone (a force push, say), the job says so and runs
the other checks without a diff.

`check-ai` rules need an API key the job doesn't pass on, and blockwatch fails
without it. A project that has some disables them for now:
`disable = ['check-ai']` in `blockwatch.toml`.

### Submodules

A project with a `.gitmodules` file gets its submodules, nested ones included,
in every job that builds, tests, packages or type-checks it. No platform
fetches them by default. GitHub and Gitea take `submodules: recursive` on the
checkout, GitLab takes the `GIT_SUBMODULE_STRATEGY` variable, and CircleCI, whose
checkout has no such option, gets a "Check out submodules" step.

A submodule's code is another project's, so nothing lints or scans it. The
jobs whose tool walks the tree go without submodules: `python-lint`,
`python-fmt`, `zig-fmt`, `cmake-fmt`, `gitleaks`, `shellcheck` and
`blockwatch`. `node-fmt` and `go-audit` need them, to install the dependencies
and to type-check, and exclude their paths. A path with characters other than
letters, digits and `/._-` can't be excluded. `golangci-lint`, clippy and the
project's own lint script see a submodule as they do on a developer's machine,
and so does `rust-fmt` one that is a member of the workspace.

The clone uses the credentials of the job, which cover the project itself and
public repositories. A private submodule has to be opened to them:

- GitHub: the token can't read another private repository.
- GitLab: the submodule's project has to allow the job token. A submodule on
  the same GitLab is cloned over https even when its url is an SSH one
  (`GIT_SUBMODULE_FORCE_HTTPS`, GitLab Runner 15.11 or later).
- CircleCI: the project's checkout key has to be a user key, since a deploy key
  opens one repository.

### Versions from git tags

A Python project can take its version from the git tags when it is built, with
setuptools-scm, hatch-vcs, versioningit, pbr, versioneer or PDM's `scm` source
among others. GitHub, Gitea and GitLab make a shallow clone by default, which
lacks them, and the project then calls itself something like `0.1.dev1`. pip
replaces it with the release on PyPI if a test requirement needs a newer one,
and the job tests that release. So `python-test` clones the full history of such
a project. It is detected from `[build-system] requires`, `[tool.pdm.version]`
or `setup.py`.

### Python type checks

`python-typecheck` runs mypy or pyright, whichever the project configures:

- mypy: `mypy.ini`, `.mypy.ini`, `[tool.mypy]`, or a `[mypy]` section in
  `setup.cfg`.
- pyright: `pyrightconfig.json` or `[tool.pyright]`.
- Either: the hook published for it (`mirrors-mypy`, `pyright-python`) in
  `.pre-commit-config.yaml`.

With both, it is the one with a hook, then the one listed among the project's
requirements, or else mypy. A project that configures neither gets no job,
since code nobody has type-checked yet would fail on every push.

A project with a hook has it run, with `pre-commit run mypy --all-files`: the
hook names the version, the stubs, the arguments and the files the project
passes with. pre-commit installs all of that apart from the project, which the
job then doesn't install. A hook only in the `manual` or `pre-push` stage is
run in that stage. One with a `language` other than Python, or a
`language_version` that names a release, needs what a developer's machine has
and is ignored, as is a `local` one.

Without a hook, the job runs the checker itself. A checker reports every import
it can't resolve, so the job installs what `python-test` does. It adds the
extra, dependency group, Poetry group or requirements file that lists the
checker, if that is another one: the stubs and plugins are usually there too,
and so is the version. A project that lists the checker nowhere gets the
newest. The project itself is installed with `pip install -e`, because
setuptools leaves a copy of it in `build/` otherwise and mypy fails on a module
it finds twice.

mypy gets the targets its configuration names (`files`, `packages` or
`modules`), or `.` without any. Submodules are checked like the rest of the
tree unless the project's configuration excludes them.

### TypeScript type checks

`node-typecheck` runs the package.json script for it: `typecheck`,
`type-check`, `check-types`, `types:check`, `check:types`, or a `check` that
runs `svelte-check`. The script knows what `tsc` alone doesn't: `.svelte` and
`.astro` files, or the packages of a monorepo.

Without one, a project with a `tsconfig.json` and a `typescript` dependency is
checked with `tsc --noEmit`, or with `vue-tsc` if it depends on that. A
`tsconfig.json` with nothing but `references`, as new Vite and Vue projects
have, needs `--build` instead: `tsc` checks no files there otherwise, and
succeeds.

### Tests in a browser

`node-test` gives the test script the browsers it runs, which a container
lacks. They are only for a project that needs them, as they take a minute to
install: one that depends on `playwright`, `playwright-chromium`,
`@vitest/browser-playwright` or `puppeteer`, or whose `test` script gets to
`playwright test`, `karma` or `web-test-runner`. "Gets to" follows the
package.json scripts it calls. Only the root package.json counts, not those of
a monorepo's packages.

- Playwright starts nothing but the builds made for its own version, so an
  "Install browsers" step downloads them with the project's `playwright
  install`. nix-ld starts them, with the libraries the dev shell adds to
  `NIX_LD_LIBRARY_PATH`. The step is skipped when the project's own dev shell
  sets `PLAYWRIGHT_BROWSERS_PATH`.
- It installs Chromium and Firefox, not WebKit, which needs the library
  versions of one Ubuntu release. A project that tests in WebKit by default
  fails with "Executable doesn't exist". Its `test` script has to leave that
  browser out.
- Firefox refuses to run as root when `$HOME` belongs to someone else, as it
  does in a job container on GitHub, so the step makes root its owner.
- karma, Puppeteer and Web Test Runner get Chromium from nixpkgs, through
  `CHROME_BIN`, `CHROME_PATH` and `PUPPETEER_EXECUTABLE_PATH`. It is the newest
  one, not the one a version of Puppeteer names. It runs without its sandbox,
  which doesn't start as root.
- Browsers run headless: there is no display. Cypress gets nothing.

### Prettier

`node-fmt` runs `prettier --check` on the files the project itself formats. It
takes them, and options like `--ignore-path`, from a package.json script that
runs `prettier` and has `check`, `fmt`, `format`, `lint` or `prett` in its name.
A script that checks (`--check`, `--list-different`) wins over one that
rewrites. Without such a script, or when its command uses shell syntax such as
a variable or a pipe, the job checks every file.

It doesn't run the script itself, because the job leaves out files the script
knows nothing about: the pipelines cibox writes, pnpm's lockfile and the
submodules.

### PyPI releases

`python-release` builds a pure Python package with `python -m build` and
uploads the wheel and the source distribution. A package with a compiled
extension module needs a wheel per platform, and PyPI refuses the one that
command makes on Linux. Such a package is detected from `[build-system]
requires` (maturin, setuptools-rust, Cython, cffi, pybind11, nanobind,
scikit-build, meson-python), from `ext_modules` and the like in `setup.py`,
from `[tool.setuptools] ext-modules`, or from a `[tool.cibuildwheel]` table.
[cibuildwheel](https://cibuildwheel.pypa.io) builds its wheels:

| Job                      | Wheels                                    | Platforms   |
| ------------------------ | ----------------------------------------- | ----------- |
| `python-release-linux`   | manylinux and musllinux, x86_64 and arm64 | all         |
| `python-release-macos`   | x86_64 and arm64                          | GitHub only |
| `python-release-windows` | AMD64                                     | GitHub only |

Only GitHub brings macOS and Windows runners. On the other platforms those
jobs are left out (`Job::hosted_only`), and users of these systems compile the
source distribution.

Each job uploads its own wheels, and `python-release` uploads the source
distribution when all of them are done. Until then pip gives a user whose
wheel is missing the previous release, instead of compiling the new one. If a
job fails, some wheels of the release are out already. Running it again
completes the release, since files that are on PyPI are skipped.

`[tool.cibuildwheel]` in `pyproject.toml` configures the builds: Python
versions to skip, libraries to install in the container, tests to run. The
jobs set two options themselves, `archs` and, for a Rust extension on Linux, a
`before-all` that installs Rust, and neither when the project sets it. A
project with a `before-all` of its own installs Rust there.

The Linux job is a docker job, so it needs what those need on each platform
(see "Platform selection and managed files"), and builds arm64 under
emulation. That is slow: a large project can take hours, and the jobs time out
after six. `archs` or `skip` shortens it.

### VHS recordings

`vhs` records the project's [VHS](https://github.com/charmbracelet/vhs) tapes
on `v*` tags and commits the results to the default branch. It is detected for
a project that has a `.tape` file with an `Output` line and something the job
can build: whatever `rust-build`, `go-build` or `zig-build` detects, or a
Python package. Other projects have to enable it, because a tape that can't
find the software records "command not found" and succeeds. A tape should say
`Require <program>`, which fails the job instead.

The job runs the build rules' own steps (`pip install .` for Python, or
`uv sync` where `python-test` uses it), puts the
executables on PATH and runs `vhs` on each tape from the root of the
repository, so `Output` paths are relative to that. Tapes without an `Output`
are skipped: they hold settings for others to `Source`. The GIF, WebM and MP4
files the tapes name are committed, except those the project ignores.

It runs on tags and not on every push because two recordings of one tape are
never the same file. VHS captures frames on a timer, so every push would be
answered with a commit, whether the software's output changed or not.

The commit goes on top of the default branch as it is by then, not on the tag,
and contains nothing but the recordings. A tag that isn't part of the default
branch (a fix for an older release) commits nothing. The push needs write
access, which each platform grants its own way:

- GitHub and Gitea: the job asks for `contents: write`. A branch protection
  rule on the default branch has to let the workflow's token through.
- GitLab: the project has to allow job tokens to push (Settings > CI/CD > Job
  token permissions). That needs GitLab 18.4 or later, or 17.2 with the
  `allow_push_repository_for_job_token` feature flag.
- CircleCI: the project's checkout key has to be one with write access. The
  deploy key CircleCI creates is read-only.

### Platform selection and managed files

With no configuration at all, detection picks the rules and the target
platform is inferred from existing CI configuration, then from the git
remote's host, falling back to GitHub Actions. After that, a plain
`cibox update` refreshes every platform that has a cibox-managed file on disk,
and creates nothing for the others. `--github`, `--gitea`, `--gitlab` and
`--circleci` choose the platforms explicitly, in any combination. The platform
is never part of `cibox.ron`.

| Platform       | Files                                                       |
| -------------- | ----------------------------------------------------------- |
| GitHub Actions | `.github/workflows/ci.yml`, `.github/workflows/release.yml` |
| Gitea Actions  | `.gitea/workflows/ci.yml`, `.gitea/workflows/release.yml`   |
| GitLab CI      | `.gitlab-ci.yml`                                            |
| CircleCI       | `.circleci/config.yml`                                      |

Gitea Actions reads the GitHub Actions workflow format, so the two get the
same jobs: a job with a dev shell is identical on both. A job that still runs
on an upstream image (`android-build`, `aur-release`) differs in one step.
Gitea's act_runner runs JavaScript actions (`actions/checkout`,
`actions/cache`, `actions/upload-artifact`) with the `node` of the job
container. GitHub's runner brings its own node, but those images have none,
so a Gitea job would fail at the checkout with `exec: "node": executable file
not found in $PATH`. Such a job therefore starts with a "Set up Node" step,
which installs the latest Node.js LTS from nodejs.org, checked against the
release's SHASUMS256.txt. The cibox image ships node, so jobs with a dev
shell don't get the step, and neither do jobs on the runner host.

Docker jobs differ on Gitea too. act_runner runs even a "host" job inside a
job container, built from whatever image the runner's label names, so the
`docker` there may be missing, may be podman, or may reach the runner host's
own daemon through the socket act_runner mounts in by default. Every Linux
docker job on Gitea therefore runs in `docker:dind`, privileged, and starts a
Docker daemon of its own, so it gets the same docker and buildx as every other
platform and never builds or pushes through the host's daemon. Two steps come
before the checkout:

- "Set up job tools" installs `git` and `nodejs` with `apk`, since the image is
  Alpine and the glibc Node.js the "Set up Node" step downloads wouldn't run
  there. The image has no bash, so act_runner runs every step with `sh`.
- "Start Docker" starts `dockerd` on `/var/run/cibox-docker.sock`, not the
  default `/var/run/docker.sock` where the host's socket may be mounted, and
  exports `DOCKER_HOST` through `$GITHUB_ENV`. act_runner replaces the image's
  entrypoint with `sleep`, so the image's own `dind` setup script never runs,
  and the step does its cgroup part itself. On cgroup v2, the root of the
  container's cgroup namespace holds every process and delegates no
  controllers, and the kernel won't let it delegate any while it holds
  processes. Without them dockerd's containers fail to start with errors like
  "controller `pids` is not available". The step moves every process into a
  leaf `init` cgroup and then enables all of the root's controllers for its
  children. It waits up to a minute for the daemon, and fails with the daemon's
  log if it doesn't answer.

act_runner drops a workflow's `--privileged` unless its config sets
`container.privileged: true`, so Gitea docker jobs need a runner configured
that way. Each job starts with an empty `/var/lib/docker` (a volume the image
declares), so nothing is cached between docker jobs.

### Dev shells and the cibox image

Every job except the docker jobs, the wheel jobs of `python-release`,
`android-build` and `aur-release` runs in
the cibox image and takes its tools from a nix dev shell, on every platform:

```yaml
rust-clippy:
  runs-on: ubuntu-latest
  container: cilki/cibox:1
  defaults:
    run:
      shell: bash
  env:
    CIBOX_SHELL: mkShell { packages = [ rustup pkg-config ]; hardeningDisable = [ "fortify" ]; CIBOX_RUST_TOOLCHAIN = "stable"; }
  steps:
  - uses: actions/checkout@v4
  - name: Set up environment
    run: cibox-env
  - name: Install Rust
    run: rustup set profile minimal && rustup default "$CIBOX_RUST_TOOLCHAIN" && rustup component add clippy
  - name: Run clippy
    run: cargo clippy --all-features -- -D warnings
```

`CIBOX_SHELL` is a nix expression, evaluated with nixpkgs in scope.
`cibox-env` (a script in the image) builds it and writes its environment to a
file bash loads at the start of every later step, through `BASH_ENV`. That is
how the steps end up inside the shell, and each platform gets there its own
way:

- GitHub and Gitea: the image points `BASH_ENV` at the file. The job sets
  `defaults.run.shell: bash`, because a step in a job container runs under
  `sh` otherwise, which never reads it.
- GitLab: the script starts with `cibox-env` and `. "$BASH_ENV"`, since the
  whole script is one bash process. `$` in the expression is written `$$`,
  which is GitLab's escape in a variable's value.
- CircleCI: the job has a `BASH_ENV` file of its own, to which `cibox-env`
  adds the shell. `<<` in the expression is escaped as `\<<`.

The shell hook runs at the start of every step, so one that exits or replaces
the shell (`exec zsh`) would end each step before its first command, and the
job would pass without having run anything. `cibox-env` fails on such a hook.
A project keeps it for its developers by guarding it:
`case $- in *i*) exec zsh ;; esac`.

The step runs after the checkout, because a shell may read files from the
repository. A matrix job keeps one image and gives each leg its own shell
(`${{ matrix.shell }}`, the `CIBOX_SHELL` matrix variable on GitLab, a
`shell` parameter on CircleCI).

The image (`image/` in this repository) is `nixos/nix` plus what a runner
needs from a job container: node for act_runner's JavaScript actions,
`/bin/sleep` (act_runner starts the container with it) and `/bin/bash`, and
nix-ld, a loader for binaries that weren't built by nix (the node GitHub's
runner mounts in, the toolchains rustup downloads, prebuilt executables from
PyPI and npm). The nixpkgs every shell is evaluated against is baked into the
image when it is built, so rebuilding the image is what moves the toolchains
forward. The tag in a generated pipeline (`cilki/cibox:1`) is the version of
this contract, not of the image's contents.

What the shells hold:

- Rust jobs get `rustup`, not a rustc from nixpkgs, which lags stable. The
  "Install Rust" step makes the shell's toolchain rustup's default. It is a
  default, not an override, so a project's `rust-toolchain.toml` still wins.
  Three jobs override a channel pinned there (`rustup override set`), because
  they name a toolchain of their own: `rust-test` with `versions` configured,
  and, unless the pinned one is a nightly, `rust-doc` and `rust-fmt` when they
  need a nightly. `rust-doc` always does. `rust-fmt` does when the project's
  `rustfmt.toml` sets an option that isn't stable (`imports_granularity`,
  `wrap_comments`): a stable rustfmt ignores it with a warning and then rejects
  code a nightly one formatted. A project that pins a release (`1.88`, not
  `stable`) is formatted with that release all the same.
- Rust jobs and `cmake-test` turn off one of nixpkgs' hardening flags,
  `fortify`. Its compilers define `_FORTIFY_SOURCE` and pass `-O2` by
  themselves, and glibc warns about the macro in a debug build that asks for
  `-O0`. With `-Werror` the warning fails the build, or a configure script's
  probes (jemalloc's). A debug build that names no level would get `-O2`.
  `cmake-build` compiles in release mode and keeps the flag.
- Python jobs that install with pip get the interpreter and a shell hook
  that creates and activates a virtualenv in `$HOME`, because pip can't
  install into the read-only nix store. The hook also takes the nix store's
  entries off `PYTHONPATH`: nixpkgs lists the Python packages of the project's
  own shell there, and pip would take them for installed. The ruff jobs get
  `ruff` alone.
- Rust and Python meet in extension modules. Every Rust job that compiles
  the project gets the Python jobs' interpreter when Cargo.lock or the root
  manifest names pyo3, whose build script looks for one. A package built with
  maturin or setuptools-rust gets `rustup` and the "Install Rust" step in
  `python-test`, `python-typecheck`, `python-release` and `vhs`.
- `python-test` installs a package with a compiled extension, in any language,
  with `pip install -e`, because pytest may import the package from the
  checkout, where a plain install leaves no compiled module. One built with
  meson-python is compiled again whenever it is imported, so its build
  requirements are installed first and pip builds with those
  (`--no-build-isolation`), not in an environment it deletes afterwards.
- A project with a `uv.lock` also gets `uv`, and `python-test`,
  `python-typecheck` and `vhs` install it with `uv sync`, at the versions the
  lockfile pins. pip would install the newest ones, and a release of mypy or
  pytest could then fail the job without a change to the project. The same goes
  for a project whose `[tool.uv]` has a `workspace` (every member is
  installed), `sources` or an `index`, locked or not: pip doesn't read those
  settings and would look for each dependency on PyPI. A meson-python project
  is installed with pip unless it has one of the three.
- Jobs that install with pip or run on `bun` also get libstdc++ and zlib on
  `LD_LIBRARY_PATH`. Prebuilt wheels (numpy) and Node-API addons (sharp)
  expect the system to have them, and nix-ld doesn't cover a library loaded
  into a nixpkgs interpreter. Node.js links libstdc++ itself.
- `python-typecheck` gets `nodejs` when it runs pyright, whose PyPI package is
  a wrapper around the Node.js program. Older versions fetch that with npm,
  which the image's own node comes without.
- Node jobs get `nodejs_N`, or `bun`. yarn and pnpm come from corepack,
  enabled into a directory in `$HOME` that the shell hook puts on PATH. It
  runs the version package.json names (`packageManager`), or else the newest,
  except that a pnpm lockfile the newest can't read gets the major that can:
  pnpm 7 for format 5.x, pnpm 8 for 6.x.
- Node jobs also get `python3` when the install may compile a native addon,
  because node-gyp is written in Python: there is a `binding.gyp`, or
  package.json or the lockfile names a package addons are built with
  (`node-gyp`, `node-gyp-build`, `node-addon-api`, `nan`, `prebuild-install`).
- The `vhs` job, and `node-test` when it runs a browser, get fonts through
  `FONTCONFIG_FILE`, since the image has none: JetBrains Mono, VHS's default,
  DejaVu, and Liberation, which has the metrics of Arial. A tape that sets
  another `FontFamily` is drawn in one of these.
- The default Python and Node.js follow the project (`requires-python`,
  setup.cfg's `python_requires`, `.python-version`, `engines.node`, `.nvmrc`,
  `.node-version`) among the
  releases cibox lists: Python 3.11 to 3.14 and Node.js 22, 24 and 26. zig follows
  `.minimum_zig_version` in `build.zig.zon` (`zig_0_15` for 0.15.x), since
  build.zig's API breaks between minors, and is nixpkgs' newest otherwise.

The `versions` knob of the test rules names toolchains the same way:
`rust_test` takes what rustup installs ("stable", "beta", "nightly",
"x.y[.z]"), `python_test` "3.x", `go_test` "1.x" and `node_test` a major
version, each of which becomes a nixpkgs attribute (`python313`, `go_1_26`,
`nodejs_22`). `cibox validate` checks the shape only. Whether nixpkgs still
carries a release is settled when the job builds its shell, where a missing
one fails naming the attribute. Image tags (`3.13-slim`) are rejected.

The `nix` section of `cibox.ron` applies to every dev shell:

```ron
(
    nix: (
        packages: ["openssl", "protobuf"],
        // shell: "import ./nix/ci.nix { }",
        // image: "registry.example.com/mirror/cibox:1",
    ),
)
```

`packages` adds nixpkgs attributes to every shell: the native libraries a
build links against, since a shell holds nothing beyond a C toolchain that
its job didn't name. With them comes `pkg-config`, in every job but the
`Job::source_only` ones: many builds look a library up with it and fail
without the command. `shell` is a dev shell of the project's own, as a nix
expression, that every job builds on, in place of the detected one (see
below). `image` replaces the cibox image with a mirror or a build of one's
own, and may pin it to a digest
(`cilki/cibox:1@sha256:<64 hex digits>`), which every platform pulls by.
Unlike the docker rules' `images`, which are build targets, it is never
passed to `docker build -t`. `cibox validate` rejects a package
that isn't a dotted nix identifier and a shell containing `${{`, which GitHub
and Gitea would evaluate as a workflow expression.

#### The project's own dev shell

A project with a `shell.nix` at its root, or else a `flake.nix` that mentions
`devShells`, says there what it takes to build it, so its jobs run in that
shell without any configuration. The jobs that only read the source are left
out (`Job::source_only`): `rust-fmt`, `rust-audit`, `python-lint`,
`python-fmt`, `zig-fmt`, `cmake-fmt`, `gitleaks`, `shellcheck` and
`blockwatch`. They would download the whole shell for nothing. `nix.shell`
replaces the detected shell and goes to every job, those included;
`shell: "mkShell { }"` therefore turns the detection off.

The job's shell is the project's with `overrideAttrs` applied:

```nix
(let shell = lib.toFunction (import ./shell.nix) { }; in shell.default or shell).overrideAttrs (old: {
  nativeBuildInputs = [ rustup pkg-config ] ++ old.nativeBuildInputs or [ ];
  hardeningDisable = [ "fortify" ] ++ old.hardeningDisable or [ ];
  CIBOX_RUST_TOOLCHAIN = "stable";
})
```

- The project's packages, variables and shell hook all apply. The job's hook
  runs after the project's. It is added through `postHook`, not as a
  `shellHook` attribute, which would turn off the hook that a package like
  `venvShellHook` installs when the shell has none.
- The job's tools come first on PATH, so a `cargo` or `python` in the project's
  shell doesn't replace the one the job was generated for (stable, the MSRV,
  a leg of `versions`). zig goes in without its setup hook: the hook declares
  readonly variables, so a shell with a second zig would fail to build.
- The C compiler is the project's. A `mkShellNoCC` shell has none, and a job
  that links needs `nix.packages: ["gcc"]` then.
- The shell has to be a derivation with `overrideAttrs`, which everything made
  by `mkShell` or `mkDerivation` is. A `shell.nix` may also return a set with
  the shell as `default`, as one that wraps a flake with
  [flake-compat](https://github.com/edolstra/flake-compat) does. The project's
  nixpkgs is whichever the file names; `<nixpkgs>` is the image's.
- A flake without a default dev shell for the runner's system adds nothing.

### Merging on `cibox update`

Merging happens on a lossless YAML tree, so user comments, formatting, and key
order survive. Update conforms the jobs cibox manages to its current output,
re-adds managed jobs that are missing, removes managed jobs whose rule is
disabled, and leaves everything else alone: user-added jobs are kept
untouched. `--force` rewrites the files from scratch instead.

To keep a managed job out of the pipeline without losing it, the user comments
its block out. `update` leaves the block commented but keeps regenerating its
content (reported as "disabled"), so uncommenting it later gives a current
job, not a stale one. Disabling the rule in `cibox.ron` removes the job,
commented or not.

`--rule <RULE>` (repeatable) touches only the named rules' jobs; every other
job, cibox-managed or not, is left exactly as it is:

```
$ cibox update --rule rust-test --rule rust-fmt
```

Turning every rule off (or deleting whatever the last rule detected on) prunes
all of cibox's jobs, so `cibox update` is also how a user hands a pipeline back
to themselves. A file that would be left with no jobs at all is deleted, since
every platform rejects an empty pipeline. A job the user keeps in the file
(their own, or a managed one they commented out) keeps the file, and so does a
GitLab `include:` or a CircleCI workflow entry cibox doesn't manage (an orb's
job), since those can supply jobs the file doesn't list.

### Superseded runs

A run for a commit that a newer push has already replaced reports on something
nobody will merge, so the generated pipelines let the newer run cancel it. Two
kinds of run are never cancelled. Runs on the default branch aren't, so every
commit there keeps a result of its own. Release runs aren't, because a
half-finished `cargo publish` or `docker push` is worse than a slow one.

On GitHub and Gitea, `ci.yml` carries a workflow-level `concurrency` block and
`release.yml` has none:

```yaml
concurrency:
  group: ${{ github.workflow }}-${{ github.event.pull_request.number || github.run_id }}
  cancel-in-progress: true
```

The runs of one pull request share a group, so a push to the pull request
cancels the run before it. Any other run has no pull request number and falls
through to its own run id, a group nothing else is ever in. Grouping on
`github.ref` and switching `cancel-in-progress` off for pushes would not keep
the default branch's runs: a group holds one running and one pending run, so a
third push evicts the second one's. Gitea reads the key from 1.26 on. Older
versions ignore it and cancel superseded push and pull request runs by
themselves, on every branch. So does 1.26.0 in effect: it evaluates the group
before the run has an id, which puts every push in one group (fixed in 1.26.1).

On GitLab, every job except the release jobs is `interruptible: true`, and the
pipeline gets a `workflow:` block:

```yaml
workflow:
  auto_cancel:
    on_new_commit: interruptible
  rules:
  - if: $CI_COMMIT_TAG || $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH
    auto_cancel:
      on_new_commit: none
  - when: always
```

GitLab's "Auto-cancel redundant pipelines" project setting is on by default, but
it leaves a pipeline alone once a job that isn't marked interruptible has
started, and by default no job is marked.
`on_new_commit: interruptible` cancels exactly the marked jobs, so a job the
user added keeps running, and doesn't stop cibox's jobs from being cancelled
either. The first rule exempts tag pipelines and the default branch. The second
keeps `workflow:rules` from dropping every other pipeline, since a pipeline
that matches no rule isn't created. `workflow:auto_cancel` needs GitLab 16.9 or
later (16.8 with the `ci_workflow_auto_cancel_on_new_commit` feature flag).

`cibox update` scaffolds `concurrency` and `workflow` only into a file that has
no such key, like `permissions`, and never into a file it is pruning its last
job from. A user turns the cancelling off by editing the block, not by deleting
it: `cancel-in-progress: false` on GitHub and Gitea, `on_new_commit: none` on
GitLab. A GitLab pipeline that already has a `workflow:` of its own keeps it
untouched, because cibox can't add its rules to the user's without changing
which pipelines they create. There the jobs are still marked interruptible, and
GitLab's default applies: a newer commit cancels the pipeline on any branch,
unless a job that isn't interruptible has started.

CircleCI has nothing to generate. "Auto-cancel redundant workflows" is a project
setting (Project Settings > Advanced), not something `.circleci/config.yml` can
say.

### Token permissions

GitHub and Gitea workflows are generated with `permissions: contents: read`, so
the ambient CI token can check out the code and nothing else — without that key
the token inherits the repository or organization default, which can be
write-all. Jobs that genuinely need more ask for it individually:
`docker-release` adds `packages: write` when the image lives on `ghcr.io`, and
`vhs` asks for `contents: write` to commit its recordings.
`cibox update` only scaffolds the block into a workflow that has none, so a
user who widens the token keeps their version.

The generated checkout also passes `persist-credentials: false`. By default
`actions/checkout` writes the token into `.git/config` as an auth header, where
every later step can read it — including build scripts and test suites running
third-party code. Only one kind of step talks to the remote after the clone
(`Step::Push`, in the `vhs` job), and it gets the token in its own environment,
so the credential is dropped.

### Where credentials come from

On GitHub and Gitea, a credential is read from repository Secrets and only from
there: `DOCKER_PASSWORD`, `CARGO_REGISTRY_TOKEN`, `TWINE_PASSWORD` and
`AUR_SSH_PRIVATE_KEY` lower to `NAME: ${{ secrets.NAME }}`. A Variable is not a
quieter Secret — its value is displayed in the settings UI, handed back in
plaintext by the variables API and never masked in a log — so cibox offers no
`|| vars.NAME` fallback for a credential, which would amount to saying that
keeping a publish token there is fine. Values that aren't sensitive do get the
choice: `DOCKER_USERNAME` lowers to
`${{ secrets.DOCKER_USERNAME || vars.DOCKER_USERNAME }}` and can live in either
store. GitLab and CircleCI read both kinds from project CI variables, which the
`# Required CI variables:` header at the top of the generated file lists.

### `cibox.ron` semantics

Omitted rules follow detection; an omitted `enabled` leaves detection in charge
while still applying the knobs.

### Docker rules

`images` is what the docker rules build: either one image name, built from the
Dockerfile's last stage without `--target`, or a map from stage to image name
(see below). It applies to both docker rules whichever one sets it, and
`docker_build` wins when both do.

An image name has to be a valid docker reference, because it ends up as a literal
argument to `docker build -t`: lowercase alphanumerics separated by `.`, `-` or
`_`, optionally prefixed with a registry host and suffixed with a `:tag`.
Anything else is rejected by `cibox validate`. The default is derived from the
git remote (or the directory name) and normalized to fit, so a `Fossable/CiBox`
remote becomes `fossable/cibox`. The derived name is pushed to Docker Hub, which
only has `namespace/repository`, so a GitLab subgroup remote like
`group/subgroup/app` becomes `group/app`; setting `images` pushes elsewhere.

Detection leaves both rules off when the Dockerfile copies a file that a
checkout doesn't have. Many release tools build the binary first and only then
run docker (goreleaser with `COPY glow /usr/local/bin/glow`, a Makefile with
`COPY .build/${OS}-${ARCH}/prometheus ...`), so `docker build` would fail on
every push. `cibox detect` names the file. It is one that isn't there, or one
git ignores and doesn't track, among those the last stage is built from, with
the `ARG` defaults filled in for linux/amd64. A wildcard never counts, because
docker accepts one that matches nothing (`yarn.lock*`). `enabled: true` turns a
rule on regardless, and so does an `images` map (see below), whose stages aren't
checked.

`docker-release` pushes the image under two tags of its own: `latest` and the
name of the git tag that triggered the release. An image name that already
carries a `:tag` keeps it as a prefix on both — `example/app:edge` releases as
`example/app:edge-latest` and `example/app:edge-1.2.3` — since
`example/app:edge:latest` is not a reference docker would accept.

The registry is inferred from the image name. `docker-release` logs in to
`ghcr.io` with `GITHUB_TOKEN`, and everywhere else — the host prefix if the name
has one, Docker Hub otherwise — with the `DOCKER_USERNAME` and `DOCKER_PASSWORD`
secrets. If the credentials aren't configured in CI, the login is skipped, for
registries that don't require any. The `ghcr.io` user name is the runner's
`GITHUB_ACTOR` on GitHub and Gitea; GitLab and CircleCI have none, so there it
is the image's owner (`example` for `ghcr.io/example/app`), and `GITHUB_TOKEN`
is a personal access token the user adds as a project CI variable.

`sync_readme` additionally pushes `README.md` to the Docker Hub repository
description of every image once it is released, reusing the same two secrets.
It is Docker Hub only — `ghcr.io` has no description API — and like the login it
is skipped when the credentials aren't configured or there is no `README.md`.

#### Several images from one Dockerfile

As a map, `images` builds one image per named stage:

```ron
(
    docker_build: (
        images: {
            "server": "example/server",
            "worker": "example/worker",
        },
    ),
)
```

The map is the whole list: neither the last stage nor the derived name is built
unless it is in there. To build the last stage beside others, it needs a name of
its own (`FROM ... AS app`). Stages are never detected: a `test` stage looks no
different from an image, and a wrong guess would publish it.

Every image is a step of the same job, not a job of its own, because such a
Dockerfile usually shares an expensive build stage: within a job the later
builds take it from the layer cache. The plain build pushes nothing until every
image has built. A buildx build pushes each image as it finishes, so a failure
can leave the earlier ones released; running the job again pushes them all.

`cibox validate` checks the stage and image names, and rejects an empty map and
two stages with one name. It also rejects images on different registries, since
the job has the credentials for one. The editor takes the map as `stage=image`
pairs separated by commas, and undoes an edit it can't read or `cibox validate`
would reject, saying why.

#### Multi-arch images

`docker-release` builds a multi-arch image for `linux/amd64` and `linux/arm64`
by default. `platforms` picks the targets, written as
`docker buildx build --platform` takes them:

```ron
(
    docker_release: (
        images: "ghcr.io/example/app",
        platforms: ["linux/amd64", "linux/arm64", "linux/arm/v7", "linux/s390x"],
    ),
)
```

Any `linux/<arch>` or `linux/<arch>/<variant>` is accepted. `cibox validate`
checks the format, not a list of architectures, so whether one is supported is
up to buildx. The list keeps the order it was written in, with duplicates
dropped. `platforms: []` goes back to a plain `docker build` + `docker push`
for the runner's own architecture (the editor's platforms row takes `host` for
that). Linux targets build together in one `docker buildx` job, with QEMU set
up when any architecture other than amd64 is involved — which the default
always does, and which needs privileged containers on GitLab and CircleCI.
`windows/amd64` is the one Windows platform: it can't be emulated, so it gets
its own job on a
Windows runner — that means GitHub Actions or Gitea Actions only (GitLab and
CircleCI refuse to generate), and the same Dockerfile has to work from a
Windows base image. Mixing Linux and Windows targets emits three jobs: the
two per-OS builds push staging tags (`:linux` and `:windows-amd64`, or
`:<tag>-linux` and `:<tag>-windows-amd64` when the image name carries a tag of
its own) and a third merges them into one multi-platform manifest under the
release tags.

### AUR publishing

`aur-release` publishes packages to the [AUR](https://aur.archlinux.org) when a
version tag is pushed. It is off by default — the AUR repo, not the project,
holds the PKGBUILD, so there is nothing to detect — and enabled in `cibox.ron`:

```ron
(
    aur_release: (enabled: true),

    // Or, for more than one package per repository:
    // aur_release: (enabled: true, packages: ["app", "app-extras"]),
)
```

`packages` defaults to a single package named after the git remote's repository.
Each name becomes one release job that clones
`ssh://aur@aur.archlinux.org/<name>.git`, sets `pkgver` from the tag (with the
leading `v` stripped) and resets `pkgrel`, refreshes the checksums with
`updpkgsums`, test-builds the package with `makepkg` and lints it with `namcap`,
regenerates `.SRCINFO`, and pushes. A broken PKGBUILD therefore fails the job
instead of reaching the AUR. Because `updpkgsums` downloads the sources, the
PKGBUILD's `source` URL has to be live when the tag is pushed — tag-derived
archive URLs (codeload, GitLab archives) are, manually-uploaded release assets
may not be yet.

Names must be valid AUR package names — lowercase alphanumerics and `@._+-`, not
starting with `-` or `.` — which `cibox validate` checks.

The job authenticates with the `AUR_SSH_PRIVATE_KEY` secret. The user generates
a dedicated key with `ssh-keygen -t ed25519`, adds the public half to their AUR
account, and stores the private half as a Secret (GitHub/Gitea) or a project CI
variable (GitLab/CircleCI). On GitLab it must be type Variable with variable
expansion turned off — the value is multi-line, which rules out masking, and
type File would hand the job a path instead of the key.

## TO-DO

- Move the last jobs onto the cibox image, so that it is the only image a
  generated pipeline names. None of these can be tried without a real
  runner: write the job by hand first, in a manually triggered workflow, and
  only then change the rule.
  - Docker jobs. On Gitea the job container becomes the cibox image, run
    privileged, with `docker` from nixpkgs (dockerd, the CLI and buildx) in
    its shell; the "Start Docker" step stays and "Set up job tools" goes,
    since the image has git and node. The image already declares
    `/var/lib/docker` a volume for this. On GitLab and CircleCI the job image
    becomes the cibox image with the docker CLI; GitLab keeps `docker:dind`
    as the service and has to set `DOCKER_HOST`, `DOCKER_TLS_VERIFY` and
    `DOCKER_CERT_PATH` itself, which the `docker` image's entrypoint does
    today. GitHub stays on the host runner and the Windows job on a Windows
    one.
  - `android-build`. The JDK comes from nixpkgs; sdkmanager, Gradle's aapt2
    and the NDK are prebuilt binaries that should start through the image's
    nix-ld. The `apt_packages` knob goes, in favor of `nix.packages`.
  - `aur-release`. nixpkgs has `pacman` (so makepkg) but neither `namcap`
    nor `pacman-contrib`, and `makepkg -s` can't install build dependencies
    outside Arch. The job keeps setting pkgver, refreshes the checksums with
    `makepkg -g`, regenerates .SRCINFO and pushes; the test build and the
    lint are dropped, which is agreed, and the AUR section above has to say
    so. makepkg still refuses to run as root, so the build user stays:
    check that `useradd` works in the image.
  - Once all three have moved: delete `Job::with_image`, `DEBIAN_IMAGE`, the
    rust `toolchain_image` and the Gitea "Set up Node" step with its tests.
- Publish the cibox image from CI: build `image/`, push it as `cilki/cibox:1`,
  and rebuild it weekly so the baked nixpkgs moves forward. It is pushed by
  hand so far, for amd64 only.
- Get blockwatch into nixpkgs and rebuild the image from a nixos-unstable that
  has it. The package is only in the cilki/nixpkgs fork so far, and until then
  the `blockwatch` job fails when it builds its shell.
- Run the generated jobs on real runners. On GitHub and Gitea, hand-written
  jobs of the same shape have run in the image, but not the generated ones.
  On GitLab and CircleCI nothing has: the dev shell lowering there is covered
  by unit tests and by running the scripts locally.
- Runtimes nixpkgs has dropped (Python before 3.11, Node.js before 22) could
  come from an older, frozen nixpkgs channel. Today a project pinned to one
  gets the default and fails at install.
- A GitLab matrix leg is named after its variables, so the leg of a
  `versions` matrix shows the whole `CIBOX_SHELL` expression in its name.
- The editor has no rows for the `nix` section; it keeps what cibox.ron says.
- Write skill so agents can use cibox
- Add rules for agent harnesses
  - Cleanup TODOs
  - Run tests
  - Bump dependencies
  - mutation tests
  - benchmarks
- `go-release` (goreleaser) and multi-crate workspace publishing
