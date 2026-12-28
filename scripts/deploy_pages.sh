#!/usr/bin/env bash
set -euo pipefail

# Deploys a directory to Cloudflare Pages via wrangler. Shared by nightly.yml and
# deploy-site.yml so the "does the project already exist" check and the 25 MiB-per-file limit
# are each written once instead of copy-pasted into both workflows.
#
# Usage: scripts/deploy_pages.sh <project-name> <branch> <deploy-dir>
#
# Needs CLOUDFLARE_API_TOKEN / CLOUDFLARE_ACCOUNT_ID in the environment (read by wrangler
# itself, not by this script) and `jq` on PATH. Calls `wrangler` directly if it's on PATH (this
# is also how scripts/test_deploy_pages.sh substitutes a fake one, by putting it first in PATH),
# otherwise falls back to `npx wrangler` — production CI has no wrangler installed globally.

if [ "$#" -ne 3 ]; then
  echo "usage: $0 <project-name> <branch> <deploy-dir>" >&2
  exit 2
fi

project="$1"
branch="$2"
dir="$3"

run_wrangler() {
  if command -v wrangler >/dev/null 2>&1; then
    wrangler "$@"
  else
    npx --yes wrangler "$@"
  fi
}

check_file_sizes() {
  # 25 MiB is Cloudflare Pages' Direct Upload limit, per file.
  local limit=$((25 * 1024 * 1024))
  local f size
  while IFS= read -r -d '' f; do
    size=$(stat -c%s "$f")
    if [ "$size" -ge "$limit" ]; then
      echo "refusing to deploy: $f is $size bytes, at or over the 25 MiB Cloudflare Pages per-file limit" >&2
      exit 1
    fi
  done < <(find "$dir" -type f -print0)
}

project_exists() {
  run_wrangler pages project list --json | jq -e --arg name "$project" '.[] | select(.name == $name)' >/dev/null
}

ensure_project() {
  if project_exists; then
    echo "Cloudflare Pages project '$project' already exists"
    return
  fi
  echo "Cloudflare Pages project '$project' not found — creating it"
  local output status
  output=$(run_wrangler pages project create "$project" --production-branch "$branch" 2>&1) && status=0 || status=$?
  if [ "$status" -eq 0 ]; then
    echo "$output"
    return
  fi
  # code 8000002 is Cloudflare's "a project with this name already exists" — another run (or a
  # stale check above) beat us to creating it, which is fine, not an error.
  if echo "$output" | grep -q 'code: 8000002'; then
    echo "$output"
    echo "project '$project' already exists (code 8000002); continuing"
    return
  fi
  echo "$output" >&2
  echo "failed to create Cloudflare Pages project '$project'" >&2
  exit "$status"
}

check_file_sizes
ensure_project
run_wrangler pages deploy "$dir" --project-name="$project" --branch="$branch"
