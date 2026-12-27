#!/usr/bin/env bash

set -euo pipefail

# Cases set AUTO_DEPLOY_PRODUCTION themselves; ignore any value from the caller.
unset AUTO_DEPLOY_PRODUCTION

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
builder="$repo_root/scripts/build-deploy-payload.sh"
workflow="$repo_root/.github/workflows/docker.yml"
sha="0123456789abcdef0123456789abcdef01234567"
other_sha="fedcba9876543210fedcba9876543210fedcba98"
repository="divinevideo/divine-sky"

if ! command -v jq >/dev/null 2>&1; then
  echo "missing required command: jq" >&2
  exit 1
fi

expected_images='["divine-labeler","divine-feedgen","divine-atbridge","divine-handle-gateway"]'

assert_payload() {
  local name="$1"
  local event_name="$2"
  local ref="$3"
  local include_production_input="$4"
  local target_sha="$5"
  local ref_name="$6"
  local expected_environments="$7"
  local expected_auto_promote="$8"
  local payload

  payload="$(AUTO_DEPLOY_PRODUCTION="${AUTO_DEPLOY_PRODUCTION:-}" \
    bash "$builder" "$event_name" "$ref" "$include_production_input" "$target_sha" "$repository" "$ref_name")"

  jq -e \
    --argjson expected_environments "$expected_environments" \
    --argjson expected_images "$expected_images" \
    --arg expected_auto_promote "$expected_auto_promote" \
    --arg expected_tag "${target_sha:0:7}" \
    --arg expected_sha "$target_sha" \
    --arg expected_repo "$repository" \
    --arg expected_ref_name "$ref_name" \
    '
    .event_type == "image-deploy" and
    .client_payload.application == "divine-sky" and
    .client_payload.environments == $expected_environments and
    ([.client_payload.images[].name] == $expected_images) and
    (.client_payload.images | all(.tag == $expected_tag)) and
    .client_payload.source_repo == $expected_repo and
    .client_payload.source_sha == $expected_sha and
    .client_payload.source_ref == $expected_ref_name and
    (
      if $expected_auto_promote == "true" then
        .client_payload.auto_promote == true
      else
        (.client_payload | has("auto_promote") | not)
      end
    )
    ' >/dev/null <<<"$payload" || {
    echo "FAIL: $name" >&2
    echo "Payload: $payload" >&2
    exit 1
  }

  echo "PASS: $name"
}

assert_rejects() {
  local name="$1"
  shift
  if AUTO_DEPLOY_PRODUCTION="${AUTO_DEPLOY_PRODUCTION:-}" bash "$builder" "$@" >/dev/null 2>&1; then
    echo "FAIL: $name (expected non-zero exit)" >&2
    exit 1
  fi
  echo "PASS: $name"
}

assert_payload \
  "push to main deploys staging only when auto-deploy is unset" \
  "push" "refs/heads/main" "false" "$sha" "main" \
  '["staging"]' "false"

AUTO_DEPLOY_PRODUCTION=true assert_payload \
  "push to main deploys staging and production when auto-deploy is on" \
  "push" "refs/heads/main" "false" "$sha" "main" \
  '["staging","production"]' "true"

AUTO_DEPLOY_PRODUCTION=false assert_payload \
  "push to main excludes production when auto-deploy is off" \
  "push" "refs/heads/main" "false" "$sha" "main" \
  '["staging"]' "false"

AUTO_DEPLOY_PRODUCTION=1 assert_payload \
  "push to main requires exact true for auto-deploy" \
  "push" "refs/heads/main" "false" "$sha" "main" \
  '["staging"]' "false"

AUTO_DEPLOY_PRODUCTION=true assert_payload \
  "auto-deploy does not cover pushes to non-main branches" \
  "push" "refs/heads/feature" "false" "$sha" "feature" \
  '["staging"]' "false"

AUTO_DEPLOY_PRODUCTION=true assert_payload \
  "auto-deploy does not cover manual runs without opt-in" \
  "workflow_dispatch" "refs/heads/main" "false" "$sha" "main" \
  '["staging"]' "false"

AUTO_DEPLOY_PRODUCTION=true assert_payload \
  "manual run with empty include_production defaults to staging only" \
  "workflow_dispatch" "refs/heads/main" "" "$sha" "main" \
  '["staging"]' "false"

AUTO_DEPLOY_PRODUCTION=false assert_payload \
  "manual run with include_production deploys production even when auto-deploy is off" \
  "workflow_dispatch" "refs/heads/main" "true" "$sha" "main" \
  '["staging","production"]' "true"

AUTO_DEPLOY_PRODUCTION=false assert_payload \
  "manual run from non-main branch does not deploy production" \
  "workflow_dispatch" "refs/heads/feature" "true" "$sha" "feature" \
  '["staging"]' "false"

AUTO_DEPLOY_PRODUCTION=false assert_payload \
  "manual run for an explicit ref uses the resolved target SHA" \
  "workflow_dispatch" "refs/heads/main" "true" "$other_sha" "main" \
  '["staging","production"]' "true"

assert_rejects "rejects short SHA" \
  "push" "refs/heads/main" "false" "0123456" "$repository" "main"

assert_rejects "rejects uppercase SHA" \
  "push" "refs/heads/main" "false" "0123456789ABCDEF0123456789ABCDEF01234567" "$repository" "main"

assert_rejects "rejects invalid include_production value" \
  "workflow_dispatch" "refs/heads/main" "yes" "$sha" "$repository" "main"

assert_rejects "rejects empty repository" \
  "push" "refs/heads/main" "false" "$sha" "" "main"

assert_rejects "rejects missing arguments" \
  "push" "refs/heads/main"

# Keep the builder's image list aligned with the docker build matrix.
matrix_images="$(
  awk '/^[[:space:]]*- image: / { print $3 }' "$workflow" | jq -R . | jq -cs .
)"
if [[ "$matrix_images" != "$expected_images" ]]; then
  echo "FAIL: docker.yml matrix images ($matrix_images) do not match builder images ($expected_images)" >&2
  exit 1
fi
echo "PASS: docker.yml matrix matches builder image list"
