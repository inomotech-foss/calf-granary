//! Deleting objects older than their retention or that don't fit in their
//! store.

use core::iter;
use core::time::Duration;

use object_store::path::Path;
use object_store::{ObjectStoreExt as _, PutPayload};
use reqwest::StatusCode;
use reqwest::header::AUTHORIZATION;
use tokio::time;

use crate::harness::{EMPTY, Stack, text};

const CACHES: &str = r#"
collection_grace = "1s"

[caches.short]
store = "test"
retention = "3s"
public = true

[caches.kept]
store = "test"
public = true
"#;

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn prunes_unused_objects() {
    let stack = Stack::new(CACHES).await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["short", "kept"]).await;
    for path in ["short/read", "short/unread", "kept/unread"] {
        let status = server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(path.as_bytes().to_vec())
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::CREATED, "{path} is stored");
    }
    time::sleep(Duration::from_secs(4)).await;
    let read = server
        .http()
        .get(server.url("short/read"))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), StatusCode::OK, "the object is read");
    assert!(server.stop().await.success(), "serve records the read");

    let output = stack.run(&["prune"]).await;
    assert!(output.status.success(), "prune failed: {}", text(&output));

    let restarted = stack.serve().await;
    let cases = [
        (
            "short/read",
            StatusCode::OK,
            "a recently read object is kept",
        ),
        (
            "short/unread",
            StatusCode::NOT_FOUND,
            "an unused object is deleted",
        ),
        (
            "kept/unread",
            StatusCode::OK,
            "caches without retention are kept",
        ),
    ];
    for (path, expected, reason) in cases {
        let status = restarted
            .http()
            .head(restarted.url(path))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, expected, "{reason}");
    }
    assert!(restarted.stop().await.success(), "serve stops cleanly");

    let database = stack.database().await;
    let expiries = database
        .query("SELECT cache, expired FROM prune_expiry", &[])
        .await
        .unwrap();
    let expiries: Vec<(String, i64)> = expiries
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        expiries,
        [("short".to_owned(), 1)],
        "the expiry is recorded"
    );
    let collection = database
        .query_one(
            "SELECT deleted_blobs, deleted_chunks FROM prune_collection",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (collection.get::<_, i64>(0), collection.get::<_, i64>(1)),
        (1, 1),
        "the content of the expired entry is collected"
    );
    let chunks: i64 = database
        .query_one("SELECT count(*) FROM chunk", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(chunks, 2, "the content of the kept entries remains");
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn evicts_least_recently_used_objects() {
    let stack = Stack::new(
        r#"
collection_grace = "1s"

[stores.test]
bucket = "$bucket"
prefix = "$prefix"
max_size = "100B"

[caches.main]
store = "test"
public = true
"#,
    )
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["main"]).await;
    for path in ["main/first", "main/second", "main/third"] {
        let status = server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(format!("{path:-<40}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::CREATED, "{path} is stored");
    }
    let read = server
        .http()
        .get(server.url("main/first"))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), StatusCode::OK, "the object is read");
    assert!(server.stop().await.success(), "serve records the read");
    time::sleep(Duration::from_secs(2)).await;

    let output = stack.run(&["evict"]).await;
    assert!(output.status.success(), "evict failed: {}", text(&output));

    let restarted = stack.serve().await;
    let cases = [
        (
            "main/first",
            StatusCode::OK,
            "a recently read object is kept",
        ),
        (
            "main/second",
            StatusCode::NOT_FOUND,
            "the least recently used object is evicted",
        ),
        (
            "main/third",
            StatusCode::OK,
            "the store fits without evicting it",
        ),
    ];
    for (path, expected, reason) in cases {
        let status = restarted
            .http()
            .head(restarted.url(path))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, expected, "{reason}");
    }
    assert!(restarted.stop().await.success(), "serve stops cleanly");

    let database = stack.database().await;
    let evictions = database
        .query("SELECT store, evicted FROM eviction", &[])
        .await
        .unwrap();
    let evictions: Vec<(String, i64)> = evictions
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        evictions,
        [("test".to_owned(), 1)],
        "the eviction is recorded"
    );
    let chunks: i64 = database
        .query_one("SELECT count(*) FROM chunk", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(chunks, 2, "the content of the evicted entry is collected");
}

/// Bytes that zstd can't compress, the same for the same seed.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    iter::repeat_with(|| {
        state ^= state.wrapping_shl(13);
        state ^= state.wrapping_shr(7);
        state ^= state.wrapping_shl(17);
        u8::try_from(state & 0xFF).unwrap()
    })
    .take(len)
    .collect()
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn evicts_until_shared_chunks_fit() {
    let stack = Stack::new(
        r#"
collection_grace = "1s"

[stores.test]
bucket = "$bucket"
prefix = "$prefix"
max_size = "2MiB"

[caches.main]
store = "test"
chunking = true
public = true
"#,
    )
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["main"]).await;
    let shared = noise(1, 1536 << 10);
    let bodies = [
        (
            "main/first",
            [shared.as_slice(), &noise(2, 256 << 10)].concat(),
        ),
        (
            "main/second",
            [shared.as_slice(), &noise(3, 256 << 10)].concat(),
        ),
        ("main/third", noise(4, 1 << 20)),
    ];
    for (path, body) in bodies {
        let status = server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(body)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::CREATED, "{path} is stored");
    }
    assert!(server.stop().await.success(), "serve stops cleanly");
    let database = stack.database().await;
    database
        .batch_execute(
            "UPDATE entry SET accessed_at = now() - interval '3 days' WHERE key = 'first'; UPDATE \
             entry SET accessed_at = now() - interval '2 days' WHERE key = 'second'; UPDATE entry \
             SET accessed_at = now() - interval '1 day' WHERE key = 'third'",
        )
        .await
        .unwrap();
    time::sleep(Duration::from_secs(2)).await;

    let output = stack.run(&["evict"]).await;
    assert!(output.status.success(), "evict failed: {}", text(&output));

    let kept: Vec<String> = database
        .query("SELECT key FROM entry ORDER BY key", &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        kept,
        ["third"],
        "evicting the first object frees only its own chunks, so the second follows"
    );
    let stored: i64 = database
        .query_one(
            "SELECT coalesce(sum(stored_size), 0)::bigint FROM chunk WHERE state = 'valid'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        stored <= 2 << 20,
        "collection frees the chunks of the evicted objects: {stored} bytes left"
    );
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn expires_entries_on_probation() {
    let stack = Stack::new(
        r#"
[caches.main]
store = "test"
probation = "1h"
public = true
"#,
    )
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["main"]).await;
    for (path, body) in [
        ("main/reused", "reused"),
        ("main/copy", "reused"),
        ("main/unused", "unused"),
    ] {
        let status = server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(body)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::CREATED, "{path} is stored");
    }
    stack
        .database()
        .await
        .execute(
            "UPDATE entry SET created_at = now() - interval '2 hours'",
            &[],
        )
        .await
        .unwrap();
    let read = server
        .http()
        .get(server.url("main/reused"))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), StatusCode::OK, "the object is read");
    assert!(server.stop().await.success(), "serve records the read");

    let output = stack.run(&["prune"]).await;
    assert!(output.status.success(), "prune failed: {}", text(&output));

    let restarted = stack.serve().await;
    let cases = [
        (
            "main/reused",
            StatusCode::OK,
            "an object read an hour after its upload is kept",
        ),
        (
            "main/copy",
            StatusCode::OK,
            "an unread object with the content of a promoted one is kept",
        ),
        (
            "main/unused",
            StatusCode::NOT_FOUND,
            "an object that wasn't read again expires",
        ),
    ];
    for (path, expected, reason) in cases {
        let status = restarted
            .http()
            .head(restarted.url(path))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, expected, "{reason}");
    }
    assert!(restarted.stop().await.success(), "serve stops cleanly");
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn evicts_entries_on_probation_first() {
    let stack = Stack::new(
        r#"
collection_grace = "1s"

[stores.test]
bucket = "$bucket"
prefix = "$prefix"
max_size = "100B"

[caches.main]
store = "test"
public = true
"#,
    )
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["main"]).await;
    for path in ["main/old", "main/new"] {
        let status = server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(format!("{path:-<60}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::CREATED, "{path} is stored");
    }
    assert!(server.stop().await.success(), "serve stops cleanly");
    stack
        .database()
        .await
        .execute("UPDATE entry SET promoted = true WHERE key = 'old'", &[])
        .await
        .unwrap();
    time::sleep(Duration::from_secs(2)).await;

    let output = stack.run(&["evict"]).await;
    assert!(output.status.success(), "evict failed: {}", text(&output));

    let restarted = stack.serve().await;
    let cases = [
        (
            "main/old",
            StatusCode::OK,
            "the promoted object is kept although it is older",
        ),
        (
            "main/new",
            StatusCode::NOT_FOUND,
            "the object on probation is evicted",
        ),
    ];
    for (path, expected, reason) in cases {
        let status = restarted
            .http()
            .head(restarted.url(path))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, expected, "{reason}");
    }
    assert!(restarted.stop().await.success(), "serve stops cleanly");
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn evicts_whole_blobs() {
    let stack = Stack::new(
        r#"
collection_grace = "1s"

[stores.test]
bucket = "$bucket"
prefix = "$prefix"
max_size = "100B"

[caches.main]
store = "test"
public = true
"#,
    )
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["main"]).await;
    let shared = "s".repeat(60);
    let other = "o".repeat(60);
    for (path, body) in [
        ("main/promoted", &shared),
        ("main/copy", &shared),
        ("main/old", &other),
    ] {
        let status = server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(body.clone())
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::CREATED, "{path} is stored");
    }
    assert!(server.stop().await.success(), "serve stops cleanly");
    stack
        .database()
        .await
        .batch_execute(
            "UPDATE entry SET promoted = key <> 'copy'; UPDATE entry SET accessed_at = now() - \
             interval '1 day' WHERE key = 'old'",
        )
        .await
        .unwrap();
    time::sleep(Duration::from_secs(2)).await;

    let output = stack.run(&["evict"]).await;
    assert!(output.status.success(), "evict failed: {}", text(&output));

    let restarted = stack.serve().await;
    let cases = [
        ("main/promoted", StatusCode::OK, "the recent object is kept"),
        (
            "main/copy",
            StatusCode::OK,
            "an unpromoted object that shares a promoted blob is kept",
        ),
        (
            "main/old",
            StatusCode::NOT_FOUND,
            "the least recently used blob is evicted",
        ),
    ];
    for (path, expected, reason) in cases {
        let status = restarted
            .http()
            .head(restarted.url(path))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, expected, "{reason}");
    }
    assert!(restarted.stop().await.success(), "serve stops cleanly");
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn keeps_stores_within_their_maximum_size() {
    let stack = Stack::new(
        r#"
[stores.test]
bucket = "$bucket"
prefix = "$prefix"
max_size = "100B"

[caches.main]
store = "test"
public = true
"#,
    )
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["main"]).await;
    for path in ["main/first", "main/second"] {
        let status = server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(format!("{path:-<47}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::CREATED, "{path} is stored");
    }
    assert!(server.stop().await.success(), "serve stops cleanly");

    let output = stack.run(&["evict"]).await;
    assert!(output.status.success(), "evict failed: {}", text(&output));
    let entries: i64 = stack
        .database()
        .await
        .query_one("SELECT count(*) FROM entry", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        entries, 2,
        "a store above its target but within its maximum size is kept"
    );
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn sweeps_objects_without_chunks() {
    let stack = Stack::new("collection_grace = \"1s\"\ncaches = {}").await;
    stack.migrate().await;
    let store = stack.store();
    let orphan = Path::from("chunks/orphan");
    store
        .put(&orphan, PutPayload::from("orphan"))
        .await
        .unwrap();
    time::sleep(Duration::from_secs(2)).await;

    let output = stack.run(&["prune"]).await;
    assert!(output.status.success(), "prune failed: {}", text(&output));
    assert!(
        matches!(
            store.head(&orphan).await,
            Err(object_store::Error::NotFound { path: _, source: _ })
        ),
        "the object is deleted"
    );
    let swept: i64 = stack
        .database()
        .await
        .query_one("SELECT swept_objects FROM prune_collection", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(swept, 1, "the sweep is recorded");
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn moves_chunks_to_longer_lived_stores() {
    let stack = Stack::new(
        r#"
collection_grace = "1s"

[stores.short]
bucket = "$bucket"
prefix = "$prefix/short"

[stores.long]
bucket = "$bucket"
prefix = "$prefix/long"

[caches.main]
store = "long"
retention = "30d"
public = true

[caches.pr]
store = "short"
retention = "7d"
public = true
fallback = "main"
"#,
    )
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["main", "pr"]).await;
    for path in ["pr/shared", "main/shared"] {
        let status = server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body("shared content")
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::CREATED, "{path} is stored");
    }
    assert!(server.stop().await.success(), "serve stops cleanly");

    let database = stack.database().await;
    let store = async || -> String {
        database
            .query_one("SELECT store FROM chunk WHERE state = 'valid'", &[])
            .await
            .unwrap()
            .get(0)
    };
    assert_eq!(store().await, "short", "the first writer placed the chunk");
    let output = stack.run(&["tier"]).await;
    assert!(output.status.success(), "tier failed: {}", text(&output));
    assert_eq!(store().await, "long", "the chunk moved to main's store");

    let restarted = stack.serve().await;
    for path in ["main/shared", "pr/shared"] {
        let body = restarted
            .http()
            .get(restarted.url(path))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "shared content", "{path} still reads");
    }
    assert!(restarted.stop().await.success(), "serve stops cleanly");

    time::sleep(Duration::from_secs(2)).await;
    let pruned = stack.run(&["prune"]).await;
    assert!(pruned.status.success(), "prune failed: {}", text(&pruned));
    let retired: i64 = database
        .query_one("SELECT retired_objects FROM prune_collection", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        retired, 1,
        "the old object is deleted after the grace period"
    );
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn deletes_old_finished_tasks() {
    let stack = Stack::new(EMPTY).await;
    stack.migrate().await;
    let database = stack.database().await;
    let insert = async |state: &str, failure: Option<&str>, age: Option<&str>| -> i64 {
        database
            .query_one(
                "INSERT INTO task (kind, requested_by, state, worker, lease_expires_at, failure, \
                 created_at, finished_at) VALUES ('tier', 'test', $1::text::task_state, CASE WHEN \
                 $1 = 'running' THEN 'gone' END, CASE WHEN $1 = 'running' THEN now() + interval \
                 '1 hour' END, $2, now() - interval '60 days', now() - $3::text::interval) \
                 RETURNING id",
                &[&state, &failure, &age],
            )
            .await
            .unwrap()
            .get(0)
    };
    let old_done = insert("done", None, Some("31 days")).await;
    insert("failed", Some("broken"), Some("31 days")).await;
    let recent_done = insert("done", None, Some("29 days")).await;
    let pending = insert("pending", None, None).await;
    let running = insert("running", None, None).await;
    database
        .execute(
            "INSERT INTO tier_run (task_id, moved_chunks, moved_bytes) VALUES ($1, 0, 0)",
            &[&old_done],
        )
        .await
        .unwrap();

    let output = stack.run(&["prune"]).await;
    assert!(output.status.success(), "prune failed: {}", text(&output));

    let remaining: Vec<i64> = database
        .query("SELECT id FROM task WHERE kind = 'tier' ORDER BY id", &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        remaining,
        [recent_done, pending, running],
        "only old finished tasks are deleted"
    );
    let results: i64 = database
        .query_one("SELECT count(*) FROM tier_run", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(results, 0, "the results of deleted tasks are deleted");
}
