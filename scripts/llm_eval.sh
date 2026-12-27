#!/usr/bin/env bash
# Nebius の精度チェック：tests/llm_expected.csv に書いた（人が正解を決めた）(cik, metric) だけを
# 本物の companyfacts.zip から読み、本物の tag_map.csv は一切変更せずに Nebius に聞いて、
# 1件ごとの正誤と正解率を出す。Nebius を呼ぶので loop.sh からは呼ばない。
#
#   NEBIUS_API_KEY=... ./scripts/llm_eval.sh
set -euo pipefail
cd "$(dirname "$0")/.."

: "${NEBIUS_API_KEY:?NEBIUS_API_KEY を設定してください}"
[ -f data/companyfacts.zip ] || { echo "missing data/companyfacts.zip"; exit 2; }

cargo build --release -q
./target/release/edgar_growth llm-eval \
  --zip data/companyfacts.zip \
  --expected tests/llm_expected.csv
