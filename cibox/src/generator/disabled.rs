//! Commented-out ("disabled") jobs in an existing pipeline file.
//!
//! Users disable a cibox job by commenting its block out; `cibox update`
//! keeps regenerating the commented content so it is current when
//! uncommented. This module finds those blocks and converts between the
//! commented and plain forms. A block starts at the key of a managed job and
//! runs over the comment lines indented below it, and `serde_yaml` has the
//! last word: it is a disabled job only if it parses to one once uncommented.

use crate::config::Platform;
use crate::generator::JobFilter;
use serde_yaml::Value;
use std::ops::Range;
use yaml_edit::{AsYaml, SyntaxKind, YamlFile};

/// A commented-out job
pub(crate) struct DisabledJob {
    pub id: String,
    /// The uncommented job body
    pub body: Value,
    /// Byte range of the whole lines the job occupies in the source text
    pub span: Range<usize>,
    /// Column the job's key sits at once uncommented (re-emit indentation)
    pub indent: usize,
}

/// CircleCI only: a commented run of workflow invocation entries.
pub(crate) struct DisabledEntries {
    pub workflow: String,
    /// Entry ids (see [`super::merge::entry_id`]), deduplicated
    pub ids: Vec<String>,
    /// The uncommented entries
    pub entries: Vec<Value>,
    pub span: Range<usize>,
    pub indent: usize,
}

#[derive(Default)]
pub(crate) struct Scan {
    pub jobs: Vec<DisabledJob>,
    pub entries: Vec<DisabledEntries>,
}

/// Where a comment run was found, which decides how it may parse
#[derive(Clone, PartialEq)]
enum Region {
    /// The job region: a mapping of job id → job body
    Jobs,
    /// A CircleCI workflow's `jobs:` sequence
    Workflow(String),
}

/// Find the commented-out managed jobs (and, on CircleCI, workflow entries)
/// in `text`. `file` must be the parse of `text`.
pub(crate) fn scan(platform: Platform, text: &str, file: &YamlFile, filter: &JobFilter) -> Scan {
    let mut scan = Scan::default();
    let Some(doc) = file.document() else {
        return scan;
    };
    let Some(root) = doc.as_mapping() else {
        return scan;
    };

    // The nodes whose direct comment children are candidates. On GitLab jobs
    // are top-level, so the region is the root mapping itself; elsewhere it
    // is the value of the top-level `jobs:` entry — the mapping node, plus
    // the value wrapper it sits in, which is what leading comments (or all
    // of them, when every job is commented out) attach to. The root mapping
    // is a candidate region everywhere: a block that trails a nested mapping
    // attaches to the root in the syntax tree, and the managed-job parse
    // below weeds out everything that isn't a commented job anyway.
    let mut regions = Vec::new();
    let root_node = root.as_node().cloned();
    if let Some(node) = &root_node {
        regions.push((node.clone(), Region::Jobs));
    }
    // Where each CircleCI workflow's `jobs:` sequence ends. Comments trailing
    // a nested sequence attach to the root too, so a root comment that only
    // whitespace and other comments separate from the end of one of these
    // belongs to that workflow, not to the job region.
    let mut sequence_ends: Vec<(usize, Region)> = Vec::new();
    if !matches!(platform, Platform::GitLab) {
        if let Some(node) = root.get("jobs").and_then(|v| v.as_node().cloned()) {
            if let Some(value) = node.parent() {
                regions.push((value, Region::Jobs));
            }
            regions.push((node, Region::Jobs));
        }
    }
    if platform == Platform::CircleCI {
        if let Some(workflows) = root.get_mapping("workflows") {
            for entry in workflows.entries() {
                let Some(name) = entry.key_node().map(|k| k.to_string()) else {
                    continue;
                };
                let Some(value) = entry.value_node() else {
                    continue;
                };
                let Some(seq) = value
                    .as_mapping()
                    .and_then(|w| w.get("jobs"))
                    .and_then(|j| j.as_node().cloned())
                else {
                    continue;
                };
                if let Some(value) = seq.parent() {
                    regions.push((value, Region::Workflow(name.clone())));
                }
                sequence_ends.push((
                    usize::from(seq.text_range().end()),
                    Region::Workflow(name.clone()),
                ));
                regions.push((seq, Region::Workflow(name)));
            }
        }
    }

    // The comments a region holds directly. Asking the document for all of
    // its comments walks every token in the file, and in a large pipeline
    // almost all of them sit inside job bodies and are dropped here, so the
    // regions are read for their own comment children instead. They are
    // collected region by region, hence sorted back into document order —
    // adjacent comments are one run no matter which region found them.
    let mut comments: Vec<(Range<usize>, &Region)> = Vec::new();
    for (node, region) in &regions {
        let at_root = root_node.as_ref() == Some(node);
        for child in node.children_with_tokens() {
            let Some(token) = child
                .into_token()
                .filter(|t| t.kind() == SyntaxKind::COMMENT)
            else {
                continue;
            };
            let range = token.text_range();
            let range = usize::from(range.start())..usize::from(range.end());
            let region = if at_root {
                sequence_ends
                    .iter()
                    .find(|(end, _)| *end <= range.start && only_comments(&text[*end..range.start]))
                    .map_or(region, |(_, workflow)| workflow)
            } else {
                region
            };
            comments.push((range, region));
        }
    }
    comments.sort_by_key(|(range, _)| range.start);
    // One comment belongs to one run even if two regions are the same node
    comments.dedup_by_key(|(range, _)| range.start);

    // Grouped into runs of adjacent lines (whitespace-only gaps allowed
    // within a run)
    let mut runs: Vec<(Region, Range<usize>)> = Vec::new();
    for (range, region) in comments {
        match runs.last_mut() {
            Some((last_region, last))
                if *last_region == *region && text[last.end..range.start].trim().is_empty() =>
            {
                last.end = range.end;
            }
            _ => runs.push((region.clone(), range)),
        }
    }

    for (region, run) in runs {
        let span = line_span(text, &run);
        match region {
            Region::Jobs => {
                let jobs = job_spans(text, span, filter).into_iter();
                scan.jobs.extend(jobs.filter_map(|job| parse_job(text, job)));
            }
            Region::Workflow(name) => {
                if let Some(entries) = parse_entries(text, span, filter, name) {
                    scan.entries.push(entries);
                }
            }
        }
    }
    scan
}

/// Whether `text` holds nothing but blank lines and comment lines
fn only_comments(text: &str) -> bool {
    text.lines().all(|line| {
        let line = line.trim_start();
        line.is_empty() || line.starts_with('#')
    })
}

/// Expand a byte range to cover its whole lines, trailing newline included
pub(crate) fn line_span(text: &str, range: &Range<usize>) -> Range<usize> {
    let start = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
    // A range that already ends just past a newline is line-aligned
    let end = if range.end > 0 && text.as_bytes()[range.end - 1] == b'\n' {
        range.end
    } else {
        text[range.end..]
            .find('\n')
            .map_or(text.len(), |i| range.end + i + 1)
    };
    start..end
}

/// Strip the comment marker, the `#` and at most one space, from a comment
/// line: the column of the `#`, how deep what follows is indented behind the
/// marker, and that content, which may be empty. `None` for any other line.
pub(crate) fn uncomment_line(line: &str) -> Option<(usize, usize, &str)> {
    let trimmed = line.trim_start();
    let comment = trimmed.strip_prefix('#')?;
    let comment = comment.strip_prefix(' ').unwrap_or(comment);
    let body = comment.trim_start();
    Some((line.len() - trimmed.len(), comment.len() - body.len(), body))
}

/// The key a `key:` line opens, quotes removed; `None` for anything else
pub(crate) fn header_key(body: &str) -> Option<&str> {
    if body.starts_with('-') {
        return None;
    }
    let (key, rest) = body.split_once(':')?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let key = key.trim();
    let key = key
        .strip_prefix('"')
        .and_then(|k| k.strip_suffix('"'))
        .or_else(|| key.strip_prefix('\'').and_then(|k| k.strip_suffix('\'')))
        .unwrap_or(key);
    (!key.is_empty()).then_some(key)
}

/// Uncomment whole lines into a YAML fragment at column 0, and tell the column
/// its first line was at. `None` if one of the lines isn't a comment.
fn uncomment(text: &str) -> Option<(String, usize)> {
    let mut first = None;
    let mut fragment = String::new();
    for line in text.lines() {
        if !line.trim().is_empty() {
            let (hash, depth, body) = uncomment_line(line)?;
            if !body.is_empty() {
                let (dedent, _) = *first.get_or_insert((depth, hash + depth));
                fragment.push_str(&" ".repeat(depth.saturating_sub(dedent)));
                fragment.push_str(body);
            }
        }
        fragment.push('\n');
    }
    let (_, column) = first?;
    Some((fragment, column))
}

/// The lines of a comment run that look like a commented-out job: one that
/// uncomments to the key of a managed job, and those below it that are
/// indented deeper. Blank lines and further comments in between belong to the
/// job, those after it don't. The rest of the run, such as a note above the job
/// or the heading of the one below it, stays an ordinary comment.
///
/// Depth is measured behind the `#`, whose own column can differ between the
/// lines of one job: removing the job above on the syntax tree leaves the
/// indentation of its key to the first comment below. The next job in the run
/// may be commented out in another style, so its key is told by the column.
fn job_spans(text: &str, run: Range<usize>, filter: &JobFilter) -> Vec<Range<usize>> {
    let mut spans: Vec<Range<usize>> = Vec::new();
    // The column and depth of the key whose body is being read
    let mut open: Option<(usize, usize)> = None;
    let mut offset = run.start;
    for line in text[run].split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let Some((hash, depth, body)) = uncomment_line(line) else {
            open = open.filter(|_| line.trim().is_empty());
            continue;
        };
        let column = hash + depth;
        let managed = header_key(body).is_some_and(|key| filter.managed(key));
        if managed && open.is_none_or(|(key, _)| column <= key) {
            open = Some((column, depth));
            spans.push(start..offset);
        } else if !body.is_empty() && open.is_some_and(|(_, key)| depth > key) {
            spans.last_mut().expect("an open job has a span").end = offset;
        } else if !body.is_empty() && !body.starts_with('#') {
            open = None;
        }
    }
    spans
}

/// Read one of [`job_spans`]. A job body is a mapping; anything else is prose
/// or a heading.
fn parse_job(text: &str, span: Range<usize>) -> Option<DisabledJob> {
    let (fragment, indent) = uncomment(&text[span.clone()])?;
    let job: serde_yaml::Mapping = serde_yaml::from_str(&fragment).ok()?;
    let (id, body) = job.into_iter().next().filter(|(_, body)| body.is_mapping())?;
    Some(DisabledJob {
        id: id.as_str()?.to_string(),
        body,
        span,
        indent,
    })
}

fn parse_entries(
    text: &str,
    span: Range<usize>,
    filter: &JobFilter,
    workflow: String,
) -> Option<DisabledEntries> {
    let (fragment, indent) = uncomment(&text[span.clone()])?;
    let Ok(Value::Sequence(entries)) = serde_yaml::from_str::<Value>(&fragment) else {
        return None;
    };
    if entries.is_empty() {
        return None;
    }
    let mut ids: Vec<String> = Vec::new();
    for entry in &entries {
        let id = super::merge::entry_id(entry)?;
        if !filter.managed(&id) {
            return None;
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Some(DisabledEntries {
        workflow,
        ids,
        entries,
        span,
        indent,
    })
}

/// Comment a column-0 fragment out at the given indentation.
pub(crate) fn comment_out(fragment: &str, indent: usize) -> String {
    let pad = " ".repeat(indent);
    fragment
        .lines()
        .map(|line| {
            if line.trim().is_empty() {
                format!("{pad}#\n")
            } else {
                format!("{pad}# {line}\n")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CiboxConfig;
    use crate::rules::resolve;
    use std::str::FromStr;

    fn filter_fixture() -> Vec<crate::rules::ResolvedRule> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let facts = crate::detection::gather_facts(dir.path());
        resolve(&facts, &CiboxConfig::default())
    }

    fn scan_text(platform: Platform, text: &str) -> Scan {
        let resolved = filter_fixture();
        let filter = JobFilter {
            resolved: &resolved,
            selection: None,
        };
        let file = YamlFile::from_str(text).unwrap();
        scan(platform, text, &file, &filter)
    }

    #[test]
    fn test_scan_finds_commented_job_in_each_style() {
        for style in [
            "  # rust-test:\n  #   runs-on: ubuntu-latest\n",
            "  #rust-test:\n  #  runs-on: ubuntu-latest\n",
            "# rust-test:\n#   runs-on: ubuntu-latest\n",
            // What removing the job above leaves of the style before
            "  #   rust-test:\n#     runs-on: ubuntu-latest\n",
        ] {
            let text = format!("name: CI\non: [push]\njobs:\n{style}  other:\n    runs-on: x\n");
            let scan = scan_text(Platform::GitHub, &text);
            assert_eq!(scan.jobs.len(), 1, "{style:?}");
            assert_eq!(scan.jobs[0].id, "rust-test", "{style:?}");
            assert_eq!(
                scan.jobs[0].body.get("runs-on").and_then(Value::as_str),
                Some("ubuntu-latest"),
                "{style:?}"
            );
        }
    }

    #[test]
    fn test_scan_tolerates_interior_blank_and_prose_above() {
        let text = "name: CI\njobs:\n  # too flaky, revisit\n  # rust-test:\n  #   runs-on: x\n\n  #   steps:\n  #     - run: cargo test\n  other:\n    runs-on: x\n";
        let scan = scan_text(Platform::GitHub, text);
        assert_eq!(scan.jobs.len(), 1);
        let job = &scan.jobs[0];
        assert_eq!(job.id, "rust-test");
        // The prose line stays outside the block
        assert!(!text[job.span.clone()].contains("flaky"));
        assert!(job.body.get("steps").is_some());
    }

    /// A comment below a commented-out job, often the heading of the next job,
    /// is in the same run and must not make the job read as deleted
    #[test]
    fn test_scan_finds_jobs_among_other_comments() {
        let first = "  # rust-test:\n  #   runs-on: x\n  #\n  #   steps:\n  #   - run: cargo test\n";
        let second = "  # rust-fmt:\n  #   runs-on: x\n";
        let text = format!(
            "name: CI\njobs:\n  # note: flaky\n{first}\n  # why this one is off\n{second}  # My own job\n  other:\n    runs-on: x\n"
        );
        let scan = scan_text(Platform::GitHub, &text);
        let blocks: Vec<&str> = scan.jobs.iter().map(|b| &text[b.span.clone()]).collect();
        assert_eq!(blocks, [first, second]);
        assert_eq!(scan.jobs[0].id, "rust-test");
        assert!(scan.jobs[0].body.get("steps").is_some());
        assert_eq!(scan.jobs[1].id, "rust-fmt");
    }

    /// Comments are collected one region at a time, so they have to be put
    /// back in document order before they are grouped into runs: here a note
    /// trailing the last job attaches to the root — the region looked at
    /// first — while the commented job above it attaches to the `jobs:`
    /// mapping.
    #[test]
    fn test_scan_groups_runs_in_document_order() {
        let text = "name: CI\njobs:\n  # rust-test:\n  #   runs-on: x\n  #   steps:\n  #     - run: cargo test\n  other:\n    runs-on: x\n# a trailing note at the root\n";
        let scan = scan_text(Platform::GitHub, text);
        assert_eq!(scan.jobs.len(), 1);
        assert_eq!(scan.jobs[0].id, "rust-test");
        assert!(!text[scan.jobs[0].span.clone()].contains("trailing"));
    }

    #[test]
    fn test_scan_ignores_prose_headers_and_custom_jobs() {
        let text = "# Required CI variables: TOKEN\nstages: [test]\n# rust-test: runs the tests\n# my-own-job:\n#   stage: test\nreal:\n  stage: test\n";
        let scan = scan_text(Platform::GitLab, text);
        assert!(scan.jobs.is_empty());
    }

    #[test]
    fn test_scan_ignores_comments_inside_job_bodies() {
        let text = "name: CI\njobs:\n  real:\n    steps:\n      # rust-test:\n      #   nested: note\n      - run: hi\n";
        let scan = scan_text(Platform::GitHub, text);
        assert!(scan.jobs.is_empty());
    }

    #[test]
    fn test_scan_finds_gitlab_top_level_job() {
        let text = "stages: [test]\n# rust-test:\n#   stage: test\n#   script: [cargo test]\nreal:\n  stage: test\n";
        let scan = scan_text(Platform::GitLab, text);
        assert_eq!(scan.jobs.len(), 1);
        assert_eq!(scan.jobs[0].indent, 0);
    }

    #[test]
    fn test_scan_finds_circleci_workflow_entries() {
        let text = "version: \"2.1\"\njobs:\n  real:\n    docker: [{image: x}]\n    steps: [checkout]\nworkflows:\n  main:\n    jobs:\n      - real\n      # - rust-test:\n      #     requires: [real]\n";
        let scan = scan_text(Platform::CircleCI, text);
        assert_eq!(scan.entries.len(), 1);
        assert_eq!(scan.entries[0].workflow, "main");
        assert_eq!(scan.entries[0].ids, vec!["rust-test"]);
    }

    /// Comments trailing a workflow's `jobs:` sequence attach to the root of
    /// the syntax tree, so they are matched to their workflow by position.
    #[test]
    fn test_scan_assigns_trailing_entries_to_their_workflow() {
        let text = "version: \"2.1\"\nworkflows:\n  main:\n    jobs:\n      - real\n  nightly:\n    jobs:\n      - real\n\n      # - rust-test:\n      #     requires: [real]\n";
        let scan = scan_text(Platform::CircleCI, text);
        assert_eq!(scan.entries.len(), 1);
        assert_eq!(scan.entries[0].workflow, "nightly");
        assert_eq!(scan.entries[0].ids, vec!["rust-test"]);
    }

    #[test]
    fn test_scan_requires_a_job_body() {
        // A bare `# rust-test:` heading is prose, not a disabled job
        let text = "name: CI\njobs:\n  # rust-test:\n  real:\n    runs-on: x\n";
        let scan = scan_text(Platform::GitHub, text);
        assert!(scan.jobs.is_empty());
    }

    #[test]
    fn test_scan_finds_commented_job_behind_a_quoted_key() {
        let text = "name: CI\njobs:\n  # \"rust-test\":\n  #   runs-on: x\n  other:\n    runs-on: x\n";
        let scan = scan_text(Platform::GitHub, text);
        assert_eq!(scan.jobs.len(), 1);
        assert_eq!(scan.jobs[0].id, "rust-test");
    }

    /// Prose that is shaped like a mapping is still prose. `rust-test` is a
    /// managed id, so the first of these only gets ruled out by parsing it;
    /// the others never reach the parser.
    #[test]
    fn test_scan_ignores_mapping_shaped_prose() {
        for prose in [
            "  # rust-test: flaky since friday\n",
            "  # note: rust-test is flaky\n",
            "  # rust-test.yml is where this came from\n",
            "  # see https://example.com/rust-test\n",
        ] {
            let text = format!("name: CI\njobs:\n{prose}  other:\n    runs-on: x\n");
            let scan = scan_text(Platform::GitHub, &text);
            assert!(scan.jobs.is_empty(), "{prose:?}");
        }
    }

    #[test]
    fn test_comment_out_round_trips_through_uncomment() {
        let fragment = "rust-test:\n  runs-on: ubuntu-latest\n  steps:\n    - run: cargo test\n";
        let commented = comment_out(fragment, 2);
        let (back, indent) = uncomment(&commented).unwrap();
        assert_eq!(back, fragment);
        assert_eq!(indent, 2);
    }
}

