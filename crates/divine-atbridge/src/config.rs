//! Bridge configuration loaded from environment variables.

use std::env;

use anyhow::{Context, Result};

const PRODUCTION_DIVINE_HANDLE_DOMAIN: &str = "divine.video";
const PRODUCTION_DIVINE_PDS_URL: &str = "https://pds.divine.video";
pub const DEFAULT_BACKFILL_BATCH_SIZE: i64 = 25;
pub const DEFAULT_BACKFILL_PLANNER_INTERVAL_SECS: u64 = 30;
pub const DEFAULT_RELAY_REST_TIMEOUT_SECS: u64 = 20;
pub const DEFAULT_RELAY_REST_LIMIT: u32 = 100;
pub const MAX_RELAY_REST_LIMIT: u32 = 100;

/// Configuration for the ATBridge service.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// Funnelcake relay WebSocket URL (RELAY_URL). Retained for the WS-based
    /// author-history backfill path; live ingest uses the REST API below.
    pub relay_url: String,
    /// Funnelcake REST API base URL (RELAY_REST_URL), e.g.
    /// `https://relay.staging.dvines.org/api`. Defaults to a value derived from
    /// `relay_url` (scheme→http(s), path stripped, `/api` appended).
    pub relay_rest_url: String,
    /// Poll cadence for the REST live-ingest loop, seconds (RELAY_POLL_INTERVAL_SECS).
    pub relay_poll_interval_secs: u64,
    /// HTTP timeout for each Funnelcake REST live-ingest request, seconds
    /// (RELAY_REST_TIMEOUT_SECS, default 20).
    pub relay_rest_timeout_secs: u64,
    /// Page size for Funnelcake REST live-ingest requests
    /// (RELAY_REST_LIMIT, default 100, clamped to 1..=100).
    pub relay_rest_limit: u32,
    /// rsky-pds XRPC base URL (PDS_URL).
    pub pds_url: String,
    /// Bearer token used for PDS XRPC writes (PDS_AUTH_TOKEN).
    pub pds_auth_token: String,
    /// Blossom server base URL (BLOSSOM_URL).
    pub blossom_url: String,
    /// PostgreSQL connection string (DATABASE_URL).
    pub database_url: String,
    /// S3-compatible endpoint (S3_ENDPOINT).
    pub s3_endpoint: String,
    /// S3 bucket name (S3_BUCKET).
    pub s3_bucket: String,
    /// Logical relay source name for replay offsets (RELAY_SOURCE_NAME).
    pub relay_source_name: String,
    /// Internal API server bind address (HEALTH_BIND_ADDR).
    pub health_bind_addr: String,
    /// PLC directory base URL (PLC_DIRECTORY_URL).
    pub plc_directory_url: String,
    /// Handle domain accepted for provisioning (HANDLE_DOMAIN).
    pub handle_domain: String,
    /// Offline recovery PLC rotation public keys, as did:key values, listed first
    /// (highest priority) in every minted DID's rotation_keys
    /// (PLC_RECOVERY_ROTATION_DID_KEYS).
    pub plc_recovery_rotation_did_keys: Vec<String>,
    /// Email domain used to synthesize per-account addresses for createAccount
    /// (ACCOUNT_EMAIL_DOMAIN, default `divine.video`).
    pub account_email_domain: String,
    /// Shared bearer token for the internal provisioning API (ATPROTO_PROVISIONING_TOKEN).
    pub provisioning_bearer_token: String,
    /// Base URL for the Bluesky video transcoding service (VIDEO_SERVICE_URL).
    pub video_service_url: String,
    /// Whether to route video uploads through the video service (VIDEO_SERVICE_ENABLED).
    pub video_service_enabled: bool,
    /// Timeout in seconds for polling a video transcoding job (VIDEO_SERVICE_POLL_TIMEOUT_SECS).
    pub video_service_poll_timeout_secs: u64,
    /// Interval in milliseconds between poll requests (VIDEO_SERVICE_POLL_INTERVAL_MS).
    pub video_service_poll_interval_ms: u64,
    /// Whether to run the lease-expiry / failed-backfill watchdog poll loop
    /// (WATCHDOG_ENABLED). Off by default — opt in per environment.
    pub watchdog_enabled: bool,
    /// Watchdog poll cadence in seconds (WATCHDOG_INTERVAL_SECS).
    pub watchdog_interval_secs: u64,
}

impl BridgeConfig {
    /// Load configuration from environment variables.
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| env::var(key).ok())
    }

    fn from_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let relay_url = lookup("RELAY_URL").context("RELAY_URL must be set")?;
        let relay_rest_url = lookup("RELAY_REST_URL")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| derive_rest_base(&relay_url));
        Ok(Self {
            relay_url,
            relay_rest_url,
            relay_poll_interval_secs: parse_positive_u64(
                lookup("RELAY_POLL_INTERVAL_SECS").as_deref(),
                15,
            ),
            relay_rest_timeout_secs: parse_positive_u64(
                lookup("RELAY_REST_TIMEOUT_SECS").as_deref(),
                DEFAULT_RELAY_REST_TIMEOUT_SECS,
            ),
            relay_rest_limit: parse_rest_limit(
                lookup("RELAY_REST_LIMIT").as_deref(),
                DEFAULT_RELAY_REST_LIMIT,
            ),
            pds_url: lookup("PDS_URL").context("PDS_URL must be set")?,
            pds_auth_token: lookup("PDS_AUTH_TOKEN").context("PDS_AUTH_TOKEN must be set")?,
            blossom_url: lookup("BLOSSOM_URL").context("BLOSSOM_URL must be set")?,
            database_url: lookup("DATABASE_URL").context("DATABASE_URL must be set")?,
            s3_endpoint: lookup("S3_ENDPOINT").context("S3_ENDPOINT must be set")?,
            s3_bucket: lookup("S3_BUCKET").context("S3_BUCKET must be set")?,
            relay_source_name: lookup("RELAY_SOURCE_NAME")
                .unwrap_or_else(|| "nostr-relay".to_string()),
            health_bind_addr: lookup("HEALTH_BIND_ADDR")
                .unwrap_or_else(|| "0.0.0.0:8080".to_string()),
            plc_directory_url: lookup("PLC_DIRECTORY_URL")
                .context("PLC_DIRECTORY_URL must be set")?,
            handle_domain: lookup("HANDLE_DOMAIN").context("HANDLE_DOMAIN must be set")?,
            plc_recovery_rotation_did_keys: parse_recovery_rotation_did_keys(
                lookup("PLC_RECOVERY_ROTATION_DID_KEYS").as_deref(),
            )?,
            account_email_domain: lookup("ACCOUNT_EMAIL_DOMAIN")
                .unwrap_or_else(|| "divine.video".to_string()),
            provisioning_bearer_token: lookup("ATPROTO_PROVISIONING_TOKEN")
                .context("ATPROTO_PROVISIONING_TOKEN must be set")?,
            video_service_url: lookup("VIDEO_SERVICE_URL")
                .unwrap_or_else(|| "https://video.bsky.app".to_string()),
            video_service_enabled: lookup("VIDEO_SERVICE_ENABLED")
                .map(|v| v == "true")
                .unwrap_or(false),
            video_service_poll_timeout_secs: parse_positive_u64(
                lookup("VIDEO_SERVICE_POLL_TIMEOUT_SECS").as_deref(),
                120,
            ),
            video_service_poll_interval_ms: parse_positive_u64(
                lookup("VIDEO_SERVICE_POLL_INTERVAL_MS").as_deref(),
                5000,
            ),
            watchdog_enabled: lookup("WATCHDOG_ENABLED")
                .map(|v| v == "true")
                .unwrap_or(false),
            watchdog_interval_secs: parse_positive_u64(
                lookup("WATCHDOG_INTERVAL_SECS").as_deref(),
                30,
            ),
        })
    }

    pub fn provisioning_pds_url(&self) -> String {
        let handle_domain = self
            .handle_domain
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();

        if handle_domain == PRODUCTION_DIVINE_HANDLE_DOMAIN
            && self.pds_url.trim().starts_with("https://")
        {
            return PRODUCTION_DIVINE_PDS_URL.to_string();
        }

        self.pds_url.clone()
    }
}

fn parse_positive_u64(raw: Option<&str>, default: u64) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

fn parse_rest_limit(raw: Option<&str>, default: u32) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&v| v > 0)
        .map(|v| v.min(MAX_RELAY_REST_LIMIT))
        .unwrap_or(default)
}

/// Derive the Funnelcake REST API base URL from the relay WebSocket URL:
/// swap the scheme to http(s), drop any path, and append `/api`.
fn derive_rest_base(relay_url: &str) -> String {
    let trimmed = relay_url.trim();
    let (scheme, rest) = if let Some(rest) = trimmed.strip_prefix("wss://") {
        ("https://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        ("http://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http://", rest)
    } else {
        ("https://", trimmed)
    };
    // authority is everything up to the first '/'
    let authority = rest.split('/').next().unwrap_or("");
    format!("{scheme}{authority}/api")
}

/// Parse the comma-separated `PLC_RECOVERY_ROTATION_DID_KEYS` env value into a
/// validated, deduplicated list of `did:key` recovery rotation keys.
///
/// PLC allows at most 5 rotation keys total; rsky always appends its own
/// operational rotation key, so we cap recovery keys at 4.
fn parse_recovery_rotation_did_keys(value: Option<&str>) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    for key in value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        anyhow::ensure!(
            key.starts_with("did:key:"),
            "PLC_RECOVERY_ROTATION_DID_KEYS entries must be did:key values"
        );
        anyhow::ensure!(
            !keys.iter().any(|existing| existing == key),
            "duplicate PLC recovery rotation key: {key}"
        );
        keys.push(key.to_string());
    }

    anyhow::ensure!(
        keys.len() <= 4,
        "PLC_RECOVERY_ROTATION_DID_KEYS supports at most 4 recovery keys"
    );

    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_env_missing_var_returns_error() {
        assert!(BridgeConfig::from_lookup(|_| None).is_err());
        // Exercise the process-env wrapper without depending on ambient shell state.
        let _ = BridgeConfig::from_env();

        let config = BridgeConfig {
            relay_url: "wss://relay.example.com".into(),
            relay_rest_url: "https://relay.example.com/api".into(),
            relay_poll_interval_secs: 15,
            relay_rest_timeout_secs: DEFAULT_RELAY_REST_TIMEOUT_SECS,
            relay_rest_limit: DEFAULT_RELAY_REST_LIMIT,
            pds_url: "https://pds.example.com".into(),
            pds_auth_token: "test-token".into(),
            blossom_url: "https://blossom.example.com".into(),
            database_url: "postgres://localhost/test".into(),
            s3_endpoint: "https://s3.example.com".into(),
            s3_bucket: "test-bucket".into(),
            relay_source_name: "nostr-relay".into(),
            health_bind_addr: "0.0.0.0:8080".into(),
            plc_directory_url: "https://plc.directory".into(),
            handle_domain: "divine.video".into(),
            plc_recovery_rotation_did_keys: Vec::new(),
            account_email_domain: "divine.video".into(),
            provisioning_bearer_token: "test-token".into(),
            video_service_url: "https://video.bsky.app".into(),
            video_service_enabled: false,
            video_service_poll_timeout_secs: 120,
            video_service_poll_interval_ms: 5000,
            watchdog_enabled: false,
            watchdog_interval_secs: 30,
        };
        assert_eq!(config.relay_url, "wss://relay.example.com");
        assert_eq!(config.s3_bucket, "test-bucket");
    }

    #[test]
    fn provisioning_pds_url_prefers_production_host_for_divine_video() {
        let config = BridgeConfig {
            relay_url: "wss://relay.example.com".into(),
            relay_rest_url: "https://relay.example.com/api".into(),
            relay_poll_interval_secs: 15,
            relay_rest_timeout_secs: DEFAULT_RELAY_REST_TIMEOUT_SECS,
            relay_rest_limit: DEFAULT_RELAY_REST_LIMIT,
            pds_url: "https://pds.staging.dvines.org".into(),
            pds_auth_token: "test-token".into(),
            blossom_url: "https://blossom.example.com".into(),
            database_url: "postgres://localhost/test".into(),
            s3_endpoint: "https://s3.example.com".into(),
            s3_bucket: "test-bucket".into(),
            relay_source_name: "nostr-relay".into(),
            health_bind_addr: "0.0.0.0:8080".into(),
            plc_directory_url: "https://plc.directory".into(),
            handle_domain: "divine.video".into(),
            plc_recovery_rotation_did_keys: Vec::new(),
            account_email_domain: "divine.video".into(),
            provisioning_bearer_token: "test-token".into(),
            video_service_url: "https://video.bsky.app".into(),
            video_service_enabled: false,
            video_service_poll_timeout_secs: 120,
            video_service_poll_interval_ms: 5000,
            watchdog_enabled: false,
            watchdog_interval_secs: 30,
        };

        assert_eq!(config.provisioning_pds_url(), "https://pds.divine.video");
    }

    #[test]
    fn derives_rest_base_from_ws_relay_url() {
        assert_eq!(
            derive_rest_base("wss://relay.staging.dvines.org"),
            "https://relay.staging.dvines.org/api"
        );
        assert_eq!(
            derive_rest_base("ws://localhost:7777"),
            "http://localhost:7777/api"
        );
        // path on the relay URL is stripped before appending /api
        assert_eq!(
            derive_rest_base("wss://relay.example.com/nostr"),
            "https://relay.example.com/api"
        );
        // already-http base is normalised the same way
        assert_eq!(
            derive_rest_base("https://relay.example.com/"),
            "https://relay.example.com/api"
        );
    }

    #[test]
    fn parses_recovery_rotation_did_keys_from_comma_separated_env() {
        let keys =
            parse_recovery_rotation_did_keys(Some(" did:key:zRecovery1 ,did:key:zRecovery2,, "))
                .expect("valid recovery keys should parse");

        assert_eq!(
            keys,
            vec![
                "did:key:zRecovery1".to_string(),
                "did:key:zRecovery2".to_string()
            ]
        );
    }

    #[test]
    fn recovery_rotation_did_keys_default_empty_when_unset() {
        let keys = parse_recovery_rotation_did_keys(None).expect("unset is allowed");
        assert!(keys.is_empty());
    }

    #[test]
    fn rejects_non_did_key_recovery_rotation_entries() {
        let err = parse_recovery_rotation_did_keys(Some("did:plc:abc123"))
            .expect_err("recovery rotation keys must be did:key values");
        assert!(err.to_string().contains("did:key"));
    }

    #[test]
    fn rejects_too_many_recovery_rotation_did_keys() {
        let err = parse_recovery_rotation_did_keys(Some(
            "did:key:z1,did:key:z2,did:key:z3,did:key:z4,did:key:z5",
        ))
        .expect_err("five recovery keys plus the operational key would exceed PLC max");

        assert!(err.to_string().contains("at most 4"));
    }

    #[test]
    fn rejects_duplicate_recovery_rotation_did_keys() {
        let err = parse_recovery_rotation_did_keys(Some("did:key:z1,did:key:z1"))
            .expect_err("duplicate recovery keys should fail");
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn provisioning_pds_url_keeps_local_dev_pds_url() {
        let config = BridgeConfig {
            relay_url: "wss://relay.example.com".into(),
            relay_rest_url: "https://relay.example.com/api".into(),
            relay_poll_interval_secs: 15,
            relay_rest_timeout_secs: DEFAULT_RELAY_REST_TIMEOUT_SECS,
            relay_rest_limit: DEFAULT_RELAY_REST_LIMIT,
            pds_url: "http://pds:2583".into(),
            pds_auth_token: "test-token".into(),
            blossom_url: "https://blossom.example.com".into(),
            database_url: "postgres://localhost/test".into(),
            s3_endpoint: "https://s3.example.com".into(),
            s3_bucket: "test-bucket".into(),
            relay_source_name: "nostr-relay".into(),
            health_bind_addr: "0.0.0.0:8080".into(),
            plc_directory_url: "https://plc.directory".into(),
            handle_domain: "divine.video".into(),
            plc_recovery_rotation_did_keys: Vec::new(),
            account_email_domain: "divine.video".into(),
            provisioning_bearer_token: "test-token".into(),
            video_service_url: "https://video.bsky.app".into(),
            video_service_enabled: false,
            video_service_poll_timeout_secs: 120,
            video_service_poll_interval_ms: 5000,
            watchdog_enabled: false,
            watchdog_interval_secs: 30,
        };

        assert_eq!(config.provisioning_pds_url(), "http://pds:2583");
    }

    #[test]
    fn from_lookup_loads_defaults_and_overrides_rest_settings() {
        let mut vars = std::collections::HashMap::from([
            ("RELAY_URL", "wss://relay.divine.video"),
            ("PDS_URL", "https://pds.divine.video"),
            ("PDS_AUTH_TOKEN", "pds-secret"),
            ("BLOSSOM_URL", "https://media.divine.video"),
            ("DATABASE_URL", "postgres://localhost/test"),
            ("S3_ENDPOINT", "https://s3.example.com"),
            ("S3_BUCKET", "bucket"),
            ("PLC_DIRECTORY_URL", "https://plc.directory"),
            ("HANDLE_DOMAIN", "divine.video"),
            ("ATPROTO_PROVISIONING_TOKEN", "prov-secret"),
        ]);

        let defaults = BridgeConfig::from_lookup(|k| vars.get(k).map(|v| (*v).to_string()))
            .expect("required env vars should build default config");
        assert_eq!(defaults.relay_rest_url, "https://relay.divine.video/api");
        assert_eq!(defaults.relay_poll_interval_secs, 15);
        assert_eq!(
            defaults.relay_rest_timeout_secs,
            DEFAULT_RELAY_REST_TIMEOUT_SECS
        );
        assert_eq!(defaults.relay_rest_limit, DEFAULT_RELAY_REST_LIMIT);
        assert_eq!(defaults.relay_source_name, "nostr-relay");
        assert_eq!(defaults.health_bind_addr, "0.0.0.0:8080");
        assert_eq!(defaults.account_email_domain, "divine.video");
        assert_eq!(defaults.video_service_url, "https://video.bsky.app");
        assert!(!defaults.video_service_enabled);
        assert!(!defaults.watchdog_enabled);
        assert_eq!(defaults.watchdog_interval_secs, 30);

        vars.insert("RELAY_REST_URL", "   ");
        vars.insert("RELAY_REST_TIMEOUT_SECS", "0");
        let blank_overrides = BridgeConfig::from_lookup(|k| vars.get(k).map(|v| (*v).to_string()))
            .expect("blank/zero overrides should fall back to defaults");
        assert_eq!(
            blank_overrides.relay_rest_url,
            "https://relay.divine.video/api"
        );
        assert_eq!(
            blank_overrides.relay_rest_timeout_secs,
            DEFAULT_RELAY_REST_TIMEOUT_SECS
        );

        vars.insert(
            "RELAY_REST_URL",
            "  http://funnelcake-api.funnelcake.svc.cluster.local:8080/api  ",
        );
        vars.insert("RELAY_POLL_INTERVAL_SECS", "0");
        vars.insert("RELAY_REST_TIMEOUT_SECS", "30");
        vars.insert("RELAY_REST_LIMIT", "250");
        vars.insert("VIDEO_SERVICE_ENABLED", "true");
        vars.insert("WATCHDOG_ENABLED", "true");
        vars.insert("WATCHDOG_INTERVAL_SECS", "60");

        let overridden = BridgeConfig::from_lookup(|k| vars.get(k).map(|v| (*v).to_string()))
            .expect("overridden env vars should parse");
        assert_eq!(
            overridden.relay_rest_url,
            "http://funnelcake-api.funnelcake.svc.cluster.local:8080/api"
        );
        assert_eq!(overridden.relay_poll_interval_secs, 15);
        assert_eq!(overridden.relay_rest_timeout_secs, 30);
        assert_eq!(overridden.relay_rest_limit, MAX_RELAY_REST_LIMIT);
        assert!(overridden.video_service_enabled);
        assert!(overridden.watchdog_enabled);
        assert_eq!(overridden.watchdog_interval_secs, 60);

        assert_eq!(parse_rest_limit(Some("25"), 100), 25);
        assert_eq!(parse_rest_limit(Some("0"), 100), 100);
        assert_eq!(parse_rest_limit(Some("not-a-number"), 100), 100);
    }
}
