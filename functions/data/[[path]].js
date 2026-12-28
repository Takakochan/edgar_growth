// Serves the search screen's /data/<filename> fetches (site/app.js) from R2 (binding: DATA;
// scripts/upload_r2.sh writes each file under latest/<filename> there — see TASKS.md). Only a
// bare *.parquet filename or exactly "meta.json" is ever looked up: anything else, including a
// path with more than one segment or any ".." in it, 404s before R2 is even asked, so a
// malformed or malicious path can only ever fail to find something, never read something else
// out of the bucket.
//
// TASKS.md T0 (scripts/test_r2_serving.py) is this file's test: GET (plain and 206 for a
// bytes=a-b / bytes=a- / bytes=-n Range), HEAD, 404s, ETag, and a short Cache-Control.

const ALLOWED_NAME = /^[A-Za-z0-9_.-]+$/;

function isAllowedFilename(name) {
  return Boolean(name) && !name.includes("..") && ALLOWED_NAME.test(name) && (name === "meta.json" || name.endsWith(".parquet"));
}

// Parses a `Range` header against a known object size. Returns null — meaning "serve the whole
// thing as a plain 200" — for anything absent, malformed, or out of bounds, rather than a 416;
// TASKS.md doesn't ask for 416 and the callers that matter here (DuckDB's httpfs, this project's
// own tests) only ever send a well-formed, in-bounds range.
function parseRange(header, size) {
  if (!header) return null;
  const m = /^bytes=(\d*)-(\d*)$/.exec(header.trim());
  if (!m) return null;
  const [, startStr, endStr] = m;
  if (startStr === "" && endStr === "") return null;

  if (startStr === "") {
    // bytes=-N: the last N bytes.
    const suffix = Number(endStr);
    if (!Number.isInteger(suffix) || suffix <= 0) return null;
    const length = Math.min(suffix, size);
    return { offset: size - length, length };
  }

  const start = Number(startStr);
  if (!Number.isInteger(start) || start < 0 || start >= size) return null;
  if (endStr === "") {
    // bytes=N-: from N through the end.
    return { offset: start, length: size - start };
  }
  const end = Number(endStr);
  if (!Number.isInteger(end) || end < start) return null;
  const last = Math.min(end, size - 1);
  return { offset: start, length: last - start + 1 };
}

export async function onRequest(context) {
  const { request, env, params } = context;

  const segments = Array.isArray(params.path) ? params.path : params.path ? [params.path] : [];
  if (segments.length !== 1 || !isAllowedFilename(segments[0])) {
    return new Response("Not Found", { status: 404 });
  }
  const filename = segments[0];

  if (request.method !== "GET" && request.method !== "HEAD") {
    return new Response("Method Not Allowed", { status: 405, headers: { Allow: "GET, HEAD" } });
  }

  const key = `latest/${filename}`;
  const head = await env.DATA.head(key);
  if (!head) {
    return new Response("Not Found", { status: 404 });
  }
  const size = head.size;

  const baseHeaders = {
    "Accept-Ranges": "bytes",
    "Cache-Control": "public, max-age=300",
    ETag: head.httpEtag,
  };

  if (request.method === "HEAD") {
    return new Response(null, {
      status: 200,
      headers: { ...baseHeaders, "Content-Length": String(size) },
    });
  }

  const range = parseRange(request.headers.get("Range"), size);
  const obj = await env.DATA.get(key, range ? { range } : undefined);
  if (!obj) {
    return new Response("Not Found", { status: 404 });
  }

  if (range) {
    return new Response(obj.body, {
      status: 206,
      headers: {
        ...baseHeaders,
        "Content-Length": String(range.length),
        "Content-Range": `bytes ${range.offset}-${range.offset + range.length - 1}/${size}`,
      },
    });
  }

  return new Response(obj.body, {
    status: 200,
    headers: { ...baseHeaders, "Content-Length": String(size) },
  });
}
