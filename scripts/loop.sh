#!/usr/bin/env bash
# 開発ループ：テスト → ビルド → テスト用の数社を取り込む → verify。
# 終了コード 0 = 合格。1 = verify が FAIL を出した。2 = 準備不足（データがない等）。
#
#   ./scripts/loop.sh          # 通常
#   REFRESH=1 ./scripts/loop.sh  # data/companyfacts.zip から tests/fixtures を作り直す
set -euo pipefail
cd "$(dirname "$0")/.."

FIX=tests/fixtures
LOG=data/loop.log
mkdir -p data
exec > >(tee "$LOG") 2>&1

# expected.csv に出てくる ticker が対象（コメント行とヘッダーを除く）
TICKERS=$(grep -v '^#' tests/expected.csv | tail -n +2 | cut -d, -f1 | sort -u | tr '\n' ' ')
echo "tickers: $TICKERS"

# ---- Python の依存（scripts/test_site_queries.py が使う duckdb）が入っているか確認。
# 入っていないと pass 1 まで進んでから "site queries" のステップで初めて気づくことになる
# （実際に GitHub Actions の nightly でこれが起きた：手元では別に pip install 済みだった）。
echo "== python requirements"
python3 -I -c "import duckdb" 2>/dev/null || {
  echo "Python の 'duckdb' パッケージが入っていません。pip install -r scripts/requirements.txt を実行してください。"
  exit 2
}

# ---- 守るファイルのチェック（scripts/check_protected.sh）自体のテスト
echo "== check_protected"
./scripts/test_check_protected.sh

# ---- Cloudflare Pages へのデプロイ（scripts/deploy_pages.sh）自体のテスト。偽の wrangler を使うので
# Cloudflare へは一切アクセスしない。
echo "== deploy_pages"
./scripts/test_deploy_pages.sh

# ---- R2 へのアップロード（scripts/upload_r2.sh、TASKS.md T3）自体のテスト。偽の wrangler を使うので
# Cloudflare へは一切アクセスしない。
echo "== upload_r2"
./scripts/test_upload_r2.sh

# ---- fixtures（対象企業の companyfacts JSON と ticker 表）
if [ "${REFRESH:-0}" = 1 ] || [ ! -f "$FIX/company_tickers.json" ]; then
  for f in data/companyfacts.zip data/company_tickers.json; do
    [ -f "$f" ] || { echo "missing $f — README の手順で SEC からダウンロードしてください"; exit 2; }
  done
  rm -rf "$FIX" && mkdir -p "$FIX"
  CIKS=""
  for t in $TICKERS; do
    cik=$(jq -r --arg t "$t" '[.[] | select(.ticker == $t) | .cik_str][0] // empty' data/company_tickers.json)
    [ -n "$cik" ] || { echo "ticker $t not found in company_tickers.json"; exit 2; }
    f=$(printf "CIK%010d.json" "$cik")
    unzip -o -j -q data/companyfacts.zip "$f" -d "$FIX"
    echo "fixture: $t -> $f"
    CIKS="$CIKS $cik"
  done
  # Keep every ticker SEC lists for these CIKs, not just the one matching $TICKERS exactly — a
  # company can have more than one (e.g. a preferred-share class alongside common stock), and
  # site/queries.js's search must find a company by any of them, not just its primary ticker.
  jq --arg cks "$CIKS" '($cks | split(" ") | map(select(length > 0) | tonumber)) as $want
      | with_entries(select(.value.cik_str as $c | $want | index($c) != null))' \
     data/company_tickers.json > "$FIX/company_tickers.json"
  # Guarantee at least one multi-ticker-per-company case even if none of the 5 above happens to
  # have a second ticker in the live SEC file right now — db.rs's primary_tickers (dash-ticker
  # deprioritization) and site/queries.js's search-by-any-ticker both need one to exercise end to
  # end, not just in their own unit tests.
  jq '. + {"test_jpm_pd": {"cik_str": 19617, "ticker": "JPM-PD", "title": "JPMORGAN CHASE & CO"}}' \
     "$FIX/company_tickers.json" > "$FIX/company_tickers.json.tmp"
  mv "$FIX/company_tickers.json.tmp" "$FIX/company_tickers.json"
fi

rm -f data/fixtures.zip
(cd "$FIX" && zip -q ../../data/fixtures.zip CIK*.json)

# submissions.zip のテスト用（5社分のみ、手書き・SEC へはアクセスしない。REFRESH では作り直さない）。
# CIK0000320193-submissions-001.json という続きファイルもわざと含める：ingest が実在の
# CIK##########.json だけを読み、これを絶対に開かないことを確かめるため。
rm -f data/fixtures_submissions.zip
(cd "$FIX/submissions" && zip -q ../../../data/fixtures_submissions.zip CIK*.json)

# ---- テストとビルド
echo "== cargo test"
cargo test --release -q
echo "== cargo build"
cargo build --release -q

# ---- 取り込み（LLM は呼ばない。本物の tag_map.csv は書き換えない）
echo "== ingest"
cp tag_map.csv data/tag_map_loop.csv
env -u NEBIUS_API_KEY ./target/release/edgar_growth ingest \
  --zip data/fixtures.zip --tickers "$FIX/company_tickers.json" \
  --submissions data/fixtures_submissions.zip \
  --db data/loop.duckdb --tag-map data/tag_map_loop.csv \
  --xbrl-cache "$FIX/xbrl" --xbrl-offline \
  --export data/loop_export

# ---- 画面の SQL（site/queries.js）を、いま作った5社分の Parquet に対して実行してみる
echo "== site queries"
python3 -I scripts/test_site_queries.py data/loop_export

# ---- TASKS.md T0：R2 配信のテスト（まだ functions/wrangler.toml が無いので、今は FAIL するのが
# 正しい。Cloudflare には接続しない——wrangler pages dev / r2 object put はどちらも --local。
# これが FAIL でも下の verify は必ず回す（set +e/-e で囲い、終了コードは最後に合算する）。
echo "== r2 serving (TASKS.md T0 — not implemented yet, expected to fail)"
set +e
python3 -I scripts/test_r2_serving.py data/loop_export
r2_code=$?
set -e

# ---- TASKS.md Q0：四半期・TTM のテスト（まだ Q1〜Q4 が無いので、今は FAIL するのが正しい）。
# これも FAIL でも下の verify は必ず回す（r2 serving と同じ形）。
echo "== quarterly (TASKS.md Q0 — not implemented yet, expected to fail)"
set +e
python3 -I scripts/test_quarterly.py data/loop_export
quarterly_code=$?
set -e

# ---- test_quarterly.py --self-test：quarterly.parquet が無くても通るはず（実装の中身ではなく、
# テストスクリプト自身が各チェックの壊れ方を正しく見分けられるかを、自分で作った架空のデータで
# 確かめるだけなので）。FAIL でも下の verify は必ず回す（他の2つと同じ形）。
echo "== quarterly self-test"
set +e
python3 -I scripts/test_quarterly.py --self-test
quarterly_selftest_code=$?
set -e

# ---- 判定
echo "== verify"
set +e
./target/release/edgar_growth verify --db data/loop.duckdb \
  --expected tests/expected.csv --allowlist tests/allowlist.csv
code=$?
set -e
[ "$r2_code" -eq 0 ] || code=1
[ "$quarterly_code" -eq 0 ] || code=1
[ "$quarterly_selftest_code" -eq 0 ] || code=1
echo "loop exit code: $code   (log: $LOG, r2 serving exit: $r2_code, quarterly exit: $quarterly_code, quarterly self-test exit: $quarterly_selftest_code)"
exit $code
