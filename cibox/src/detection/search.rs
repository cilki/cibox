use std::fs;
use std::path::{Path, PathBuf};

/// How deep below the project root the walk looks for a file
const MAX_DEPTH: usize = 4;

/// Upper bound on directories visited, so detection stays fast even in a
/// pathologically wide tree
const MAX_DIRS: usize = 512;

/// Directories that never hold the project's own files: dependency trees,
/// build output, and virtualenvs. Hidden directories are skipped too (that
/// covers `.git`, `.venv`, `.zig-cache` and the tool homes the generated jobs
/// cache inside the checkout), except the ones below.
const SKIPPED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "vendor",
    "venv",
    "build",
    "dist",
    "zig-out",
];

/// Hidden directories that do hold the project's files
const HIDDEN_PROJECT_DIRS: &[&str] = &[".github", ".gitea", ".circleci", ".githooks"];

/// The first file within reach that `matches`, given its path and its name,
/// relative to the project root.
///
/// Breadth-first, a level at a time, so a file near the root is found
/// without reading the rest of the tree.
pub(super) fn find_file(path: &Path, matches: impl Fn(&Path, &str) -> bool) -> Option<String> {
    let mut frontier: Vec<(PathBuf, String)> = vec![(path.to_path_buf(), String::new())];
    let mut budget = MAX_DIRS;

    for depth in 0..=MAX_DEPTH {
        let mut next = Vec::new();
        for (dir, rel) in frontier {
            if budget == 0 {
                return None;
            }
            budget -= 1;
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                let child_rel = if rel.is_empty() {
                    name.to_string()
                } else {
                    format!("{rel}/{name}")
                };
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    let hidden = name.starts_with('.') && !HIDDEN_PROJECT_DIRS.contains(&name);
                    if depth < MAX_DEPTH && !hidden && !SKIPPED_DIRS.contains(&name) {
                        next.push((entry.path(), child_rel));
                    }
                    continue;
                }
                if matches(&entry.path(), name) {
                    return Some(child_rel);
                }
            }
        }
        if next.is_empty() {
            return None;
        }
        frontier = next;
    }
    None
}
