//! DuckDB storage. The database is rebuilt from companyfacts.zip on every run
//! (everything in it is reproducible); only tag_map.csv is carried between runs.

use crate::peers::{self, AssetUsd, CompanyInfo};
use anyhow::{Context, Result};
use duckdb::{Connection, params};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

pub fn create(path: &Path) -> Result<Connection> {
    for p in [path.to_path_buf(), path.with_extension("duckdb.wal")] {
        let _ = std::fs::remove_file(p);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE companies (cik BIGINT, name VARCHAR, latest_annual_filed VARCHAR, latest_annual_end VARCHAR, latest_annual_accn VARCHAR,
             sic VARCHAR, sic_description VARCHAR, exchange VARCHAR, primary_ticker VARCHAR);
         CREATE TABLE tickers (ticker VARCHAR, cik BIGINT, title VARCHAR);
         CREATE TABLE facts_stage (
             cik BIGINT, metric VARCHAR, period_end VARCHAR, value DOUBLE, unit VARCHAR,
             taxonomy VARCHAR, tag VARCHAR, filed VARCHAR, accn VARCHAR, source VARCHAR);
         CREATE TABLE quarterly (
             cik BIGINT, metric VARCHAR, period_start DATE, period_end DATE,
             fiscal_quarter SMALLINT, value DOUBLE, unit VARCHAR, yoy DOUBLE, ttm DOUBLE);",
    )?;
    Ok(conn)
}

#[derive(Deserialize)]
pub struct TickerEntry {
    pub cik_str: u64,
    pub ticker: String,
    #[allow(dead_code)]
    pub title: String,
}

/// Parses company_tickers.json, preserving file order — a company's tickers normally appear
/// together, common stock first, so this order is what lets `primary_tickers` pick the right one
/// (relies on serde_json's `preserve_order` feature, enabled in Cargo.toml: without it, a plain
/// `HashMap<String, Value>` would scramble the order and `primary_tickers` would pick arbitrarily).
pub fn read_ticker_entries(path: &Path) -> Result<Vec<TickerEntry>> {
    let map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&std::fs::read_to_string(path)?).context("parse company_tickers.json")?;
    map.into_values().map(|v| serde_json::from_value(v).context("parse company_tickers.json entry")).collect()
}

/// Picks one "representative" ticker per CIK from `entries` (already in file order): the first
/// one whose ticker has no `-` (SEC's convention for preferred shares, warrants, and other share
/// classes — e.g. `JPM-PD`, `BRK-A`/`BRK-B`), falling back to the very first entry for that CIK if
/// every one of its tickers has a `-`. This is a display/default choice only — the `tickers`
/// table still holds every ticker, so a company stays findable by any of them (see queries.js).
pub fn primary_tickers(entries: &[TickerEntry]) -> HashMap<u64, String> {
    struct Best {
        ticker: String,
        plain: bool,
    }
    let mut best: HashMap<u64, Best> = HashMap::new();
    for e in entries {
        let plain = !e.ticker.contains('-');
        match best.get(&e.cik_str) {
            None => {
                best.insert(e.cik_str, Best { ticker: e.ticker.clone(), plain });
            }
            Some(b) if !b.plain && plain => {
                best.insert(e.cik_str, Best { ticker: e.ticker.clone(), plain });
            }
            _ => {}
        }
    }
    best.into_iter().map(|(cik, b)| (cik, b.ticker)).collect()
}

/// Loads every entry in company_tickers.json into the `tickers` table (so a company stays
/// searchable by any of its tickers, not just its representative one), and returns each listed
/// CIK's representative ticker (see `primary_tickers`), for `companies.primary_ticker` and for
/// the "is this company listed" checks elsewhere in `ingest`.
pub fn load_tickers(conn: &Connection, path: &Path) -> Result<HashMap<u64, String>> {
    let entries = read_ticker_entries(path)?;
    let mut app = conn.appender("tickers")?;
    for e in &entries {
        app.append_row(params![e.ticker, e.cik_str as i64, e.title])?;
    }
    app.flush()?;
    Ok(primary_tickers(&entries))
}

pub fn finalize(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE facts_annual AS
           SELECT cik, metric, CAST(period_end AS DATE) AS period_end, value, unit,
                  taxonomy, tag, CAST(filed AS DATE) AS filed, accn, source
           FROM facts_stage;
         DROP TABLE facts_stage;

         -- Year-over-year change. Uses abs() of the base so a loss shrinking reads as positive.
         -- NULL when either year is zero or negative: a sign flip makes percent change meaningless.
         CREATE VIEW growth AS
           SELECT f.*,
                  CASE WHEN date_diff('day', LAG(period_end) OVER w, period_end) BETWEEN 300 AND 430
                            AND LAG(value) OVER w > 0 AND value > 0
                       THEN (value - LAG(value) OVER w) / abs(LAG(value) OVER w) END AS yoy
           FROM facts_annual f
           WINDOW w AS (PARTITION BY cik, metric ORDER BY period_end);

         -- Latest value and 5-year CAGR per company and metric.
         CREATE VIEW summary AS
           WITH latest AS (
             SELECT cik, metric, max(period_end) AS last_end FROM facts_annual GROUP BY cik, metric),
           l AS (
             SELECT f.cik, f.metric, f.period_end, f.value, f.unit
             FROM facts_annual f JOIN latest ON f.cik = latest.cik AND f.metric = latest.metric
             WHERE f.period_end = latest.last_end),
           b AS (
             SELECT f.cik, f.metric, f.period_end AS base_end, f.value AS base_value
             FROM facts_annual f JOIN latest ON f.cik = latest.cik AND f.metric = latest.metric
             WHERE abs(date_diff('day', f.period_end, latest.last_end) - 1826) <= 45)
           SELECT l.cik, l.metric, l.unit, l.period_end AS latest_end, l.value AS latest_value,
                  b.base_end, b.base_value,
                  CASE WHEN b.base_value > 0 AND l.value > 0
                       THEN pow(l.value / b.base_value, 1 / 5.0) - 1 END AS cagr_5y
           FROM l LEFT JOIN b ON l.cik = b.cik AND l.metric = b.metric;",
    )?;
    Ok(())
}

/// Builds the `peers` table: for every listed company with a recent (within 3 years) annual
/// value, up to 4 same-industry peers ranked by closeness of total assets, converted to USD via
/// `fx_rates` (`fx::load`) so currency never pollutes the comparison — see `peers::compute_peers`
/// for the SIC-widening, asset-ranking, and near-duplicate rules. Must run after `finalize`
/// (needs the `summary` view) and after `companies.sic` is populated (needs `--submissions` at
/// ingest). Returns the number of peer rows written, and how many companies had a total-assets
/// figure in a currency `fx_rates` had no rate for, grouped by that currency (for `ingest` to
/// report — CLAUDE.md: a human needs to know what to add to data_static/fx_usd.csv next).
pub fn build_peers(conn: &Connection, fx_rates: &HashMap<String, f64>) -> Result<(usize, BTreeMap<String, usize>)> {
    conn.execute_batch("CREATE TABLE peers (cik BIGINT, peer_cik BIGINT, rank INTEGER, level VARCHAR, sic_used VARCHAR);")?;

    let mut stmt = conn.prepare(
        "SELECT c.cik, coalesce(c.sic, ''),
                sa.latest_value, sa.unit, sr.latest_value, sr.unit,
                c.primary_ticker IS NOT NULL AS listed,
                EXISTS (SELECT 1 FROM facts_annual f WHERE f.cik = c.cik
                        AND date_diff('day', f.period_end, CURRENT_DATE) <= 1096) AS recent
         FROM companies c
         LEFT JOIN summary sa ON sa.cik = c.cik AND sa.metric = 'total_assets'
         LEFT JOIN summary sr ON sr.cik = c.cik AND sr.metric = 'revenue'
         WHERE c.sic IS NOT NULL AND c.sic <> ''",
    )?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(u64, String, Option<f64>, Option<String>, Option<f64>, Option<String>, bool, bool)> = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?,
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;

    // Built once per row (not once per use in `pool` and again in `targets`, which would count
    // an unknown currency twice for any company that's both) so `unknown_currencies` reports
    // actual company counts.
    let mut unknown_currencies: BTreeMap<String, usize> = BTreeMap::new();
    let infos: Vec<CompanyInfo> = rows
        .iter()
        .map(|(cik, sic, av, au, rv, ru, ..)| {
            let assets_usd = match (av, au) {
                (Some(v), Some(u)) => Some(match crate::fx::to_usd(fx_rates, *v, u) {
                    Some(usd) => AssetUsd::Known(usd),
                    None => {
                        *unknown_currencies.entry(u.clone()).or_insert(0) += 1;
                        AssetUsd::UnknownCurrency
                    }
                }),
                _ => None,
            };
            let revenue_usd = match (rv, ru) {
                (Some(v), Some(u)) => crate::fx::to_usd(fx_rates, *v, u),
                _ => None,
            };
            CompanyInfo { cik: *cik, sic: sic.clone(), assets_usd, revenue_usd }
        })
        .collect();

    // Both the candidate pool and the targets need a primary_ticker (so a subsidiary or an
    // inactive pre-reorg CIK with no ticker — e.g. Dell International L.L.C., the old "Google
    // Inc." CIK — is never proposed as someone's peer) and recent data (so a company's own
    // closeness ranking isn't compared against stale figures either).
    let eligible = |(_, (_, _, _, _, _, _, listed, recent)): &(_, &(_, _, _, _, _, _, bool, bool))| *listed && *recent;
    let pool: Vec<CompanyInfo> =
        infos.iter().cloned().zip(rows.iter()).filter(eligible).map(|(info, _)| info).collect();
    let targets: Vec<CompanyInfo> = infos.into_iter().zip(rows.iter()).filter(eligible).map(|(info, _)| info).collect();

    let peer_rows = peers::compute_peers(&targets, &pool);
    let mut app = conn.appender("peers")?;
    for p in &peer_rows {
        app.append_row(params![p.cik as i64, p.peer_cik as i64, p.rank, p.level, p.sic_used])?;
    }
    app.flush()?;
    Ok((peer_rows.len(), unknown_currencies))
}

pub fn export_parquet(conn: &Connection, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let d = dir.display().to_string().replace('\'', "''");
    conn.execute_batch(&format!(
        "COPY (SELECT * FROM growth ORDER BY cik, metric, period_end) TO '{d}/growth.parquet' (FORMAT PARQUET);
         COPY (SELECT * FROM summary ORDER BY cik, metric) TO '{d}/summary.parquet' (FORMAT PARQUET);
         COPY (SELECT c.primary_ticker AS ticker, c.cik, c.name, c.sic, c.sic_description, c.exchange FROM companies c
               ORDER BY c.cik) TO '{d}/companies.parquet' (FORMAT PARQUET);
         COPY (SELECT ticker, cik FROM tickers ORDER BY cik, ticker) TO '{d}/tickers.parquet' (FORMAT PARQUET);
         COPY (SELECT * FROM peers ORDER BY cik, rank) TO '{d}/peers.parquet' (FORMAT PARQUET);
         COPY (SELECT * FROM quarterly ORDER BY cik, metric, period_end) TO '{d}/quarterly.parquet' (FORMAT PARQUET);"
    ))?;
    Ok(())
}

/// Writes `meta.json` (the site's "data as of" line): when this export was generated, and how
/// many companies it covers. `generated_at` is this call's wall-clock time (not any date held in
/// the data) in RFC 3339, UTC.
pub fn write_meta(conn: &Connection, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let company_count: i64 = conn.query_row("SELECT count(*) FROM companies", [], |r| r.get(0))?;
    let meta = serde_json::json!({
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "company_count": company_count,
    });
    std::fs::write(dir.join("meta.json"), serde_json::to_string_pretty(&meta)?)?;
    Ok(())
}

/// Print the last `years` years of every metric for a ticker.
pub fn report(conn: &Connection, ticker: &str, years: i64) -> Result<()> {
    let (cik, name): (i64, String) = conn
        .query_row(
            "SELECT c.cik, c.name FROM tickers t JOIN companies c ON c.cik = t.cik
             WHERE upper(t.ticker) = upper(?) LIMIT 1",
            params![ticker],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .with_context(|| format!("ticker {ticker} not found in database"))?;
    println!("{name} (CIK {cik})");

    let mut stmt = conn.prepare(
        "SELECT metric, CAST(period_end AS VARCHAR), value, unit, yoy, tag FROM growth
         WHERE cik = ? AND period_end >= (SELECT max(period_end) FROM growth WHERE cik = ?) - to_days(CAST(? AS INTEGER) * 365)
         ORDER BY metric, period_end",
    )?;
    let rows = stmt.query_map(params![cik, cik, years], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, f64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<f64>>(4)?,
            r.get::<_, String>(5)?,
        ))
    })?;
    let mut current = String::new();
    for row in rows {
        let (metric, end, value, unit, yoy, tag) = row?;
        if metric != current {
            println!("\n{metric} ({unit})");
            current = metric;
        }
        let g = yoy.map(|g| format!("{:+.1}%", g * 100.0)).unwrap_or_else(|| "-".into());
        println!("  {end}  {value:>20.2}  {g:>9}  {tag}");
    }

    let mut stmt = conn.prepare(
        "SELECT metric, cagr_5y FROM summary WHERE cik = ? AND cagr_5y IS NOT NULL ORDER BY metric",
    )?;
    let cagr = stmt.query_map(params![cik], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))?;
    let mut printed = false;
    for c in cagr {
        let (m, v) = c?;
        if !printed {
            println!("\n5-year CAGR");
            printed = true;
        }
        println!("  {m:<20} {:+.1}%", v * 100.0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sign change (or a zero base) makes "% change" meaningless; the `growth` view must
    /// leave `yoy` NULL there instead of reporting a number (JPM's operating cash flow case).
    #[test]
    fn yoy_null_on_sign_change() {
        let path = std::env::temp_dir().join(format!("edgar_db_test_{}.duckdb", std::process::id()));
        let conn = create(&path).unwrap();
        {
            let mut app = conn.appender("facts_stage").unwrap();
            // cik 1: loss (-100) to profit (50) — sign change, yoy must be NULL.
            app.append_row(params![1i64, "operating_cash_flow", "2019-12-31", -100.0, "USD", "us-gaap", "X", "2020-01-01", "a1", "test"]).unwrap();
            app.append_row(params![1i64, "operating_cash_flow", "2020-12-31", 50.0, "USD", "us-gaap", "X", "2021-01-01", "a2", "test"]).unwrap();
            // cik 2: positive both years — yoy computes normally.
            app.append_row(params![2i64, "revenue", "2019-12-31", 100.0, "USD", "us-gaap", "Y", "2020-01-01", "b1", "test"]).unwrap();
            app.append_row(params![2i64, "revenue", "2020-12-31", 150.0, "USD", "us-gaap", "Y", "2021-01-01", "b2", "test"]).unwrap();
            app.flush().unwrap();
        }
        finalize(&conn).unwrap();

        let yoy1: Option<f64> = conn
            .query_row("SELECT yoy FROM growth WHERE cik = 1 AND period_end = DATE '2020-12-31'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(yoy1, None);

        let yoy2: Option<f64> = conn
            .query_row("SELECT yoy FROM growth WHERE cik = 2 AND period_end = DATE '2020-12-31'", [], |r| r.get(0))
            .unwrap();
        assert!((yoy2.unwrap() - 0.5).abs() < 1e-9);

        drop(conn);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("duckdb.wal"));
    }

    /// End-to-end `build_peers`: two listed companies, same 4-digit SIC, each with a recent
    /// `total_assets` value — each must get exactly one peer row, pointing at the other, at
    /// `level = "sic4"`. Exercises the real SQL (recency via `date_diff`, the `summary` join
    /// for assets, the `tickers` join for "listed"), not just `peers::compute_peers` in
    /// isolation (already covered by its own unit tests in `src/peers.rs`).
    #[test]
    fn build_peers_links_same_sic_companies_by_asset_closeness() {
        let path = std::env::temp_dir().join(format!("edgar_db_peers_test_{}.duckdb", std::process::id()));
        let conn = create(&path).unwrap();
        let recent_end = (chrono::Utc::now().date_naive() - chrono::Duration::days(100)).to_string();
        conn.execute_batch(
            "INSERT INTO companies VALUES (1, 'A', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', 'AAA');
             INSERT INTO companies VALUES (2, 'B', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', 'BBB');
             INSERT INTO tickers VALUES ('AAA', 1, 'A');
             INSERT INTO tickers VALUES ('BBB', 2, 'B');",
        )
        .unwrap();
        {
            let mut app = conn.appender("facts_stage").unwrap();
            app.append_row(params![
                1i64, "total_assets", recent_end, 1000.0, "USD", "us-gaap", "Assets", recent_end, "a1", "priority"
            ])
            .unwrap();
            app.append_row(params![
                2i64, "total_assets", recent_end, 1100.0, "USD", "us-gaap", "Assets", recent_end, "b1", "priority"
            ])
            .unwrap();
            app.flush().unwrap();
        }
        finalize(&conn).unwrap();
        let fx_rates = crate::fx::load(Path::new("/nonexistent")).unwrap(); // USD only
        let (n, unknown) = build_peers(&conn, &fx_rates).unwrap();
        assert_eq!(n, 2, "each of the 2 companies gets exactly 1 peer: the other");
        assert!(unknown.is_empty(), "both companies report in USD, a known rate");

        let rows: Vec<(i64, i64, i32, String, String)> = conn
            .prepare("SELECT cik, peer_cik, rank, level, sic_used FROM peers ORDER BY cik")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![(1, 2, 1, "sic4".to_string(), "3571".to_string()), (2, 1, 1, "sic4".to_string(), "3571".to_string())]
        );

        drop(conn);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("duckdb.wal"));
    }

    /// A candidate with no `primary_ticker` (a subsidiary filed separately, like Dell
    /// International L.L.C., or an inactive pre-reorg CIK with no current ticker, like the old
    /// "Google Inc.") or with only stale (>3-year-old) annual data must never be proposed as
    /// anyone's peer, even when its total assets are the closest match of all candidates —
    /// `build_peers` must apply the same `listed && recent` eligibility to the candidate pool
    /// that it already applied to targets, not just to targets.
    #[test]
    fn build_peers_excludes_tickerless_and_stale_candidates_even_when_closest() {
        let path = std::env::temp_dir().join(format!("edgar_db_peers_eligibility_test_{}.duckdb", std::process::id()));
        let conn = create(&path).unwrap();
        let recent_end = (chrono::Utc::now().date_naive() - chrono::Duration::days(100)).to_string();
        let stale_end = (chrono::Utc::now().date_naive() - chrono::Duration::days(1500)).to_string();
        conn.execute_batch(
            "INSERT INTO companies VALUES (1, 'Target', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', 'AAA');
             INSERT INTO companies VALUES (2, 'Valid peer', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', 'BBB');
             INSERT INTO companies VALUES (3, 'No ticker', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', NULL);
             INSERT INTO companies VALUES (4, 'Stale only', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', 'DDD');
             INSERT INTO tickers VALUES ('AAA', 1, 'Target');
             INSERT INTO tickers VALUES ('BBB', 2, 'Valid peer');
             INSERT INTO tickers VALUES ('DDD', 4, 'Stale only');",
        )
        .unwrap();
        {
            let mut app = conn.appender("facts_stage").unwrap();
            // cik 2 (1005) is a worse asset match than cik 3 (1002) or cik 4 (1001), but only
            // cik 2 is both ticker-having and recent — it must be the only peer chosen.
            for (cik, end, assets) in
                [(1, &recent_end, 1000.0), (2, &recent_end, 1005.0), (3, &recent_end, 1002.0), (4, &stale_end, 1001.0)]
            {
                app.append_row(params![
                    cik as i64, "total_assets", end, assets, "USD", "us-gaap", "Assets", end, "x1", "priority"
                ])
                .unwrap();
            }
            app.flush().unwrap();
        }
        finalize(&conn).unwrap();
        let fx_rates = crate::fx::load(Path::new("/nonexistent")).unwrap();
        let (n, _) = build_peers(&conn, &fx_rates).unwrap();

        let peer_ciks: Vec<i64> = conn
            .prepare("SELECT peer_cik FROM peers WHERE cik = 1 ORDER BY rank")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(peer_ciks, vec![2], "only cik 2 has both a primary_ticker and recent data");
        assert_eq!(n, 2, "cik 1 -> cik 2, and cik 2 -> cik 1 (cik 2 is also a target with 1 eligible peer)");

        drop(conn);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("duckdb.wal"));
    }

    /// `build_peers` must convert each company's total assets to USD with `fx_rates` before
    /// `peers::compute_peers` ever compares them (not raw nominal figures), and must count a
    /// company whose currency isn't in `fx_rates` exactly once under that currency, not once per
    /// internal use of its `CompanyInfo` (the `pool`/`targets` double-count this fixes directly).
    #[test]
    fn build_peers_converts_to_usd_and_counts_unknown_currencies_once_each() {
        let path = std::env::temp_dir().join(format!("edgar_db_peers_fx_test_{}.duckdb", std::process::id()));
        let conn = create(&path).unwrap();
        let recent_end = (chrono::Utc::now().date_naive() - chrono::Duration::days(100)).to_string();
        conn.execute_batch(
            "INSERT INTO companies VALUES (1, 'A', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', 'AAA');
             INSERT INTO companies VALUES (2, 'B', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', 'BBB');
             INSERT INTO tickers VALUES ('AAA', 1, 'A');
             INSERT INTO tickers VALUES ('BBB', 2, 'B');",
        )
        .unwrap();
        {
            let mut app = conn.appender("facts_stage").unwrap();
            // cik 1: 1000 USD. cik 2: 100000 JPY, no JPY rate below — nominally far from 1000,
            // but at the real-world-ish rate it would be converted to, it'd be much closer than
            // its raw number suggests; either way, it must land as UnknownCurrency, not crash or
            // silently compare as if JPY and USD were the same unit.
            app.append_row(params![
                1i64, "total_assets", recent_end, 1000.0, "USD", "us-gaap", "Assets", recent_end, "a1", "priority"
            ])
            .unwrap();
            app.append_row(params![
                2i64, "total_assets", recent_end, 100_000.0, "JPY", "us-gaap", "Assets", recent_end, "b1", "priority"
            ])
            .unwrap();
            app.flush().unwrap();
        }
        finalize(&conn).unwrap();
        let fx_rates = crate::fx::load(Path::new("/nonexistent")).unwrap(); // USD only, no JPY rate
        let (n, unknown) = build_peers(&conn, &fx_rates).unwrap();
        assert_eq!(n, 2, "unknown-currency companies are still usable peers, just ranked last");
        assert_eq!(unknown.get("JPY"), Some(&1), "exactly one company (cik 2) has an unrated currency");
        assert_eq!(unknown.len(), 1);

        drop(conn);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("duckdb.wal"));
    }

    /// `write_meta` must report the real company count and a `generated_at` that actually
    /// parses as RFC 3339 — the site's "data as of" line reads both straight from this file.
    #[test]
    fn write_meta_reports_company_count_and_a_parseable_timestamp() {
        let path = std::env::temp_dir().join(format!("edgar_meta_test_{}.duckdb", std::process::id()));
        let conn = create(&path).unwrap();
        conn.execute_batch(
            "INSERT INTO companies VALUES (1, 'A', NULL, NULL, NULL, NULL, NULL, NULL, NULL);
             INSERT INTO companies VALUES (2, 'B', NULL, NULL, NULL, NULL, NULL, NULL, NULL);
             INSERT INTO companies VALUES (3, 'C', NULL, NULL, NULL, NULL, NULL, NULL, NULL);",
        )
        .unwrap();

        let dir = std::env::temp_dir().join(format!("edgar_meta_test_dir_{}", std::process::id()));
        write_meta(&conn, &dir).unwrap();
        let text = std::fs::read_to_string(dir.join("meta.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["company_count"], 3);
        let ts = v["generated_at"].as_str().unwrap();
        chrono::DateTime::parse_from_rfc3339(ts).unwrap_or_else(|e| panic!("not RFC 3339: {ts} ({e})"));

        drop(conn);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("duckdb.wal"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `read_ticker_entries` is the DB-free half of `load_tickers` — `llm-eval --out` uses it
    /// (via `primary_tickers`) to label rows with a ticker without opening (or needing) a database.
    #[test]
    fn read_ticker_entries_parses_without_a_database() {
        let path = std::env::temp_dir().join(format!("edgar_tickers_test_{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"0":{"cik_str":320193,"ticker":"AAPL","title":"Apple Inc."},"1":{"cik_str":1750,"ticker":"AIR","title":"AAR CORP"}}"#,
        )
        .unwrap();
        let entries = read_ticker_entries(&path).unwrap();
        assert_eq!(entries.len(), 2);
        let map = primary_tickers(&entries);
        assert_eq!(map[&320193], "AAPL");
        assert_eq!(map[&1750], "AIR");
        let _ = std::fs::remove_file(&path);
    }

    fn entry(cik: u64, ticker: &str) -> TickerEntry {
        TickerEntry { cik_str: cik, ticker: ticker.to_string(), title: String::new() }
    }

    /// The bug this fixes: JPM's only entry left in `primary_tickers`'s output used to be
    /// whichever of its tickers an unordered HashMap happened to keep, which could be the
    /// preferred-share ticker `JPM-PD` instead of the common-stock `JPM` — so searching "JPM"
    /// found nothing. A dash-free ticker, if one of this CIK's entries has one, must always win.
    #[test]
    fn primary_tickers_prefers_a_dash_free_ticker_over_a_later_or_earlier_dashed_one() {
        // JPM-PD (preferred) appears before JPM (common) in file order — JPM must still win.
        let before = primary_tickers(&[entry(19617, "JPM-PD"), entry(19617, "JPM")]);
        assert_eq!(before[&19617], "JPM");
        // And with the dash-free one first, it still wins (not a fluke of ordering).
        let after = primary_tickers(&[entry(19617, "JPM"), entry(19617, "JPM-PD")]);
        assert_eq!(after[&19617], "JPM");
    }

    /// When every ticker for a CIK contains a `-` (e.g. Berkshire's BRK-A/BRK-B, both share
    /// classes of common stock, not a preferred/common split), there's no dash-free option to
    /// prefer — the first one in file order is used, deterministically.
    #[test]
    fn primary_tickers_falls_back_to_the_first_entry_when_all_are_dashed() {
        let map = primary_tickers(&[entry(1067983, "BRK-A"), entry(1067983, "BRK-B")]);
        assert_eq!(map[&1067983], "BRK-A");
    }
}
