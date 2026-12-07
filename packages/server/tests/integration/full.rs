//! Writing to a bucket that refuses writes because it is full or keeps
//! failing.

use std::fs;

use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, RETRY_AFTER};
use tokio::process::Command;

use crate::harness::{Server, Stack, client_bin, forbidden_bucket, full_bucket, text};

/// A name that the client uploads as sstate.
const SSTATE: &str =
    "sstate:zlib:core2-64-poky-linux:1.3:r0:core2-64:11:abcd_populate_sysroot.tar.zst";

/// Starts a server whose only cache writes to a full bucket.
async fn full_stack() -> (Stack, Server) {
    let bucket = full_bucket().await;
    let stack = Stack::new(&format!(
        "[stores.full]\nbucket = \"{bucket}\"\nprefix = \"$prefix\"\n\n[caches.main]\nstore = \
         \"full\"\npublic = true\n"
    ))
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    (stack, server)
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn answers_507_when_the_bucket_is_full() {
    let (stack, server) = full_stack().await;
    let token = stack.token(&["main"]).await;
    let put = async |path: &str, body: Vec<u8>| {
        server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(body)
            .send()
            .await
            .unwrap()
    };

    let refused = put("main/first", b"first".to_vec()).await;
    assert_eq!(
        refused.status(),
        StatusCode::INSUFFICIENT_STORAGE,
        "the refused write is reported"
    );
    assert!(
        refused.headers().contains_key(RETRY_AFTER),
        "the client learns when to retry"
    );

    let paused = put("main/large", vec![0; 16 << 20]).await;
    assert_eq!(
        paused.status(),
        StatusCode::INSUFFICIENT_STORAGE,
        "a large upload to the paused store is answered before its body is read"
    );

    let requested: i64 = stack
        .database()
        .await
        .query_one(
            "SELECT count(*) FROM task WHERE kind = 'evict' AND requested_by = 'refused-write'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(requested, 1, "the refusal requests one eviction");
    assert!(server.stop().await.success(), "serve stops cleanly");
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn the_client_pauses_when_the_server_is_full() {
    let (stack, server) = full_stack().await;
    let token = stack.token(&["main"]).await;
    let sstate = stack.dir().join("sstate");
    fs::create_dir_all(&sstate).unwrap();
    for prefix in ["ab", "cd", "ef"] {
        let name = SSTATE.replace("abcd_", &format!("{prefix}00_"));
        fs::write(sstate.join(name), "sstate").unwrap();
    }
    let dir = sstate.display().to_string();
    let output = Command::new(client_bin())
        .args(["yocto", "push-sstate", "--cache", "main", "--dir", &dir])
        .env("GRANARY_SERVER", server.url(""))
        .env("GRANARY_TOKEN", &token)
        .output()
        .await
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the client fails: {log}");
    assert_eq!(
        log.matches("pausing uploads").count(),
        1,
        "the client pauses once: {log}"
    );
    assert!(
        log.contains("the server paused uploads"),
        "the client names the cause: {log}"
    );
    assert!(
        !log.contains("upload failed"),
        "the paused uploads aren't reported one by one: {log}"
    );
    assert!(server.stop().await.success(), "serve stops cleanly");
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn tiering_skips_a_full_store() {
    let bucket = full_bucket().await;
    let stack = Stack::new(&format!(
        r#"
[stores.short]
bucket = "$bucket"
prefix = "$prefix/short"

[stores.full]
bucket = "{bucket}"
prefix = "$prefix"

[caches.main]
store = "full"
retention = "30d"
public = true

[caches.pr]
store = "short"
retention = "7d"
public = true
"#
    ))
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["pr"]).await;
    let status = server
        .http()
        .put(server.url("pr/shared"))
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body("shared content")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::CREATED, "the object is stored");
    assert!(server.stop().await.success(), "serve stops cleanly");
    let database = stack.database().await;
    database
        .execute(
            "INSERT INTO entry (cache, key, blob_id) SELECT 'main', 'shared', blob_id FROM entry \
             WHERE key = 'shared'",
            &[],
        )
        .await
        .unwrap();

    let output = stack.run(&["tier"]).await;
    assert!(output.status.success(), "tier failed: {}", text(&output));
    let store: String = database
        .query_one("SELECT store FROM chunk", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        store, "short",
        "the chunk stays until the full store has room"
    );
    let requested: i64 = database
        .query_one(
            "SELECT count(*) FROM task WHERE kind = 'evict' AND requested_by = 'refused-write'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(requested, 1, "the refusal requests an eviction");
}

#[tokio::test]
#[ignore = "needs Postgres and object storage"]
async fn pauses_writes_that_keep_failing() {
    let bucket = forbidden_bucket().await;
    let stack = Stack::new(&format!(
        "[stores.denied]\nbucket = \"{bucket}\"\nprefix = \"$prefix\"\n\n[caches.main]\nstore = \
         \"denied\"\npublic = true\n"
    ))
    .await;
    stack.migrate().await;
    let server = stack.serve().await;
    let token = stack.token(&["main"]).await;
    let put = async |path: &str| {
        server
            .http()
            .put(server.url(path))
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .body(path.as_bytes().to_vec())
            .send()
            .await
            .unwrap()
    };

    for path in ["main/first", "main/second"] {
        assert_eq!(
            put(path).await.status(),
            StatusCode::BAD_GATEWAY,
            "a single failure is reported as it is"
        );
    }
    let tripped = put("main/third").await;
    assert_eq!(
        tripped.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "the third failure in a row pauses writes"
    );
    assert!(
        tripped.headers().contains_key(RETRY_AFTER),
        "the client learns when to retry"
    );
    assert_eq!(
        put("main/fourth").await.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "writes stay paused"
    );
    assert!(server.stop().await.success(), "serve stops cleanly");
}
