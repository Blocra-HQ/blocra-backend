#!/usr/bin/env bash
# Publishes signed agent-payment snapshots to the report registry on TESTNET
# and records each publication with the backend (which checks the
# transaction on the network before accepting it).
#
#   scripts/publish-agent-snapshots.sh [API_BASE] [IDENTITY]
#
# API_BASE defaults to http://127.0.0.1:8080, IDENTITY to blocra-snapshots
# (create it with: stellar keys generate blocra-snapshots --network testnet --fund).
# Set PUBLIC_API to the public base URL serving these snapshots to store a
# link in the registry record; without it no link is stored.
# Testnet only: the network is fixed below.
set -euo pipefail

API="${1:-http://127.0.0.1:8080}"
ID="${2:-blocra-snapshots}"
NETWORK=testnet
AUTHOR="$(stellar keys address "$ID")"

json="$(curl -sf "$API/api/agent-payments/snapshots?limit=365")"
# Must match the backend's REPORT_REGISTRY_CONTRACT (default below).
REGISTRY="${REPORT_REGISTRY_CONTRACT:-CD7UABTKAOO2EZ2A543GIIHQED6PPMIPK2NU47W5GKCRDJ26UPZ45CPW}"

jq -c '.[] | select(.registry_tx_hash == null) | {day, payload_sha256}' <<<"$json" | while read -r s; do
  day="$(jq -r .day <<<"$s")"
  hash="$(jq -r .payload_sha256 <<<"$s")"
  echo "Publishing $day ($hash)"
  log="$(mktemp)"
  stellar contract invoke --id "$REGISTRY" --source "$ID" --network "$NETWORK" --send=yes -- \
    publish_report --author "$AUTHOR" --report_hash "$hash" \
    --title "Agent payments $day" --chain stellar --subject agent-payments \
    ${PUBLIC_API:+--uri "$PUBLIC_API/api/agent-payments/snapshots?day=$day"} 2>"$log" >/dev/null || { cat "$log"; rm -f "$log"; exit 1; }
  tx="$(grep -oE '[0-9a-f]{64}' "$log" | grep -v "$hash" | head -1)"
  rm -f "$log"
  echo "  tx $tx"
  curl -sf -X POST -H 'Content-Type: application/json' -d "{\"tx_hash\":\"$tx\"}" \
    "$API/api/agent-payments/snapshots/$day/publication" | jq -c '{day, registry_tx_hash}'
done
