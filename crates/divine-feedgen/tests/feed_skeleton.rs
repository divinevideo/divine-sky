use anyhow::Result;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use divine_feedgen::{
    app_with_config, app_with_store, app_with_store_and_viewer_origin, FeedConfig, FeedCursor,
    FeedPage, FeedStore,
};
use serde_json::Value;
use tower::util::ServiceExt;

struct FakeFeedStore {
    latest: Vec<String>,
    trending: Vec<String>,
    cursor: Option<String>,
    fail: bool,
}

impl FakeFeedStore {
    fn new(latest: Vec<String>, trending: Vec<String>) -> Self {
        Self {
            latest,
            trending,
            cursor: None,
            fail: false,
        }
    }
}

#[async_trait]
impl FeedStore for FakeFeedStore {
    async fn latest_posts(&self, _limit: usize, _cursor: Option<&FeedCursor>) -> Result<FeedPage> {
        if self.fail {
            anyhow::bail!("simulated database failure");
        }
        Ok(FeedPage {
            posts: self.latest.clone(),
            cursor: self.cursor.clone(),
        })
    }

    async fn trending_posts(
        &self,
        _limit: usize,
        _cursor: Option<&FeedCursor>,
    ) -> Result<FeedPage> {
        if self.fail {
            anyhow::bail!("simulated database failure");
        }
        Ok(FeedPage {
            posts: self.trending.clone(),
            cursor: self.cursor.clone(),
        })
    }
}

#[tokio::test]
async fn feed_skeleton_describes_latest_and_trending_feeds_with_publisher_did() {
    let app = app_with_config(
        FakeFeedStore::new(vec![], vec![]),
        FeedConfig::with_publisher(
            "did:web:feed.divine.video",
            Some("did:plc:publisher123".to_string()),
            None,
        ),
        None,
    );

    let response = app
        .oneshot(
            Request::builder()
                .uri("/xrpc/app.bsky.feed.describeFeedGenerator")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["did"], "did:web:feed.divine.video");
    assert_eq!(
        json["feeds"][0]["uri"],
        "at://did:plc:publisher123/app.bsky.feed.generator/latest"
    );
    assert_eq!(
        json["feeds"][1]["uri"],
        "at://did:plc:publisher123/app.bsky.feed.generator/trending"
    );
}

#[tokio::test]
async fn feedgen_health_endpoints_return_ok() {
    let app = app_with_store(FakeFeedStore::new(vec![], vec![]));

    for path in ["/health", "/health/ready"] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK, "path {path}");
    }
}

#[tokio::test]
async fn feedgen_root_page_surfaces_lab_docs_and_escapes_configured_did() {
    let default_app = app_with_store(FakeFeedStore::new(vec![], vec![]));
    let response = default_app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("Divine Blacksky Feed Generator"));
    assert!(body.contains("Viewer Lab"));
    assert!(body.contains("at://did:plc:divine.feed/app.bsky.feed.generator/latest"));

    let prod_app = app_with_config(
        FakeFeedStore::new(vec![], vec![]),
        FeedConfig::with_publisher(
            "did:web:feed.divine.video",
            Some("did:plc:pub\"<script>".to_string()),
            None,
        ),
        None,
    );
    let response = prod_app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(body.contains("at://did:plc:pub&quot;&lt;script&gt;/app.bsky.feed.generator/latest"));
}

#[tokio::test]
async fn feedgen_serves_did_json_for_did_web_and_404_for_placeholder() {
    let placeholder_app = app_with_store(FakeFeedStore::new(vec![], vec![]));
    let response = placeholder_app
        .oneshot(
            Request::builder()
                .uri("/.well-known/did.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let prod_app = app_with_config(
        FakeFeedStore::new(vec![], vec![]),
        FeedConfig::new("did:web:feed.divine.video", None),
        None,
    );
    let response = prod_app
        .oneshot(
            Request::builder()
                .uri("/.well-known/did.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["id"], "did:web:feed.divine.video");
    assert_eq!(json["service"][0]["id"], "#bsky_fg");
    assert_eq!(json["service"][0]["type"], "BskyFeedGenerator");
    assert_eq!(
        json["service"][0]["serviceEndpoint"],
        "https://feed.divine.video"
    );
}

#[tokio::test]
async fn feed_skeleton_latest_reads_indexed_posts_and_cursor() {
    let app = app_with_store(FakeFeedStore {
        latest: vec![
            "at://did:plc:ebt5msdpfavoklkap6gl54bm/app.bsky.feed.post/MA6mjTWZKEB".to_string(),
            "at://did:plc:ebt5msdpfavoklkap6gl54bm/app.bsky.feed.post/hFxlUuKIIqU".to_string(),
        ],
        trending: vec![],
        cursor: Some("1735200000000000::at://did:plc:x/app.bsky.feed.post/hFxlUuKIIqU".to_string()),
        fail: false,
    });

    let response = app
        .oneshot(
            Request::builder()
                .uri("/xrpc/app.bsky.feed.getFeedSkeleton?feed=at://did:plc:divine.feed/app.bsky.feed.generator/latest&limit=0&cursor=")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    let first_post = json["feed"][0]["post"].as_str().unwrap();
    assert_eq!(
        first_post,
        "at://did:plc:ebt5msdpfavoklkap6gl54bm/app.bsky.feed.post/MA6mjTWZKEB"
    );
    assert_eq!(
        json["cursor"].as_str(),
        Some("1735200000000000::at://did:plc:x/app.bsky.feed.post/hFxlUuKIIqU")
    );
}

#[tokio::test]
async fn feed_skeleton_trending_reads_indexed_posts() {
    let app = app_with_store(FakeFeedStore::new(
        vec![],
        vec![
            "at://did:plc:ebt5msdpfavoklkap6gl54bm/app.bsky.feed.post/hFxlUuKIIqU".to_string(),
            "at://did:plc:ebt5msdpfavoklkap6gl54bm/app.bsky.feed.post/MA6mjTWZKEB".to_string(),
        ],
    ));

    let response = app
        .oneshot(
            Request::builder()
                .uri("/xrpc/app.bsky.feed.getFeedSkeleton?feed=at://did:plc:divine.feed/app.bsky.feed.generator/trending")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    let feed = json["feed"].as_array().unwrap();
    assert!(feed.len() >= 2);
    assert_eq!(
        feed[0]["post"].as_str().unwrap(),
        "at://did:plc:ebt5msdpfavoklkap6gl54bm/app.bsky.feed.post/hFxlUuKIIqU"
    );
}

#[tokio::test]
async fn feed_skeleton_maps_query_unknown_feed_invalid_cursor_and_store_errors() {
    let app = app_with_store(FakeFeedStore::new(vec![], vec![]));

    let missing_feed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/xrpc/app.bsky.feed.getFeedSkeleton")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_feed.status(), StatusCode::BAD_REQUEST);
    let body = axum::body::to_bytes(missing_feed.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "InvalidRequest");

    let unknown = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/xrpc/app.bsky.feed.getFeedSkeleton?feed=at://did:plc:divine.feed/unknown")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    let body = axum::body::to_bytes(unknown.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "UnknownFeed");

    let bad_cursor = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/xrpc/app.bsky.feed.getFeedSkeleton?feed=at://did:plc:divine.feed/app.bsky.feed.generator/latest&cursor=-500000000000000000::at://did:plc:x/app.bsky.feed.post/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_cursor.status(), StatusCode::BAD_REQUEST);
    let body = axum::body::to_bytes(bad_cursor.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "InvalidRequest");

    let nul_cursor = app
        .oneshot(
            Request::builder()
                .uri("/xrpc/app.bsky.feed.getFeedSkeleton?feed=at://did:plc:divine.feed/app.bsky.feed.generator/latest&cursor=1735200000000000::at://foo%00bar")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(nul_cursor.status(), StatusCode::BAD_REQUEST);
    let body = axum::body::to_bytes(nul_cursor.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "InvalidRequest");

    let failing_app = app_with_store(FakeFeedStore {
        latest: vec![],
        trending: vec![],
        cursor: None,
        fail: true,
    });
    let internal = failing_app
        .oneshot(
            Request::builder()
                .uri("/xrpc/app.bsky.feed.getFeedSkeleton?feed=at://did:plc:divine.feed/app.bsky.feed.generator/latest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(internal.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = axum::body::to_bytes(internal.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "InternalServerError");
}

#[tokio::test]
async fn feedgen_allows_configured_viewer_origin_and_ignores_blank_or_invalid_origin() {
    let app = app_with_store_and_viewer_origin(
        FakeFeedStore::new(
            vec![
                "at://did:plc:ebt5msdpfavoklkap6gl54bm/app.bsky.feed.post/MA6mjTWZKEB".to_string(),
            ],
            vec![],
        ),
        Some("http://127.0.0.1:4173".to_string()),
    );

    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/xrpc/app.bsky.feed.getFeedSkeleton?feed=at://did:plc:divine.feed/app.bsky.feed.generator/latest")
                .header(header::ORIGIN, "http://127.0.0.1:4173")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&header::HeaderValue::from_static("http://127.0.0.1:4173"))
    );

    for fallback_origin in ["   ", "*", "http://bad\r\norigin"] {
        let fallback_app = app_with_store_and_viewer_origin(
            FakeFeedStore::new(vec![], vec![]),
            Some(fallback_origin.to_string()),
        );
        let response = fallback_app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/health")
                    .header(header::ORIGIN, "https://example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&header::HeaderValue::from_static("*"))
        );
    }
}
