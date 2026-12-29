use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CircleCIConfig {
    pub version: String,
    pub jobs: BTreeMap<String, CircleCIJob>,
    pub workflows: BTreeMap<String, CircleCIWorkflow>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CircleCIJob {
    /// Declared inputs for a matrix job; referenced as << parameters.x >>
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<BTreeMap<String, CircleCIParameter>>,
    pub docker: Vec<CircleCIDocker>,
    // serde_yaml writes an enum as a `!tag` otherwise
    #[serde(with = "serde_yaml::with::singleton_map_recursive")]
    pub steps: Vec<CircleCIStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CircleCIParameter {
    #[serde(rename = "type")]
    pub param_type: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CircleCIDocker {
    pub image: String,
}

/// A step, written as its name alone or as a map from its name to its options.
/// `run` also accepts a bare command string, but every step cibox emits
/// carries the rule's own name for it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CircleCIStep {
    Checkout,
    SetupRemoteDocker,
    Run { name: String, command: String },
    RestoreCache { keys: Vec<String> },
    SaveCache { key: String, paths: Vec<String> },
    StoreArtifacts { path: String },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CircleCIWorkflow {
    pub jobs: Vec<CircleCIWorkflowJob>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum CircleCIWorkflowJob {
    Simple(String),
    Detailed(BTreeMap<String, CircleCIWorkflowJobDetail>),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CircleCIWorkflowJobDetail {
    /// Distinct display name; required when one job is invoked several
    /// times (once per matrix leg)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requires: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters: Option<CircleCIFilters>,
    /// Parameter values for this invocation, inlined next to the other keys
    #[serde(flatten)]
    pub params: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CircleCIFilters {
    #[serde(with = "serde_yaml::with::singleton_map")]
    pub tags: CircleCIFilterPattern,
    #[serde(with = "serde_yaml::with::singleton_map")]
    pub branches: CircleCIFilterPattern,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CircleCIFilterPattern {
    Only(String),
    Ignore(String),
}
