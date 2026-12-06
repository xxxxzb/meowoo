//! Static architecture DAG verification (`cargo metadata`), enforcing dual-binary crate
//! boundaries and verifying that the resident `meowoo` binary has zero transitive `rune` or
//! `meowoo-ui` dependencies.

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
    assert_eq!(packages.len(), 11, "expected all 11 workspace crates");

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

        // Rule 1: Only `meowoo-ui` may depend directly on `rune`, and tray ownership lives strictly
        // in the resident `meowoo` daemon (`meowoo-tray`), never in `meowoo-ui`.
        if name != "meowoo-ui" {
            assert!(
                !deps.iter().any(|d| d.starts_with("rune")),
                "crate '{name}' must not depend on Rune directly (found deps: {deps:?})"
            );
        } else {
            assert!(deps.contains(&"rune"), "meowoo-ui must depend on rune");
            assert!(
                !deps.iter().any(|d| *d == "meowoo-tray"
                    || *d == "tray-icon"
                    || *d == "muda"
                    || d.starts_with("objc2")),
                "meowoo-ui must not depend on tray/AppKit crates (found deps: {deps:?})"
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

        // Rule 4: `meowoo-ipc` is a pure protocol + std client crate (zero rune, tray, UI, or async runtime deps).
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

        // Rule 6: Resident `meowoo` daemon must NEVER depend on `meowoo-ui` or `rune`, and hosts `meowoo-tray`.
        if name == "meowoo" {
            assert!(
                !deps
                    .iter()
                    .any(|d| d.starts_with("rune") || *d == "meowoo-ui"),
                "resident crate 'meowoo' must not depend on rune or meowoo-ui (found deps: {deps:?})"
            );
            assert!(
                deps.contains(&"meowoo-tray"),
                "resident crate 'meowoo' must depend on meowoo-tray"
            );
        }

        // Rule 7: Thin `meowoo-window` binary hosts `meowoo-ui` + `meowoo-ipc` without pulling in tokio/tray/core-manager.
        if name == "meowoo-window" {
            assert!(
                deps.contains(&"meowoo-ui"),
                "meowoo-window must depend on meowoo-ui"
            );
            assert!(
                deps.contains(&"meowoo-ipc"),
                "meowoo-window must depend on meowoo-ipc"
            );
            assert!(
                !deps.iter().any(|d| d.starts_with("tokio")
                    || *d == "meowoo"
                    || *d == "meowoo-tray"
                    || *d == "tray-icon"
                    || *d == "meowoo-core-manager"
                    || *d == "meowoo-core-client"),
                "meowoo-window must remain thin without backend/tray/tokio deps (found deps: {deps:?})"
            );
        }
    }

    for required in ["meowoo-ipc", "meowoo-tray", "meowoo-window", "meowoo"] {
        assert!(
            seen_crates.contains(required),
            "workspace must include {required}"
        );
    }
}

#[test]
fn resident_meowoo_ipc_and_tray_have_zero_transitive_rune_or_ui_dependencies() {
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

    for root_crate in ["meowoo", "meowoo-ipc", "meowoo-tray"] {
        let root_id = *name_to_id
            .get(root_crate)
            .unwrap_or_else(|| panic!("missing workspace crate '{root_crate}'"));
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::from([root_id]);
        visited.insert(root_id);

        while let Some(curr) = queue.pop_front() {
            let pkg_name = id_to_name[curr];
            assert!(
                !pkg_name.starts_with("rune") && pkg_name != "meowoo-ui",
                "crate '{root_crate}' must have zero transitive rune/meowoo-ui dependencies (reached '{pkg_name}')"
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

    for ui_crate in ["meowoo-ui", "meowoo-window"] {
        let root_id = *name_to_id
            .get(ui_crate)
            .unwrap_or_else(|| panic!("missing workspace crate '{ui_crate}'"));
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::from([root_id]);
        visited.insert(root_id);

        while let Some(curr) = queue.pop_front() {
            let pkg_name = id_to_name[curr];
            assert!(
                pkg_name != "meowoo-tray" && pkg_name != "tray-icon" && pkg_name != "muda",
                "crate '{ui_crate}' must have zero transitive tray dependencies (reached '{pkg_name}')"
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
