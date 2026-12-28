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
filer, cik 1046179) has zero quarterly rows at all. Also checks that AAPL/MSFT/WMT have at
least 8 quarters of revenue and JPM at least 8 quarters of net_income (JPM is counted on
net_income, not revenue, because banks typically have no plain revenue tag at all) — a guard
against an implementation that only ever produces the handful of rows quarterly_expected.csv
happens to test.

    python3 -I scripts/test_quarterly.py <export-dir>

`--self-test` instead builds a small synthetic quarterly table of its own (not real company
data) and checks that each of the structural checks above — quarter length, duplicates, TTM,
YoY, Q4 EPS, the 20-quarter cap, and TSM having zero rows — fails when, and only when, the one
invariant it's responsible for is actually broken:

    python3 -I scripts/test_quarterly.py --self-test
"""

import csv
import sys
from datetime import date, timedelta
from pathlib import Path

import duckdb

# Without this, stdout (ok()) is block-buffered under a pipe while stderr (fail()) isn't, so a
# piped/redirected run (loop.sh included) prints every FAIL first as one block, then every ok —
# correct either way, but confusing to read in the order things actually happened.
sys.stdout.reconfigure(line_buffering=True)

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
    """yoy must be set exactly when both this quarter's own value and a matching quarter
    350-380 days earlier's value are strictly positive -- the same rule the annual `growth`
    view uses (TASKS.md Q8/Q10: a zero, negative, or sign-flipped comparison isn't a meaningful
    percentage, so it's left NULL rather than computed, not merely "present isn't exactly
    zero" as this check used to read before Q10)."""
    rows = con.execute(
        """
        SELECT a.cik, a.metric, a.period_end, a.yoy, a.value,
               (SELECT b.value FROM quarterly b
                WHERE b.cik = a.cik AND b.metric = a.metric
                  AND date_diff('day', b.period_end, a.period_end) BETWEEN 350 AND 380
                LIMIT 1) AS prior_value
        FROM quarterly a
        """
    ).fetchall()

    def valid_comparison(value, prior_value) -> bool:
        return value is not None and value > 0 and prior_value is not None and prior_value > 0

    present_without_valid_prior = [r for r in rows if r[3] is not None and not valid_comparison(r[4], r[5])]
    missing_despite_valid_prior = [r for r in rows if r[3] is None and valid_comparison(r[4], r[5])]
    if present_without_valid_prior:
        fail(
            "yoy is only set when this quarter and a quarter 350-380 days earlier are both strictly positive",
            f"{len(present_without_valid_prior)} row(s), e.g. {present_without_valid_prior[:3]}",
        )
    else:
        ok("yoy is only set when this quarter and a quarter 350-380 days earlier are both strictly positive")
    if missing_despite_valid_prior:
        fail(
            "yoy is filled in whenever this quarter and a matching prior-year quarter are both strictly positive",
            f"{len(missing_despite_valid_prior)} row(s) left NULL despite both being positive, e.g. {missing_despite_valid_prior[:3]}",
        )
    else:
        ok("yoy is filled in whenever this quarter and a matching prior-year quarter are both strictly positive")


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


# Structural checks only — not check_expected_values (specific real-world values) or
# check_minimum_coverage (specific real tickers): both are about real companyfacts data, not
# generic invariants, so --self-test's synthetic fixture (fake ciks, not real tickers) never
# exercises them.
STRUCTURAL_CHECKS = [
    check_quarter_length,
    check_no_duplicates,
    check_ttm,
    check_yoy,
    check_q4_eps_null,
    check_max_20_quarters,
    check_tsm_has_no_quarters,
]


def check_minimum_coverage(con: duckdb.DuckDBPyConnection) -> None:
    """Guards against an implementation that only ever produces the handful of rows
    tests/quarterly_expected.csv happens to assert on, leaving everything else empty."""
    for ticker, metric in [("AAPL", "revenue"), ("MSFT", "revenue"), ("WMT", "revenue"), ("JPM", "net_income")]:
        label = f"{ticker} has at least 8 quarters of {metric}"
        cik_row = con.execute("SELECT cik FROM companies WHERE ticker = ?", [ticker]).fetchone()
        if cik_row is None:
            fail(label, f"{ticker} not found in companies.parquet at all")
            continue
        count = con.execute(
            "SELECT count(*) FROM quarterly WHERE cik = ? AND metric = ?", [cik_row[0], metric]
        ).fetchone()[0]
        if count >= 8:
            ok(f"{label} (found {count})")
        else:
            fail(label, f"found only {count}")


# ---- --self-test: builds its own small, internally-consistent quarterly table and proves the
# structural checks above actually catch what they claim to, by breaking exactly one invariant
# at a time and confirming exactly the responsible check (and no other) newly fails. ----

QUARTERLY_COLUMNS = ["cik", "metric", "period_start", "period_end", "fiscal_quarter", "value", "unit", "yoy", "ttm"]


def _clone(rows: list[dict]) -> list[dict]:
    return [dict(r) for r in rows]


def _find_first(rows: list[dict], pred) -> dict:
    for r in rows:
        if pred(r):
            return r
    raise ValueError("self-test: no row matched the mutation's predicate")


def _build_good_quarters(cik: int, metric: str, n: int, base: date, start_value: float, step: float, is_eps: bool) -> list[dict]:
    """n consecutive, evenly-spaced (91-day) quarters for one (cik, metric), with every
    structural invariant satisfied by construction: fiscal_quarter cycles 1-4, TTM is exactly
    the trailing 4-quarter sum wherever computable (else NULL), YoY is set vs. the same fiscal
    quarter 4 steps back (~364 days, within the 350-380 day window) wherever that quarter
    exists, and (for an eps series) Q4's value — and so its YoY — is always NULL, and TTM is
    always NULL regardless of fiscal_quarter.
    """
    values = []
    for i in range(n):
        fq = (i % 4) + 1
        values.append(None if (is_eps and fq == 4) else round(start_value + step * i, 4))
    rows = []
    for i in range(n):
        end = base + timedelta(days=91 * (i + 1))
        start = end - timedelta(days=91)
        value = values[i]
        ttm = None
        if not is_eps and i >= 3 and all(values[i - k] is not None for k in range(4)):
            ttm = sum(values[i - k] for k in range(4))
        yoy = None
        if i >= 4 and value is not None and values[i - 4] is not None:
            yoy = (value - values[i - 4]) / abs(values[i - 4])
        rows.append({
            "cik": cik, "metric": metric, "period_start": start, "period_end": end,
            "fiscal_quarter": (i % 4) + 1, "value": value, "unit": "USD", "yoy": yoy, "ttm": ttm,
        })
    return rows


def _fmt_sql(col: str, v) -> str:
    if v is None:
        return "NULL"
    if col in ("period_start", "period_end"):
        return f"DATE '{v.isoformat()}'"
    if col in ("metric", "unit"):
        return "'" + str(v).replace("'", "''") + "'"
    if col in ("cik", "fiscal_quarter"):
        return str(int(v))
    # Without the cast, DuckDB infers a VALUES literal like 1000.0 as DECIMAL, not DOUBLE —
    # unlike the real quarterly.parquet (an f64 column) — and DECIMAL/Decimal arithmetic in
    # check_ttm's Python-side comparison against a plain float raises a TypeError.
    return f"CAST({float(v)!r} AS DOUBLE)"


def _load_quarterly(con: duckdb.DuckDBPyConnection, rows: list[dict]) -> None:
    con.execute("DROP VIEW IF EXISTS quarterly")
    values_sql = ", ".join("(" + ", ".join(_fmt_sql(c, r[c]) for c in QUARTERLY_COLUMNS) + ")" for r in rows)
    con.execute(f"CREATE VIEW quarterly AS SELECT * FROM (VALUES {values_sql}) AS t({', '.join(QUARTERLY_COLUMNS)})")


def _run_structural(con: duckdb.DuckDBPyConnection) -> dict[str, bool]:
    """Runs every structural check once and reports, per check, whether it reported any new
    FAIL on this run (so callers can tell exactly which check(s) a mutation tripped)."""
    global fail_count
    results = {}
    for check in STRUCTURAL_CHECKS:
        before = fail_count
        check(con)
        results[check.__name__] = fail_count > before
    return results


def _mutator_120_day_quarter(good: list[dict]) -> list[dict]:
    rows = _clone(good)
    rows[0]["period_start"] = rows[0]["period_end"] - timedelta(days=120)
    return rows


def _mutator_duplicate_row(good: list[dict]) -> list[dict]:
    rows = _clone(good)
    rows.append(dict(rows[0]))
    return rows


def _mutator_ttm_wrong_sum(good: list[dict]) -> list[dict]:
    rows = _clone(good)
    r = _find_first(rows, lambda r: r["metric"] != "eps" and r["ttm"] is not None)
    r["ttm"] = r["ttm"] + 999.0
    return rows


def _mutator_ttm_missing_when_computable(good: list[dict]) -> list[dict]:
    rows = _clone(good)
    r = _find_first(rows, lambda r: r["metric"] != "eps" and r["ttm"] is not None)
    r["ttm"] = None
    return rows


def _mutator_gap_quarter_but_ttm_set(good: list[dict]) -> list[dict]:
    # Removes the revenue quarter at index 4 (of 8): late enough that no other row's YoY match
    # depends on this exact date (index+4 = 8 is out of range), but with 3 later rows (5, 6, 7)
    # left to witness — via their own already-stored, now-stale TTM — that their trailing 4
    # quarters, found by row *position* (the TTM check's window is ORDER BY period_end, not a
    # date lookup), no longer land on 4 truly consecutive quarters.
    rows = _clone(good)
    revenue = sorted((r for r in rows if r["metric"] == "revenue"), key=lambda r: r["period_end"])
    victim = revenue[4]
    return [r for r in rows if r is not victim]


def _mutator_q4_eps_value(good: list[dict]) -> list[dict]:
    rows = _clone(good)
    # The *last* Q4 eps row, specifically: an earlier one could be some later row's YoY
    # "same quarter a year ago" match, and giving it a value would spuriously feed that later
    # row's YoY check too. The last one is never anyone's prior-year match (there's no row 4
    # quarters after it), so this only ever touches check_q4_eps_null.
    eps_q4 = [r for r in rows if r["metric"] == "eps" and r["fiscal_quarter"] == 4]
    eps_q4[-1]["value"] = 1.23
    return rows


def _mutator_tsm_row_exists(good: list[dict]) -> list[dict]:
    rows = _clone(good)
    rows.append({
        "cik": TSM_CIK, "metric": "revenue", "period_start": date(2025, 1, 1),
        "period_end": date(2025, 4, 1), "fiscal_quarter": 1, "value": 100.0,
        "unit": "USD", "yoy": None, "ttm": None,
    })
    return rows


def _mutator_21_quarters(good: list[dict]) -> list[dict]:
    rows = [r for r in good if not (r["cik"] == 9001 and r["metric"] == "revenue")]
    return rows + _build_good_quarters(9001, "revenue", 21, date(2023, 1, 1), 1000.0, 50.0, is_eps=False)


def _mutator_yoy_set_despite_zero_prior(good: list[dict]) -> list[dict]:
    """TASKS.md Q8/Q10: yoy must follow the same rule as the annual `growth` view -- NULL
    unless both this quarter and the matching prior-year quarter are strictly positive, not
    merely "the prior isn't exactly zero". Adds a self-contained pair of rows on their own cik
    (so nothing else's precomputed ttm/yoy depends on either value) where the prior quarter is
    exactly zero but yoy is set anyway."""
    rows = _clone(good)
    cik = 9101
    prior_end = date(2022, 1, 1)
    current_end = prior_end + timedelta(days=365)
    rows.append({
        "cik": cik, "metric": "revenue", "period_start": prior_end - timedelta(days=91),
        "period_end": prior_end, "fiscal_quarter": 1, "value": 0.0, "unit": "USD", "yoy": None, "ttm": None,
    })
    rows.append({
        "cik": cik, "metric": "revenue", "period_start": current_end - timedelta(days=91),
        "period_end": current_end, "fiscal_quarter": 1, "value": 50.0, "unit": "USD", "yoy": 999.0, "ttm": None,
    })
    return rows


def _mutator_quarter_boundary_shifted_a_few_days(good: list[dict]) -> list[dict]:
    """A real SEC filing sometimes reports one quarter's boundary a couple of days off from the
    quarter immediately before or after it -- a 52/53-week fiscal calendar (TASKS.md Q9/Q9b,
    e.g. cik 914025's real data). Shifting one quarter's whole period_start/period_end by the
    same couple of days (so its own length is unchanged) must not trip any structural check:
    none of them actually require period_start(i) == period_end(i-1) in the first place -- they
    only ever look at period_end-to-period_end spans (230-310 for TTM, 350-380 for YoY) -- and a
    2-day shift is small enough that every such span stays well inside those windows. A clean
    pass here demonstrates this suite's date handling is already as tolerant as the real
    implementation (dedupe_annual / nearby_end), not something that needs a code change."""
    rows = _clone(good)
    r = _find_first(rows, lambda r: r["metric"] == "revenue" and r["fiscal_quarter"] == 2)
    r["period_start"] += timedelta(days=2)
    r["period_end"] += timedelta(days=2)
    return rows


SELF_TEST_SCENARIOS = {
    "120_day_quarter": (_mutator_120_day_quarter, {"check_quarter_length"}),
    "duplicate_row": (_mutator_duplicate_row, {"check_no_duplicates"}),
    "ttm_wrong_sum": (_mutator_ttm_wrong_sum, {"check_ttm"}),
    "ttm_missing_when_computable": (_mutator_ttm_missing_when_computable, {"check_ttm"}),
    "gap_quarter_but_ttm_set": (_mutator_gap_quarter_but_ttm_set, {"check_ttm"}),
    "q4_eps_has_value": (_mutator_q4_eps_value, {"check_q4_eps_null"}),
    "tsm_row_exists": (_mutator_tsm_row_exists, {"check_tsm_has_no_quarters"}),
    "21_quarters": (_mutator_21_quarters, {"check_max_20_quarters"}),
    "yoy_set_despite_zero_prior": (_mutator_yoy_set_despite_zero_prior, {"check_yoy"}),
    "quarter_boundary_shifted_a_few_days": (_mutator_quarter_boundary_shifted_a_few_days, set()),
}


def self_test() -> int:
    con = duckdb.connect()
    good_rows = (
        _build_good_quarters(9001, "revenue", 8, date(2023, 1, 1), 1000.0, 50.0, is_eps=False)
        + _build_good_quarters(9001, "eps", 8, date(2023, 1, 1), 1.0, 0.1, is_eps=True)
    )

    print("== self-test: good baseline")
    _load_quarterly(con, good_rows)
    baseline = _run_structural(con)
    bad_baseline = sorted(name for name, failed in baseline.items() if failed)
    if bad_baseline:
        print(f"SELF-TEST FAIL: the 'good' baseline itself fails: {bad_baseline}", file=sys.stderr)
        return 1
    print("self-test ok   - good baseline: all structural checks pass with nothing broken")

    overall_ok = True
    for name, (mutate, expected) in SELF_TEST_SCENARIOS.items():
        print(f"== self-test: {name}")
        _load_quarterly(con, mutate(good_rows))
        result = _run_structural(con)
        failed = {n for n, f in result.items() if f}
        if failed == expected:
            print(f"self-test ok   - {name}: exactly {sorted(expected)} failed, as expected")
        else:
            overall_ok = False
            print(
                f"self-test FAIL - {name}: expected only {sorted(expected)} to fail, got {sorted(failed)}",
                file=sys.stderr,
            )

    print(f"self-test: {'all scenarios passed' if overall_ok else 'some scenarios FAILED'}")
    return 0 if overall_ok else 1


def main() -> int:
    if len(sys.argv) == 2 and sys.argv[1] == "--self-test":
        return self_test()
    if len(sys.argv) != 2:
        print("usage: test_quarterly.py <export-dir> | test_quarterly.py --self-test", file=sys.stderr)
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
    check_minimum_coverage(con)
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
