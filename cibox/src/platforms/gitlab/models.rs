use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabCI {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stages: Option<Vec<String>>,
    /// Pipeline-wide settings; cibox only uses it to say which pipelines a
    /// newer commit may cancel
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<GitLabWorkflow>,
    #[serde(flatten)]
    pub jobs: BTreeMap<String, GitLabJob>,
}

/// The top-level `workflow:` block
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabWorkflow {
    pub auto_cancel: GitLabAutoCancel,
    pub rules: Vec<GitLabWorkflowRule>,
}

/// What "Auto-cancel redundant pipelines" does when a newer commit arrives
/// on the ref a pipeline is running for
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabAutoCancel {
    pub on_new_commit: String,
}

/// One `workflow:rules` entry. The first one that matches decides whether
/// the pipeline is created, and may replace the workflow's `auto_cancel`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabWorkflowRule {
    #[serde(rename = "if", default, skip_serializing_if = "Option::is_none")]
    pub if_expr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_cancel: Option<GitLabAutoCancel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabJob {
    pub stage: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Containers started alongside the job. A docker job needs `docker:dind`
    /// here: the `docker` image is only the CLI, and GitLab's runners give a
    /// job no daemon of its own to talk to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub services: Option<Vec<String>>,
    /// The job's environment. GitLab has no job-level `env:`, so `variables:`
    /// is where it goes; set at the top level instead it would apply to every
    /// other job in the pipeline too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variables: Option<BTreeMap<String, String>>,
    pub script: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache: Option<GitLabCache>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<GitLabArtifacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<GitLabRule>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    /// Whether a newer commit on the same ref may cancel the job once it has
    /// started. GitLab's default is `false`, which is what a publishing job
    /// keeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interruptible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel: Option<GitLabParallel>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabParallel {
    pub matrix: Vec<GitLabMatrixCell>,
}

/// One matrix combination. A struct rather than a map so VERSION serializes
/// first — GitLab derives the leg's display name from the variable order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabMatrixCell {
    #[serde(rename = "VERSION")]
    pub version: String,
    #[serde(rename = "CIBOX_SHELL")]
    pub shell: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabCache {
    pub key: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabArtifacts {
    pub paths: Vec<String>,
}

/// One `rules:` entry. `only:refs` can express "tags" or a ref regex but not
/// both at once (a regex there matches branch names too), so release gating
/// needs a `rules:` condition on `$CI_COMMIT_TAG`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitLabRule {
    #[serde(rename = "if")]
    pub if_expr: String,
}
