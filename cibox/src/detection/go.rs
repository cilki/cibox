use std::fs;
use std::path::Path;

/// Facts about a Go project (go.mod, go.work)
#[derive(Debug, Clone, Default)]
pub struct GoFacts {
    /// The module at the root. A workspace may have none there.
    pub module_path: Option<String>,
    /// Whether a go.work at the root names the project's modules
    pub is_workspace: bool,
}

pub(super) fn gather(path: &Path) -> Option<GoFacts> {
    let go_mod = fs::read_to_string(path.join("go.mod")).ok();
    let is_workspace = path.join("go.work").is_file() && !ignores_go_work(path);
    if go_mod.is_none() && !is_workspace {
        return None;
    }
    let module_path = go_mod.and_then(|contents| {
        contents
            .lines()
            .find_map(|line| line.trim().strip_prefix("module "))
            .map(|m| m.trim().to_string())
    });
    Some(GoFacts {
        module_path,
        is_workspace,
    })
}

/// Whether the root .gitignore names go.work, as GitHub's template for Go
/// does. Such a file is the developer's own, and CI never sees it.
fn ignores_go_work(path: &Path) -> bool {
    fs::read_to_string(path.join(".gitignore")).is_ok_and(|contents| {
        contents
            .lines()
            .any(|line| matches!(line.trim(), "go.work" | "/go.work"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_no_go_mod() {
        let dir = tempdir().unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_module_path_parsed() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("go.mod"),
            "module github.com/foo/bar\n\ngo 1.23\n",
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.module_path.as_deref(), Some("github.com/foo/bar"));
        assert!(!facts.is_workspace);
    }

    #[test]
    fn test_workspace_needs_no_module_at_the_root() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("go.work"), "go 1.24\n\nuse ./app\n").unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.module_path, None);
        assert!(facts.is_workspace);
    }

    #[test]
    fn test_an_ignored_go_work_does_not_count() {
        for ignore in ["go.work", "/go.work"] {
            let dir = tempdir().unwrap();
            fs::write(dir.path().join("go.work"), "go 1.24\n\nuse ./app\n").unwrap();
            fs::write(dir.path().join(".gitignore"), format!("bin/\n{ignore}\n")).unwrap();
            assert!(gather(dir.path()).is_none(), "{ignore}");

            fs::write(dir.path().join("go.mod"), "module example.com/m\n").unwrap();
            assert!(!gather(dir.path()).unwrap().is_workspace, "{ignore}");
        }
    }
}
