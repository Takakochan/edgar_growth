# edgar_growth

Compare the growth of companies that file with the SEC, in one place.
**Live site: https://edgar-growth.pages.dev**

Each company can label the same financial figure differently in its SEC filings.
This pipeline loads filings for 21,115 companies, matches those labels to common
metrics, and publishes a page where you can search for a company and compare it
with up to 4 similar ones.

**How it works:** SEC data → Rust and DuckDB → Parquet files → a search page that
runs in the browser. A fixed list of known labels is used first. An LLM is asked
only when the list has no answer, and never for revenue or total assets.

**How it is tested:** each nightly run first checks the results for 5 companies against
expected values in `tests/expected.csv`, then runs checks on the full data. In a
sample of 100 companies, at most 2 of the LLM's 6 revenue choices were right, so I
turned it off for revenue.

**How it was built:** with AI coding tools. CI fails if an agent's commit changes
the expected values.

## How it works in detail

1. **Pass 1** — for every company and metric (`src/metrics.rs`), take annual values from
   `tag_map.csv` if there is a row, otherwise merge the known tags in priority order.
   Only annual forms (10-K, 20-F, 40-F and amendments), ~1-year periods for flows,
   latest `filed` wins per period end (restatements replace originals).
2. **LLM fallback** — never used for `revenue` or `total_assets`, which stay empty if the
   built-in rules find nothing. For other (company, metric) pairs with no value, pick up to 20 candidate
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
6. **Quarterly/TTM** — a separate per-metric quarterly series (`src/quarterly.rs`), written to
   `quarterly.parquet`; see "Quarterly and TTM data" below.

Everything except `tag_map.csv` is rebuilt from scratch each run.

## tag_map.csv

`cik,metric,taxonomy,tag,source,model,decided_at`

- `tag = NONE` → the company has no such metric (e.g. banks often have no operating income).
- To fix a wrong LLM answer, edit the row and set `source` to `manual`. Manual rows are
  never overwritten.

## Quarterly and TTM data

In addition to the annual `growth`/`summary` views, `ingest` derives a per-metric quarterly
series, capped at the latest 20 quarters per (company, metric), written to `quarterly.parquet`:

- 3-month values come directly from 10-Q/10-K duration facts (~80-100 days); when only a
  cumulative 6- or 9-month fact is available, the missing quarter is recovered as the
  cumulative difference.
- Q4 is "annual − Q1-Q3" (never for `eps`, which is always `NULL` for Q4 and has no TTM at all).
  It's skipped entirely — no Q4 row, and so no labeled Q1-Q3 for that fiscal year either — when
  the gap to the previous fiscal year-end isn't 350-380 days, which is what a real fiscal-year-
  end change looks like (e.g. a company moving from a September to a December year-end;
  directly-reported 10-Q quarters for that year are unaffected, only the derived/labeled chain
  is left out).
- TTM is the trailing 4-quarter sum, only when all 4 quarters are truly consecutive (the
  4th-back quarter ends 230-310 days earlier); YoY compares against the quarter ending 350-380
  days earlier. Both follow the same sign rule as the annual `growth` view: a comparison is made
  only when both values being compared are strictly positive, otherwise it's `NULL` — not merely
  "the other side isn't exactly zero".
- 20-F filers (foreign private issuers, who never file a 10-Q) get zero quarterly rows.

`tests/quarterly_expected.csv` (human-authored, never edited by Claude) pins specific real
values; `scripts/test_quarterly.py` (run by `loop.sh`) checks those plus the structural rules
above against every row, not just the ones the CSV happens to cover. `python3 -I
scripts/test_quarterly.py --self-test` builds its own small synthetic table and confirms each
structural check fails exactly when — and only when — the one invariant it's responsible for is
actually broken; also run by `loop.sh`. The same invariants are checked again, independently, in
`verify` (`src/verify.rs`'s `quarterly_*` checks), which runs against the real, full dataset in
`nightly.yml`, not just the 5-company dev fixture.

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

A filing SEC answers 404 for (not public, e.g. embargoed or not yet indexed) is recorded, with
today's date, in `data/xbrl_cache/failed.csv`. For 30 days after that, `ingest` doesn't ask SEC
about it again — it's counted as "skipped (known missing)" instead. After 30 days it's fetched
again (filings do occasionally show up late); a successful fetch also clears the record right
away, for the same reason.

`ingest`'s last line reports how many companies this covered: `xbrl: N from SEC, M from cache,
J skipped (known missing), K failed`.

## Search screen (site/)

`site/` is a static, no-build-step page (`index.html`, `app.js`, `style.css`) that reads
`/data/<file>` with DuckDB-WASM in the browser — search a company, compare it against up to 4
same-industry peers (from the `peers` table), see a metrics table and an indexed-to-100 or
year-over-year chart (uPlot), and switch the chart between Annual/Quarterly/TTM (persisted in
the URL; a 20-F filer shows a note that it has no quarterly data instead). All the SQL it runs
lives in `site/queries.js`; `scripts/loop.sh`
runs that same SQL (via `scripts/test_site_queries.py`, using the Python `duckdb` package)
against the 5-company Parquet export it already produces, so a broken query fails the dev loop.

In production, `/data/<file>` is answered by the Cloudflare Pages Function at
`functions/data/[[path]].js`, which reads `latest/<file>` from an R2 bucket (binding `DATA`,
declared in `wrangler.toml`) — nightly.yml's `scripts/upload_r2.sh` keeps that bucket current.
To see the same thing locally, run `wrangler pages dev` with a local (non-Cloudflare) R2
emulation, seeded from an export directory:

```bash
# after a real ingest with --export out (see "Local use" above), or ./scripts/loop.sh's own
# data/loop_export for the 5 test companies — either way, call the export directory $OUT below:
OUT=out   # or: OUT=data/loop_export

for f in "$OUT"/*.parquet "$OUT"/meta.json; do
  npx wrangler r2 object put "edgar-growth-data/latest/$(basename "$f")" \
    --local --persist-to=.wrangler/state --file="$f"
done

npx wrangler pages dev site --r2=DATA=edgar-growth-data --persist-to=.wrangler/state
```

Then open the URL wrangler prints (typically `http://localhost:8788`). This never touches real
Cloudflare — `--local`/`--persist-to` keep both the R2 emulation and the Pages dev server
entirely on disk under `.wrangler/` (already gitignored). `scripts/test_r2_serving.py` (run by
`loop.sh`) does the same thing automatically, as a test, against `data/loop_export`.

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
   `data-latest` release (kept alongside R2, for now, as a separate copy of the same data).
7. Runs `scripts/upload_r2.sh edgar-growth-data out data/edgar.duckdb`: uploads the exported
   Parquet and `meta.json` to the R2 bucket's `latest/` prefix (what `functions/data/[[path]].js`
   serves to the screen), the full `data/edgar.duckdb` to `history/<today>/`, and deletes
   `history/` dates older than 30 days.
8. Deploys `site/` (the screen's own files plus `functions/` and `wrangler.toml` — no Parquet) to
   Cloudflare Pages, refusing to continue first if any file there is at or over Cloudflare Pages'
   25 MiB per-file limit (creating the `edgar-growth` project first if it doesn't exist yet).

Setup:

1. Repository secrets: `SEC_USER_AGENT` (e.g. `Takako Kunugi you@example.com`, used for every
   SEC request including the XBRL instance-document fetches), `NEBIUS_API_KEY` (the LLM
   fallback; CI never sets this for `loop.sh`, only for the real `ingest` step), and
   `CLOUDFLARE_API_TOKEN` / `CLOUDFLARE_ACCOUNT_ID` (for the R2 upload and Cloudflare Pages
   deploy steps — the token needs Account / Cloudflare Pages / Edit and Workers R2 Storage /
   Edit permission).
2. An R2 bucket named `edgar-growth-data` must already exist in the Cloudflare account —
   `scripts/upload_r2.sh` only uploads into it, it never creates the bucket itself. Create it
   once via the dashboard or `wrangler r2 bucket create edgar-growth-data`.
3. Settings → Actions → General → Workflow permissions: **Read and write** (the workflow also
   declares `permissions: contents: write` itself, to commit `tag_map.csv` and upload release
   assets).
4. Run once by hand (Actions → nightly-edgar → Run workflow) with a small `llm_limit`
   (e.g. 50) and check the log — and the job summary — before letting the schedule run.

Outputs: `tag_map.csv` committed to the repo, Parquet files on the `data-latest` release, and
the same Parquet/`meta.json`/`edgar.duckdb` on R2 (what the live screen actually reads from).

### Redeploying just the site

If you only changed something under `site/` or `functions/` (not the data), run
`.github/workflows/deploy-site.yml` by hand from Actions → deploy-site → Run workflow — faster
than waiting on (or re-running) the full nightly job. It just runs `check_protected.sh` and
deploys `site/` to Cloudflare Pages the same way nightly.yml does (no SEC download, no
`loop.sh`, no ingest, nothing to fetch for R2 either — the screen reads R2 at request time, so
redeploying the screen alone doesn't need any copy of the data). It needs the same
`CLOUDFLARE_API_TOKEN` / `CLOUDFLARE_ACCOUNT_ID` secrets as nightly.yml; no other setup.

`tests/fixtures/` (companyfacts JSON for the `tests/expected.csv` companies, TSM's XBRL instance
document under `tests/fixtures/xbrl/`, and 5 small hand-written submissions.json files under
`tests/fixtures/submissions/`) is committed rather than rebuilt in CI — it's 32 MB, under the
50 MB line for "just commit it". If it ever grows past that, rebuild the companyfacts JSON from
a freshly-downloaded `data/companyfacts.zip` with `REFRESH=1 ./scripts/loop.sh` (the XBRL
instance document and the submissions fixtures still need committing separately — `loop.sh`'s
own rebuild only covers the companyfacts JSON).
