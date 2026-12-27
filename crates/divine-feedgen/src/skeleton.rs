use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use divine_bridge_db::pool::{build_pool, DbPool};
use divine_bridge_db::{
    list_latest_appview_posts, list_published_feed_posts, list_trending_appview_posts,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub const DEFAULT_FEED_DID: &str = "did:plc:divine.feed";
const MAX_FEED_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedConfig {
    pub feed_did: String,
    pub service_endpoint: Option<String>,
}

impl Default for FeedConfig {
    fn default() -> Self {
        Self::new(DEFAULT_FEED_DID, None)
    }
}

impl FeedConfig {
    pub fn new(feed_did: impl Into<String>, service_endpoint: Option<String>) -> Self {
        let feed_did = feed_did.into();
        let service_endpoint = service_endpoint.or_else(|| {
            feed_did
                .strip_prefix("did:web:")
                .filter(|host| !host.is_empty())
                .map(|host| format!("https://{host}"))
        });
        Self {
            feed_did,
            service_endpoint,
        }
    }

    pub fn from_env() -> Self {
        let feed_did = std::env::var("FEED_DID")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_FEED_DID.to_string());
        let service_endpoint = std::env::var("FEED_SERVICE_ENDPOINT")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        Self::new(feed_did, service_endpoint)
    }

    pub fn latest_uri(&self) -> String {
        format!("at://{}/app.bsky.feed.generator/latest", self.feed_did)
    }

    pub fn trending_uri(&self) -> String {
        format!("at://{}/app.bsky.feed.generator/trending", self.feed_did)
    }

    pub fn did_document(&self) -> Option<Value> {
        let endpoint = self.service_endpoint.as_deref()?;
        Some(json!({
            "@context": ["https://www.w3.org/ns/did/v1"],
            "id": self.feed_did,
            "service": [
                {
                    "id": "#bsky_fg",
                    "type": "BskyFeedGenerator",
                    "serviceEndpoint": endpoint
                }
            ]
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedSource {
    RecordMappings,
    AppviewPosts,
}

impl FeedSource {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("appview_posts") => Self::AppviewPosts,
            _ => Self::RecordMappings,
        }
    }

    pub fn from_env() -> Self {
        let raw = std::env::var("FEED_SOURCE").ok();
        Self::parse(raw.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedCursor {
    pub created_at: DateTime<Utc>,
    pub uri: String,
}

impl FeedCursor {
    pub fn encode(&self) -> String {
        format!("{}::{}", self.created_at.timestamp_micros(), self.uri)
    }

    pub fn parse(raw: &str) -> std::result::Result<Self, FeedError> {
        let (ts_part, uri_part) = raw
            .split_once("::")
            .ok_or_else(|| FeedError::InvalidCursor("expected '<micros>::<at_uri>'".to_string()))?;
        let micros = ts_part
            .parse::<i64>()
            .map_err(|_| FeedError::InvalidCursor("timestamp must be an integer".to_string()))?;
        let created_at = DateTime::from_timestamp_micros(micros)
            .ok_or_else(|| FeedError::InvalidCursor("timestamp out of range".to_string()))?;
        if uri_part.is_empty() {
            return Err(FeedError::InvalidCursor(
                "cursor URI must not be empty".to_string(),
            ));
        }
        Ok(Self {
            created_at,
            uri: uri_part.to_string(),
        })
    }
}

#[derive(Debug)]
pub enum FeedError {
    UnknownFeed(String),
    InvalidCursor(String),
    Store(anyhow::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedPage {
    pub posts: Vec<String>,
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedDescriptor {
    pub uri: String,
    pub display_name: String,
    pub description: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DescribeFeedGeneratorResponse {
    pub did: String,
    pub feeds: Vec<FeedDescriptor>,
}

#[derive(Debug, Serialize)]
pub struct FeedItem {
    pub post: String,
}

#[derive(Debug, Serialize)]
pub struct FeedSkeletonResponse {
    pub feed: Vec<FeedItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[async_trait]
pub trait FeedStore: Send + Sync {
    async fn latest_posts(&self, limit: usize, cursor: Option<&FeedCursor>) -> Result<FeedPage>;
    async fn trending_posts(&self, limit: usize, cursor: Option<&FeedCursor>) -> Result<FeedPage>;
}

pub type DynFeedStore = Arc<dyn FeedStore>;

pub struct DbFeedStore {
    pool: DbPool,
    source: FeedSource,
}

impl DbFeedStore {
    pub fn connect(database_url: &str) -> Result<Self> {
        Self::connect_with_source(database_url, FeedSource::RecordMappings)
    }

    pub fn connect_with_source(database_url: &str, source: FeedSource) -> Result<Self> {
        Ok(Self {
            pool: build_pool(database_url)?,
            source,
        })
    }

    pub fn from_env() -> Self {
        let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL is required");
        Self::connect_with_source(&database_url, FeedSource::from_env())
            .expect("failed to build feedgen database pool")
    }

    async fn query_record_mappings(
        &self,
        limit: usize,
        cursor: Option<&FeedCursor>,
    ) -> Result<FeedPage> {
        let pool = self.pool.clone();
        let cursor_owned = cursor.cloned();
        let fetch_limit = (limit as i64) + 1;
        let mut rows = tokio::task::spawn_blocking(move || {
            let mut conn = pool.get()?;
            let cursor_ref = cursor_owned
                .as_ref()
                .map(|item| (item.created_at, item.uri.as_str()));
            list_published_feed_posts(&mut conn, fetch_limit, cursor_ref)
        })
        .await??;

        let has_more = rows.len() > limit;
        if has_more {
            rows.truncate(limit);
        }
        let next_cursor = if has_more {
            rows.last().map(|(uri, created_at)| {
                FeedCursor {
                    created_at: *created_at,
                    uri: uri.clone(),
                }
                .encode()
            })
        } else {
            None
        };
        let posts = rows.into_iter().map(|(uri, _)| uri).collect();
        Ok(FeedPage {
            posts,
            cursor: next_cursor,
        })
    }

    async fn query_appview_posts(&self, limit: usize, trending: bool) -> Result<FeedPage> {
        let pool = self.pool.clone();
        let posts = tokio::task::spawn_blocking(move || {
            let mut conn = pool.get()?;
            let rows = if trending {
                list_trending_appview_posts(&mut conn, limit as i64)?
            } else {
                list_latest_appview_posts(&mut conn, limit as i64)?
            };
            Ok::<Vec<String>, anyhow::Error>(rows.into_iter().map(|post| post.uri).collect())
        })
        .await??;
        Ok(FeedPage {
            posts,
            cursor: None,
        })
    }
}

#[async_trait]
impl FeedStore for DbFeedStore {
    async fn latest_posts(&self, limit: usize, cursor: Option<&FeedCursor>) -> Result<FeedPage> {
        match self.source {
            FeedSource::RecordMappings => self.query_record_mappings(limit, cursor).await,
            FeedSource::AppviewPosts => self.query_appview_posts(limit, false).await,
        }
    }

    async fn trending_posts(&self, limit: usize, cursor: Option<&FeedCursor>) -> Result<FeedPage> {
        match self.source {
            FeedSource::RecordMappings => self.query_record_mappings(limit, cursor).await,
            FeedSource::AppviewPosts => self.query_appview_posts(limit, true).await,
        }
    }
}

pub fn describe_feed_generator(config: &FeedConfig) -> DescribeFeedGeneratorResponse {
    DescribeFeedGeneratorResponse {
        did: config.feed_did.clone(),
        feeds: vec![
            FeedDescriptor {
                uri: config.latest_uri(),
                display_name: "Divine Latest".to_string(),
                description: "Latest Divine-owned mirrored videos.".to_string(),
            },
            FeedDescriptor {
                uri: config.trending_uri(),
                display_name: "Divine Trending".to_string(),
                description: "Ranked Divine-owned mirrored videos.".to_string(),
            },
        ],
    }
}

pub async fn feed_skeleton(
    store: &dyn FeedStore,
    config: &FeedConfig,
    feed: &str,
    limit: usize,
    cursor: Option<&str>,
) -> std::result::Result<FeedSkeletonResponse, FeedError> {
    let parsed_cursor = match cursor.filter(|value| !value.is_empty()) {
        Some(raw) => Some(FeedCursor::parse(raw)?),
        None => None,
    };
    let clamped_limit = limit.clamp(1, MAX_FEED_LIMIT);

    let page = if feed == config.latest_uri() {
        store
            .latest_posts(clamped_limit, parsed_cursor.as_ref())
            .await
            .map_err(FeedError::Store)?
    } else if feed == config.trending_uri() {
        store
            .trending_posts(clamped_limit, parsed_cursor.as_ref())
            .await
            .map_err(FeedError::Store)?
    } else {
        return Err(FeedError::UnknownFeed(feed.to_string()));
    };

    Ok(FeedSkeletonResponse {
        feed: page
            .posts
            .into_iter()
            .map(|post| FeedItem { post })
            .collect(),
        cursor: page.cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    struct StubFeedStore {
        fail: bool,
    }

    impl StubFeedStore {
        fn stub_post(kind: &str, limit: usize, cursor: Option<&FeedCursor>) -> String {
            let suffix = cursor.map(|c| c.uri.as_str()).unwrap_or("start");
            format!("at://did:plc:test/app.bsky.feed.post/{kind}-{limit}-{suffix}")
        }
    }

    #[async_trait]
    impl FeedStore for StubFeedStore {
        async fn latest_posts(
            &self,
            limit: usize,
            cursor: Option<&FeedCursor>,
        ) -> Result<FeedPage> {
            if self.fail {
                anyhow::bail!("simulated db failure");
            }
            Ok(FeedPage {
                posts: vec![Self::stub_post("latest", limit, cursor)],
                cursor: None,
            })
        }

        async fn trending_posts(
            &self,
            limit: usize,
            cursor: Option<&FeedCursor>,
        ) -> Result<FeedPage> {
            if self.fail {
                anyhow::bail!("simulated db failure");
            }
            Ok(FeedPage {
                posts: vec![Self::stub_post("trending", limit, cursor)],
                cursor: Some("next-cursor".to_string()),
            })
        }
    }

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn feed_config_derives_service_endpoint_for_did_web() {
        let config = FeedConfig::new("did:web:feed.divine.video", None);
        assert_eq!(
            config.service_endpoint.as_deref(),
            Some("https://feed.divine.video")
        );
        let doc = config.did_document().expect("did:web should build doc");
        assert_eq!(doc["id"], "did:web:feed.divine.video");
        assert_eq!(doc["service"][0]["id"], "#bsky_fg");
        assert_eq!(doc["service"][0]["type"], "BskyFeedGenerator");
        assert_eq!(
            doc["service"][0]["serviceEndpoint"],
            "https://feed.divine.video"
        );
    }

    #[test]
    fn feed_config_omits_did_document_for_non_web_did_without_endpoint() {
        let config = FeedConfig::default();
        assert!(config.did_document().is_none());
    }

    #[test]
    fn feed_config_reads_env_and_defaults() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("FEED_DID");
        std::env::remove_var("FEED_SERVICE_ENDPOINT");
        let default_cfg = FeedConfig::from_env();
        assert_eq!(default_cfg.feed_did, DEFAULT_FEED_DID);
        assert!(default_cfg.service_endpoint.is_none());

        std::env::set_var("FEED_DID", " did:web:feed.divine.video ");
        std::env::set_var("FEED_SERVICE_ENDPOINT", " https://feed.divine.video ");
        let env_cfg = FeedConfig::from_env();
        assert_eq!(env_cfg.feed_did, "did:web:feed.divine.video");
        assert_eq!(
            env_cfg.service_endpoint.as_deref(),
            Some("https://feed.divine.video")
        );
        std::env::remove_var("FEED_DID");
        std::env::remove_var("FEED_SERVICE_ENDPOINT");
    }

    #[test]
    fn feed_source_parses_env_values() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(FeedSource::parse(None), FeedSource::RecordMappings);
        assert_eq!(
            FeedSource::parse(Some("record_mappings")),
            FeedSource::RecordMappings
        );
        assert_eq!(
            FeedSource::parse(Some("appview_posts")),
            FeedSource::AppviewPosts
        );
        std::env::set_var("FEED_SOURCE", "appview_posts");
        assert_eq!(FeedSource::from_env(), FeedSource::AppviewPosts);
        std::env::remove_var("FEED_SOURCE");
        assert_eq!(FeedSource::from_env(), FeedSource::RecordMappings);
    }

    #[test]
    fn feed_cursor_round_trips_and_rejects_malformed_inputs() {
        let ts = DateTime::from_timestamp_micros(1_735_200_000_123_456).unwrap();
        let cursor = FeedCursor {
            created_at: ts,
            uri: "at://did:plc:abc/app.bsky.feed.post/123".to_string(),
        };
        let encoded = cursor.encode();
        assert_eq!(FeedCursor::parse(&encoded).unwrap(), cursor);

        assert!(matches!(
            FeedCursor::parse("no-delimiter"),
            Err(FeedError::InvalidCursor(_))
        ));
        assert!(matches!(
            FeedCursor::parse("notanint::at://did:plc:abc/app.bsky.feed.post/1"),
            Err(FeedError::InvalidCursor(_))
        ));
        assert!(matches!(
            FeedCursor::parse(&format!(
                "{}::at://did:plc:abc/app.bsky.feed.post/1",
                i64::MAX
            )),
            Err(FeedError::InvalidCursor(_))
        ));
        assert!(matches!(
            FeedCursor::parse("1735200000123456::"),
            Err(FeedError::InvalidCursor(_))
        ));
    }

    #[tokio::test]
    async fn feed_skeleton_rejects_unknown_feed_uri() {
        let config = FeedConfig::default();
        let error = feed_skeleton(
            &StubFeedStore { fail: false },
            &config,
            "at://did:plc:divine.feed/unknown",
            10,
            None,
        )
        .await
        .expect_err("unknown feed should fail");

        assert!(matches!(error, FeedError::UnknownFeed(_)));
    }

    #[tokio::test]
    async fn feed_skeleton_returns_latest_and_trending_and_propagates_store_error() {
        let config = FeedConfig::default();
        let latest = feed_skeleton(
            &StubFeedStore { fail: false },
            &config,
            &config.latest_uri(),
            3,
            None,
        )
        .await
        .expect("latest feed should resolve");
        assert_eq!(
            latest.feed[0].post,
            "at://did:plc:test/app.bsky.feed.post/latest-3-start"
        );
        assert!(latest.cursor.is_none());

        let cursor = FeedCursor {
            created_at: DateTime::from_timestamp_micros(1_735_200_000_000_000).unwrap(),
            uri: "at://did:plc:abc/app.bsky.feed.post/prev".to_string(),
        }
        .encode();
        let trending = feed_skeleton(
            &StubFeedStore { fail: false },
            &config,
            &config.trending_uri(),
            200,
            Some(&cursor),
        )
        .await
        .expect("trending feed should resolve");
        assert_eq!(
            trending.feed[0].post,
            "at://did:plc:test/app.bsky.feed.post/trending-100-at://did:plc:abc/app.bsky.feed.post/prev"
        );
        assert_eq!(trending.cursor.as_deref(), Some("next-cursor"));

        let store_err = feed_skeleton(
            &StubFeedStore { fail: true },
            &config,
            &config.latest_uri(),
            5,
            None,
        )
        .await
        .expect_err("store error should surface");
        assert!(matches!(store_err, FeedError::Store(_)));

        let trending_err = feed_skeleton(
            &StubFeedStore { fail: true },
            &config,
            &config.trending_uri(),
            5,
            None,
        )
        .await
        .expect_err("trending store error should surface");
        assert!(matches!(trending_err, FeedError::Store(_)));
    }

    #[test]
    fn db_feed_store_from_env_requires_database_url() {
        let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("DATABASE_URL");
        let panicked = std::panic::catch_unwind(DbFeedStore::from_env).is_err();
        assert!(panicked);
    }
}
