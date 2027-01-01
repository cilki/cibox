use super::search::{find_file, Dir};
use std::fs;

/// The first VHS tape in the repository that records something, relative to
/// the project root. One without an `Output` only holds settings for other
/// tapes to `Source`, and the vhs job skips it too.
pub(super) fn first_tape(dirs: &[Dir]) -> Option<String> {
    find_file(dirs, |path, name| {
        name.ends_with(".tape")
            && fs::read_to_string(path).is_ok_and(|tape| {
                tape.lines()
                    .any(|line| line.split_whitespace().next() == Some("Output"))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::super::search::directories;
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_only_a_tape_with_an_output_counts() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("common.tape"), "Set FontSize 20\n# Output a.gif\n").unwrap();
        fs::write(dir.path().join("notes.txt"), "Output a.gif\n").unwrap();
        assert_eq!(first_tape(&directories(dir.path())), None);

        fs::create_dir(dir.path().join("docs")).unwrap();
        fs::write(dir.path().join("docs/demo.tape"), "  Output docs/demo.gif\n").unwrap();
        assert_eq!(first_tape(&directories(dir.path())).as_deref(), Some("docs/demo.tape"));
    }
}
