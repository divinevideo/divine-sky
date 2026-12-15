use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use diesel::PgConnection;
use diesel::RunQueryDsl;

#[derive(diesel::QueryableByName)]
struct CurrentDatabaseRow {
    #[diesel(sql_type = diesel::sql_types::Text)]
    db_name: String,
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return ip.is_loopback();
    }
    let trimmed = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = trimmed.parse::<Ipv6Addr>() {
        return ip.is_loopback();
    }
    false
}

/// Validates that `database_url` targets a disposable local test Postgres
/// database and returns the verified database name. Never includes raw URLs or
/// credentials in error messages.
pub fn validate_disposable_local_test_database_url(database_url: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(database_url)
        .map_err(|_| "test database URL must be a valid postgres:// URL".to_string())?;
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        return Err("test database URL must use postgres:// or postgresql://".to_string());
    }

    let host = url
        .host_str()
        .ok_or_else(|| "test database URL must specify a local loopback host".to_string())?;
    if !is_loopback_host(host) {
        return Err(format!(
            "refusing destructive test fixture against non-loopback host '{host}'"
        ));
    }

    for (key, _) in url.query_pairs() {
        let lower = key.to_ascii_lowercase();
        if matches!(lower.as_str(), "host" | "hostaddr" | "service" | "dbname") {
            return Err(format!(
                "refusing destructive test fixture with libpq override parameter '{lower}'"
            ));
        }
    }

    let db_name = url.path().trim_start_matches('/');
    if db_name.is_empty() || db_name.contains('/') {
        return Err("test database URL must specify a single database name".to_string());
    }

    let db_lower = db_name.to_ascii_lowercase();
    for forbidden in ["prod", "staging", "stage", "live", "keycast"] {
        if db_lower.contains(forbidden) {
            return Err(format!(
                "refusing destructive test fixture against non-test database '{db_name}'"
            ));
        }
    }
    if db_lower != "divine_bridge"
        && !db_lower.contains("test")
        && !db_lower.contains("dev")
        && !db_lower.contains("local")
    {
        return Err(format!(
            "refusing destructive test fixture against unverified database '{db_name}'"
        ));
    }

    Ok(db_name.to_string())
}

/// Panics unless `database_url` (and `PGHOSTADDR`, if set) targets a verified
/// disposable local test database.
pub fn assert_disposable_local_test_database(database_url: &str) -> String {
    if let Ok(hostaddr) = std::env::var("PGHOSTADDR") {
        let trimmed = hostaddr.trim();
        if !trimmed.is_empty() && !trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
            panic!("refusing destructive test fixture with non-loopback PGHOSTADDR");
        }
    }
    validate_disposable_local_test_database_url(database_url)
        .unwrap_or_else(|reason| panic!("{reason}"))
}

/// Verifies that an open connection is attached to the expected local test
/// database before running destructive DDL or backend termination.
#[allow(dead_code)]
pub fn assert_connected_test_database(conn: &mut PgConnection, expected_db_name: &str) {
    let row = diesel::sql_query("SELECT current_database() AS db_name")
        .get_result::<CurrentDatabaseRow>(conn)
        .expect("current_database() check should succeed");
    assert_eq!(
        row.db_name, expected_db_name,
        "refusing destructive test operation on unexpected database '{}'",
        row.db_name
    );
}
