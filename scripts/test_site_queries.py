#!/usr/bin/env python3
"""site/queries.js の SQL (the search screen's queries) を、loop.sh が作った5社分の
Parquet エクスポート（companies/tickers/growth/summary/peers.parquet）に対して実際に実行する。
SQL は site/queries.js から読む——ここに書き写さない（コードが変わったらテストも自動で追従する）。

  python3 -I scripts/test_site_queries.py <export-dir>
"""

import re
import sys
from pathlib import Path

import duckdb

QUERY_PATTERN = re.compile(r"(\w+):\s*`([\s\S]*?)`")

# loop.sh's fixture companies (tests/fixtures/, tests/fixtures/submissions/). JPM also has a
# synthetic second ticker, JPM-PD, added to tests/fixtures/company_tickers.json specifically so
# this test can confirm search finds a company by any of its tickers, not just its primary one.
AAPL_CIK = 320193
MSFT_CIK = 789019
JPM_CIK = 19617
TSM_CIK = 1046179  # a 20-F filer — src/quarterly.rs gives it zero quarterly rows


def load_queries(path: Path) -> dict[str, str]:
    text = path.read_text(encoding="utf-8")
    return {m.group(1): m.group(2) for m in QUERY_PATTERN.finditer(text)}


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: test_site_queries.py <export-dir>", file=sys.stderr)
        return 2
    export_dir = Path(sys.argv[1])
    repo_root = Path(__file__).resolve().parent.parent
    queries = load_queries(repo_root / "site" / "queries.js")

    expected_keys = {"search", "company", "peers", "metricsTable", "series", "byTickers", "quarterlyLatest", "quarterlySeries"}
    missing = expected_keys - queries.keys()
    if missing:
        print(f"FAIL: site/queries.js is missing quer{'y' if len(missing) == 1 else 'ies'}: {sorted(missing)}", file=sys.stderr)
        return 1

    con = duckdb.connect()
    for name in ("companies", "tickers", "growth", "summary", "peers", "quarterly"):
        p = export_dir / f"{name}.parquet"
        if not p.exists():
            print(f"FAIL: missing {p} — did ingest run with --export?", file=sys.stderr)
            return 2
        con.execute(f"CREATE VIEW {name} AS SELECT * FROM read_parquet('{p.as_posix()}')")

    # (name, filled SQL, whether a 0-row result counts as a failure)
    checks = [
        ("search", queries["search"].replace("{q}", "AAPL"), True),
        ("company", queries["company"].replace("{cik}", str(AAPL_CIK)), True),
        # peers is legitimately empty here: the 5 fixture companies differ even at the 2-digit
        # SIC level by design (CLAUDE.md) — this only checks the query itself runs cleanly.
        ("peers", queries["peers"].replace("{cik}", str(AAPL_CIK)), False),
        ("metricsTable", queries["metricsTable"].replace("{ciks}", f"{AAPL_CIK},{MSFT_CIK}"), True),
        ("series", queries["series"].replace("{metric}", "revenue").replace("{ciks}", f"{AAPL_CIK},{MSFT_CIK}"), True),
        ("byTickers", queries["byTickers"].replace("{tickers}", "'AAPL','MSFT'"), True),
        ("quarterlyLatest", queries["quarterlyLatest"].replace("{ciks}", f"{AAPL_CIK},{MSFT_CIK}"), True),
        ("quarterlySeries", queries["quarterlySeries"].replace("{metric}", "revenue").replace("{ciks}", f"{AAPL_CIK},{MSFT_CIK}"), True),
    ]

    failed = 0
    for name, sql, rows_required in checks:
        try:
            rows = con.execute(sql).fetchall()
        except Exception as e:  # noqa: BLE001 - report every failure the same way, then keep going
            print(f"FAIL  {name}: {e}", file=sys.stderr)
            failed += 1
            continue
        if rows_required and not rows:
            print(f"FAIL  {name}: expected at least one row, got 0", file=sys.stderr)
            failed += 1
        else:
            print(f"ok    {name}: {len(rows)} rows")

    # A company must be findable by ANY of its tickers, not just its representative one — the
    # bug this regression-tests: searching "JPM" used to find nothing if JPM-PD (preferred stock,
    # same CIK) happened to be the one left after company_tickers.json was collapsed to one row
    # per CIK. Check this directly against the search query's own results, not just row count.
    search_by_secondary = queries["search"].replace("{q}", "JPM-PD")
    rows = con.execute(search_by_secondary).fetchall()
    ciks_found = {r[0] for r in rows}
    if JPM_CIK not in ciks_found:
        print(f"FAIL  search_by_secondary_ticker: searching 'JPM-PD' did not find cik {JPM_CIK}", file=sys.stderr)
        failed += 1
    else:
        primary_tickers_shown = {r[2] for r in rows if r[0] == JPM_CIK}
        if primary_tickers_shown != {"JPM"}:
            print(
                f"FAIL  search_by_secondary_ticker: found cik {JPM_CIK} but its displayed ticker "
                f"was {primary_tickers_shown!r}, not 'JPM'",
                file=sys.stderr,
            )
            failed += 1
        else:
            print(f"ok    search_by_secondary_ticker: 'JPM-PD' finds cik {JPM_CIK}, shown as JPM")

    # byTickers (app.js's ?t=... URL restore) must find companies by their representative ticker
    # and simply omit anything that isn't one — never raise, never match the wrong company.
    by_tickers_mixed = queries["byTickers"].replace("{tickers}", "'AAPL','MSFT','NOPE'")
    rows = con.execute(by_tickers_mixed).fetchall()
    ciks_found = {r[0] for r in rows}
    if ciks_found != {AAPL_CIK, MSFT_CIK}:
        print(
            f"FAIL  by_tickers_skips_unknown: expected exactly {{{AAPL_CIK}, {MSFT_CIK}}}, got {ciks_found}",
            file=sys.stderr,
        )
        failed += 1
    else:
        print("ok    by_tickers_skips_unknown: AAPL/MSFT found, NOPE silently absent")

    # A 20-F filer (TSM) must have zero quarterly rows at all — this is how app.js tells "this
    # company has no quarterly data" apart from "this company just lacks this one metric".
    tsm_rows = con.execute(queries["quarterlyLatest"].replace("{ciks}", str(TSM_CIK))).fetchall()
    if tsm_rows:
        print(f"FAIL  quarterly_excludes_20f_filer: expected 0 rows for TSM (cik {TSM_CIK}), got {len(tsm_rows)}", file=sys.stderr)
        failed += 1
    else:
        print(f"ok    quarterly_excludes_20f_filer: TSM (cik {TSM_CIK}) has 0 quarterly rows")

    if failed:
        print(f"site queries: {failed} failed", file=sys.stderr)
        return 1
    print("site queries: all ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
