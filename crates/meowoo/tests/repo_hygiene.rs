//! Public-repo hygiene: tracked files must not carry local absolute paths, credential-looking
//! tokens, or verification artifacts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

const TEXT_EXTENSIONS: &[&str] = &[
    "rs", "toml", "md", "sh", "yml", "yaml", "json", "html", "css", "txt", "lock",
];

/// Needles are assembled at runtime so this file does not match itself.
fn forbidden_needles() -> Vec<(String, &'static str)> {
    vec![
        (["/Us", "ers/"].concat(), "local absolute path"),
        (["/private", "/var"].concat(), "local absolute path"),
        (["ghp", "_"].concat(), "GitHub token"),
        (["github_pat", "_"].concat(), "GitHub token"),
        (["-----BEGIN ", "PRIVATE KEY"].concat(), "private key"),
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
            found.push(format!("{rel}: verification artifact or OS junk is tracked"));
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
fn hygiene_check_detects_real_violations() {
    let dir = std::env::temp_dir().join(format!("meowoo-hygiene-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bad = format!("note {}ben/x\n", ["/Us", "ers/"].concat());
    std::fs::write(dir.join("bad.md"), bad).unwrap();
    std::fs::write(dir.join("ok.md"), "relative/path only\n").unwrap();
    let files = vec![
        "bad.md".to_owned(),
        "ok.md".to_owned(),
        "target/verify-proof/a.txt".to_owned(),
    ];
    let found = violations(&dir, &files);
    std::fs::remove_dir_all(&dir).ok();
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().any(|m| m.starts_with("bad.md")));
    assert!(found.iter().any(|m| m.contains("verify-proof")));
}
