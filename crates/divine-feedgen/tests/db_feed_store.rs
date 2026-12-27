use axum::body::Body;
use axum::http::{Request, StatusCode};
use diesel::Connection;
use diesel::PgConnection;
use diesel::RunQueryDsl;
use divine_feedgen::{app, DbFeedStore, FeedCursor, FeedSource, FeedStore};
use serial_test::serial;
use tower::util::ServiceExt;

fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://divine:divine_dev@[::1]:5432/divine_bridge".to_string())
}

fn execute_batch(conn: &mut PgConnection, sql: &str) {
    for statement in sql
        .split(';')
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        diesel::sql_query(statement).execute(conn).unwrap();
    }
}

fn reset_appview_tables(database_url: &str) {
    let mut conn =
        PgConnection::establish(database_url).expect("test database should be reachable");
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/003_appview_read_model/down.sql"),
    );
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/003_appview_read_model/up.sql"),
    );
}

fn reset_bridge_tables(database_url: &str) {
    let mut conn =
        PgConnection::establish(database_url).expect("test database should be reachable");
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/001_bridge_tables/up.sql"),
    );
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/010_record_mappings_feed_index/up.sql"),
    );
    diesel::sql_query("TRUNCATE TABLE record_mappings, account_links CASCADE")
        .execute(&mut conn)
        .expect("bridge tables should truncate");
}

fn seed_record_mappings(database_url: &str) {
    let mut conn =
        PgConnection::establish(database_url).expect("test database should be reachable");
    diesel::sql_query(
        "INSERT INTO account_links (
            nostr_pubkey, did, handle, crosspost_enabled, signing_key_id, plc_rotation_key_ref, provisioning_state
         ) VALUES (
            'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
            'did:plc:feedgen',
            'creator.divine.video',
            TRUE,
            'key-1',
            'rot-1',
            'ready'
         )",
    )
    .execute(&mut conn)
    .expect("account link should insert");

    diesel::sql_query(
        "INSERT INTO record_mappings (
            nostr_event_id, did, collection, rkey, at_uri, cid, status, created_at
         ) VALUES
            (
                'evt-old',
                'did:plc:feedgen',
                'app.bsky.feed.post',
                'old',
                'at://did:plc:feedgen/app.bsky.feed.post/old',
                'cid-old',
                'published',
                '2026-08-09T10:00:00Z'
            ),
            (
                'evt-tie-a',
                'did:plc:feedgen',
                'app.bsky.feed.post',
                'tie-a',
                'at://did:plc:feedgen/app.bsky.feed.post/tie-a',
                'cid-tie-a',
                'published',
                '2026-08-09T12:00:00Z'
            ),
            (
                'evt-tie-b',
                'did:plc:feedgen',
                'app.bsky.feed.post',
                'tie-b',
                'at://did:plc:feedgen/app.bsky.feed.post/tie-b',
                'cid-tie-b',
                'published',
                '2026-08-09T12:00:00Z'
            ),
            (
                'evt-deleted',
                'did:plc:feedgen',
                'app.bsky.feed.post',
                'deleted',
                'at://did:plc:feedgen/app.bsky.feed.post/deleted',
                'cid-del',
                'deleted',
                '2026-08-09T13:00:00Z'
            ),
            (
                'evt-taken-down',
                'did:plc:feedgen',
                'app.bsky.feed.post',
                'taken-down',
                'at://did:plc:feedgen/app.bsky.feed.post/taken-down',
                'cid-td',
                'taken_down',
                '2026-08-09T13:30:00Z'
            ),
            (
                'evt-profile',
                'did:plc:feedgen',
                'app.bsky.actor.profile',
                'self',
                'at://did:plc:feedgen/app.bsky.actor.profile/self',
                'cid-prof',
                'published',
                '2026-08-09T14:00:00Z'
            )",
    )
    .execute(&mut conn)
    .expect("record mappings should insert");
}

fn seed_appview_posts(database_url: &str) {
    let mut conn =
        PgConnection::establish(database_url).expect("test database should be reachable");
    diesel::sql_query(
        "INSERT INTO appview_posts (
            uri, did, rkey, created_at, text, search_text, deleted_at
         ) VALUES
            (
                'at://did:plc:feedgen/app.bsky.feed.post/old',
                'did:plc:feedgen',
                'old',
                '2026-08-09T10:00:00Z',
                'old post',
                'old post',
                NULL
            ),
            (
                'at://did:plc:feedgen/app.bsky.feed.post/newest',
                'did:plc:feedgen',
                'newest',
                '2026-08-09T12:00:00Z',
                'newest post',
                'newest post',
                NULL
            ),
            (
                'at://did:plc:feedgen/app.bsky.feed.post/deleted',
                'did:plc:feedgen',
                'deleted',
                '2026-08-09T13:00:00Z',
                'deleted post',
                'deleted post',
                '2026-08-09T13:30:00Z'
            )",
    )
    .execute(&mut conn)
    .expect("appview posts should insert");
}

// r2d2 replenishes toward `min_idle` in the background, so the last checkout can
// leave a `PQconnectdb` running on the pool's thread pool. That handshake is
// inside OpenSSL, and libc runs `OPENSSL_cleanup` as soon as the test binary
// reaches `exit()`; the two race and segfault the process after the assertions
// have already passed.
//
// Call this once nothing in the test still holds a pool. Dropping first is what
// stops r2d2 scheduling more connects, because a queued `add_connection` job
// only holds a `Weak` to the pool; this wait is for the one that already
// started.
async fn settle_pool_teardown() {
    const SETTLE: std::time::Duration = std::time::Duration::from_millis(250);
    tokio::time::sleep(SETTLE).await;
}

#[tokio::test]
#[serial]
async fn db_feed_store_paginates_published_record_mappings() {
    let database_url = test_database_url();
    reset_bridge_tables(&database_url);
    seed_record_mappings(&database_url);

    let store = DbFeedStore::connect(&database_url).expect("store should connect");

    let page1 = store
        .latest_posts(2, None)
        .await
        .expect("page 1 should load");
    assert_eq!(
        page1.posts,
        vec![
            "at://did:plc:feedgen/app.bsky.feed.post/tie-b",
            "at://did:plc:feedgen/app.bsky.feed.post/tie-a",
        ]
    );
    let cursor1 = page1.cursor.expect("page 1 should emit a cursor");
    let parsed_cursor1 = FeedCursor::parse(&cursor1).expect("cursor should parse");

    let page2 = store
        .trending_posts(2, Some(&parsed_cursor1))
        .await
        .expect("page 2 should load");
    assert_eq!(
        page2.posts,
        vec!["at://did:plc:feedgen/app.bsky.feed.post/old"]
    );
    assert!(page2.cursor.is_none());

    // Tie-breaker cursor after tie-b returns tie-a then old.
    let tie_page = store
        .latest_posts(1, None)
        .await
        .expect("single-item page should load");
    let tie_cursor = FeedCursor::parse(tie_page.cursor.as_deref().unwrap()).unwrap();
    let after_tie = store
        .latest_posts(usize::MAX, Some(&tie_cursor))
        .await
        .expect("after-tie page should clamp limit and load");
    assert_eq!(
        after_tie.posts,
        vec![
            "at://did:plc:feedgen/app.bsky.feed.post/tie-a",
            "at://did:plc:feedgen/app.bsky.feed.post/old",
        ]
    );
    assert!(after_tie.cursor.is_none());

    drop(store);
    settle_pool_teardown().await;
}

#[tokio::test]
#[serial]
async fn db_feed_store_returns_empty_record_mappings_when_no_posts() {
    let database_url = test_database_url();
    reset_bridge_tables(&database_url);

    let store = DbFeedStore::connect(&database_url).expect("store should connect");
    let latest = store.latest_posts(10, None).await.expect("latest loads");
    assert!(latest.posts.is_empty());
    assert!(latest.cursor.is_none());

    drop(store);
    settle_pool_teardown().await;
}

#[tokio::test]
#[serial]
async fn db_feed_store_appview_source_lists_latest_and_trending_posts() {
    let database_url = test_database_url();
    reset_appview_tables(&database_url);
    seed_appview_posts(&database_url);

    let store = DbFeedStore::connect_with_source(&database_url, FeedSource::AppviewPosts)
        .expect("store should connect");

    let latest = store
        .latest_posts(1, None)
        .await
        .expect("latest posts should load");
    assert_eq!(
        latest.posts,
        vec!["at://did:plc:feedgen/app.bsky.feed.post/newest"]
    );
    assert!(latest.cursor.is_none());

    let trending = store
        .trending_posts(usize::MAX, None)
        .await
        .expect("trending posts should clamp limit and load");
    assert_eq!(
        trending.posts,
        vec![
            "at://did:plc:feedgen/app.bsky.feed.post/newest",
            "at://did:plc:feedgen/app.bsky.feed.post/old",
        ]
    );
    assert!(trending.cursor.is_none());

    drop(store);
    settle_pool_teardown().await;
}

#[tokio::test]
#[serial]
async fn app_boots_from_env_and_serves_health() {
    let database_url = test_database_url();
    reset_bridge_tables(&database_url);
    std::env::set_var("DATABASE_URL", &database_url);
    std::env::remove_var("FEED_DID");
    std::env::remove_var("FEED_PUBLISHER_DID");
    std::env::remove_var("FEED_SERVICE_ENDPOINT");
    std::env::remove_var("FEED_SOURCE");
    std::env::remove_var("VIEWER_ORIGIN");

    let router = app();
    let response = router
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    std::env::remove_var("DATABASE_URL");
    settle_pool_teardown().await;
}
