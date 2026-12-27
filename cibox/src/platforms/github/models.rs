use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubWorkflow {
    pub name: String,
    /// Event name → the filters narrowing it. The shorthand forms GitHub
    /// also accepts (`on: push`, `on: [push, pull_request]`) carry no
    /// filters, and every workflow cibox writes needs some.
    pub on: BTreeMap<String, GitHubTriggerConfig>,
    /// Scopes granted to the ambient CI token for every job that doesn't
    /// override it. Not optional: a workflow without the key inherits the
    /// repository/organization default, which on older repos and
    /// organizations is write-all, so there is no version of this cibox may
    /// leave out.
    pub permissions: BTreeMap<String, String>,
    /// Which runs of this workflow supersede each other. Only `ci.yml` has
    /// one: a release run publishes, and must never be cancelled halfway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<GitHubConcurrency>,
    pub jobs: BTreeMap<String, GitHubJob>,
}

impl GitHubWorkflow {
    /// Add the repository's default branch to every trigger that lists
    /// branches, unless it is there already. The list is `main` and `master`
    /// otherwise, and a project that merges into `develop` would get a
    /// workflow that never runs.
    pub fn with_default_branch(mut self, branch: Option<&str>) -> Self {
        for branches in self.on.values_mut().filter_map(|on| on.branches.as_mut()) {
            if let Some(branch) = branch.filter(|b| !branches.iter().any(|known| known == b)) {
                branches.push(branch.to_string());
            }
        }
        self
    }
}

/// A workflow-level `concurrency:` block. A run entering a group cancels the
/// run already in it when `cancel-in-progress` is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubConcurrency {
    pub group: String,
    #[serde(rename = "cancel-in-progress")]
    pub cancel_in_progress: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubTriggerConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubJob {
    /// Display name; set for matrix jobs so each leg shows its version
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "runs-on")]
    pub runs_on: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<GitHubStrategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defaults: Option<GitHubDefaults>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<GitHubContainer>,
    /// Replaces the workflow-level scopes for this job alone
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    pub steps: Vec<GitHubStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs: Option<Vec<String>>,
    #[serde(rename = "timeout-minutes", skip_serializing_if = "Option::is_none")]
    pub timeout_minutes: Option<u32>,
    #[serde(rename = "if", skip_serializing_if = "Option::is_none")]
    pub if_expr: Option<String>,
}

/// A job container: the bare image shorthand, or the long form when the
/// container needs options of its own
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GitHubContainer {
    Image(String),
    Spec { image: String, options: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubStrategy {
    /// One failing toolchain must not cancel the other matrix legs
    #[serde(rename = "fail-fast")]
    pub fail_fast: bool,
    pub matrix: GitHubMatrix,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubMatrix {
    pub include: Vec<GitHubMatrixInclude>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubMatrixInclude {
    pub version: String,
    pub shell: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubDefaults {
    pub run: GitHubRunDefaults,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubRunDefaults {
    pub shell: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitHubStep {
    /// What the step is called in the job log; every step cibox emits has one
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uses: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with: Option<BTreeMap<String, serde_yaml::Value>>,
    /// Variables for this step alone
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
}

impl GitHubStep {
    /// A step running a shell command
    pub fn run(name: &str, command: &str) -> Self {
        Self {
            name: name.to_string(),
            uses: None,
            run: Some(command.to_string()),
            with: None,
            env: None,
        }
    }

    /// A step running a published action with the given inputs
    pub fn uses<'a>(
        name: &str,
        action: &str,
        with: impl IntoIterator<Item = (&'a str, serde_yaml::Value)>,
    ) -> Self {
        Self {
            name: name.to_string(),
            uses: Some(action.to_string()),
            run: None,
            with: Some(with.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            env: None,
        }
    }
}
