use crate::config::docker_platform;
use crate::config::ron_edit::update_document;
use crate::config::{serialize_config, target_platforms, CiboxConfig, DockerImages};
use crate::detection::ProjectFacts;
use crate::editor::ui::PreviewDiff;
use crate::error::Result;
use crate::generator::JobFilter;
use crate::rules::{clean_list, resolve, ResolvedRule};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

pub use crate::config::Platform;

/// The toolchain a test rule runs on when no versions are configured, which
/// can depend on the project (python-test follows `requires-python`,
/// node-test follows `engines.node` and the package manager)
type DefaultToolchain = fn(&ProjectFacts) -> &'static str;

/// Test rules with a versions knob, and the default toolchain shown when
/// unset: a rustup toolchain for rust-test, a nixpkgs package for the others
const VERSIONED_RULES: [(&str, DefaultToolchain); 4] = [
    ("rust-test", |_| crate::rules::rust::DEFAULT_TOOLCHAIN),
    ("python-test", crate::rules::python::package),
    ("go-test", |_| crate::rules::go::PACKAGE),
    ("node-test", crate::rules::node::default_package),
];

/// A rule line in the checklist
#[derive(Debug, Clone)]
pub struct RuleRow {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub detected: bool,
    pub enabled: bool,
    /// Whether this rule has config options to expand
    pub expandable: bool,
    pub expanded: bool,
}

/// One row in the rules panel: a rule, or one config option of an expanded rule
#[derive(Debug, Clone)]
pub enum Row {
    Rule(RuleRow),
    /// One of the string knobs, with the value it currently shows
    TextKnob {
        knob: TextKnob,
        /// The cibox.ron override, if any
        override_value: Option<String>,
        /// The value in effect (facts-derived default when not overridden)
        effective: String,
    },
    /// A checkbox for one of the boolean knobs
    Checkbox {
        knob: Checkbox,
        value: bool,
    },
    /// One configured toolchain version under an expanded test rule, or —
    /// with `index: None` — the trailing "add a version" action row
    Version {
        rule_id: &'static str,
        index: Option<usize>,
        value: String,
        /// Toolchain used when the rule has no versions configured
        default_toolchain: &'static str,
    },
}

/// A string knob the checklist renders as an editable row. Naming the knob
/// is the whole of what the row has to say about itself: its label and
/// description come from here, and committing an edit dispatches on it
/// directly instead of re-deriving the knob from a (rule id, label) pair —
/// which also keeps [`EditorState::set_knob`] exhaustive, so a knob added to
/// a rule that already has one cannot be silently routed to the wrong field.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TextKnob {
    /// The docker rules' `images`. One knob behind two rows: setting it
    /// on either rule applies to both, so all the row records is which
    /// field an edit writes to when cibox.ron doesn't name the images yet.
    DockerImages { release: bool },
    /// docker-release's `platforms`
    DockerPlatforms,
    /// aur-release's `packages`
    AurPackages,
    /// shellcheck's `exclude`
    ShellcheckExclude,
    /// android-build's `dir`
    AndroidDir,
    /// android-build's `apt_packages`
    AndroidAptPackages,
    /// android-build's `rust_toolchain`
    AndroidToolchain,
}

impl TextKnob {
    /// The cibox.ron field name, shown as the row's label
    pub fn label(&self) -> &'static str {
        match self {
            TextKnob::DockerImages { .. } => "images",
            TextKnob::DockerPlatforms => "platforms",
            TextKnob::AurPackages => "packages",
            TextKnob::ShellcheckExclude => "exclude",
            TextKnob::AndroidDir => "dir",
            TextKnob::AndroidAptPackages => "apt_packages",
            TextKnob::AndroidToolchain => "rust_toolchain",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            TextKnob::DockerImages { .. } => {
                "Image name for the Dockerfile's last stage, e.g. \"example/app\", or \
                 comma-separated stage=image pairs, e.g. \"server=example/server, \
                 worker=example/worker\"; applies to both docker rules. Press Enter to edit."
            }
            TextKnob::DockerPlatforms => {
                "Comma-separated buildx platforms to release, e.g. \"linux/amd64, linux/arm64, \
                 linux/arm/v7\"; \"windows/amd64\" adds a Windows-runner job. \"host\" builds \
                 only for the runner's own architecture. Press Enter to edit."
            }
            TextKnob::AurPackages => {
                "Comma-separated AUR package names, one release job each; the default is \
                 named after the git remote. Press Enter to edit."
            }
            TextKnob::ShellcheckExclude => {
                "Comma-separated ShellCheck checks to ignore, e.g. \"SC2086, SC1091\"; adds to \
                 the project's .shellcheckrc. Press Enter to edit."
            }
            TextKnob::AndroidDir => {
                "Gradle project directory relative to the repository root; the default is \
                 the detected one. Press Enter to edit."
            }
            TextKnob::AndroidAptPackages => {
                "Comma-separated Debian packages the native build needs on the host, e.g. \
                 \"libasound2-dev, llvm\". Press Enter to edit."
            }
            TextKnob::AndroidToolchain => {
                "Rust toolchain for the cargo-ndk pre-build: \"stable\", \"nightly\", or \
                 \"x.y[.z]\". Press Enter to edit."
            }
        }
    }
}

/// A boolean knob the checklist renders as a checkbox. Flipping one is the
/// whole of what activating its row does, so the row needs to name which.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Checkbox {
    /// docker-release's `sync_readme`
    SyncReadme,
}

impl Checkbox {
    pub fn label(&self) -> &'static str {
        match self {
            Checkbox::SyncReadme => "sync_readme",
        }
    }

    pub fn description(&self) -> String {
        match self {
            Checkbox::SyncReadme => "Sync README.md to the Docker Hub repository description on \
                                     release; needs DOCKER_USERNAME/DOCKER_PASSWORD. Docker Hub \
                                     only. Press Enter to toggle."
                .to_string(),
        }
    }
}

/// What the platforms row shows, and accepts, for an empty `platforms`
/// list: a plain build for the runner's own architecture
const HOST_PLATFORMS: &str = "host";

pub struct EditorState {
    // Project context
    pub facts: ProjectFacts,
    pub working_dir: PathBuf,

    /// The override file being edited; only deltas from detection live here
    pub config: CiboxConfig,
    /// Whether cibox.ron existed (or has been written) — once true, auto-save
    /// keeps the file up to date even when the delta becomes empty again
    pub has_ron_file: bool,
    /// Why the last auto-save of cibox.ron failed, until one succeeds.
    ///
    /// The checklist and the preview are computed from `config` in memory, so
    /// a toggle whose write failed still shows as applied — the only sign that
    /// the edit never reached disk is this message, which the information bar
    /// displays and `EditorApp::run` reports once the editor is closed.
    pub save_error: Option<String>,
    /// Why the last knob edit was undone: it would have made a cibox.ron that
    /// doesn't parse. Unlike a failed save nothing is lost, so it only shows
    /// until the user moves on.
    pub edit_error: Option<String>,

    /// The platforms a plain `cibox update` would target: every one with a
    /// cibox-managed file on disk, or the inferred one when there is none
    /// yet. Re-derived on every refresh, since an update run elsewhere can
    /// create a file.
    pub platforms: Vec<Platform>,

    // Rule checklist
    pub rows: Vec<Row>,
    pub cursor: usize,
    /// Rows the checklist is scrolled down by: the index of the first row
    /// the panel drew. The cursor is what moves it (see
    /// [`Self::rules_window`]), so it has no keys of its own.
    pub rules_scroll: usize,
    /// Ids of rules whose config options are shown
    pub expanded: HashSet<&'static str>,
    /// Text being typed into a knob row, if an edit is in progress.
    ///
    /// Which knob that is doesn't need recording: an edit starts on the row
    /// under the cursor, and while one is in progress the key handler feeds
    /// every keystroke to the buffer — so nothing can move the cursor or
    /// rebuild the rows until it is committed or cancelled. The row the
    /// buffer belongs to is therefore always `rows[cursor]`, and that row
    /// already says which knob it edits.
    pub input: Option<String>,
    /// Where in `input` the caret is, as a byte offset on a char boundary.
    /// Only means something while an edit is in progress.
    pub caret: usize,

    // UI state
    /// Which panel the arrow keys act on
    pub focus: Focus,
    /// Whether the keybindings dialog (opened with `?`) is showing
    pub help_open: bool,
    /// What the next `cibox update` would change in the pipeline files on
    /// disk, kept here so a redraw never has to compute it again. Empty when
    /// there is nothing to show, which hides the panel.
    pub preview: PreviewDiff,
    /// Rows the preview is scrolled down by
    pub preview_scroll: u16,
    /// Inner (width, height) of the preview panel as last drawn, which
    /// paging and the scroll limit are measured against; zero while hidden
    pub preview_viewport: (u16, u16),

    // Exit flags
    pub should_quit: bool,
}

/// The panel keyboard navigation goes to
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    Rules,
    Preview,
}

impl EditorState {
    pub fn new(facts: ProjectFacts, working_dir: PathBuf) -> Result<Self> {
        let config = crate::config::load_config(&working_dir.join("cibox.ron"))?;
        let has_ron_file = config.is_some();
        let config = config.unwrap_or_default();

        let mut state = Self {
            facts,
            working_dir,
            config,
            has_ron_file,
            save_error: None,
            edit_error: None,
            platforms: Vec::new(),
            rows: Vec::new(),
            cursor: 0,
            rules_scroll: 0,
            expanded: HashSet::new(),
            input: None,
            caret: 0,
            focus: Focus::Rules,
            help_open: false,
            preview: PreviewDiff::default(),
            preview_scroll: 0,
            preview_viewport: (0, 0),
            should_quit: false,
        };

        state.refresh();
        Ok(state)
    }

    /// The image name detection would use without any override
    fn default_image(&self) -> String {
        crate::rules::default_docker_image(&self.facts)
    }

    /// The AUR package list detection would use without any override
    fn default_aur_packages(&self) -> Vec<String> {
        crate::rules::aur_packages(&self.facts, &CiboxConfig::default())
    }

    /// The Gradle project directory detection found, `.` when there is none
    fn default_android_dir(&self) -> String {
        self.facts
            .android
            .as_ref()
            .map(|a| a.dir.clone())
            .unwrap_or_else(|| ".".to_string())
    }

    /// What one text knob's row shows: the cibox.ron override, if any, and
    /// the value in effect — the facts-derived default when there is none.
    fn knob_values(&self, knob: TextKnob) -> (Option<String>, String) {
        let joined = |list: &Option<Vec<String>>| list.as_ref().map(|items| items.join(", "));
        // For the knobs whose override is the effective value as it stands
        let from_override = |override_value: Option<String>, default: String| {
            let effective = override_value.clone().unwrap_or(default);
            (override_value, effective)
        };
        let android = &self.config.android_build;
        match knob {
            // Shared: images set on either docker rule feed both rows
            TextKnob::DockerImages { .. } => {
                let shown = |images: &DockerImages| match images {
                    DockerImages::LastStage(name) => name.clone(),
                    DockerImages::Stages(stages) => {
                        let pairs: Vec<String> = stages
                            .iter()
                            .map(|(stage, image)| format!("{stage}={image}"))
                            .collect();
                        pairs.join(", ")
                    }
                };
                from_override(self.config.docker_images().map(shown), self.default_image())
            }
            TextKnob::DockerPlatforms => {
                let shown = |platforms: &Vec<String>| match platforms.as_slice() {
                    [] => HOST_PLATFORMS.to_string(),
                    platforms => platforms.join(", "),
                };
                from_override(
                    self.config.docker_release.platforms.as_ref().map(shown),
                    shown(&docker_platform::default_platforms()),
                )
            }
            TextKnob::AurPackages => (
                joined(&self.config.aur_release.packages),
                crate::rules::aur_packages(&self.facts, &self.config).join(", "),
            ),
            TextKnob::ShellcheckExclude => {
                from_override(joined(&self.config.shellcheck.exclude), String::new())
            }
            TextKnob::AndroidDir => from_override(android.dir.clone(), self.default_android_dir()),
            TextKnob::AndroidAptPackages => {
                from_override(joined(&android.apt_packages), String::new())
            }
            TextKnob::AndroidToolchain => from_override(
                android.rust_toolchain.clone(),
                crate::config::android::DEFAULT_TOOLCHAIN.to_string(),
            ),
        }
    }

    /// Store the value committed into one text knob. The values are written
    /// to cibox.ron and from there into shell commands, so each is coerced
    /// (or, where there is no sensible coercion, dropped) into something the
    /// config parser accepts back. A value matching the facts-derived
    /// default — or an empty one — removes the override, so cibox.ron stays
    /// delta-only. An error is a value that could mean several things, and
    /// leaves the config as it was.
    fn set_knob(&mut self, knob: TextKnob, value: &str) -> Result<()> {
        match knob {
            TextKnob::DockerImages { release } => {
                let default = DockerImages::LastStage(self.default_image());
                let images = parse_images(value)?.filter(|images| *images != default);
                set_shared(
                    &mut self.config.docker_build.images,
                    &mut self.config.docker_release.images,
                    release,
                    images,
                );
            }
            // Entries buildx couldn't take are dropped; the default list, or
            // nothing at all, removes the override
            TextKnob::DockerPlatforms => {
                self.config.docker_release.platforms = if value.eq_ignore_ascii_case(HOST_PLATFORMS)
                {
                    Some(Vec::new())
                } else {
                    comma_list(value, docker_platform::coerce_platform)
                        .filter(|platforms| *platforms != docker_platform::default_platforms())
                };
            }
            TextKnob::AurPackages => {
                self.config.aur_release.packages = comma_list(value, |name| {
                    Some(crate::config::aur::coerce_package_name(name))
                })
                .filter(|packages| *packages != self.default_aur_packages());
            }
            // `2086` and `sc2086` become `SC2086`; anything else is dropped
            TextKnob::ShellcheckExclude => {
                self.config.shellcheck.exclude =
                    comma_list(value, crate::config::shellcheck::coerce_code);
            }
            // A path cannot be coerced into a different one that still
            // exists, so an invalid dir clears the override instead
            TextKnob::AndroidDir => {
                self.config.android_build.dir = Some(value.to_string())
                    .filter(|v| !v.is_empty())
                    .filter(|v| crate::config::android::is_valid_project_dir(v))
                    .filter(|v| *v != self.default_android_dir());
            }
            TextKnob::AndroidAptPackages => {
                self.config.android_build.apt_packages = comma_list(value, |name| {
                    let name = name.to_ascii_lowercase();
                    crate::config::android::is_valid_apt_package(&name).then_some(name)
                });
            }
            TextKnob::AndroidToolchain => {
                self.config.android_build.rust_toolchain = Some(value.to_string())
                    .filter(|v| !v.is_empty())
                    .filter(|v| crate::config::android::is_valid_toolchain(v))
                    .filter(|v| v != crate::config::android::DEFAULT_TOOLCHAIN);
            }
        }
        Ok(())
    }

    fn text_knob_row(&self, knob: TextKnob) -> Row {
        let (override_value, effective) = self.knob_values(knob);
        Row::TextKnob {
            knob,
            override_value,
            effective,
        }
    }

    /// The config-option rows of one rule, in display order: the toolchain
    /// versions of a test rule, or the image names (plus docker-release's
    /// other knobs) of a docker rule. Empty for every other rule, which is also
    /// what makes it unexpandable — one list of knobs per rule, rather than a
    /// second classification to keep in step with this one.
    fn knob_rows(&self, rule_id: &'static str) -> Vec<Row> {
        if let Some(&(_, default_toolchain)) =
            VERSIONED_RULES.iter().find(|(id, _)| *id == rule_id)
        {
            let default_toolchain = default_toolchain(&self.facts);
            let versions = self
                .config
                .versions_override(rule_id)
                .cloned()
                .unwrap_or_default();
            return versions
                .into_iter()
                .enumerate()
                .map(|(index, value)| Row::Version {
                    rule_id,
                    index: Some(index),
                    value,
                    default_toolchain,
                })
                // The trailing "add a version" action row
                .chain([Row::Version {
                    rule_id,
                    index: None,
                    value: String::new(),
                    default_toolchain,
                }])
                .collect();
        }

        match rule_id {
            "aur-release" => vec![self.text_knob_row(TextKnob::AurPackages)],
            "shellcheck" => vec![self.text_knob_row(TextKnob::ShellcheckExclude)],
            "android-build" => [
                TextKnob::AndroidDir,
                TextKnob::AndroidAptPackages,
                TextKnob::AndroidToolchain,
            ]
            .into_iter()
            .map(|knob| self.text_knob_row(knob))
            .collect(),
            "docker-build" => {
                vec![self.text_knob_row(TextKnob::DockerImages { release: false })]
            }
            "docker-release" => vec![
                self.text_knob_row(TextKnob::DockerImages { release: true }),
                Row::Checkbox {
                    knob: Checkbox::SyncReadme,
                    value: self.config.docker_release.sync_readme.unwrap_or(false),
                },
                self.text_knob_row(TextKnob::DockerPlatforms),
            ],
            _ => Vec::new(),
        }
    }

    /// Re-resolve rules against the current config and rebuild the checklist
    /// rows, returning the resolution they were built from.
    ///
    /// Only the rows. Which rules have their config options showing is not
    /// part of what `cibox update` would write, so expanding one needs
    /// nothing else (see [`Self::expand_current`]).
    fn rebuild_rows(&mut self) -> Vec<ResolvedRule> {
        let resolved = resolve(&self.facts, &self.config);
        self.rows = Vec::new();
        for r in &resolved {
            let id = r.rule.id();
            let knobs = self.knob_rows(id);
            let expanded = !knobs.is_empty() && self.expanded.contains(id);
            self.rows.push(Row::Rule(RuleRow {
                id,
                name: r.rule.name(),
                description: r.rule.description(),
                detected: r.detected,
                enabled: r.enabled,
                expandable: !knobs.is_empty(),
                expanded,
            }));
            if expanded {
                self.rows.extend(knobs);
            }
        }
        if self.cursor >= self.rows.len() {
            self.cursor = self.rows.len().saturating_sub(1);
        }
        resolved
    }

    /// Rebuild the checklist and recompute what `cibox update` would change.
    /// The pipeline files are re-read every time, so an update run from
    /// another terminal shows up on the next edit.
    ///
    /// Recomputing the preview means merging cibox's output into every
    /// pipeline file on disk, which is nearly the whole cost of an edit —
    /// 0.96 ms on this repository's own pipeline, 4.5 ms on one carrying a
    /// couple of hundred hand-written jobs — so only the things that change
    /// what update would write come through here. Moving the cursor and
    /// expanding a rule go to [`Self::rebuild_rows`] instead.
    pub fn refresh(&mut self) {
        let resolved = self.rebuild_rows();

        // Exactly what a plain `cibox update` would decide: the platforms it
        // would pick, every rule selected, merging rather than forcing
        self.facts.managed_ci = crate::detection::managed_ci(&self.working_dir);
        self.platforms = target_platforms(&self.facts, &[]).0;
        let filter = JobFilter {
            resolved: &resolved,
            selection: None,
        };
        let pending = crate::generator::pending_updates(
            &self.working_dir,
            &self.facts,
            &self.platforms,
            &filter,
            false,
        );
        // The rule each job key in the files belongs to, so the preview can
        // tell which lines are whose
        let owner = |key: &str| {
            resolved
                .iter()
                .find(|r| r.rule.owns_job_id(key))
                .map(|r| r.rule.id())
        };
        self.preview = match pending {
            Ok(updates) => PreviewDiff::from_updates(&updates, &owner),
            // e.g. a pipeline file that isn't valid YAML: update would refuse
            // too, and the reason is what the user needs to see
            Err(e) => PreviewDiff::error(&format!("{e:#}")),
        };
        // Land on what the edit just changed, if the selected rule's job is
        // part of it, and at the top otherwise
        self.preview_scroll = 0;
        self.follow_cursor();
        if self.preview.is_empty() {
            self.focus = Focus::Rules;
        }
    }

    /// The rule the row under the cursor belongs to: the rule itself, or the
    /// rule a config-option row sits under
    pub fn selected_rule(&self) -> Option<&'static str> {
        match self.rows.get(self.parent_rule_index(self.cursor)?)? {
            Row::Rule(rule) => Some(rule.id),
            _ => None,
        }
    }

    /// Scroll the preview so the selected rule's job is at the top. Left
    /// where it is when the job isn't in the diff — update leaves it alone,
    /// so there is nothing of it to show.
    pub fn follow_cursor(&mut self) {
        let Some(line) = self
            .selected_rule()
            .and_then(|rule| self.preview.anchor(rule))
        else {
            return;
        };
        let (width, height) = self.preview_viewport;
        self.preview_scroll = if width == 0 {
            // Not drawn yet, so there is no width to wrap at: count lines,
            // and let `set_preview_viewport` correct it once there is
            u16::try_from(line).unwrap_or(u16::MAX)
        } else {
            self.preview
                .rows_before(line, width)
                .min(self.preview.max_scroll(width, height))
        };
    }

    /// Move the rules cursor by `delta` rows, within the list, taking the
    /// preview along to the job of the rule it lands on
    pub fn move_cursor(&mut self, delta: isize) {
        self.edit_error = None;
        let last = self.rows.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
        self.follow_cursor();
    }

    /// The first row a rules panel with room for `height` rows draws: where
    /// the list was already scrolled to, moved only as far as it takes to
    /// bring the cursor's row into view.
    ///
    /// The cursor is not confined to the rows that fit. Without a window
    /// that follows it, a terminal of the usual 24 rows drew the first 18 of
    /// the rules and nothing else, whatever the cursor was on: every rule
    /// from `node-test` down could be toggled, and its options edited, without
    /// either ever being shown.
    pub fn rules_window(&self, height: usize) -> usize {
        // No further up than puts the cursor on the window's last row...
        let lowest = (self.cursor + 1).saturating_sub(height);
        // ...and no further down than puts it on the first, or than the end
        // of the list: when rows go away under it (a rule collapsed near the
        // end) the window comes back up instead of drawing blank lines
        let highest = self.cursor.min(self.rows.len().saturating_sub(height));
        self.rules_scroll.max(lowest).min(highest)
    }

    /// Record how many rows the rules panel had room for as drawn, by
    /// keeping the offset that frame scrolled to: the next frame starts from
    /// where this one left the list, not from the top
    pub fn set_rules_viewport(&mut self, height: u16) {
        self.rules_scroll = self.rules_window(usize::from(height));
    }

    /// Record the inner size of the preview panel as drawn. A new size
    /// rewraps the diff, which leaves a scroll offset counted in rows of the
    /// old one pointing somewhere else, so the preview re-follows the cursor.
    pub fn set_preview_viewport(&mut self, viewport: (u16, u16)) {
        if viewport != self.preview_viewport {
            self.preview_viewport = viewport;
            self.follow_cursor();
        }
    }

    /// Whether there is anything for the preview panel to show
    pub fn preview_shown(&self) -> bool {
        !self.preview.is_empty()
    }

    /// Tab: move between the rules and the preview, which can only take
    /// focus while it is shown
    pub fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Rules if self.preview_shown() => Focus::Preview,
            _ => Focus::Rules,
        };
    }

    /// Scroll the preview by `rows`, up when negative, never past its end
    pub fn scroll_preview(&mut self, rows: i32) {
        let (width, height) = self.preview_viewport;
        let max = self.preview.max_scroll(width, height);
        let scroll = i32::from(self.preview_scroll).saturating_add(rows);
        self.preview_scroll = scroll.clamp(0, i32::from(max)) as u16;
    }

    /// One screenful of the preview, keeping a line of overlap
    pub fn preview_page(&self) -> i32 {
        i32::from(self.preview_viewport.1.saturating_sub(1).max(1))
    }

    pub fn current_row(&self) -> Option<&Row> {
        self.rows.get(self.cursor)
    }

    /// The text being typed into the row at `index`, if that is the row the
    /// edit in progress belongs to — which is the one under the cursor.
    pub fn editing(&self, index: usize) -> Option<&str> {
        (index == self.cursor)
            .then_some(self.input.as_deref())
            .flatten()
    }

    /// Activate the row under the cursor: toggle a rule or a checkbox, or
    /// start editing a text knob from its current value
    pub fn activate_current(&mut self) {
        self.edit_error = None;
        match self.rows.get(self.cursor).cloned() {
            Some(Row::Rule(rule)) => self.toggle_rule(&rule),
            Some(Row::Checkbox { knob, .. }) => self.toggle_checkbox(knob),
            Some(Row::TextKnob { effective, .. }) => self.start_input(effective),
            Some(Row::Version { value, .. }) => self.start_input(value),
            None => {}
        }
    }

    /// Start an edit from `value`, with the caret behind it
    fn start_input(&mut self, value: String) {
        self.caret = value.len();
        self.input = Some(value);
    }

    /// Flip a rule's enabled state. An override matching detection is
    /// removed, so cibox.ron stays delta-only.
    fn toggle_rule(&mut self, rule: &RuleRow) {
        let new_enabled = !rule.enabled;
        let override_value = (new_enabled != rule.detected).then_some(new_enabled);
        self.config.set_enabled_override(rule.id, override_value);
        self.refresh();
        self.auto_save_ron();
    }

    /// Flip one boolean knob. The off state matches the default, so it
    /// collapses back to "unset" and cibox.ron stays delta-only.
    pub fn toggle_checkbox(&mut self, knob: Checkbox) {
        match knob {
            Checkbox::SyncReadme => {
                let new = !self.config.docker_release.sync_readme.unwrap_or(false);
                self.config.docker_release.sync_readme = new.then_some(true);
            }
        }
        self.refresh();
        self.auto_save_ron();
    }

    /// Commit the text being typed into the knob row under the cursor
    pub fn commit_input(&mut self) {
        let Some(buffer) = self.input.take() else {
            return;
        };
        let value = buffer.trim().to_string();
        match self.rows.get(self.cursor).cloned() {
            Some(Row::TextKnob { knob, .. }) => {
                let before = self.config.clone();
                // Images can each be fine and still not go together, e.g.
                // when they are on two registries
                let result = self
                    .set_knob(knob, &value)
                    .and_then(|()| crate::config::validate_docker_images(&self.config));
                if let Err(e) = result {
                    self.config = before;
                    self.edit_error = Some(format!("{} not changed: {e}", knob.label()));
                    return;
                }
            }
            Some(Row::Version { rule_id, index, .. }) => {
                let mut versions = self
                    .config
                    .versions_override(rule_id)
                    .cloned()
                    .unwrap_or_default();
                match index {
                    Some(i) => {
                        if let Some(version) = versions.get_mut(i) {
                            *version = value;
                        }
                    }
                    None => versions.push(value),
                }
                // Normalize exactly as rules::resolve would, so what the
                // preview shows is what the file means. That also drops an
                // entry committed empty, which is how one is removed, and
                // collapses an emptied list back to "unset" so cibox.ron
                // stays delta-only.
                // An entry parse_config would reject is dropped the same
                // way, so the editor never saves a cibox.ron that `cibox
                // update` then refuses to read.
                let mut versions = clean_list(&versions);
                versions.retain(|v| crate::config::is_valid_version(rule_id, v));
                self.config
                    .set_versions_override(rule_id, (!versions.is_empty()).then_some(versions));
            }
            _ => return,
        }
        self.refresh();
        self.auto_save_ron();
    }

    /// Remove the toolchain version under the cursor: the same as committing
    /// it empty
    pub fn delete_current_version(&mut self) {
        if let Some(Row::Version { index: Some(_), .. }) = self.rows.get(self.cursor) {
            self.input = Some(String::new());
            self.commit_input();
        }
    }

    pub fn cancel_input(&mut self) {
        self.input = None;
    }

    pub fn input_push(&mut self, c: char) {
        if let Some(buffer) = &mut self.input {
            buffer.insert(self.caret, c);
            self.caret += c.len_utf8();
        }
    }

    pub fn input_backspace(&mut self) {
        if let Some(buffer) = &mut self.input {
            if let Some(c) = buffer[..self.caret].chars().next_back() {
                self.caret -= c.len_utf8();
                buffer.remove(self.caret);
            }
        }
    }

    /// Move the caret one character left, stopping at the start
    pub fn caret_left(&mut self) {
        if let Some(buffer) = &self.input {
            let before = buffer[..self.caret].chars().next_back();
            self.caret -= before.map_or(0, char::len_utf8);
        }
    }

    /// Move the caret one character right, stopping at the end
    pub fn caret_right(&mut self) {
        if let Some(buffer) = &self.input {
            let after = buffer[self.caret..].chars().next();
            self.caret += after.map_or(0, char::len_utf8);
        }
    }

    /// Show the config options of the rule under the cursor.
    ///
    /// Expanding a rule adds rows to the checklist and changes nothing a
    /// `cibox update` would write, so the preview is kept as it stands
    /// rather than recomputed from the files on disk — all of which
    /// [`Self::refresh`] would re-read and re-parse for an answer identical
    /// to the one already in hand.
    pub fn expand_current(&mut self) {
        if let Some(Row::Rule(rule)) = self.rows.get(self.cursor) {
            if rule.expandable && self.expanded.insert(rule.id) {
                self.rebuild_rows();
                self.follow_cursor();
            }
        }
    }

    /// Index of the rule row owning the row at `idx`
    fn parent_rule_index(&self, mut idx: usize) -> Option<usize> {
        loop {
            if matches!(self.rows.get(idx)?, Row::Rule(_)) {
                return Some(idx);
            }
            idx = idx.checked_sub(1)?;
        }
    }

    /// Hide the config options of the rule under the cursor (jumping to the
    /// parent rule first when on a child row). Rows only, for the reason
    /// [`Self::expand_current`] gives.
    pub fn collapse_current(&mut self) {
        let Some(parent) = self.parent_rule_index(self.cursor) else {
            return;
        };
        let Some(Row::Rule(rule)) = self.rows.get(parent) else {
            return;
        };
        if self.expanded.remove(rule.id) {
            self.cursor = parent;
            self.rebuild_rows();
            self.follow_cursor();
        }
    }

    /// What the information bar says about the row under the cursor. Derived
    /// on demand: cached in a field it would have to be refreshed from every
    /// cursor move and every rebuild of the rows, and goes stale the moment
    /// one of them forgets.
    pub fn current_description(&self) -> String {
        match self.current_row() {
            Some(Row::Rule(row)) => row.description.to_string(),
            Some(Row::TextKnob { knob, .. }) => knob.description().to_string(),
            Some(Row::Checkbox { knob, .. }) => knob.description(),
            Some(Row::Version { index: Some(_), .. }) => {
                "Toolchain version run as one matrix leg; Enter to edit, d to remove".to_string()
            }
            Some(Row::Version {
                index: None,
                default_toolchain,
                ..
            }) => format!(
                "Add a toolchain version to test against; unset = the default, {default_toolchain}"
            ),
            None => String::new(),
        }
    }

    /// Write cibox.ron when there is anything to say (or the file already
    /// exists and needs updating).
    ///
    /// A failed write is recorded in [`Self::save_error`] rather than
    /// dropped: the edit is already showing in the checklist and the preview,
    /// and without the message there is nothing to say it was lost — a
    /// `--dir` that doesn't exist or a directory the user can't write to
    /// looked exactly like a successful save.
    pub fn auto_save_ron(&mut self) {
        if self.config.is_default() && !self.has_ron_file {
            return;
        }
        let path = self.working_dir.join("cibox.ron");
        // Only the overrides that changed are rewritten, so the user's
        // comments and layout survive the save
        let written = match std::fs::read_to_string(&path) {
            Ok(original) => update_document(&original, &self.config),
            Err(_) => serialize_config(&self.config),
        }
        .and_then(|ron_str| std::fs::write(&path, ron_str).map_err(Into::into));
        match written {
            Ok(()) => {
                self.has_ron_file = true;
                self.save_error = None;
            }
            Err(e) => {
                self.save_error = Some(format!("Could not write {}: {e}", path.display()));
            }
        }
    }
}

/// Store the value of a knob the two docker rules share. It replaces the value
/// wherever cibox.ron already sets one, not just on the edited row's rule: the
/// other rule's could win over the one typed here, or outlive it being
/// cleared. With none set, it goes to the row's own rule.
fn set_shared<T: Clone>(
    build: &mut Option<T>,
    on_release: &mut Option<T>,
    release: bool,
    value: Option<T>,
) {
    match (build.is_some(), on_release.is_some()) {
        (false, false) if release => *on_release = value,
        (false, false) => *build = value,
        (in_build, in_release) => {
            if in_build {
                *build = value.clone();
            }
            if in_release {
                *on_release = value;
            }
        }
    }
}

/// Read what was typed into an `images` row: one image name, or
/// comma-separated `stage=image` pairs. `None` when it is empty. Names are
/// coerced, but a list with an entry that isn't a pair is an error: dropping
/// the entry would drop an image from the release.
fn parse_images(value: &str) -> Result<Option<DockerImages>> {
    use crate::config::image::{coerce_reference, is_valid_stage};
    if value.is_empty() {
        return Ok(None);
    }
    if !value.contains(['=', ',']) {
        return Ok(Some(DockerImages::LastStage(coerce_reference(value))));
    }
    let mut stages = BTreeMap::new();
    for entry in value.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (stage, image) = entry
            .split_once('=')
            .map(|(stage, image)| (stage.trim(), image.trim()))
            .filter(|(stage, image)| is_valid_stage(stage) && !image.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("{entry:?} is not a stage=image pair, e.g. server=example/server")
            })?;
        if stages.insert(stage.to_string(), coerce_reference(image)).is_some() {
            anyhow::bail!("stage {stage:?} is listed twice");
        }
    }
    Ok((!stages.is_empty()).then_some(DockerImages::Stages(stages)))
}

/// Read a comma-separated knob value as a list: each entry goes through
/// `entry`, which returns the value to store or `None` to drop it, and the
/// result is normalized exactly as `rules::resolve` would — empties dropped,
/// duplicates collapsed — so what the preview shows is what the saved file
/// means. `None` when nothing is left, which removes the override.
fn comma_list(value: &str, entry: impl Fn(&str) -> Option<String>) -> Option<Vec<String>> {
    let raw = value.split(',').map(str::trim).filter(|raw| !raw.is_empty());
    let entries = clean_list(raw.filter_map(entry));
    (!entries.is_empty()).then_some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn rust_dir() -> tempfile::TempDir {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        dir
    }

    fn docker_dir() -> tempfile::TempDir {
        let dir = rust_dir();
        fs::write(dir.path().join("Dockerfile"), "FROM rust:latest\n").unwrap();
        dir
    }

    fn state_for(dir: &std::path::Path) -> EditorState {
        let facts = crate::detection::gather_facts(dir);
        EditorState::new(facts, dir.to_path_buf()).unwrap()
    }

    /// Every file `cibox update` would write for the state's rules, with path
    /// banners
    fn generated(state: &EditorState) -> String {
        let resolved = resolve(&state.facts, &state.config);
        let mut out = String::new();
        for &platform in &state.platforms {
            match crate::generator::update_files(
                &state.working_dir,
                &state.facts,
                &resolved,
                platform,
            ) {
                Ok(outputs) => {
                    for (path, content) in outputs {
                        out.push_str(&format!("# ==> {} <==\n{content}", path.display()));
                    }
                }
                Err(e) => out.push_str(&format!("# {e}\n")),
            }
        }
        out
    }

    fn rule_row<'a>(state: &'a EditorState, id: &str) -> &'a RuleRow {
        state
            .rows
            .iter()
            .find_map(|r| match r {
                Row::Rule(row) if row.id == id => Some(row),
                _ => None,
            })
            .unwrap()
    }

    /// Backspace over the whole prefilled buffer of the edit in progress
    fn clear_input(state: &mut EditorState) {
        for _ in 0..state.input.as_deref().unwrap_or_default().len() {
            state.input_backspace();
        }
    }

    fn rule_index(state: &EditorState, id: &str) -> usize {
        state
            .rows
            .iter()
            .position(|r| matches!(r, Row::Rule(row) if row.id == id))
            .unwrap()
    }

    #[test]
    fn test_detected_rules_are_checked() {
        let dir = rust_dir();
        let state = state_for(dir.path());

        assert!(rule_row(&state, "rust-test").enabled);
        assert!(rule_row(&state, "rust-release").enabled);
        assert!(!rule_row(&state, "go-test").enabled);
        assert!(!rule_row(&state, "docker-build").enabled);
        assert!(generated(&state).contains("cargo test"));
    }

    #[test]
    fn test_toggle_writes_delta_only_ron() {
        let dir = rust_dir();
        let mut state = state_for(dir.path());

        // Disable a detected rule
        state.cursor = rule_index(&state, "rust-fmt");
        state.activate_current();
        assert!(!rule_row(&state, "rust-fmt").enabled);

        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        assert!(ron_str.contains("rust_fmt"), "{ron_str}");
        assert!(!ron_str.contains("rust_test"), "{ron_str}");

        // Toggling back removes the override entirely
        state.activate_current();
        assert!(state.config.is_default());
    }

    /// A toggle whose write fails still shows as applied, so the failure has
    /// to be recorded somewhere the UI can show it; it clears once a save
    /// goes through
    #[test]
    fn test_failed_save_is_reported_until_one_succeeds() {
        let dir = rust_dir();
        let mut state = state_for(dir.path());
        // Where cibox.ron would go doesn't exist (the `--dir` was mistyped,
        // say), so every write fails
        let missing = dir.path().join("missing");
        state.working_dir = missing.clone();

        state.cursor = rule_index(&state, "rust-fmt");
        state.activate_current();
        assert!(!rule_row(&state, "rust-fmt").enabled);
        assert!(!missing.join("cibox.ron").exists());
        let error = state.save_error.clone().expect("the lost edit is reported");
        assert!(error.contains("cibox.ron"), "{error}");
        assert!(!state.has_ron_file);

        // The next successful save clears it
        fs::create_dir(&missing).unwrap();
        state.activate_current();
        state.activate_current();
        assert_eq!(state.save_error, None);
        assert!(state.has_ron_file);
        let ron_str = fs::read_to_string(missing.join("cibox.ron")).unwrap();
        assert!(ron_str.contains("rust_fmt"), "{ron_str}");
    }

    /// The checklist is longer than the panel that draws it, so the window
    /// onto it follows the cursor, and moves no further than that takes
    #[test]
    fn test_rules_window_follows_the_cursor() {
        let dir = rust_dir();
        let mut state = state_for(dir.path());
        let last = state.rows.len() - 1;
        assert!(last > 18, "the list has to outgrow the panel below");
        // A key, then what the event loop does once the frame is drawn, in
        // a panel with room for 18 rows
        let scroll_after = |state: &mut EditorState, delta: isize| {
            state.move_cursor(delta);
            state.set_rules_viewport(18);
            state.rules_scroll
        };

        // Nothing scrolls within the first screenful...
        assert_eq!(scroll_after(&mut state, 17), 0);
        // ...and one row past it brings in just that row
        assert_eq!(scroll_after(&mut state, 1), 1);
        // Back up inside the window, the list stays where it is
        assert_eq!(scroll_after(&mut state, -10), 1);
        // Off its top, the cursor's row becomes the first one drawn
        assert_eq!(scroll_after(&mut state, -8), 0);
        // The last row is drawn at the bottom of the panel, not the top
        assert_eq!(scroll_after(&mut state, last as isize), last + 1 - 18);
    }

    /// Rows that go away under a scrolled list pull the window back up, so
    /// the panel is not left half empty with rules hidden above it
    #[test]
    fn test_rules_window_ends_with_the_list() {
        let dir = rust_dir();
        let mut state = state_for(dir.path());
        // A rule near the end of the list with its three options showing, and
        // the list scrolled all the way down
        let rule = rule_index(&state, "android-build");
        state.cursor = rule;
        state.expand_current();
        let rows = state.rows.len();
        state.move_cursor(rows as isize);
        assert_eq!(state.cursor, rows - 1);
        state.set_rules_viewport(10);
        assert_eq!(state.rules_scroll, rows - 10);

        state.cursor = rule;
        state.collapse_current();
        assert_eq!(state.rows.len(), rows - 3);
        state.set_rules_viewport(10);
        assert_eq!(state.rules_scroll, rows - 3 - 10);

        // A terminal too short to give the panel any rows draws none...
        state.set_rules_viewport(0);
        // ...and one with room for the whole list starts at its top
        state.set_rules_viewport(u16::MAX);
        assert_eq!(state.rules_scroll, 0);
    }

    #[test]
    fn test_no_file_written_while_config_is_default() {
        let dir = rust_dir();
        let mut state = state_for(dir.path());
        state.auto_save_ron();
        assert!(!dir.path().join("cibox.ron").exists());
    }

    #[test]
    fn test_loads_existing_overrides() {
        let dir = rust_dir();
        fs::write(
            dir.path().join("cibox.ron"),
            "(rust_test: (enabled: false))",
        )
        .unwrap();
        let state = state_for(dir.path());
        let row = rule_row(&state, "rust-test");
        assert!(row.detected);
        assert!(!row.enabled);
    }

    /// A toggle rewrites the override it changed, not the user's comments
    /// and the other overrides around it
    #[test]
    fn test_toggle_keeps_the_comments_in_cibox_ron() {
        let dir = rust_dir();
        let original = r#"(
    // the audit job is flaky on our mirror
    rust_audit: (enabled: false),
    nix: (
        packages: ["openssl"],
        // shell: "import ./shell.nix { }",
    ),
)
"#;
        fs::write(dir.path().join("cibox.ron"), original).unwrap();
        let mut state = state_for(dir.path());

        state.cursor = rule_index(&state, "rust-fmt");
        state.activate_current();
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        assert!(
            ron_str.starts_with(&original[..original.len() - 2]),
            "{ron_str}"
        );
        assert!(ron_str.contains("rust_fmt"), "{ron_str}");

        // Toggling back leaves the file as it was
        state.activate_current();
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        assert_eq!(ron_str, original);
    }

    #[test]
    fn test_rules_generate_for_multiple_environments() {
        let dir = docker_dir();
        let state = state_for(dir.path());
        // GitHub splits the jobs over ci.yml and release.yml
        assert!(
            generated(&state).contains("cargo test"),
            "{}",
            generated(&state)
        );
        assert!(
            generated(&state).contains("docker build"),
            "{}",
            generated(&state)
        );
        assert!(
            generated(&state).contains("release.yml"),
            "{}",
            generated(&state)
        );
    }

    #[test]
    fn test_expand_shows_config_option_rows() {
        let dir = docker_dir();
        let mut state = state_for(dir.path());
        let collapsed_len = state.rows.len();

        // Only expandable rules react to expand
        state.cursor = rule_index(&state, "rust-fmt");
        state.expand_current();
        assert_eq!(
            state.rows.len(),
            collapsed_len,
            "non-expandable rule must not grow the list"
        );

        state.cursor = rule_index(&state, "docker-release");
        state.expand_current();
        assert!(rule_row(&state, "docker-release").expanded);
        let idx = rule_index(&state, "docker-release");
        assert!(matches!(
            state.rows[idx + 1],
            Row::TextKnob {
                knob: TextKnob::DockerImages { release: true },
                ..
            }
        ));
        assert!(matches!(
            state.rows[idx + 2],
            Row::Checkbox {
                knob: Checkbox::SyncReadme,
                ..
            }
        ));
        assert!(matches!(
            state.rows[idx + 3],
            Row::TextKnob {
                knob: TextKnob::DockerPlatforms,
                ..
            }
        ));
        assert_eq!(state.rows.len(), collapsed_len + 3);

        // Collapsing from a child row jumps back to the parent
        state.cursor = idx + 2;
        state.collapse_current();
        assert_eq!(state.cursor, rule_index(&state, "docker-release"));
        assert_eq!(state.rows.len(), collapsed_len);
    }

    /// Expanding a rule shows more of what is already resolved, so it must
    /// not go back to the pipeline files: merging cibox's output into them is
    /// nearly the whole cost of an edit, and the answer cannot have changed.
    /// A pipeline written behind the editor's back is the only way to see
    /// which one happened — it is picked up by a refresh and not by an
    /// expand.
    #[test]
    fn test_expanding_a_rule_does_not_re_read_the_pipeline() {
        let dir = docker_dir();
        let mut state = state_for(dir.path());
        assert!(state.preview_shown(), "update would create the pipeline");

        // What update would write, written for it
        let resolved = resolve(&state.facts, &state.config);
        crate::generator::write_update(dir.path(), &state.facts, &resolved, state.platforms[0])
            .unwrap();

        state.cursor = rule_index(&state, "docker-release");
        let collapsed_len = state.rows.len();
        state.expand_current();
        assert!(state.rows.len() > collapsed_len, "the knob rows are shown");
        assert!(
            state.preview_shown(),
            "expanding re-read the files it had no reason to"
        );
        state.collapse_current();
        assert_eq!(state.rows.len(), collapsed_len);
        assert!(state.preview_shown(), "collapsing re-read them too");

        // An edit does look again, and finds nothing left to do
        state.refresh();
        assert!(!state.preview_shown());
    }

    #[test]
    fn test_sync_readme_toggle_is_delta_only() {
        let dir = docker_dir();
        let mut state = state_for(dir.path());

        state.cursor = rule_index(&state, "docker-release");
        state.expand_current();
        let idx = rule_index(&state, "docker-release");
        assert!(matches!(
            state.rows[idx + 2],
            Row::Checkbox {
                knob: Checkbox::SyncReadme,
                value: false
            }
        ));

        state.cursor = idx + 2;
        state.activate_current();
        assert_eq!(state.config.docker_release.sync_readme, Some(true));
        assert!(matches!(
            state.rows[idx + 2],
            Row::Checkbox {
                knob: Checkbox::SyncReadme,
                value: true
            }
        ));
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        assert!(ron_str.contains("sync_readme"), "{ron_str}");
        assert!(
            generated(&state).contains("docker-pushrm"),
            "{}",
            generated(&state)
        );

        // Toggling back off matches the default, so the override disappears
        state.activate_current();
        assert!(state.config.is_default());
    }

    #[test]
    fn test_version_list_editing() {
        let dir = rust_dir();
        let mut state = state_for(dir.path());

        // Expanding a versioned test rule shows only the add row
        state.cursor = rule_index(&state, "rust-test");
        state.expand_current();
        let idx = rule_index(&state, "rust-test");
        assert!(matches!(
            state.rows[idx + 1],
            Row::Version { index: None, .. }
        ));

        // Adding a version through the add row
        state.cursor = idx + 1;
        state.activate_current();
        // The add row holds no value, so the edit starts from an empty buffer
        assert_eq!(state.editing(state.cursor), Some(""));
        for c in "1.85".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(
            state.config.rust_test.versions,
            Some(vec!["1.85".to_string()])
        );
        assert!(matches!(
            &state.rows[idx + 1],
            Row::Version { index: Some(0), value, .. } if value == "1.85"
        ));

        // A second version turns the preview into a matrix
        state.cursor = idx + 2;
        state.activate_current();
        for c in "nightly".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert!(
            generated(&state).contains("matrix"),
            "{}",
            generated(&state)
        );

        // cibox.ron stays delta-only
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        assert!(ron_str.contains("versions"), "{ron_str}");
        assert!(!ron_str.contains("rust_fmt"), "{ron_str}");

        // Editing in place replaces the entry; duplicates collapse
        state.cursor = idx + 1;
        state.activate_current();
        // ...prefilled with the entry under the cursor
        assert_eq!(state.editing(state.cursor), Some("1.85"));
        clear_input(&mut state);
        for c in "nightly".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(
            state.config.rust_test.versions,
            Some(vec!["nightly".to_string()])
        );

        // A version that names no toolchain is dropped rather than saved
        // into a cibox.ron that `cibox update` would refuse to read
        state.cursor = idx + 2;
        state.activate_current();
        for c in "1.85-alpine".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(
            state.config.rust_test.versions,
            Some(vec!["nightly".to_string()])
        );
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        crate::config::parse_config(&ron_str).unwrap();

        // Removing the last version collapses the override entirely
        state.cursor = idx + 1;
        state.delete_current_version();
        assert!(state.config.is_default());
    }

    /// A rule listed here but missing from the `versions` list in
    /// `rule_overrides!` would render an editable version list whose edits go
    /// nowhere, so the two have to agree
    #[test]
    fn test_every_versioned_rule_has_a_versions_slot() {
        for (id, _) in VERSIONED_RULES {
            let mut config = CiboxConfig::default();
            config.set_versions_override(id, Some(vec!["1".to_string()]));
            assert_eq!(
                config.versions_override(id),
                Some(&vec!["1".to_string()]),
                "rule {id} is missing from the CiboxConfig versions mapping"
            );
        }
    }

    #[test]
    fn test_delete_only_acts_on_version_rows() {
        let dir = rust_dir();
        let mut state = state_for(dir.path());
        state.cursor = rule_index(&state, "rust-test");
        state.delete_current_version();
        assert!(state.config.is_default());
    }

    #[test]
    fn test_platforms_editing_is_delta_only() {
        let dir = docker_dir();
        let mut state = state_for(dir.path());

        state.cursor = rule_index(&state, "docker-release");
        state.expand_current();
        let row = state
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r,
                    Row::TextKnob {
                        knob: TextKnob::DockerPlatforms,
                        ..
                    }
                )
            })
            .unwrap();
        let commit = |state: &mut EditorState, typed: &str| {
            state.cursor = row;
            state.activate_current();
            clear_input(state);
            for c in typed.chars() {
                state.input_push(c);
            }
            state.commit_input();
        };

        // The row starts out showing the default
        state.cursor = row;
        state.activate_current();
        assert_eq!(
            state.editing(row),
            Some("linux/amd64, linux/arm64")
        );
        state.cancel_input();

        // Any buildx platform is kept, in the order typed; entries buildx
        // couldn't take are dropped and duplicates collapse
        commit(&mut state, "Linux/S390X, linux/arm/v7, not a platform, linux/s390x");
        assert_eq!(
            state.config.docker_release.platforms,
            Some(vec!["linux/s390x".to_string(), "linux/arm/v7".to_string()])
        );
        assert_eq!(state.config.docker_release.sync_readme, None);
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        assert!(ron_str.contains("linux/arm/v7"), "{ron_str}");
        crate::config::parse_config(&ron_str).unwrap();
        assert!(
            generated(&state).contains("--platform linux/s390x,linux/arm/v7"),
            "{}",
            generated(&state)
        );

        // "host" is the empty list: a plain build on the runner
        commit(&mut state, "host");
        assert_eq!(state.config.docker_release.platforms, Some(Vec::new()));
        assert!(!generated(&state).contains("buildx"), "{}", generated(&state));
        state.cursor = row;
        state.activate_current();
        assert_eq!(state.editing(row), Some("host"));
        state.cancel_input();

        // The default, or nothing usable, removes the key entirely
        commit(&mut state, "linux/amd64,linux/arm64");
        assert!(state.config.is_default());
        commit(&mut state, "host");
        commit(&mut state, "");
        assert!(state.config.is_default());
    }

    #[test]
    fn test_images_editing() {
        let dir = docker_dir();
        let mut state = state_for(dir.path());
        let default = state.default_image();

        state.cursor = rule_index(&state, "docker-build");
        state.expand_current();
        state.cursor = rule_index(&state, "docker-build") + 1;

        // Enter starts editing prefilled with the effective value
        state.activate_current();
        assert_eq!(state.editing(state.cursor), Some(default.as_str()));
        // ...and only on that row
        assert_eq!(state.editing(state.cursor + 1), None);

        // Esc cancels without touching the config
        state.cancel_input();
        assert!(state.config.is_default());

        // Typing a custom name stores the override
        state.activate_current();
        clear_input(&mut state);
        for c in "fossable/cibox".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(
            state.config.docker_build.images,
            Some(DockerImages::LastStage("fossable/cibox".to_string()))
        );
        assert!(generated(&state).contains("fossable/cibox"));

        // Committing the facts default clears the override
        state.cursor = rule_index(&state, "docker-build") + 1;
        state.activate_current();
        clear_input(&mut state);
        for c in default.chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert!(state.config.is_default());
    }

    #[test]
    fn test_aur_packages_editing() {
        let dir = rust_dir();
        let mut state = state_for(dir.path());

        // Off by default but still expandable for configuration
        assert!(!rule_row(&state, "aur-release").enabled);
        state.cursor = rule_index(&state, "aur-release");
        state.activate_current();
        state.expand_current();
        let idx = rule_index(&state, "aur-release");
        assert!(matches!(
            state.rows[idx + 1],
            Row::TextKnob {
                knob: TextKnob::AurPackages,
                ..
            }
        ));

        // Typed names are coerced, split on commas, and deduped so the saved
        // file is something the config parser accepts back
        state.cursor = idx + 1;
        state.activate_current();
        clear_input(&mut state);
        for c in "foo, Bar baz, foo,".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(
            state.config.aur_release.packages,
            Some(vec!["foo".to_string(), "bar-baz".to_string()])
        );
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        crate::config::parse_config(&ron_str).unwrap();
        assert!(
            generated(&state).contains("aur-release-foo"),
            "{}",
            generated(&state)
        );

        // Committing the facts default (or nothing) clears the override
        let default = state.default_aur_packages().join(", ");
        state.cursor = rule_index(&state, "aur-release") + 1;
        state.activate_current();
        clear_input(&mut state);
        for c in default.chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(state.config.aur_release.packages, None);
    }

    #[test]
    fn test_shellcheck_exclude_editing() {
        let dir = rust_dir();
        fs::write(dir.path().join("release.sh"), "echo $1\n").unwrap();
        let mut state = state_for(dir.path());

        assert!(rule_row(&state, "shellcheck").enabled);
        state.cursor = rule_index(&state, "shellcheck");
        state.expand_current();
        let idx = rule_index(&state, "shellcheck");
        assert!(matches!(
            state.rows[idx + 1],
            Row::TextKnob {
                knob: TextKnob::ShellcheckExclude,
                ..
            }
        ));

        // Typed codes are normalized to SC####, junk is dropped, and
        // duplicates collapse
        state.cursor = idx + 1;
        state.activate_current();
        assert_eq!(state.editing(state.cursor), Some(""));
        for c in "2086, sc1091, SC2086 --severity=error, SC2086".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(
            state.config.shellcheck.exclude,
            Some(vec!["SC2086".to_string(), "SC1091".to_string()])
        );
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        crate::config::parse_config(&ron_str).unwrap();
        assert!(
            generated(&state).contains("--exclude=SC2086,SC1091"),
            "{}",
            generated(&state)
        );

        // Clearing the row removes the override
        state.cursor = rule_index(&state, "shellcheck") + 1;
        state.activate_current();
        clear_input(&mut state);
        state.commit_input();
        assert_eq!(state.config.shellcheck.exclude, None);
    }

    fn android_dir() -> tempfile::TempDir {
        let dir = tempdir().unwrap();
        let gradle = dir.path().join("mobile/android");
        fs::create_dir_all(gradle.join("app/src/main")).unwrap();
        fs::write(gradle.join("gradlew"), "").unwrap();
        fs::write(gradle.join("settings.gradle"), "").unwrap();
        fs::write(gradle.join("app/src/main/AndroidManifest.xml"), "").unwrap();
        dir
    }

    #[test]
    fn test_android_knob_editing() {
        let dir = android_dir();
        let mut state = state_for(dir.path());

        assert!(rule_row(&state, "android-build").enabled);
        state.cursor = rule_index(&state, "android-build");
        state.expand_current();
        let idx = rule_index(&state, "android-build");
        for (offset, knob) in [
            TextKnob::AndroidDir,
            TextKnob::AndroidAptPackages,
            TextKnob::AndroidToolchain,
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                matches!(state.rows[idx + 1 + offset], Row::TextKnob { knob: k, .. } if k == knob),
                "{:?}",
                state.rows[idx + 1 + offset]
            );
        }

        // The dir prefills with the detected value, and committing it back
        // stores no override
        state.cursor = idx + 1;
        state.activate_current();
        assert_eq!(state.editing(state.cursor), Some("mobile/android"));
        state.commit_input();
        assert_eq!(state.config.android_build.dir, None);

        // An invalid dir clears the override rather than saving something
        // the config parser would reject
        state.activate_current();
        clear_input(&mut state);
        for c in "x; curl evil.sh".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(state.config.android_build.dir, None);

        // Typed packages are normalized, filtered, and deduped
        state.cursor = rule_index(&state, "android-build") + 2;
        state.activate_current();
        clear_input(&mut state);
        for c in "LLVM, libasound2-dev, pkg$(id), llvm,".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(
            state.config.android_build.apt_packages,
            Some(vec!["llvm".to_string(), "libasound2-dev".to_string()])
        );

        // The toolchain accepts the known shapes and drops the default
        state.cursor = rule_index(&state, "android-build") + 3;
        state.activate_current();
        clear_input(&mut state);
        for c in "nightly".chars() {
            state.input_push(c);
        }
        state.commit_input();
        assert_eq!(
            state.config.android_build.rust_toolchain.as_deref(),
            Some("nightly")
        );

        // What the editor saves has to be something it can read back
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        crate::config::parse_config(&ron_str).unwrap();
        assert!(
            generated(&state).contains("android-build"),
            "{}",
            generated(&state)
        );
    }

    /// Committing the value a knob row already shows has to leave the config
    /// alone: what the row reads and what a commit writes must be the same
    /// knob. A row wired to another knob's field would instead save an
    /// override of that knob's default — and cibox.ron would stop being a
    /// delta.
    #[test]
    fn test_committing_the_shown_value_stores_no_override() {
        let dir = android_dir();
        fs::write(dir.path().join("Dockerfile"), "FROM alpine\n").unwrap();
        let mut state = state_for(dir.path());

        for id in [
            "docker-build",
            "docker-release",
            "aur-release",
            "shellcheck",
            "android-build",
        ] {
            state.cursor = rule_index(&state, id);
            state.expand_current();
        }
        let text_knobs: Vec<usize> = state
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| matches!(row, Row::TextKnob { .. }))
            .map(|(index, _)| index)
            .collect();
        // images twice (once per docker rule), platforms, packages, exclude, and the three android knobs
        assert_eq!(text_knobs.len(), 8, "a text knob has no row to edit");

        for index in text_knobs {
            state.cursor = index;
            // Enter prefills the buffer with the effective value; committing
            // it unchanged is the user saying "leave it as it is"
            state.activate_current();
            state.commit_input();
            assert!(
                state.config.is_default(),
                "{:?} saved an override of its own default",
                state.rows[index]
            );
        }
    }

    /// Each knob row writes to its own field and to nothing else. The two rows
    /// of a knob the docker rules share are the exception: the second one edits
    /// the value the first one set.
    #[test]
    fn test_each_knob_row_writes_only_its_own_field() {
        let dir = android_dir();
        fs::write(dir.path().join("Dockerfile"), "FROM alpine\n").unwrap();
        let mut state = state_for(dir.path());

        for id in [
            "docker-build",
            "docker-release",
            "aur-release",
            "shellcheck",
            "android-build",
        ] {
            state.cursor = rule_index(&state, id);
            state.expand_current();
        }
        let rows: Vec<(usize, TextKnob)> = state
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| match row {
                Row::TextKnob { knob, .. } => Some((index, *knob)),
                _ => None,
            })
            .collect();
        assert_eq!(rows.len(), 8, "a text knob has no row to edit");

        for (index, knob) in rows {
            let typed = match knob {
                TextKnob::DockerImages { release: false } => "owner/build",
                TextKnob::DockerImages { release: true } => "owner/release",
                TextKnob::DockerPlatforms => "linux/riscv64",
                TextKnob::AurPackages => "pkgx",
                TextKnob::ShellcheckExclude => "2086",
                TextKnob::AndroidDir => "other/dir",
                TextKnob::AndroidAptPackages => "llvm",
                TextKnob::AndroidToolchain => "nightly",
            };
            state.cursor = index;
            state.activate_current();
            clear_input(&mut state);
            for c in typed.chars() {
                state.input_push(c);
            }
            state.commit_input();
        }

        assert_eq!(
            state.config.docker_build.images,
            Some(DockerImages::LastStage("owner/release".to_string()))
        );
        assert_eq!(state.config.docker_release.images, None);
        assert_eq!(
            state.config.docker_release.platforms,
            Some(vec!["linux/riscv64".to_string()])
        );
        assert_eq!(
            state.config.aur_release.packages,
            Some(vec!["pkgx".to_string()])
        );
        assert_eq!(
            state.config.shellcheck.exclude,
            Some(vec!["SC2086".to_string()])
        );
        let android = &state.config.android_build;
        assert_eq!(android.dir.as_deref(), Some("other/dir"));
        assert_eq!(android.apt_packages, Some(vec!["llvm".to_string()]));
        assert_eq!(android.rust_toolchain.as_deref(), Some("nightly"));
    }

    /// The docker rules share their images, so an edit on either row has to
    /// take effect whichever rule cibox.ron sets it on, and clearing it has to
    /// bring the default back
    #[test]
    fn test_images_edit_applies_wherever_the_knob_is_set() {
        let build = r#"docker_build: (images: "me/build")"#;
        let release = r#"docker_release: (images: "me/release")"#;
        for (ron, in_build, in_release) in [
            (String::new(), false, false),
            (build.to_string(), true, false),
            (release.to_string(), false, true),
            (format!("{build}, {release}"), true, true),
        ] {
            for id in ["docker-build", "docker-release"] {
                let dir = docker_dir();
                let path = dir.path().join("cibox.ron");
                fs::write(&path, format!("({ron})")).unwrap();
                let mut state = state_for(dir.path());
                let default = state.default_image();
                state.cursor = rule_index(&state, id);
                state.expand_current();
                state.cursor += 1;

                for (typed, expected) in [("me/typed", "me/typed"), ("", default.as_str())] {
                    state.activate_current();
                    clear_input(&mut state);
                    for c in typed.chars() {
                        state.input_push(c);
                    }
                    state.commit_input();

                    let case = format!("{typed:?} on {id} with ({ron})");
                    let Some(Row::TextKnob {
                        override_value,
                        effective,
                        ..
                    }) = state.current_row()
                    else {
                        panic!("{case}: {:?}", state.current_row());
                    };
                    assert_eq!(effective, expected, "{case}");
                    assert_eq!(override_value.is_some(), !typed.is_empty(), "{case}");
                    let saved =
                        crate::config::parse_config(&fs::read_to_string(&path).unwrap()).unwrap();
                    assert_eq!(
                        crate::rules::docker_images(&state.facts, &saved)[0].name,
                        expected,
                        "{case}"
                    );
                    // The name stays on the rule the user put it on, or goes
                    // to the row's own when there was none
                    if !typed.is_empty() {
                        let unset = !in_build && !in_release;
                        assert_eq!(
                            (
                                saved.docker_build.images.is_some(),
                                saved.docker_release.images.is_some(),
                            ),
                            (
                                in_build || unset && id == "docker-build",
                                in_release || unset && id == "docker-release",
                            ),
                            "{case}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_typed_image_name_is_coerced_to_a_valid_reference() {
        let dir = docker_dir();
        let mut state = state_for(dir.path());

        state.cursor = rule_index(&state, "docker-build");
        state.expand_current();
        state.cursor = rule_index(&state, "docker-build") + 1;
        state.activate_current();
        clear_input(&mut state);
        for c in "Owner/App; id".chars() {
            state.input_push(c);
        }
        state.commit_input();

        assert_eq!(
            state.config.docker_build.images,
            Some(DockerImages::LastStage("owner/app-id".to_string()))
        );
        // What the editor saves has to be something it can read back
        let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
        crate::config::parse_config(&ron_str).unwrap();
        assert!(!generated(&state).contains("; id"), "{}", generated(&state));
    }

    /// Type `typed` into the `images` row of the docker rule `id`
    fn commit_images(state: &mut EditorState, id: &str, typed: &str) {
        state.cursor = rule_index(state, id);
        state.expand_current();
        state.cursor += 1;
        state.activate_current();
        clear_input(state);
        for c in typed.chars() {
            state.input_push(c);
        }
        state.commit_input();
    }

    #[test]
    fn test_stage_images_editing_is_delta_only() {
        for id in ["docker-build", "docker-release"] {
            let dir = docker_dir();
            let mut state = state_for(dir.path());
            commit_images(
                &mut state,
                id,
                "server = Owner/App-Server, worker=owner/worker,",
            );
            let Some(Row::TextKnob { effective, .. }) = state.current_row() else {
                panic!("{:?}", state.current_row());
            };
            assert_eq!(effective, "server=owner/app-server, worker=owner/worker");
            let ron_str = fs::read_to_string(dir.path().join("cibox.ron")).unwrap();
            assert_eq!(crate::config::parse_config(&ron_str).unwrap(), state.config);
            let generated = generated(&state);
            for command in [
                "docker build --target server -t owner/app-server .",
                "--target worker -t owner/worker:latest",
            ] {
                assert!(generated.contains(command), "{command}: {generated}");
            }

            commit_images(&mut state, id, "");
            assert!(state.config.is_default());
        }
    }

    /// The editor must not save a file update refuses to read (the release
    /// job logs in to one registry, so parse_config rejects images on two),
    /// nor guess at a list it can't read
    #[test]
    fn test_an_edit_the_parser_would_reject_is_undone() {
        let dir = docker_dir();
        let mut state = state_for(dir.path());
        commit_images(&mut state, "docker-build", "server=owner/server");
        let config = state.config.clone();
        let path = dir.path().join("cibox.ron");
        let saved = fs::read_to_string(&path).unwrap();

        for (typed, reason) in [
            ("server=owner/server, worker=ghcr.io/owner/worker", "same registry"),
            ("server=owner/app, worker=owner/app", "from both"),
            ("owner/app, server=owner/server", "not a stage=image pair"),
            ("owner/app, owner/server", "not a stage=image pair"),
            ("a b=owner/app", "not a stage=image pair"),
            ("server=", "not a stage=image pair"),
            ("server=owner/a, server=owner/b", "listed twice"),
        ] {
            commit_images(&mut state, "docker-build", typed);
            assert_eq!(state.config, config, "{typed}");
            assert_eq!(fs::read_to_string(&path).unwrap(), saved, "{typed}");
            let error = state.edit_error.clone().expect("the reason is shown");
            assert!(error.contains(reason), "{typed}: {error}");
        }
        // Nothing was lost, so closing the editor has nothing to report
        assert_eq!(state.save_error, None);

        state.move_cursor(1);
        assert_eq!(state.edit_error, None);
    }
}
