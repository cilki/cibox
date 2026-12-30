use serde::Deserialize;
use serde_yaml::Value;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// The parts of a `.pre-commit-config.yaml` cibox looks at
#[derive(Default, Deserialize)]
struct Config {
    #[serde(default)]
    repos: Vec<Repo>,
    #[serde(default)]
    default_language_version: HashMap<String, String>,
    #[serde(default)]
    default_stages: Vec<String>,
}

#[derive(Deserialize)]
struct Repo {
    repo: String,
    #[serde(default)]
    hooks: Vec<Hook>,
}

/// A hook in the project's pre-commit configuration
#[derive(Deserialize)]
pub(super) struct Hook {
    /// The URL of the repository the hook comes from, or `local`
    #[serde(skip)]
    pub repo: String,
    pub id: String,
    /// What the hook is written in, where the project overrides it
    pub language: Option<String>,
    /// The interpreter a Python hook wants
    #[serde(rename = "language_version")]
    pub python: Option<String>,
    /// When the hook runs, empty for always
    #[serde(default)]
    pub stages: Vec<String>,
}

/// The hooks of the project at `path`, none if it has no configuration that
/// can be read
pub(super) fn hooks(path: &Path) -> Vec<Hook> {
    let config: Config = fs::read_to_string(path.join(".pre-commit-config.yaml"))
        .ok()
        .and_then(|config| {
            let mut config: Value = serde_yaml::from_str(&config).ok()?;
            // Variants of one hook are often written with `<<: *anchor`
            config.apply_merge().ok()?;
            serde_yaml::from_value(config).ok()
        })
        .unwrap_or_default();
    let mut hooks = Vec::new();
    for repo in config.repos {
        for mut hook in repo.hooks {
            hook.repo = repo.repo.clone();
            hook.python = hook.python.or_else(|| config.default_language_version.get("python").cloned());
            if hook.stages.is_empty() {
                hook.stages = config.default_stages.clone();
            }
            hooks.push(hook);
        }
    }
    hooks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_keys_are_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let config = "repos:\n- repo: local\n  hooks:\n  - &a\n    id: a\n    stages: [manual]\n  \
                      - <<: *a\n    language: system\n";
        fs::write(dir.path().join(".pre-commit-config.yaml"), config).unwrap();
        let hooks = hooks(dir.path());
        assert_eq!(hooks.len(), 2);
        assert_eq!((hooks[1].id.as_str(), &hooks[1].stages), ("a", &hooks[0].stages));
        assert_eq!(hooks[1].language.as_deref(), Some("system"));
    }
}
