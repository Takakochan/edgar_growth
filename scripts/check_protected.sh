#!/usr/bin/env bash
# 守るファイルのチェック：与えた git rev-list の引数が選ぶコミットのうち、メッセージに
# "Co-Authored-By: Claude" を含むもの（= Claude が作ったコミット）が次のどれかを変えていたら、
# コミットとファイル名を出して exit 1。人のコミットは何を変えても対象外。
#   - tests/expected.csv, tests/allowlist.csv, tests/llm_expected.csv, src/verify.rs, scripts/check_protected.sh, scripts/test_r2_serving.py
#   - CLAUDE.md の「人が確認したこと」の節（次の「## 」見出しまで。ほかの節の変更は可）
#
#   ./scripts/check_protected.sh origin/main..HEAD
#   ./scripts/check_protected.sh --max-count=20 HEAD
#   REPO_DIR=/path/to/other/repo ./scripts/check_protected.sh HEAD~3..HEAD   # テスト用
set -euo pipefail

if [ "$#" -lt 1 ]; then
  echo "usage: $0 <git-rev-list-args...>   (例: origin/main..HEAD / --max-count=20 HEAD)" >&2
  exit 2
fi

REPO_DIR="${REPO_DIR:-.}"
# git が常に認識する「空の木」。親を持たない最初のコミットの「親」として使う。
EMPTY_TREE=4b825dc642cb6eb9a060e54bf8d69288fbee4904

PROTECTED_FILES=(
  tests/expected.csv
  scripts/check_protected.sh
  scripts/test_r2_serving.py
  tests/allowlist.csv
  tests/llm_expected.csv
  src/verify.rs
)

git_c() { git -C "$REPO_DIR" "$@"; }

# CLAUDE.md の「人が確認したこと」節だけを取り出す（見出し自身が「## 」付きでも無くても拾う。
# 実際のファイルは「## 」無しの平文見出し）。節が無い・ファイルが無い revision なら空文字。
#
# 行頭からの一致だけを見る（末尾のコロン有無などは問わない）： システムの awk（mawk）は UTF-8
# を1文字として扱わないので、`.` や `[:：]` のような文字クラス／任意1文字マッチを多バイト文字と
# 組み合わせると、その文字の途中バイトでマッチが壊れる。固定文字列の前方一致だけならバイト単位の
# 比較として正しく動くので、それだけを使う。
extract_section() {
  git_c show "${1}:CLAUDE.md" 2>/dev/null | awk '
    /^#*[ \t]*人が確認したこと/ { in_section = 1; print; next }
    in_section && /^## / { exit }
    in_section { print }
  '
}

fail=0
while IFS= read -r commit; do
  [ -n "$commit" ] || continue

  message=$(git_c log -1 --format=%B "$commit")
  grep -qF "Co-Authored-By: Claude" <<<"$message" || continue

  if parent=$(git_c rev-parse "${commit}^" 2>/dev/null); then
    :
  else
    parent="$EMPTY_TREE"
  fi
  changed=$(git_c diff-tree --no-commit-id --name-only -r "$parent" "$commit")

  for f in "${PROTECTED_FILES[@]}"; do
    if grep -qxF "$f" <<<"$changed"; then
      echo "FAIL: $commit changed protected file: $f"
      fail=1
    fi
  done

  if grep -qxF "CLAUDE.md" <<<"$changed"; then
    before=$(extract_section "$parent")
    after=$(extract_section "$commit")
    if [ "$before" != "$after" ]; then
      echo "FAIL: $commit changed protected file: CLAUDE.md (「人が確認したこと」節)"
      fail=1
    fi
  fi
done < <(git_c rev-list "$@")

exit "$fail"
