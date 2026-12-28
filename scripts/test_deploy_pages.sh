#!/usr/bin/env bash
# scripts/deploy_pages.sh's own test: a fake `wrangler`, put first on PATH, stands in for the
# real one (and for jq's input it produces) so this needs no Cloudflare access at all. Covers:
# the project already existing, the project missing, the project missing but created by another
# run in the meantime (code 8000002 on create — must not be treated as an error), another error
# on create (must stop before deploying), and the 25 MiB-per-file size check.
#
#   ./scripts/test_deploy_pages.sh
set -euo pipefail
cd "$(dirname "$0")/.."

DEPLOY="$(pwd)/scripts/deploy_pages.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$TMP/bin" "$TMP/site_data" "$TMP/oversized_data"
echo "small file" >"$TMP/site_data/a.parquet"
truncate -s 26M "$TMP/oversized_data/big.parquet"

cat >"$TMP/bin/wrangler" <<'FAKE'
#!/usr/bin/env bash
# Fake wrangler for scripts/test_deploy_pages.sh. Behavior is picked by $FAKE_WRANGLER_SCENARIO;
# every call is logged to $FAKE_WRANGLER_LOG so the test can check what was (and wasn't) run.
echo "$*" >>"$FAKE_WRANGLER_LOG"

if [ "$1" = "pages" ] && [ "$2" = "project" ] && [ "$3" = "list" ]; then
  if [ "$FAKE_WRANGLER_SCENARIO" = "exists" ]; then
    echo '[{"name": "edgar-growth"}]'
  else
    echo '[]'
  fi
  exit 0
fi

if [ "$1" = "pages" ] && [ "$2" = "project" ] && [ "$3" = "create" ]; then
  case "$FAKE_WRANGLER_SCENARIO" in
    missing)
      echo "Created project edgar-growth."
      exit 0
      ;;
    create-conflict)
      echo "A request to the Cloudflare API (/accounts/.../pages/projects) failed." >&2
      echo "[code: 8000002] A project with this name already exists." >&2
      exit 1
      ;;
    create-other-error)
      echo "A request to the Cloudflare API failed." >&2
      echo "[code: 10000] Authentication error." >&2
      exit 1
      ;;
    *)
      echo "test bug: unexpected scenario '$FAKE_WRANGLER_SCENARIO' for a create call" >&2
      exit 99
      ;;
  esac
fi

if [ "$1" = "pages" ] && [ "$2" = "deploy" ]; then
  echo "deployed $3 to project $4 branch $5"
  exit 0
fi

echo "test bug: unexpected wrangler invocation: $*" >&2
exit 99
FAKE
chmod +x "$TMP/bin/wrangler"

export PATH="$TMP/bin:$PATH"
export FAKE_WRANGLER_LOG="$TMP/wrangler.log"

pass=0
fail=0

# Runs deploy_pages.sh against $TMP/site_data under the given scenario, checks its exit code,
# and (if given) checks that the wrangler call log does/doesn't contain a substring.
check() {
  local desc="$1" scenario="$2" expect_exit="$3" data_dir="${4:-$TMP/site_data}"
  : >"$FAKE_WRANGLER_LOG"
  local got out
  if out=$(FAKE_WRANGLER_SCENARIO="$scenario" "$DEPLOY" edgar-growth main "$data_dir" 2>&1); then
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

# 1. Project already exists: no create call, deploy still runs.
check "project already exists" "exists" 0
check_log "  -> does not try to create it" "project create" no
check_log "  -> still deploys" "pages deploy" yes

# 2. Project missing: gets created, then deployed.
check "project missing" "missing" 0
check_log "  -> creates it" "project create" yes
check_log "  -> deploys after creating" "pages deploy" yes

# 3. Project missing, but another run created it first (code 8000002 on create): not an error.
check "create races another run (code 8000002)" "create-conflict" 0
check_log "  -> attempted create" "project create" yes
check_log "  -> deploys anyway" "pages deploy" yes

# 4. Some other error on create: stop, never deploy.
check "create fails for an unrelated reason" "create-other-error" 1
check_log "  -> attempted create" "project create" yes
check_log "  -> never deploys" "pages deploy" no

# 5. 25 MiB-per-file check: refuses before calling wrangler at all.
check "a file at/over the 25 MiB limit is refused" "missing" 1 "$TMP/oversized_data"
check_log "  -> never calls wrangler" "." no

echo "deploy_pages tests: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
