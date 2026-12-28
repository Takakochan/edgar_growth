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
5. **Peers** — with `--submissions submissions.zip` (SEC's bulk per-company filing index), each
   company's `sic`/`sic_description`/`exchange` are added to `companies`. For every listed
   company with an annual value in the last 3 years, up to 4 same-industry peers are picked
   (same 4-digit SIC, widening to 3 then 2 digits only as far as needed to find 4) and ranked by
   closeness of total assets (`src/peers.rs`) — written to `peers.parquet`.

Everything except `tag_map.csv` is rebuilt from scratch each run.

## tag_map.csv

`cik,metric,taxonomy,tag,source,model,decided_at`

- `tag = NONE` → the company has no such metric (e.g. banks often have no operating income).
- To fix a wrong LLM answer, edit the row and set `source` to `manual`. Manual rows are
  never overwritten.

## Dev loop

```bash
pip install -r scripts/requirements.txt  # once, for scripts/test_site_queries.py's Python duckdb
```

`./scripts/loop.sh` runs tests, builds, ingests the companies listed in `tests/expected.csv`
(from `tests/fixtures/`, created from `data/companyfacts.zip` on first run) and runs `verify`.
Exit code 0 = all expected values match and no anomaly check fails. `loop.sh` checks for the
Python package above itself and tells you to run the `pip install` if it's missing, rather than
failing confusingly partway through. Rules for AI agents are in `CLAUDE.md`.

## Local use

```bash
curl -A "Your Name you@example.com" -o data/companyfacts.zip \
  https://www.sec.gov/Archives/edgar/daily-index/xbrl/companyfacts.zip
curl -A "Your Name you@example.com" -o data/company_tickers.json \
  https://www.sec.gov/files/company_tickers.json
curl -A "Your Name you@example.com" -o data/submissions.zip \
  https://www.sec.gov/Archives/edgar/daily-index/bulkdata/submissions.zip

# dry run: no API key → lists what it would ask
cargo run --release -- ingest --zip data/companyfacts.zip --tickers data/company_tickers.json \
  --export out --limit 500

NEBIUS_API_KEY=... cargo run --release -- ingest --zip data/companyfacts.zip \
  --tickers data/company_tickers.json --submissions data/submissions.zip \
  --export out --llm-limit 100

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

## Search screen (site/)

`site/` is a static, no-build-step page (`index.html`, `app.js`, `style.css`) that reads
`site/data/*.parquet` with DuckDB-WASM in the browser — search a company, compare it against up
to 4 same-industry peers (from the `peers` table), see a metrics table and an indexed-to-100 or
year-over-year chart (uPlot). All the SQL it runs lives in `site/queries.js`; `scripts/loop.sh`
runs that same SQL (via `scripts/test_site_queries.py`, using the Python `duckdb` package)
against the 5-company Parquet export it already produces, so a broken query fails the dev loop.

To look at it locally:

```bash
# after a real ingest with --export (see "Local use" above), or after ./scripts/loop.sh:
mkdir -p site/data
cp out/*.parquet site/data/        # or data/loop_export/*.parquet for the 5 test companies
cp out/meta.json site/data/        # same directory loop.sh / ingest wrote to
python3 -m http.server -d site
```

Then open `http://localhost:8000/`. `site/data/*.parquet` and `site/data/meta.json` are
generated output, not committed (see `.gitignore`).

## GitHub Actions setup

`.github/workflows/nightly.yml` runs nightly (and on manual dispatch):

1. Sets up Python (`actions/setup-python`) and `pip install -r scripts/requirements.txt`, so
   `loop.sh`'s "site queries" step (`scripts/test_site_queries.py`) has the `duckdb` package.
2. Downloads `companyfacts.zip` and `company_tickers.json` from SEC.
3. Runs `./scripts/loop.sh` (tests, build, ingest the `tests/expected.csv` companies from the
   committed `tests/fixtures/`, `verify`) — the same gate as the local dev loop, and it builds
   `target/release/edgar_growth` for the next step. The workflow stops here if it fails.
4. Runs the real `ingest` against the downloaded data, with `--xbrl-cache data/xbrl_cache`
   (carried between nightly runs via `actions/cache`, so repeat SEC fetches for stale companies
   stay rare) and `--llm-limit` from the `llm_limit` workflow-dispatch input (default `1000`,
   enough for one run to clear the ~650 pending LLM jobs at the time this was last checked).
5. Writes `ingest`'s per-metric/xbrl/LLM/skip summary to the run's job summary
   (`$GITHUB_STEP_SUMMARY`), then runs `verify` against the real `data/edgar.duckdb` and writes
   its summary too — a FAIL here stops the workflow before anything below is committed or
   published.
6. Commits `tag_map.csv` if it changed, and uploads the exported Parquet files to the
   `data-latest` release.
7. Copies the exported Parquet and `meta.json` into `site/data`, refuses to continue if any file
   there is at or over Cloudflare Pages' 25 MiB per-file limit, then deploys `site/` to Cloudflare
   Pages (creating the `edgar-growth` project first if it doesn't exist yet).

Setup:

1. Repository secrets: `SEC_USER_AGENT` (e.g. `Takako Kunugi you@example.com`, used for every
   SEC request including the XBRL instance-document fetches), `NEBIUS_API_KEY` (the LLM
   fallback; CI never sets this for `loop.sh`, only for the real `ingest` step), and
   `CLOUDFLARE_API_TOKEN` / `CLOUDFLARE_ACCOUNT_ID` (for the Cloudflare Pages deploy step — the
   token needs Account / Cloudflare Pages / Edit permission).
2. Settings → Actions → General → Workflow permissions: **Read and write** (the workflow also
   declares `permissions: contents: write` itself, to commit `tag_map.csv` and upload release
   assets).
3. Run once by hand (Actions → nightly-edgar → Run workflow) with a small `llm_limit`
   (e.g. 50) and check the log — and the job summary — before letting the schedule run.

Outputs: `tag_map.csv` committed to the repo, Parquet files on the `data-latest` release.

### Redeploying just the site

If you only changed something under `site/` (not the data), `.github/workflows/deploy-site.yml` is
faster than waiting on (or re-running) the full nightly job: it runs `check_protected.sh`, pulls
the Parquet and `meta.json` already sitting on the `data-latest` release (no SEC download, no
`loop.sh`, no ingest), and deploys `site/` to Cloudflare Pages the same way nightly.yml does. Run it
by hand from Actions → deploy-site → Run workflow. It needs the same `CLOUDFLARE_API_TOKEN` /
`CLOUDFLARE_ACCOUNT_ID` secrets as nightly.yml; no other setup.

`tests/fixtures/` (companyfacts JSON for the `tests/expected.csv` companies, TSM's XBRL instance
document under `tests/fixtures/xbrl/`, and 5 small hand-written submissions.json files under
`tests/fixtures/submissions/`) is committed rather than rebuilt in CI — it's 32 MB, under the
50 MB line for "just commit it". If it ever grows past that, rebuild the companyfacts JSON from
a freshly-downloaded `data/companyfacts.zip` with `REFRESH=1 ./scripts/loop.sh` (the XBRL
instance document and the submissions fixtures still need committing separately — `loop.sh`'s
own rebuild only covers the companyfacts JSON).
