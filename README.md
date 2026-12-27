# edgar_growth

Nightly pipeline: SEC EDGAR `companyfacts.zip` → DuckDB → growth tables (Parquet), with a
Nebius Token Factory fallback for companies whose XBRL tags aren't in the built-in lists.

## How it works

1. **Pass 1** — for every company and metric (`src/metrics.rs`), take annual values from
   `tag_map.csv` if there is a row, otherwise merge the known tags in priority order.
   Only annual forms (10-K, 20-F, 40-F and amendments), ~1-year periods for flows,
   latest `filed` wins per period end (restatements replace originals).
2. **LLM fallback** — for (company, metric) pairs with no value, pick up to 20 candidate
   tags and ask `Qwen/Qwen3-30B-A3B-Instruct-2507`. The JSON schema's `enum` is exactly the
   candidate IDs plus `NONE`, so the model can't invent a tag. Answers go into `tag_map.csv`
   and are never asked again. Listed companies (with a ticker) are asked first.
3. **Pass 2** — re-read only the companies that got a new tag.
4. **Views** — `growth` (YoY per year) and `summary` (latest value, 5-year CAGR), exported
   to `growth.parquet`, `summary.parquet`, `companies.parquet`.

Everything except `tag_map.csv` is rebuilt from scratch each run.

## tag_map.csv

`cik,metric,taxonomy,tag,source,model,decided_at`

- `tag = NONE` → the company has no such metric (e.g. banks often have no operating income).
- To fix a wrong LLM answer, edit the row and set `source` to `manual`. Manual rows are
  never overwritten.

## Dev loop

`./scripts/loop.sh` runs tests, builds, ingests the companies listed in `tests/expected.csv`
(from `tests/fixtures/`, created from `data/companyfacts.zip` on first run) and runs `verify`.
Exit code 0 = all expected values match and no anomaly check fails. Rules for AI agents are in `CLAUDE.md`.

## Local use

```bash
curl -A "Your Name you@example.com" -o data/companyfacts.zip \
  https://www.sec.gov/Archives/edgar/daily-index/xbrl/companyfacts.zip
curl -A "Your Name you@example.com" -o data/company_tickers.json \
  https://www.sec.gov/files/company_tickers.json

# dry run: no API key → lists what it would ask
cargo run --release -- ingest --zip data/companyfacts.zip --tickers data/company_tickers.json \
  --export out --limit 500

NEBIUS_API_KEY=... cargo run --release -- ingest --zip data/companyfacts.zip \
  --tickers data/company_tickers.json --export out --llm-limit 100

cargo run --release -- report AAPL
```

### Missing years (XBRL instance documents)

companyfacts itself sometimes lags a just-filed annual report (see CLAUDE.md item 6; TSM's
FY2025 20-F is the known case). When a company's newest annual report was filed long after the
newest period `ingest` otherwise has for it, it fills the gap by reading that filing's own XBRL
instance document (`src/xbrl.rs`), fetched straight from SEC and cached under
`data/xbrl_cache/{accn}.xml` (override with `--xbrl-cache <dir>`).

Fetching it requires `SEC_USER_AGENT` — the same variable used for the `curl` downloads above
(e.g. `export SEC_USER_AGENT="Your Name you@example.com"`); without it, `ingest` stops with a
clear error the first time it would actually need to fetch, rather than finding out from SEC's
403. There's no other name or default for this — SEC requires a real contact in every request's
User-Agent, and `edgar_growth` never invents one.

Pass `--xbrl-offline` to use only what's already cached and never contact SEC — this is what
`scripts/loop.sh` always does, pointed at the small fixtures in `tests/fixtures/xbrl/`, so the
dev loop never needs `SEC_USER_AGENT` and never reaches the network.

`ingest`'s last line reports how many companies this covered: `xbrl: N from SEC, M from cache,
K failed`.

## GitHub Actions setup

1. Repository secrets: `SEC_USER_AGENT` (e.g. `Takako Kunugi you@example.com`) and `NEBIUS_API_KEY`.
2. Settings → Actions → General → Workflow permissions: **Read and write**.
3. Run once by hand (Actions → nightly-edgar → Run workflow) with a small `llm_limit`
   (e.g. 50) and check the log before letting the schedule run.

Outputs: `tag_map.csv` committed to the repo, Parquet files on the `data-latest` release.
