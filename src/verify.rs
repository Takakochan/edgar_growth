//! `verify`: the judge of the dev loop.
//!
//! 1. Expected values (tests/expected.csv): figures checked by hand against filings / press releases.
//! 2. Anomaly checks that need no ground truth, run for the tickers listed in expected.csv.
//!
//! Every problem prints one line starting with FAIL or WARN. FAILs make the process exit 1.
//! A FAIL that is known to be legitimate can be silenced in tests/allowlist.csv
//! (ticker,check,metric,period_end,reason) — only a human should add rows there.

use anyhow::{Context, Result};
use duckdb::{Connection, params};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

#[derive(Deserialize)]
struct Expected {
    ticker: String,
    metric: String,
    period_end: String,
    value: f64,
    #[serde(default)]
    unit: String,
    rel_tol: f64,
    #[serde(default)]
    source: String,
}

#[derive(Deserialize)]
struct Allow {
    ticker: String,
    check: String,
    #[serde(default)]
    metric: String,
    #[serde(default)]
    period_end: String,
    #[serde(default)]
    #[allow(dead_code)]
    reason: String,
}

struct Tally {
    pass: usize,
    fail: usize,
    warn: usize,
    allowed: usize,
    allow: HashSet<(String, String, String, String)>,
}

impl Tally {
    fn fail(&mut self, check: &str, ticker: &str, metric: &str, period: &str, msg: &str) {
        let key = (ticker.to_uppercase(), check.to_string(), metric.to_string(), period.to_string());
        let key_any_period = (ticker.to_uppercase(), check.to_string(), metric.to_string(), String::new());
        if self.allow.contains(&key) || self.allow.contains(&key_any_period) {
            self.allowed += 1;
            println!("ALLOW {check:<16} {ticker:<6} {metric:<20} {period:<10}  {msg}");
        } else {
            self.fail += 1;
            println!("FAIL  {check:<16} {ticker:<6} {metric:<20} {period:<10}  {msg}");
        }
    }
    fn warn(&mut self, check: &str, ticker: &str, metric: &str, period: &str, msg: &str) {
        self.warn += 1;
        println!("WARN  {check:<16} {ticker:<6} {metric:<20} {period:<10}  {msg}");
    }
}

fn read_csv<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>> {
    if !path.exists() {
        return Ok(vec![]);
    }
    let mut rdr = csv::ReaderBuilder::new().comment(Some(b'#')).trim(csv::Trim::All).from_path(path)?;
    rdr.deserialize().map(|r| r.with_context(|| format!("bad row in {path:?}"))).collect()
}

/// Returns the number of (non-allowlisted) FAILs.
pub fn run(conn: &Connection, expected_path: &Path, allow_path: &Path) -> Result<usize> {
    let expected: Vec<Expected> = read_csv(expected_path)?;
    let allow: Vec<Allow> = read_csv(allow_path)?;
    let mut t = Tally {
        pass: 0,
        fail: 0,
        warn: 0,
        allowed: 0,
        allow: allow
            .into_iter()
            .map(|a| (a.ticker.to_uppercase(), a.check, a.metric, a.period_end))
            .collect(),
    };

    // ---- 1. Expected values
    let mut stmt = conn.prepare(
        "SELECT f.value, f.unit, f.tag FROM facts_annual f JOIN tickers t ON t.cik = f.cik
         WHERE upper(t.ticker) = upper(?) AND f.metric = ? AND f.period_end = CAST(? AS DATE)",
    )?;
    for e in &expected {
        let rows: Vec<(f64, String, String)> = stmt
            .query_map(params![e.ticker, e.metric, e.period_end], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let src = if e.source.is_empty() { String::new() } else { format!(" [{}]", e.source) };
        match rows.as_slice() {
            [] => t.fail("expected", &e.ticker, &e.metric, &e.period_end, &format!("missing; want {} {}{src}", e.value, e.unit)),
            [(v, unit, tag)] => {
                let rel = if e.value == 0.0 { v.abs() } else { (v - e.value).abs() / e.value.abs() };
                let unit_ok = e.unit.is_empty() || e.unit == *unit;
                if rel <= e.rel_tol && unit_ok {
                    t.pass += 1;
                } else {
                    t.fail("expected", &e.ticker, &e.metric, &e.period_end, &format!(
                        "got {v} {unit} ({tag}), want {} {} (off {:.2}%){src}",
                        e.value, e.unit, rel * 100.0
                    ));
                }
            }
            _ => t.fail("expected", &e.ticker, &e.metric, &e.period_end, &format!("{} rows for one period", rows.len())),
        }
    }

    // ---- 2. Anomaly checks, scoped to tickers in expected.csv
    conn.execute_batch("CREATE OR REPLACE TEMP TABLE scope (ticker VARCHAR, cik BIGINT);")?;
    let tickers: HashSet<String> = expected.iter().map(|e| e.ticker.to_uppercase()).collect();
    for tk in &tickers {
        let n = conn.execute(
            "INSERT INTO scope SELECT upper(ticker), cik FROM tickers WHERE upper(ticker) = ? LIMIT 1",
            params![tk],
        )?;
        if n == 0 {
            t.fail("ticker", tk, "", "", "ticker not in tickers table");
        }
    }

    // (check, is_fail, sql returning ticker, metric, period_end, message)
    let checks: &[(&str, bool, &str)] = &[
        (
            // Growth across a sign change (or from/to zero) is meaningless and should be NULL.
            "sign_yoy", true,
            "WITH g AS (SELECT cik, metric, period_end, value, yoy,
                         LAG(value) OVER (PARTITION BY cik, metric ORDER BY period_end) AS prev FROM growth)
             SELECT s.ticker, g.metric, CAST(g.period_end AS VARCHAR),
                    printf('yoy %.1f%% from %.4g to %.4g', g.yoy * 100, g.prev, g.value)
             FROM g JOIN scope s ON s.cik = g.cik
             WHERE g.yoy IS NOT NULL AND (g.value <= 0 OR g.prev <= 0)",
        ),
        (
            // Per-share values jumping by ~an integer factor = an unadjusted stock split.
            "split_suspect", true,
            "WITH g AS (SELECT cik, metric, period_end, value,
                         LAG(value) OVER (PARTITION BY cik, metric ORDER BY period_end) AS prev FROM growth
                        WHERE metric = 'eps_diluted'),
                  r AS (SELECT *, greatest(prev / value, value / prev) AS ratio FROM g WHERE prev > 0 AND value > 0)
             SELECT s.ticker, r.metric, CAST(r.period_end AS VARCHAR),
                    printf('%.4g -> %.4g (x%.2f), looks like an unadjusted split', r.prev, r.value, r.ratio)
             FROM r JOIN scope s ON s.cik = r.cik
             WHERE r.ratio >= 1.8 AND abs(r.ratio - round(r.ratio)) / round(r.ratio) <= 0.05",
        ),
        (
            "duplicate_period", true,
            "SELECT s.ticker, f.metric, CAST(f.period_end AS VARCHAR), printf('%d rows', count(*))
             FROM facts_annual f JOIN scope s ON s.cik = f.cik
             GROUP BY s.ticker, f.metric, f.period_end HAVING count(*) > 1",
        ),
        (
            // An annual report was filed long after the newest period we hold → we lost a year.
            "stale_data", true,
            "WITH m AS (SELECT cik, max(period_end) AS our_end FROM facts_annual GROUP BY cik)
             SELECT s.ticker, '', CAST(m.our_end AS VARCHAR),
                    printf('annual report filed %s, but newest tracked period is %s', c.latest_annual_filed, m.our_end)
             FROM scope s JOIN companies c ON c.cik = s.cik JOIN m ON m.cik = s.cik
             WHERE date_diff('day', m.our_end, CAST(c.latest_annual_filed AS DATE)) > 200",
        ),
        (
            // The filings contain financial data for a newer period than any metric we track
            // → some tag is probably missing from metrics.rs.
            "newer_untracked", true,
            "WITH m AS (SELECT cik, max(period_end) AS our_end FROM facts_annual GROUP BY cik)
             SELECT s.ticker, '', CAST(m.our_end AS VARCHAR),
                    printf('filings have data through %s, tracked metrics stop at %s', c.latest_annual_end, m.our_end)
             FROM scope s JOIN companies c ON c.cik = s.cik JOIN m ON m.cik = s.cik
             WHERE date_diff('day', m.our_end, CAST(c.latest_annual_end AS DATE)) > 31",
        ),
        (
            // One metric ends earlier than the company's other metrics → tag change for that metric?
            "metric_lagging", false,
            "WITH pm AS (SELECT cik, metric, max(period_end) AS m_end FROM facts_annual GROUP BY cik, metric),
                  pc AS (SELECT cik, max(m_end) AS c_end FROM pm GROUP BY cik)
             SELECT s.ticker, pm.metric, CAST(pm.m_end AS VARCHAR), printf('company has data through %s', pc.c_end)
             FROM pm JOIN pc ON pc.cik = pm.cik JOIN scope s ON s.cik = pm.cik
             WHERE date_diff('day', pm.m_end, pc.c_end) > 31",
        ),
        (
            "big_yoy", false,
            "WITH g AS (SELECT cik, metric, period_end, value, yoy,
                         LAG(value) OVER (PARTITION BY cik, metric ORDER BY period_end) AS prev FROM growth)
             SELECT s.ticker, g.metric, CAST(g.period_end AS VARCHAR), printf('yoy %+.1f%%', g.yoy * 100)
             FROM g JOIN scope s ON s.cik = g.cik
             WHERE abs(g.yoy) > 0.8 AND g.value > 0 AND g.prev > 0",
        ),
    ];

    for (check, is_fail, sql) in checks {
        let mut st = conn.prepare(sql)?;
        let rows: Vec<(String, String, String, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_, _>>()?;
        for (tk, metric, period, msg) in rows {
            if *is_fail {
                t.fail(check, &tk, &metric, &period, &msg);
            } else {
                t.warn(check, &tk, &metric, &period, &msg);
            }
        }
    }

    println!(
        "\nverify: {} expected values passed, {} FAIL, {} WARN, {} allowlisted",
        t.pass, t.fail, t.warn, t.allowed
    );
    Ok(t.fail)
}
