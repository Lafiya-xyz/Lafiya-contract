#!/usr/bin/env bash
# Lafiya - Sandbox seed data (issue #928).
#
# Seeds a freshly deployed local ("standalone") sandbox with a couple of
# attesters, one facility, an attester/facility affiliation, and two sample
# attestations, so a fresh clone has something to look at immediately.
#
# Not meant to be run standalone against an arbitrary network -- it is
# called by scripts/sandbox-up.sh right after deployment, with the deployed
# contract IDs and the funded deployer/admin identity passed in via env vars:
#   LAFIYA_ATTESTER_REGISTRY_ID, LAFIYA_ATTESTATION_REGISTRY_ID,
#   LAFIYA_FACILITY_REGISTRY_ID, LAFIYA_DEPLOYER_ADDR
#
# Usage (normally invoked by sandbox-up.sh, not directly):
#   ./scripts/sandbox-seed.sh <compose-file> <repo-root>

set -euo pipefail

COMPOSE_FILE="${1:?usage: sandbox-seed.sh <compose-file> <repo-root>}"
REPO_ROOT="${2:?usage: sandbox-seed.sh <compose-file> <repo-root>}"
PASSPHRASE="Standalone Network ; February 2017"
RPC_URL="http://stellar:8000/soroban/rpc"

: "${LAFIYA_ATTESTER_REGISTRY_ID:?}"
: "${LAFIYA_ATTESTATION_REGISTRY_ID:?}"
: "${LAFIYA_FACILITY_REGISTRY_ID:?}"
: "${LAFIYA_DEPLOYER_ADDR:?}"

compose() {
    docker compose -f "$COMPOSE_FILE" --project-directory "$REPO_ROOT" "$@"
}

dev_exec() {
    compose exec -T dev bash -lc "$1"
}

invoke() {
    local contract_id="$1" source="$2"
    shift 2
    dev_exec "stellar contract invoke --id ${contract_id} --rpc-url ${RPC_URL} --network-passphrase '${PASSPHRASE}' --source ${source} -- $*"
}

echo "    generating attester1, attester2, patient1..."
for name in attester1 attester2 patient1; do
    dev_exec "stellar keys generate ${name} --no-fund --overwrite 2>/dev/null || true"
done
ATTESTER1_ADDR="$(dev_exec "stellar keys address attester1" | tr -d '\r\n')"
ATTESTER2_ADDR="$(dev_exec "stellar keys address attester2" | tr -d '\r\n')"
PATIENT1_ADDR="$(dev_exec "stellar keys address patient1" | tr -d '\r\n')"
dev_exec "curl -sf 'http://stellar:8000/friendbot?addr=${ATTESTER1_ADDR}' >/dev/null"
dev_exec "curl -sf 'http://stellar:8000/friendbot?addr=${ATTESTER2_ADDR}' >/dev/null"
echo "      attester1: $ATTESTER1_ADDR"
echo "      attester2: $ATTESTER2_ADDR"
echo "      patient1:  $PATIENT1_ADDR (unfunded -- never signs a transaction)"

echo "    allowlisting attester1 and attester2..."
invoke "$LAFIYA_ATTESTER_REGISTRY_ID" deployer add_attester --registrar "$LAFIYA_DEPLOYER_ADDR" --attester "$ATTESTER1_ADDR"
invoke "$LAFIYA_ATTESTER_REGISTRY_ID" deployer add_attester --registrar "$LAFIYA_DEPLOYER_ADDR" --attester "$ATTESTER2_ADDR"

echo "    enrolling a sample facility..."
LICENSE_HASH="$(printf 'lafiya-sandbox-facility-license' | dev_exec "sha256sum" | cut -d' ' -f1)"
ENROLL_OUT="$(invoke "$LAFIYA_FACILITY_REGISTRY_ID" deployer enroll_facility \
    --license_hash "$LICENSE_HASH" \
    --region Lagos \
    --jurisdiction NG \
    --issuing_authority 'Federal Ministry of Health' \
    --facility_code SANDBOX-0001)"
echo "      facility enrolled (id): $ENROLL_OUT"
FACILITY_NUM_ID="$(printf '%s' "$ENROLL_OUT" | tr -dc '0-9')"

echo "    affiliating attester1 with the facility..."
invoke "$LAFIYA_FACILITY_REGISTRY_ID" deployer affiliate_attester --facility_id "$FACILITY_NUM_ID" --attester "$ATTESTER1_ADDR"

echo "    recording two sample attestations..."
RECORD_HASH_1="$(printf 'lafiya-sandbox-record-1' | dev_exec "sha256sum" | cut -d' ' -f1)"
RECORD_HASH_2="$(printf 'lafiya-sandbox-record-2' | dev_exec "sha256sum" | cut -d' ' -f1)"
invoke "$LAFIYA_ATTESTATION_REGISTRY_ID" attester1 attest --attester "$ATTESTER1_ADDR" --patient "$PATIENT1_ADDR" --record_hash "$RECORD_HASH_1"
invoke "$LAFIYA_ATTESTATION_REGISTRY_ID" attester2 attest --attester "$ATTESTER2_ADDR" --patient "$PATIENT1_ADDR" --record_hash "$RECORD_HASH_2"

echo "    seed data done."
