use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use divine_atbridge::health::{app, app_with_runtime_state, RuntimeComponent, RuntimeHealthState};
use tower::util::ServiceExt;

#[tokio::test]
async fn atbridge_health_endpoints_return_ok() {
    let app = app();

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
async fn atbridge_readiness_only_flips_after_sustained_runtime_failure() {
    let runtime = RuntimeHealthState::default();
    let app = app_with_runtime_state(runtime.clone());

    let initial = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(initial.status(), StatusCode::OK);

    runtime.record_relay_failure("temporary relay timeout");
    let transient = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(transient.status(), StatusCode::OK);

    runtime.record_relay_failure("relay still unavailable");
    runtime.record_relay_failure("relay still unavailable");
    let degraded = app
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(degraded.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn atbridge_readiness_ignores_processing_failures_from_bad_data() {
    let runtime = RuntimeHealthState::default();
    let app = app_with_runtime_state(runtime.clone());

    runtime.record_processing_failure("malformed relay frame");
    runtime.record_processing_failure("bad event payload");
    runtime.record_processing_failure("publisher rejected record");

    let response = app
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn atbridge_readiness_recovers_after_a_later_success() {
    let runtime = RuntimeHealthState::default();
    let app = app_with_runtime_state(runtime.clone());

    runtime.record_relay_failure("relay unavailable");
    runtime.record_relay_failure("relay unavailable");
    runtime.record_relay_failure("relay unavailable");

    let degraded = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(degraded.status(), StatusCode::SERVICE_UNAVAILABLE);

    runtime.record_success();

    let recovered = app
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(recovered.status(), StatusCode::OK);
}

#[tokio::test]
async fn atbridge_provision_route_requires_auth() {
    let response = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/provision")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"nostr_pubkey":"npub1alice","handle":"alice.divine.video"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn atbridge_readiness_isolates_transient_failures_across_components() {
    let runtime = RuntimeHealthState::new();
    let app = app_with_runtime_state(runtime.clone());

    runtime.record_component_failure(RuntimeComponent::RestIngest, "transient 503");
    runtime.record_component_failure(RuntimeComponent::LiveWorker, "transient db timeout");
    runtime.record_component_failure(RuntimeComponent::BackfillWorker, "transient db timeout");
    runtime.record_component_failure(RuntimeComponent::BackfillPlanner, "transient db timeout");

    let response = app
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn atbridge_readiness_prevents_healthy_component_from_masking_degraded_component() {
    let runtime = RuntimeHealthState::new();
    let app = app_with_runtime_state(runtime.clone());

    for _ in 0..3 {
        runtime.record_component_failure(RuntimeComponent::LiveWorker, "db error");
    }
    assert!(!runtime.is_ready());

    // A healthy REST ingest tick must not clear a degraded publish worker.
    runtime.record_component_success(RuntimeComponent::RestIngest);
    let still_degraded = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(still_degraded.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Readiness recovers once the degraded component itself succeeds.
    runtime.record_component_success(RuntimeComponent::LiveWorker);
    let recovered = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(recovered.status(), StatusCode::OK);

    // When two components are degraded, recovering one clears only that loop.
    for _ in 0..3 {
        runtime.record_component_failure(RuntimeComponent::LiveWorker, "db error");
        runtime.record_component_failure(RuntimeComponent::BackfillPlanner, "db error");
    }
    runtime.record_component_success(RuntimeComponent::LiveWorker);
    assert_eq!(
        runtime.component_consecutive_failures(RuntimeComponent::LiveWorker),
        0
    );
    assert_eq!(
        runtime.component_consecutive_failures(RuntimeComponent::BackfillPlanner),
        3
    );
    let partially_recovered = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        partially_recovered.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    runtime.record_component_success(RuntimeComponent::BackfillPlanner);
    let fully_recovered = app
        .oneshot(
            Request::builder()
                .uri("/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fully_recovered.status(), StatusCode::OK);
}

#[test]
fn atbridge_retry_delay_scales_independently_per_component() {
    let runtime = RuntimeHealthState::new();
    assert_eq!(runtime.next_retry_delay(), Duration::from_secs(2));
    assert_eq!(
        runtime.next_component_retry_delay(RuntimeComponent::LiveWorker),
        Duration::from_secs(2)
    );

    runtime.record_runtime_failure("general failure 1");
    runtime.record_runtime_failure("general failure 2");
    assert_eq!(runtime.next_retry_delay(), Duration::from_secs(4));
    assert_eq!(
        runtime.next_component_retry_delay(RuntimeComponent::LiveWorker),
        Duration::from_secs(2)
    );

    runtime.record_component_failure(RuntimeComponent::LiveWorker, "worker failure 1");
    runtime.record_component_failure(RuntimeComponent::LiveWorker, "worker failure 2");
    runtime.record_component_failure(RuntimeComponent::LiveWorker, "worker failure 3");
    assert_eq!(
        runtime.next_component_retry_delay(RuntimeComponent::LiveWorker),
        Duration::from_secs(8)
    );

    runtime.record_component_success(RuntimeComponent::LiveWorker);
    assert_eq!(
        runtime.next_component_retry_delay(RuntimeComponent::LiveWorker),
        Duration::from_secs(2)
    );
}
