use regex::Regex;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

/// Facts about a C/C++ project built with CMake (CMakeLists.txt)
#[derive(Debug, Clone, Default)]
pub struct CmakeFacts {
    /// Whether the root CMakeLists.txt registers tests with ctest
    pub has_tests: bool,
    /// Whether a .clang-format file is present
    pub has_clang_format: bool,
}

pub(super) fn gather(path: &Path) -> Option<CmakeFacts> {
    let contents = fs::read_to_string(path.join("CMakeLists.txt")).ok()?;
    Some(CmakeFacts {
        has_tests: registers_tests(&contents),
        has_clang_format: path.join(".clang-format").is_file(),
    })
}

/// Whether a CMakeLists.txt calls `enable_testing()` or `include(CTest)`.
///
/// CMake command names are case-insensitive (`ENABLE_TESTING()` is as valid
/// as `enable_testing()`, and common in older projects). A call in a comment
/// or in a string registers nothing, so those are blanked out first.
fn registers_tests(contents: &str) -> bool {
    // An escape, a quoted argument, a bracket argument or comment (`[[ ]]`,
    // `#[==[ ]==]`) or a line comment, whichever starts first: each may
    // contain what opens another
    static NOT_CODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r##"(?s)\\.|"(?:[^"\\]|\\.)*"?|#?\[\[.*?\]\]|#?\[=+\[.*?\]=+\]|#[^\n]*"##)
            .unwrap()
    });
    static CALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i-u)\b(?:enable_testing\s*\(|include\s*\(\s*ctest[\s)])").unwrap()
    });
    CALL.is_match(&NOT_CODE.replace_all(contents, " "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_no_cmakelists() {
        let dir = tempdir().unwrap();
        assert!(gather(dir.path()).is_none());
    }

    #[test]
    fn test_cmakelists_without_tests() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.20)\nproject(app)\n",
        )
        .unwrap();
        let facts = gather(dir.path()).unwrap();
        assert!(!facts.has_tests);
        assert!(!facts.has_clang_format);
    }

    #[test]
    fn test_enable_testing_detected() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("CMakeLists.txt"),
            "project(app)\nenable_testing()\nadd_test(NAME t COMMAND t)\n",
        )
        .unwrap();
        assert!(gather(dir.path()).unwrap().has_tests);
    }

    #[test]
    fn test_include_ctest_detected() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("CMakeLists.txt"),
            "project(app)\ninclude(CTest)\n",
        )
        .unwrap();
        assert!(gather(dir.path()).unwrap().has_tests);
    }

    #[test]
    fn test_command_names_are_case_insensitive() {
        assert!(registers_tests("PROJECT(app)\nENABLE_TESTING()\n"));
        assert!(registers_tests("INCLUDE(CTest)\n"));
        assert!(registers_tests("Include ( CTest )\n"));
        assert!(registers_tests("enable_testing ()\n"));
    }

    #[test]
    fn test_commented_out_calls_register_nothing() {
        assert!(!registers_tests("# enable_testing()\nproject(app)\n"));
        assert!(!registers_tests("project(app) # include(CTest) later\n"));
        assert!(!registers_tests(
            "#[[\nenable_testing()\n]]\n#[==[ include(CTest) ]==]\nproject(app)\n"
        ));
        // Code after a bracket comment is still read.
        assert!(registers_tests("#[[ disabled ]] enable_testing()\n"));
        // A `#` inside a quoted argument is not a comment.
        assert!(registers_tests(
            "message(\"build #1 \\\" done\")\nenable_testing()\n"
        ));
        // An escaped quote outside one doesn't open it.
        assert!(registers_tests(
            "add_definitions(-DVERSION=\\\"1\\\")\nenable_testing()\nset(A \"b\")\n"
        ));
        // A call in a string is text.
        assert!(!registers_tests("message(\"no enable_testing() here\")\n"));
        assert!(!registers_tests("file(WRITE a [=[\ninclude(CTest)\n]=])\n"));
    }

    #[test]
    fn test_lookalikes_register_nothing() {
        assert!(!registers_tests("set(MY_enable_testing ON)\n"));
        assert!(!registers_tests("include(CTestUseLaunchers)\n"));
        assert!(!registers_tests("check_include_file(ctest.h HAVE_CTEST)\n"));
        assert!(!registers_tests(
            "option(BUILD_TESTING \"enable_testing\" ON)\n"
        ));
    }

    #[test]
    fn test_clang_format_detected() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("CMakeLists.txt"), "project(app)\n").unwrap();
        fs::write(dir.path().join(".clang-format"), "BasedOnStyle: LLVM\n").unwrap();
        assert!(gather(dir.path()).unwrap().has_clang_format);
    }
}
