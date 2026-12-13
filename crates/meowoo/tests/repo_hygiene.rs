//! Public-repo hygiene: tracked files must not carry local absolute paths, credential-looking
//! tokens, verification artifacts, broken relative markdown links, out-of-sync verification
//! feature indexes, or stale removed UI identifiers in agent skills.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

const TEXT_EXTENSIONS: &[&str] = &[
    "rs", "toml", "md", "sh", "py", "swift", "yml", "yaml", "json", "html", "css", "txt", "lock",
];

const FEATURE_REQUIRED_HEADINGS: &[&str] = &[
    "## Sub-features",
    "## How to get to it (user POV)",
    "## Driving it with verify-meowoo",
    "## Gotchas",
];

/// Needles are assembled at runtime so this file does not match itself.
fn forbidden_needles() -> Vec<(String, &'static str)> {
    vec![
        (["/Us", "ers/"].concat(), "local absolute path"),
        (["/private/var", "/folders"].concat(), "local temp path"),
        (["ghp", "_"].concat(), "GitHub token"),
        (["github_pat", "_"].concat(), "GitHub token"),
    ]
}

/// Removed UI identifiers / palette names that must not reappear in `.agents/skills/`.
fn stale_skill_terms() -> Vec<(String, &'static str)> {
    vec![
        (["Moc", "ha"].concat(), "removed Catppuccin Mocha palette"),
        (["Lat", "te"].concat(), "removed Catppuccin Latte palette"),
        (
            ["set-color-theme-", "catppuccin"].concat(),
            "removed theme selector key",
        ),
        (
            ["tb-menubar-", "toggle"].concat(),
            "removed toolbar menubar toggle key",
        ),
    ]
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn tracked_files(root: &Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "git ls-files failed");
    String::from_utf8(out.stdout)
        .unwrap()
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Returns one message per violation found in `files` (path, then content for text files).
fn violations(root: &Path, files: &[String]) -> Vec<String> {
    let needles = forbidden_needles();
    let mut found = Vec::new();
    for rel in files {
        if rel.contains("verify-proof") || rel.ends_with(".DS_Store") {
            found.push(format!(
                "{rel}: verification artifact or OS junk is tracked"
            ));
            continue;
        }
        let ext = Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if !TEXT_EXTENSIONS.contains(&ext) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(root.join(rel)) else {
            continue;
        };
        for (needle, what) in &needles {
            if content.contains(needle.as_str()) {
                found.push(format!("{rel}: contains {what} `{needle}`"));
            }
        }
    }
    found
}

/// Extracts local relative markdown link targets (`[text](href)` / `![alt](href)`), ignoring
/// fenced code blocks and external/anchor-only URLs.
fn extract_relative_md_links(content: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut in_fence = false;
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b']' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                let start = i + 2;
                if let Some(rel_end) = line[start..].find(')') {
                    let raw = line[start..start + rel_end].trim();
                    let href = raw.split_whitespace().next().unwrap_or("");
                    if !href.is_empty()
                        && !href.starts_with("http://")
                        && !href.starts_with("https://")
                        && !href.starts_with("mailto:")
                        && !href.starts_with('#')
                    {
                        let path_only = href
                            .split('#')
                            .next()
                            .unwrap_or("")
                            .split('?')
                            .next()
                            .unwrap_or("");
                        if !path_only.is_empty() {
                            targets.push(path_only.to_owned());
                        }
                    }
                    i = start + rel_end + 1;
                    continue;
                }
            }
            i += 1;
        }
    }
    targets
}

fn broken_markdown_links(root: &Path, files: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    for rel in files {
        if !rel.ends_with(".md") {
            continue;
        }
        let full = root.join(rel);
        let Ok(content) = std::fs::read_to_string(&full) else {
            continue;
        };
        let parent = full.parent().unwrap_or(root);
        for target in extract_relative_md_links(&content) {
            if !parent.join(&target).exists() {
                found.push(format!("{rel}: broken relative link `{target}`"));
            }
        }
    }
    found
}

fn feature_map_violations(features_dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let readme_path = features_dir.join("README.md");
    let Ok(readme) = std::fs::read_to_string(&readme_path) else {
        found.push(format!(
            "missing feature map index {}",
            readme_path.display()
        ));
        return found;
    };

    let indexed: BTreeSet<String> = extract_relative_md_links(&readme)
        .into_iter()
        .filter_map(|t| {
            let name = t.strip_prefix("./").unwrap_or(&t);
            if !name.contains('/') && name.ends_with(".md") && name != "README.md" {
                Some(name.to_owned())
            } else {
                None
            }
        })
        .collect();

    let mut actual = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(features_dir) else {
        found.push(format!(
            "unreadable features dir {}",
            features_dir.display()
        ));
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".md") && name != "README.md" {
            actual.insert(name);
        }
    }

    for missing in actual.difference(&indexed) {
        found.push(format!(
            "features/README.md: missing index entry for `./{missing}`"
        ));
    }
    for dead in indexed.difference(&actual) {
        found.push(format!(
            "features/README.md: indexed `./{dead}` does not exist"
        ));
    }

    for name in &actual {
        let content = std::fs::read_to_string(features_dir.join(name)).unwrap_or_default();
        let headings: Vec<&str> = content
            .lines()
            .filter(|line| line.starts_with("## "))
            .collect();
        let mut cursor = 0usize;
        for required in FEATURE_REQUIRED_HEADINGS {
            if let Some(pos) = headings[cursor..].iter().position(|h| h == required) {
                cursor += pos + 1;
            } else {
                found.push(format!(
                    "features/{name}: missing or out-of-order required heading `{required}`"
                ));
            }
        }
    }
    found
}

fn stale_skill_term_violations(root: &Path, files: &[String]) -> Vec<String> {
    let terms = stale_skill_terms();
    let mut found = Vec::new();
    for rel in files {
        if !rel.starts_with(".agents/skills/") || !rel.ends_with(".md") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(root.join(rel)) else {
            continue;
        };
        for (term, what) in &terms {
            if content.contains(term.as_str()) {
                found.push(format!("{rel}: references {what} `{term}`"));
            }
        }
    }
    found
}

#[test]
fn tracked_files_are_free_of_local_paths_and_secrets() {
    let root = repo_root();
    let files = tracked_files(&root);
    let found = violations(&root, &files);
    assert!(
        found.is_empty(),
        "public-repo hygiene violations (use repo-relative paths, placeholders, and untracked scratch dirs):\n{}",
        found.join("\n")
    );
}

#[test]
fn tracked_markdown_relative_links_resolve() {
    let root = repo_root();
    let files = tracked_files(&root);
    let found = broken_markdown_links(&root, &files);
    assert!(
        found.is_empty(),
        "broken relative markdown links:\n{}",
        found.join("\n")
    );
}

#[test]
fn verify_meowoo_feature_map_index_and_headings_are_in_sync() {
    let features_dir = repo_root().join(".agents/skills/verify-meowoo/features");
    let found = feature_map_violations(&features_dir);
    assert!(
        found.is_empty(),
        "verify-meowoo feature map contract violations:\n{}",
        found.join("\n")
    );
}

#[test]
fn agent_skills_do_not_reference_removed_ui_identifiers() {
    let root = repo_root();
    let files = tracked_files(&root);
    let found = stale_skill_term_violations(&root, &files);
    assert!(
        found.is_empty(),
        "stale removed UI terms in .agents/skills/:\n{}",
        found.join("\n")
    );
}

#[test]
fn hygiene_check_detects_real_violations() {
    let dir = std::env::temp_dir().join(format!("meowoo-hygiene-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bad = format!("note {}ben/x\n", ["/Us", "ers/"].concat());
    let bad_py = format!("TOKEN = \"{}secret\"\n", ["ghp", "_"].concat());
    let bad_swift = format!("let p = \"{}alice/icon.png\"\n", ["/Us", "ers/"].concat());
    std::fs::write(dir.join("bad.md"), bad).unwrap();
    std::fs::write(dir.join("bad.py"), bad_py).unwrap();
    std::fs::write(dir.join("bad.swift"), bad_swift).unwrap();
    std::fs::write(dir.join("ok.md"), "relative/path only\n").unwrap();
    let files = vec![
        "bad.md".to_owned(),
        "bad.py".to_owned(),
        "bad.swift".to_owned(),
        "ok.md".to_owned(),
        "target/verify-proof/a.txt".to_owned(),
    ];
    let found = violations(&dir, &files);
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(found.len(), 4, "{found:?}");
    assert!(found.iter().any(|m| m.starts_with("bad.md")));
    assert!(found.iter().any(|m| m.starts_with("bad.py")));
    assert!(found.iter().any(|m| m.starts_with("bad.swift")));
    assert!(found.iter().any(|m| m.contains("verify-proof")));
}

#[test]
fn doc_and_skill_hygiene_checks_detect_real_violations() {
    let dir = std::env::temp_dir().join(format!("meowoo-doc-hygiene-{}", std::process::id()));
    let features = dir.join(".agents/skills/verify-meowoo/features");
    std::fs::create_dir_all(&features).unwrap();

    std::fs::write(
        dir.join("doc.md"),
        "see [missing](nope.md) and [ok](doc.md)\n",
    )
    .unwrap();
    let link_errs = broken_markdown_links(&dir, &["doc.md".to_owned()]);
    assert_eq!(link_errs.len(), 1, "{link_errs:?}");
    assert!(link_errs[0].contains("nope.md"));

    std::fs::write(features.join("README.md"), "- [Ghost](./ghost.md)\n").unwrap();
    std::fs::write(
        features.join("orphan.md"),
        "# Orphan\n## Sub-features\n## Gotchas\n",
    )
    .unwrap();
    let map_errs = feature_map_violations(&features);
    assert!(
        map_errs
            .iter()
            .any(|m| m.contains("orphan.md") && m.contains("missing index")),
        "{map_errs:?}"
    );
    assert!(
        map_errs.iter().any(|m| m.contains("ghost.md")),
        "{map_errs:?}"
    );
    assert!(
        map_errs
            .iter()
            .any(|m| m.contains("## Driving it with verify-meowoo")),
        "{map_errs:?}"
    );

    let stale_rel = ".agents/skills/verify-meowoo/features/orphan.md".to_owned();
    std::fs::write(
        dir.join(&stale_rel),
        format!("old {} palette\n", ["Lat", "te"].concat()),
    )
    .unwrap();
    let stale_errs = stale_skill_term_violations(&dir, &[stale_rel]);
    assert_eq!(stale_errs.len(), 1, "{stale_errs:?}");

    std::fs::remove_dir_all(&dir).ok();
}
