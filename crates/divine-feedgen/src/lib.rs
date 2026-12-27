mod skeleton;
pub use skeleton::{
    DbFeedStore, FeedConfig, FeedCursor, FeedError, FeedPage, FeedSource, FeedStore,
};

use std::sync::Arc;

use axum::extract::rejection::QueryRejection;
use axum::extract::Query;
use axum::http::HeaderValue;
use axum::response::Html;
use axum::routing::get;
use axum::{http::StatusCode, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower_http::cors::CorsLayer;

#[derive(Deserialize)]
struct FeedQuery {
    feed: String,
    limit: Option<usize>,
    cursor: Option<String>,
}

#[derive(Serialize)]
struct XrpcErrorBody {
    error: &'static str,
    message: String,
}

#[derive(Clone)]
struct AppState {
    store: skeleton::DynFeedStore,
    config: Arc<FeedConfig>,
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

async fn describe_feed_generator(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Json<skeleton::DescribeFeedGeneratorResponse> {
    Json(skeleton::describe_feed_generator(&state.config))
}

async fn did_document(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Result<Json<Value>, StatusCode> {
    state
        .config
        .did_document()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn get_feed_skeleton(
    axum::extract::State(state): axum::extract::State<AppState>,
    query: Result<Query<FeedQuery>, QueryRejection>,
) -> Result<Json<skeleton::FeedSkeletonResponse>, (StatusCode, Json<XrpcErrorBody>)> {
    let Query(query) = query.map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            Json(XrpcErrorBody {
                error: "InvalidRequest",
                message: err.body_text(),
            }),
        )
    })?;
    let limit = query.limit.unwrap_or(25);
    match skeleton::feed_skeleton(
        state.store.as_ref(),
        &state.config,
        &query.feed,
        limit,
        query.cursor.as_deref(),
    )
    .await
    {
        Ok(response) => Ok(Json(response)),
        Err(FeedError::UnknownFeed(feed)) => Err((
            StatusCode::BAD_REQUEST,
            Json(XrpcErrorBody {
                error: "UnknownFeed",
                message: format!("unknown feed URI: {feed}"),
            }),
        )),
        Err(FeedError::InvalidCursor(reason)) => Err((
            StatusCode::BAD_REQUEST,
            Json(XrpcErrorBody {
                error: "InvalidRequest",
                message: format!("invalid cursor: {reason}"),
            }),
        )),
        Err(FeedError::Store(err)) => {
            tracing::error!(error = %err, feed = %query.feed, "failed to load feed skeleton");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(XrpcErrorBody {
                    error: "InternalServerError",
                    message: "failed to load feed skeleton".to_string(),
                }),
            ))
        }
    }
}

const ROOT_HTML: &str = include_str!("root_page.html");

async fn root_info(axum::extract::State(state): axum::extract::State<AppState>) -> Html<String> {
    let escaped_did = html_escape(&state.config.publisher_did);
    Html(ROOT_HTML.replace(skeleton::DEFAULT_FEED_DID, &escaped_did))
}

async fn health() -> StatusCode {
    StatusCode::OK
}

async fn health_ready() -> StatusCode {
    StatusCode::OK
}

pub fn app() -> Router {
    app_with_config(
        skeleton::DbFeedStore::from_env(),
        FeedConfig::from_env(),
        std::env::var("VIEWER_ORIGIN").ok(),
    )
}

pub fn app_with_store<S>(store: S) -> Router
where
    S: skeleton::FeedStore + 'static,
{
    app_with_store_and_viewer_origin(store, None)
}

pub fn app_with_store_and_viewer_origin<S>(store: S, viewer_origin: Option<String>) -> Router
where
    S: skeleton::FeedStore + 'static,
{
    app_with_config(store, FeedConfig::default(), viewer_origin)
}

pub fn app_with_config<S>(store: S, config: FeedConfig, viewer_origin: Option<String>) -> Router
where
    S: skeleton::FeedStore + 'static,
{
    let cors = match viewer_origin
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty() && *raw != "*")
    {
        Some(raw) => match raw.parse::<HeaderValue>() {
            Ok(origin) => CorsLayer::very_permissive().allow_origin([origin]),
            Err(err) => {
                tracing::warn!(origin = %raw, error = %err, "ignoring invalid VIEWER_ORIGIN");
                CorsLayer::permissive()
            }
        },
        None => CorsLayer::permissive(),
    };

    Router::new()
        .route("/", get(root_info))
        .route("/health", get(health))
        .route("/health/ready", get(health_ready))
        .route("/.well-known/did.json", get(did_document))
        .route(
            "/xrpc/app.bsky.feed.describeFeedGenerator",
            get(describe_feed_generator),
        )
        .route(
            "/xrpc/app.bsky.feed.getFeedSkeleton",
            get(get_feed_skeleton),
        )
        .with_state(AppState {
            store: Arc::new(store),
            config: Arc::new(config),
        })
        .layer(cors)
}
