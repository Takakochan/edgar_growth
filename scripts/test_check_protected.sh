#!/usr/bin/env bash
# scripts/check_protected.sh 自体のテスト：一時 git リポジトリを作り、Claude のコミット（メッセージに
# "Co-Authored-By: Claude" を含む）が守るファイル／CLAUDE.md の「人が確認したこと」節を変えたときだけ
# 落ちる（exit 1）こと、人のコミットなら同じ変更でも通る（exit 0）ことを確かめる。
#
#   ./scripts/test_check_protected.sh
set -euo pipefail
cd "$(dirname "$0")/.."

CHECK="$(pwd)/scripts/check_protected.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

git -C "$TMP" init -q -b main
git -C "$TMP" config user.email "test@example.com"
git -C "$TMP" config user.name "Test"

mkdir -p "$TMP/tests" "$TMP/src"
cat >"$TMP/tests/expected.csv" <<'EOF'
ticker,metric,year,value
AAPL,revenue,2020,100
EOF
cat >"$TMP/src/verify.rs" <<'EOF'
fn main() {}
EOF
cat >"$TMP/src/main.rs" <<'EOF'
fn main() {}
EOF
cat >"$TMP/CLAUDE.md" <<'EOF'
# repo

## 守ること

- do things

## 済んだこと

stuff got done.

人が確認したこと：
- fact one
EOF
git -C "$TMP" add -A
git -C "$TMP" commit -q -m "baseline"

claude_commit() {
  git -C "$TMP" commit -aqm "$(printf '%s\n\nCo-Authored-By: Claude Sonnet 5 <noreply@anthropic.com>' "$1")"
}
human_commit() {
  git -C "$TMP" commit -aqm "$1"
}

pass=0
fail=0
check() {
  local desc="$1" expect="$2" range="$3" out got
  # Intentionally unquoted: `range` may carry more than one rev-list argument
  # (e.g. "--max-count=20 HEAD"), so it must word-split into separate argv entries.
  if out=$(REPO_DIR="$TMP" "$CHECK" $range 2>&1); then got=0; else got=$?; fi
  if [ "$got" = "$expect" ]; then
    echo "ok   - $desc"
    pass=$((pass + 1))
  else
    echo "FAIL - $desc (expected exit $expect, got $got)"
    echo "$out" | sed 's/^/       /'
    fail=$((fail + 1))
  fi
}

# 1. Claude のコミットが守るファイル（CSV）を変える → 落ちる。
echo "100,extra" >>"$TMP/tests/expected.csv"
claude_commit "edit expected.csv"
check "Claude commit touching tests/expected.csv" 1 "HEAD~1..HEAD"

# 2. 人のコミットが同じファイルを変える → 通る。
echo "200,extra2" >>"$TMP/tests/expected.csv"
human_commit "edit expected.csv by hand"
check "human commit touching tests/expected.csv" 0 "HEAD~1..HEAD"

# 3. Claude のコミットが src/verify.rs を変える → 落ちる。
echo "// tweak" >>"$TMP/src/verify.rs"
claude_commit "tweak verify.rs"
check "Claude commit touching src/verify.rs" 1 "HEAD~1..HEAD"

# 4. Claude のコミットが守られていないファイルを変える → 通る。
echo "// tweak" >>"$TMP/src/main.rs"
claude_commit "tweak main.rs"
check "Claude commit touching an unprotected file" 0 "HEAD~1..HEAD"

# 5. Claude のコミットが CLAUDE.md の守られていない節を変える → 通る。
sed -i 's/- do things/- do things, carefully/' "$TMP/CLAUDE.md"
claude_commit "edit an unprotected CLAUDE.md section"
check "Claude commit touching an unprotected CLAUDE.md section" 0 "HEAD~1..HEAD"

# 6. Claude のコミットが「人が確認したこと」節を変える → 落ちる。
sed -i 's/- fact one/- fact one, rewritten/' "$TMP/CLAUDE.md"
claude_commit "edit the protected CLAUDE.md section"
check "Claude commit touching the protected CLAUDE.md section" 1 "HEAD~1..HEAD"

# 7. Claude のコミットが「人が確認したこと」節に書き足す（新しい行を追加）→ 落ちる。
sed -i '/- fact one, rewritten/a - fact two (added by AI)' "$TMP/CLAUDE.md"
claude_commit "add a fact to the protected CLAUDE.md section"
check "Claude commit adding a line to the protected CLAUDE.md section" 1 "HEAD~1..HEAD"

# 8. 最初のコミット（親なし）そのものが対象範囲に入っても、落ちずに扱える。
check "range covering the parentless baseline commit too" 1 "--max-count=20 HEAD"

# 9. scripts/approved_commits.txt にある（人が後から個別に認めた）コミットは、守るファイルを
#    変えていても対象から外れる。
echo "500,extra5" >>"$TMP/tests/expected.csv"
claude_commit "edit expected.csv (to be approved after the fact)"
approved_sha=$(git -C "$TMP" rev-parse HEAD)
mkdir -p "$TMP/scripts"
cat >"$TMP/scripts/approved_commits.txt" <<EOF
# test fixture
$approved_sha approved for this test
EOF
check "a commit listed in approved_commits.txt is skipped even though it touches a protected file" 0 "HEAD~1..HEAD"

# 10. approved_commits.txt にない（認めていない）コミットは、同じ守るファイルを変えても今までどおり落ちる。
echo "600,extra6" >>"$TMP/tests/expected.csv"
claude_commit "edit expected.csv (not approved)"
check "a commit not listed in approved_commits.txt still fails" 1 "HEAD~1..HEAD"

# 11. approved_commits.txt 自体も守るファイル：Claude のコミットが変えたら落ちる。
echo "# tampering" >>"$TMP/scripts/approved_commits.txt"
git -C "$TMP" add scripts/approved_commits.txt # test 9 created it but never committed it
claude_commit "edit approved_commits.txt itself"
check "Claude commit touching approved_commits.txt itself" 1 "HEAD~1..HEAD"

echo "check_protected tests: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
