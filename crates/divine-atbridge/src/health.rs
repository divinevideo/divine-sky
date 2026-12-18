use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use diesel::prelude::*;
use diesel::r2d2::{ConnectionManager, Pool};
use diesel::sql_query;
use diesel::sql_types::Int8;
use diesel::PgConnection;
use divine_bridge_db::DbPool;
use serde::{Deserialize, Serialize};

use crate::config::BridgeConfig;
use crate::pds_accounts::PdsAccountsClient;
use crate::plc_directory::PlcDirectoryClient;
use crate::provision_runtime::{DbAccountLinkStore, GeneratedKeyStore};
use crate::provisioner::{
    AccountLinkStore, AccountProvisioner, KeyStore, PdsAccountCreator, PlcClient, ProvisionResult,
};

const DEGRADED_FAILURE_THRESHOLD: u32 = 3;

/// Independent runtime loops tracked for health and retry backoff.
///
/// Tracking failure streaks per component prevents two opposite failure modes:
/// 1. A single transient blip hitting multiple loops once each cannot sum
///    across components to prematurely flip readiness to `503`.
/// 2. One healthy loop (such as REST ingest) cannot clear another loop's
///    sustained failure streak and mask a stalled worker or cause 200/503
///    readiness flapping.
///
/// Upstream REST ingest polling (`RestIngest`) is tracked separately from
/// Kubernetes pod readiness: when Funnelcake has a brief latency spike, taking
/// the single bridge pod out of Service endpoints breaks internal `/provision`
/// traffic without helping ingest recover, while local DB/worker loops still
/// gate `/health/ready`.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum RuntimeComponent {
    General,
    RestIngest,
    LiveWorker,
    BackfillWorker,
    BackfillPlanner,
}

impl RuntimeComponent {
    /// Whether sustained failures in this component should flip `/health/ready`
    /// to `503 Service Unavailable`.
    pub fn affects_readiness(self) -> bool {
        !matches!(self, Self::RestIngest)
    }
}

#[derive(Default)]
struct ComponentHealth {
    consecutive_failures: u32,
    success_count: u64,
    degraded: bool,
}

#[derive(Clone, Default)]
pub struct RuntimeHealthState {
    inner: Arc<Mutex<RuntimeHealthInner>>,
}

#[derive(Default)]
struct RuntimeHealthInner {
    components: HashMap<RuntimeComponent, ComponentHealth>,
    last_error: Option<String>,
    watchdog: WatchdogMetrics,
    watchdog_consecutive_failures: u32,
}

/// Point-in-time watchdog gauges surfaced on `/metrics`.
///
/// `expired_leases` counts publish jobs stuck `in_progress` past their lease
/// (a worker likely crashed mid-publish); `failed_backfills` counts account
/// links whose history backfill terminated in the `failed` state. Both should
/// normally read zero, so a non-zero value is an alerting signal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WatchdogMetrics {
    pub expired_leases: i64,
    pub failed_backfills: i64,
}

/// JSON payload returned by `/metrics`.
///
/// Preserves the top-level `expired_leases` and `failed_backfills` watchdog
/// gauges while adding runtime readiness and upstream REST ingest state so
/// operators can alert on ingest degradation without taking `/health/ready`
/// offline during transient Funnelcake latency spikes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct MetricsSnapshot {
    pub expired_leases: i64,
    pub failed_backfills: i64,
    pub ready: bool,
    pub rest_ingest_degraded: bool,
    pub rest_ingest_consecutive_failures: u32,
}

impl RuntimeHealthState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_relay_failure(&self, error: impl Into<String>) {
        self.record_component_failure(RuntimeComponent::General, error);
    }

    pub fn record_runtime_failure(&self, error: impl Into<String>) {
        self.record_component_failure(RuntimeComponent::General, error);
    }

    pub fn record_component_failure(&self, component: RuntimeComponent, error: impl Into<String>) {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.components.entry(component).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= DEGRADED_FAILURE_THRESHOLD {
            entry.degraded = true;
        }
        inner.last_error = Some(error.into());
    }

    pub fn record_processing_failure(&self, error: impl Into<String>) {
        let mut inner = self.inner.lock().unwrap();
        inner.last_error = Some(error.into());
    }

    pub fn record_success(&self) {
        self.record_component_success(RuntimeComponent::General);
    }

    pub fn record_component_success(&self, component: RuntimeComponent) {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner.components.entry(component).or_default();
        entry.consecutive_failures = 0;
        entry.success_count = entry.success_count.saturating_add(1);
        entry.degraded = false;
        if inner.components.values().all(|state| !state.degraded) {
            inner.last_error = None;
        }
    }

    pub fn is_ready(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .components
            .iter()
            .all(|(component, state)| !component.affects_readiness() || !state.degraded)
    }

    pub fn is_component_degraded(&self, component: RuntimeComponent) -> bool {
        self.inner
            .lock()
            .unwrap()
            .components
            .get(&component)
            .map(|state| state.degraded)
            .unwrap_or(false)
    }

    /// Replace the latest watchdog gauge readings and clear its failure streak.
    pub fn record_watchdog(&self, metrics: WatchdogMetrics) {
        let mut inner = self.inner.lock().unwrap();
        inner.watchdog = metrics;
        inner.watchdog_consecutive_failures = 0;
    }

    /// Record a watchdog poll failure without affecting pod readiness.
    pub fn record_watchdog_failure(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.watchdog_consecutive_failures = inner.watchdog_consecutive_failures.saturating_add(1);
    }

    /// Consecutive failed watchdog poll attempts since the last success.
    pub fn watchdog_consecutive_failures(&self) -> u32 {
        self.inner.lock().unwrap().watchdog_consecutive_failures
    }

    /// Read the most recent watchdog gauge readings.
    pub fn watchdog_metrics(&self) -> WatchdogMetrics {
        self.inner.lock().unwrap().watchdog
    }

    /// Build a point-in-time metrics snapshot combining watchdog gauges and
    /// in-memory runtime component health.
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        let inner = self.inner.lock().unwrap();
        let ready = inner
            .components
            .iter()
            .all(|(component, state)| !component.affects_readiness() || !state.degraded);
        let rest_ingest = inner.components.get(&RuntimeComponent::RestIngest);
        MetricsSnapshot {
            expired_leases: inner.watchdog.expired_leases,
            failed_backfills: inner.watchdog.failed_backfills,
            ready,
            rest_ingest_degraded: rest_ingest.map(|s| s.degraded).unwrap_or(false),
            rest_ingest_consecutive_failures: rest_ingest
                .map(|s| s.consecutive_failures)
                .unwrap_or(0),
        }
    }

    pub fn next_retry_delay(&self) -> Duration {
        self.next_component_retry_delay(RuntimeComponent::General)
    }

    pub fn next_component_retry_delay(&self, component: RuntimeComponent) -> Duration {
        let failures = self.component_consecutive_failures(component);
        let exponent = failures.min(5);
        Duration::from_secs(2u64.saturating_pow(exponent.max(1)))
    }

    pub fn component_consecutive_failures(&self, component: RuntimeComponent) -> u32 {
        self.inner
            .lock()
            .unwrap()
            .components
            .get(&component)
            .map(|state| state.consecutive_failures)
            .unwrap_or(0)
    }

    pub fn component_success_count(&self, component: RuntimeComponent) -> u64 {
        self.inner
            .lock()
            .unwrap()
            .components
            .get(&component)
            .map(|state| state.success_count)
            .unwrap_or(0)
    }
}

#[derive(QueryableByName)]
struct CountRow {
    #[diesel(sql_type = Int8)]
    count: i64,
}

/// Query the two watchdog gauges in a single round trip per metric.
///
/// The lease predicate (state = 'in_progress' AND lease_expires_at IS NOT NULL
/// AND lease_expires_at < NOW()) carries the same NULL guard as `claim_next_job`
/// in `divine-bridge-db`, so the count reflects jobs whose lease has lapsed and
/// a worker would reclaim.
fn count_watchdog_metrics(conn: &mut PgConnection) -> Result<WatchdogMetrics> {
    let expired_leases = sql_query(
        "SELECT COUNT(*) AS count FROM publish_jobs \
         WHERE state = 'in_progress' \
           AND lease_expires_at IS NOT NULL \
           AND lease_expires_at < NOW()",
    )
    .get_result::<CountRow>(conn)
    .context("failed to count expired publish-job leases")?
    .count;

    let failed_backfills = sql_query(
        "SELECT COUNT(*) AS count FROM account_links \
         WHERE publish_backfill_state = 'failed'",
    )
    .get_result::<CountRow>(conn)
    .context("failed to count failed backfills")?
    .count;

    Ok(WatchdogMetrics {
        expired_leases,
        failed_backfills,
    })
}

/// Build a single-connection pool for the sequential watchdog loop.
///
/// Uses `max_size(1)`, `min_idle(Some(0))`, and `build_unchecked` so pool
/// construction never blocks async startup, avoids eager idle-connection fill,
/// and reuses one persistent connection (transparently reconnecting after
/// Postgres restarts) without doubling the service's main `DB_POOL_MAX_SIZE`
/// footprint.
fn build_watchdog_pool(database_url: &str) -> DbPool {
    let manager = ConnectionManager::<PgConnection>::new(database_url);
    Pool::builder()
        .max_size(1)
        .min_idle(Some(0))
        .connection_timeout(Duration::from_secs(5))
        .build_unchecked(manager)
}

/// Run a single watchdog poll using an existing connection pool: count stuck
/// leases and failed backfills, store them on the shared health state, and emit
/// a structured log line.
pub async fn run_watchdog_once_with_pool(pool: DbPool, runtime: RuntimeHealthState) -> Result<()> {
    let metrics = tokio::task::spawn_blocking(move || -> Result<WatchdogMetrics> {
        let mut conn = pool
            .get()
            .context("failed to acquire pooled watchdog database connection")?;
        count_watchdog_metrics(&mut conn)
    })
    .await
    .context("watchdog blocking task panicked")??;

    runtime.record_watchdog(metrics);

    if metrics.expired_leases > 0 || metrics.failed_backfills > 0 {
        tracing::warn!(
            expired_leases = metrics.expired_leases,
            failed_backfills = metrics.failed_backfills,
            "AT bridge watchdog detected stuck publish leases or failed backfills"
        );
    } else {
        tracing::debug!(
            expired_leases = metrics.expired_leases,
            failed_backfills = metrics.failed_backfills,
            "AT bridge watchdog metrics nominal"
        );
    }

    Ok(())
}

/// Run a single watchdog poll using a temporary single-connection pool for
/// `database_url`.
///
/// Kept for callers/tests that pass a database URL directly; long-lived loops
/// should reuse a `DbPool` via [`run_watchdog_once_with_pool`].
pub async fn run_watchdog_once(database_url: String, runtime: RuntimeHealthState) -> Result<()> {
    let pool = build_watchdog_pool(&database_url);
    run_watchdog_once_with_pool(pool, runtime).await
}

/// Run the watchdog poll loop until `shutdown` resolves.
///
/// An in-flight tick finishes before `select!` observes `shutdown`.
#[doc(hidden)]
pub async fn run_watchdog_loop_until<F>(
    database_url: String,
    runtime: RuntimeHealthState,
    interval: Duration,
    shutdown: F,
) where
    F: std::future::Future<Output = ()>,
{
    let mut ticker = tokio::time::interval(interval.max(Duration::from_millis(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let pool = build_watchdog_pool(&database_url);
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            _ = ticker.tick() => {
                if let Err(error) = run_watchdog_once_with_pool(pool.clone(), runtime.clone()).await {
                    runtime.record_watchdog_failure();
                    let error_detail = format!("{error:#}");
                    tracing::warn!(error = %error_detail, "AT bridge watchdog poll failed");
                }
            }
        }
    }
}

/// Spawn a detached task that polls the watchdog metrics on a fixed interval.
///
/// Reuses a single-connection `DbPool` across ticks (with `min_idle(Some(0))`)
/// and uses `MissedTickBehavior::Delay` so slow polls never burst-retry.
pub fn spawn_watchdog(
    database_url: String,
    runtime: RuntimeHealthState,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run_watchdog_loop_until(
        database_url,
        runtime,
        interval,
        std::future::pending(),
    ))
}

#[async_trait]
trait ProvisioningService: Send + Sync {
    async fn provision_account(&self, nostr_pubkey: &str, handle: &str) -> Result<ProvisionResult>;
}

#[async_trait]
impl<K, P, A, L> ProvisioningService for AccountProvisioner<K, P, A, L>
where
    K: KeyStore,
    P: PlcClient,
    A: PdsAccountCreator,
    L: AccountLinkStore,
{
    async fn provision_account(&self, nostr_pubkey: &str, handle: &str) -> Result<ProvisionResult> {
        AccountProvisioner::provision_account(self, nostr_pubkey, handle).await
    }
}

#[derive(Clone, Default)]
struct InternalApiState {
    runtime: RuntimeHealthState,
    expected_bearer: Option<String>,
    provisioner: Option<Arc<dyn ProvisioningService>>,
}

#[derive(Debug, Deserialize)]
struct ProvisionRequest {
    nostr_pubkey: String,
    handle: String,
}

#[derive(Debug, Serialize)]
struct ProvisionResponse {
    did: String,
    handle: String,
    signing_key_id: String,
}

impl From<ProvisionResult> for ProvisionResponse {
    fn from(value: ProvisionResult) -> Self {
        Self {
            did: value.did,
            handle: value.handle,
            signing_key_id: value.signing_key_id,
        }
    }
}

struct ApiError(anyhow::Error);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        // `{:#}` includes the full anyhow cause chain (e.g. the PLC directory
        // status + body), not just the top-level context — provisioning failures
        // are otherwise undebuggable. `status_for_error` keys off the top message,
        // which is the first line of the chained string.
        let message = format!("{:#}", self.0);
        let top = self.0.to_string();
        tracing::error!(error = %message, "AT bridge internal API request failed");
        (status_for_error(&top), message).into_response()
    }
}

fn status_for_error(message: &str) -> StatusCode {
    if message.contains("handle already taken")
        || message.contains("different handle")
        || message.contains("account link is disabled")
    {
        return StatusCode::CONFLICT;
    }

    if message.contains("handle must end with") || message.contains("handle must include") {
        return StatusCode::BAD_REQUEST;
    }

    StatusCode::INTERNAL_SERVER_ERROR
}

async fn health() -> StatusCode {
    StatusCode::OK
}

async fn health_ready(State(state): State<InternalApiState>) -> StatusCode {
    if state.runtime.is_ready() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

/// Expose the latest watchdog gauges and runtime health summary. Reads cached
/// values populated in memory — never runs a database query inside the request
/// handler.
async fn metrics(State(state): State<InternalApiState>) -> Json<MetricsSnapshot> {
    Json(state.runtime.metrics_snapshot())
}

async fn provision(
    State(state): State<InternalApiState>,
    Json(payload): Json<ProvisionRequest>,
) -> Result<Json<ProvisionResponse>, ApiError> {
    let provisioner = state
        .provisioner
        .as_ref()
        .context("AT bridge provisioning API is not configured")
        .map_err(ApiError)?;
    let result = provisioner
        .provision_account(&payload.nostr_pubkey, &payload.handle)
        .await
        .map_err(ApiError)?;
    Ok(Json(result.into()))
}

async fn require_internal_auth(
    State(state): State<InternalApiState>,
    request: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    if state.provisioner.is_none() {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let expected = state
        .expected_bearer
        .as_deref()
        .map(|token| format!("Bearer {token}"));
    if expected.is_none() {
        return Ok(next.run(request).await);
    }
    let actual = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    if expected.as_deref() != Some(actual) {
        return Err(StatusCode::UNAUTHORIZED);
    }

    Ok(next.run(request).await)
}

fn app_with_state(state: InternalApiState) -> Router {
    let protected = Router::new()
        .route("/provision", post(provision))
        .with_state(state.clone())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_internal_auth,
        ));

    Router::new()
        .route("/health", get(health))
        .route("/health/ready", get(health_ready))
        .route("/metrics", get(metrics))
        .merge(protected)
        .with_state(state)
}

pub fn app() -> Router {
    app_with_runtime_state(RuntimeHealthState::default())
}

pub fn app_with_runtime_state(runtime: RuntimeHealthState) -> Router {
    app_with_state(InternalApiState {
        runtime,
        expected_bearer: None,
        provisioner: None,
    })
}

pub fn app_with_config(config: BridgeConfig) -> Result<Router> {
    anyhow::ensure!(
        !config.provisioning_bearer_token.trim().is_empty(),
        "ATPROTO_PROVISIONING_TOKEN must not be empty"
    );
    let provisioning_pds_url = config.provisioning_pds_url();

    let provisioner = AccountProvisioner {
        key_store: GeneratedKeyStore,
        plc_client: PlcDirectoryClient::new(config.plc_directory_url.clone()),
        pds_creator: PdsAccountsClient::new(
            provisioning_pds_url.clone(),
            config.pds_auth_token.clone(),
            config.account_email_domain.clone(),
        ),
        link_store: DbAccountLinkStore::new(config.database_url.clone()),
        pds_endpoint: provisioning_pds_url,
        handle_domain: config.handle_domain.clone(),
        recovery_rotation_did_keys: config.plc_recovery_rotation_did_keys.clone(),
    };

    Ok(app_with_state(InternalApiState {
        runtime: RuntimeHealthState::default(),
        expected_bearer: Some(config.provisioning_bearer_token),
        provisioner: Some(Arc::new(provisioner)),
    }))
}

pub async fn spawn(
    config: BridgeConfig,
    runtime: RuntimeHealthState,
) -> Result<tokio::task::JoinHandle<()>> {
    let provisioning_pds_url = config.provisioning_pds_url();
    let addr: SocketAddr = config
        .health_bind_addr
        .parse()
        .context("HEALTH_BIND_ADDR must be a valid socket address")?;

    if config.watchdog_enabled {
        spawn_watchdog(
            config.database_url.clone(),
            runtime.clone(),
            Duration::from_secs(config.watchdog_interval_secs),
        );
    }

    let app = app_with_state(InternalApiState {
        runtime,
        expected_bearer: Some(config.provisioning_bearer_token.clone()),
        provisioner: Some(Arc::new(AccountProvisioner {
            key_store: GeneratedKeyStore,
            plc_client: PlcDirectoryClient::new(config.plc_directory_url.clone()),
            pds_creator: PdsAccountsClient::new(
                provisioning_pds_url.clone(),
                config.pds_auth_token.clone(),
                config.account_email_domain.clone(),
            ),
            link_store: DbAccountLinkStore::new(config.database_url.clone()),
            pds_endpoint: provisioning_pds_url,
            handle_domain: config.handle_domain.clone(),
            recovery_rotation_did_keys: config.plc_recovery_rotation_did_keys.clone(),
        })),
    });
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind AT bridge health listener on {addr}"))?;

    Ok(tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::error!(error = %error, %addr, "AT bridge health server stopped");
        }
    }))
}
