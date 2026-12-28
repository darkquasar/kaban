//! The first control shapes of the code side (stage1-spec §6.1, G1-S2): `snapshot_commit`,
//! `isolation` and `policy`. Self-contained: no shared harness.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

use kaban_api::control::{ISOLATION_VALUES, POLICY_VALUES, SNAPSHOT_COMMIT, Shape};
use kaban_codegraph::{IsolationTier, Policy as PolicyLabel};

#[test]
fn control_entries_shapes() {
    // `snapshot_commit` and its siblings: 7 to 64 lowercase hex, nothing else (SO-2 admission)
    assert_eq!(SNAPSHOT_COMMIT, Shape::Hex { min: 7, max: 64 });
    assert!(SNAPSHOT_COMMIT.accepts(&"a".repeat(7)));
    assert!(SNAPSHOT_COMMIT.accepts(&"0".repeat(40)));
    assert!(SNAPSHOT_COMMIT.accepts(&"f".repeat(64)));
    assert!(!SNAPSHOT_COMMIT.accepts(&"a".repeat(6)));
    assert!(!SNAPSHOT_COMMIT.accepts(&"a".repeat(65)));
    assert!(!SNAPSHOT_COMMIT.accepts("ABCDEF1"), "uppercase is refused");
    assert!(!SNAPSHOT_COMMIT.accepts("abcdefg"), "`g` is not hex");
    assert!(!SNAPSHOT_COMMIT.accepts(""));

    // `isolation`: exactly the tiers `meta.isolation` can hold, in the spec's order
    let tiers = [
        IsolationTier::Namespaces,
        IsolationTier::Container,
        IsolationTier::None,
    ]
    .map(IsolationTier::as_str);
    assert_eq!(ISOLATION_VALUES, &tiers);
    let isolation = Shape::Enum(ISOLATION_VALUES);
    for tier in tiers {
        assert!(isolation.accepts(tier));
    }
    assert!(!isolation.accepts("vm"));
    assert!(!isolation.accepts("Namespaces"));

    // `policy`: the currency values of cg-join-v1 §4 plus DF-3's `off` (q1-3), the emitted
    // labels in variant order
    let labels =
        [PolicyLabel::Current, PolicyLabel::Stale, PolicyLabel::Off].map(PolicyLabel::as_str);
    assert_eq!(POLICY_VALUES, &labels);
    let policy = Shape::Enum(POLICY_VALUES);
    for label in labels {
        assert!(policy.accepts(label), "{label}");
    }
    assert!(!policy.accepts("Current") && !policy.accepts(""));
}
