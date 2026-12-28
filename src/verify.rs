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
        (
            // A company must never be listed as its own peer.
            "peer_self", true,
            "SELECT s.ticker, 'peers', '', printf('peer_cik equals cik (%s)', CAST(p.cik AS VARCHAR))
             FROM peers p JOIN scope s ON s.cik = p.cik
             WHERE p.peer_cik = p.cik",
        ),
        (
            // A peer's own SIC must actually fall within the range `peers.level` claims:
            // sic4 needs the exact same 4-digit SIC, sic3/sic2 need the matching prefix.
            "peer_sic", true,
            "SELECT s.ticker, 'peers', '', printf('peer %s (sic %s) not within claimed level %s of self sic %s',
                    CAST(p.peer_cik AS VARCHAR), c2.sic, p.level, c1.sic)
             FROM peers p JOIN scope s ON s.cik = p.cik
             JOIN companies c1 ON c1.cik = p.cik
             JOIN companies c2 ON c2.cik = p.peer_cik
             WHERE (p.level = 'sic4' AND c1.sic <> c2.sic)
                OR (p.level = 'sic3' AND substr(c1.sic, 1, 3) <> substr(c2.sic, 1, 3))
                OR (p.level = 'sic2' AND substr(c1.sic, 1, 2) <> substr(c2.sic, 1, 2))",
        ),
        (
            // A peer must have a primary_ticker — db::build_peers already restricts its candidate
            // pool to this (CLAUDE.md: Dell International L.L.C. and the old pre-reorg "Google
            // Inc." CIK used to slip in as peers before that fix, since only `targets`, not the
            // candidate pool, required it), but this check catches a regression in that filter
            // directly from the data, independent of trusting the ingest code that built it.
            "peer_ticker", true,
            "SELECT s.ticker, 'peers', '', printf('peer %s has no primary_ticker (not a real listed company)',
                    CAST(p.peer_cik AS VARCHAR))
             FROM peers p JOIN scope s ON s.cik = p.cik
             JOIN companies c2 ON c2.cik = p.peer_cik
             WHERE c2.primary_ticker IS NULL",
        ),
        (
            // Pinned (ticker, cik) pairs for 5 well-known companies — checked only when we
            // actually hold that cik (a smaller fixture is fine). For each one held, the ticker
            // must still be in `tickers` pointing at that same cik, AND the company must have a
            // primary_ticker (search requires companies.ticker IS NOT NULL). Earlier drafts of
            // this check only looked at "does the ticker exist anywhere", which can never catch
            // the ticker vanishing entirely — exactly what happened to JPM (CLAUDE.md) when the
            // old HashMap-collapsing loader kept only the preferred share JPM-PD and silently
            // dropped the "JPM" entry: that check would have seen no "JPM" row at all and had
            // nothing to flag it as missing. Pinning to the cik lets the query assert the
            // positive ("JPM must map to cik 19617") instead of merely reacting to a leftover.
            "ticker_search", true,
            "WITH want(ticker, cik) AS (
                 VALUES ('AAPL', 320193), ('MSFT', 789019), ('JPM', 19617),
                        ('GOOGL', 1652044), ('BRK-B', 1067983)
             )
             SELECT w.ticker, 'search', '',
                    CASE
                      WHEN NOT EXISTS (SELECT 1 FROM tickers t WHERE upper(t.ticker) = upper(w.ticker) AND t.cik = w.cik)
                        THEN printf('ticker not found in tickers pointing to cik %s (may have been dropped, like JPM/JPM-PD)', CAST(w.cik AS VARCHAR))
                      ELSE printf('cik %s has no primary_ticker set, so site search can never find it', CAST(w.cik AS VARCHAR))
                    END
             FROM want w
             WHERE EXISTS (SELECT 1 FROM companies c WHERE c.cik = w.cik)
               AND (
                 NOT EXISTS (SELECT 1 FROM tickers t WHERE upper(t.ticker) = upper(w.ticker) AND t.cik = w.cik)
                 OR NOT EXISTS (SELECT 1 FROM companies c WHERE c.cik = w.cik AND c.primary_ticker IS NOT NULL)
               )",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use std::path::PathBuf;

    struct TempFile(PathBuf);
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// `peer_self` and `peer_sic` must catch a company listed as its own peer, and a peer whose
    /// actual SIC doesn't fall within the range `peers.level` claims — mistakes a bug in
    /// `peers::compute_peers` (or a hand-edited `peers` table) could otherwise make silently.
    /// One real `expected` row (that passes) keeps the baseline FAIL count at 0, so every FAIL
    /// this test sees comes from the two bad peer rows. Company 3 gets its own primary_ticker so
    /// this test isolates `peer_sic` from `peer_ticker` (covered separately below).
    #[test]
    fn peer_checks_catch_self_peer_and_sic_mismatch() {
        let db_path = std::env::temp_dir().join(format!("edgar_verify_peers_test_{}.duckdb", std::process::id()));
        let conn = db::create(&db_path).unwrap();
        conn.execute_batch(
            "INSERT INTO companies VALUES (1, 'A', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', 'AAA');
             INSERT INTO companies VALUES (3, 'C', NULL, NULL, NULL, '9999', 'x', 'Nasdaq', 'CCC');
             INSERT INTO tickers VALUES ('AAA', 1, 'A');
             INSERT INTO tickers VALUES ('CCC', 3, 'C');",
        )
        .unwrap();
        {
            let mut app = conn.appender("facts_stage").unwrap();
            app.append_row(duckdb::params![
                1i64, "revenue", "2020-01-01", 1.0, "USD", "us-gaap", "Revenues", "2020-02-01", "a1", "priority"
            ])
            .unwrap();
            app.flush().unwrap();
        }
        db::finalize(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE peers (cik BIGINT, peer_cik BIGINT, rank INTEGER, level VARCHAR, sic_used VARCHAR);
             INSERT INTO peers VALUES (1, 1, 1, 'sic4', '3571');
             INSERT INTO peers VALUES (1, 3, 2, 'sic4', '3571');",
        )
        .unwrap();

        let exp_path = TempFile(std::env::temp_dir().join(format!("edgar_verify_peers_exp_{}.csv", std::process::id())));
        std::fs::write(&exp_path.0, "ticker,metric,period_end,value,rel_tol\nAAA,revenue,2020-01-01,1,0.01\n").unwrap();
        let allow_path = TempFile(std::env::temp_dir().join(format!("edgar_verify_peers_allow_{}.csv", std::process::id())));
        std::fs::write(&allow_path.0, "ticker,check,metric,period_end,reason\n").unwrap();

        let fails = run(&conn, &exp_path.0, &allow_path.0).unwrap();
        assert_eq!(fails, 2, "expected exactly the self-peer and sic-mismatch FAILs, nothing else");

        drop(conn);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("duckdb.wal"));
    }

    /// `peer_ticker` must FAIL when a peer has no `primary_ticker` — the state a subsidiary
    /// filed separately from its parent (Dell International L.L.C.) or an inactive pre-reorg CIK
    /// with no current ticker (the old "Google Inc.") would be in. A peer that does have one must
    /// stay silent.
    #[test]
    fn peer_ticker_catches_a_peer_with_no_primary_ticker() {
        let db_path = std::env::temp_dir().join(format!("edgar_verify_peer_ticker_test_{}.duckdb", std::process::id()));
        let conn = db::create(&db_path).unwrap();
        conn.execute_batch(
            "INSERT INTO companies VALUES (1, 'A', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', 'AAA');
             INSERT INTO companies VALUES (2, 'Subsidiary', NULL, NULL, NULL, '3571', 'x', 'Nasdaq', NULL);
             INSERT INTO tickers VALUES ('AAA', 1, 'A');",
        )
        .unwrap();
        {
            let mut app = conn.appender("facts_stage").unwrap();
            app.append_row(duckdb::params![
                1i64, "revenue", "2020-01-01", 1.0, "USD", "us-gaap", "Revenues", "2020-02-01", "a1", "priority"
            ])
            .unwrap();
            app.flush().unwrap();
        }
        db::finalize(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE peers (cik BIGINT, peer_cik BIGINT, rank INTEGER, level VARCHAR, sic_used VARCHAR);
             INSERT INTO peers VALUES (1, 2, 1, 'sic4', '3571');",
        )
        .unwrap();

        let exp_path =
            TempFile(std::env::temp_dir().join(format!("edgar_verify_peer_ticker_exp_{}.csv", std::process::id())));
        std::fs::write(&exp_path.0, "ticker,metric,period_end,value,rel_tol\nAAA,revenue,2020-01-01,1,0.01\n").unwrap();
        let allow_path =
            TempFile(std::env::temp_dir().join(format!("edgar_verify_peer_ticker_allow_{}.csv", std::process::id())));
        std::fs::write(&allow_path.0, "ticker,check,metric,period_end,reason\n").unwrap();

        let fails = run(&conn, &exp_path.0, &allow_path.0).unwrap();
        assert_eq!(fails, 1, "peer cik 2 has no primary_ticker");

        conn.execute_batch("UPDATE companies SET primary_ticker = 'BBB' WHERE cik = 2;").unwrap();
        let fails = run(&conn, &exp_path.0, &allow_path.0).unwrap();
        assert_eq!(fails, 0, "once the peer has a primary_ticker, the check is quiet");

        drop(conn);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("duckdb.wal"));
    }

    /// `ticker_search` is pinned to real (ticker, cik) pairs (here JPM / 19617) so it catches the
    /// ticker being *entirely missing* from `tickers` — not just present-but-unfindable. A check
    /// that only asked "does a ticker spelled JPM exist anywhere" would have stayed silent in
    /// exactly the original bug (CLAUDE.md): the old `HashMap`-collapsing loader kept only the
    /// preferred share "JPM-PD" for cik 19617 and dropped "JPM" outright, so there'd have been no
    /// "JPM" row to react to at all. Also covers: ticker present but `primary_ticker` unset (still
    /// unfindable by the site's search), the normal passing case, and a pinned cik we don't hold
    /// (JPM here if we only loaded, say, AAPL/MSFT — never counted, not even looked at).
    #[test]
    fn ticker_search_catches_a_missing_ticker_and_a_missing_primary_ticker() {
        const JPM_CIK: i64 = 19617;
        let db_path = std::env::temp_dir().join(format!("edgar_verify_ticker_search_test_{}.duckdb", std::process::id()));
        let conn = db::create(&db_path).unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO companies VALUES ({JPM_CIK}, 'JPMorgan', NULL, NULL, NULL, '6021', 'x', 'NYSE', NULL);
             INSERT INTO tickers VALUES ('JPM-PD', {JPM_CIK}, 'JPMorgan');"
        ))
        .unwrap();
        db::finalize(&conn).unwrap();
        conn.execute_batch(
            "CREATE TABLE peers (cik BIGINT, peer_cik BIGINT, rank INTEGER, level VARCHAR, sic_used VARCHAR);",
        )
        .unwrap();

        let exp_path =
            TempFile(std::env::temp_dir().join(format!("edgar_verify_ticker_search_exp_{}.csv", std::process::id())));
        std::fs::write(&exp_path.0, "ticker,metric,period_end,value,rel_tol\n").unwrap();
        let allow_path =
            TempFile(std::env::temp_dir().join(format!("edgar_verify_ticker_search_allow_{}.csv", std::process::id())));
        std::fs::write(&allow_path.0, "ticker,check,metric,period_end,reason\n").unwrap();

        // 1. Only "JPM-PD" exists for cik 19617 — the literal "JPM" ticker is entirely absent.
        //    This is the original bug: the old check (gated on "does JPM exist anywhere") would
        //    have found nothing to flag.
        let fails = run(&conn, &exp_path.0, &allow_path.0).unwrap();
        assert_eq!(fails, 1, "the \"JPM\" ticker itself is missing for cik 19617 (only JPM-PD survived)");

        // 2. "JPM" now exists and points at the right cik, but the company still has no
        //    primary_ticker — still unfindable by the site's search (c.ticker IS NOT NULL).
        conn.execute_batch(&format!("INSERT INTO tickers VALUES ('JPM', {JPM_CIK}, 'JPMorgan');")).unwrap();
        let fails = run(&conn, &exp_path.0, &allow_path.0).unwrap();
        assert_eq!(fails, 1, "JPM exists now, but cik 19617 still has no primary_ticker");

        // 3. primary_ticker set — fully findable, check goes quiet.
        conn.execute_batch(&format!("UPDATE companies SET primary_ticker = 'JPM' WHERE cik = {JPM_CIK};")).unwrap();
        let fails = run(&conn, &exp_path.0, &allow_path.0).unwrap();
        assert_eq!(fails, 0, "once primary_ticker is set, JPM is findable and the check is quiet");

        drop(conn);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("duckdb.wal"));
    }
}
