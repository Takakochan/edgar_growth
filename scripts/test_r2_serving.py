#!/usr/bin/env python3
"""TASKS.md T0: tests for serving loop.sh's export through a Cloudflare Pages Function reading
from R2, written before functions/data/[[path]].js (T1) or wrangler.toml's R2 binding (T2) exist
— they are meant to fail until both are done. Never touches real Cloudflare: `wrangler pages dev`
and `wrangler r2 object put` both run with --local against a throwaway --persist-to directory,
and the wrangler version itself is pinned (WRANGLER_PKG) so a new release can't silently change
what this test does.

Seeds the local (non-Cloudflare) R2 emulation's latest/ prefix from <export-dir> (loop.sh's own
data/loop_export) plus a disallowed extension (notes.txt) and, if <export-dir> has no meta.json
of its own, a synthesized one — so the extension allowlist and meta.json are both really
exercised, not just "the object happens to be missing". Starts
`wrangler pages dev site --r2=DATA=edgar-growth-data` from the repo root (so it picks up
functions/ and wrangler.toml there, once T1/T2 add them), then checks
http://localhost:<port>/data/<file> — GET, mid-file/suffix/open-ended Range, HEAD, 404s,
ETag, Cache-Control — against the local files directly, and runs site/queries.js's SQL through
DuckDB's httpfs extension against that same URL.

    python3 scripts/test_r2_serving.py data/loop_export
"""

import http.client
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from datetime import date
from pathlib import Path

import duckdb

# TASKS.md "決まっていること（人が決めた）": the real bucket and binding names.
BUCKET = "edgar-growth-data"
BINDING = "DATA"
# Pinned to what this test was last verified against, so a new wrangler release can't silently
# change (or break) what it does here — see `npx --yes wrangler --version` to update deliberately.
WRANGLER_PKG = "wrangler@4.177.0"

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


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def raw_request(port: int, method: str, path: str, headers: dict | None = None, timeout: float = 5):
    """Sends `path` on the wire exactly as given. Unlike curl or urllib, http.client does not
    normalize a path like `/data/../x` before sending it — which matters for the path-traversal
    check below; normalizing it client-side would test curl, not the server.

    Leaves Host to putrequest's own default (skip_host left False): adding a second, explicit
    Host header here on top of that duplicates it on the wire, which wrangler's local dev server
    answers with a flat 500 — found by comparing a failing request here against a passing curl
    request for the same URL with --compatibility-flags unchanged, header by header.
    """
    conn = http.client.HTTPConnection("localhost", port, timeout=timeout)
    try:
        conn.putrequest(method, path)
        for k, v in (headers or {}).items():
            conn.putheader(k, v)
        conn.endheaders()
        resp = conn.getresponse()
        body = resp.read()
        return resp.status, dict(resp.getheaders()), body
    finally:
        conn.close()


def wait_for_server(port: int, deadline: float) -> bool:
    while time.monotonic() < deadline:
        try:
            raw_request(port, "GET", "/", timeout=2)
            return True
        except (ConnectionRefusedError, OSError, http.client.HTTPException):
            time.sleep(0.5)
    return False


def load_queries(path: Path) -> dict[str, str]:
    text = path.read_text(encoding="utf-8")
    pattern = re.compile(r"(\w+):\s*`([\s\S]*?)`")
    return {m.group(1): m.group(2) for m in pattern.finditer(text)}


def put_object(repo_root: Path, persist_dir: Path, key: str, file_path: Path) -> bool:
    r = subprocess.run(
        [
            "npx",
            "--yes",
            WRANGLER_PKG,
            "r2",
            "object",
            "put",
            f"{BUCKET}/{key}",
            "--local",
            f"--persist-to={persist_dir}",
            f"--file={file_path}",
        ],
        cwd=repo_root,
        capture_output=True,
        text=True,
    )
    if r.returncode != 0:
        print(f"failed to seed local R2 with {key}:\n{r.stdout}\n{r.stderr}", file=sys.stderr)
        return False
    return True


def seed_local_r2(repo_root: Path, persist_dir: Path, files: list[Path]) -> bool:
    return all(put_object(repo_root, persist_dir, f"latest/{f.name}", f) for f in files)


def check_basic_serving(port: int, target: Path) -> None:
    data = target.read_bytes()

    status, _, body = raw_request(port, "GET", f"/data/{target.name}")
    if status == 200 and body == data:
        ok(f"GET /data/{target.name} returns 200 with the file's exact bytes")
    else:
        fail(
            f"GET /data/{target.name} returns 200 with the file's exact bytes",
            f"status={status} body_len={len(body)} expected_len={len(data)}",
        )

    status, headers, body = raw_request(port, "GET", f"/data/{target.name}", {"Range": "bytes=100-199"})
    want = data[100:200]
    expected_cr = f"bytes 100-199/{len(data)}"
    content_range = headers.get("Content-Range", "")
    if status == 206 and body == want and content_range == expected_cr:
        ok("Range: bytes=100-199 returns 206 with the right Content-Range and bytes")
    else:
        fail(
            "Range: bytes=100-199 returns 206 with the right Content-Range and bytes",
            f"status={status} content-range={content_range!r} (want {expected_cr!r}) "
            f"body_len={len(body)} expected_len={len(want)}",
        )

    status, headers, body = raw_request(port, "GET", f"/data/{target.name}", {"Range": "bytes=-100"})
    want = data[-100:]
    expected_cr = f"bytes {len(data) - 100}-{len(data) - 1}/{len(data)}"
    content_range = headers.get("Content-Range", "")
    if status == 206 and body == want and content_range == expected_cr:
        ok("Range: bytes=-100 (suffix) returns 206 with the right Content-Range and bytes")
    else:
        fail(
            "Range: bytes=-100 (suffix) returns 206 with the right Content-Range and bytes",
            f"status={status} content-range={content_range!r} (want {expected_cr!r}) "
            f"body_len={len(body)} expected_len={len(want)}",
        )

    status, headers, body = raw_request(port, "GET", f"/data/{target.name}", {"Range": "bytes=100-"})
    want = data[100:]
    expected_cr = f"bytes 100-{len(data) - 1}/{len(data)}"
    content_range = headers.get("Content-Range", "")
    if status == 206 and body == want and content_range == expected_cr:
        ok("Range: bytes=100- (open-ended) returns 206 with the right Content-Range and bytes")
    else:
        fail(
            "Range: bytes=100- (open-ended) returns 206 with the right Content-Range and bytes",
            f"status={status} content-range={content_range!r} (want {expected_cr!r}) "
            f"body_len={len(body)} expected_len={len(want)}",
        )

    status, headers, body = raw_request(port, "HEAD", f"/data/{target.name}")
    content_length = headers.get("Content-Length")
    accept_ranges = headers.get("Accept-Ranges", "")
    if status == 200 and content_length == str(len(data)) and accept_ranges == "bytes" and body == b"":
        ok("HEAD returns Content-Length and Accept-Ranges: bytes")
    else:
        fail(
            "HEAD returns Content-Length and Accept-Ranges: bytes",
            f"status={status} content-length={content_length!r} accept-ranges={accept_ranges!r} body_len={len(body)}",
        )

    status, _, _ = raw_request(port, "GET", "/data/does-not-exist.parquet")
    if status == 404:
        ok("GET /data/does-not-exist.parquet returns 404")
    else:
        fail("GET /data/does-not-exist.parquet returns 404", f"status={status}")

    # /data/notes.txt is seeded into R2's latest/ (see main()) specifically so this checks the
    # extension allowlist itself (TASKS.md T1: "許可するのは *.parquet と meta.json だけ"), not
    # just "the object happens not to exist" — a wrong or missing allowlist would 200 this.
    for path in ("/data/../x", "/data/notes.txt"):
        status, _, _ = raw_request(port, "GET", path)
        if status == 404:
            ok(f"GET {path} returns 404")
        else:
            fail(f"GET {path} returns 404", f"status={status}")

    status, headers, _ = raw_request(port, "GET", f"/data/{target.name}")
    if headers.get("ETag"):
        ok("GET sets an ETag header")
    else:
        fail("GET sets an ETag header", f"headers={headers}")

    cache_control = headers.get("Cache-Control", "")
    if status == 200 and "max-age=300" in cache_control:
        ok("GET sets Cache-Control: max-age=300 (TASKS.md T1: 5 minutes)")
    else:
        fail(
            "GET sets Cache-Control: max-age=300 (TASKS.md T1: 5 minutes)",
            f"status={status} cache-control={cache_control!r}",
        )


def check_meta_json(port: int, meta_path: Path) -> None:
    data = meta_path.read_bytes()
    status, _, body = raw_request(port, "GET", "/data/meta.json")
    if status == 200 and body == data:
        ok("GET /data/meta.json returns 200 with the right bytes")
    else:
        fail(
            "GET /data/meta.json returns 200 with the right bytes",
            f"status={status} body_len={len(body)} expected_len={len(data)}",
        )


def check_queries_over_http(port: int, by_name: dict[str, Path], repo_root: Path) -> None:
    queries = load_queries(repo_root / "site" / "queries.js")
    base_url = f"http://localhost:{port}/data"

    local_con = duckdb.connect()
    http_con = duckdb.connect()
    http_con.execute("INSTALL httpfs")
    http_con.execute("LOAD httpfs")

    table_files = {
        "companies": "companies.parquet",
        "tickers": "tickers.parquet",
        "growth": "growth.parquet",
        "summary": "summary.parquet",
        "peers": "peers.parquet",
        "quarterly": "quarterly.parquet",
    }
    for table, filename in table_files.items():
        f = by_name.get(filename)
        if f is None:
            continue
        local_con.execute(f"CREATE VIEW {table} AS SELECT * FROM read_parquet('{f}')")
        try:
            http_con.execute(f"CREATE VIEW {table} AS SELECT * FROM read_parquet('{base_url}/{filename}')")
        except Exception as e:  # noqa: BLE001 - reporting, not re-raising, by design here
            fail(f"CREATE VIEW {table} over HTTP ({filename})", str(e))
            return

    # Fixture values that resolve to rows against loop.sh's 5-company export — same ones
    # scripts/test_site_queries.py already exercises locally. {tickers} is pre-quoted by the
    # caller in the real app, same as app.js does.
    params = {"q": "Apple", "cik": "320193", "ciks": "320193", "metric": "revenue", "tickers": "'AAPL'"}
    for name, sql in queries.items():
        filled = sql
        for key, value in params.items():
            filled = filled.replace(f"{{{key}}}", value)
        if "{" in filled:
            continue  # a placeholder this script doesn't fill in; nothing to compare
        try:
            local_rows = local_con.execute(filled).fetchall()
        except Exception as e:  # noqa: BLE001
            fail(f"query '{name}' runs locally", str(e))
            continue
        try:
            http_rows = http_con.execute(filled).fetchall()
        except Exception as e:  # noqa: BLE001
            fail(f"query '{name}' over HTTP matches reading the files directly", str(e))
            continue
        if http_rows == local_rows:
            ok(f"query '{name}' over HTTP matches reading the files directly")
        else:
            fail(
                f"query '{name}' over HTTP matches reading the files directly",
                f"local={local_rows!r} http={http_rows!r}",
            )


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: test_r2_serving.py <export-dir>", file=sys.stderr)
        return 2
    export_dir = Path(sys.argv[1]).resolve()
    repo_root = Path(__file__).resolve().parent.parent
    files = sorted(p for p in export_dir.iterdir() if p.is_file())
    if not files:
        print(f"no files found in {export_dir}", file=sys.stderr)
        return 2
    by_name = {f.name: f for f in files}
    target = by_name.get("growth.parquet") or files[0]

    persist_dir = Path(tempfile.mkdtemp(prefix="r2-serving-test-"))
    dev_log = persist_dir / "wrangler-pages-dev.log"
    port = free_port()
    proc = None
    try:
        if not seed_local_r2(repo_root, persist_dir, files):
            return 2

        # An extension the future Function must refuse regardless of whether the object actually
        # exists in R2 — seeding only "a file that's missing" would leave the allowlist itself
        # (TASKS.md T1: only *.parquet and meta.json) completely untested.
        notes_path = persist_dir / "notes.txt"
        notes_path.write_bytes(b"should never be served: not *.parquet or meta.json\n")
        if not put_object(repo_root, persist_dir, "latest/notes.txt", notes_path):
            return 2

        # meta.json is already part of a real export (src/db.rs's write_meta) — but don't depend
        # on that holding for whatever <export-dir> this is run against; synthesize a tiny one if
        # it's missing, so the check below always runs.
        meta_path = by_name.get("meta.json")
        if meta_path is None:
            meta_path = persist_dir / "meta.json"
            meta_path.write_text('{"generated_at": "2026-01-01T00:00:00Z", "company_count": 0}\n')
            if not put_object(repo_root, persist_dir, "latest/meta.json", meta_path):
                return 2

        # Serve a scratch copy of site/ (functions/ and wrangler.toml too, once T1/T2 add them),
        # never the real repo_root/site directly: a developer's own site/data/*.parquet (gitignored,
        # copied there for manual browser testing — see README) would otherwise let /data/<file>
        # succeed by plain static-file serving, making this test pass without T1/T2 existing at all.
        scratch_root = persist_dir / "project"
        scratch_root.mkdir()
        shutil.copytree(repo_root / "site", scratch_root / "site", ignore=shutil.ignore_patterns("data"))
        for extra in ("functions", "wrangler.toml"):
            src = repo_root / extra
            if not src.exists():
                continue
            dst = scratch_root / extra
            if src.is_dir():
                shutil.copytree(src, dst)
            else:
                shutil.copy2(src, dst)

        with open(dev_log, "wb") as log_f:
            proc = subprocess.Popen(
                [
                    "npx",
                    "--yes",
                    WRANGLER_PKG,
                    "pages",
                    "dev",
                    "site",
                    f"--r2={BINDING}={BUCKET}",
                    f"--persist-to={persist_dir}",
                    f"--port={port}",
                    "--local-protocol=http",
                    f"--compatibility-date={date.today().isoformat()}",
                ],
                cwd=scratch_root,
                stdout=log_f,
                stderr=subprocess.STDOUT,
                start_new_session=True,  # own process group, so we can kill npx's child too (below)
            )
            if not wait_for_server(port, time.monotonic() + 30):
                print(f"wrangler pages dev never came up; log:\n{dev_log.read_text(errors='replace')}", file=sys.stderr)
                return 2

            check_basic_serving(port, target)
            check_meta_json(port, meta_path)
            check_queries_over_http(port, by_name, repo_root)
    finally:
        if proc is not None:
            # `npx wrangler ...` is a wrapper around the real wrangler/workerd process(es); killing
            # just this Popen handle leaves those running. Signal the whole process group instead.
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        shutil.rmtree(persist_dir, ignore_errors=True)

    print(f"r2 serving tests: {pass_count} passed, {fail_count} failed")
    return 0 if fail_count == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
