use std::fs;
use std::path::Path;

/// Whether the project says it uses blockwatch: a `blockwatch.toml` at the
/// root, or a blockwatch hook in the pre-commit configuration.
///
/// Tags in comments are all blockwatch needs, but they don't count. Finding
/// them means reading every file, and `<block` is also just markup.
pub(super) fn is_used(path: &Path) -> bool {
    path.join("blockwatch.toml").is_file()
        || fs::read_to_string(path.join(".pre-commit-config.yaml"))
            .is_ok_and(|config| has_hook(&config))
}

/// Whether a pre-commit configuration runs blockwatch, from its own
/// repository or as a local hook. The ids are `blockwatch` and
/// `blockwatch-commit-msg`.
fn has_hook(config: &str) -> bool {
    let Ok(config) = serde_yaml::from_str::<serde_yaml::Value>(config) else {
        return false;
    };
    let items = |value: &serde_yaml::Value, key: &str| {
        let items = value.get(key).and_then(|v| v.as_sequence());
        items.cloned().unwrap_or_default()
    };
    items(&config, "repos")
        .iter()
        .flat_map(|repo| items(repo, "hooks"))
        .filter_map(|hook| hook.get("id")?.as_str().map(str::to_string))
        .any(|id| id == "blockwatch" || id == "blockwatch-commit-msg")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_config_file_counts_and_tags_do_not() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.sh"), "# <block keep-sorted>\n# </block>\n").unwrap();
        assert!(!is_used(dir.path()));
        fs::write(dir.path().join("blockwatch.toml"), "").unwrap();
        assert!(is_used(dir.path()));
    }

    #[test]
    fn test_pre_commit_hook_counts() {
        for (config, expected) in [
            (
                "repos:\n- repo: https://github.com/mennanov/blockwatch\n  rev: v0.23.4\n  hooks:\n  - id: blockwatch\n",
                true,
            ),
            (
                "repos:\n- repo: local\n  hooks:\n  - id: fmt\n  - id: blockwatch-commit-msg\n",
                true,
            ),
            ("repos:\n- repo: local\n  hooks:\n  - id: fmt\n  # - id: blockwatch\n", false),
            ("repos: blockwatch\n", false),
            ("repos: [", false),
            ("", false),
        ] {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join(".pre-commit-config.yaml"), config).unwrap();
            assert_eq!(is_used(dir.path()), expected, "{config}");
        }
    }
}
