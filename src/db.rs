//! DuckDB storage. The database is rebuilt from companyfacts.zip on every run
//! (everything in it is reproducible); only tag_map.csv is carried between runs.

use anyhow::{Context, Result};
use duckdb::{Connection, params};
use serde::Deserialize;
use std::collections::HashMap;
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
        "CREATE TABLE companies (cik BIGINT, name VARCHAR, latest_annual_filed VARCHAR, latest_annual_end VARCHAR, latest_annual_accn VARCHAR);
         CREATE TABLE tickers (ticker VARCHAR, cik BIGINT, title VARCHAR);
         CREATE TABLE facts_stage (
             cik BIGINT, metric VARCHAR, period_end VARCHAR, value DOUBLE, unit VARCHAR,
             taxonomy VARCHAR, tag VARCHAR, filed VARCHAR, accn VARCHAR, source VARCHAR);",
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

/// Parses company_tickers.json into a CIK→ticker map, without touching a database. Shared by
/// `load_tickers` (which also populates the `tickers` table) and anything that just needs the
/// lookup, such as `llm-eval`'s `--out` CSV.
pub fn read_ticker_map(path: &Path) -> Result<HashMap<u64, TickerEntry>> {
    serde_json::from_str::<HashMap<String, TickerEntry>>(&std::fs::read_to_string(path)?)
        .context("parse company_tickers.json")
        .map(|m| m.into_values().map(|e| (e.cik_str, e)).collect())
}

/// Loads company_tickers.json; returns each listed CIK's ticker.
pub fn load_tickers(conn: &Connection, path: &Path) -> Result<HashMap<u64, String>> {
    let map = read_ticker_map(path)?;
    let mut app = conn.appender("tickers")?;
    let mut tickers = HashMap::new();
    for e in map.into_values() {
        app.append_row(params![e.ticker, e.cik_str as i64, e.title])?;
        tickers.insert(e.cik_str, e.ticker.clone());
    }
    app.flush()?;
    Ok(tickers)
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

pub fn export_parquet(conn: &Connection, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let d = dir.display().to_string().replace('\'', "''");
    conn.execute_batch(&format!(
        "COPY (SELECT * FROM growth ORDER BY cik, metric, period_end) TO '{d}/growth.parquet' (FORMAT PARQUET);
         COPY (SELECT * FROM summary ORDER BY cik, metric) TO '{d}/summary.parquet' (FORMAT PARQUET);
         COPY (SELECT t.ticker, c.cik, c.name FROM companies c LEFT JOIN tickers t ON t.cik = c.cik
               ORDER BY c.cik, t.ticker) TO '{d}/companies.parquet' (FORMAT PARQUET);"
    ))?;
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

    /// `read_ticker_map` is the DB-free half of `load_tickers` — `llm-eval --out` uses it to
    /// label rows with a ticker without opening (or needing) a database.
    #[test]
    fn read_ticker_map_parses_without_a_database() {
        let path = std::env::temp_dir().join(format!("edgar_tickers_test_{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"0":{"cik_str":320193,"ticker":"AAPL","title":"Apple Inc."},"1":{"cik_str":1750,"ticker":"AIR","title":"AAR CORP"}}"#,
        )
        .unwrap();
        let map = read_ticker_map(&path).unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map[&320193].ticker, "AAPL");
        assert_eq!(map[&1750].ticker, "AIR");
        let _ = std::fs::remove_file(&path);
    }
}
