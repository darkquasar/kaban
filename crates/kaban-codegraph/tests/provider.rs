//! `HeadCache` with injected inputs (stage1-plan CG5.2): one fetch per head sha, a failed
//! fetch leaves the cache unchanged, and any other sha refetches.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: failures are the assertion

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kaban_codegraph::{HeadCache, HeadInput};

fn commit(n: u8) -> String {
    format!("{n:02x}").repeat(20)
}

fn head(commit: &str, ancestors: &[&str]) -> HeadInput {
    HeadInput {
        commit: commit.to_owned(),
        ancestors: ancestors.iter().map(|a| (*a).to_owned()).collect(),
    }
}

#[test]
fn provider_head_cache_keyed_by_head_sha() {
    let cache = HeadCache::new();
    assert!(format!("{cache:?}").contains("HeadCache"));
    let calls = AtomicUsize::new(0);
    let calls = &calls;
    let ancestors = |parent: u8| {
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, String>(vec![commit(parent)])
        }
    };
    let (c0, c1) = (commit(0x30), commit(0x32));

    // the same sha: one fetch, the same `Arc`, the head is the key plus the fetched ancestors
    let first = cache.get_or_refresh(&c0, ancestors(0x20)).unwrap();
    let again = cache.get_or_refresh(&c0, ancestors(0x21)).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(*first, head(&c0, &[&commit(0x20)]));

    // a new sha (a same-branch commit, a checkout, anything): a second fetch, the new value
    let refreshed = cache.get_or_refresh(&c1, ancestors(0x30)).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(*refreshed, head(&c1, &[&c0]));
    assert!(!Arc::ptr_eq(&first, &refreshed));

    // a failed fetch leaves the cache unchanged: the previous sha still hits
    let failed = cache.get_or_refresh(&commit(0x33), || {
        Err::<Vec<String>, _>("git failed".to_owned())
    });
    assert_eq!(failed.unwrap_err(), "git failed");
    let still = cache.get_or_refresh(&c1, ancestors(0x34)).unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "no fetch: the last sha is still cached"
    );
    assert!(Arc::ptr_eq(&refreshed, &still));

    // any other sha refetches, an earlier one too (the cache holds one head)
    let back = cache.get_or_refresh(&c0, ancestors(0x20)).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(*back, *first);
    assert!(!Arc::ptr_eq(&first, &back));
}
