// These tests hold a process-wide serialization Mutex across `.await` on
// purpose: it keeps DB-touching tests from racing on the shared database. The
// guard is a plain marker lock (no data), so holding it across await is safe.
#![allow(clippy::await_holding_lock)]

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use diesel::connection::SimpleConnection;
use diesel::r2d2::{ConnectionManager, Pool};
use diesel::Connection;
use diesel::PgConnection;
use diesel::RunQueryDsl;
use divine_atbridge::config::BridgeConfig;
use divine_atbridge::funnelcake_rest::FunnelcakeRestClient;
use divine_atbridge::health::{RuntimeComponent, RuntimeHealthState};
use divine_atbridge::nostr_consumer::{NostrConsumer, RelayConnection};
use divine_atbridge::pipeline::{
    AccountLink, AccountStore, AssetManifestRecord, BlobFetcher, BlobUploader, BridgePipeline,
    PdsPublisher, PublishedRecord, RecordMapping, RecordStore,
};
use divine_atbridge::publisher::SessionProvider;
use divine_atbridge::run_bridge_session;
use divine_atbridge::runtime::{
    enqueue_live_event, run_publish_worker_once, run_publish_worker_once_with_heartbeat,
    run_rest_ingest_once, run_rest_ingest_once_with_continuation, run_service_with_pool_until,
    run_service_with_state, DbAccountStore, DbRecordStore, DbSessionProvider,
    RestIngestContinuation, SharedConnection, WorkerRunResult,
};
use divine_bridge_db::models::NewPublishJob;
use divine_bridge_db::{
    claim_next_live_job, enqueue_publish_job, get_ingest_offset, get_publish_job,
    get_record_mapping,
};
use divine_bridge_types::{BlobRef, NostrEvent, RecordStatus};
use secp256k1::rand::rngs::OsRng;
use secp256k1::{Keypair, Secp256k1};
use serde_json::json;
use sha2::{Digest, Sha256};

fn make_signed_event_with_keypair(
    keypair: &Keypair,
    kind: u64,
    created_at: i64,
    content: &str,
    tags: Vec<Vec<String>>,
) -> NostrEvent {
    let secp = Secp256k1::new();
    let (xonly, _) = keypair.x_only_public_key();
    let pubkey_hex = hex::encode(xonly.serialize());

    let canonical = json!([0, pubkey_hex, created_at, kind, tags, content]);
    let canonical_bytes = serde_json::to_string(&canonical).unwrap();
    let mut hasher = Sha256::new();
    hasher.update(canonical_bytes.as_bytes());
    let id_bytes: [u8; 32] = hasher.finalize().into();
    let id_hex = hex::encode(id_bytes);

    let msg = secp256k1::Message::from_digest(id_bytes);
    let sig = secp.sign_schnorr(&msg, keypair);
    let sig_hex = hex::encode(sig.serialize());

    NostrEvent {
        id: id_hex,
        pubkey: pubkey_hex,
        created_at,
        kind,
        tags,
        content: content.to_string(),
        sig: sig_hex,
    }
}

fn make_profile_event(keypair: &Keypair, created_at: i64, display_name: &str) -> NostrEvent {
    make_signed_event_with_keypair(
        keypair,
        0,
        created_at,
        &json!({
            "display_name": display_name,
            "about": "runtime resilience test"
        })
        .to_string(),
        vec![],
    )
}

fn make_video_event(keypair: &Keypair, created_at: i64, url: &str, sha256: &str) -> NostrEvent {
    make_signed_event_with_keypair(
        keypair,
        34235,
        created_at,
        "crash recovery video",
        vec![
            vec!["title".into(), "Crash Recovery".into()],
            vec!["url".into(), url.into()],
            vec!["x".into(), sha256.into()],
        ],
    )
}

fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://divine:divine_dev@[::1]:5432/divine_bridge".to_string())
}

fn execute_batch(conn: &mut PgConnection, sql: &str) {
    conn.batch_execute(sql).unwrap();
}

fn reset_database(database_url: &str) {
    let expected_db = common::assert_disposable_local_test_database(database_url);
    let mut conn =
        PgConnection::establish(database_url).expect("test database should be reachable");
    common::assert_connected_test_database(&mut conn, &expected_db);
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
        include_str!("../../../migrations/006_account_pds_session/up.sql"),
    );
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/008_publish_job_reserved_rkey/up.sql"),
    );
    execute_batch(
        &mut conn,
        include_str!("../../../migrations/009_publish_job_ineligible_state/up.sql"),
    );
}

fn test_db_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn shared_connection(database_url: &str) -> SharedConnection {
    Pool::builder()
        .max_size(4)
        .min_idle(Some(0))
        .build(ConnectionManager::<PgConnection>::new(database_url))
        .expect("test database pool should build")
}

fn insert_ready_account(conn: &mut PgConnection, nostr_pubkey: &str, did: &str, handle: &str) {
    diesel::sql_query(format!(
        "INSERT INTO account_links (
            nostr_pubkey, did, handle, crosspost_enabled, signing_key_id,
            plc_rotation_key_ref, provisioning_state, provisioning_error,
            publish_backfill_state, publish_backfill_started_at,
            publish_backfill_completed_at, publish_backfill_error,
            disabled_at
        ) VALUES (
            '{nostr_pubkey}', '{did}', '{handle}', TRUE, 'signing-{nostr_pubkey}',
            'rotation-{nostr_pubkey}', 'ready', NULL, 'not_started', NULL, NULL, NULL, NULL
        )"
    ))
    .execute(conn)
    .expect("account should insert");
}

fn build_runtime_pipeline(
    connection: SharedConnection,
    publisher: FlakyPublisher,
) -> BridgePipeline<DbAccountStore, DbRecordStore, NoopBlobFetcher, NoopBlobUploader, FlakyPublisher>
{
    BridgePipeline::new(
        DbAccountStore::new(connection.clone()),
        DbRecordStore::new(connection),
        NoopBlobFetcher,
        NoopBlobUploader,
        publisher,
    )
}

struct MockConnection {
    outgoing: Vec<String>,
    incoming: VecDeque<String>,
}

impl MockConnection {
    fn new(messages: Vec<String>) -> Self {
        Self {
            outgoing: Vec::new(),
            incoming: VecDeque::from(messages),
        }
    }
}

#[async_trait]
impl RelayConnection for MockConnection {
    async fn send(&mut self, msg: String) -> Result<()> {
        self.outgoing.push(msg);
        Ok(())
    }

    async fn recv(&mut self) -> Result<Option<String>> {
        Ok(self.incoming.pop_front())
    }

    async fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

struct StaticAccountStore {
    link: AccountLink,
}

#[async_trait]
impl AccountStore for StaticAccountStore {
    async fn get_account_link(&self, nostr_pubkey: &str) -> Result<Option<AccountLink>> {
        if nostr_pubkey == self.link.nostr_pubkey {
            Ok(Some(self.link.clone()))
        } else {
            Ok(None)
        }
    }
}

#[derive(Default)]
struct TrackingRecordStore {
    mappings: Mutex<Vec<RecordMapping>>,
    statuses: Mutex<Vec<(String, RecordStatus)>>,
}

#[async_trait]
impl RecordStore for TrackingRecordStore {
    async fn is_event_processed(&self, _event_id: &str) -> Result<bool> {
        Ok(false)
    }

    async fn save_record_mapping(&self, mapping: RecordMapping) -> Result<()> {
        self.mappings.lock().unwrap().push(mapping);
        Ok(())
    }

    async fn get_mapping_by_nostr_id(&self, event_id: &str) -> Result<Option<RecordMapping>> {
        Ok(self
            .mappings
            .lock()
            .unwrap()
            .iter()
            .find(|mapping| mapping.nostr_event_id == event_id)
            .cloned())
    }

    async fn mark_deleted(&self, _event_id: &str) -> Result<()> {
        Ok(())
    }

    async fn update_record_mapping_status(
        &self,
        event_id: &str,
        _cid: Option<&str>,
        status: RecordStatus,
    ) -> Result<()> {
        self.statuses
            .lock()
            .unwrap()
            .push((event_id.to_string(), status));
        Ok(())
    }
}

struct NoopBlobFetcher;

#[async_trait]
impl BlobFetcher for NoopBlobFetcher {
    async fn fetch_blob(&self, _url: &str) -> Result<(Vec<u8>, String)> {
        Ok((vec![], "application/octet-stream".to_string()))
    }
}

struct NoopBlobUploader;

#[async_trait]
impl BlobUploader for NoopBlobUploader {
    async fn upload_blob(&self, _data: &[u8], _mime_type: &str) -> Result<BlobRef> {
        Ok(BlobRef::new(
            "bafkqaaa".to_string(),
            "application/octet-stream".to_string(),
            0,
        ))
    }
}

struct CountingVideoFetcher {
    data: Vec<u8>,
    calls: Arc<Mutex<usize>>,
}

#[async_trait]
impl BlobFetcher for CountingVideoFetcher {
    async fn fetch_blob(&self, _url: &str) -> Result<(Vec<u8>, String)> {
        *self.calls.lock().unwrap() += 1;
        Ok((self.data.clone(), "video/mp4".to_string()))
    }
}

struct ChangingBlobUploader {
    calls: Arc<Mutex<usize>>,
}

#[async_trait]
impl BlobUploader for ChangingBlobUploader {
    async fn upload_blob(&self, data: &[u8], mime_type: &str) -> Result<BlobRef> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        Ok(BlobRef::new(
            format!("bafy-video-attempt-{calls}"),
            mime_type.to_string(),
            data.len() as u64,
        ))
    }
}

#[derive(Default)]
struct CommitThenLoseResponsePublisher {
    committed: Mutex<Option<(String, serde_json::Value)>>,
    calls: Mutex<usize>,
}

#[async_trait]
impl PdsPublisher for CommitThenLoseResponsePublisher {
    async fn create_record(
        &self,
        _did: &str,
        _collection: &str,
        _record: &serde_json::Value,
    ) -> Result<String> {
        Err(anyhow!("reserved create path required"))
    }

    async fn create_record_at_rkey_with_meta(
        &self,
        did: &str,
        collection: &str,
        rkey: &str,
        record: &serde_json::Value,
    ) -> Result<PublishedRecord> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        let uri = format!("at://{did}/{collection}/{rkey}");
        let mut committed = self.committed.lock().unwrap();
        match committed.as_ref() {
            None => {
                *committed = Some((uri, record.clone()));
                Err(anyhow!("synthetic lost response after PDS commit"))
            }
            Some((stored_uri, stored_record)) => {
                if stored_record != record {
                    return Err(anyhow!("REMOTE_RECORD_DIVERGED"));
                }
                Ok(PublishedRecord {
                    at_uri: stored_uri.clone(),
                    rkey: rkey.to_string(),
                    cid: Some("bafy-recovered-record".to_string()),
                })
            }
        }
    }

    async fn put_record(
        &self,
        _did: &str,
        _collection: &str,
        _rkey: &str,
        _record: &serde_json::Value,
    ) -> Result<String> {
        Err(anyhow!("profile path not used"))
    }

    async fn delete_record(&self, _did: &str, _collection: &str, _rkey: &str) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct FlakyPublisher {
    fail_first_write: Mutex<bool>,
    published: Mutex<Vec<String>>,
}

#[async_trait]
impl PdsPublisher for FlakyPublisher {
    async fn create_record(
        &self,
        _did: &str,
        _collection: &str,
        _record: &serde_json::Value,
    ) -> Result<String> {
        Err(anyhow!("video publish path not used in this test"))
    }

    async fn put_record(
        &self,
        did: &str,
        collection: &str,
        rkey: &str,
        _record: &serde_json::Value,
    ) -> Result<String> {
        if *self.fail_first_write.lock().unwrap() {
            *self.fail_first_write.lock().unwrap() = false;
            return Err(anyhow!("synthetic PDS failure"));
        }

        self.published.lock().unwrap().push(rkey.to_string());
        Ok(format!("at://{did}/{collection}/{rkey}"))
    }

    async fn put_record_with_meta(
        &self,
        did: &str,
        collection: &str,
        rkey: &str,
        record: &serde_json::Value,
    ) -> Result<PublishedRecord> {
        Ok(PublishedRecord {
            at_uri: self.put_record(did, collection, rkey, record).await?,
            rkey: rkey.to_string(),
            cid: Some("bafyrecord".to_string()),
        })
    }

    async fn delete_record(&self, _did: &str, _collection: &str, _rkey: &str) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn run_bridge_session_skips_malformed_frame_and_processes_later_event() {
    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let event = make_profile_event(&keypair, 1_700_000_010, "Recovered Profile");
    let account_link = AccountLink {
        nostr_pubkey: event.pubkey.clone(),
        did: "did:plc:test".to_string(),
        opted_in: true,
    };

    let record_store = TrackingRecordStore::default();
    let publisher = FlakyPublisher {
        fail_first_write: Mutex::new(false),
        published: Mutex::new(vec![]),
    };
    let pipeline = BridgePipeline::new(
        StaticAccountStore { link: account_link },
        record_store,
        NoopBlobFetcher,
        NoopBlobUploader,
        publisher,
    );
    let mut consumer = NostrConsumer::new("wss://relay.example".to_string());
    let mut connection = MockConnection::new(vec![
        "not-json".to_string(),
        json!(["EVENT", "sub-1", event]).to_string(),
    ]);

    let result = run_bridge_session(&mut consumer, &mut connection, &pipeline).await;

    assert!(result.is_ok(), "malformed frame should be skipped");
    assert_eq!(consumer.last_seen_timestamp, Some(1_700_000_010));
}

#[tokio::test]
async fn run_bridge_session_continues_after_processing_error() {
    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let first_event = make_profile_event(&keypair, 1_700_000_020, "First Profile");
    let second_event = make_profile_event(&keypair, 1_700_000_021, "Second Profile");
    let account_link = AccountLink {
        nostr_pubkey: first_event.pubkey.clone(),
        did: "did:plc:test".to_string(),
        opted_in: true,
    };

    let publisher = FlakyPublisher {
        fail_first_write: Mutex::new(true),
        published: Mutex::new(vec![]),
    };
    let pipeline = BridgePipeline::new(
        StaticAccountStore { link: account_link },
        TrackingRecordStore::default(),
        NoopBlobFetcher,
        NoopBlobUploader,
        publisher,
    );
    let mut consumer = NostrConsumer::new("wss://relay.example".to_string());
    let mut connection = MockConnection::new(vec![
        json!(["EVENT", "sub-1", first_event]).to_string(),
        json!(["EVENT", "sub-1", second_event]).to_string(),
    ]);

    let result = run_bridge_session(&mut consumer, &mut connection, &pipeline).await;

    assert!(
        result.is_ok(),
        "processing failure should not terminate the session"
    );
    assert_eq!(consumer.last_seen_timestamp, Some(1_700_000_021));
}

#[tokio::test]
async fn runtime_scheduler_persists_cursor_after_enqueue_before_publish_completion() {
    let _guard = test_db_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);
    let connection = shared_connection(&database_url);

    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let event = make_profile_event(&keypair, 1_700_100_010, "Queued Before Failure");
    {
        let mut conn = connection.get().unwrap();
        insert_ready_account(
            &mut conn,
            &event.pubkey,
            "did:plc:runtime-cursor",
            "runtime-cursor.divine.video",
        );
    }

    let pipeline = build_runtime_pipeline(
        connection.clone(),
        FlakyPublisher {
            fail_first_write: Mutex::new(true),
            published: Mutex::new(vec![]),
        },
    );

    enqueue_live_event(&connection, "runtime-test", &pipeline, &event)
        .await
        .expect("ingest should persist the queued job");

    {
        let mut conn = connection.get().unwrap();
        let offset = get_ingest_offset(&mut conn, "runtime-test")
            .expect("cursor lookup should succeed")
            .expect("cursor should exist after enqueue");
        assert_eq!(offset.last_event_id, event.id);
        assert_eq!(offset.last_created_at.timestamp(), event.created_at);

        let job = get_publish_job(&mut conn, &event.id)
            .expect("job lookup should succeed")
            .expect("job should be queued");
        assert_eq!(job.state, "pending");
    }

    let result = run_publish_worker_once(
        &connection,
        &pipeline,
        divine_bridge_types::PublishJobSource::Live,
        "runtime-live-worker",
    )
    .await
    .expect("worker iteration should finish");

    assert!(matches!(
        result,
        WorkerRunResult::Failed { ref nostr_event_id, .. } if nostr_event_id == &event.id
    ));

    let mut conn = connection.get().unwrap();
    let job = get_publish_job(&mut conn, &event.id)
        .expect("job lookup should succeed")
        .expect("job should still exist");
    assert_eq!(job.state, "failed");
    let offset = get_ingest_offset(&mut conn, "runtime-test")
        .expect("cursor lookup should succeed")
        .expect("cursor should remain persisted");
    assert_eq!(offset.last_event_id, event.id);
}

#[tokio::test]
async fn runtime_scheduler_runs_live_lane_without_waiting_for_backfill() {
    let _guard = test_db_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);
    let connection = shared_connection(&database_url);

    let secp = Secp256k1::new();
    let live_keypair = Keypair::new(&secp, &mut OsRng);
    let backfill_keypair = Keypair::new(&secp, &mut OsRng);
    let live_event = make_profile_event(&live_keypair, 1_700_100_020, "Live Lane");
    let backfill_event = make_profile_event(&backfill_keypair, 1_700_099_000, "Backfill Lane");

    {
        let mut conn = connection.get().unwrap();
        insert_ready_account(
            &mut conn,
            &live_event.pubkey,
            "did:plc:runtime-live",
            "runtime-live.divine.video",
        );
        insert_ready_account(
            &mut conn,
            &backfill_event.pubkey,
            "did:plc:runtime-backfill",
            "runtime-backfill.divine.video",
        );
        enqueue_publish_job(
            &mut conn,
            &NewPublishJob {
                nostr_event_id: &backfill_event.id,
                nostr_pubkey: &backfill_event.pubkey,
                event_created_at: Utc
                    .timestamp_opt(backfill_event.created_at, 0)
                    .single()
                    .expect("backfill timestamp should be valid"),
                event_payload: serde_json::to_value(&backfill_event)
                    .expect("backfill event should serialize"),
                job_source: divine_bridge_types::PublishJobSource::Backfill.as_str(),
                state: "pending",
            },
        )
        .expect("backfill job should enqueue");
    }

    let pipeline = build_runtime_pipeline(
        connection.clone(),
        FlakyPublisher {
            fail_first_write: Mutex::new(false),
            published: Mutex::new(vec![]),
        },
    );

    enqueue_live_event(&connection, "runtime-test", &pipeline, &live_event)
        .await
        .expect("live event should enqueue");

    let live_result = run_publish_worker_once(
        &connection,
        &pipeline,
        divine_bridge_types::PublishJobSource::Live,
        "runtime-live-worker",
    )
    .await
    .expect("live worker should finish");
    assert!(matches!(
        live_result,
        WorkerRunResult::Completed { ref nostr_event_id } if nostr_event_id == &live_event.id
    ));

    {
        let mut conn = connection.get().unwrap();
        let live_job = get_publish_job(&mut conn, &live_event.id)
            .expect("live job lookup should succeed")
            .expect("live job should exist");
        let backfill_job = get_publish_job(&mut conn, &backfill_event.id)
            .expect("backfill job lookup should succeed")
            .expect("backfill job should exist");
        assert_eq!(live_job.state, "published");
        assert_eq!(backfill_job.state, "pending");
        assert!(get_record_mapping(&mut conn, &live_event.id)
            .expect("live mapping lookup should succeed")
            .is_some());
        assert!(get_record_mapping(&mut conn, &backfill_event.id)
            .expect("backfill mapping lookup should succeed")
            .is_none());
    }

    let backfill_result = run_publish_worker_once(
        &connection,
        &pipeline,
        divine_bridge_types::PublishJobSource::Backfill,
        "runtime-backfill-worker",
    )
    .await
    .expect("backfill worker should finish");
    assert!(matches!(
        backfill_result,
        WorkerRunResult::Completed { ref nostr_event_id } if nostr_event_id == &backfill_event.id
    ));

    let mut conn = connection.get().unwrap();
    let backfill_job = get_publish_job(&mut conn, &backfill_event.id)
        .expect("backfill job lookup should succeed")
        .expect("backfill job should still exist");
    assert_eq!(backfill_job.state, "published");
    assert!(get_record_mapping(&mut conn, &backfill_event.id)
        .expect("backfill mapping lookup should succeed")
        .is_some());
}

#[tokio::test]
async fn runtime_scheduler_reclaims_expired_worker_leases() {
    let _guard = test_db_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);
    let connection = shared_connection(&database_url);

    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let event = make_profile_event(&keypair, 1_700_100_030, "Lease Recovery");

    {
        let mut conn = connection.get().unwrap();
        insert_ready_account(
            &mut conn,
            &event.pubkey,
            "did:plc:runtime-lease",
            "runtime-lease.divine.video",
        );
        enqueue_publish_job(
            &mut conn,
            &NewPublishJob {
                nostr_event_id: &event.id,
                nostr_pubkey: &event.pubkey,
                event_created_at: Utc
                    .timestamp_opt(event.created_at, 0)
                    .single()
                    .expect("lease timestamp should be valid"),
                event_payload: serde_json::to_value(&event).expect("event should serialize"),
                job_source: divine_bridge_types::PublishJobSource::Live.as_str(),
                state: "pending",
            },
        )
        .expect("job should enqueue");
        claim_next_live_job(
            &mut conn,
            "dead-worker",
            Utc::now() + chrono::Duration::minutes(5),
        )
        .expect("dead worker claim should work")
        .expect("job should be claimable");
        diesel::sql_query(format!(
            "UPDATE publish_jobs
             SET lease_expires_at = NOW() - INTERVAL '1 second'
             WHERE nostr_event_id = '{}'",
            event.id
        ))
        .execute(&mut *conn)
        .expect("job lease should be forced expired");
    }

    let pipeline = build_runtime_pipeline(
        connection.clone(),
        FlakyPublisher {
            fail_first_write: Mutex::new(false),
            published: Mutex::new(vec![]),
        },
    );

    let result = run_publish_worker_once(
        &connection,
        &pipeline,
        divine_bridge_types::PublishJobSource::Live,
        "runtime-live-worker",
    )
    .await
    .expect("worker should reclaim the expired lease");

    assert!(matches!(
        result,
        WorkerRunResult::Completed { ref nostr_event_id } if nostr_event_id == &event.id
    ));

    let mut conn = connection.get().unwrap();
    let job = get_publish_job(&mut conn, &event.id)
        .expect("job lookup should succeed")
        .expect("job should still exist");
    assert_eq!(job.state, "published");
}

#[tokio::test]
async fn publish_worker_marks_pipeline_skip_as_ineligible() {
    let _guard = test_db_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);
    let connection = shared_connection(&database_url);

    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let event = make_profile_event(&keypair, 1_700_100_030, "Skipped Profile");
    {
        let mut conn = connection.get().unwrap();
        enqueue_publish_job(
            &mut conn,
            &NewPublishJob {
                nostr_event_id: &event.id,
                nostr_pubkey: &event.pubkey,
                event_created_at: Utc
                    .timestamp_opt(event.created_at, 0)
                    .single()
                    .expect("event timestamp should be valid"),
                event_payload: serde_json::to_value(&event).expect("event should serialize"),
                job_source: divine_bridge_types::PublishJobSource::Live.as_str(),
                state: "pending",
            },
        )
        .expect("job should enqueue");
    }

    let pipeline = BridgePipeline::new(
        StaticAccountStore {
            link: AccountLink {
                nostr_pubkey: event.pubkey.clone(),
                did: "did:plc:skip".to_string(),
                opted_in: false,
            },
        },
        TrackingRecordStore::default(),
        NoopBlobFetcher,
        NoopBlobUploader,
        FlakyPublisher::default(),
    );

    let result = run_publish_worker_once(
        &connection,
        &pipeline,
        divine_bridge_types::PublishJobSource::Live,
        "runtime-live-worker",
    )
    .await
    .expect("worker should complete the skipped job");
    assert!(matches!(
        result,
        WorkerRunResult::Completed { ref nostr_event_id } if nostr_event_id == &event.id
    ));

    let mut conn = connection.get().unwrap();
    let job = get_publish_job(&mut conn, &event.id)
        .expect("job lookup should succeed")
        .expect("job should still exist");
    assert_eq!(job.state, "ineligible");
    assert_eq!(job.error.as_deref(), Some("user has not opted in"));
    assert!(job.completed_at.is_some());
}

#[tokio::test]
async fn publish_worker_marks_already_processed_skip_as_published() {
    let _guard = test_db_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);
    let connection = shared_connection(&database_url);

    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let event = make_profile_event(&keypair, 1_700_100_031, "Already Processed Profile");
    {
        let mut conn = connection.get().unwrap();
        enqueue_publish_job(
            &mut conn,
            &NewPublishJob {
                nostr_event_id: &event.id,
                nostr_pubkey: &event.pubkey,
                event_created_at: Utc
                    .timestamp_opt(event.created_at, 0)
                    .single()
                    .expect("event timestamp should be valid"),
                event_payload: serde_json::to_value(&event).expect("event should serialize"),
                job_source: divine_bridge_types::PublishJobSource::Live.as_str(),
                state: "pending",
            },
        )
        .expect("job should enqueue");
    }

    let pipeline = BridgePipeline::new(
        StaticAccountStore {
            link: AccountLink {
                nostr_pubkey: event.pubkey.clone(),
                did: "did:plc:already".to_string(),
                opted_in: true,
            },
        },
        TrackingRecordStore {
            mappings: Mutex::new(vec![RecordMapping {
                nostr_event_id: event.id.clone(),
                at_uri: "at://did:plc:already/app.bsky.feed.post/rkey".to_string(),
                did: "did:plc:already".to_string(),
                collection: "app.bsky.feed.post".to_string(),
                rkey: "rkey".to_string(),
                deleted: false,
            }]),
            statuses: Mutex::new(vec![]),
        },
        NoopBlobFetcher,
        NoopBlobUploader,
        FlakyPublisher::default(),
    );

    let result = run_publish_worker_once(
        &connection,
        &pipeline,
        divine_bridge_types::PublishJobSource::Live,
        "runtime-live-worker",
    )
    .await
    .expect("worker should complete the replay no-op");
    assert!(matches!(
        result,
        WorkerRunResult::Completed { ref nostr_event_id } if nostr_event_id == &event.id
    ));

    let mut conn = connection.get().unwrap();
    let job = get_publish_job(&mut conn, &event.id)
        .expect("job lookup should succeed")
        .expect("job should still exist");
    assert_eq!(job.state, "published");
    assert!(job.error.is_none());
}

#[tokio::test]
async fn pds_commit_then_lost_response_reuses_prepared_record_without_duplicate_media() {
    let _guard = test_db_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);
    let connection = shared_connection(&database_url);

    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let video = b"prepared-record-crash-video".to_vec();
    let sha256 = hex::encode(Sha256::digest(&video));
    let event = make_video_event(
        &keypair,
        1_700_100_040,
        "https://blossom.example/crash.mp4",
        &sha256,
    );
    {
        let mut conn = connection.get().unwrap();
        insert_ready_account(
            &mut conn,
            &event.pubkey,
            "did:plc:runtime-crash",
            "runtime-crash.divine.video",
        );
    }

    let fetch_calls = Arc::new(Mutex::new(0));
    let upload_calls = Arc::new(Mutex::new(0));
    let pipeline = BridgePipeline::new(
        DbAccountStore::new(connection.clone()),
        DbRecordStore::new(connection.clone()),
        CountingVideoFetcher {
            data: video,
            calls: Arc::clone(&fetch_calls),
        },
        ChangingBlobUploader {
            calls: Arc::clone(&upload_calls),
        },
        CommitThenLoseResponsePublisher::default(),
    );

    enqueue_live_event(&connection, "runtime-crash-test", &pipeline, &event)
        .await
        .expect("video should enqueue");

    let first = run_publish_worker_once(
        &connection,
        &pipeline,
        divine_bridge_types::PublishJobSource::Live,
        "crash-worker-1",
    )
    .await
    .expect("first attempt should be recorded as failed");
    assert!(matches!(first, WorkerRunResult::Failed { .. }));

    let (reserved_rkey, prepared_record) = {
        let mut conn = connection.get().unwrap();
        let job = get_publish_job(&mut conn, &event.id)
            .expect("job lookup should work")
            .expect("job should exist");
        diesel::sql_query(format!(
            "UPDATE publish_jobs
             SET lease_expires_at = NOW() - INTERVAL '1 second'
             WHERE nostr_event_id = '{}'",
            event.id
        ))
        .execute(&mut *conn)
        .expect("retry lease should be made ready");
        (
            job.reserved_rkey
                .expect("rkey must be durable before create"),
            job.prepared_record
                .expect("record must be durable before create"),
        )
    };

    let second = run_publish_worker_once(
        &connection,
        &pipeline,
        divine_bridge_types::PublishJobSource::Live,
        "crash-worker-2",
    )
    .await
    .expect("retry should recover the committed record");
    assert!(matches!(second, WorkerRunResult::Completed { .. }));
    assert_eq!(*fetch_calls.lock().unwrap(), 1, "retry must not refetch");
    assert_eq!(*upload_calls.lock().unwrap(), 1, "retry must not reupload");

    let mut conn = connection.get().unwrap();
    let completed = get_publish_job(&mut conn, &event.id)
        .expect("job lookup should work")
        .expect("job should exist");
    assert_eq!(
        completed.reserved_rkey.as_deref(),
        Some(reserved_rkey.as_str())
    );
    assert_eq!(completed.prepared_record, Some(prepared_record));
    assert_eq!(completed.state, "published");
    let mapping = get_record_mapping(&mut conn, &event.id)
        .expect("mapping lookup should work")
        .expect("recovery must persist mapping");
    assert_eq!(mapping.rkey, reserved_rkey);
}

#[derive(diesel::QueryableByName)]
struct BackendPidRow {
    #[diesel(sql_type = diesel::sql_types::Int4)]
    pid: i32,
}

#[derive(diesel::QueryableByName)]
struct TerminateBackendRow {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    terminated: bool,
}

#[test]
fn disposable_local_test_database_guard_rejects_non_local_and_non_test_targets() {
    assert_eq!(
        common::validate_disposable_local_test_database_url(
            "postgres://127.0.0.1:5432/divine_bridge"
        ),
        Ok("divine_bridge".to_string())
    );
    assert_eq!(
        common::validate_disposable_local_test_database_url("postgres://[::1]:5432/divine_bridge"),
        Ok("divine_bridge".to_string())
    );
    assert_eq!(
        common::validate_disposable_local_test_database_url(
            "postgresql://localhost:5432/atbridge_local_test"
        ),
        Ok("atbridge_local_test".to_string())
    );

    for rejected in [
        "postgres://10.0.0.5:5432/divine_bridge",
        "postgres://db.example.com:5432/divine_bridge",
        "postgres://127.0.0.1:5432/divine_bridge?host=prod.internal",
        "postgres://127.0.0.1:5432/divine_bridge?hostaddr=10.0.0.5",
        "postgres://127.0.0.1:5432/divine_bridge?service=prod",
        "postgres://127.0.0.1:5432/divine_bridge?dbname=production",
        "postgres://127.0.0.1:5432/production",
        "postgres://127.0.0.1:5432/divine_staging",
        "postgres://127.0.0.1:5432/keycast",
        "postgres://127.0.0.1:5432/postgres",
    ] {
        assert!(
            common::validate_disposable_local_test_database_url(rejected).is_err(),
            "expected test DB guard to reject {rejected}"
        );
    }
}

#[tokio::test]
async fn pooled_runtime_recovers_after_postgres_backend_termination() {
    let _guard = test_db_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = test_database_url();
    let expected_db = common::assert_disposable_local_test_database(&database_url);
    reset_database(&database_url);

    // Single-slot pool guarantees the next checkout hits the terminated backend
    // and must transparently discard and reconnect it.
    let pool: SharedConnection = Pool::builder()
        .max_size(1)
        .min_idle(Some(0))
        .build(ConnectionManager::<PgConnection>::new(&database_url))
        .expect("single-slot test pool should build");

    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let event = make_video_event(
        &keypair,
        1_700_200_010,
        "https://blossom.example/reconnect.mp4",
        &"a".repeat(64),
    );
    let did = "did:plc:reconnect-test";

    let pid = {
        let mut conn = pool.get().expect("initial checkout should succeed");
        insert_ready_account(&mut conn, &event.pubkey, did, "reconnect.divine.video");
        diesel::sql_query("SELECT pg_backend_pid() AS pid")
            .get_result::<BackendPidRow>(&mut conn)
            .expect("backend pid lookup should succeed")
            .pid
    };

    // Simulate a Cloud SQL restart / network drop by terminating only this test
    // pool's backend in the verified local test database, waiting up to 5s for
    // backend exit and asserting Postgres reports terminated = true.
    {
        let mut admin =
            PgConnection::establish(&database_url).expect("admin connection should succeed");
        common::assert_connected_test_database(&mut admin, &expected_db);
        let row = diesel::sql_query(
            "SELECT pg_terminate_backend(pid, 5000) AS terminated
             FROM pg_stat_activity
             WHERE pid = $1
               AND datname = current_database()
               AND pid <> pg_backend_pid()",
        )
        .bind::<diesel::sql_types::Int4, _>(pid)
        .get_result::<TerminateBackendRow>(&mut admin)
        .expect("test backend PID should be active in the local test database");
        assert!(
            row.terminated,
            "expected test backend PID {pid} to terminate before reconnection check"
        );
    }

    let account_store = DbAccountStore::new(pool.clone());
    let link = account_store
        .get_account_link(&event.pubkey)
        .await
        .expect("pooled account lookup should reconnect after backend termination")
        .expect("linked account should be found");
    assert_eq!(link.did, did);

    let reconnected_pid = {
        let mut conn = pool
            .get()
            .expect("reconnected pool checkout should succeed");
        diesel::sql_query("SELECT pg_backend_pid() AS pid")
            .get_result::<BackendPidRow>(&mut conn)
            .expect("reconnected backend pid lookup should succeed")
            .pid
    };
    assert_ne!(
        reconnected_pid, pid,
        "reconnected single-slot pool should use a new Postgres backend PID"
    );

    let session_provider = DbSessionProvider::new(pool.clone());
    session_provider
        .store_session(did, "access-jwt-1", "refresh-jwt-1")
        .await
        .expect("pooled session write should succeed");
    assert_eq!(
        session_provider
            .access_token(did)
            .await
            .expect("access token lookup should succeed")
            .as_deref(),
        Some("access-jwt-1")
    );
    assert_eq!(
        session_provider
            .refresh_token(did)
            .await
            .expect("refresh token lookup should succeed")
            .as_deref(),
        Some("refresh-jwt-1")
    );

    let record_store = DbRecordStore::new(pool.clone());
    record_store
        .save_asset_manifest(AssetManifestRecord {
            source_sha256: "b".repeat(64),
            blossom_url: Some("https://blossom.example/reconnect.mp4".to_string()),
            at_blob_cid: "bafkreireconnect".to_string(),
            mime: "video/mp4".to_string(),
            bytes: 1234,
            is_derivative: false,
        })
        .await
        .expect("pooled asset manifest write should succeed");
    record_store
        .save_record_mapping(RecordMapping {
            nostr_event_id: "evt-status-check".to_string(),
            at_uri: format!("at://{did}/app.bsky.feed.post/statusrkey"),
            did: did.to_string(),
            collection: "app.bsky.feed.post".to_string(),
            rkey: "statusrkey".to_string(),
            deleted: false,
        })
        .await
        .expect("pooled record mapping write should succeed");
    record_store
        .update_record_mapping_status(
            "evt-status-check",
            Some("bafy-cid-1"),
            RecordStatus::Published,
        )
        .await
        .expect("pooled status update should succeed");

    let mut server = mockito::Server::new_async().await;
    let seed_event = make_video_event(
        &keypair,
        1_700_200_000,
        "https://blossom.example/seed.mp4",
        &"c".repeat(64),
    );
    let _cold_start_mock = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "videos": [{ "event": seed_event }],
                "next_cursor": null,
                "has_more": false
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _live_mock = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "videos": [{ "event": event }],
                "next_cursor": null,
                "has_more": false
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let rest = FunnelcakeRestClient::new(server.url());
    let pipeline = build_runtime_pipeline(pool.clone(), FlakyPublisher::default());

    let seeded = run_rest_ingest_once(&rest, &pool, "reconnect-source", &pipeline, &[34235], 50, 1)
        .await
        .expect("cold start REST ingest should seed cursor");
    assert!(seeded.cold_start_seeded);
    assert_eq!(seeded.processed, 0);

    let ingested =
        run_rest_ingest_once(&rest, &pool, "reconnect-source", &pipeline, &[34235], 50, 1)
            .await
            .expect("second REST ingest should enqueue new event");
    assert!(!ingested.cold_start_seeded);
    assert_eq!(ingested.processed, 1);

    // Enqueue an unlinked author's event to cover QueueDecision::Skip while advancing the cursor.
    let unlinked_keypair = Keypair::new(&secp, &mut OsRng);
    let skipped_event = make_video_event(
        &unlinked_keypair,
        1_700_200_020,
        "https://blossom.example/skipped.mp4",
        &"d".repeat(64),
    );
    enqueue_live_event(&pool, "reconnect-source", &pipeline, &skipped_event)
        .await
        .expect("skipped event should still advance cursor");

    let mut conn = pool
        .get()
        .expect("final verification checkout should succeed");
    let offset = get_ingest_offset(&mut conn, "reconnect-source")
        .expect("offset lookup should succeed")
        .expect("offset should exist");
    assert_eq!(offset.last_event_id, skipped_event.id);
}

enum HeartbeatPublishMode {
    WaitForLeaseExtension {
        pool: SharedConnection,
        event_id: String,
        observed_leases: Arc<Mutex<Vec<DateTime<Utc>>>>,
    },
    WaitForLeaseSteal {
        entered_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        stolen_rx: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        post_steal_heartbeat_wait: Duration,
    },
}

struct HeartbeatTestPublisher {
    mode: HeartbeatPublishMode,
}

impl HeartbeatTestPublisher {
    fn current_lease(pool: &SharedConnection, event_id: &str) -> DateTime<Utc> {
        let mut conn = pool.get().expect("test pool checkout should succeed");
        get_publish_job(&mut conn, event_id)
            .expect("publish job query should succeed")
            .expect("in-progress publish job should exist")
            .lease_expires_at
            .expect("in-progress publish job should have lease_expires_at")
    }
}

#[async_trait]
impl PdsPublisher for HeartbeatTestPublisher {
    async fn create_record(
        &self,
        did: &str,
        collection: &str,
        _record: &serde_json::Value,
    ) -> Result<String> {
        Ok(format!("at://{did}/{collection}/heartbeat-rkey"))
    }

    async fn put_record(
        &self,
        did: &str,
        collection: &str,
        rkey: &str,
        _record: &serde_json::Value,
    ) -> Result<String> {
        match &self.mode {
            HeartbeatPublishMode::WaitForLeaseExtension {
                pool,
                event_id,
                observed_leases,
            } => {
                let initial_lease = Self::current_lease(pool, event_id);
                observed_leases.lock().unwrap().push(initial_lease);
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                loop {
                    let current = Self::current_lease(pool, event_id);
                    if current > initial_lease {
                        observed_leases.lock().unwrap().push(current);
                        break;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(anyhow!(
                            "heartbeat did not extend lease_expires_at past {initial_lease}"
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            HeartbeatPublishMode::WaitForLeaseSteal {
                entered_tx,
                stolen_rx,
                post_steal_heartbeat_wait,
            } => {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let rx = stolen_rx
                    .lock()
                    .unwrap()
                    .take()
                    .expect("stolen_rx should be available");
                rx.await
                    .expect("stealer task should confirm lease_owner change");
                tokio::time::sleep(*post_steal_heartbeat_wait).await;
            }
        }
        Ok(format!("at://{did}/{collection}/{rkey}"))
    }

    async fn delete_record(&self, _did: &str, _collection: &str, _rkey: &str) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn run_publish_worker_renews_lease_on_heartbeat_tick() {
    let _guard = test_db_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);
    let connection = shared_connection(&database_url);

    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let event = make_profile_event(&keypair, 1_700_200_100, "Heartbeat User");
    {
        let mut conn = connection.get().unwrap();
        insert_ready_account(
            &mut conn,
            &event.pubkey,
            "did:plc:heartbeat",
            "heartbeat.divine.video",
        );
    }

    let observed_leases = Arc::new(Mutex::new(Vec::new()));
    let pipeline = BridgePipeline::new(
        DbAccountStore::new(connection.clone()),
        DbRecordStore::new(connection.clone()),
        NoopBlobFetcher,
        NoopBlobUploader,
        HeartbeatTestPublisher {
            mode: HeartbeatPublishMode::WaitForLeaseExtension {
                pool: connection.clone(),
                event_id: event.id.clone(),
                observed_leases: Arc::clone(&observed_leases),
            },
        },
    );

    enqueue_live_event(&connection, "heartbeat-source", &pipeline, &event)
        .await
        .expect("profile event should enqueue");

    let result = run_publish_worker_once_with_heartbeat(
        &connection,
        &pipeline,
        divine_bridge_types::PublishJobSource::Live,
        "heartbeat-worker",
        Duration::from_millis(20),
    )
    .await
    .expect("worker with active heartbeat should complete");
    assert!(matches!(
        result,
        WorkerRunResult::Completed { ref nostr_event_id } if nostr_event_id == &event.id
    ));
    let leases = observed_leases.lock().unwrap();
    assert_eq!(
        leases.len(),
        2,
        "expected initial and post-heartbeat leases"
    );
    assert!(
        leases[1] > leases[0],
        "heartbeat should extend lease_expires_at in Postgres ({} > {})",
        leases[1],
        leases[0]
    );
    drop(leases);

    // Also verify the heartbeat loop stops cleanly when another worker takes the lease.
    let stolen_keypair = Keypair::new(&secp, &mut OsRng);
    let stolen_event = make_profile_event(&stolen_keypair, 1_700_200_101, "Lost Lease User");
    {
        let mut conn = connection.get().unwrap();
        insert_ready_account(
            &mut conn,
            &stolen_event.pubkey,
            "did:plc:heartbeat-lost",
            "heartbeat-lost.divine.video",
        );
    }
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (stolen_tx, stolen_rx) = tokio::sync::oneshot::channel::<()>();
    let steal_pipeline = BridgePipeline::new(
        DbAccountStore::new(connection.clone()),
        DbRecordStore::new(connection.clone()),
        NoopBlobFetcher,
        NoopBlobUploader,
        HeartbeatTestPublisher {
            mode: HeartbeatPublishMode::WaitForLeaseSteal {
                entered_tx: Mutex::new(Some(entered_tx)),
                stolen_rx: Mutex::new(Some(stolen_rx)),
                post_steal_heartbeat_wait: Duration::from_millis(40),
            },
        },
    );
    enqueue_live_event(
        &connection,
        "heartbeat-source",
        &steal_pipeline,
        &stolen_event,
    )
    .await
    .expect("second profile event should enqueue");
    let stealer_pool = connection.clone();
    let stolen_id = stolen_event.id.clone();
    let stealer = tokio::spawn(async move {
        entered_rx
            .await
            .expect("publish should signal once job is in_progress");
        let mut conn = stealer_pool.get().unwrap();
        let stolen = diesel::sql_query(
            "WITH writer_fence AS MATERIALIZED (
                SELECT set_config('divine_sky.writer_epoch', '2', true)
             )
             UPDATE publish_jobs
             SET lease_owner = 'other-worker'
             FROM writer_fence
             WHERE nostr_event_id = $1
               AND state = 'in_progress'
               AND lease_owner <> 'other-worker'",
        )
        .bind::<diesel::sql_types::Text, _>(&stolen_id)
        .execute(&mut conn)
        .unwrap();
        assert_eq!(
            stolen, 1,
            "stealer should take ownership of in-progress job"
        );
        let _ = stolen_tx.send(());
    });

    let lost_err = run_publish_worker_once_with_heartbeat(
        &connection,
        &steal_pipeline,
        divine_bridge_types::PublishJobSource::Live,
        "heartbeat-worker-lost",
        Duration::from_millis(15),
    )
    .await
    .expect_err("losing lease mid-publish should reject completion write");
    stealer.await.expect("stealer task should succeed");
    assert!(lost_err.to_string().contains("lease lost"));
}

#[tokio::test]
async fn run_service_with_state_wires_pooled_loops_and_stays_ready() {
    let _guard = test_db_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);

    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let seed_event = make_video_event(
        &keypair,
        1_700_200_200,
        "https://blossom.example/service-seed.mp4",
        &"e".repeat(64),
    );

    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "videos": [{ "event": seed_event }],
                "next_cursor": null,
                "has_more": false
            })
            .to_string(),
        )
        .expect_at_least(2)
        .create_async()
        .await;

    let config = BridgeConfig {
        relay_url: "wss://relay.example.com".to_string(),
        relay_rest_url: server.url(),
        relay_poll_interval_secs: 1,
        relay_rest_timeout_secs: 20,
        relay_rest_limit: 50,
        pds_url: "http://127.0.0.1:1".to_string(),
        pds_auth_token: "test-token".to_string(),
        blossom_url: "http://127.0.0.1:1".to_string(),
        database_url: database_url.clone(),
        s3_endpoint: "http://127.0.0.1:1".to_string(),
        s3_bucket: "test-bucket".to_string(),
        relay_source_name: "service-smoke-source".to_string(),
        health_bind_addr: "127.0.0.1:0".to_string(),
        plc_directory_url: "http://127.0.0.1:1".to_string(),
        handle_domain: "divine.video".to_string(),
        plc_recovery_rotation_did_keys: Vec::new(),
        account_email_domain: "divine.video".to_string(),
        provisioning_bearer_token: "test-token".to_string(),
        video_service_url: "http://127.0.0.1:1".to_string(),
        video_service_enabled: false,
        video_service_poll_timeout_secs: 5,
        video_service_poll_interval_ms: 100,
        watchdog_enabled: false,
        watchdog_interval_secs: 30,
    };

    let pool = shared_connection(&database_url);
    let verify_pool = pool.clone();
    let health = RuntimeHealthState::new();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let service_health = health.clone();
    let handle = tokio::spawn(async move {
        run_service_with_pool_until(&config, pool, service_health, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    // Wait deterministically until all four loops have completed at least one tick
    // AND REST ingest has persisted the seeded cursor in Postgres while the service
    // task remains alive.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let components = [
        RuntimeComponent::RestIngest,
        RuntimeComponent::LiveWorker,
        RuntimeComponent::BackfillWorker,
        RuntimeComponent::BackfillPlanner,
    ];
    loop {
        if handle.is_finished() {
            let early = handle.await;
            panic!("service task exited prematurely before shutdown: {early:?}");
        }
        let all_loops_succeeded = components
            .iter()
            .all(|&component| health.component_success_count(component) >= 1);
        let cursor_seeded = {
            let mut conn = verify_pool
                .get()
                .expect("verification pool checkout should succeed");
            get_ingest_offset(&mut conn, "service-smoke-source")
                .expect("offset query should succeed")
                .is_some_and(|offset| offset.last_event_id == seed_event.id)
        };
        if all_loops_succeeded && cursor_seeded && mock.matched_async().await {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "all four pooled runtime loops and REST ingest poll should complete while service is alive"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        !handle.is_finished(),
        "service task should still be running after completing loops and ingest poll"
    );
    assert!(
        mock.matched_async().await,
        "REST ingest poll should have succeeded while service task is alive"
    );
    {
        let mut conn = verify_pool
            .get()
            .expect("verification pool checkout should succeed");
        let offset = get_ingest_offset(&mut conn, "service-smoke-source")
            .expect("offset query should succeed")
            .expect("REST ingest should have persisted cursor while service is alive");
        assert_eq!(offset.last_event_id, seed_event.id);
    }
    assert!(
        health.is_ready(),
        "pooled runtime loops should remain ready"
    );
    for component in components {
        assert!(
            health.component_success_count(component) >= 1,
            "component {component:?} should have completed at least one iteration"
        );
        assert_eq!(
            health.component_consecutive_failures(component),
            0,
            "component {component:?} should have zero failures"
        );
    }

    let _ = shutdown_tx.send(());
    handle
        .await
        .expect("service task should join cleanly")
        .expect("service shutdown should return Ok");
    mock.assert_async().await;
}

#[tokio::test]
async fn run_service_with_state_returns_error_for_unreachable_database() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let config = BridgeConfig {
        relay_url: "wss://relay.example.com".to_string(),
        relay_rest_url: "http://127.0.0.1:1".to_string(),
        relay_poll_interval_secs: 1,
        relay_rest_timeout_secs: 20,
        relay_rest_limit: 100,
        pds_url: "http://127.0.0.1:1".to_string(),
        pds_auth_token: "test-token".to_string(),
        blossom_url: "http://127.0.0.1:1".to_string(),
        database_url: format!("postgres://127.0.0.1:{}/divine_bridge", addr.port()),
        s3_endpoint: "http://127.0.0.1:1".to_string(),
        s3_bucket: "test-bucket".to_string(),
        relay_source_name: "unreachable-db-source".to_string(),
        health_bind_addr: "127.0.0.1:0".to_string(),
        plc_directory_url: "http://127.0.0.1:1".to_string(),
        handle_domain: "divine.video".to_string(),
        plc_recovery_rotation_did_keys: Vec::new(),
        account_email_domain: "divine.video".to_string(),
        provisioning_bearer_token: "test-token".to_string(),
        video_service_url: "http://127.0.0.1:1".to_string(),
        video_service_enabled: false,
        video_service_poll_timeout_secs: 5,
        video_service_poll_interval_ms: 100,
        watchdog_enabled: false,
        watchdog_interval_secs: 30,
    };

    let err = run_service_with_state(&config, RuntimeHealthState::new())
        .await
        .expect_err("unreachable database should fail startup pool build");
    assert!(err.to_string().contains("connection pool"));
}

#[tokio::test]
async fn watchdog_reuses_pool_recovers_after_disconnect_and_records_failures() {
    let _guard = test_db_lock().lock().unwrap_or_else(|e| e.into_inner());
    let database_url = test_database_url();
    let expected_db = common::assert_disposable_local_test_database(&database_url);
    reset_database(&database_url);

    let health = RuntimeHealthState::new();
    divine_atbridge::health::run_watchdog_once(database_url.clone(), health.clone())
        .await
        .expect("single watchdog poll should succeed");
    assert_eq!(health.watchdog_metrics().expired_leases, 0);
    assert_eq!(health.watchdog_metrics().failed_backfills, 0);
    assert_eq!(health.watchdog_consecutive_failures(), 0);

    // Seed a failed backfill row so tick 1 builds the cached pool and observes 1.
    {
        let mut conn = PgConnection::establish(&database_url).expect("db connect");
        insert_ready_account(
            &mut conn,
            "watchdog_pubkey_1",
            "did:plc:watchdog1",
            "watchdog.divine.video",
        );
        diesel::sql_query(
            "UPDATE account_links SET publish_backfill_state = 'failed' \
             WHERE nostr_pubkey = 'watchdog_pubkey_1'",
        )
        .execute(&mut conn)
        .expect("mark backfill failed");
    }

    // Exercise spawn_watchdog on a long interval so tick 1 finishes and the
    // task parks on the timer before abort, leaving no in-flight libpq work.
    let spawn_health = RuntimeHealthState::new();
    let spawn_handle = divine_atbridge::health::spawn_watchdog(
        database_url.clone(),
        spawn_health.clone(),
        Duration::from_secs(60),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while spawn_health.watchdog_metrics().failed_backfills != 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "spawn_watchdog tick 1 should observe failed_backfills=1"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    spawn_handle.abort();
    let _ = spawn_handle.await;

    // Tag this watchdog loop's Postgres connection with a unique
    // application_name so we can look up and terminate ONLY its exact backend
    // PID without touching any other sessions in the local database.
    let watchdog_app_name = format!("atbridge-watchdog-test-{}", uuid::Uuid::new_v4());
    let separator = if database_url.contains('?') { '&' } else { '?' };
    let watchdog_database_url =
        format!("{database_url}{separator}application_name={watchdog_app_name}");

    // Run the watchdog loop with graceful shutdown to verify cached pool reuse
    // and reconnect after Postgres terminates ONLY the watchdog's idle backend.
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(divine_atbridge::health::run_watchdog_loop_until(
        watchdog_database_url,
        health.clone(),
        Duration::from_millis(20),
        async move {
            let _ = shutdown_rx.await;
        },
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while health.watchdog_metrics().failed_backfills != 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "watchdog loop tick 1 should observe failed_backfills=1"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Mutate DB state and wait deterministically for tick 2+ to observe 0 via
    // the cached pool.
    {
        let mut conn = PgConnection::establish(&database_url).expect("db connect");
        diesel::sql_query(
            "UPDATE account_links SET publish_backfill_state = 'completed' \
             WHERE nostr_pubkey = 'watchdog_pubkey_1'",
        )
        .execute(&mut conn)
        .expect("mark backfill completed");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while health.watchdog_metrics().failed_backfills != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "watchdog loop should reuse cached pool to observe failed_backfills=0"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Look up and terminate ONLY this watchdog pool's exact Postgres backend
    // PID, then flip the row back to failed and prove the pool reconnects with
    // a fresh backend PID.
    let terminated_pid = {
        let mut conn = PgConnection::establish(&database_url).expect("db connect");
        common::assert_connected_test_database(&mut conn, &expected_db);
        let pid = diesel::sql_query(
            "SELECT pid \
             FROM pg_stat_activity \
             WHERE datname = current_database() \
               AND application_name = $1 \
               AND pid <> pg_backend_pid()",
        )
        .bind::<diesel::sql_types::Text, _>(&watchdog_app_name)
        .get_result::<BackendPidRow>(&mut conn)
        .expect("watchdog backend PID should be active in pg_stat_activity")
        .pid;
        let row = diesel::sql_query(
            "SELECT pg_terminate_backend(pid, 5000) AS terminated \
             FROM pg_stat_activity \
             WHERE pid = $1 \
               AND datname = current_database() \
               AND application_name = $2 \
               AND pid <> pg_backend_pid()",
        )
        .bind::<diesel::sql_types::Int4, _>(pid)
        .bind::<diesel::sql_types::Text, _>(&watchdog_app_name)
        .get_result::<TerminateBackendRow>(&mut conn)
        .expect("targeted watchdog backend termination should succeed");
        assert!(
            row.terminated,
            "expected watchdog backend PID {pid} to terminate before reconnection check"
        );
        diesel::sql_query(
            "UPDATE account_links SET publish_backfill_state = 'failed' \
             WHERE nostr_pubkey = 'watchdog_pubkey_1'",
        )
        .execute(&mut conn)
        .expect("mark backfill failed again");
        pid
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while health.watchdog_metrics().failed_backfills != 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "cached watchdog pool should reconnect after backend termination"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    {
        let mut conn = PgConnection::establish(&database_url).expect("db connect");
        let reconnected_pid = diesel::sql_query(
            "SELECT pid \
             FROM pg_stat_activity \
             WHERE datname = current_database() \
               AND application_name = $1 \
               AND pid <> pg_backend_pid()",
        )
        .bind::<diesel::sql_types::Text, _>(&watchdog_app_name)
        .get_result::<BackendPidRow>(&mut conn)
        .expect("reconnected watchdog backend PID should be active")
        .pid;
        assert_ne!(
            reconnected_pid, terminated_pid,
            "watchdog pool should establish a new Postgres backend PID after termination"
        );
    }
    let _ = shutdown_tx.send(());
    handle
        .await
        .expect("watchdog loop should shut down cleanly");

    // Deterministically verify unreachable-DB error handling in both
    // run_watchdog_once and the watchdog loop without leaving an in-flight
    // libpq connect during process teardown.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let unreachable_url = format!("postgres://127.0.0.1:{}/divine_bridge", addr.port());

    let bad_health = RuntimeHealthState::new();
    let err =
        divine_atbridge::health::run_watchdog_once(unreachable_url.clone(), bad_health.clone())
            .await
            .expect_err("run_watchdog_once should fail on unreachable database");
    assert!(err.to_string().contains("watchdog"));

    let (bad_shutdown_tx, bad_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let bad_handle = tokio::spawn(divine_atbridge::health::run_watchdog_loop_until(
        unreachable_url,
        bad_health.clone(),
        Duration::from_secs(60),
        async move {
            let _ = bad_shutdown_rx.await;
        },
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while bad_health.watchdog_consecutive_failures() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "watchdog loop should record poll failure on unreachable database"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        bad_health.is_ready(),
        "watchdog failure must not break readiness"
    );
    let _ = bad_shutdown_tx.send(());
    bad_handle
        .await
        .expect("unreachable-DB watchdog loop should shut down cleanly");
}

#[tokio::test]
async fn rest_ingest_continuation_drains_paginated_gap_without_skipping_events() {
    let _guard = test_db_lock().lock().unwrap_or_else(|e| e.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);

    let pool = divine_bridge_db::build_pool(&database_url).expect("test pool");
    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let pubkey = hex::encode(keypair.x_only_public_key().0.serialize());
    {
        let mut conn = pool.get().expect("db checkout");
        insert_ready_account(&mut conn, &pubkey, "did:plc:gaptest", "gap.divine.video");
    }

    let make_kind_event = |kind: u64, created_at: i64, tag_byte: char| {
        make_signed_event_with_keypair(
            &keypair,
            kind,
            created_at,
            &format!("video-{kind}-{created_at}-{tag_byte}"),
            vec![
                vec!["d".into(), format!("vid-{kind}-{created_at}-{tag_byte}")],
                vec!["title".into(), format!("Video {created_at} {tag_byte}")],
                vec![
                    "imeta".into(),
                    format!("url https://blossom.example/{kind}-{created_at}-{tag_byte}.mp4"),
                    "m video/mp4".into(),
                    format!("x {}", tag_byte.to_string().repeat(64)),
                ],
            ],
        )
    };

    // Seed cursor at timestamp 100 via cold start.
    let seed_event = make_kind_event(34236, 100, '0');
    let mut server = mockito::Server::new_async().await;
    let _seed_34236 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "videos": [{ "event": seed_event }],
                "next_cursor": 100,
                "has_more": true
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _seed_34235 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "videos": [],
                "next_cursor": null,
                "has_more": false
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let rest = FunnelcakeRestClient::new(server.url());
    let pipeline = build_runtime_pipeline(pool.clone(), FlakyPublisher::default());
    let mut continuation = RestIngestContinuation::default();

    let seeded = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect("cold start should seed cursor");
    assert!(seeded.cold_start_seeded);
    assert!(!continuation.has_pending_gap());

    // Simulate a burst exceeding `max_pages * limit` (6 events at 101..=106 on
    // kind 34236 with limit = 2 and max_pages = 2, plus 1 closed event at 108
    // on kind 34235). With tie-safe `oldest_ts + 1` overlap, each page overlaps
    // the boundary timestamp so no same-second ties can be skipped.
    let ev_106 = make_kind_event(34236, 106, '6');
    let ev_105 = make_kind_event(34236, 105, '5');
    let ev_104 = make_kind_event(34236, 104, '4');
    let ev_103 = make_kind_event(34236, 103, '3');
    let ev_102 = make_kind_event(34236, 102, '2');
    let ev_101 = make_kind_event(34236, 101, '1');
    let ev_108 = make_kind_event(34235, 108, '8');

    // Poll 1: kind 34236 fetches [106, 105] -> overlap before=106 -> [105, 104]
    // (hits max_pages=2, saves pending_before=(105, 2)); kind 34235 closes at [108].
    let _p1_106 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_106 }, { "event": ev_105 }], "next_cursor": 105, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p1_105 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=106".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_105 }, { "event": ev_104 }], "next_cursor": 104, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p1_108 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_108 }], "next_cursor": null, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    // Poll 1: cursor must stay at 100 while gap is open.
    let r1 = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect("poll 1");
    assert_eq!(r1.processed, 4);
    assert!(continuation.has_pending_gap());
    {
        let mut conn = pool.get().expect("db checkout");
        let offset = get_ingest_offset(&mut conn, "gap-source").unwrap().unwrap();
        assert_eq!(
            offset.last_created_at.timestamp(),
            100,
            "cursor must not advance past unclosed pagination gap"
        );
    }

    // Inconsistent / stalled upstream responses during drain MUST return Err
    // and preserve both continuation and ingest_offsets (never close the gap).
    let _stalled_empty = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=105".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({ "videos": [], "next_cursor": null, "has_more": true }).to_string())
        .expect(1)
        .create_async()
        .await;
    let err = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect_err("empty page with has_more=true must fail closed");
    assert!(err.to_string().contains("empty page"));
    assert!(continuation.has_pending_gap());

    let _stalled_missing_cursor = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=105".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_104 }, { "event": ev_103 }], "next_cursor": null, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let err = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect_err("has_more=true without next_cursor must fail closed");
    assert!(err.to_string().contains("without next_cursor"));
    assert!(continuation.has_pending_gap());

    let _stalled_non_decreasing = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=105".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_104 }, { "event": ev_103 }], "next_cursor": 105, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let err = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect_err("non-decreasing next_cursor must fail closed");
    assert!(err.to_string().contains("non-decreasing next_cursor"));
    assert!(continuation.has_pending_gap());
    {
        let mut conn = pool.get().expect("db checkout");
        let offset = get_ingest_offset(&mut conn, "gap-source").unwrap().unwrap();
        assert_eq!(
            offset.last_created_at.timestamp(),
            100,
            "stalled upstream responses must not advance cursor past unclosed gap"
        );
    }

    // Poll 2 (healthy recovery): drains [104, 103] -> [103, 102], saves before=103.
    // Kind 34235 is also swept from before=None while 34236 drains so non-gap
    // kinds never miss events arriving at <= safe_cursor_ceiling.
    let _p2_104 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=105".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_104 }, { "event": ev_103 }], "next_cursor": 103, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p2_103 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=104".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_103 }, { "event": ev_102 }], "next_cursor": 102, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p2_34235_sweep = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_108 }], "next_cursor": null, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    // Poll 3 (healthy close): drains [102, 101] -> [101, seed_100] -> closes gap!
    let _p3_102 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=103".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_102 }, { "event": ev_101 }], "next_cursor": 101, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p3_101 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=102".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_101 }, { "event": seed_event }], "next_cursor": 100, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p3_34235_sweep = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_108 }], "next_cursor": null, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let r2 = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect("poll 2 recovery");
    assert_eq!(r2.processed, 4);
    assert!(continuation.has_pending_gap());

    let r3 = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect("poll 3 close");
    assert_eq!(r3.processed, 3);
    assert!(!continuation.has_pending_gap());

    {
        let mut conn = pool.get().expect("db checkout");
        let offset = get_ingest_offset(&mut conn, "gap-source").unwrap().unwrap();
        assert_eq!(
            offset.last_created_at.timestamp(),
            106,
            "cursor should advance to safe ceiling once gap closes"
        );
        for ev in [
            &ev_101, &ev_102, &ev_103, &ev_104, &ev_105, &ev_106, &ev_108,
        ] {
            assert!(
                get_publish_job(&mut conn, &ev.id).unwrap().is_some(),
                "expected event at {} to be enqueued without skipping",
                ev.created_at
            );
        }
    }

    // Verify dual-kind gap takes the minimum safe ceiling across gap-hitting kinds:
    // kind 34236 newest = 112 (gap), kind 34235 newest = 110 (lower ceiling -> replaces).
    let ev_112 = make_kind_event(34236, 112, 'a');
    let ev_111 = make_kind_event(34236, 111, 'b');
    let ev_110 = make_kind_event(34235, 110, 'c');
    let ev_109 = make_kind_event(34235, 109, 'd');
    let _dual_34236_p1 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_112 }, { "event": ev_111 }], "next_cursor": 111, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _dual_34235_p1 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_110 }, { "event": ev_109 }], "next_cursor": 109, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _dual_34236_p2 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=112".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_111 }, { "event": ev_106 }], "next_cursor": 106, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _dual_34235_p2 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2&before=110".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_109 }, { "event": ev_106 }], "next_cursor": 106, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let d1 = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        1,
        &mut continuation,
    )
    .await
    .expect("dual gap poll 1");
    assert_eq!(d1.processed, 4);
    assert!(continuation.has_pending_gap());

    let d2 = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        1,
        &mut continuation,
    )
    .await
    .expect("dual gap poll 2");
    assert_eq!(d2.processed, 2);
    assert!(!continuation.has_pending_gap());

    let mut conn = pool.get().expect("db checkout");
    let offset = get_ingest_offset(&mut conn, "gap-source").unwrap().unwrap();
    assert_eq!(
        offset.last_created_at.timestamp(),
        110,
        "dual-kind gap should advance cursor to minimum safe ceiling (110, not 112)"
    );
    drop(conn);

    // Regression: when kind 34236 closes quietly on Poll 1 while kind 34235
    // hits page_budget at ceiling 120, a kind 34236 event arriving at 118
    // before Poll 2 closes kind 34235 must be caught and enqueued BEFORE
    // ingest_offsets advances to 120.
    let ev_120_34235 = make_kind_event(34235, 120, 'e');
    let ev_119_34235 = make_kind_event(34235, 119, 'f');
    let ev_118_34236 = make_kind_event(34236, 118, '9');
    let _quiet_34236_p1 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({ "videos": [], "next_cursor": null, "has_more": false }).to_string())
        .expect(1)
        .create_async()
        .await;
    let _gap_34235_p1 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_120_34235 }, { "event": ev_119_34235 }], "next_cursor": 119, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _arrived_34236_p2 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_118_34236 }], "next_cursor": null, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _close_34235_p2 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2&before=120".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_119_34235 }, { "event": ev_110 }], "next_cursor": 110, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let q1 = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        1,
        &mut continuation,
    )
    .await
    .expect("quiet-34236 + gap-34235 poll 1");
    assert_eq!(q1.processed, 2);
    assert!(continuation.has_pending_gap());

    let q2 = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "gap-source",
        &pipeline,
        &[34236, 34235],
        2,
        1,
        &mut continuation,
    )
    .await
    .expect("quiet-34236 + gap-34235 poll 2");
    assert_eq!(q2.processed, 2);
    assert!(!continuation.has_pending_gap());

    let mut conn = pool.get().expect("db checkout");
    assert!(
        get_publish_job(&mut conn, &ev_118_34236.id)
            .unwrap()
            .is_some(),
        "kind 34236 event arriving while kind 34235 drains must be enqueued before cursor advances to 120"
    );
    let offset = get_ingest_offset(&mut conn, "gap-source").unwrap().unwrap();
    assert_eq!(offset.last_created_at.timestamp(), 120);
}

#[tokio::test]
async fn rest_ingest_handles_same_second_ties_and_fails_closed_at_max_limit() {
    let _guard = test_db_lock().lock().unwrap_or_else(|e| e.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);

    let pool = divine_bridge_db::build_pool(&database_url).expect("test pool");
    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let pubkey = hex::encode(keypair.x_only_public_key().0.serialize());
    {
        let mut conn = pool.get().expect("db checkout");
        insert_ready_account(&mut conn, &pubkey, "did:plc:tietest", "tie.divine.video");
    }

    let make_event = |created_at: i64, suffix: &str, tag_byte: char| {
        make_signed_event_with_keypair(
            &keypair,
            34236,
            created_at,
            &format!("tie-{created_at}-{suffix}"),
            vec![
                vec!["d".into(), format!("tie-{created_at}-{suffix}")],
                vec!["title".into(), format!("Tie {created_at} {suffix}")],
                vec![
                    "imeta".into(),
                    format!("url https://blossom.example/tie-{created_at}-{suffix}.mp4"),
                    "m video/mp4".into(),
                    format!("x {}", tag_byte.to_string().repeat(64)),
                ],
            ],
        )
    };

    let seed_100 = make_event(100, "seed", '0');
    let ev_101_a = make_event(101, "a", '1');
    let ev_101_b = make_event(101, "b", '2');
    let ev_102 = make_event(102, "top", '3');

    let mut server = mockito::Server::new_async().await;
    let _seed = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=1".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": seed_100 }], "next_cursor": 100, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let rest = FunnelcakeRestClient::new(server.url());
    let pipeline = build_runtime_pipeline(pool.clone(), FlakyPublisher::default());
    let mut continuation = RestIngestContinuation::default();

    run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "tie-source",
        &pipeline,
        &[34236],
        1,
        3,
        &mut continuation,
    )
    .await
    .expect("cold start seed");

    // Case A: limit = 1 sees a single-second page [ev_102] with has_more = true.
    // Must escalate limit to 100 and overlap at before = 103 so both same-second
    // events at timestamp 101 (ev_101_a and ev_101_b) are captured without drops.
    let _tie_p1 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=1".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_102 }], "next_cursor": 102, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _tie_p2 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=100&before=103".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "videos": [
                    { "event": ev_102 },
                    { "event": ev_101_a },
                    { "event": ev_101_b },
                    { "event": seed_100 }
                ],
                "next_cursor": 100,
                "has_more": true
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let outcome = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "tie-source",
        &pipeline,
        &[34236],
        1,
        3,
        &mut continuation,
    )
    .await
    .expect("escalated tie-safe pagination should succeed");
    assert_eq!(outcome.processed, 3);
    assert!(!continuation.has_pending_gap());
    {
        let mut conn = pool.get().expect("db checkout");
        for ev in [&ev_101_a, &ev_101_b, &ev_102] {
            assert!(
                get_publish_job(&mut conn, &ev.id).unwrap().is_some(),
                "expected event {} at {} to be enqueued without dropping same-second ties",
                ev.id,
                ev.created_at
            );
        }
        let offset = get_ingest_offset(&mut conn, "tie-source").unwrap().unwrap();
        assert_eq!(offset.last_created_at.timestamp(), 102);
    }

    // Case B: Already at MAX_RELAY_REST_LIMIT (100) and upstream still returns an
    // all-same-second page with has_more = true -> must fail closed and leave the
    // persisted cursor untouched at 102.
    let ev_103_a = make_event(103, "a", '4');
    let ev_103_b = make_event(103, "b", '5');
    let _max_limit_tie = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=100".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "videos": [
                    { "event": ev_103_a },
                    { "event": ev_103_b }
                ],
                "next_cursor": 103,
                "has_more": true
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let err = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "tie-source",
        &pipeline,
        &[34236],
        100,
        2,
        &mut continuation,
    )
    .await
    .expect_err("unresolved same-second boundary at max limit must fail closed");
    assert!(err.to_string().contains("same-second boundary"));
    assert!(!continuation.has_pending_gap());
    {
        let mut conn = pool.get().expect("db checkout");
        let offset = get_ingest_offset(&mut conn, "tie-source").unwrap().unwrap();
        assert_eq!(
            offset.last_created_at.timestamp(),
            102,
            "cursor must not advance past an unresolved same-second boundary"
        );
    }
}

#[tokio::test]
async fn rest_ingest_staggered_per_kind_gaps_terminate_without_livelock() {
    let _guard = test_db_lock().lock().unwrap_or_else(|e| e.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);

    let pool = divine_bridge_db::build_pool(&database_url).expect("test pool");
    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let pubkey = hex::encode(keypair.x_only_public_key().0.serialize());
    {
        let mut conn = pool.get().expect("db checkout");
        insert_ready_account(
            &mut conn,
            &pubkey,
            "did:plc:staggered",
            "staggered.divine.video",
        );
    }

    let make_event = |kind: u64, created_at: i64, tag_byte: char| {
        make_signed_event_with_keypair(
            &keypair,
            kind,
            created_at,
            &format!("stagger-{kind}-{created_at}-{tag_byte}"),
            vec![
                vec![
                    "d".into(),
                    format!("stagger-{kind}-{created_at}-{tag_byte}"),
                ],
                vec!["title".into(), format!("Stagger {kind} {created_at}")],
                vec![
                    "imeta".into(),
                    format!("url https://blossom.example/stagger-{kind}-{created_at}.mp4"),
                    "m video/mp4".into(),
                    format!("x {}", tag_byte.to_string().repeat(64)),
                ],
            ],
        )
    };

    let seed_a = make_event(34236, 100, '0');
    let seed_b = make_event(34235, 100, '1');
    let mut server = mockito::Server::new_async().await;
    let _seed_a = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": seed_a }], "next_cursor": 100, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _seed_b = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": seed_b }], "next_cursor": 100, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let rest = FunnelcakeRestClient::new(server.url());
    let pipeline = build_runtime_pipeline(pool.clone(), FlakyPublisher::default());
    let mut continuation = RestIngestContinuation::default();

    run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "stagger-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect("cold start seed");

    // Staggered gap case 1: cursor = 100, limit = 2, max_pages = 2.
    // Poll 1: kind 34236 has [103, 102, 101, 100] -> opens gap at before=102;
    // kind 34235 has [102, 101, 100] -> closes down to 100 and records covered_through=101.
    // Before Poll 2, kind 34235 receives 103. Without covered_through, Poll 2
    // would open a new gap on 34235 while 34236 closes, alternating forever.
    let a_103 = make_event(34236, 103, 'a');
    let a_102 = make_event(34236, 102, 'b');
    let a_101 = make_event(34236, 101, 'c');
    let b_103 = make_event(34235, 103, 'd');
    let b_102 = make_event(34235, 102, 'e');
    let b_101 = make_event(34235, 101, 'f');

    let _p1_a1 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": a_103 }, { "event": a_102 }], "next_cursor": 102, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p1_a2 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=103".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": a_102 }, { "event": a_101 }], "next_cursor": 101, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p1_b1 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": b_102 }, { "event": b_101 }], "next_cursor": 101, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p1_b2 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2&before=102".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": b_101 }, { "event": seed_b }], "next_cursor": 100, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let r1 = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "stagger-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect("staggered poll 1");
    assert_eq!(r1.processed, 5);
    assert!(continuation.has_pending_gap());

    // Poll 2: kind 34236 resumes from before=102 -> [a_101, seed_a] (closes).
    // kind 34235 sweeps [b_103, b_102] -> [b_102, b_101] and stops at covered_through=101!
    let _p2_a1 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=102".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": a_101 }, { "event": seed_a }], "next_cursor": 100, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p2_b1 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": b_103 }, { "event": b_102 }], "next_cursor": 102, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _p2_b2 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2&before=103".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": b_102 }, { "event": b_101 }], "next_cursor": 101, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let r2 = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "stagger-source",
        &pipeline,
        &[34236, 34235],
        2,
        2,
        &mut continuation,
    )
    .await
    .expect("staggered poll 2 should close both kinds");
    assert_eq!(r2.processed, 4);
    assert!(!continuation.has_pending_gap());
    {
        let mut conn = pool.get().expect("db checkout");
        let offset = get_ingest_offset(&mut conn, "stagger-source")
            .unwrap()
            .unwrap();
        assert_eq!(offset.last_created_at.timestamp(), 103);
        for ev in [&a_101, &a_102, &a_103, &b_101, &b_102, &b_103] {
            assert!(
                get_publish_job(&mut conn, &ev.id).unwrap().is_some(),
                "expected staggered event {} at {} to be enqueued",
                ev.id,
                ev.created_at
            );
        }
    }

    // Staggered gap case 2 (3-poll handoff, max_pages = 1, cursor = 103):
    // Poll 1: kind 34236 opens gap on [106, 105] (gap_top=106); kind 34235 closes on [104, 103].
    // Poll 2: kind 34236 closes [105, 104] -> [104, 103] (covered_through[34236]=105);
    //         meanwhile kind 34235 receives [106, 105] and opens a staggered gap!
    // Poll 3: kind 34236 stops on page 1 at 105 <= covered_through[34236] (no re-open!),
    //         kind 34235 finishes [105, 104] (104 <= 103? no, reaches 103), both close cleanly!
    let a_106 = make_event(34236, 106, '2');
    let a_105 = make_event(34236, 105, '3');
    let b_106 = make_event(34235, 106, '4');
    let b_105 = make_event(34235, 105, '5');
    let b_104 = make_event(34235, 104, '6');

    let _s1_a = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": a_106 }, { "event": a_105 }], "next_cursor": 105, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _s1_b = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": b_104 }, { "event": b_103 }], "next_cursor": 103, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let _s2_a = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2&before=106".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": a_105 }, { "event": a_103 }], "next_cursor": 103, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _s2_b = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": b_106 }, { "event": b_105 }], "next_cursor": 105, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let _s3_a = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": a_106 }, { "event": a_105 }], "next_cursor": 105, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _s3_b = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2&before=106".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": b_105 }, { "event": b_104 }], "next_cursor": 104, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _s4_a = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=2".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": a_106 }, { "event": a_105 }], "next_cursor": 105, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _s4_b = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=2&before=105".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": b_104 }, { "event": b_103 }], "next_cursor": 103, "has_more": false })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    for poll in 1..=3 {
        run_rest_ingest_once_with_continuation(
            &rest,
            &pool,
            "stagger-source",
            &pipeline,
            &[34236, 34235],
            2,
            1,
            &mut continuation,
        )
        .await
        .unwrap_or_else(|e| panic!("staggered handoff poll {poll} failed: {e:#}"));
        assert!(
            continuation.has_pending_gap(),
            "poll {poll} should still be draining"
        );
    }

    run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "stagger-source",
        &pipeline,
        &[34236, 34235],
        2,
        1,
        &mut continuation,
    )
    .await
    .expect("staggered handoff poll 4 should terminate");
    assert!(!continuation.has_pending_gap());

    let mut conn = pool.get().expect("db checkout");
    let offset = get_ingest_offset(&mut conn, "stagger-source")
        .unwrap()
        .unwrap();
    assert_eq!(offset.last_created_at.timestamp(), 106);
}

#[tokio::test]
async fn rest_ingest_cold_start_fails_closed_on_empty_page_with_has_more() {
    let _guard = test_db_lock().lock().unwrap_or_else(|e| e.into_inner());
    let database_url = test_database_url();
    reset_database(&database_url);

    let pool = divine_bridge_db::build_pool(&database_url).expect("test pool");
    let secp = Secp256k1::new();
    let keypair = Keypair::new(&secp, &mut OsRng);
    let pubkey = hex::encode(keypair.x_only_public_key().0.serialize());
    {
        let mut conn = pool.get().expect("db checkout");
        insert_ready_account(
            &mut conn,
            &pubkey,
            "did:plc:coldstart",
            "coldstart.divine.video",
        );
    }

    let ev_100 = make_signed_event_with_keypair(
        &keypair,
        34235,
        100,
        "cold-100",
        vec![
            vec!["d".into(), "cold-100".into()],
            vec![
                "imeta".into(),
                "url https://blossom.example/cold-100.mp4".into(),
                "m video/mp4".into(),
                format!("x {}", "a".repeat(64)),
            ],
        ],
    );
    let ev_200 = make_signed_event_with_keypair(
        &keypair,
        34236,
        200,
        "cold-200",
        vec![
            vec!["d".into(), "cold-200".into()],
            vec![
                "imeta".into(),
                "url https://blossom.example/cold-200.mp4".into(),
                "m video/mp4".into(),
                format!("x {}", "b".repeat(64)),
            ],
        ],
    );

    let mut server = mockito::Server::new_async().await;
    // Attempt 1: kind 34235 succeeds at 100, then kind 34236 returns an
    // inconsistent empty page with has_more=true -> must fail closed WITHOUT
    // seeding ingest_offsets at 100.
    let _bad_34235 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=50".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_100 }], "next_cursor": 100, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _bad_34236 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=50".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({ "videos": [], "next_cursor": null, "has_more": true }).to_string())
        .expect(1)
        .create_async()
        .await;

    let rest = FunnelcakeRestClient::new(server.url());
    let pipeline = build_runtime_pipeline(pool.clone(), FlakyPublisher::default());
    let mut continuation = RestIngestContinuation::default();

    let err = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "cold-source",
        &pipeline,
        &[34235, 34236],
        50,
        5,
        &mut continuation,
    )
    .await
    .expect_err("cold start must fail closed on empty page with has_more=true");
    assert!(err.to_string().contains("empty page"));
    {
        let mut conn = pool.get().expect("db checkout");
        assert!(
            get_ingest_offset(&mut conn, "cold-source")
                .unwrap()
                .is_none(),
            "failed cold start must not persist a partial cursor"
        );
    }

    // Attempt 2: both kinds respond cleanly -> seeds cursor at max (200) with 0 processed.
    let _ok_34235 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34235&limit=50".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_100 }], "next_cursor": 100, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let _ok_34236 = server
        .mock("GET", "/videos/events")
        .match_query(mockito::Matcher::Exact(
            "sort=recent&kind=34236&limit=50".into(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({ "videos": [{ "event": ev_200 }], "next_cursor": 200, "has_more": true })
                .to_string(),
        )
        .expect(1)
        .create_async()
        .await;

    let seeded = run_rest_ingest_once_with_continuation(
        &rest,
        &pool,
        "cold-source",
        &pipeline,
        &[34235, 34236],
        50,
        5,
        &mut continuation,
    )
    .await
    .expect("healthy cold start should succeed across both kinds");
    assert!(seeded.cold_start_seeded);
    assert_eq!(seeded.processed, 0);

    let mut conn = pool.get().expect("db checkout");
    let offset = get_ingest_offset(&mut conn, "cold-source")
        .unwrap()
        .unwrap();
    assert_eq!(offset.last_created_at.timestamp(), 200);
}
