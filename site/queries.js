// Every SQL statement the search screen runs, in one place, so scripts/test_site_queries.py
// can run the exact same text against the dev loop's 5-company Parquet export (never
// reimplemented or copy-pasted into the test — see loop.sh's "site queries" step).
//
// DuckDB-WASM's simple query API has no prepared-statement binding, so these aren't real SQL
// parameters: they're plain "{name}" substrings, replaced by the caller (app.js's `fill`, or
// the Python test) after validating the value. Every value that reaches a query here is one
// app.js already validated as a plain non-negative integer (a CIK) before building the SQL —
// see `fill` and its callers in app.js — so no free-text user input ever reaches `{q}` either:
// it's single-quote-escaped first (SQL string literal, not a shell/HTML context).
//
// Expects these views already created over the exported Parquet files: companies, tickers,
// growth, summary, peers (see app.js's `loadDatabase`). `tickers` holds every ticker SEC lists
// for a company (a preferred-share class, a second common-stock class, ...); `companies.ticker`
// is only the one "representative" ticker chosen for display (db::primary_tickers) — search must
// match on any of a company's tickers, never just its representative one, or a company whose
// representative ticker isn't the one someone typed would be unfindable.
export const QUERIES = {
  // Companies matching any of their tickers, or a name substring — ticker-exact match (on any of
  // their tickers, not just the representative one) first. {q} must already be single-quote-
  // escaped (doubled) by the caller — it is the one query here that takes free text instead of a
  // validated integer.
  search: `
    SELECT c.cik, c.name, c.ticker, c.sic, c.sic_description
    FROM companies c
    WHERE c.ticker IS NOT NULL
      AND (
        EXISTS (SELECT 1 FROM tickers t WHERE t.cik = c.cik AND t.ticker ILIKE '%{q}%')
        OR c.name ILIKE '%{q}%'
      )
    ORDER BY
      EXISTS (SELECT 1 FROM tickers t WHERE t.cik = c.cik AND upper(t.ticker) = upper('{q}')) DESC,
      c.name
    LIMIT 20
  `,

  // One company's own row, for the header and the "Same industry: SIC ..." label.
  company: `
    SELECT cik, name, ticker, sic, sic_description, exchange
    FROM companies
    WHERE cik = {cik}
  `,

  // Resolves a list of *representative* tickers (companies.ticker, not any of a company's other
  // tickers — see the `tickers` comment above) back to companies — used to restore a comparison
  // from the page's URL (?t=TSM,NVDA,...). {tickers} is a comma-joined list of single-quoted,
  // escaped, uppercased ticker strings built by app.js, matched case-insensitively. A URL ticker
  // that matches nothing here (not a representative ticker of any company we hold) is simply
  // absent from the result — app.js reports it to the user as skipped, never an error.
  byTickers: `
    SELECT cik, name, ticker
    FROM companies
    WHERE ticker IS NOT NULL AND upper(ticker) IN ({tickers})
  `,

  // Up to 4 peers of one company, closest-ranked first, with the peer's own name/ticker and the
  // SIC level/value the match was actually made at (peers::compute_peers already ranked and
  // capped these server-side; this just looks the row up).
  peers: `
    SELECT p.peer_cik AS cik, c.name, c.ticker, p.level, p.sic_used
    FROM peers p
    JOIN companies c ON c.cik = p.peer_cik
    WHERE p.cik = {cik}
    ORDER BY p.rank
  `,

  // Latest value/unit/period, YoY, and 5-year CAGR per metric, for the selected companies
  // ({ciks} is a comma-joined list of plain integers built by app.js, never user text).
  metricsTable: `
    SELECT s.cik, s.metric, s.unit, s.latest_end, s.latest_value, s.cagr_5y, g.yoy
    FROM summary s
    LEFT JOIN growth g ON g.cik = s.cik AND g.metric = s.metric AND g.period_end = s.latest_end
    WHERE s.cik IN ({ciks})
  `,

  // The full annual series for one metric, across the selected companies — indexed-to-100 and
  // the YoY bars are both computed client-side from this (yoy is already in the growth view).
  series: `
    SELECT cik, period_end, value, unit, yoy
    FROM growth
    WHERE metric = '{metric}' AND cik IN ({ciks})
    ORDER BY cik, period_end
  `,

  // Each selected company's most recent quarterly row per metric (TASKS.md Q5's quarterly/TTM
  // table). A company with no rows at all here (a 20-F filer — see src/quarterly.rs) simply
  // contributes none; app.js tells those companies apart from ones that merely lack *this*
  // metric by checking whether they have any row in this result, for any metric.
  quarterlyLatest: `
    SELECT q.cik, q.metric, q.period_end, q.fiscal_quarter, q.value, q.unit, q.yoy, q.ttm
    FROM quarterly q
    WHERE q.cik IN ({ciks})
      AND q.period_end = (SELECT max(period_end) FROM quarterly WHERE cik = q.cik AND metric = q.metric)
  `,

  // The full quarterly series for one metric, across the selected companies (TASKS.md Q5's
  // quarterly/TTM chart) — up to the 20 quarters src/quarterly.rs already kept per company.
  quarterlySeries: `
    SELECT cik, period_end, fiscal_quarter, value, unit, yoy, ttm
    FROM quarterly
    WHERE metric = '{metric}' AND cik IN ({ciks})
    ORDER BY cik, period_end
  `,
};
