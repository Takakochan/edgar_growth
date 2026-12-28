#!/usr/bin/env bash
set -euo pipefail

# TASKS.md T3: uploads one nightly export to R2 — out-dir's *.parquet and meta.json to
# latest/, and db-path (the duckdb file) to history/YYYY-MM-DD/ (today, UTC) — then deletes
# history/ dates older than RETENTION_DAYS.
#
# Usage: scripts/upload_r2.sh <bucket> <out-dir> <db-path>
#
# Never touches real Cloudflare on its own: called from nightly.yml with
# CLOUDFLARE_API_TOKEN/CLOUDFLARE_ACCOUNT_ID in the environment (read by wrangler itself, not by
# this script). Calls `wrangler` directly if it's on PATH (this is also how
# scripts/test_upload_r2.sh substitutes a fake one, by putting it first in PATH), otherwise
# falls back to `npx wrangler` — matches scripts/deploy_pages.sh's own convention. Any wrangler
# failure (upload or delete) stops the script immediately via set -e; a partially-done cleanup
# is harmless since delete is idempotent (see clean_history below).

if [ "$#" -ne 3 ]; then
  echo "usage: $0 <bucket> <out-dir> <db-path>" >&2
  exit 2
fi

bucket="$1"
out_dir="$2"
db_path="$3"

RETENTION_DAYS=30
# How many days past the retention boundary to keep re-checking on every run, so a handful of
# missed nightly runs still get cleaned up eventually without ever having to list the bucket
# (R2/wrangler has no `object list`, only get/put/delete on a known key) — deleting a key that's
# already gone, or never existed, is not an error, so re-attempting old dates every run is
# harmless, just some extra calls.
SCAN_DAYS=60

# Lets scripts/test_upload_r2.sh fix "today" for deterministic assertions about which history
# dates get deleted; nightly.yml never sets this, so it's always the real date there.
today="${UPLOAD_R2_TODAY:-$(date -u +%Y-%m-%d)}"

run_wrangler() {
  if command -v wrangler >/dev/null 2>&1; then
    wrangler "$@"
  else
    npx --yes wrangler "$@"
  fi
}

upload_latest() {
  local f name
  shopt -s nullglob
  for f in "$out_dir"/*.parquet "$out_dir"/meta.json; do
    [ -f "$f" ] || continue
    name=$(basename "$f")
    echo "uploading $f -> $bucket/latest/$name"
    run_wrangler r2 object put "$bucket/latest/$name" --file="$f"
  done
  shopt -u nullglob
}

upload_history() {
  echo "uploading $db_path -> $bucket/history/$today/edgar.duckdb"
  run_wrangler r2 object put "$bucket/history/$today/edgar.duckdb" --file="$db_path"
}

clean_history() {
  local i date_i
  for i in $(seq $((RETENTION_DAYS + 1)) "$SCAN_DAYS"); do
    date_i=$(date -u -d "$today - $i days" +%Y-%m-%d)
    echo "deleting (if present) $bucket/history/$date_i/edgar.duckdb (older than $RETENTION_DAYS days)"
    run_wrangler r2 object delete "$bucket/history/$date_i/edgar.duckdb"
  done
}

upload_latest
upload_history
clean_history
