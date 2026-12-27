#!/usr/bin/env bash

set -euo pipefail

# Builds the repository_dispatch payload that triggers divine-iac-coreconfig's
# image-deploy workflow for the four divine-sky services.
#
# divine-sky has staging and production overlays only (no poc). A push to main
# deploys staging, and production too while AUTO_DEPLOY_PRODUCTION is "true".
# Manual workflow_dispatch runs deploy production only when opted in explicitly.

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ "${1:-}" == "--self-test" ]]; then
  exec bash "$repo_root/scripts/tests/build-deploy-payload.sh"
fi

if [[ $# -ne 6 ]]; then
  echo "usage: $0 <event-name> <ref> <include-production> <sha> <repository> <ref-name>" >&2
  exit 2
fi

event_name="$1"
ref="$2"
include_production_input="$3"
sha="$4"
repository="$5"
ref_name="$6"

if [[ ! "$sha" =~ ^[0-9a-f]{40}$ ]]; then
  echo "sha must be a 40-character lowercase hex commit SHA (got '$sha')" >&2
  exit 2
fi

if [[ -z "$repository" || -z "$ref_name" ]]; then
  echo "repository and ref-name must be non-empty" >&2
  exit 2
fi

case "$include_production_input" in
  "" | "true" | "false") ;;
  *)
    echo "include-production must be 'true', 'false', or empty (got '$include_production_input')" >&2
    exit 2
    ;;
esac

# A push to main deploys production too while the repository variable
# AUTO_DEPLOY_PRODUCTION is "true". Set it to anything else to pause automatic
# production deploys without editing this workflow.
auto_deploy_production="${AUTO_DEPLOY_PRODUCTION:-false}"

include_production=false
if [[ "$ref" == "refs/heads/main" ]] && {
  [[ "$event_name" == "workflow_dispatch" && "$include_production_input" == "true" ]] ||
    [[ "$event_name" == "push" && "$auto_deploy_production" == "true" ]]
}; then
  include_production=true
fi

if [[ "$include_production" == "true" ]]; then
  environments='["staging","production"]'
else
  environments='["staging"]'
fi

payload="$(
  jq -cn \
    --argjson environments "$environments" \
    --arg image_tag "${sha:0:7}" \
    --arg repository "$repository" \
    --arg sha "$sha" \
    --arg ref_name "$ref_name" \
    --argjson include_production "$include_production" \
    '{
      event_type: "image-deploy",
      client_payload: (
        {
          application: "divine-sky",
          environments: $environments,
          images: [
            {name: "divine-labeler", tag: $image_tag},
            {name: "divine-feedgen", tag: $image_tag},
            {name: "divine-atbridge", tag: $image_tag},
            {name: "divine-handle-gateway", tag: $image_tag}
          ],
          source_repo: $repository,
          source_sha: $sha,
          source_ref: $ref_name
        }
        + if $include_production then {auto_promote: true} else {} end
      )
    }'
)"

if ! jq -e '
  .event_type == "image-deploy" and
  .client_payload.application == "divine-sky" and
  (.client_payload.environments | all(. == "staging" or . == "production")) and
  (.client_payload.images | length == 4) and
  (
    if (.client_payload.environments | index("production")) != null then
      .client_payload.auto_promote == true
    else
      (.client_payload | has("auto_promote") | not)
    end
  )
' >/dev/null <<<"$payload"; then
  echo "generated payload violated divine-sky deploy contract" >&2
  exit 1
fi

printf '%s\n' "$payload"
