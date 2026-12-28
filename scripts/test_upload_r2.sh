#!/usr/bin/env bash
# scripts/upload_r2.sh's own test: a fake `wrangler`, put first on PATH, stands in for the real
# one so this needs no Cloudflare access at all. Covers: which files get uploaded to latest/
# (and which don't — a stray non-parquet/meta.json file in out-dir must be ignored), the
# history/ upload, the 30-day retention boundary (which dates clean_history does and doesn't
# touch), that a wrangler failure — on either upload step — stops the script before anything
# later runs, and that every put/delete call carries --remote (TASKS.md T6: wrangler 4 writes to
# a throwaway local store instead of the real bucket without it).
#
#   ./scripts/test_upload_r2.sh
set -euo pipefail
cd "$(dirname "$0")/.."

UPLOAD="$(pwd)/scripts/upload_r2.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$TMP/bin" "$TMP/out"
echo "growth data" >"$TMP/out/growth.parquet"
echo "summary data" >"$TMP/out/summary.parquet"
echo '{"company_count": 5}' >"$TMP/out/meta.json"
echo "not uploaded" >"$TMP/out/notes.txt"
echo "duckdb file" >"$TMP/edgar.duckdb"

# Fixed so the retention-boundary assertions below don't depend on when this test happens to run.
TODAY="2026-12-28"

cat >"$TMP/bin/wrangler" <<'FAKE'
#!/usr/bin/env bash
# Fake wrangler for scripts/test_upload_r2.sh. Behavior is picked by $FAKE_WRANGLER_SCENARIO;
# every call is logged to $FAKE_WRANGLER_LOG so the test can check what was (and wasn't) run.
echo "$*" >>"$FAKE_WRANGLER_LOG"

if [ "$1" = "r2" ] && [ "$2" = "object" ] && [ "$3" = "put" ]; then
  case "$FAKE_WRANGLER_SCENARIO" in
    fail-latest-put)
      if [[ "$4" == *"/latest/"* ]]; then
        echo "simulated upload failure" >&2
        exit 1
      fi
      ;;
    fail-history-put)
      if [[ "$4" == *"/history/"* ]]; then
        echo "simulated upload failure" >&2
        exit 1
      fi
      ;;
  esac
  exit 0
fi

if [ "$1" = "r2" ] && [ "$2" = "object" ] && [ "$3" = "delete" ]; then
  if [ "$FAKE_WRANGLER_SCENARIO" = "fail-delete" ]; then
    echo "simulated delete failure" >&2
    exit 1
  fi
  exit 0
fi

echo "test bug: unexpected wrangler invocation: $*" >&2
exit 99
FAKE
chmod +x "$TMP/bin/wrangler"

export PATH="$TMP/bin:$PATH"
export FAKE_WRANGLER_LOG="$TMP/wrangler.log"
export UPLOAD_R2_TODAY="$TODAY"

pass=0
fail=0

# Runs upload_r2.sh under the given scenario, checks its exit code.
check() {
  local desc="$1" scenario="$2" expect_exit="$3"
  : >"$FAKE_WRANGLER_LOG"
  local got out
  if out=$(FAKE_WRANGLER_SCENARIO="$scenario" "$UPLOAD" test-bucket "$TMP/out" "$TMP/edgar.duckdb" 2>&1); then
    got=0
  else
    got=$?
  fi
  if [ "$got" = "$expect_exit" ]; then
    echo "ok   - $desc"
    pass=$((pass + 1))
  else
    echo "FAIL - $desc (expected exit $expect_exit, got $got)"
    echo "$out" | sed 's/^/       /'
    fail=$((fail + 1))
  fi
}

check_log() {
  local desc="$1" pattern="$2" should_contain="$3" # should_contain: yes|no
  local found=yes
  grep -q -- "$pattern" "$FAKE_WRANGLER_LOG" || found=no
  if [ "$found" = "$should_contain" ]; then
    echo "ok   - $desc"
    pass=$((pass + 1))
  else
    echo "FAIL - $desc (expected log to${should_contain:+ }$([ "$should_contain" = no ] && echo " not") contain '$pattern')"
    echo "       log was:"
    sed 's/^/       /' "$FAKE_WRANGLER_LOG"
    fail=$((fail + 1))
  fi
}

check_count() {
  local desc="$1" pattern="$2" expect="$3"
  local got
  got=$(grep -c -- "$pattern" "$FAKE_WRANGLER_LOG" || true)
  if [ "$got" = "$expect" ]; then
    echo "ok   - $desc"
    pass=$((pass + 1))
  else
    echo "FAIL - $desc (expected $expect matches of '$pattern', got $got)"
    fail=$((fail + 1))
  fi
}

# T6: wrangler 4's `r2 object put`/`delete` default to LOCAL storage unless --remote is given
# (confirmed separately: it succeeds with no Cloudflare credentials at all and prints "Resource
# location: local") — so every single put/delete call this script makes must carry --remote, or
# nightly.yml would silently write to a throwaway local store and never touch the real bucket.
check_all_remote() {
  local desc="put and delete calls all pass --remote"
  local line missing=0
  while IFS= read -r line; do
    case "$line" in
      "r2 object put "* | "r2 object delete "*)
        case " $line " in
          *" --remote "*) ;;
          *)
            echo "       missing --remote: $line" >&2
            missing=$((missing + 1))
            ;;
        esac
        ;;
    esac
  done <"$FAKE_WRANGLER_LOG"
  if [ "$missing" -eq 0 ]; then
    echo "ok   - $desc"
    pass=$((pass + 1))
  else
    echo "FAIL - $desc ($missing call(s) missing --remote, see above)"
    fail=$((fail + 1))
  fi
}

# 1. A normal run: uploads both parquet files and meta.json to latest/, never notes.txt; uploads
#    the duckdb file to history/<today>/; runs the retention cleanup.
check "a normal run succeeds" "ok" 0
check_log "  -> uploads growth.parquet to latest/" "test-bucket/latest/growth.parquet" yes
check_log "  -> uploads summary.parquet to latest/" "test-bucket/latest/summary.parquet" yes
check_log "  -> uploads meta.json to latest/" "test-bucket/latest/meta.json" yes
check_log "  -> never uploads notes.txt (not *.parquet or meta.json)" "notes.txt" no
check_log "  -> uploads the duckdb file to history/<today>/" "test-bucket/history/$TODAY/edgar.duckdb" yes
check_all_remote

# 2. The 30-day retention boundary: with today fixed at 2026-12-28, clean_history must delete
#    history dates 31..60 days old (2026-11-27 through 2026-10-29) and must NOT touch 30 days old
#    (2026-11-28, still inside retention) or 61 days old (2026-10-28, past the scan window).
check_log "  -> deletes the oldest date just past retention (31 days: 2026-11-27)" \
  "test-bucket/history/2026-11-27/edgar.duckdb" yes
check_log "  -> deletes the oldest date in the scan window (60 days: 2026-10-29)" \
  "test-bucket/history/2026-10-29/edgar.duckdb" yes
check_log "  -> does not touch a date still inside the 30-day retention (2026-11-28)" \
  "history/2026-11-28/" no
check_log "  -> does not scan past 60 days back (2026-10-28)" \
  "history/2026-10-28/" no
check_count "  -> deletes exactly 30 history dates (31..60 days old)" "r2 object delete" 30

# 3. A failure uploading to latest/ stops the script before the history upload or cleanup run.
check "a failure uploading to latest/ stops the script" "fail-latest-put" 1
check_log "  -> never uploads to history/" "history/" no
check_log "  -> never runs the cleanup delete" "object delete" no

# 4. A failure uploading the history file stops the script before cleanup runs (latest/ already
#    succeeded by then, which is fine — it's just re-uploaded, unchanged, next run).
check "a failure uploading to history/ stops the script" "fail-history-put" 1
check_log "  -> still attempted the latest/ uploads first" "latest/meta.json" yes
check_log "  -> never runs the cleanup delete" "object delete" no

# 5. A failure during cleanup still fails the overall script (a real delete error, as opposed to
#    deleting an already-gone/never-existed key, which the fake wrangler treats as success above).
check "a failure deleting an old history date fails the script" "fail-delete" 1

echo "upload_r2 tests: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
