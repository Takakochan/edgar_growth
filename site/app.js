// edgar_growth search screen. No build step: this file and uPlot/duckdb-wasm are loaded
// straight from a CDN by index.html. All SQL lives in queries.js (see its header comment for
// why {placeholder} substitution is safe here instead of real bound parameters).
import * as duckdb from "https://cdn.jsdelivr.net/npm/@duckdb/duckdb-wasm@1.32.0/+esm";
import uPlot from "https://cdn.jsdelivr.net/npm/uplot@1.6.32/+esm";
import { QUERIES } from "./queries.js";

const METRICS = ["revenue", "net_income", "operating_income", "operating_cash_flow", "eps_diluted", "total_assets"];
const METRIC_LABELS = {
  revenue: "Revenue",
  net_income: "Net income",
  operating_income: "Operating income",
  operating_cash_flow: "Operating cash flow",
  eps_diluted: "Diluted EPS",
  total_assets: "Total assets",
};
const MAX_COMPANIES = 5;

// ---- DuckDB-WASM setup --------------------------------------------------

async function loadDatabase() {
  const bundles = duckdb.getJsDelivrBundles();
  const bundle = await duckdb.selectBundle(bundles);
  const worker = await duckdb.createWorker(bundle.mainWorker);
  const logger = new duckdb.ConsoleLogger(duckdb.LogLevel.WARNING);
  const db = new duckdb.AsyncDuckDB(logger, worker);
  await db.instantiate(bundle.mainModule, bundle.pthreadWorker);

  const conn = await db.connect();
  for (const name of ["companies", "tickers", "growth", "summary", "peers", "quarterly"]) {
    const url = new URL(`data/${name}.parquet`, document.baseURI).toString();
    const buf = await (await fetch(url)).arrayBuffer();
    await db.registerFileBuffer(`${name}.parquet`, new Uint8Array(buf));
    await conn.query(`CREATE VIEW ${name} AS SELECT * FROM read_parquet('${name}.parquet')`);
  }
  return conn;
}

/// Fills a query template from queries.js. `params.cik`/`ciks` must already be validated
/// integers (see callers); `params.q` is a free-text search string, escaped here as a SQL
/// string literal (doubled single quotes) before substitution — the one placeholder that isn't
/// a pre-validated integer.
function fill(template, params) {
  let sql = template;
  for (const [key, value] of Object.entries(params)) {
    sql = sql.replaceAll(`{${key}}`, String(value));
  }
  return sql;
}

function escapeSqlString(s) {
  return s.replace(/'/g, "''");
}

/// Converts an Arrow query result into plain JS objects, turning DuckDB BIGINT (which
/// arrives as a JS BigInt) into a Number — every cik here is well under Number.MAX_SAFE_INTEGER.
function rowsOf(result) {
  return result.toArray().map((row) => {
    const obj = row.toJSON ? row.toJSON() : { ...row };
    for (const k of Object.keys(obj)) {
      if (typeof obj[k] === "bigint") obj[k] = Number(obj[k]);
    }
    return obj;
  });
}

/// DuckDB DATE columns (period_end, latest_end) arrive through Arrow as an epoch-millisecond
/// number (not a "YYYY-MM-DD" string) once `rowsOf` has unwrapped the row — large enough
/// (> 1e10) that it's unambiguous versus a hypothetical days-since-epoch encoding, which for any
/// real date would be nowhere near that big.
function toDateStr(v) {
  if (v === null || v === undefined) return "";
  if (v instanceof Date) return v.toISOString().slice(0, 10);
  if (typeof v === "number") return new Date(v > 1e10 ? v : v * 86400000).toISOString().slice(0, 10);
  return String(v).slice(0, 10);
}
function toYear(v) {
  const s = toDateStr(v);
  return s ? Number(s.slice(0, 4)) : NaN;
}

function assertPlainInt(n, what) {
  if (!Number.isInteger(n) || n < 0) throw new Error(`${what} must be a non-negative integer, got ${n}`);
  return n;
}

// ---- App state ------------------------------------------------------------

let conn;
/** Selected companies, in display order: [{cik, name, ticker}], up to MAX_COMPANIES. */
let selected = [];
/** cik -> {level, sic_used} for companies added as a peer suggestion (for the small badge). */
let peerInfo = new Map();
let currentMetric = "revenue";
let chartMode = "indexed"; // "indexed" | "yoy"
/** "annual" | "quarterly" | "ttm" — TASKS.md Q5. Persisted in the URL (?p=), unlike the metric
 * and chart-mode choices, which are deliberately not: those stay put across a reload or a
 * shared link the same way they already stay put across a comparison change. */
let periodMode = "annual";
let chart = null;

const el = (id) => document.getElementById(id);

// ---- Search -----------------------------------------------------------

/// Shared by the top search box (picks a new anchor company) and the "+ Add" panel (appends one
/// company to the current comparison) — only what happens on click differs (`onSelect`).
async function runSearch(q, resultsEl, onSelect) {
  resultsEl.innerHTML = "";
  if (!q.trim()) return;
  const sql = fill(QUERIES.search, { q: escapeSqlString(q.trim()) });
  const rows = rowsOf(await conn.query(sql));
  for (const r of rows) {
    const li = document.createElement("li");
    li.className = "search-result";
    li.textContent = `${r.ticker} — ${r.name}`;
    li.addEventListener("click", () => onSelect(r));
    resultsEl.appendChild(li);
  }
}

/// Picking a company from the top search box always replaces the current comparison: that
/// company plus up to 4 same-industry peers. There is no separate "Clear" — re-searching is it.
async function selectCompany(row) {
  const cik = assertPlainInt(row.cik, "cik");
  el("search-results").innerHTML = "";
  el("search-input").value = "";
  await setAnchorCompany(cik, row.name, row.ticker);
}

async function setAnchorCompany(cik, name, ticker) {
  selected = [{ cik, name, ticker }];
  peerInfo = new Map();
  const peerRows = rowsOf(await conn.query(fill(QUERIES.peers, { cik })));
  for (const p of peerRows) {
    if (selected.length >= MAX_COMPANIES) break;
    const peerCik = assertPlainInt(p.cik, "peer cik");
    selected.push({ cik: peerCik, name: p.name, ticker: p.ticker });
    peerInfo.set(peerCik, { level: p.level, sic_used: p.sic_used });
  }
  await showIndustryLabel(cik);
  updateUrl(true);
  await refresh();
}

/// "+ Add": appends one company to the current comparison (no peer auto-fill, no reset), up to
/// MAX_COMPANIES, then closes the add panel.
function addCompany(row) {
  const cik = assertPlainInt(row.cik, "cik");
  closeAddPanel();
  if (selected.some((c) => c.cik === cik) || selected.length >= MAX_COMPANIES) return;
  selected.push({ cik, name: row.name, ticker: row.ticker });
  updateUrl(true);
  refresh();
}

function removeCompany(cik) {
  selected = selected.filter((c) => c.cik !== cik);
  peerInfo.delete(cik);
  updateUrl(true);
  refresh();
}

function openAddPanel() {
  if (selected.length >= MAX_COMPANIES) return;
  el("add-company-panel").hidden = false;
  el("add-search-input").focus();
}

function closeAddPanel() {
  el("add-company-panel").hidden = true;
  el("add-search-input").value = "";
  el("add-search-results").innerHTML = "";
}

async function showIndustryLabel(anchorCik) {
  const rows = rowsOf(await conn.query(fill(QUERIES.company, { cik: anchorCik })));
  const labelEl = el("industry-label");
  if (rows.length === 0 || !rows[0].sic) {
    labelEl.textContent = "";
    return;
  }
  const { sic, sic_description } = rows[0];
  labelEl.textContent = `Same industry: SIC ${sic}${sic_description ? " " + sic_description : ""}`;
}

function showNotice(msg) {
  el("notice").textContent = msg;
}
function clearNotice() {
  el("notice").textContent = "";
}

// ---- URL state (?t=TICKER,TICKER,...) -------------------------------------
//
// The companies being compared live in the URL as their representative tickers (never a cik —
// those are an implementation detail, not something to paste into a link), so a shared link and
// the browser's own back/forward both restore a comparison. The selected metric is deliberately
// NOT part of this: switching comparisons must never reset it.

function currentTickers() {
  return selected.map((c) => c.ticker).filter(Boolean);
}

function updateUrl(push) {
  const url = new URL(location.href);
  const tickers = currentTickers();
  if (tickers.length > 0) url.searchParams.set("t", tickers.join(","));
  else url.searchParams.delete("t");
  if (periodMode === "annual") url.searchParams.delete("p");
  else url.searchParams.set("p", periodMode);
  if (push) history.pushState({}, "", url);
  else history.replaceState({}, "", url);
}

/// Applies `?p=` from the current URL (defaulting to "annual" for anything else, including a
/// missing or unrecognized value) — just the state and button classes, no fetch/render, so the
/// caller controls exactly when `refresh()` runs.
function applyPeriodModeFromUrl() {
  const p = new URL(location.href).searchParams.get("p");
  periodMode = p === "quarterly" || p === "ttm" ? p : "annual";
  el("period-annual").classList.toggle("active", periodMode === "annual");
  el("period-quarterly").classList.toggle("active", periodMode === "quarterly");
  el("period-ttm").classList.toggle("active", periodMode === "ttm");
}

function setPeriodMode(mode) {
  periodMode = mode;
  el("period-annual").classList.toggle("active", mode === "annual");
  el("period-quarterly").classList.toggle("active", mode === "quarterly");
  el("period-ttm").classList.toggle("active", mode === "ttm");
  updateUrl(true);
  refresh();
}

/// Reads `?t=...` from the current URL and makes it the comparison. An unknown ticker (not the
/// representative ticker of any company we hold) is skipped and reported via `showNotice`, never
/// thrown — a shared link that's gone half-stale should still show whatever still resolves.
async function restoreFromUrl() {
  applyPeriodModeFromUrl();
  const raw = new URL(location.href).searchParams.get("t") ?? "";
  const wanted = raw
    .split(",")
    .map((t) => t.trim().toUpperCase())
    .filter(Boolean);

  try {
    if (wanted.length === 0) {
      selected = [];
      peerInfo = new Map();
      el("industry-label").textContent = "";
      clearNotice();
      await refresh();
      return;
    }

    const inList = wanted.map((t) => `'${escapeSqlString(t)}'`).join(",");
    const rows = rowsOf(await conn.query(fill(QUERIES.byTickers, { tickers: inList })));
    const byTicker = new Map(rows.map((r) => [r.ticker.toUpperCase(), r]));

    const found = [];
    const unknown = [];
    const seenCiks = new Set();
    for (const t of wanted) {
      const r = byTicker.get(t);
      if (!r) {
        unknown.push(t);
        continue;
      }
      const cik = assertPlainInt(r.cik, "cik");
      if (seenCiks.has(cik)) continue; // the same company listed twice under different tickers
      seenCiks.add(cik);
      found.push({ cik, name: r.name, ticker: r.ticker });
    }

    selected = found.slice(0, MAX_COMPANIES);
    peerInfo = new Map(); // provenance (which peer badge, at what SIC level) isn't recoverable from a URL
    if (selected.length > 0) await showIndustryLabel(selected[0].cik);
    else el("industry-label").textContent = "";

    if (unknown.length > 0) {
      showNotice(`Unknown ticker${unknown.length > 1 ? "s" : ""}: ${unknown.join(", ")} — skipped.`);
    } else {
      clearNotice();
    }
    await refresh();
  } finally {
    updateUrl(false); // normalize (drop duplicates/unknowns/over-the-cap tickers) without a new history entry
  }
}

// ---- Rendering ----------------------------------------------------------

function renderChips() {
  const chipsEl = el("company-chips");
  chipsEl.innerHTML = "";
  for (const c of selected) {
    const chip = document.createElement("span");
    chip.className = "chip";
    const info = peerInfo.get(c.cik);
    const badge = info && info.level !== "sic4" ? ` <small class="chip-note">(broader industry match)</small>` : "";
    chip.innerHTML = `${c.ticker ? c.ticker + " — " : ""}${c.name}${badge} <button type="button" aria-label="Remove ${c.name}">&times;</button>`;
    chip.querySelector("button").addEventListener("click", () => removeCompany(c.cik));
    chipsEl.appendChild(chip);
  }
  const addBtn = el("add-company-btn");
  addBtn.disabled = selected.length >= MAX_COMPANIES;
  if (addBtn.disabled) closeAddPanel();
}

const fmtValue = new Intl.NumberFormat("en-US", { notation: "compact", maximumFractionDigits: 2 });
const fmtPct = (v) => (v === null || v === undefined ? "—" : `${v >= 0 ? "+" : ""}${(v * 100).toFixed(1)}%`);

async function renderTable() {
  const tableEl = el("metrics-table");
  tableEl.innerHTML = "";
  el("period-notice").textContent = "";
  if (selected.length === 0) return;

  const ciks = selected.map((c) => assertPlainInt(c.cik, "cik"));

  const thead = document.createElement("thead");
  const headRow = document.createElement("tr");
  headRow.innerHTML = "<th>Metric</th>" + selected.map((c) => `<th>${c.ticker || c.name}</th>`).join("");
  thead.appendChild(headRow);
  tableEl.appendChild(thead);

  const tbody = document.createElement("tbody");
  if (periodMode === "annual") {
    const rows = rowsOf(await conn.query(fill(QUERIES.metricsTable, { ciks: ciks.join(",") })));
    const byCikMetric = new Map(rows.map((r) => [`${r.cik}|${r.metric}`, r]));
    for (const metric of METRICS) {
      const tr = document.createElement("tr");
      let html = `<th scope="row">${METRIC_LABELS[metric]}</th>`;
      for (const c of selected) {
        const r = byCikMetric.get(`${c.cik}|${metric}`);
        if (!r || r.latest_value === null || r.latest_value === undefined) {
          html += `<td class="no-data">No data</td>`;
          continue;
        }
        html += `<td>
          <div class="cell-value">${fmtValue.format(r.latest_value)} ${r.unit || ""}</div>
          <div class="cell-detail">${toDateStr(r.latest_end)}</div>
          <div class="cell-detail">YoY ${fmtPct(r.yoy)}</div>
          <div class="cell-detail">5y CAGR ${fmtPct(r.cagr_5y)}</div>
        </td>`;
      }
      tr.innerHTML = html;
      tbody.appendChild(tr);
    }
  } else {
    // "quarterly" | "ttm" (TASKS.md Q5): each cell shows the company's latest quarter (its own
    // value, or — in TTM mode — its trailing-twelve-month sum; eps_diluted never has a TTM, by
    // design, so it reads "No data" there). A company with zero rows at all here — not just for
    // one metric — is a 20-F filer (src/quarterly.rs never gives one quarterly rows), so it gets
    // a plain-language notice instead of a wall of "No data" cells.
    const rows = rowsOf(await conn.query(fill(QUERIES.quarterlyLatest, { ciks: ciks.join(",") })));
    const byCikMetric = new Map(rows.map((r) => [`${r.cik}|${r.metric}`, r]));
    const ciksWithData = new Set(rows.map((r) => r.cik));
    const noQuarterly = selected.filter((c) => !ciksWithData.has(c.cik));
    if (noQuarterly.length > 0) {
      el("period-notice").textContent =
        `No quarterly data for ${noQuarterly.map((c) => c.ticker || c.name).join(", ")} ` +
        `(likely a foreign filer that files an annual 20-F report instead of a 10-Q).`;
    }
    for (const metric of METRICS) {
      const tr = document.createElement("tr");
      let html = `<th scope="row">${METRIC_LABELS[metric]}</th>`;
      for (const c of selected) {
        const r = byCikMetric.get(`${c.cik}|${metric}`);
        const value = r ? (periodMode === "ttm" ? r.ttm : r.value) : null;
        if (!r || value === null || value === undefined) {
          html += `<td class="no-data">No data</td>`;
          continue;
        }
        html += `<td>
          <div class="cell-value">${fmtValue.format(value)} ${r.unit || ""}</div>
          <div class="cell-detail">Q${r.fiscal_quarter} · ${toDateStr(r.period_end)}</div>
          <div class="cell-detail">YoY ${fmtPct(r.yoy)}</div>
        </td>`;
      }
      tr.innerHTML = html;
      tbody.appendChild(tr);
    }
  }
  tableEl.appendChild(tbody);
}

/// A calendar-quarter bucket (year*4 + 0-indexed quarter) for a period_end — unlike the exact
/// date, this lines two companies' Q3s up even when their fiscal quarters end a few days or
/// weeks apart, the same way `toYear` already does for annual data. Spaced by exactly 1 between
/// consecutive quarters, matching `toYear`'s spacing — so the same offset-based bar-grouping
/// math in renderChart's "yoy" branch works unchanged for both.
function calQuarterKey(periodEnd) {
  const dt = new Date(toDateStr(periodEnd));
  return dt.getUTCFullYear() * 4 + Math.floor(dt.getUTCMonth() / 3);
}
function quarterLabel(key) {
  const y = Math.floor(key / 4);
  return `${y} Q${key - y * 4 + 1}`;
}

/// Builds the indexed-to-100 series: finds the first period (by `keyOf`) every selected company
/// has data for (falling back, if none is common to all, to each company's own first period —
/// noted in the caption) and scales each company's values (by `valueOf`) to that base = 100.
/// Shared by annual (`keyOf` = year, `valueOf` = value) and quarterly/TTM (`keyOf` = calendar
/// quarter, `valueOf` = value or ttm) charts — see renderChart.
function buildIndexedSeries(rowsByCik, keyOf, valueOf) {
  const keysByCik = new Map();
  for (const [cik, rows] of rowsByCik) {
    keysByCik.set(cik, new Set(rows.map(keyOf)));
  }
  let commonKeys = null;
  for (const keys of keysByCik.values()) {
    commonKeys = commonKeys === null ? keys : new Set([...commonKeys].filter((k) => keys.has(k)));
  }
  const hasCommon = commonKeys && commonKeys.size > 0;

  const series = new Map(); // cik -> [{key, indexed}]
  let caption = "";
  for (const [cik, rows] of rowsByCik) {
    if (rows.length === 0) continue;
    const baseKey = hasCommon ? Math.min(...commonKeys) : keyOf(rows[0]);
    const base = rows.find((r) => keyOf(r) === baseKey) ?? rows[0];
    const baseValue = valueOf(base);
    if (!base || !(baseValue > 0)) continue;
    series.set(
      cik,
      rows.map((r) => ({ key: keyOf(r), indexed: (valueOf(r) / baseValue) * 100 })),
    );
  }
  if (!hasCommon) {
    caption = "No single period is common to every selected company — each company is indexed to its own first available period instead.";
  }
  return { series, caption };
}

async function renderChart() {
  const chartEl = el("chart");
  const captionEl = el("chart-caption");
  chartEl.innerHTML = "";
  captionEl.textContent = "";
  if (selected.length === 0) return;

  const isAnnual = periodMode === "annual";
  const ciks = selected.map((c) => assertPlainInt(c.cik, "cik"));
  const query = isAnnual ? QUERIES.series : QUERIES.quarterlySeries;
  const rows = rowsOf(await conn.query(fill(query, { metric: currentMetric, ciks: ciks.join(",") })));
  // "yoy" is read the same way in all three period modes (src/quarterly.rs's own yoy column is
  // the quarter's own year-over-year change, not a TTM-of-TTM); only the plotted *value* differs
  // in TTM mode (the trailing-twelve-month sum instead of the quarter's own value).
  const valueOf = periodMode === "ttm" ? (r) => r.ttm : (r) => r.value;
  const keyOf = isAnnual ? (r) => toYear(r.period_end) : (r) => calQuarterKey(r.period_end);
  const labelOf = isAnnual ? (k) => String(k) : quarterLabel;
  const rowsByCik = new Map(
    selected.map((c) => [c.cik, rows.filter((r) => r.cik === c.cik && valueOf(r) !== null && valueOf(r) !== undefined)]),
  );

  let uplotData, uplotSeries, title, axisSplits;
  if (chartMode === "yoy") {
    const periods = [...new Set(rows.filter((r) => r.yoy !== null && r.yoy !== undefined).map(keyOf))].sort((a, b) => a - b);
    const n = selected.length;
    // uPlot's bars plugin draws every series at the same x position with no built-in side-by-
    // side grouping, so plain per-period x values would stack one company's bars on top of
    // another's. Instead, give each company its own small x-offset within each period (symmetric
    // around the period itself, so the group as a whole is still centered on it) — every x
    // position in the combined axis below then belongs to exactly one company's bar. `keyOf`
    // spaces consecutive periods by exactly 1 in both annual and quarterly/TTM mode, so this
    // offset math doesn't need to change between them.
    const slot = 1 / (n + 1);
    const offset = (i) => (i - (n - 1) / 2) * slot;
    const xs = [...new Set(periods.flatMap((p) => selected.map((_, i) => p + offset(i))))].sort((a, b) => a - b);
    const ys = selected.map((c, i) => {
      const byPeriod = new Map(rowsByCik.get(c.cik).filter((r) => r.yoy !== null && r.yoy !== undefined).map((r) => [keyOf(r), r.yoy]));
      const ownXs = new Map(periods.filter((p) => byPeriod.has(p)).map((p) => [p + offset(i), byPeriod.get(p) * 100]));
      return xs.map((x) => (ownXs.has(x) ? ownXs.get(x) : null));
    });
    uplotData = [xs, ...ys];
    axisSplits = periods; // label only at each group's center (the plain period), not every bar
    const barPaths = uPlot.paths.bars({ size: [0.85, 100] });
    uplotSeries = [
      {},
      ...selected.map((c, i) => ({ label: c.ticker || c.name, stroke: palette(i), fill: palette(i), paths: barPaths })),
    ];
    title = `${METRIC_LABELS[currentMetric]} — year-over-year change (%)`;
  } else {
    const { series, caption } = buildIndexedSeries(rowsByCik, keyOf, valueOf);
    captionEl.textContent = caption;
    const periods = [...new Set([...series.values()].flatMap((pts) => pts.map((p) => p.key)))].sort((a, b) => a - b);
    const ys = selected.map((c) => {
      const byPeriod = new Map((series.get(c.cik) ?? []).map((p) => [p.key, p.indexed]));
      return periods.map((p) => (byPeriod.has(p) ? byPeriod.get(p) : null));
    });
    uplotData = [periods, ...ys];
    uplotSeries = [{}, ...selected.map((c, i) => ({ label: c.ticker || c.name, stroke: palette(i), width: 2 }))];
    const baseLabel = isAnnual ? "first common year" : "first common quarter";
    title = `${METRIC_LABELS[currentMetric]}${periodMode === "ttm" ? " (TTM)" : ""} — indexed to 100 at ${baseLabel}`;
    axisSplits = periods;
  }

  if (chart) chart.destroy();
  const width = Math.max(320, chartEl.clientWidth || 600);
  chart = new uPlot(
    {
      width,
      height: 320,
      title,
      series: uplotSeries,
      scales: { x: { time: false } },
      axes: [{ values: (_u, splits) => splits.map(labelOf), splits: () => axisSplits }, {}],
    },
    uplotData,
    chartEl,
  );
}

const PALETTE = [
  [37, 99, 235],
  [220, 38, 38],
  [5, 150, 105],
  [217, 119, 6],
  [124, 58, 237],
];
function palette(i) {
  const [r, g, b] = PALETTE[i % PALETTE.length];
  return `rgb(${r}, ${g}, ${b})`;
}

async function refresh() {
  renderChips();
  await renderTable();
  await renderChart();
}

// ---- meta.json ------------------------------------------------------------

async function loadMeta() {
  try {
    const res = await fetch(new URL("data/meta.json", document.baseURI));
    if (!res.ok) return;
    const meta = await res.json();
    const dateStr = new Date(meta.generated_at).toLocaleDateString(undefined, {
      year: "numeric",
      month: "long",
      day: "numeric",
    });
    // A site-only redeploy (.github/workflows/deploy-site.yml) that found no meta.json on the
    // release falls back to one with just a date (the release's publish date), no company_count.
    el("meta-line").textContent =
      meta.company_count != null ? `Data updated ${dateStr} · ${meta.company_count.toLocaleString()} companies` : `Data updated ${dateStr}`;
  } catch {
    // meta.json is informational only — the page still works without it.
  }
}

// ---- Wiring ---------------------------------------------------------------

async function main() {
  el("status").textContent = "Loading data…";
  conn = await loadDatabase();
  el("status").textContent = "";
  loadMeta();

  let debounceTimer = null;
  el("search-input").addEventListener("input", (e) => {
    clearTimeout(debounceTimer);
    const q = e.target.value;
    debounceTimer = setTimeout(() => runSearch(q, el("search-results"), selectCompany), 150);
  });

  el("add-company-btn").addEventListener("click", () => openAddPanel());
  let addDebounceTimer = null;
  el("add-search-input").addEventListener("input", (e) => {
    clearTimeout(addDebounceTimer);
    const q = e.target.value;
    addDebounceTimer = setTimeout(() => runSearch(q, el("add-search-results"), addCompany), 150);
  });

  await restoreFromUrl();
  window.addEventListener("popstate", () => restoreFromUrl());

  const metricSelect = el("metric-select");
  for (const m of METRICS) {
    const opt = document.createElement("option");
    opt.value = m;
    opt.textContent = METRIC_LABELS[m];
    metricSelect.appendChild(opt);
  }
  metricSelect.value = currentMetric;
  metricSelect.addEventListener("change", () => {
    currentMetric = metricSelect.value;
    renderChart();
  });

  el("mode-indexed").addEventListener("click", () => setChartMode("indexed"));
  el("mode-yoy").addEventListener("click", () => setChartMode("yoy"));

  el("period-annual").addEventListener("click", () => setPeriodMode("annual"));
  el("period-quarterly").addEventListener("click", () => setPeriodMode("quarterly"));
  el("period-ttm").addEventListener("click", () => setPeriodMode("ttm"));
}

function setChartMode(mode) {
  chartMode = mode;
  el("mode-indexed").classList.toggle("active", mode === "indexed");
  el("mode-yoy").classList.toggle("active", mode === "yoy");
  renderChart();
}

main().catch((err) => {
  console.error(err);
  el("status").textContent = `Failed to load: ${err.message}`;
});
