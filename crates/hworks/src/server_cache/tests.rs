use std::time::Duration;

use axum::body::Bytes;
use futures_util::future::join_all;

use super::store::Memory;
use super::{Cache, CacheStorage, CacheStore, open};
use crate::errors::Result;

const MINUTE: Duration = Duration::from_secs(60);

#[tokio::test]
async fn the_memory_store_counts_keys_as_well_as_values() {
    let store = Memory::new(100_000);
    let value = Bytes::from(vec![0; 100]);
    let key = |i| format!("{i:0>500}");
    for i in 0..1000 {
        store.set(&key(i), value.clone(), MINUTE).await.unwrap();
    }
    assert!(store.size().await <= 100_000);
    let mut kept = 0;
    for i in 0..1000 {
        kept += usize::from(store.get(&key(i)).await.unwrap().is_some());
    }
    // Each has 600 bytes of its own: without the keys, more than twice as many would fit.
    assert!((1..=166).contains(&kept), "{kept}");

    let long = "k".repeat(200_000);
    store.set(&long, value, MINUTE).await.unwrap();
    store.size().await;
    assert_eq!(store.get(&long).await.unwrap(), None);
}

#[tokio::test]
async fn the_memory_store_never_holds_more_than_its_limit() {
    let store = Memory::new(64 * 1024);
    let value = Bytes::from(vec![0; 60_000]);
    for i in 0..30 {
        store
            .set(&i.to_string(), value.clone(), MINUTE)
            .await
            .unwrap();
        assert!(store.held() <= 64 * 1024, "{i}: {}", store.held());
    }
    let burst = (30..60).map(|i| {
        let (store, value) = (&store, value.clone());
        async move { store.set(&i.to_string(), value, MINUTE).await.unwrap() }
    });
    join_all(burst).await;
    assert!(store.held() <= 64 * 1024, "{}", store.held());
}

#[tokio::test]
async fn nothing_is_left_of_a_key_no_one_works_on() {
    let cache = Cache::new(&CacheStorage::memory());
    cache.set("set", &1, MINUTE).await.unwrap();
    let loaded = cache.get_or_set("loaded", MINUTE, || async { Ok(2) });
    assert_eq!(loaded.await.unwrap(), 2);
    cache.remove("set").await.unwrap();
    // A caller given up while it computes.
    let unending = cache.get_or_set("unending", MINUTE, std::future::pending::<Result<u32>>);
    let given_up = tokio::time::timeout(Duration::from_millis(10), unending);
    assert!(given_up.await.is_err());
    assert_eq!(cache.core.flights.len(), 0);
}

#[test]
fn a_damaged_entry_is_not_read() {
    let damaged: [&[u8]; 4] = [
        b"",
        b"\0\0\0\x05ab",
        b"\xff\xff\xff\xff",
        b"\0\0\0\x01\xff\xff\xff\xff",
    ];
    for entry in damaged {
        assert!(open(entry).is_none(), "{entry:?}");
    }
}
