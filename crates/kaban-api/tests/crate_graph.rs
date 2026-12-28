//! The crate-graph slice of CG-JOIN v1 §2 (SO-3; engine-plan E2.6): `crate_graph_acyclic` over
//! `cargo metadata`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// `(name, kind)` of every dependency edge of each workspace member; `kind` is `normal`,
/// `dev` or `build`.
fn member_edges() -> BTreeMap<String, Vec<(String, String)>> {
    let out = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(workspace_root())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let meta: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut edges = BTreeMap::new();
    for pkg in meta["packages"].as_array().unwrap() {
        let name = pkg["name"].as_str().unwrap().to_owned();
        let deps = pkg["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d["name"].as_str().unwrap().to_owned(),
                    d["kind"].as_str().unwrap_or("normal").to_owned(),
                )
            })
            .collect();
        edges.insert(name, deps);
    }
    edges
}

/// One DFS step of the acyclicity check (white 0, grey 1, black 2).
fn visit<'a>(
    node: &'a str,
    normal: &BTreeMap<&'a str, Vec<&'a str>>,
    state: &mut BTreeMap<&'a str, u8>,
    stack: &mut Vec<&'a str>,
) {
    match state.get(node) {
        Some(2) => return,
        Some(1) => panic!("cycle through {node}: {stack:?}"),
        _ => {}
    }
    state.insert(node, 1);
    stack.push(node);
    for dep in &normal[node] {
        visit(dep, normal, state, stack);
    }
    stack.pop();
    state.insert(node, 2);
}

/// Contract §2 (SO-3): `kaban-codegraph` depends on `kaban-core` and utility crates only, never
/// on `kaban-policy`, `kaban-store-sqlite` or `kaban-api`; `kaban-core` has no edge of any kind
/// to `kaban-codegraph`; `kaban-store-sqlite -> kaban-codegraph` is a dev edge only;
/// `kaban-api -> kaban-codegraph` is normal; the normal graph over the members is acyclic.
#[test]
fn crate_graph_acyclic() {
    let edges = member_edges();
    let members: BTreeSet<&str> = edges.keys().map(String::as_str).collect();
    assert!(members.contains("kaban-codegraph"), "{members:?}");

    let codegraph_normal: BTreeSet<&str> = edges["kaban-codegraph"]
        .iter()
        .filter(|(_, kind)| kind == "normal")
        .map(|(name, _)| name.as_str())
        .collect();
    let allowed: BTreeSet<&str> = [
        "kaban-core",
        "rusqlite",
        "sqlite-vfs",
        "tempfile",
        "getrandom",
        "hmac",
        "sha2",
        "blake3",
        "serde",
        "serde_json",
        "thiserror",
        "hex",
        "zeroize",
        "tracing",
        "rustix",
    ]
    .into_iter()
    .collect();
    assert!(
        codegraph_normal.is_subset(&allowed),
        "kaban-codegraph normal deps outside the allowlist: {:?}",
        codegraph_normal.difference(&allowed).collect::<Vec<_>>()
    );
    assert!(codegraph_normal.contains("kaban-core"));
    for (name, kind) in &edges["kaban-codegraph"] {
        assert!(
            !matches!(
                name.as_str(),
                "kaban-policy" | "kaban-store-sqlite" | "kaban-api"
            ),
            "forbidden edge kaban-codegraph -> {name} ({kind})"
        );
    }
    assert!(
        !edges["kaban-core"]
            .iter()
            .any(|(name, _)| name == "kaban-codegraph"),
        "kaban-core must not depend on kaban-codegraph in any way"
    );
    let store_to_codegraph: Vec<&str> = edges["kaban-store-sqlite"]
        .iter()
        .filter(|(name, _)| name == "kaban-codegraph")
        .map(|(_, kind)| kind.as_str())
        .collect();
    assert_eq!(
        store_to_codegraph,
        vec!["dev"],
        "store -> codegraph is dev-only"
    );
    assert!(
        edges["kaban-api"]
            .iter()
            .any(|(name, kind)| name == "kaban-codegraph" && kind == "normal"),
        "kaban-api -> kaban-codegraph is a normal edge"
    );

    // the normal graph among members is acyclic (DFS with colours)
    let normal: BTreeMap<&str, Vec<&str>> = edges
        .iter()
        .map(|(name, deps)| {
            (
                name.as_str(),
                deps.iter()
                    .filter(|(dep, kind)| kind == "normal" && members.contains(dep.as_str()))
                    .map(|(dep, _)| dep.as_str())
                    .collect(),
            )
        })
        .collect();
    let mut state = BTreeMap::new();
    for node in normal.keys() {
        visit(node, &normal, &mut state, &mut Vec::new());
    }
}
