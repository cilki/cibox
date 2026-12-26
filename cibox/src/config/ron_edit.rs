//! Saving cibox.ron without losing what the user wrote in it.
//!
//! The editor changes one override at a time, but [`serialize_config`]
//! writes a document from scratch: every comment, the notes beside an
//! override and the commented-out knobs the documented examples suggest,
//! went with the first toggle. [`update_document`] rewrites only the
//! top-level fields whose value changed, removes the ones that went back to
//! their defaults and appends new ones, and leaves every other byte of the
//! file as it was.

use super::{parse_config, serialize_config, CiboxConfig};
use anyhow::Result;
use std::ops::Range;

/// The text of `original` updated to say what `config` says.
///
/// A top-level field whose value `config` doesn't change keeps its text,
/// comments and layout included. A changed field is replaced with its
/// serialized form, which loses the comments inside that field only. A
/// document this can't make sense of, or an edit that wouldn't read back as
/// `config`, gets the whole document serialized instead.
pub fn update_document(original: &str, config: &CiboxConfig) -> Result<String> {
    let serialized = serialize_config(config)?;
    Ok(splice(original, config, &serialized).unwrap_or(serialized))
}

fn splice(original: &str, config: &CiboxConfig, serialized: &str) -> Option<String> {
    let before = serialize_config(&parse_config(original).ok()?).ok()?;
    let doc = scan(original)?;
    let old = scan(&before)?;
    let new = scan(serialized)?;
    let old_text = |name: &str| old.field(name).map(|f| &before[f.value_range()]);
    let new_text = |name: &str| new.field(name).map(|f| &serialized[f.value_range()]);

    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    for field in &doc.fields {
        match (old_text(&field.name), new_text(&field.name)) {
            (old, new) if old == new => {}
            (_, None) => edits.push((deletion(original, field), String::new())),
            (_, Some(new)) => edits.push((field.value_range(), new.to_string())),
        }
    }

    let added: String = new
        .fields
        .iter()
        .filter(|f| doc.field(&f.name).is_none())
        .map(|f| format!("    {},\n", &serialized[f.value_range()]))
        .collect();
    if !added.is_empty() {
        // Before the line the closing paren is on, so the comments between
        // the last field and the paren stay where they are
        let line_start = original[..doc.close].rfind('\n').map_or(0, |i| i + 1);
        if original[line_start..doc.close].trim().is_empty() && line_start > doc.open {
            edits.push((line_start..line_start, added));
        } else {
            edits.push((doc.close..doc.close, format!("\n{added}")));
        }
        // Pushed after the insertion: at the same offset it has to end up
        // in front of it
        if let Some(last) = doc.fields.last() {
            let removed = new_text(&last.name).is_none() && old_text(&last.name).is_some();
            if !last.comma && !removed {
                edits.push((last.end..last.end, ",".to_string()));
            }
        }
    }

    let mut out = original.to_string();
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    for (range, text) in edits {
        out.replace_range(range, &text);
    }
    // Anything the scan got wrong shows up here rather than in the file
    (parse_config(&out).ok()? == *config).then_some(out)
}

/// The span of a field to delete: the whole line when nothing else is on
/// it, otherwise the field, its comma and the blanks after them
fn deletion(text: &str, field: &Field) -> Range<usize> {
    let line_start = text[..field.start].rfind('\n').map_or(0, |i| i + 1);
    let rest = &text[field.after..];
    let line_end = rest.find('\n').map_or(text.len(), |i| field.after + i + 1);
    if text[line_start..field.start].trim().is_empty()
        && text[field.after..line_end].trim().is_empty()
    {
        line_start..line_end
    } else {
        let blanks = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        field.start..field.after + blanks
    }
}

/// The top-level fields of a cibox.ron document, by byte offset
struct Document {
    /// Offset of the opening paren
    open: usize,
    /// Offset of the closing paren
    close: usize,
    fields: Vec<Field>,
}

impl Document {
    fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.name == name)
    }
}

struct Field {
    name: String,
    /// Offset of the field name
    start: usize,
    /// Offset just past the value
    end: usize,
    /// Offset just past the comma after the value, or `end` without one
    after: usize,
    comma: bool,
}

impl Field {
    /// `name: value`, the part a changed field's new text replaces
    fn value_range(&self) -> Range<usize> {
        self.start..self.end
    }
}

/// Find the top-level fields of a RON struct document: an optional
/// `#![enable(..)]` header and struct name, then `(name: value, ...)`.
/// `None` for anything else.
fn scan(text: &str) -> Option<Document> {
    let b = text.as_bytes();
    let mut i = skip_trivia(b, 0)?;
    while b.get(i) == Some(&b'#') {
        i = skip_trivia(b, i + 1)?;
        if b.get(i) == Some(&b'!') {
            i = skip_trivia(b, i + 1)?;
        }
        if b.get(i) != Some(&b'[') {
            return None;
        }
        i = skip_trivia(b, skip_group(b, i)?)?;
    }
    if b.get(i).is_some_and(|c| is_ident(*c)) {
        i = skip_trivia(b, token_end(b, i)?)?;
    }
    if b.get(i) != Some(&b'(') {
        return None;
    }
    let open = i;
    let mut fields = Vec::new();
    i += 1;
    loop {
        i = skip_trivia(b, i)?;
        match b.get(i)? {
            b')' => break,
            c if is_ident(*c) => {}
            _ => return None,
        }
        let start = i;
        let name_end = token_end(b, i)?;
        i = skip_trivia(b, name_end)?;
        if b.get(i) != Some(&b':') {
            return None;
        }
        let (end, next) = skip_value(b, skip_trivia(b, i + 1)?)?;
        let comma = b.get(next) == Some(&b',');
        let after = if comma { next + 1 } else { end };
        fields.push(Field {
            name: text[start..name_end].to_string(),
            start,
            end,
            after,
            comma,
        });
        i = after;
    }
    Some(Document {
        open,
        close: i,
        fields,
    })
}

/// Skip one value starting at `i`, up to the `,` or `)` that ends it at
/// this depth. Returns the offset past its last token and the offset of the
/// token after it.
fn skip_value(b: &[u8], mut i: usize) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut end = None;
    loop {
        let c = *b.get(i)?;
        if depth == 0 && matches!(c, b',' | b')') {
            return Some((end?, i));
        }
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.checked_sub(1)?,
            _ => {}
        }
        let token = token_end(b, i)?;
        end = Some(token);
        i = skip_trivia(b, token)?;
    }
}

/// Offset just past the bracketed group starting at `i`
fn skip_group(b: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 0usize;
    loop {
        match *b.get(i)? {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.checked_sub(1)?,
            _ => {}
        }
        i = token_end(b, i)?;
        if depth == 0 {
            return Some(i);
        }
        i = skip_trivia(b, i)?;
    }
}

/// Offset just past the token starting at `i`
fn token_end(b: &[u8], i: usize) -> Option<usize> {
    let c = *b.get(i)?;
    // Raw strings: r"..", r#".."#, br#".."#
    let raw = match c {
        b'r' => Some(i + 1),
        b'b' if b.get(i + 1) == Some(&b'r') => Some(i + 2),
        _ => None,
    };
    if let Some(mut j) = raw {
        let hashes = b[j..].iter().take_while(|c| **c == b'#').count();
        j += hashes;
        if b.get(j) == Some(&b'"') {
            let closing: Vec<u8> = std::iter::once(b'"')
                .chain(std::iter::repeat_n(b'#', hashes))
                .collect();
            let len = b[j + 1..]
                .windows(closing.len())
                .position(|w| w == closing)?;
            return Some(j + 1 + len + closing.len());
        }
    }
    let quoted = match c {
        b'"' | b'\'' => Some(i),
        b'b' if matches!(b.get(i + 1), Some(b'"' | b'\'')) => Some(i + 1),
        _ => None,
    };
    if let Some(q) = quoted {
        let quote = b[q];
        let mut j = q + 1;
        loop {
            match *b.get(j)? {
                b'\\' => j += 2,
                c if c == quote => return Some(j + 1),
                _ => j += 1,
            }
        }
    }
    if is_ident(c) {
        return Some(
            i + b[i..]
                .iter()
                .take_while(|c| is_ident(**c) || matches!(c, b'.' | b'+' | b'-'))
                .count(),
        );
    }
    Some(i + 1)
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Skip whitespace and comments (`//` lines, nested `/* */` blocks).
/// `None` for an unterminated block comment.
fn skip_trivia(b: &[u8], mut i: usize) -> Option<usize> {
    loop {
        match (b.get(i), b.get(i + 1)) {
            (Some(c), _) if c.is_ascii_whitespace() => i += 1,
            (Some(b'/'), Some(b'/')) => {
                i += b[i..]
                    .iter()
                    .position(|c| *c == b'\n')
                    .unwrap_or(b.len() - i);
            }
            (Some(b'/'), Some(b'*')) => {
                let mut depth = 0usize;
                loop {
                    match (b.get(i)?, b.get(i + 1)) {
                        (b'/', Some(b'*')) => {
                            depth += 1;
                            i += 2;
                        }
                        (b'*', Some(b'/')) => {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => i += 1,
                    }
                }
            }
            _ => return Some(i),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DockerImages;

    fn update(original: &str, edit: impl FnOnce(&mut CiboxConfig)) -> String {
        let mut config = parse_config(original).unwrap();
        edit(&mut config);
        let out = update_document(original, &config).unwrap();
        assert_eq!(parse_config(&out).unwrap(), config, "{out}");
        out
    }

    const DOCUMENT: &str = r#"(
    // pinned because the runners are slow
    python_test: (versions: ["3.13"]),

    nix: (
        packages: ["openssl"],
        // shell: "import ./shell.nix { }",
    ),
    /* not ready yet */
)
"#;

    #[test]
    fn test_unchanged_fields_keep_their_comments_and_layout() {
        let out = update(DOCUMENT, |c| c.rust_fmt.enabled = Some(false));
        assert_eq!(
            out,
            r#"(
    // pinned because the runners are slow
    python_test: (versions: ["3.13"]),

    nix: (
        packages: ["openssl"],
        // shell: "import ./shell.nix { }",
    ),
    /* not ready yet */
    rust_fmt: (
        enabled: false,
    ),
)
"#
        );
    }

    #[test]
    fn test_a_changed_field_is_replaced_in_place() {
        let out = update(DOCUMENT, |c| {
            c.python_test.versions = Some(vec!["3.12".into(), "3.13".into()])
        });
        assert!(
            out.starts_with("(\n    // pinned because the runners are slow\n    python_test: (\n"),
            "{out}"
        );
        assert!(
            out.contains("// shell: \"import ./shell.nix { }\""),
            "{out}"
        );
        assert!(out.ends_with("    /* not ready yet */\n)\n"), "{out}");
    }

    #[test]
    fn test_a_field_back_at_its_defaults_is_removed_with_its_line() {
        let out = update(DOCUMENT, |c| c.python_test.versions = None);
        assert_eq!(
            out,
            r#"(
    // pinned because the runners are slow

    nix: (
        packages: ["openssl"],
        // shell: "import ./shell.nix { }",
    ),
    /* not ready yet */
)
"#
        );
    }

    #[test]
    fn test_one_line_documents() {
        assert_eq!(
            update("(rust_fmt: (enabled: false))", |c| c.gitleaks.enabled =
                Some(true)),
            "(rust_fmt: (enabled: false),\n    gitleaks: (\n        enabled: true,\n    ),\n)"
        );
        assert_eq!(
            update("()", |c| c.gitleaks.enabled = Some(true)),
            "(\n    gitleaks: (\n        enabled: true,\n    ),\n)"
        );
        assert_eq!(
            update(
                "(rust_fmt: (enabled: false), gitleaks: (enabled: true))",
                |c| { c.rust_fmt.enabled = None }
            ),
            "(gitleaks: (enabled: true))"
        );
    }

    #[test]
    fn test_strings_and_comments_that_look_like_syntax() {
        let original = r##"#![enable(implicit_some)]
(
    // a ) here, and a "quote
    docker_build: (images: "a/b"), /* ( /* nested ) */ */
    nix: (shell: r#"import ./shell.nix { x = ")"; }"#),
)"##;
        let out = update(original, |c| c.rust_fmt.enabled = Some(false));
        assert!(out.starts_with(&original[..original.len() - 1]), "{out}");
        assert!(
            out.ends_with("    rust_fmt: (\n        enabled: false,\n    ),\n)"),
            "{out}"
        );
    }

    #[test]
    fn test_unknown_shapes_are_serialized_whole() {
        let mut config = CiboxConfig::default();
        config.rust_fmt.enabled = Some(false);
        let serialized = serialize_config(&config).unwrap();
        // Not a document cibox can read: nothing to keep
        assert_eq!(update_document("(rust_fmt: ", &config).unwrap(), serialized);
        assert_eq!(update_document("", &config).unwrap(), serialized);
    }

    #[test]
    fn test_a_map_knob_is_rewritten_in_place() {
        let original = "(\n    // keep\n    docker_build: (images: {\"a\": \"x/a\", \"b\": \"x/b\"}),\n    // this too\n    rust_fmt: (enabled: false),\n)\n";
        let mut config = parse_config(original).unwrap();
        let Some(DockerImages::Stages(stages)) = &mut config.docker_build.images else {
            panic!("{:?}", config.docker_build.images);
        };
        stages.remove("a");
        let updated = update_document(original, &config).unwrap();
        assert!(updated.contains("// keep"), "{updated}");
        assert!(updated.contains("// this too"), "{updated}");
        assert_eq!(parse_config(&updated).unwrap(), config);
    }
}
