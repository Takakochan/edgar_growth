#!/usr/bin/env python3
"""TASKS.md Q0: tests for quarterly.parquet, written before any of Q1-Q4 (the quarterly/TTM
ingest work) exist — meant to fail until they're done.

Assumed schema of quarterly.parquet (one row per company, metric, and quarter — no separate
rows for TTM, which lives as a column on the quarter it ends on, so there is never a second row
sharing the same (cik, period_end, metric)):

    cik            BIGINT  -- matches companies.parquet's cik
    metric         VARCHAR -- e.g. revenue, net_income, operating_income, operating_cash_flow,
                              eps, total_assets (note: "eps", not annual's "eps_diluted" --
                              tests/quarterly_expected.csv is the source of truth for this name)
    period_start   DATE
    period_end     DATE
    fiscal_quarter SMALLINT -- 1-4; identifies the Q4 "plug" (full year minus Q1-Q3) rows
    value          DOUBLE  -- NULL for metric='eps' AND fiscal_quarter=4 (human decision: Q4 EPS
                              is left empty, never derived)
    unit           VARCHAR
    yoy            DOUBLE  -- vs. the same fiscal quarter ~1 year earlier; NULL if there's no
                              quarter 350-380 days before this one
    ttm            DOUBLE  -- trailing-twelve-months sum of this and the previous 3 consecutive
                              quarters; NULL for metric='eps' always (no TTM EPS), and NULL
                              whenever any of those 4 quarters is missing

Checks every row of tests/quarterly_expected.csv (human-authored, never edited by Claude) against
quarterly.parquet within its own `tol`, and that a row whose expected value is NULL really has a
NULL value in the parquet (not just an absent row) -- plus the structural invariants CLAUDE.md
decided for every row, not just the ones the expected CSV happens to cover: quarter length
80-100 days, no duplicate (cik, period_end, metric), TTM is exactly the sum of 4 consecutive
quarters or else NULL, YoY only present when a matching quarter 350-380 days earlier exists,
TTM and Q4 EPS are always NULL, at most 20 quarters kept per (cik, metric), and TSM (a 20-F
filer, cik 1046179) has zero quarterly rows at all.

    python3 -I scripts/test_quarterly.py <export-dir>
"""

import csv
import sys
from pathlib import Path

import duckdb

TSM_CIK = 1046179

pass_count = 0
fail_count = 0


def ok(desc: str) -> None:
    global pass_count
    pass_count += 1
    print(f"ok    - {desc}")


def fail(desc: str, detail: str = "") -> None:
    global fail_count
    fail_count += 1
    print(f"FAIL  - {desc}", file=sys.stderr)
    if detail:
        print(f"        {detail}", file=sys.stderr)


def load_expected(path: Path) -> list[dict]:
    rows = []
    with path.open(newline="", encoding="utf-8") as f:
        lines = [line for line in f if not line.lstrip().startswith("#")]
        for row in csv.DictReader(lines):
            value = None if row["value"] == "NULL" else float(row["value"])
            tol = float(row["tol"]) if row["tol"] else None
            rows.append({
                "ticker": row["ticker"],
                "period_end": row["period_end"],
                "metric": row["metric"],
                "value": value,
                "tol": tol,
                "source": row["source"],
            })
    return rows


def check_expected_values(con: duckdb.DuckDBPyConnection, expected: list[dict]) -> None:
    for row in expected:
        label = f"{row['ticker']} {row['period_end']} {row['metric']}"
        cik_row = con.execute(
            "SELECT cik FROM companies WHERE ticker = ?", [row["ticker"]]
        ).fetchone()
        if cik_row is None:
            fail(f"expected row {label}: ticker not found in companies.parquet at all")
            continue
        cik = cik_row[0]
        got = con.execute(
            "SELECT value FROM quarterly WHERE cik = ? AND period_end = ? AND metric = ?",
            [cik, row["period_end"], row["metric"]],
        ).fetchall()
        if not got:
            fail(f"expected row {label}: no matching row in quarterly.parquet")
            continue
        got_value = got[0][0]
        if row["value"] is None:
            if got_value is None:
                ok(f"expected row {label}: NULL as expected")
            else:
                fail(f"expected row {label}: expected NULL, got {got_value}")
        else:
            if got_value is None:
                fail(f"expected row {label}: expected {row['value']} (tol {row['tol']}), got NULL")
            elif abs(got_value - row["value"]) <= row["tol"]:
                ok(f"expected row {label}: {got_value} within tol {row['tol']} of {row['value']}")
            else:
                fail(
                    f"expected row {label}: {got_value} not within tol {row['tol']} of {row['value']}",
                    f"diff = {abs(got_value - row['value'])}",
                )


def check_quarter_length(con: duckdb.DuckDBPyConnection) -> None:
    bad = con.execute(
        "SELECT cik, metric, period_end FROM quarterly "
        "WHERE date_diff('day', period_start, period_end) NOT BETWEEN 80 AND 100"
    ).fetchall()
    if bad:
        fail(
            "every quarter's period_start..period_end is 80-100 days",
            f"{len(bad)} row(s) outside that range, e.g. {bad[:3]}",
        )
    else:
        ok("every quarter's period_start..period_end is 80-100 days")


def check_no_duplicates(con: duckdb.DuckDBPyConnection) -> None:
    dupes = con.execute(
        "SELECT cik, period_end, metric, count(*) FROM quarterly "
        "GROUP BY cik, period_end, metric HAVING count(*) > 1"
    ).fetchall()
    if dupes:
        fail(
            "no duplicate (cik, period_end, metric) rows",
            f"{len(dupes)} duplicated key(s), e.g. {dupes[:3]}",
        )
    else:
        ok("no duplicate (cik, period_end, metric) rows")


def check_ttm(con: duckdb.DuckDBPyConnection) -> None:
    eps_ttm = con.execute("SELECT count(*) FROM quarterly WHERE metric = 'eps' AND ttm IS NOT NULL").fetchone()[0]
    if eps_ttm:
        fail("TTM is always NULL for eps", f"{eps_ttm} eps row(s) have a non-NULL ttm")
    else:
        ok("TTM is always NULL for eps")

    rows = con.execute(
        """
        WITH w AS (
          SELECT cik, metric, period_end, value, ttm,
                 LAG(value, 1) OVER win AS v1, LAG(value, 2) OVER win AS v2, LAG(value, 3) OVER win AS v3,
                 LAG(period_end, 3) OVER win AS end_3_back
          FROM quarterly WHERE metric <> 'eps'
          WINDOW win AS (PARTITION BY cik, metric ORDER BY period_end)
        )
        SELECT cik, metric, period_end, value, ttm, v1, v2, v3,
               date_diff('day', end_3_back, period_end) AS span
        FROM w
        """
    ).fetchall()
    wrong_when_present = []
    missing_when_computable = []
    for cik, metric, period_end, value, ttm, v1, v2, v3, span in rows:
        four_consecutive = v1 is not None and v2 is not None and v3 is not None and span is not None and 230 <= span <= 310
        if ttm is not None:
            if not four_consecutive:
                wrong_when_present.append((cik, metric, period_end, "ttm set but 4 consecutive quarters aren't all present"))
            else:
                computed = value + v1 + v2 + v3
                if abs(ttm - computed) > max(1e-6 * abs(computed), 1e-6):
                    wrong_when_present.append((cik, metric, period_end, f"ttm={ttm} != sum={computed}"))
        elif four_consecutive:
            missing_when_computable.append((cik, metric, period_end))
    if wrong_when_present:
        fail(
            "non-eps TTM, when present, is exactly the sum of 4 consecutive quarters",
            f"{len(wrong_when_present)} bad row(s), e.g. {wrong_when_present[:3]}",
        )
    else:
        ok("non-eps TTM, when present, is exactly the sum of 4 consecutive quarters")
    if missing_when_computable:
        fail(
            "non-eps TTM is filled in whenever 4 consecutive quarters are available",
            f"{len(missing_when_computable)} row(s) left NULL despite having all 4, e.g. {missing_when_computable[:3]}",
        )
    else:
        ok("non-eps TTM is filled in whenever 4 consecutive quarters are available")


def check_yoy(con: duckdb.DuckDBPyConnection) -> None:
    rows = con.execute(
        """
        SELECT a.cik, a.metric, a.period_end, a.yoy,
               (SELECT b.value FROM quarterly b
                WHERE b.cik = a.cik AND b.metric = a.metric
                  AND date_diff('day', b.period_end, a.period_end) BETWEEN 350 AND 380
                LIMIT 1) AS prior_value
        FROM quarterly a
        """
    ).fetchall()
    present_without_prior = [r for r in rows if r[3] is not None and r[4] is None]
    missing_despite_prior = [r for r in rows if r[3] is None and r[4] is not None]
    if present_without_prior:
        fail(
            "yoy is only set when a quarter 350-380 days earlier exists",
            f"{len(present_without_prior)} row(s), e.g. {present_without_prior[:3]}",
        )
    else:
        ok("yoy is only set when a quarter 350-380 days earlier exists")
    if missing_despite_prior:
        fail(
            "yoy is filled in whenever a matching prior-year quarter exists",
            f"{len(missing_despite_prior)} row(s) left NULL despite one existing, e.g. {missing_despite_prior[:3]}",
        )
    else:
        ok("yoy is filled in whenever a matching prior-year quarter exists")


def check_q4_eps_null(con: duckdb.DuckDBPyConnection) -> None:
    bad = con.execute(
        "SELECT count(*) FROM quarterly WHERE metric = 'eps' AND fiscal_quarter = 4 AND value IS NOT NULL"
    ).fetchone()[0]
    if bad:
        fail("Q4 eps value is always NULL", f"{bad} row(s) have a non-NULL Q4 eps value")
    else:
        ok("Q4 eps value is always NULL")


def check_max_20_quarters(con: duckdb.DuckDBPyConnection) -> None:
    over = con.execute(
        "SELECT cik, metric, count(*) FROM quarterly GROUP BY cik, metric HAVING count(*) > 20"
    ).fetchall()
    if over:
        fail("at most 20 quarters kept per (cik, metric)", f"{len(over)} (cik, metric) pair(s) over 20, e.g. {over[:3]}")
    else:
        ok("at most 20 quarters kept per (cik, metric)")


def check_tsm_has_no_quarters(con: duckdb.DuckDBPyConnection) -> None:
    count = con.execute("SELECT count(*) FROM quarterly WHERE cik = ?", [TSM_CIK]).fetchone()[0]
    if count:
        fail(f"TSM (cik {TSM_CIK}, a 20-F filer) has zero quarterly rows", f"found {count} row(s)")
    else:
        ok(f"TSM (cik {TSM_CIK}, a 20-F filer) has zero quarterly rows")


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: test_quarterly.py <export-dir>", file=sys.stderr)
        return 2
    export_dir = Path(sys.argv[1])
    repo_root = Path(__file__).resolve().parent.parent

    companies_path = export_dir / "companies.parquet"
    if not companies_path.exists():
        print(f"FAIL: missing {companies_path} — did ingest run with --export?", file=sys.stderr)
        return 2

    quarterly_path = export_dir / "quarterly.parquet"
    if not quarterly_path.exists():
        fail(f"{quarterly_path} exists", "not implemented yet (TASKS.md Q1-Q4)")
        print(f"quarterly tests: {pass_count} passed, {fail_count} failed", file=sys.stderr)
        return 1

    con = duckdb.connect()
    con.execute(f"CREATE VIEW companies AS SELECT * FROM read_parquet('{companies_path.as_posix()}')")
    con.execute(f"CREATE VIEW quarterly AS SELECT * FROM read_parquet('{quarterly_path.as_posix()}')")

    expected = load_expected(repo_root / "tests" / "quarterly_expected.csv")
    check_expected_values(con, expected)
    check_quarter_length(con)
    check_no_duplicates(con)
    check_ttm(con)
    check_yoy(con)
    check_q4_eps_null(con)
    check_max_20_quarters(con)
    check_tsm_has_no_quarters(con)

    print(f"quarterly tests: {pass_count} passed, {fail_count} failed")
    return 0 if fail_count == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
