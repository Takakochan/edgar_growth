#!/usr/bin/env bash
set -euo pipefail

# TASKS.md T3: uploads one nightly export to R2 — out-dir's *.parquet and meta.json to
# latest/, and db-path (the duckdb file) to history/YYYY-MM-DD/ (today, UTC) — then deletes
# history/ dates older than RETENTION_DAYS.
#
# Usage: scripts/upload_r2.sh <bucket> <out-dir> <db-path>
#
# Called from nightly.yml with CLOUDFLARE_API_TOKEN/CLOUDFLARE_ACCOUNT_ID in the environment
# (read by wrangler itself, not by this script). Calls `wrangler` directly if it's on PATH (this
# is also how scripts/test_upload_r2.sh substitutes a fake one, by putting it first in PATH),
# otherwise falls back to `npx wrangler@$WRANGLER_PKG_VERSION` — pinned, like
# scripts/test_r2_serving.py's own WRANGLER_PKG, so a new wrangler release can't silently change
# what this does. Any wrangler failure (upload or delete) stops the script immediately via
# set -e; a partially-done cleanup is harmless since delete is idempotent (see clean_history
# below).
#
# Every put/delete passes --remote: wrangler 4's `r2 object put`/`delete` default to the LOCAL
# (Miniflare-backed) storage used for `wrangler dev`/`pages dev` emulation when neither --local
# nor --remote is given — confirmed by running one with no Cloudflare credentials at all and
# seeing it print "Resource location: local" and succeed anyway. Without --remote this script
# would silently write to a throwaway local store inside the CI runner on every run, never
# touching the real bucket, while still reporting success.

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

WRANGLER_PKG_VERSION="4.177.0" # keep in sync with scripts/test_r2_serving.py's WRANGLER_PKG

run_wrangler() {
  if command -v wrangler >/dev/null 2>&1; then
    wrangler "$@"
  else
    npx --yes "wrangler@$WRANGLER_PKG_VERSION" "$@"
  fi
}

upload_latest() {
  local f name
  shopt -s nullglob
  for f in "$out_dir"/*.parquet "$out_dir"/meta.json; do
    [ -f "$f" ] || continue
    name=$(basename "$f")
    echo "uploading $f -> $bucket/latest/$name"
    run_wrangler r2 object put "$bucket/latest/$name" --remote --file="$f"
  done
  shopt -u nullglob
}

upload_history() {
  echo "uploading $db_path -> $bucket/history/$today/edgar.duckdb"
  run_wrangler r2 object put "$bucket/history/$today/edgar.duckdb" --remote --file="$db_path"
}

clean_history() {
  local i date_i
  for i in $(seq $((RETENTION_DAYS + 1)) "$SCAN_DAYS"); do
    date_i=$(date -u -d "$today - $i days" +%Y-%m-%d)
    echo "deleting (if present) $bucket/history/$date_i/edgar.duckdb (older than $RETENTION_DAYS days)"
    run_wrangler r2 object delete "$bucket/history/$date_i/edgar.duckdb" --remote
  done
}

upload_latest
upload_history
clean_history
