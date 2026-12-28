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

# ---- 守るファイルのチェック（scripts/check_protected.sh）自体のテスト
echo "== check_protected"
./scripts/test_check_protected.sh

# ---- fixtures（対象企業の companyfacts JSON と ticker 表）
if [ "${REFRESH:-0}" = 1 ] || [ ! -f "$FIX/company_tickers.json" ]; then
  for f in data/companyfacts.zip data/company_tickers.json; do
    [ -f "$f" ] || { echo "missing $f — README の手順で SEC からダウンロードしてください"; exit 2; }
  done
  rm -rf "$FIX" && mkdir -p "$FIX"
  for t in $TICKERS; do
    cik=$(jq -r --arg t "$t" '[.[] | select(.ticker == $t) | .cik_str][0] // empty' data/company_tickers.json)
    [ -n "$cik" ] || { echo "ticker $t not found in company_tickers.json"; exit 2; }
    f=$(printf "CIK%010d.json" "$cik")
    unzip -o -j -q data/companyfacts.zip "$f" -d "$FIX"
    echo "fixture: $t -> $f"
  done
  jq --arg ts "$TICKERS" '($ts | split(" ") | map(select(. != ""))) as $want
      | with_entries(select(.value.ticker as $t | $want | index($t)))' \
     data/company_tickers.json > "$FIX/company_tickers.json"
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

# ---- 判定
echo "== verify"
set +e
./target/release/edgar_growth verify --db data/loop.duckdb \
  --expected tests/expected.csv --allowlist tests/allowlist.csv
code=$?
set -e
echo "loop exit code: $code   (log: $LOG)"
exit $code
