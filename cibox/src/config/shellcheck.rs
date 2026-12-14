//! ShellCheck check codes.
//!
//! The shellcheck rule's `exclude` knob is interpolated into the lint step's
//! command line (`shellcheck --exclude=SC2086,SC1091 -- ...`), so every code
//! is checked here before it can reach a command: [`is_valid_code`] guards
//! the codes the user wrote in cibox.ron (a malformed one is a config error,
//! reported by `parse_config`), and [`coerce_code`] turns what someone types
//! into the editor — `2086`, `sc2086` — into that one spelling.

/// Whether `code` is a ShellCheck check code as cibox.ron takes it: `SC`
/// followed by four digits, e.g. "SC2086"
pub fn is_valid_code(code: &str) -> bool {
    code.strip_prefix("SC")
        .is_some_and(|digits| digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// The check code `raw` names, spelled as [`is_valid_code`] wants it:
/// surrounding whitespace dropped, the `SC` prefix uppercased or added.
/// `None` when `raw` isn't a code at all.
pub fn coerce_code(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let digits = match raw.get(..2) {
        Some(prefix) if prefix.eq_ignore_ascii_case("sc") => &raw[2..],
        _ => raw,
    };
    let code = format!("SC{digits}");
    is_valid_code(&code).then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_codes() {
        for code in ["SC2086", "SC1091", "SC3043"] {
            assert!(is_valid_code(code), "{code}");
        }
        for code in [
            "",
            "SC",
            "2086",
            "sc2086",
            "SC208",
            "SC20866",
            "SC2086 ",
            "SC20x6",
            "SC2086,SC1091",
        ] {
            assert!(!is_valid_code(code), "{code:?}");
        }
    }

    #[test]
    fn test_coerce_code() {
        assert_eq!(coerce_code("SC2086").as_deref(), Some("SC2086"));
        assert_eq!(coerce_code(" 2086 ").as_deref(), Some("SC2086"));
        assert_eq!(coerce_code("sc1091").as_deref(), Some("SC1091"));
        assert_eq!(coerce_code("Sc1091").as_deref(), Some("SC1091"));
        for raw in ["", "SC", "x2086", "20866", "2086; id", "é2086"] {
            assert_eq!(coerce_code(raw), None, "{raw:?}");
        }
    }
}
