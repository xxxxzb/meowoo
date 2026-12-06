//! Static architecture DAG verification (`cargo metadata`), enforcing §7.1 crate boundaries.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

const FORBIDDEN_MEOW_RS_CRATES: &[&str] = &[
    "meow-common",
    "meow-trie",
    "meow-proxy",
    "meow-rules",
    "meow-dns",
    "meow-tunnel",
    "meow-listener",
    "meow-config",
    "meow-api",
    "meow-app",
    "meow-transport",
];

fn workspace_manifest_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("Cargo.toml")
}

#[test]
fn workspace_obeys_strict_dependency_rules() {
    let manifest = workspace_manifest_path();

    let output = Command::new("cargo")
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
        ])
        .arg(&manifest)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let meta: Value = serde_json::from_slice(&output.stdout).unwrap();
    let packages = meta["packages"].as_array().unwrap();
    assert_eq!(packages.len(), 10, "expected all 10 workspace crates");

    let mut seen_crates = BTreeSet::new();

    for pkg in packages {
        let name = pkg["name"].as_str().unwrap();
        seen_crates.insert(name);
        let deps: Vec<&str> = pkg["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["name"].as_str())
            .collect();

        // Rule 1: Only `meowoo-ui` may depend directly on `rune`.
        if name != "meowoo-ui" {
            assert!(
                !deps.iter().any(|d| d.starts_with("rune")),
                "crate '{name}' must not depend on Rune directly (found deps: {deps:?})"
            );
        } else {
            assert!(deps.contains(&"rune"), "meowoo-ui must depend on rune");
            assert!(
                deps.contains(&"meowoo-tray"),
                "meowoo-ui must delegate native tray handling to meowoo-tray"
            );
            assert!(
                !deps
                    .iter()
                    .any(|d| *d == "tray-icon" || d.starts_with("objc2")),
                "meowoo-ui must not depend directly on tray-icon/objc2 (found deps: {deps:?})"
            );
        }

        // Rule 2: No crate may depend on any meow-rs crate.
        for forbidden in FORBIDDEN_MEOW_RS_CRATES {
            assert!(
                !deps.contains(forbidden),
                "crate '{name}' must never depend on meow-rs crate '{forbidden}'"
            );
        }

        // Rule 3: `meowoo-model` has zero network, IO, async, or UI dependencies.
        if name == "meowoo-model" {
            assert_eq!(
                deps,
                vec!["serde"],
                "meowoo-model must depend only on serde (found {deps:?})"
            );
        }

        // Rule 4: `meowoo-ipc` is a pure protocol crate (zero rune, tray, UI, or async runtime deps).
        if name == "meowoo-ipc" {
            assert!(
                !deps.iter().any(|d| d.starts_with("rune")
                    || d.starts_with("tokio")
                    || *d == "meowoo-ui"
                    || *d == "meowoo-tray"),
                "meowoo-ipc must remain pure with zero rune/UI/async deps (found deps: {deps:?})"
            );
        }

        // Rule 5: `meowoo-tray` has zero rune or `meowoo-ui` dependencies.
        if name == "meowoo-tray" {
            assert!(
                !deps
                    .iter()
                    .any(|d| d.starts_with("rune") || *d == "meowoo-ui"),
                "meowoo-tray must not depend on rune or meowoo-ui (found deps: {deps:?})"
            );
        }
    }

    assert!(
        seen_crates.contains("meowoo-ipc"),
        "workspace must include meowoo-ipc"
    );
    assert!(
        seen_crates.contains("meowoo-tray"),
        "workspace must include meowoo-tray"
    );
}

#[test]
fn ipc_and_tray_have_zero_transitive_rune_dependencies() {
    let manifest = workspace_manifest_path();

    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(&manifest)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo metadata (full graph) failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let meta: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut id_to_name: BTreeMap<&str, &str> = BTreeMap::new();
    let mut name_to_id: BTreeMap<&str, &str> = BTreeMap::new();
    for pkg in meta["packages"].as_array().unwrap() {
        let id = pkg["id"].as_str().unwrap();
        let name = pkg["name"].as_str().unwrap();
        id_to_name.insert(id, name);
        name_to_id.entry(name).or_insert(id);
    }

    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for node in meta["resolve"]["nodes"].as_array().unwrap() {
        let id = node["id"].as_str().unwrap();
        let deps = node["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d.as_str())
            .collect();
        adj.insert(id, deps);
    }

    for root_crate in ["meowoo-ipc", "meowoo-tray"] {
        let root_id = *name_to_id
            .get(root_crate)
            .unwrap_or_else(|| panic!("missing workspace crate '{root_crate}'"));
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::from([root_id]);
        visited.insert(root_id);

        while let Some(curr) = queue.pop_front() {
            let pkg_name = id_to_name[curr];
            assert!(
                !pkg_name.starts_with("rune"),
                "crate '{root_crate}' must have zero transitive rune dependencies (reached '{pkg_name}')"
            );
            if let Some(children) = adj.get(curr) {
                for &child in children {
                    if visited.insert(child) {
                        queue.push_back(child);
                    }
                }
            }
        }
    }
}
