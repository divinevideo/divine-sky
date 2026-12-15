use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use diesel::connection::SimpleConnection;
use diesel::Connection;
use diesel::PgConnection;
use divine_atbridge::config::BridgeConfig;
use divine_atbridge::health::app_with_config;
use divine_bridge_db::{get_account_link_lifecycle, upsert_pending_account_link};
use serde_json::{json, Value};
use tower::util::ServiceExt;

const AUTH_HEADER: &str = "Bearer test-provisioning-token";

fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://divine:divine_dev@[::1]:5432/divine_bridge".to_string())
}

fn execute_batch(conn: &mut PgConnection, sql: &str) {
    conn.batch_execute(sql).unwrap();
}

fn reset_database(database_url: &str) {
    let mut conn =
        PgConnection::establish(database_url).expect("test database should be reachable");
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/001_bridge_tables/down.sql"),
    );
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/001_bridge_tables/up.sql"),
    );
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/004_publish_job_scheduler/up.sql"),
    );
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/008_publish_job_reserved_rkey/up.sql"),
    );
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/009_publish_job_ineligible_state/up.sql"),
    );
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/005_crosspost_default_true/up.sql"),
    );
    // Session columns (pds_access_jwt/refresh_jwt) — the rsky-native provisioner
    // always stores a session, so this migration is required for /provision.
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/006_account_pds_session/up.sql"),
    );
}

#[tokio::test]
async fn configured_internal_api_provisions_pending_link() {
    let database_url = test_database_url();
    reset_database(&database_url);

    let mut conn =
        PgConnection::establish(&database_url).expect("test database should be reachable");
    upsert_pending_account_link(
        &mut conn,
        "npub1alice",
        "alice.divine.video",
        "pending-signing:npub1alice",
        "pending-rotation:npub1alice",
        true,
    )
    .expect("pending row should seed");

    // rsky-native: the bridge no longer talks to the PLC directory at all; rsky
    // mints the DID inside createAccount. The PLC server is kept only to provide a
    // valid URL in config (it must receive ZERO calls).
    let plc_server = mockito::Server::new_async().await;
    let mut pds_server = mockito::Server::new_async().await;

    let invite_mock = pds_server
        .mock("POST", "/xrpc/com.atproto.server.createInviteCode")
        .match_header("authorization", "Basic YWRtaW46YWRtaW4tdG9rZW4=")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({ "code": "divine-invite-1" }).to_string())
        .create_async()
        .await;

    let pds_mock = pds_server
        .mock("POST", "/xrpc/com.atproto.server.createAccount")
        .match_header("authorization", "Basic YWRtaW46YWRtaW4tdG9rZW4=")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "did": "did:plc:alice123",
                "handle": "alice.divine.video",
                "accessJwt": "access-jwt",
                "refreshJwt": "refresh-jwt"
            })
            .to_string(),
        )
        .create_async()
        .await;

    let app = app_with_config(BridgeConfig {
        relay_url: "wss://relay.example.com".into(),
        relay_rest_url: "https://relay.example.com/api".into(),
        relay_poll_interval_secs: 15,
        relay_rest_timeout_secs: 20,
        relay_rest_limit: 100,
        pds_url: pds_server.url(),
        pds_auth_token: "admin-token".into(),
        blossom_url: "https://blossom.example.com".into(),
        database_url: database_url.clone(),
        s3_endpoint: "https://s3.example.com".into(),
        s3_bucket: "bucket".into(),
        relay_source_name: "nostr-relay".into(),
        health_bind_addr: "127.0.0.1:0".into(),
        plc_directory_url: plc_server.url(),
        handle_domain: "divine.video".into(),
        plc_recovery_rotation_did_keys: Vec::new(),
        account_email_domain: "divine.video".into(),
        provisioning_bearer_token: "test-provisioning-token".into(),
        video_service_url: "https://video.bsky.app".into(),
        video_service_enabled: false,
        video_service_poll_timeout_secs: 120,
        video_service_poll_interval_ms: 5000,
        watchdog_enabled: false,
        watchdog_interval_secs: 30,
    })
    .expect("configured app should build");

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/provision")
                .header("authorization", AUTH_HEADER)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "nostr_pubkey": "npub1alice",
                        "handle": "alice.divine.video"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    let status = response.status();
    let payload: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
            .expect("provision route should return json");

    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["did"], "did:plc:alice123");
    assert_eq!(payload["handle"], "alice.divine.video");
    assert!(payload["signing_key_id"].as_str().unwrap_or_default().len() > 8);

    invite_mock.assert_async().await;
    pds_mock.assert_async().await;

    let stored = get_account_link_lifecycle(&mut conn, "npub1alice")
        .expect("row should load")
        .expect("row should exist");
    assert_eq!(stored.did.as_deref(), Some("did:plc:alice123"));
    assert_eq!(stored.provisioning_state, "ready");
}

#[test]
fn configured_internal_api_requires_provisioning_token() {
    let result = app_with_config(BridgeConfig {
        relay_url: "wss://relay.example.com".into(),
        relay_rest_url: "https://relay.example.com/api".into(),
        relay_poll_interval_secs: 15,
        relay_rest_timeout_secs: 20,
        relay_rest_limit: 100,
        pds_url: "https://pds.example.com".into(),
        pds_auth_token: "admin-token".into(),
        blossom_url: "https://blossom.example.com".into(),
        database_url: "postgres://divine:divine_dev@[::1]:5432/divine_bridge".into(),
        s3_endpoint: "https://s3.example.com".into(),
        s3_bucket: "bucket".into(),
        relay_source_name: "nostr-relay".into(),
        health_bind_addr: "127.0.0.1:0".into(),
        plc_directory_url: "https://plc.directory".into(),
        handle_domain: "divine.video".into(),
        plc_recovery_rotation_did_keys: Vec::new(),
        account_email_domain: "divine.video".into(),
        provisioning_bearer_token: String::new(),
        video_service_url: "https://video.bsky.app".into(),
        video_service_enabled: false,
        video_service_poll_timeout_secs: 120,
        video_service_poll_interval_ms: 5000,
        watchdog_enabled: false,
        watchdog_interval_secs: 30,
    });

    assert!(
        result.is_err(),
        "configured app should fail closed without a provisioning token"
    );
}
