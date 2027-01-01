use crate::config::{load_config, platform_names, target_platforms, CiboxConfig, Platform};
use crate::detection::{gather_facts, project_root};
use crate::error::Result;
use crate::generator::FileChange;
use crate::rules::{resolve, ResolvedRule};
use anyhow::Context;
use colored::Colorize;
use std::path::{Path, PathBuf};

fn print_rule_table(resolved: &[ResolvedRule]) {
    for rule in resolved {
        let marker = if rule.enabled {
            "✓".green().bold()
        } else {
            "○".dimmed()
        };
        let origin = match (rule.detected, rule.enabled) {
            (true, true) => "detected".green().dimmed(),
            (false, true) => "enabled in cibox.ron".yellow(),
            (true, false) => "disabled in cibox.ron".yellow(),
            (false, false) => "not detected".dimmed(),
        };
        let name = if rule.enabled {
            rule.rule.id().normal()
        } else {
            rule.rule.id().dimmed()
        };
        println!("  {} {:<16} {}", marker, name, origin);
    }
}

/// The repository root a command started in `dir` works in (see
/// [`project_root`]), saying so when that isn't `dir` itself
fn repository_root(dir: &str) -> PathBuf {
    let root = project_root(Path::new(dir));
    if root != Path::new(dir) {
        println!(
            "{} working in the repository root {}",
            "Note:".cyan().bold(),
            root.display().to_string().yellow()
        );
    }
    root
}

/// Where cibox.ron is read from: the default name lives at the repository
/// root next to the pipeline, while a path the user typed means what it says
/// from where they typed it
fn config_file(working_dir: &Path, config_path: &str) -> PathBuf {
    if config_path == DEFAULT_CONFIG {
        working_dir.join(DEFAULT_CONFIG)
    } else {
        PathBuf::from(config_path)
    }
}

const DEFAULT_CONFIG: &str = "cibox.ron";

/// The overrides a command applies, `None` when there are none to read.
///
/// A missing file at the default path is fine — no cibox.ron is needed
/// until the user wants to change something, and detection supplies
/// everything until then — so it is noted and read as no overrides. An
/// explicitly named missing file is a mistake, and an error.
fn config_or_defaults(working_dir: &Path, config_path: &str) -> Result<Option<CiboxConfig>> {
    match load_config(&config_file(working_dir, config_path))? {
        Some(config) => Ok(Some(config)),
        None if config_path == DEFAULT_CONFIG => {
            println!(
                "{} no {} — using detected defaults",
                "Note:".cyan().bold(),
                config_path
            );
            Ok(None)
        }
        None => anyhow::bail!("Failed to read config file: {config_path}"),
    }
}

/// Handle the update command
pub fn handle_update(
    config_path: &str,
    requested: &[Platform],
    force: bool,
    rules: &[String],
) -> Result<()> {
    let working_dir = repository_root(".");
    let facts = gather_facts(&working_dir);
    let config = config_or_defaults(&working_dir, config_path)?.unwrap_or_default();
    let (platforms, _) = target_platforms(&facts, requested);
    let resolved = resolve(&facts, &config);

    // `--rule` must be validated by hand: nothing else rejects an unknown id
    let valid: Vec<&str> = resolved.iter().map(|r| r.rule.id()).collect();
    if let Some(bad) = rules.iter().find(|r| !valid.contains(&r.as_str())) {
        anyhow::bail!("unknown rule '{bad}'; valid rules: {}", valid.join(", "));
    }
    let selection: Option<std::collections::BTreeSet<String>> =
        (!rules.is_empty()).then(|| rules.iter().cloned().collect());
    let filter = crate::generator::JobFilter {
        resolved: &resolved,
        selection: selection.as_ref(),
    };

    println!(
        "{} {} for {}",
        "Updating".cyan().bold(),
        "CI configuration".normal(),
        platform_names(&platforms).yellow()
    );
    print_rule_table(&resolved);

    // Every file's fate is decided before the first one is written, so a
    // file update refuses to merge leaves the others untouched too
    let updates = crate::generator::pending_updates(&working_dir, &platforms, &filter, force)?;

    // A file with content is always merged, so it always has an entry here —
    // even with nothing enabled its stale cibox jobs get pruned. No entries
    // at all means nothing to write and nothing to prune on any target
    // platform: an empty resolution, and a mistake worth reporting.
    if updates.is_empty() {
        anyhow::bail!("{}", crate::generator::NOTHING_ENABLED);
    }

    println!();
    for update in updates {
        let output_path = working_dir.join(&update.path);
        let path_label = output_path.display().to_string().yellow();

        let content = match update.change {
            FileChange::Unchanged => {
                println!("  {} {} unchanged", "○".dimmed(), path_label);
                continue;
            }
            FileChange::Delete => {
                std::fs::remove_file(&output_path)
                    .with_context(|| format!("Failed to remove file: {}", output_path.display()))?;
                println!(
                    "  {} {} removed (no jobs left)",
                    "✗".red().bold(),
                    path_label
                );
                continue;
            }
            FileChange::Write {
                content,
                counts: Some(counts),
            } => {
                let mut parts = vec![format!("{} updated", counts.conformed)];
                if counts.added > 0 {
                    parts.push(format!("{} added", counts.added));
                }
                parts.push(format!("{} removed", counts.removed));
                if counts.disabled > 0 {
                    parts.push(format!("{} disabled", counts.disabled));
                }
                parts.push(format!("{} kept", counts.preserved));
                println!(
                    "  {} {} ({})",
                    "✓".green().bold(),
                    path_label,
                    parts.join(", ")
                );
                content
            }
            FileChange::Write {
                content,
                counts: None,
            } => {
                println!("  {} {}", "✓".green().bold(), path_label);
                content
            }
        };

        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
        }
        std::fs::write(&output_path, content)
            .with_context(|| format!("Failed to write file: {}", output_path.display()))?;
    }

    println!("\n{}", "Done!".green().bold());
    Ok(())
}

/// Handle the validate command
pub fn handle_validate(config_path: &str) -> Result<()> {
    println!("{} {}", "Validating".cyan().bold(), config_path);

    let working_dir = repository_root(".");
    let config = config_or_defaults(&working_dir, config_path)?;
    if config.is_some() {
        println!("\n{}", "Configuration is valid!".green().bold());
    }
    let config = config.unwrap_or_default();

    let facts = gather_facts(&working_dir);
    let (platforms, source) = target_platforms(&facts, &[]);
    println!(
        "  Target platforms: {} ({})",
        platform_names(&platforms).yellow(),
        source.describe()
    );
    println!("  Rules:");
    print_rule_table(&resolve(&facts, &config));

    Ok(())
}

/// Handle the detect command
pub fn handle_detect(dir: &str) -> Result<()> {
    let working_dir = repository_root(dir);
    let facts = gather_facts(&working_dir);

    println!("{}", "Project facts:".cyan().bold());
    let yes_no = |b: bool| if b { "yes".green() } else { "no".dimmed() };
    if let Some(rust) = &facts.rust {
        println!(
            "  {} Rust{}{}",
            "✓".green(),
            rust.package_name
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default(),
            if rust.is_workspace { " [workspace]" } else { "" },
        );
        println!("    publishable: {}", yes_no(rust.publishable));
        if rust.publishable {
            println!("    to crates.io: {}", yes_no(rust.publishes_to_crates_io));
        }
    }
    if let Some(python) = &facts.python {
        println!("  {} Python", "✓".green());
        println!("    publishable: {}", yes_no(python.publishable));
    }
    if let Some(go) = &facts.go {
        println!(
            "  {} Go{}{}",
            "✓".green(),
            go.module_path
                .as_deref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default(),
            if go.is_workspace { " [workspace]" } else { "" },
        );
    }
    if let Some(node) = &facts.node {
        println!(
            "  {} Node ({}{})",
            "✓".green(),
            node.package_manager.as_str(),
            // Classic and Modern take different install flags and lay the
            // project out differently, so which one it is matters
            if node.yarn_berry { " modern" } else { "" },
        );
        println!("    typescript: {}", yes_no(node.has_tsconfig));
    }
    if let Some(zig) = &facts.zig {
        println!(
            "  {} Zig{}",
            "✓".green(),
            zig.minimum_version
                .as_deref()
                .map(|v| format!(" (minimum {v})"))
                .unwrap_or_default()
        );
        println!("    test step: {}", yes_no(zig.has_test_step));
    }
    if let Some(cmake) = &facts.cmake {
        println!("  {} CMake", "✓".green());
        println!("    tests: {}", yes_no(cmake.has_tests));
    }
    if let Some(docker) = &facts.docker {
        println!("  {} Docker ({})", "✓".green(), docker.dockerfile);
        if let Some(source) = &docker.missing_source {
            println!("    copies a file the repository doesn't have: {source}");
        }
    }
    if let Some(android) = &facts.android {
        println!("  {} Android ({})", "✓".green(), android.dir);
        println!("    cargo-ndk pre-build: {}", yes_no(android.rust_dir.is_some()));
    }
    if let Some(shell) = &facts.shell {
        println!("  {} Shell scripts ({})", "✓".green(), shell.first_script);
    }
    if let Some(tape) = &facts.first_tape {
        println!("  {} VHS tapes ({tape})", "✓".green());
    }
    if let Some(dev_shell) = facts.dev_shell {
        println!("  {} Nix dev shell ({})", "✓".green(), dev_shell.file());
    }
    println!("    git repository: {}", yes_no(facts.is_git_repo));
    if !facts.submodules.is_empty() {
        println!("    submodules: {}", facts.submodules.join(", "));
    }
    if let Some(slug) = &facts.repo_slug {
        println!("    remote: {}", slug);
    }
    if !facts.existing_ci.is_empty() {
        let names: Vec<&str> = facts.existing_ci.iter().map(|p| p.name()).collect();
        println!("    existing CI: {}", names.join(", "));
    }

    println!();
    let (platforms, source) = target_platforms(&facts, &[]);
    println!(
        "{} {} ({})",
        "Target platforms:".cyan().bold(),
        platform_names(&platforms).yellow(),
        source.describe()
    );

    println!();
    println!("{}", "Rules:".cyan().bold());
    let config = load_config(&working_dir.join("cibox.ron")).unwrap_or_else(|e| {
        eprintln!("Warning: ignoring cibox.ron: {e:#}");
        None
    });
    print_rule_table(&resolve(&facts, &config.unwrap_or_default()));

    println!();
    println!("{}", "Next steps:".cyan().bold());
    println!(
        "  • Run {} to write or refresh the pipeline",
        "cibox update".yellow()
    );
    println!(
        "  • Run {} to adjust rules interactively",
        "cibox editor".yellow()
    );
    println!(
        "  • Or override rules in {} (with LSP support via {})",
        "cibox.ron".yellow(),
        "cibox lsp".yellow()
    );

    Ok(())
}
