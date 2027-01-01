use std::fs;
use std::path::{Path, PathBuf};

/// How deep below the project root the walk goes
const MAX_DEPTH: usize = 4;

/// Upper bound on directories visited, so detection stays fast even in a
/// pathologically wide tree
pub(super) const MAX_DIRS: usize = 512;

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

/// A directory of the project
pub(super) struct Dir {
    pub path: PathBuf,
    /// Its path relative to the project root, empty for the root itself
    pub rel: String,
    /// How many directories below the project root it is
    pub depth: usize,
    /// The names of everything in it but its directories
    pub files: Vec<String>,
}

/// The directories of the project at `root` within reach, the root first.
/// Listing them is most of what detection costs in a large repository, so
/// Android, shell script and VHS tape detection share one walk.
///
/// Breadth-first, so what is near the root comes before what is deep in the
/// tree, and is still there when the walk stops at [`MAX_DIRS`].
pub(super) fn directories(root: &Path) -> Vec<Dir> {
    let dir = |path, rel, depth| Dir { path, rel, depth, files: Vec::new() };
    let mut dirs = vec![dir(root.to_path_buf(), String::new(), 0)];
    let mut next = 0;
    while next < dirs.len() {
        let mut files = Vec::new();
        for entry in fs::read_dir(&dirs[next].path).into_iter().flatten().flatten() {
            let (Ok(name), Ok(file_type)) = (entry.file_name().into_string(), entry.file_type())
            else {
                continue;
            };
            if !file_type.is_dir() {
                files.push(name);
                continue;
            }
            let Dir { rel, depth, .. } = &dirs[next];
            let name = name.as_str();
            let hidden = name.starts_with('.') && !HIDDEN_PROJECT_DIRS.contains(&name);
            let skipped = hidden || SKIPPED_DIRS.contains(&name);
            if !skipped && *depth < MAX_DEPTH && dirs.len() < MAX_DIRS {
                dirs.push(dir(entry.path(), join(rel, name), depth + 1));
            }
        }
        dirs[next].files = files;
        next += 1;
    }
    dirs
}

/// The first file in `dirs` that `matches`, given its path and its name,
/// relative to the project root
pub(super) fn find_file(dirs: &[Dir], matches: impl Fn(&Path, &str) -> bool) -> Option<String> {
    dirs.iter().find_map(|dir| {
        let name = dir.files.iter().find(|name| matches(&dir.path.join(name), name))?;
        Some(join(&dir.rel, name))
    })
}

/// The path of `name` in the directory `rel`
fn join(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else {
        format!("{rel}/{name}")
    }
}
