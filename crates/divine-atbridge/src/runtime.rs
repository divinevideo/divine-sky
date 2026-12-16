use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use divine_bridge_db::models::{
    AccountLinkLifecycleRow, NewAssetManifestEntry, NewPublishJob, NewRecordMapping, PublishJob,
    UpsertIngestOffset,
};
use divine_bridge_db::{
    build_pool, cancel_publish_job, claim_next_backfill_job, claim_next_live_job,
    enqueue_publish_job, get_account_link_lifecycle, get_account_pds_access_jwt_by_did,
    get_account_pds_refresh_jwt_by_did, get_ingest_offset, get_publish_job, get_record_mapping,
    insert_asset, insert_record_mapping, mark_publish_job_completed_for_owner,
    mark_publish_job_failed_for_owner, mark_publish_job_ineligible_for_owner,
    renew_publish_job_lease, reserve_publish_job_prepared_record, reserve_publish_job_rkey,
    store_account_pds_session_by_did,
    update_record_mapping_status as update_record_mapping_status_query, upsert_ingest_offset,
    DbPool, PooledConn,
};
use divine_bridge_types::{NostrEvent, PublishJobSource, PublishState, RecordStatus};

use crate::backfill_planner::{BackfillPlanner, BackfillRelayConnector};
use crate::config::{
    BridgeConfig, DEFAULT_BACKFILL_BATCH_SIZE, DEFAULT_BACKFILL_PLANNER_INTERVAL_SECS,
    MAX_RELAY_REST_LIMIT,
};
use crate::health::{RuntimeComponent, RuntimeHealthState};
use crate::nostr_consumer::WebSocketRelayConnection;
use crate::pipeline::{
    AccountLink, AccountStore, AssetManifestRecord, BridgePipeline, HttpBlobFetcher, ProcessResult,
    PublishJobEnvelope, QueueDecision, RecordMapping, RecordStore,
};
use crate::publisher::PdsClient;
use crate::tid::next_tid;
use crate::video_service::VideoServiceUploader;

pub type SharedConnection = DbPool;

pub(crate) async fn run_db<T, F>(pool: &DbPool, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut PooledConn) -> Result<T> + Send + 'static,
{
    let pool = pool.clone();
    tokio::task::spawn_blocking(move || {
        let mut conn = pool
            .get()
            .context("failed to acquire pooled database connection")?;
        f(&mut conn)
    })
    .await
    .context("database worker task failed")?
}

fn delay_interval(period: Duration) -> tokio::time::Interval {
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker
}

fn worker_component(lane: PublishJobSource) -> RuntimeComponent {
    match lane {
        PublishJobSource::Live => RuntimeComponent::LiveWorker,
        PublishJobSource::Backfill => RuntimeComponent::BackfillWorker,
    }
}

fn handle_publish_worker_outcome(
    lane: PublishJobSource,
    health: &RuntimeHealthState,
    outcome: Result<WorkerRunResult>,
) -> Option<Duration> {
    let component = worker_component(lane);
    match outcome {
        Ok(WorkerRunResult::Idle) | Ok(WorkerRunResult::Completed { .. }) => {
            health.record_component_success(component);
            None
        }
        Ok(WorkerRunResult::Failed {
            nostr_event_id,
            error,
        }) => {
            tracing::warn!(%lane, %nostr_event_id, %error, "publish worker job failed");
            health.record_component_success(component);
            health.record_processing_failure(error);
            None
        }
        Err(error) => {
            tracing::warn!(%lane, %error, "publish worker iteration failed");
            health.record_component_failure(component, error.to_string());
            Some(health.next_component_retry_delay(component))
        }
    }
}

fn handle_backfill_planner_outcome(health: &RuntimeHealthState, outcome: Result<()>) {
    match outcome {
        Ok(()) => health.record_component_success(RuntimeComponent::BackfillPlanner),
        Err(error) => {
            tracing::warn!(error = %error, "backfill planner run failed");
            health.record_component_failure(RuntimeComponent::BackfillPlanner, error.to_string());
        }
    }
}

const REST_INGEST_MAX_BACKOFF_SECS: u64 = 60;

fn rest_ingest_retry_delay(poll_interval: Duration, consecutive_failures: u32) -> Duration {
    let base = poll_interval.max(Duration::from_secs(1));
    let max_delay = base.max(Duration::from_secs(REST_INGEST_MAX_BACKOFF_SECS));
    let shift = consecutive_failures.clamp(1, 6);
    let multiplier = 1u32 << shift;
    base.saturating_mul(multiplier).min(max_delay)
}

fn handle_rest_ingest_outcome(
    source_name: &str,
    rest_url: &str,
    poll_interval: Duration,
    health: &RuntimeHealthState,
    outcome: Result<RestIngestOutcome>,
) -> Option<Duration> {
    match outcome {
        Ok(outcome) => {
            if health.is_component_degraded(RuntimeComponent::RestIngest) {
                tracing::info!(source = %source_name, %rest_url, "REST ingest recovered after upstream failures");
            }
            if outcome.cold_start_seeded {
                tracing::info!(source = %source_name, "seeded REST ingest cursor (cold start)");
            } else if outcome.processed > 0 {
                let processed = outcome.processed;
                tracing::info!(processed, "REST ingest enqueued live events");
            }
            health.record_component_success(RuntimeComponent::RestIngest);
            None
        }
        Err(error) => {
            let error_detail = format!("{error:#}");
            health.record_component_failure(RuntimeComponent::RestIngest, error_detail.clone());
            let consecutive_failures =
                health.component_consecutive_failures(RuntimeComponent::RestIngest);
            let delay = rest_ingest_retry_delay(poll_interval, consecutive_failures);
            let backoff_secs = delay.as_secs();
            tracing::warn!(error = %error_detail, %rest_url, consecutive_failures, backoff_secs, "REST ingest poll failed; backing off before retry");
            Some(delay)
        }
    }
}

const DEFAULT_PUBLISH_JOB_LEASE_SECS: i64 = 600;
const PUBLISH_JOB_HEARTBEAT_SECS: u64 = 60;
const DEFAULT_LIVE_WORKER_INTERVAL_MILLIS: u64 = 250;
const DEFAULT_BACKFILL_WORKER_INTERVAL_MILLIS: u64 = 1_000;

fn new_lease_owner_token(worker_name: &str) -> String {
    format!("{worker_name}:{}", uuid::Uuid::new_v4())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerRunResult {
    Idle,
    Completed {
        nostr_event_id: String,
    },
    Failed {
        nostr_event_id: String,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PublishJobOutcome {
    Completed,
    Ineligible(String),
    Failed(String),
}

fn publish_job_outcome(execution: Result<ProcessResult>) -> PublishJobOutcome {
    match execution {
        Ok(ProcessResult::Published { .. } | ProcessResult::ProfileSynced { .. }) => {
            PublishJobOutcome::Completed
        }
        Ok(ProcessResult::Deleted { .. }) => PublishJobOutcome::Ineligible(
            "delete event does not publish an ATProto record".to_string(),
        ),
        Ok(ProcessResult::Skipped { reason }) if reason.should_mark_ineligible() => {
            PublishJobOutcome::Ineligible(reason.to_string())
        }
        Ok(ProcessResult::Skipped { .. }) => PublishJobOutcome::Completed,
        Ok(ProcessResult::Error { message }) => PublishJobOutcome::Failed(message),
        Err(error) => PublishJobOutcome::Failed(format!("{error:#}")),
    }
}

#[derive(Clone)]
pub struct DbAccountStore {
    connection: SharedConnection,
}

impl DbAccountStore {
    pub fn new(connection: SharedConnection) -> Self {
        Self { connection }
    }
}

pub fn account_link_from_lifecycle_row(row: &AccountLinkLifecycleRow) -> Option<AccountLink> {
    let did = row.did.clone()?;
    let is_ready = row.provisioning_state == "ready";
    if !is_ready || row.disabled_at.is_some() || !row.crosspost_enabled {
        return None;
    }

    Some(AccountLink {
        nostr_pubkey: row.nostr_pubkey.clone(),
        did,
        opted_in: row.crosspost_enabled && is_ready,
    })
}

#[async_trait::async_trait]
impl AccountStore for DbAccountStore {
    async fn get_account_link(&self, nostr_pubkey: &str) -> Result<Option<AccountLink>> {
        let nostr_pubkey = nostr_pubkey.to_string();
        let row = run_db(&self.connection, move |conn| {
            get_account_link_lifecycle(conn, &nostr_pubkey)
        })
        .await?;
        Ok(row.and_then(|row| account_link_from_lifecycle_row(&row)))
    }
}

/// Resolves a per-account PDS access token (by DID) from the bridge database so
/// repo writes authenticate as the account, as rsky-pds requires.
pub struct DbSessionProvider {
    connection: SharedConnection,
}

impl DbSessionProvider {
    pub fn new(connection: SharedConnection) -> Self {
        Self { connection }
    }
}

#[async_trait::async_trait]
impl crate::publisher::SessionProvider for DbSessionProvider {
    async fn access_token(&self, did: &str) -> Result<Option<String>> {
        let did = did.to_string();
        run_db(&self.connection, move |conn| {
            get_account_pds_access_jwt_by_did(conn, &did)
        })
        .await
    }

    async fn refresh_token(&self, did: &str) -> Result<Option<String>> {
        let did = did.to_string();
        run_db(&self.connection, move |conn| {
            get_account_pds_refresh_jwt_by_did(conn, &did)
        })
        .await
    }

    async fn store_session(&self, did: &str, access_jwt: &str, refresh_jwt: &str) -> Result<()> {
        let did = did.to_string();
        let access_jwt = access_jwt.to_string();
        let refresh_jwt = refresh_jwt.to_string();
        run_db(&self.connection, move |conn| {
            store_account_pds_session_by_did(conn, &did, &access_jwt, &refresh_jwt)
        })
        .await
    }
}

#[derive(Clone)]
pub struct DbRecordStore {
    connection: SharedConnection,
}

impl DbRecordStore {
    pub fn new(connection: SharedConnection) -> Self {
        Self { connection }
    }
}

#[async_trait::async_trait]
impl RecordStore for DbRecordStore {
    async fn is_event_processed(&self, event_id: &str) -> Result<bool> {
        let event_id = event_id.to_string();
        run_db(&self.connection, move |conn| {
            Ok(get_record_mapping(conn, &event_id)?.is_some()
                || get_publish_job(conn, &event_id)?.is_some())
        })
        .await
    }

    async fn save_record_mapping(&self, mapping: RecordMapping) -> Result<()> {
        run_db(&self.connection, move |conn| {
            insert_record_mapping(
                conn,
                &NewRecordMapping {
                    nostr_event_id: &mapping.nostr_event_id,
                    did: &mapping.did,
                    collection: &mapping.collection,
                    rkey: &mapping.rkey,
                    at_uri: &mapping.at_uri,
                    cid: None,
                    status: RecordStatus::Published.as_str(),
                },
            )?;
            Ok(())
        })
        .await
    }

    async fn get_mapping_by_nostr_id(&self, event_id: &str) -> Result<Option<RecordMapping>> {
        let event_id = event_id.to_string();
        run_db(&self.connection, move |conn| {
            Ok(
                get_record_mapping(conn, &event_id)?.map(|mapping| RecordMapping {
                    nostr_event_id: mapping.nostr_event_id,
                    at_uri: mapping.at_uri,
                    did: mapping.did,
                    collection: mapping.collection,
                    rkey: mapping.rkey,
                    deleted: mapping.status == RecordStatus::Deleted.as_str(),
                }),
            )
        })
        .await
    }

    async fn mark_deleted(&self, event_id: &str) -> Result<()> {
        let event_id = event_id.to_string();
        run_db(&self.connection, move |conn| {
            update_record_mapping_status_query(
                conn,
                &event_id,
                None,
                RecordStatus::Deleted.as_str(),
            )?;
            Ok(())
        })
        .await
    }

    async fn save_asset_manifest(&self, entry: AssetManifestRecord) -> Result<()> {
        run_db(&self.connection, move |conn| {
            insert_asset(
                conn,
                &NewAssetManifestEntry {
                    source_sha256: &entry.source_sha256,
                    blossom_url: entry.blossom_url.as_deref(),
                    at_blob_cid: &entry.at_blob_cid,
                    mime: &entry.mime,
                    bytes: entry.bytes as i64,
                    is_derivative: entry.is_derivative,
                },
            )?;
            Ok(())
        })
        .await
    }

    async fn reserve_prepared_record(
        &self,
        event_id: &str,
        candidate: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let event_id = event_id.to_string();
        run_db(&self.connection, move |conn| {
            reserve_publish_job_prepared_record(conn, &event_id, &candidate)
        })
        .await
    }

    async fn update_record_mapping_status(
        &self,
        event_id: &str,
        cid: Option<&str>,
        status: RecordStatus,
    ) -> Result<()> {
        let event_id = event_id.to_string();
        let cid = cid.map(str::to_string);
        run_db(&self.connection, move |conn| {
            update_record_mapping_status_query(conn, &event_id, cid.as_deref(), status.as_str())?;
            Ok(())
        })
        .await
    }
}

async fn load_relay_cursor(
    connection: &SharedConnection,
    source_name: &str,
) -> Result<Option<i64>> {
    let source_name = source_name.to_string();
    run_db(connection, move |conn| {
        Ok(get_ingest_offset(conn, &source_name)?.map(|offset| offset.last_created_at.timestamp()))
    })
    .await
}

async fn persist_relay_cursor(
    connection: &SharedConnection,
    source_name: &str,
    event_id: &str,
    created_at: i64,
) -> Result<()> {
    let timestamp = DateTime::<Utc>::from_timestamp(created_at, 0)
        .context("relay event timestamp is out of range")?;
    let source_name = source_name.to_string();
    let event_id = event_id.to_string();
    run_db(connection, move |conn| {
        upsert_ingest_offset(
            conn,
            &UpsertIngestOffset {
                source_name: &source_name,
                last_event_id: &event_id,
                last_created_at: timestamp,
            },
        )?;
        Ok(())
    })
    .await
}

fn event_timestamp(created_at: i64) -> Result<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp(created_at, 0).context("relay event timestamp is out of range")
}

fn new_publish_job<'a>(
    envelope: &'a PublishJobEnvelope,
    source: PublishJobSource,
) -> Result<NewPublishJob<'a>> {
    Ok(NewPublishJob {
        nostr_event_id: &envelope.nostr_event_id,
        nostr_pubkey: &envelope.nostr_pubkey,
        event_created_at: event_timestamp(envelope.event_created_at)?,
        event_payload: envelope.event_payload.clone(),
        job_source: source.as_str(),
        state: PublishState::Pending.as_str(),
    })
}

fn delete_execution_envelope(tombstone_job: &PublishJobEnvelope) -> Result<PublishJobEnvelope> {
    let event: NostrEvent = serde_json::from_value(tombstone_job.event_payload.clone())
        .context("failed to deserialize delete event payload")?;
    Ok(PublishJobEnvelope {
        nostr_event_id: event.id.clone(),
        nostr_pubkey: event.pubkey,
        event_created_at: event.created_at,
        event_payload: tombstone_job.event_payload.clone(),
        reserved_rkey: None,
        prepared_record: None,
    })
}

fn publish_job_envelope(job: &PublishJob) -> PublishJobEnvelope {
    PublishJobEnvelope {
        nostr_event_id: job.nostr_event_id.clone(),
        nostr_pubkey: job.nostr_pubkey.clone(),
        event_created_at: job.event_created_at.timestamp(),
        event_payload: job.event_payload.clone(),
        reserved_rkey: job.reserved_rkey.clone(),
        prepared_record: job.prepared_record.clone(),
    }
}

const REST_INGEST_TARGET_EVENTS_PER_POLL: usize = 500;
const REST_INGEST_MAX_PAGES_CAP: usize = 25;

fn rest_ingest_max_pages(limit: u32) -> usize {
    REST_INGEST_TARGET_EVENTS_PER_POLL
        .div_ceil(limit.max(1) as usize)
        .min(REST_INGEST_MAX_PAGES_CAP)
}

async fn enqueue_live_event_without_cursor<A, R, F, U, P>(
    connection: &SharedConnection,
    pipeline: &BridgePipeline<A, R, F, U, P>,
    event: &NostrEvent,
) -> Result<()>
where
    A: AccountStore,
    R: RecordStore,
    F: crate::pipeline::BlobFetcher,
    U: crate::pipeline::BlobUploader,
    P: crate::pipeline::PdsPublisher,
{
    let decision = pipeline.prepare_publish_job(event).await?;

    match decision {
        QueueDecision::Enqueue(job) => {
            run_db(connection, move |conn| {
                let queued = new_publish_job(&job, PublishJobSource::Live)?;
                enqueue_publish_job(conn, &queued)?;
                Ok(())
            })
            .await?;
        }
        QueueDecision::Cancel {
            target_nostr_event_id,
            tombstone_job,
        } => {
            run_db(connection, move |conn| {
                let tombstone = new_publish_job(&tombstone_job, PublishJobSource::Live)?;
                cancel_publish_job(conn, &tombstone, Some("live delete replay"))?;

                if get_record_mapping(conn, &target_nostr_event_id)?.is_some() {
                    let delete_job_envelope = delete_execution_envelope(&tombstone_job)?;
                    let delete_job = new_publish_job(&delete_job_envelope, PublishJobSource::Live)?;
                    enqueue_publish_job(conn, &delete_job)?;
                }
                Ok(())
            })
            .await?;
        }
        QueueDecision::Skip { .. } => {}
    }

    Ok(())
}

pub async fn enqueue_live_event<A, R, F, U, P>(
    connection: &SharedConnection,
    relay_source_name: &str,
    pipeline: &BridgePipeline<A, R, F, U, P>,
    event: &NostrEvent,
) -> Result<()>
where
    A: AccountStore,
    R: RecordStore,
    F: crate::pipeline::BlobFetcher,
    U: crate::pipeline::BlobUploader,
    P: crate::pipeline::PdsPublisher,
{
    enqueue_live_event_without_cursor(connection, pipeline, event).await?;
    persist_relay_cursor(connection, relay_source_name, &event.id, event.created_at).await
}

/// Cross-poll backward-pagination continuation state for REST live ingest.
///
/// When a poll hits `max_pages` before reaching the persisted `ingest_offsets`
/// cursor, the unclosed `(before, limit, gap_top)` boundary per kind is saved
/// here and the shared cursor is held behind the gap until subsequent polls
/// drain back to the prior cursor (preventing silent skips when
/// `RELAY_REST_LIMIT` is lowered or after an upstream outage burst).
///
/// While a drain cycle is active, `covered_through` records each kind's
/// already-closed watermark (`top_ts - 1`, tie-safe) so kinds that have
/// already closed down to `ingest_offsets` stop at their covered range instead
/// of re-scanning to the unadvanced shared cursor and livelocking staggered
/// gaps across kinds.
#[derive(Clone, Default)]
pub struct RestIngestContinuation {
    pending_before: std::collections::BTreeMap<u64, (i64, u32, i64)>,
    covered_through: std::collections::BTreeMap<u64, i64>,
    safe_cursor_ceiling: Option<(i64, String)>,
}

impl RestIngestContinuation {
    pub fn has_pending_gap(&self) -> bool {
        !self.pending_before.is_empty()
    }

    fn record_cursor_ceiling(&mut self, candidate: (i64, String)) {
        let replace = self
            .safe_cursor_ceiling
            .as_ref()
            .map(|(cur, _)| candidate.0 < *cur)
            .unwrap_or(true);
        if replace {
            self.safe_cursor_ceiling = Some(candidate);
        }
    }

    fn record_covered_through(&mut self, kind: u64, covered_ts: i64) {
        self.covered_through
            .entry(kind)
            .and_modify(|cur| *cur = (*cur).max(covered_ts))
            .or_insert(covered_ts);
    }
}

/// Outcome of a single REST ingest poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RestIngestOutcome {
    /// Number of new events handed to the publish pipeline this poll.
    pub processed: usize,
    /// True if this poll only seeded the cold-start cursor (no history replay).
    pub cold_start_seeded: bool,
}

/// From a batch of fetched events, pick the ones newer than `cursor`, dedup by
/// id, and return them sorted oldest-first so the per-event cursor advances
/// monotonically (a mid-batch failure then resumes, never skips).
fn select_new_events(events: Vec<NostrEvent>, cursor: Option<i64>) -> Vec<NostrEvent> {
    let mut seen = std::collections::HashSet::new();
    let mut selected: Vec<NostrEvent> = events
        .into_iter()
        .filter(|ev| cursor.map(|c| ev.created_at > c).unwrap_or(true))
        .filter(|ev| seen.insert(ev.id.clone()))
        .collect();
    selected.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    selected
}

/// Run one REST live-ingest poll: fetch recent video events for each kind
/// (newest-first, paginating backward until we reach the stored cursor or hit
/// `max_pages`), then enqueue the genuinely-new ones oldest-first.
///
/// If a kind exhausts `max_pages` before reaching the stored cursor, the shared
/// `ingest_offsets` cursor is NOT advanced past the unclosed pagination gap; use
/// [`run_rest_ingest_once_with_continuation`] across polls to drain the gap
/// losslessly.
///
/// Cold start (no stored cursor): seed the cursor to the newest existing event
/// and process nothing, so we never replay all history as "live" crossposts.
#[allow(clippy::too_many_arguments)]
pub async fn run_rest_ingest_once<A, R, F, U, P>(
    rest: &crate::funnelcake_rest::FunnelcakeRestClient,
    connection: &SharedConnection,
    relay_source_name: &str,
    pipeline: &BridgePipeline<A, R, F, U, P>,
    kinds: &[u64],
    limit: u32,
    max_pages: usize,
) -> Result<RestIngestOutcome>
where
    A: AccountStore,
    R: RecordStore,
    F: crate::pipeline::BlobFetcher,
    U: crate::pipeline::BlobUploader,
    P: crate::pipeline::PdsPublisher,
{
    let mut continuation = RestIngestContinuation::default();
    run_rest_ingest_once_with_continuation(
        rest,
        connection,
        relay_source_name,
        pipeline,
        kinds,
        limit,
        max_pages,
        &mut continuation,
    )
    .await
}

/// Run one REST live-ingest poll while preserving backward-pagination
/// continuation state across polls when a kind exceeds `max_pages`.
///
/// Because Funnelcake's `before` parameter is an exclusive unix-second bound,
/// pagination overlaps page boundaries at `oldest_ts + 1` (with ID dedup) and
/// escalates `limit` up to [`MAX_RELAY_REST_LIMIT`] when a page spans a single
/// second, failing closed on stalled, inconsistent, or unresolvable same-second
/// pages so `ingest_offsets` never advances past unfetched events.
#[allow(clippy::too_many_arguments)]
pub async fn run_rest_ingest_once_with_continuation<A, R, F, U, P>(
    rest: &crate::funnelcake_rest::FunnelcakeRestClient,
    connection: &SharedConnection,
    relay_source_name: &str,
    pipeline: &BridgePipeline<A, R, F, U, P>,
    kinds: &[u64],
    limit: u32,
    max_pages: usize,
    continuation: &mut RestIngestContinuation,
) -> Result<RestIngestOutcome>
where
    A: AccountStore,
    R: RecordStore,
    F: crate::pipeline::BlobFetcher,
    U: crate::pipeline::BlobUploader,
    P: crate::pipeline::PdsPublisher,
{
    let cursor = load_relay_cursor(connection, relay_source_name).await?;
    let cold_start = cursor.is_none();
    let was_draining = !cold_start && !continuation.pending_before.is_empty();
    let mut next_continuation = if cold_start {
        RestIngestContinuation::default()
    } else {
        continuation.clone()
    };

    let mut fetched: Vec<NostrEvent> = Vec::new();
    let mut newest: Option<(i64, String)> = None;
    let page_budget = max_pages.max(1);
    let base_limit = limit.clamp(1, MAX_RELAY_REST_LIMIT);

    for &kind in kinds {
        let (mut before, mut current_limit, prior_top) = next_continuation
            .pending_before
            .get(&kind)
            .copied()
            .map(|(b, l, top)| {
                (
                    Some(b),
                    l.clamp(base_limit, MAX_RELAY_REST_LIMIT),
                    Some(top),
                )
            })
            .unwrap_or((None, base_limit, None));
        let effective_cursor = match (
            cursor,
            next_continuation.covered_through.get(&kind).copied(),
        ) {
            (Some(c), Some(covered)) => Some(c.max(covered)),
            (c, _) => c,
        };
        let mut kind_newest: Option<(i64, String)> = None;
        let mut gap_state: Option<(i64, u32)> = None;

        for page_idx in 0..page_budget {
            let page = rest.fetch_video_events(kind, before, current_limit).await?;
            if page.events.is_empty() {
                if page.has_more {
                    anyhow::bail!(
                        "funnelcake returned empty page with has_more=true for kind {kind}"
                    );
                }
                break;
            }

            let mut reached_cursor = false;
            let mut page_oldest = i64::MAX;
            let mut page_newest = i64::MIN;
            for ev in &page.events {
                page_oldest = page_oldest.min(ev.created_at);
                page_newest = page_newest.max(ev.created_at);
                if newest
                    .as_ref()
                    .map(|(c, _)| ev.created_at > *c)
                    .unwrap_or(true)
                {
                    newest = Some((ev.created_at, ev.id.clone()));
                }
                if kind_newest
                    .as_ref()
                    .map(|(c, _)| ev.created_at > *c)
                    .unwrap_or(true)
                {
                    kind_newest = Some((ev.created_at, ev.id.clone()));
                }
                if let Some(c) = effective_cursor {
                    if ev.created_at <= c {
                        reached_cursor = true;
                    }
                }
            }
            fetched.extend(page.events.iter().cloned());

            // Cold start only needs the newest event to seed; one page per kind.
            if cold_start || reached_cursor || !page.has_more {
                break;
            }

            let Some(raw_next) = page.next_cursor else {
                anyhow::bail!(
                    "funnelcake returned has_more=true without next_cursor for kind {kind}"
                );
            };
            if raw_next > page_oldest || before.is_some_and(|b| raw_next >= b) {
                anyhow::bail!(
                    "funnelcake returned non-decreasing next_cursor {raw_next} for kind {kind}"
                );
            }

            let overlap_before = page_oldest.saturating_add(1);
            let same_second_boundary =
                page_oldest == page_newest || before.is_some_and(|b| overlap_before >= b);
            let (next_before, next_limit) = if same_second_boundary {
                if current_limit < MAX_RELAY_REST_LIMIT {
                    (overlap_before, MAX_RELAY_REST_LIMIT)
                } else {
                    anyhow::bail!("funnelcake pagination stalled on same-second boundary {page_oldest} for kind {kind}");
                }
            } else {
                (overlap_before, base_limit)
            };

            if page_idx + 1 == page_budget {
                gap_state = Some((next_before, next_limit));
            } else {
                before = Some(next_before);
                current_limit = next_limit;
            }
        }

        if let Some((next_before, next_limit)) = gap_state {
            let gap_top = prior_top.unwrap_or_else(|| {
                kind_newest
                    .as_ref()
                    .expect("non-empty page records newest event")
                    .0
            });
            next_continuation
                .pending_before
                .insert(kind, (next_before, next_limit, gap_top));
            if prior_top.is_none() {
                let candidate = kind_newest.expect("non-empty page records newest event");
                next_continuation.record_cursor_ceiling(candidate);
            }
        } else {
            next_continuation.pending_before.remove(&kind);
            if !cold_start {
                if let Some(closed_top) = prior_top.or(kind_newest.map(|(ts, _)| ts)) {
                    next_continuation.record_covered_through(kind, closed_top.saturating_sub(1));
                }
            }
        }
    }

    if cold_start {
        if let Some((created_at, id)) = &newest {
            persist_relay_cursor(connection, relay_source_name, id, *created_at).await?;
        }
        *continuation = next_continuation;
        return Ok(RestIngestOutcome {
            processed: 0,
            cold_start_seeded: newest.is_some(),
        });
    }

    let new_events = select_new_events(fetched, cursor);
    let processed = new_events.len();
    let defer_cursor = was_draining || !next_continuation.pending_before.is_empty();
    if defer_cursor {
        for ev in &new_events {
            enqueue_live_event_without_cursor(connection, pipeline, ev).await?;
        }
        if next_continuation.pending_before.is_empty() {
            let (created_at, id) = next_continuation
                .safe_cursor_ceiling
                .take()
                .expect("draining continuation tracks cursor ceiling");
            persist_relay_cursor(connection, relay_source_name, &id, created_at).await?;
            next_continuation.covered_through.clear();
        }
    } else {
        next_continuation.covered_through.clear();
        for (idx, ev) in new_events.iter().enumerate() {
            enqueue_live_event_without_cursor(connection, pipeline, ev).await?;
            let is_last_in_second = new_events
                .get(idx + 1)
                .map(|next| next.created_at != ev.created_at)
                .unwrap_or(true);
            if is_last_in_second {
                persist_relay_cursor(connection, relay_source_name, &ev.id, ev.created_at).await?;
            }
        }
    }
    *continuation = next_continuation;

    Ok(RestIngestOutcome {
        processed,
        cold_start_seeded: false,
    })
}

fn handle_lease_renewal_outcome(event_id: &str, outcome: Result<bool>) -> bool {
    match outcome {
        Ok(true) => true,
        Ok(false) => false,
        Err(error) => {
            let error = format!("{error:#}");
            tracing::warn!(nostr_event_id = %event_id, %error, "failed to renew publish-job lease");
            true
        }
    }
}

fn background_task_exit_error(
    result: std::result::Result<(), tokio::task::JoinError>,
) -> anyhow::Error {
    match result {
        Ok(()) => anyhow::anyhow!("AT bridge background loop exited unexpectedly"),
        Err(error) => anyhow::anyhow!("AT bridge background loop terminated: {error}"),
    }
}

async fn renew_job_lease_once(
    connection: &SharedConnection,
    event_id: &str,
    lease_owner: &str,
) -> Result<bool> {
    let event_id = event_id.to_string();
    let lease_owner = lease_owner.to_string();
    run_db(connection, move |conn| {
        renew_publish_job_lease(
            conn,
            &event_id,
            &lease_owner,
            Utc::now() + chrono::Duration::seconds(DEFAULT_PUBLISH_JOB_LEASE_SECS),
        )
    })
    .await
}

pub async fn run_publish_worker_once<A, R, F, U, P>(
    connection: &SharedConnection,
    pipeline: &BridgePipeline<A, R, F, U, P>,
    lane: PublishJobSource,
    worker_name: &str,
) -> Result<WorkerRunResult>
where
    A: AccountStore,
    R: RecordStore,
    F: crate::pipeline::BlobFetcher,
    U: crate::pipeline::BlobUploader,
    P: crate::pipeline::PdsPublisher,
{
    run_publish_worker_once_with_heartbeat(
        connection,
        pipeline,
        lane,
        worker_name,
        Duration::from_secs(PUBLISH_JOB_HEARTBEAT_SECS),
    )
    .await
}

#[doc(hidden)]
pub async fn run_publish_worker_once_with_heartbeat<A, R, F, U, P>(
    connection: &SharedConnection,
    pipeline: &BridgePipeline<A, R, F, U, P>,
    lane: PublishJobSource,
    worker_name: &str,
    heartbeat_interval: Duration,
) -> Result<WorkerRunResult>
where
    A: AccountStore,
    R: RecordStore,
    F: crate::pipeline::BlobFetcher,
    U: crate::pipeline::BlobUploader,
    P: crate::pipeline::PdsPublisher,
{
    let lease_owner = new_lease_owner_token(worker_name);
    let lease_expires_at = Utc::now() + chrono::Duration::seconds(DEFAULT_PUBLISH_JOB_LEASE_SECS);
    let claim_owner = lease_owner.clone();
    let job = run_db(connection, move |conn| match lane {
        PublishJobSource::Live => claim_next_live_job(conn, &claim_owner, lease_expires_at),
        PublishJobSource::Backfill => claim_next_backfill_job(conn, &claim_owner, lease_expires_at),
    })
    .await?;

    let Some(mut job) = job else {
        return Ok(WorkerRunResult::Idle);
    };

    if job.reserved_rkey.is_none() {
        let event_id = job.nostr_event_id.clone();
        let reserved_rkey = run_db(connection, move |conn| {
            reserve_publish_job_rkey(conn, &event_id, &next_tid())
        })
        .await?;
        job.reserved_rkey = Some(reserved_rkey);
    }

    let envelope = publish_job_envelope(&job);
    let heartbeat_connection = connection.clone();
    let heartbeat_event_id = job.nostr_event_id.clone();
    let heartbeat_owner = lease_owner.clone();
    let (stop_heartbeat, mut heartbeat_stopped) = tokio::sync::oneshot::channel::<()>();
    let heartbeat = tokio::spawn(async move {
        let mut interval = delay_interval(heartbeat_interval.max(Duration::from_millis(1)));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = &mut heartbeat_stopped => break,
                _ = interval.tick() => {
                    let renewed = renew_job_lease_once(
                        &heartbeat_connection,
                        &heartbeat_event_id,
                        &heartbeat_owner,
                    )
                    .await;
                    if !handle_lease_renewal_outcome(&heartbeat_event_id, renewed) {
                        break;
                    }
                }
            }
        }
    });

    let execution = publish_job_outcome(pipeline.execute_publish_job(&envelope).await);
    let _ = stop_heartbeat.send(());
    let _ = heartbeat.await;

    let event_id = job.nostr_event_id.clone();
    match execution {
        PublishJobOutcome::Completed => {
            run_db(connection, move |conn| {
                mark_publish_job_completed_for_owner(conn, &event_id, &lease_owner)
            })
            .await?;
            Ok(WorkerRunResult::Completed {
                nostr_event_id: job.nostr_event_id,
            })
        }
        PublishJobOutcome::Ineligible(reason) => {
            run_db(connection, move |conn| {
                mark_publish_job_ineligible_for_owner(conn, &event_id, &lease_owner, &reason)
            })
            .await?;
            Ok(WorkerRunResult::Completed {
                nostr_event_id: job.nostr_event_id,
            })
        }
        PublishJobOutcome::Failed(error_message) => {
            let db_error = error_message.clone();
            run_db(connection, move |conn| {
                mark_publish_job_failed_for_owner(conn, &event_id, &lease_owner, &db_error)
            })
            .await?;
            Ok(WorkerRunResult::Failed {
                nostr_event_id: job.nostr_event_id,
                error: error_message,
            })
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RuntimeBackfillRelayConnector;

#[async_trait::async_trait]
impl BackfillRelayConnector for RuntimeBackfillRelayConnector {
    type Connection = WebSocketRelayConnection;

    async fn connect(&self, relay_url: &str) -> Result<Self::Connection> {
        WebSocketRelayConnection::connect(relay_url).await
    }
}

async fn publish_worker_loop<A, R, F, U, P>(
    lane: PublishJobSource,
    connection: SharedConnection,
    pipeline: Arc<BridgePipeline<A, R, F, U, P>>,
    health: RuntimeHealthState,
) where
    A: AccountStore + 'static,
    R: RecordStore + 'static,
    F: crate::pipeline::BlobFetcher + 'static,
    U: crate::pipeline::BlobUploader + 'static,
    P: crate::pipeline::PdsPublisher + 'static,
{
    let interval_millis = match lane {
        PublishJobSource::Live => DEFAULT_LIVE_WORKER_INTERVAL_MILLIS,
        PublishJobSource::Backfill => DEFAULT_BACKFILL_WORKER_INTERVAL_MILLIS,
    };
    let worker_name = format!("{}-worker-{}", lane.as_str(), std::process::id());
    let mut ticker = delay_interval(Duration::from_millis(interval_millis));

    loop {
        ticker.tick().await;
        let outcome =
            run_publish_worker_once(&connection, pipeline.as_ref(), lane, &worker_name).await;
        if let Some(delay) = handle_publish_worker_outcome(lane, &health, outcome) {
            tokio::time::sleep(delay).await;
        }
    }
}

pub async fn run_service(config: &BridgeConfig) -> Result<()> {
    run_service_with_state(config, RuntimeHealthState::new()).await
}

async fn run_supervised_loop<F, T, Fut>(
    mut background_tasks: tokio::task::JoinSet<()>,
    mut ticker: tokio::time::Interval,
    shutdown: F,
    mut on_tick: T,
) -> Result<()>
where
    F: std::future::Future<Output = ()>,
    T: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<Duration>>,
{
    tokio::pin!(shutdown);
    let mut backoff_until: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                background_tasks.abort_all();
                while background_tasks.join_next().await.is_some() {}
                return Ok(());
            }
            Some(exited) = background_tasks.join_next() => {
                background_tasks.abort_all();
                while background_tasks.join_next().await.is_some() {}
                return Err(background_task_exit_error(exited));
            }
            _ = async {
                match backoff_until {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => {
                        ticker.tick().await;
                    }
                }
            } => {
                let was_backed_off = backoff_until.is_some();
                backoff_until = on_tick().await.map(|delay| {
                    tokio::time::Instant::now() + delay
                });
                if was_backed_off && backoff_until.is_none() {
                    ticker.reset();
                }
            }
        }
    }
}

pub async fn run_service_with_state(
    config: &BridgeConfig,
    health: RuntimeHealthState,
) -> Result<()> {
    let shutdown = std::future::pending();
    run_service_with_pool_until(config, build_pool(&config.database_url)?, health, shutdown).await
}

#[doc(hidden)]
pub async fn run_service_with_pool_until<F>(
    config: &BridgeConfig,
    connection: SharedConnection,
    health: RuntimeHealthState,
    shutdown: F,
) -> Result<()>
where
    F: std::future::Future<Output = ()>,
{
    let account_store = DbAccountStore::new(connection.clone());
    let record_store = DbRecordStore::new(connection.clone());
    let blob_fetcher = HttpBlobFetcher::new(Duration::from_secs(60))?;
    let session_provider: std::sync::Arc<dyn crate::publisher::SessionProvider> =
        std::sync::Arc::new(DbSessionProvider::new(connection.clone()));
    let pds_client_for_blobs =
        PdsClient::new(config.pds_url.clone(), config.pds_auth_token.clone())
            .with_session_provider(session_provider.clone());
    let blob_uploader: Box<dyn crate::pipeline::BlobUploader> = if config.video_service_enabled {
        tracing::info!(
            video_service_url = %config.video_service_url,
            "video uploads will be routed through video transcoding service"
        );
        Box::new(VideoServiceUploader::new(
            pds_client_for_blobs,
            config.pds_url.clone(),
            config.video_service_url.clone(),
            Duration::from_secs(config.video_service_poll_timeout_secs),
            Duration::from_millis(config.video_service_poll_interval_ms),
        ))
    } else {
        Box::new(pds_client_for_blobs)
    };
    let pds_publisher = PdsClient::new(config.pds_url.clone(), config.pds_auth_token.clone())
        .with_session_provider(session_provider.clone());
    let pipeline = Arc::new(BridgePipeline::new(
        account_store,
        record_store,
        blob_fetcher,
        blob_uploader,
        pds_publisher,
    ));
    let backfill_planner = BackfillPlanner::new(
        config.relay_url.clone(),
        connection.clone(),
        pipeline.clone(),
        RuntimeBackfillRelayConnector,
        DEFAULT_BACKFILL_BATCH_SIZE,
    );
    let mut background_tasks = tokio::task::JoinSet::new();
    let planner_health = health.clone();
    background_tasks.spawn(async move {
        let mut ticker =
            delay_interval(Duration::from_secs(DEFAULT_BACKFILL_PLANNER_INTERVAL_SECS));
        loop {
            ticker.tick().await;
            handle_backfill_planner_outcome(&planner_health, backfill_planner.run_once().await);
        }
    });
    background_tasks.spawn(publish_worker_loop(
        PublishJobSource::Live,
        connection.clone(),
        pipeline.clone(),
        health.clone(),
    ));
    background_tasks.spawn(publish_worker_loop(
        PublishJobSource::Backfill,
        connection.clone(),
        pipeline.clone(),
        health.clone(),
    ));

    // Live ingest: poll the Funnelcake REST API for new video events instead of
    // holding a WebSocket firehose. The REST endpoint returns the same full,
    // signed Nostr events; we reuse the publish pipeline + ingest_offsets cursor.
    // (Author-history backfill still uses the WS path via BackfillPlanner.)
    let rest = crate::funnelcake_rest::FunnelcakeRestClient::with_timeout(
        config.relay_rest_url.clone(),
        Duration::from_secs(config.relay_rest_timeout_secs.max(1)),
    );
    const REST_INGEST_KINDS: [u64; 2] = [34236, 34235];
    let rest_ingest_limit = config.relay_rest_limit.clamp(1, MAX_RELAY_REST_LIMIT);
    let rest_ingest_max_pages = rest_ingest_max_pages(rest_ingest_limit);

    tracing::info!(rest_url = %config.relay_rest_url, source = %config.relay_source_name, poll_interval_secs = config.relay_poll_interval_secs, rest_timeout_secs = config.relay_rest_timeout_secs, rest_limit = rest_ingest_limit, rest_max_pages = rest_ingest_max_pages, "starting REST live-ingest poll loop");

    let poll_interval = Duration::from_secs(config.relay_poll_interval_secs.max(1));
    let ticker = delay_interval(poll_interval);
    let continuation = tokio::sync::Mutex::new(RestIngestContinuation::default());
    run_supervised_loop(background_tasks, ticker, shutdown, || async {
        let mut continuation = continuation.lock().await;
        let outcome = run_rest_ingest_once_with_continuation(
            &rest,
            &connection,
            &config.relay_source_name,
            pipeline.as_ref(),
            &REST_INGEST_KINDS,
            rest_ingest_limit,
            rest_ingest_max_pages,
            &mut continuation,
        )
        .await;
        handle_rest_ingest_outcome(
            &config.relay_source_name,
            &config.relay_rest_url,
            poll_interval,
            &health,
            outcome,
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::SkipReason;

    fn sample_event(id: &str, created_at: i64) -> NostrEvent {
        NostrEvent {
            id: id.to_string(),
            pubkey: "pubkey".to_string(),
            created_at,
            kind: 34236,
            tags: vec![],
            content: String::new(),
            sig: "sig".to_string(),
        }
    }

    #[test]
    fn select_new_events_filters_dedups_and_sorts_oldest_first() {
        let events = vec![
            sample_event("c", 30),
            sample_event("a", 10),
            sample_event("b", 20),
            sample_event("a", 10), // duplicate id
            sample_event("old", 5),
        ];
        // cursor=10 keeps strictly-newer events; 10 and 5 are excluded.
        let out = select_new_events(events, Some(10));
        let ids: Vec<&str> = out.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "c"]);
    }

    #[test]
    fn select_new_events_without_cursor_keeps_all_sorted() {
        let out = select_new_events(
            vec![
                sample_event("c", 30),
                sample_event("a", 10),
                sample_event("b", 20),
            ],
            None,
        );
        let ids: Vec<&str> = out.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b", "c"]);
    }

    #[test]
    fn lease_tokens_are_unique_for_identical_replica_names() {
        let first = new_lease_owner_token("live-worker-1");
        let second = new_lease_owner_token("live-worker-1");
        assert_ne!(first, second);
        assert!(first.starts_with("live-worker-1:"));
        assert!(second.starts_with("live-worker-1:"));
    }

    #[test]
    fn publish_job_outcome_distinguishes_skip_types() {
        assert_eq!(
            publish_job_outcome(Ok(ProcessResult::Skipped {
                reason: SkipReason::NotOptedIn,
            })),
            PublishJobOutcome::Ineligible("user has not opted in".to_string())
        );
        assert_eq!(
            publish_job_outcome(Ok(ProcessResult::Skipped {
                reason: SkipReason::AlreadyProcessed,
            })),
            PublishJobOutcome::Completed
        );
    }

    #[test]
    fn publish_job_outcome_maps_record_writes_to_completed() {
        assert_eq!(
            publish_job_outcome(Ok(ProcessResult::Published {
                at_uri: "at://did:plc:test/app.bsky.feed.post/rkey".to_string(),
                rkey: "rkey".to_string(),
            })),
            PublishJobOutcome::Completed
        );
        assert_eq!(
            publish_job_outcome(Ok(ProcessResult::ProfileSynced {
                at_uri: "at://did:plc:test/app.bsky.actor.profile/self".to_string(),
                rkey: "self".to_string(),
            })),
            PublishJobOutcome::Completed
        );
    }

    #[test]
    fn publish_job_outcome_maps_delete_execution_to_ineligible() {
        assert_eq!(
            publish_job_outcome(Ok(ProcessResult::Deleted {
                at_uri: "at://did:plc:test/app.bsky.feed.post/rkey".to_string(),
            })),
            PublishJobOutcome::Ineligible(
                "delete event does not publish an ATProto record".to_string()
            )
        );
    }

    #[test]
    fn publish_job_outcome_maps_error_results_to_failure() {
        assert_eq!(
            publish_job_outcome(Ok(ProcessResult::Error {
                message: "pipeline failed".to_string(),
            })),
            PublishJobOutcome::Failed("pipeline failed".to_string())
        );
        assert_eq!(
            publish_job_outcome(Err(anyhow::anyhow!("outer failure"))),
            PublishJobOutcome::Failed("outer failure".to_string())
        );
    }

    #[tokio::test]
    async fn delay_interval_uses_delay_missed_tick_behavior() {
        let interval = delay_interval(Duration::from_millis(50));
        assert_eq!(
            interval.missed_tick_behavior(),
            tokio::time::MissedTickBehavior::Delay
        );
    }

    fn init_test_tracing() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_test_writer()
            .try_init();
    }

    #[test]
    fn handle_publish_worker_outcome_tracks_components_and_backoff() {
        init_test_tracing();
        let health = RuntimeHealthState::new();

        for _ in 0..3 {
            let delay = handle_publish_worker_outcome(
                PublishJobSource::Live,
                &health,
                Err(anyhow::anyhow!("db connection lost")),
            );
            assert!(delay.is_some());
        }
        assert!(!health.is_ready());

        // Backfill worker succeeding must not mask a degraded live worker.
        assert_eq!(
            handle_publish_worker_outcome(
                PublishJobSource::Backfill,
                &health,
                Ok(WorkerRunResult::Idle),
            ),
            None
        );
        assert!(!health.is_ready());

        // Processing error on live worker proves the DB/worker loop recovered.
        assert_eq!(
            handle_publish_worker_outcome(
                PublishJobSource::Live,
                &health,
                Ok(WorkerRunResult::Failed {
                    nostr_event_id: "evt-1".to_string(),
                    error: "bad media".to_string(),
                }),
            ),
            None
        );
        assert!(health.is_ready());

        assert_eq!(
            handle_publish_worker_outcome(
                PublishJobSource::Live,
                &health,
                Ok(WorkerRunResult::Completed {
                    nostr_event_id: "evt-2".to_string(),
                }),
            ),
            None
        );
        assert!(health.is_ready());
    }

    #[test]
    fn handle_backfill_planner_outcome_records_component_health() {
        init_test_tracing();
        let health = RuntimeHealthState::new();
        for _ in 0..3 {
            handle_backfill_planner_outcome(&health, Err(anyhow::anyhow!("db down")));
        }
        assert!(!health.is_ready());

        handle_backfill_planner_outcome(&health, Ok(()));
        assert!(health.is_ready());
    }

    #[test]
    fn handle_rest_ingest_outcome_records_all_variants() {
        init_test_tracing();
        let health = RuntimeHealthState::new();
        let poll_interval = Duration::from_secs(15);
        for expected_backoff in [30u64, 60, 60] {
            let delay = handle_rest_ingest_outcome(
                "divine-sky-bridge",
                "https://relay.example/api",
                poll_interval,
                &health,
                Err(anyhow::anyhow!("upstream 503")),
            );
            assert_eq!(delay, Some(Duration::from_secs(expected_backoff)));
        }
        assert!(
            health.is_ready(),
            "upstream REST ingest timeouts must not take pod /health/ready offline"
        );
        assert!(
            health.is_component_degraded(RuntimeComponent::RestIngest),
            "sustained REST ingest failures must still surface as degraded"
        );

        assert_eq!(
            handle_rest_ingest_outcome(
                "divine-sky-bridge",
                "https://relay.example/api",
                poll_interval,
                &health,
                Ok(RestIngestOutcome {
                    processed: 0,
                    cold_start_seeded: true,
                }),
            ),
            None
        );
        assert!(health.is_ready());
        assert!(!health.is_component_degraded(RuntimeComponent::RestIngest));

        assert_eq!(
            handle_rest_ingest_outcome(
                "divine-sky-bridge",
                "https://relay.example/api",
                poll_interval,
                &health,
                Ok(RestIngestOutcome {
                    processed: 2,
                    cold_start_seeded: false,
                }),
            ),
            None
        );
        assert!(health.is_ready());

        assert_eq!(
            handle_rest_ingest_outcome(
                "divine-sky-bridge",
                "https://relay.example/api",
                poll_interval,
                &health,
                Ok(RestIngestOutcome::default()),
            ),
            None
        );
        assert!(health.is_ready());
        assert_eq!(
            health.component_success_count(RuntimeComponent::RestIngest),
            3
        );

        // Verify scaling for smaller and larger configured poll intervals:
        // backoff always exceeds the healthy cadence and caps at max(interval, 60s).
        for (failures, expected_secs) in [(1, 10), (2, 20), (3, 40), (4, 60), (5, 60)] {
            assert_eq!(
                rest_ingest_retry_delay(Duration::from_secs(5), failures),
                Duration::from_secs(expected_secs)
            );
        }
        assert_eq!(
            rest_ingest_retry_delay(Duration::from_secs(120), 1),
            Duration::from_secs(120)
        );
    }

    #[tokio::test]
    async fn publish_worker_loop_backs_off_on_database_pool_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let manager = diesel::r2d2::ConnectionManager::<diesel::PgConnection>::new(format!(
            "postgres://127.0.0.1:{}/divine_bridge",
            addr.port()
        ));
        let pool = diesel::r2d2::Pool::builder()
            .max_size(1)
            .min_idle(Some(0))
            .connection_timeout(Duration::from_millis(50))
            .build_unchecked(manager);
        let pipeline = Arc::new(BridgePipeline::new(
            DbAccountStore::new(pool.clone()),
            DbRecordStore::new(pool.clone()),
            HttpBlobFetcher::new(Duration::from_secs(1)).unwrap(),
            PdsClient::new("http://127.0.0.1:1", "test-token"),
            PdsClient::new("http://127.0.0.1:1", "test-token"),
        ));
        let health = RuntimeHealthState::new();
        assert_eq!(
            health.component_consecutive_failures(RuntimeComponent::LiveWorker),
            0
        );

        let handle = tokio::spawn(publish_worker_loop(
            PublishJobSource::Live,
            pool,
            pipeline,
            health.clone(),
        ));

        // Wait deterministically for the first failed DB checkout to be recorded.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while health.component_consecutive_failures(RuntimeComponent::LiveWorker) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "publish_worker_loop should record a DB failure"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Backoff (2s) must prevent an immediate second failure burst within 150ms.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            health.component_consecutive_failures(RuntimeComponent::LiveWorker),
            1,
            "2s retry backoff should keep the loop from tight-looping"
        );

        handle.abort();
        let _ = handle.await;
    }

    #[test]
    fn handle_lease_renewal_outcome_distinguishes_active_lost_and_error() {
        init_test_tracing();
        assert!(handle_lease_renewal_outcome("evt-1", Ok(true)));
        assert!(!handle_lease_renewal_outcome("evt-1", Ok(false)));
        assert!(handle_lease_renewal_outcome(
            "evt-1",
            Err(anyhow::anyhow!("transient db blip")),
        ));
    }

    #[tokio::test]
    async fn background_task_exit_error_formats_clean_and_panic_exits() {
        let clean = background_task_exit_error(Ok(()));
        assert!(clean.to_string().contains("exited unexpectedly"));

        let panicked = tokio::spawn(async { panic!("boom") }).await;
        let err = background_task_exit_error(panicked);
        assert!(err.to_string().contains("terminated"));
    }

    #[tokio::test]
    async fn run_supervised_loop_aborts_siblings_and_errors_when_child_exits() {
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async {
            tokio::time::sleep(Duration::from_millis(10)).await;
        });
        tasks.spawn(std::future::pending());

        let err = run_supervised_loop(
            tasks,
            delay_interval(Duration::from_secs(60)),
            std::future::pending(),
            || async { None },
        )
        .await
        .expect_err("unexpected background exit must surface as an error");
        assert!(err.to_string().contains("exited unexpectedly"));
    }

    #[tokio::test]
    async fn run_supervised_loop_applies_backoff_after_failed_tick() {
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(std::future::pending());
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let tick_times = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tick_times_for_loop = tick_times.clone();
        let mut shutdown_tx = Some(shutdown_tx);

        run_supervised_loop(
            tasks,
            delay_interval(Duration::from_millis(25)),
            async move {
                let _ = shutdown_rx.await;
            },
            move || {
                let mut times = tick_times_for_loop.lock().unwrap();
                times.push(tokio::time::Instant::now());
                let count = times.len();
                drop(times);
                if count == 3 {
                    let _ = shutdown_tx.take().expect("shutdown sender").send(());
                }
                async move {
                    if count == 1 {
                        Some(Duration::from_millis(50))
                    } else {
                        None
                    }
                }
            },
        )
        .await
        .expect("supervised loop should shut down cleanly");

        let times = tick_times.lock().unwrap();
        assert_eq!(times.len(), 3);
        assert!(
            times[1].duration_since(times[0]) >= Duration::from_millis(45),
            "backoff delay should hold off tick 2 after a failed tick"
        );
        assert!(
            times[2].duration_since(times[1]) >= Duration::from_millis(20),
            "ticker.reset() should preserve the normal cadence after backoff recovery"
        );
    }

    #[test]
    fn rest_ingest_max_pages_scales_with_limit_and_caps_at_25() {
        assert_eq!(rest_ingest_max_pages(100), 5);
        assert_eq!(rest_ingest_max_pages(50), 10);
        assert_eq!(rest_ingest_max_pages(25), 20);
        assert_eq!(rest_ingest_max_pages(20), 25);
        assert_eq!(rest_ingest_max_pages(1), 25);
        assert_eq!(rest_ingest_max_pages(0), 25);
    }

    #[test]
    fn rest_ingest_continuation_tracks_minimum_cursor_ceiling() {
        let mut cont = RestIngestContinuation::default();
        cont.record_cursor_ceiling((112, "a".into()));
        assert_eq!(cont.safe_cursor_ceiling, Some((112, "a".into())));
        cont.record_cursor_ceiling((110, "b".into()));
        assert_eq!(cont.safe_cursor_ceiling, Some((110, "b".into())));
        cont.record_cursor_ceiling((115, "c".into()));
        assert_eq!(cont.safe_cursor_ceiling, Some((110, "b".into())));
    }
}
