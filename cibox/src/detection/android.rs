use super::search::Dir;
use crate::config::android::{is_safe_path_component, is_valid_project_dir};
use cargo_toml::Manifest;
use std::fs;
use std::path::Path;

/// How deep below the project root a Gradle root may be
const MAX_DEPTH: usize = 3;

/// Facts about a Gradle Android project, possibly nested in the repository
#[derive(Debug, Clone, Default)]
pub struct AndroidFacts {
    /// The Gradle root (the directory holding `gradlew`), relative to the
    /// project root; `.` for the root itself. Shell-safe: a project in a path
    /// that could not be interpolated into a command yields no facts.
    pub dir: String,
    /// The module containing `src/main/AndroidManifest.xml`, relative to
    /// `dir`; usually `app`
    pub app_module: String,
    /// The directory of a `Cargo.toml` declaring a cdylib crate adjacent to
    /// `dir` (its parent), relative to the project root — the signal that a
    /// cargo-ndk pre-build must produce the JNI libraries before Gradle runs
    pub rust_dir: Option<String>,
    /// `minSdk` parsed from the app module's build.gradle(.kts), which
    /// becomes cargo-ndk's `--platform`
    pub min_sdk: Option<u32>,
}

/// The Gradle root of the repository nearest its own root, among the
/// directories of the project
pub(super) fn gather(dirs: &[Dir]) -> Option<AndroidFacts> {
    dirs.iter()
        .filter(|dir| dir.depth <= MAX_DEPTH && dir.files.iter().any(|name| name == "gradlew"))
        .find_map(gather_at)
}

/// The facts of a directory with a `gradlew`, if it is a Gradle root with an
/// Android application module
fn gather_at(Dir { path, rel, .. }: &Dir) -> Option<AndroidFacts> {
    let has = |file: &str| path.join(file).is_file();
    if !has("gradlew") || !(has("settings.gradle") || has("settings.gradle.kts")) {
        return None;
    }
    let dir = if rel.is_empty() { "." } else { rel };
    if !is_valid_project_dir(dir) {
        return None;
    }
    let app_module = find_app_module(path)?;

    Some(AndroidFacts {
        dir: dir.to_string(),
        min_sdk: min_sdk(&path.join(&app_module)),
        rust_dir: rust_dir(path, rel),
        app_module,
    })
}

/// The module directory containing an Android manifest. `app` is the
/// conventional name, so it wins over whatever else a multi-module project
/// holds; beyond that, directory iteration order decides.
fn find_app_module(dir: &Path) -> Option<String> {
    let is_module = |name: &str| {
        dir.join(name)
            .join("src/main/AndroidManifest.xml")
            .is_file()
    };
    if is_module("app") {
        return Some("app".to_string());
    }
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|name| is_safe_path_component(name))
        .find(|name| is_module(name))
}

/// `minSdk` from the module's build.gradle(.kts). The value becomes
/// cargo-ndk's `--platform` in a generated `run:` step, so only a bare
/// number is accepted — anything else means the fact is better off absent
/// and cargo-ndk falls back to its own default.
fn min_sdk(module: &Path) -> Option<u32> {
    let contents = fs::read_to_string(module.join("build.gradle"))
        .or_else(|_| fs::read_to_string(module.join("build.gradle.kts")))
        .ok()?;
    contents.lines().find_map(|line| {
        let rest = line
            .trim_start()
            .strip_prefix("minSdkVersion")
            .or_else(|| line.trim_start().strip_prefix("minSdk"))?;
        let value = rest.trim_start().trim_start_matches('=').trim();
        value
            .parse::<u32>()
            .ok()
            .filter(|sdk| (1..=99).contains(sdk))
    })
}

/// The parent of the Gradle root, if it holds a cdylib crate — the layout of
/// a Rust app wrapped in a Gradle shell (`<crate>/android`, or `android` at
/// the root of the crate itself)
fn rust_dir(dir: &Path, rel: &str) -> Option<String> {
    // A Gradle root at the project root has no parent inside the project
    if rel.is_empty() {
        return None;
    }
    let parent_rel = match rel.rsplit_once('/') {
        Some((parent, _)) => parent.to_string(),
        None => ".".to_string(),
    };
    let contents = fs::read_to_string(dir.parent()?.join("Cargo.toml")).ok()?;
    let manifest = Manifest::from_str(&contents).ok()?;
    manifest
        .lib
        .as_ref()
        .is_some_and(|lib| lib.crate_type.iter().any(|t| t == "cdylib"))
        .then_some(parent_rel)
}

#[cfg(test)]
mod tests {
    use super::super::search::{directories, MAX_DIRS};
    use super::*;
    use tempfile::{tempdir, TempDir};

    /// A Gradle root at `rel` below `root`: the launcher, the settings file,
    /// and an `app` module with a manifest — the three things detection
    /// looks for
    fn gradle_root(root: &Path, rel: &str) {
        let dir = root.join(rel);
        fs::create_dir_all(dir.join("app/src/main")).unwrap();
        fs::write(dir.join("gradlew"), "#!/bin/sh\n").unwrap();
        fs::write(dir.join("settings.gradle"), "rootProject.name = 'app'\n").unwrap();
        fs::write(dir.join("app/src/main/AndroidManifest.xml"), "<manifest/>").unwrap();
    }

    /// `count` empty directories directly below `root`, named so that none of
    /// them is skipped by the walk
    fn wide(root: &Path, count: usize) {
        for i in 0..count {
            fs::create_dir_all(root.join(format!("pkg{i}"))).unwrap();
        }
    }

    fn gather(root: &Path) -> Option<AndroidFacts> {
        super::gather(&directories(root))
    }

    fn project() -> TempDir {
        tempdir().unwrap()
    }

    #[test]
    fn test_no_gradle_project() {
        let dir = project();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_gradle_root_at_the_project_root() {
        let dir = project();
        gradle_root(dir.path(), ".");
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.dir, ".");
        assert_eq!(facts.app_module, "app");
        // Only a nested root can have a crate above it
        assert_eq!(facts.rust_dir, None);
    }

    #[test]
    fn test_nested_gradle_root_keeps_its_path() {
        let dir = project();
        gradle_root(dir.path(), "a/b/android");
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.dir, "a/b/android");
    }

    /// The directories come breadth-first, so the root nearest the project
    /// root wins however they are ordered on disk
    #[test]
    fn test_shallowest_gradle_root_wins() {
        let dir = project();
        gradle_root(dir.path(), "zzz/deeper/android");
        gradle_root(dir.path(), "aaa");
        assert_eq!(gather(dir.path()).unwrap().dir, "aaa");
    }

    #[test]
    fn test_gradle_root_past_the_depth_limit_is_not_found() {
        let dir = project();
        gradle_root(dir.path(), "a/b/c/android");
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_build_output_and_dependency_trees_are_not_searched() {
        for skipped in ["build", "target", "node_modules", "vendor", ".hidden"] {
            let dir = project();
            gradle_root(dir.path(), &format!("{skipped}/android"));
            assert!(
                gather(dir.path()).is_none(),
                "a Gradle root under {skipped} was taken for the project's"
            );
        }
    }

    /// A path that couldn't be interpolated into a shell command is not taken
    /// for a Gradle root, so nothing unquotable reaches the generated pipeline
    #[test]
    fn test_gradle_root_in_an_unsafe_path_is_not_found() {
        let dir = project();
        gradle_root(dir.path(), "my project");
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_gradlew_without_settings_is_not_a_gradle_root() {
        let dir = project();
        gradle_root(dir.path(), "android");
        fs::remove_file(dir.path().join("android/settings.gradle")).unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_settings_without_gradlew_is_not_a_gradle_root() {
        let dir = project();
        gradle_root(dir.path(), "android");
        fs::remove_file(dir.path().join("android/gradlew")).unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_kotlin_settings_file_counts() {
        let dir = project();
        gradle_root(dir.path(), "android");
        let settings = dir.path().join("android/settings.gradle");
        fs::rename(&settings, settings.with_extension("gradle.kts")).unwrap();
        assert_eq!(gather(dir.path()).unwrap().dir, "android");
    }

    /// The markers are read off the directory listing, where a symlink's own
    /// type says nothing about what it points at
    #[test]
    #[cfg(unix)]
    fn test_symlinked_gradlew_counts() {
        let dir = project();
        gradle_root(dir.path(), "android");
        let gradlew = dir.path().join("android/gradlew");
        fs::rename(&gradlew, dir.path().join("android/gradlew.real")).unwrap();
        std::os::unix::fs::symlink("gradlew.real", &gradlew).unwrap();
        assert_eq!(gather(dir.path()).unwrap().dir, "android");
    }

    #[test]
    fn test_module_other_than_app_is_found() {
        let dir = project();
        gradle_root(dir.path(), "android");
        fs::rename(
            dir.path().join("android/app"),
            dir.path().join("android/mobile"),
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert_eq!(facts.app_module, "mobile");
    }

    /// A Gradle root with no module holding a manifest is not an Android
    /// project, and the walk goes on looking for one that is
    #[test]
    fn test_gradle_root_without_a_manifest_is_passed_over() {
        let dir = project();
        gradle_root(dir.path(), "aaa");
        fs::remove_file(dir.path().join("aaa/app/src/main/AndroidManifest.xml")).unwrap();
        gradle_root(dir.path(), "bbb");
        assert_eq!(gather(dir.path()).unwrap().dir, "bbb");
    }

    #[test]
    fn test_rust_wrapper_layout_names_the_crate_directory() {
        let dir = project();
        gradle_root(dir.path(), "android");
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n",
        )
        .unwrap();
        assert_eq!(gather(dir.path()).unwrap().rust_dir.as_deref(), Some("."));
    }

    #[test]
    fn test_a_plain_crate_above_the_gradle_root_is_not_a_cargo_ndk_build() {
        let dir = project();
        gradle_root(dir.path(), "android");
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        assert_eq!(gather(dir.path()).unwrap().rust_dir, None);
    }

    #[test]
    fn test_min_sdk_comes_from_the_app_module() {
        let dir = project();
        gradle_root(dir.path(), "android");
        fs::write(
            dir.path().join("android/app/build.gradle"),
            "android {\n    minSdk = 26\n}\n",
        )
        .unwrap();
        assert_eq!(gather(dir.path()).unwrap().min_sdk, Some(26));
    }

    #[test]
    fn test_min_sdk_that_is_not_a_bare_number_is_absent() {
        let dir = project();
        gradle_root(dir.path(), "android");
        fs::write(
            dir.path().join("android/app/build.gradle"),
            "android {\n    minSdk = libs.versions.minSdk.get()\n}\n",
        )
        .unwrap();
        assert_eq!(gather(dir.path()).unwrap().min_sdk, None);
    }

    /// Past the bound the walk gives up rather than reading an arbitrarily
    /// wide tree, so a root the first [`MAX_DIRS`] directories don't reach is
    /// not found
    #[test]
    fn test_gradle_root_past_the_directory_bound_is_not_found() {
        let dir = project();
        wide(dir.path(), MAX_DIRS + 8);
        gradle_root(dir.path(), "pkg0/android");
        assert!(gather(dir.path()).is_none());
    }
}
