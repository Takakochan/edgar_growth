//! edgar_growth — SEC EDGAR companyfacts → DuckDB growth tables.
//!
//!   edgar_growth ingest --zip data/companyfacts.zip --tickers data/company_tickers.json \
//!       --db data/edgar.duckdb --tag-map tag_map.csv --export out --llm-limit 2000
//!   edgar_growth report AAPL --db data/edgar.duckdb
//!
//! Set NEBIUS_API_KEY to enable the LLM fallback; without it, ingest is a dry run that
//! lists what it would ask.

mod db;
mod facts;
mod fx;
mod llm;
mod metrics;
mod peers;
mod quarterly;
mod submissions;
mod tagmap;
mod verify;
mod xbrl;

use anyhow::Result;
use chrono::NaiveDate;
use clap::{Args, Parser, Subcommand};
use duckdb::{Appender, params};
use facts::{Candidate, CompanyFacts, Point};
use metrics::{METRICS, Metric};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tagmap::{NONE_TAG, Row, TagMap};

#[derive(Parser)]
#[command(about = "SEC EDGAR growth comparison")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Build the DuckDB database from companyfacts.zip (and ask the LLM about unknown tags).
    Ingest(IngestArgs),
    /// Check the database against tests/expected.csv and run anomaly checks. Exit code 1 on any FAIL.
    Verify {
        #[arg(long, default_value = "data/edgar.duckdb")]
        db: PathBuf,
        #[arg(long, default_value = "tests/expected.csv")]
        expected: PathBuf,
        #[arg(long, default_value = "tests/allowlist.csv")]
        allowlist: PathBuf,
    },
    /// Show growth for one ticker.
    Report {
        ticker: String,
        #[arg(long, default_value = "data/edgar.duckdb")]
        db: PathBuf,
        #[arg(long, default_value_t = 6)]
        years: i64,
    },
    /// Ask Nebius about just the (cik, metric) pairs in tests/llm_expected.csv and report
    /// per-row correctness against the human-decided answer. Never touches tag_map.csv.
    /// Calls Nebius, so loop.sh never runs this.
    LlmEval(LlmEvalArgs),
}

#[derive(Args)]
struct LlmEvalArgs {
    #[arg(long, default_value = "data/companyfacts.zip")]
    zip: PathBuf,
    /// Rows to ask about: cik, metric, expected, reason. A row whose `expected` is literally
    /// "?" is asked about and printed but left out of accuracy/precision/recall — for questions
    /// nobody has decided the right answer to yet.
    #[arg(long, default_value = "tests/llm_expected.csv")]
    expected: PathBuf,
    #[arg(long, default_value = llm::DEFAULT_MODEL)]
    model: String,
    /// company_tickers.json, for the ticker column in --out's CSV. Without it, ticker is blank.
    #[arg(long)]
    tickers: Option<PathBuf>,
    /// Read-only, exactly like `ingest --tag-map`: a row decides a (cik, metric) pair without
    /// calling the LLM. Never written — llm-eval never touches tag_map.csv (CLAUDE.md item 3).
    #[arg(long, default_value = "tag_map.csv")]
    tag_map: PathBuf,
    /// Write every row's (cik, ticker, company, metric, source, raw_tag, raw_match, final,
    /// reason, candidates) here.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Print the exact JSON request sent to Nebius for the first row that reaches the LLM (one
    /// row's worth — not every row), and whether its `tag` enum includes "NONE".
    #[arg(long)]
    show_request: bool,
}

/// A sentinel `expected` value meaning "nobody has decided the right answer yet" — ask the LLM
/// and report what it said, but don't hold it against (or credit it toward) accuracy.
const UNSCORED: &str = "?";

#[derive(Args)]
struct IngestArgs {
    #[arg(long)]
    zip: PathBuf,
    /// company_tickers.json from sec.gov (enables ticker search and prioritises listed companies).
    #[arg(long)]
    tickers: Option<PathBuf>,
    /// submissions.zip from sec.gov: adds sic/sic_description/exchange to `companies`, used to
    /// build the `peers` table. Without it, those columns stay empty and `peers` is empty too.
    #[arg(long)]
    submissions: Option<PathBuf>,
    /// USD exchange rates for comparing company sizes across currencies when building `peers`
    /// (CLAUDE.md: a human maintains this file; ingest only reads it). A missing file just means
    /// no rate is known for anything but USD.
    #[arg(long, default_value = "data_static/fx_usd.csv")]
    fx: PathBuf,
    #[arg(long, default_value = "data/edgar.duckdb")]
    db: PathBuf,
    #[arg(long, default_value = "tag_map.csv")]
    tag_map: PathBuf,
    /// Directory to write growth/summary/companies Parquet files into.
    #[arg(long)]
    export: Option<PathBuf>,
    /// Max LLM calls this run (0 = never call). Leftovers are picked up on the next run.
    #[arg(long, default_value_t = 0)]
    llm_limit: usize,
    #[arg(long, default_value_t = 8)]
    llm_workers: usize,
    #[arg(long, default_value = llm::DEFAULT_MODEL)]
    model: String,
    /// Only process the first N companies (for testing).
    #[arg(long)]
    limit: Option<usize>,
    /// Where XBRL instance documents (CLAUDE.md item 6b) are cached, keyed by accn.
    #[arg(long, default_value = "data/xbrl_cache")]
    xbrl_cache: PathBuf,
    /// Never fetch a missing instance document from SEC — only use what's already cached.
    /// The dev loop always sets this, pointed at tests/fixtures/xbrl.
    #[arg(long)]
    xbrl_offline: bool,
    /// Write every (company, metric) pair this run would ask the LLM about to this CSV —
    /// cik, ticker, company, metric, candidates — and never call the LLM. Candidates are
    /// exactly `llm_candidates`'s (a 0-candidate pair is never written).
    #[arg(long)]
    dump_jobs: Option<PathBuf>,
}

struct Job {
    cik: u64,
    entry: String,
    company: String,
    metric: usize,
    candidates: Vec<Candidate>,
}

fn append_points(app: &mut Appender, cik: u64, metric: &str, source: &str, pts: &[Point]) -> Result<()> {
    for p in pts {
        app.append_row(params![
            cik as i64, metric, p.end.to_string(), p.value, p.unit,
            p.taxonomy, p.tag, p.filed, p.accn, source
        ])?;
    }
    Ok(())
}

fn read_entry(
    archive: &mut zip::ZipArchive<std::fs::File>,
    name: &str,
) -> Result<std::result::Result<CompanyFacts, serde_json::Error>> {
    let mut buf = String::new();
    archive.by_name(name)?.read_to_string(&mut buf)?;
    Ok(serde_json::from_str(&buf))
}

fn cik_from_name(name: &str) -> Option<u64> {
    name.trim_start_matches("CIK").trim_end_matches(".json").parse().ok()
}

/// The candidate list `ingest` offers the LLM — and the only one `llm-eval` is allowed to
/// build, so the two can never quietly diverge (a tag the real run excludes must be excluded
/// in the eval too, and vice versa). See CLAUDE.md item 3.
fn llm_candidates(f: &CompanyFacts, m: &Metric) -> Vec<Candidate> {
    facts::candidates(f, m, 20)
}

/// `--dump-jobs`: every (company, metric) `ingest` would otherwise ask the LLM about, for a
/// human to review before any call is actually made. A job with 0 candidates is never in
/// `jobs` to begin with (see the loop that builds it), so there's nothing to filter here.
fn dump_jobs(path: &Path, jobs: &[Job], tickers: &HashMap<u64, String>) -> Result<()> {
    let mut w = csv::Writer::from_path(path)?;
    w.write_record(["cik", "ticker", "company", "metric", "candidates"])?;
    for j in jobs {
        let candidates = j
            .candidates
            .iter()
            .map(|c| format!("{}/{}/{}/{}/{}", c.id(), c.label, c.latest_value, c.unit, c.latest_end))
            .collect::<Vec<_>>()
            .join("|");
        w.write_record([
            j.cik.to_string(),
            tickers.get(&j.cik).cloned().unwrap_or_default(),
            j.company.clone(),
            METRICS[j.metric].key.to_string(),
            candidates,
        ])?;
    }
    w.flush()?;
    Ok(())
}

/// Groups a parse failure by its message with the `at line N column M` position stripped off,
/// so every file hitting the same underlying shape problem (e.g. a quoted `cik`) counts as one
/// reason instead of one per file.
fn classify_parse_error(e: &serde_json::Error) -> String {
    let msg = e.to_string();
    match msg.find(" at line ") {
        Some(i) => msg[..i].to_string(),
        None => msg,
    }
}

fn ingest(a: IngestArgs) -> Result<()> {
    let mut tag_map = TagMap::load(&a.tag_map)?;
    let conn = db::create(&a.db)?;
    let fx_rates = fx::load(&a.fx)?;
    let tickers: HashMap<u64, String> = match &a.tickers {
        Some(p) => db::load_tickers(&conn, p)?,
        None => HashMap::new(),
    };
    let mut archive = zip::ZipArchive::new(std::fs::File::open(&a.zip)?)?;

    // ---- Pass 1: known tags (tag_map or priority list); collect LLM jobs for the rest.
    let mut jobs: Vec<Job> = Vec::new();
    let (mut companies, mut skipped, mut points) = (0usize, 0usize, 0usize);
    let mut skipped_listed = 0usize;
    let mut skip_reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut skip_examples: Vec<(String, String)> = Vec::new();
    // Per metric: how many (cik, metric) pairs were actually queued for the LLM, and how many
    // were forced to NONE instead because `metrics::Metric::uses_llm` is false for that metric
    // (CLAUDE.md "人が確認したこと": revenue, 2026-12-27) rather than because they had 0
    // candidates (that's `skipped`/`jobs` territory, unrelated to this policy).
    let mut asked_llm: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut llm_disabled_none: BTreeMap<&'static str, usize> = BTreeMap::new();
    // TASKS.md R3: companies whose revenue came from the bank-revenue fallback, by method —
    // for later counting (R4), alongside the per-point `source` column in facts_annual.
    let mut bank_revenue_methods: BTreeMap<&'static str, usize> = BTreeMap::new();
    // TASKS.md R4: up to 5 (company, latest value, unit) examples per method, for the human
    // report after a full-data run.
    let mut bank_revenue_examples: BTreeMap<&'static str, Vec<(String, f64, String)>> = BTreeMap::new();
    let mut fetcher: Option<xbrl::Fetcher> = None;
    let (mut xbrl_cached, mut xbrl_fetched, mut xbrl_failed, mut xbrl_known_missing) = (0usize, 0usize, 0usize, 0usize);
    let mut xbrl_failed_cache = xbrl::FailedCache::load(&a.xbrl_cache)?;
    let xbrl_today = chrono::Utc::now().date_naive();
    let mut sub_archive = a.submissions.as_ref().map(|p| submissions::open(p)).transpose()?;
    {
        let mut facts_app = conn.appender("facts_stage")?;
        let mut comp_app = conn.appender("companies")?;
        let mut quarterly_app = conn.appender("quarterly")?;
        let names: Vec<String> = archive.file_names().filter_map(|r| r.ok().map(|c| c.into_owned())).collect();
        for name in names.iter().filter(|n| n.ends_with(".json")) {
            if a.limit.is_some_and(|l| companies >= l) {
                break;
            }
            let mut f = match read_entry(&mut archive, name)? {
                Ok(f) => f,
                Err(e) => {
                    skipped += 1;
                    if cik_from_name(name).is_some_and(|c| tickers.contains_key(&c)) {
                        skipped_listed += 1;
                    }
                    *skip_reasons.entry(classify_parse_error(&e)).or_insert(0) += 1;
                    if skip_examples.len() < 5 {
                        skip_examples.push((name.clone(), e.to_string()));
                    }
                    continue;
                }
            };
            let Some(cik) = f.cik.or_else(|| cik_from_name(name)) else {
                skipped += 1;
                *skip_reasons.entry("missing cik (no \"cik\" field and unparseable filename)".to_string()).or_insert(0) += 1;
                continue;
            };
            companies += 1;
            let la = facts::latest_annual(&f);
            // A new annual report filed long after our newest tracked period means companyfacts
            // is missing a year (CLAUDE.md item 6b, e.g. TSM's FY2025 20-F) — fill it in from
            // the filing's own XBRL instance document, if we have (or can fetch) one.
            if let (Some(filed), Some(accn), Some(form)) = (&la.filed, &la.accn, &la.form) {
                let stale = match (NaiveDate::parse_from_str(filed, "%Y-%m-%d").ok(), la.end) {
                    (Some(f), Some(e)) => (f - e).num_days() > 200,
                    (Some(_), None) => true,
                    _ => false,
                };
                if stale {
                    if !a.xbrl_offline && fetcher.is_none() {
                        // Built lazily, on first actual need: a clear, immediate error if
                        // SEC_USER_AGENT is missing, but no need to set it when nothing ends
                        // up stale (or --xbrl-offline is set, when fetcher stays None forever).
                        fetcher = Some(xbrl::Fetcher::new()?);
                    }
                    match xbrl::load(cik, accn, &a.xbrl_cache, fetcher.as_ref(), &mut xbrl_failed_cache, xbrl_today) {
                        Ok(xbrl::Loaded::Cached(xml)) => {
                            xbrl_cached += 1;
                            facts::merge_xbrl(&mut f, &xbrl::parse(&xml), form, filed, accn, la.end);
                        }
                        Ok(xbrl::Loaded::Fetched(xml)) => {
                            xbrl_fetched += 1;
                            facts::merge_xbrl(&mut f, &xbrl::parse(&xml), form, filed, accn, la.end);
                        }
                        Ok(xbrl::Loaded::NotFound) => {}
                        Ok(xbrl::Loaded::SkippedKnownMissing) => {
                            xbrl_known_missing += 1;
                        }
                        Err(e) => {
                            xbrl_failed += 1;
                            eprintln!("  xbrl fetch failed for CIK {cik} accn {accn}: {e:#}");
                        }
                    }
                }
            }
            // SIC/exchange come from submissions.zip, keyed by the same CIK — not from
            // companyfacts, which never carries them.
            let sub = sub_archive.as_mut().and_then(|ar| submissions::load(ar, cik));
            let sic = sub.as_ref().and_then(|s| s.sic.clone()).filter(|s| !s.is_empty());
            let sic_description = sub.as_ref().and_then(|s| s.sic_description.clone()).filter(|s| !s.is_empty());
            let exchange = sub.as_ref().map(|s| s.exchange()).filter(|s| !s.is_empty());
            comp_app.append_row(params![
                cik as i64, f.entity_name, la.filed, la.end.map(|d| d.to_string()), la.accn,
                sic, sic_description, exchange, tickers.get(&cik)
            ])?;

            // 20-F filers (foreign private issuers) never file a 10-Q, so they get no quarterly
            // rows at all (CLAUDE.md policy, TASKS.md Q4).
            let is_20f = la.form.as_deref().is_some_and(|form| form.starts_with("20-F"));
            for row in quarterly::build_company_quarters(&f, is_20f) {
                quarterly_app.append_row(params![
                    cik as i64, row.metric, row.period_start.to_string(), row.period_end.to_string(),
                    row.fiscal_quarter as i32, row.value, row.unit, row.yoy, row.ttm
                ])?;
            }

            for (mi, m) in METRICS.iter().enumerate() {
                // A tag_map row only counts if the metric still uses the LLM, or the row is a
                // human's `source=manual` override — a leftover `source=llm` row for a metric
                // whose LLM use was since disabled is ignored, exactly like no row at all.
                let effective_row = tag_map.get(cik, m.key).filter(|r| m.uses_llm || r.source == "manual");
                let (pts, source) = match effective_row {
                    Some(r) if r.tag == NONE_TAG => continue,
                    Some(r) => (facts::extract_tag(&f, m, &r.taxonomy, &r.tag), r.source.clone()),
                    None => (facts::extract_priority(&f, m), "priority".to_string()),
                };
                if pts.is_empty() && effective_row.is_none() {
                    // TASKS.md R3: tried only for a company whose ordinary revenue tags resolved
                    // to nothing at all (`pts.is_empty()` here) — never one with an ordinary tag
                    // for even some years (CLAUDE.md human policy: "普通の売上のタグがある会社に
                    // は影響させない"), which this `if` is already past by the time it runs.
                    if m.key == "revenue" {
                        let fallback = facts::bank_revenue_fallback(&f);
                        if !fallback.is_empty() {
                            let mut by_method: BTreeMap<&str, Vec<Point>> = BTreeMap::new();
                            for (p, method) in fallback {
                                by_method.entry(method).or_default().push(p);
                            }
                            for (method, method_pts) in by_method {
                                points += method_pts.len();
                                *bank_revenue_methods.entry(method).or_insert(0) += 1;
                                // TASKS.md R4: a human report needs a few examples (company,
                                // amount) per method, not just a count — the latest year's
                                // point is the one worth showing.
                                let examples = bank_revenue_examples.entry(method).or_default();
                                if examples.len() < 5 {
                                    if let Some(latest) = method_pts.iter().max_by_key(|p| p.end) {
                                        examples.push((f.entity_name.clone(), latest.value, latest.unit.clone()));
                                    }
                                }
                                append_points(&mut facts_app, cik, m.key, method, &method_pts)?;
                            }
                            continue;
                        }
                    }
                    if !m.uses_llm {
                        *llm_disabled_none.entry(m.key).or_insert(0) += 1;
                        continue;
                    }
                    let candidates = llm_candidates(&f, m);
                    if !candidates.is_empty() {
                        *asked_llm.entry(m.key).or_insert(0) += 1;
                        jobs.push(Job { cik, entry: name.clone(), company: f.entity_name.clone(), metric: mi, candidates });
                    }
                    continue;
                }
                points += pts.len();
                append_points(&mut facts_app, cik, m.key, &source, &pts)?;
            }
            if companies % 2000 == 0 {
                eprintln!("  … {companies} companies");
            }
        }
        facts_app.flush()?;
        comp_app.flush()?;
        quarterly_app.flush()?;
    }
    // Written once here, right after pass 1, so a 404 learned this run is remembered even if
    // something later in `ingest` fails (TASKS.md R2).
    xbrl_failed_cache.save()?;
    eprintln!(
        "pass 1: {companies} companies, {points} annual values, {skipped} skipped ({skipped_listed} of them listed), {} unresolved (company, metric) pairs",
        jobs.len()
    );
    if !skip_reasons.is_empty() {
        eprintln!("skip reasons:");
        let mut by_count: Vec<(&String, &usize)> = skip_reasons.iter().collect();
        by_count.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
        for (reason, count) in by_count {
            eprintln!("  {count}: {reason}");
        }
        for (name, err) in &skip_examples {
            eprintln!("  e.g. {name}: {err}");
        }
    }

    // Listed companies first, then by CIK, so a capped run spends calls where they matter.
    jobs.sort_by_key(|j| (!tickers.contains_key(&j.cik), j.cik, j.metric));

    if let Some(path) = &a.dump_jobs {
        dump_jobs(path, &jobs, &tickers)?;
        eprintln!("dumped {} jobs to {} (LLM not called)", jobs.len(), path.display());
        db::finalize(&conn)?;
        let (peers_built, unknown_currencies) = db::build_peers(&conn, &fx_rates)?;
        eprintln!("peers: {peers_built} rows");
        print_unknown_currencies(&unknown_currencies);
        if let Some(dir) = &a.export {
            db::export_parquet(&conn, dir)?;
            db::write_meta(&conn, dir)?;
            eprintln!("exported Parquet to {}", dir.display());
        }
        eprintln!("xbrl: {xbrl_fetched} from SEC, {xbrl_cached} from cache, {xbrl_known_missing} skipped (known missing), {xbrl_failed} failed");
        print_llm_stats(&asked_llm, &llm_disabled_none);
        print_bank_revenue_methods(&bank_revenue_methods, &bank_revenue_examples);
        return Ok(());
    }

    // ---- LLM fallback.
    let llm = if a.llm_limit > 0 && !jobs.is_empty() { llm::Llm::from_env(&a.model)? } else { None };
    match llm {
        None if jobs.is_empty() => {}
        None => {
            eprintln!("LLM disabled (set NEBIUS_API_KEY and --llm-limit > 0). First pending jobs:");
            for j in jobs.iter().take(5) {
                let ids: Vec<String> = j.candidates.iter().take(3).map(|c| c.id()).collect();
                eprintln!("  CIK {} {} / {}: {} …", j.cik, j.company, METRICS[j.metric].key, ids.join(", "));
            }
        }
        Some(llm) => {
            let todo: Vec<Job> = jobs.into_iter().take(a.llm_limit).collect();
            eprintln!("asking {} ({} calls, {} workers)…", llm.model, todo.len(), a.llm_workers);
            let results = run_llm(&llm, todo, a.llm_workers);
            let today = chrono::Utc::now().date_naive().to_string();

            // Record answers; collect chosen tags per zip entry for pass 2.
            let mut chosen: BTreeMap<String, Vec<(u64, usize, String, String)>> = BTreeMap::new();
            let (mut ok, mut none, mut failed) = (0, 0, 0);
            for (job, res) in results {
                let m = &METRICS[job.metric];
                match res {
                    Ok(choice) => {
                        let (taxonomy, tag) = choice.tag.clone().unwrap_or_else(|| (String::new(), NONE_TAG.to_string()));
                        tag_map.insert(Row {
                            cik: job.cik,
                            metric: m.key.to_string(),
                            taxonomy: taxonomy.clone(),
                            tag: tag.clone(),
                            source: "llm".into(),
                            model: llm.model.clone(),
                            decided_at: today.clone(),
                            reason: choice.reason,
                            tag_match: choice.tag_match,
                        });
                        if choice.tag.is_some() {
                            ok += 1;
                            chosen.entry(job.entry).or_default().push((job.cik, job.metric, taxonomy, tag));
                        } else {
                            none += 1;
                        }
                    }
                    Err(e) => {
                        failed += 1;
                        eprintln!("  LLM error CIK {} {}: {e:#}", job.cik, m.key);
                    }
                }
            }
            tag_map.save(&a.tag_map)?;
            eprintln!("LLM: {ok} chosen, {none} NONE, {failed} failed (retried next run); tag_map now {} rows", tag_map.len());

            // ---- Pass 2: re-read only the companies that got a new tag.
            let mut facts_app = conn.appender("facts_stage")?;
            for (entry, picks) in chosen {
                let Ok(f) = read_entry(&mut archive, &entry)? else { continue };
                for (cik, mi, taxonomy, tag) in picks {
                    let m = &METRICS[mi];
                    let pts = facts::extract_tag(&f, m, &taxonomy, &tag);
                    append_points(&mut facts_app, cik, m.key, "llm", &pts)?;
                }
            }
            facts_app.flush()?;
        }
    }

    db::finalize(&conn)?;
    let (peers_built, unknown_currencies) = db::build_peers(&conn, &fx_rates)?;
    eprintln!("peers: {peers_built} rows");
    print_unknown_currencies(&unknown_currencies);
    if let Some(dir) = &a.export {
        db::export_parquet(&conn, dir)?;
        db::write_meta(&conn, dir)?;
        eprintln!("exported Parquet to {}", dir.display());
    }
    eprintln!("xbrl: {xbrl_fetched} from SEC, {xbrl_cached} from cache, {xbrl_known_missing} skipped (known missing), {xbrl_failed} failed");
    print_llm_stats(&asked_llm, &llm_disabled_none);
    print_bank_revenue_methods(&bank_revenue_methods, &bank_revenue_examples);
    Ok(())
}

/// Per-metric breakdown of how many (cik, metric) pairs were actually queued for the LLM versus
/// forced to NONE because `Metric::uses_llm` is false (CLAUDE.md item: revenue, 2026-12-27).
/// Only metrics with at least one of either count are printed.
fn llm_stats_lines(asked_llm: &BTreeMap<&'static str, usize>, llm_disabled_none: &BTreeMap<&'static str, usize>) -> Vec<String> {
    METRICS
        .iter()
        .filter_map(|m| {
            let asked = asked_llm.get(m.key).copied().unwrap_or(0);
            let disabled_none = llm_disabled_none.get(m.key).copied().unwrap_or(0);
            (asked > 0 || disabled_none > 0)
                .then(|| format!("  {}: asked LLM {asked}, LLM-disabled NONE {disabled_none}", m.key))
        })
        .collect()
}

/// Reports which currencies `build_peers` had no USD rate for, and how many companies each one
/// affected — so a human knows what to add to data_static/fx_usd.csv next (CLAUDE.md).
fn print_unknown_currencies(unknown: &BTreeMap<String, usize>) {
    if unknown.is_empty() {
        return;
    }
    eprintln!("peers: no fx rate for {} currenc{}:", unknown.len(), if unknown.len() == 1 { "y" } else { "ies" });
    for (currency, count) in unknown {
        // Parenthesized, not "{currency}: {count} companies", so the line doesn't end in the
        // word "companies" (easy to grep for and miss that it's actually per-currency detail).
        eprintln!("  {currency} ({count} compan{})", if *count == 1 { "y" } else { "ies" });
    }
}

fn print_llm_stats(asked_llm: &BTreeMap<&'static str, usize>, llm_disabled_none: &BTreeMap<&'static str, usize>) {
    for line in llm_stats_lines(asked_llm, llm_disabled_none) {
        eprintln!("{line}");
    }
}

/// TASKS.md R3/R4: how many companies got `revenue` from `facts::bank_revenue_fallback`, by
/// method, plus up to 5 (company, latest value, unit) examples per method — a durable,
/// queryable record of the same breakdown also lives in `facts_annual.source` for each point,
/// but this gives a human-readable report straight from the ingest log, no database query
/// needed (R4's acceptance criterion: "方法ごとの会社数と、それぞれ5社ずつの例").
fn print_bank_revenue_methods(
    bank_revenue_methods: &BTreeMap<&'static str, usize>,
    bank_revenue_examples: &BTreeMap<&'static str, Vec<(String, f64, String)>>,
) {
    if bank_revenue_methods.is_empty() {
        return;
    }
    eprintln!("revenue (bank fallback):");
    for (method, count) in bank_revenue_methods {
        eprintln!("  {method}: {count} compan{}", if *count == 1 { "y" } else { "ies" });
        for (company, value, unit) in bank_revenue_examples.get(method).into_iter().flatten() {
            eprintln!("    e.g. {company}: {value} {unit}");
        }
    }
}

type LlmResult = (Job, Result<llm::Choice>);

/// Runs `f` over `items` using `workers` threads pulling from one shared queue. Each worker
/// takes an item off the queue, calls `f` on it, and pushes `(item, result)` together as one
/// step while holding the results lock — so a result can never land next to a different item's,
/// however many threads are racing (CLAUDE.md item 6: checked for `ingest`'s LLM fan-out after
/// a user asked whether a parallel run could pair a response with the wrong (company, metric);
/// it cannot, because each worker owns its `item` from the moment it leaves the queue to the
/// moment it's pushed — this helper exists so that invariant has a test, see `tests::*`).
fn parallel_map<T: Send, R: Send>(items: Vec<T>, workers: usize, f: impl Fn(&T) -> R + Sync) -> Vec<(T, R)> {
    let total = items.len();
    let queue = Mutex::new(items.into_iter());
    let results: Mutex<Vec<(T, R)>> = Mutex::new(Vec::with_capacity(total));
    std::thread::scope(|s| {
        for _ in 0..workers.max(1) {
            s.spawn(|| loop {
                let Some(item) = queue.lock().unwrap().next() else { break };
                let r = f(&item);
                let mut out = results.lock().unwrap();
                out.push((item, r));
                if out.len() % 200 == 0 {
                    eprintln!("  … {}/{total}", out.len());
                }
            });
        }
    });
    results.into_inner().unwrap()
}

fn run_llm(llm: &llm::Llm, jobs: Vec<Job>, workers: usize) -> Vec<LlmResult> {
    parallel_map(jobs, workers, |job| llm.choose(&job.company, &METRICS[job.metric], &job.candidates))
}

#[derive(serde::Deserialize)]
struct ExpectedLlmRow {
    cik: u64,
    metric: String,
    expected: String,
    reason: String,
}

/// One row's full disposition for `llm-eval`: how it was decided, the LLM's raw answer if it
/// was asked at all, and the answer actually scored against `expected`.
struct Resolution {
    /// "tag_map" | "priority" | "llm_disabled" | "rule" | "llm" — mirrors `ingest`'s own
    /// resolution order (CLAUDE.md item 3): a (cik, metric) already in tag_map, or resolvable
    /// from the priority tag list, is never sent to the LLM. "llm_disabled" means the metric's
    /// `Metric::uses_llm` is false (CLAUDE.md human policy decision, e.g. revenue, 2026-12-27)
    /// and neither tag_map nor the priority list resolved it — forced to NONE, never asked.
    source: &'static str,
    /// The tag id (or "NONE") exactly as the source gave it. For "llm" this is the model's own
    /// raw answer (`llm::Choice::raw_tag`), unforced by its `match` classification.
    raw_tag: String,
    /// The model's own `match` classification ("exact" | "component" | "approximation"), or ""
    /// for a non-LLM source.
    raw_match: String,
    /// The answer actually scored against `expected`: equal to `raw_tag` for every source
    /// except "llm", where it's forced to NONE unless `raw_match` was "exact" — the same rule
    /// `llm::parse_choice` already applies, applied here to *this* response only (see
    /// `evaluate_row_uses_this_rows_own_llm_response` below).
    final_tag: String,
    reason: String,
    /// Candidates offered to the LLM, "" when `source` wasn't "llm".
    candidates: String,
}

/// Decides one (cik, metric) row exactly the way `ingest` would: `tag_map` first, then the
/// priority tag list, and only then the LLM, via `ask_llm` — a callback rather than a
/// `&llm::Llm` so tests can assert it's never invoked for the first two cases without a real
/// network client (CLAUDE.md item 3).
fn evaluate_row(
    tag_map: &TagMap,
    f: &CompanyFacts,
    metric: &Metric,
    cik: u64,
    metric_key: &str,
    ask_llm: impl FnOnce(&Metric, &[Candidate]) -> Result<llm::Choice>,
) -> Result<Resolution> {
    // Same rule `ingest` applies: a tag_map row only counts if the metric still uses the LLM,
    // or it's a human's `source=manual` override — a leftover `source=llm` row for a metric
    // whose LLM use was since disabled (CLAUDE.md: revenue, 2026-12-27) is ignored.
    let effective_row = tag_map.get(cik, metric_key).filter(|r| metric.uses_llm || r.source == "manual");
    if let Some(r) = effective_row {
        let t = if r.tag == NONE_TAG { NONE_TAG.to_string() } else { format!("{}:{}", r.taxonomy, r.tag) };
        return Ok(Resolution {
            source: "tag_map",
            raw_tag: t.clone(),
            raw_match: String::new(),
            final_tag: t,
            reason: if r.reason.is_empty() {
                format!("(already decided in tag_map, source={})", r.source)
            } else {
                r.reason.clone()
            },
            candidates: String::new(),
        });
    }
    let priority_pts = facts::extract_priority(f, metric);
    if let Some(last) = priority_pts.last() {
        let t = format!("{}:{}", last.taxonomy, last.tag);
        return Ok(Resolution {
            source: "priority",
            raw_tag: t.clone(),
            raw_match: String::new(),
            final_tag: t,
            reason: "(resolved by the priority tag list, before asking the LLM)".to_string(),
            candidates: String::new(),
        });
    }
    if !metric.uses_llm {
        return Ok(Resolution {
            source: "llm_disabled",
            raw_tag: NONE_TAG.to_string(),
            raw_match: String::new(),
            final_tag: NONE_TAG.to_string(),
            reason: format!("LLM disabled for {metric_key} (CLAUDE.md 人が確認したこと, 2026-12-27)"),
            candidates: String::new(),
        });
    }
    // Exactly the candidate list `ingest` would build (CLAUDE.md item 3) — if it's empty, the
    // correct answer is forced without ever calling the LLM.
    let cands = llm_candidates(f, metric);
    let candidates = cands.iter().map(|c| c.id()).collect::<Vec<_>>().join(", ");
    if cands.is_empty() {
        return Ok(Resolution {
            source: "rule",
            raw_tag: NONE_TAG.to_string(),
            raw_match: String::new(),
            final_tag: NONE_TAG.to_string(),
            reason: "NONE (no candidates, rule)".to_string(),
            candidates,
        });
    }
    let choice = ask_llm(metric, &cands)?;
    let final_tag = choice.tag.map(|(t, tag)| format!("{t}:{tag}")).unwrap_or_else(|| NONE_TAG.to_string());
    Ok(Resolution { source: "llm", raw_tag: choice.raw_tag, raw_match: choice.tag_match.to_string(), final_tag, reason: choice.reason, candidates })
}

/// This row's console report, header line first — so a reader never mistakes the detail lines
/// that follow for the *next* row's. That's exactly what the old code did, by printing the
/// detail lines (candidates sent, human reason, llm reason) *before* the row's own header line:
/// read top to bottom, a header appeared to sit right above the *next* row's details (CLAUDE.md
/// item 1 — a human reading llm_eval.sh's output mistook loanDepot's header for the detail lines
/// of the company printed after it). Every line also carries this row's own `cik`, so even a
/// line read in isolation can't be misattributed.
/// A `source == "llm_disabled"` row (e.g. `revenue`, `total_assets`) is never scored — see the
/// `llm_eval` loop's own `continue` before it touches `correct`/`total` — so comparing its
/// forced-NONE `final_tag` against `expected` and printing OK/WRONG would be misleading; it
/// reports "SKIPPED" instead, regardless of whether `final_tag` happens to equal `expected`.
fn report_lines(cik: u64, metric: &str, human_reason: &str, res: &Resolution, expected: Option<&str>) -> Vec<String> {
    let head = match expected {
        None => format!(
            "{cik:<8} {metric:<18} final={:<40} source={:<8} (unscored — expected is \"{UNSCORED}\")",
            res.final_tag, res.source
        ),
        Some(exp) => format!(
            "{cik:<8} {metric:<18} expected={exp:<40} final={:<40} {:<7} (source={})",
            res.final_tag,
            if res.source == "llm_disabled" {
                "SKIPPED"
            } else if res.final_tag == exp {
                "OK"
            } else {
                "WRONG"
            },
            res.source
        ),
    };
    vec![
        head,
        format!(
            "{cik:<8}   raw: tag={} match={} reason={:?}",
            res.raw_tag,
            if res.raw_match.is_empty() { "-" } else { &res.raw_match },
            res.reason
        ),
        format!("{cik:<8}   human reason: {human_reason}"),
        format!("{cik:<8}   candidates: {}", if res.candidates.is_empty() { "(none)" } else { &res.candidates }),
    ]
}

/// `edgar_growth llm-eval`: re-asks Nebius about exactly the (cik, metric) pairs in
/// tests/llm_expected.csv (never more — that file is human-curated) and reports whether each
/// answer matches the human-decided one. Reads straight from the real companyfacts.zip; reads
/// tag_map.csv but never writes it, so it's safe to run against the real tag_map without
/// disturbing it. Not part of loop.sh: it calls Nebius for real.
fn llm_eval(a: LlmEvalArgs) -> Result<()> {
    use anyhow::Context as _;
    let llm = llm::Llm::from_env(&a.model)?.context("NEBIUS_API_KEY is not set")?;
    let tag_map = TagMap::load(&a.tag_map)?;
    let mut archive = zip::ZipArchive::new(std::fs::File::open(&a.zip)?)?;
    let tickers: HashMap<u64, String> = match &a.tickers {
        Some(p) => db::primary_tickers(&db::read_ticker_entries(p)?),
        None => HashMap::new(),
    };
    let mut out = a.out.as_ref().map(csv::Writer::from_path).transpose()?;
    if let Some(w) = &mut out {
        w.write_record(["cik", "ticker", "company", "metric", "source", "raw_tag", "raw_match", "final", "reason", "candidates"])?;
    }
    let mut rdr = csv::Reader::from_path(&a.expected)?;
    let mut shown_request = false;
    let (mut total, mut correct, mut failed) = (0usize, 0usize, 0usize);
    // precision = of the rows we answered with a tag (not NONE), how many were right.
    // recall = of the rows whose correct answer is a tag (not NONE), how many we got right.
    // Both only count scored rows (expected != "?").
    let (mut predicted_tag, mut predicted_tag_correct) = (0usize, 0usize);
    let (mut expected_tag, mut expected_tag_correct) = (0usize, 0usize);
    // Rows whose metric has `uses_llm: false` (CLAUDE.md: revenue, 2026-12-27) and that neither
    // tag_map nor the priority list resolved — never asked, never scored, just counted here.
    let mut llm_disabled: BTreeMap<String, usize> = BTreeMap::new();
    for row in rdr.deserialize() {
        let row: ExpectedLlmRow = row.context("bad row in llm_expected.csv")?;
        let scored = row.expected != UNSCORED;
        let name = format!("CIK{:010}.json", row.cik);
        let f = match read_entry(&mut archive, &name)?.with_context(|| format!("parse {name}")) {
            Ok(f) => f,
            Err(e) => {
                if scored {
                    total += 1;
                }
                failed += 1;
                eprintln!("  FAILED {} {}: {e:#}", row.cik, row.metric);
                continue;
            }
        };
        let Some(m) = METRICS.iter().find(|m| m.key == row.metric) else {
            if scored {
                total += 1;
            }
            failed += 1;
            eprintln!("  FAILED {} {}: unknown metric", row.cik, row.metric);
            continue;
        };
        let res = match evaluate_row(&tag_map, &f, m, row.cik, &row.metric, |m, cands| {
            if a.show_request && !shown_request {
                shown_request = true;
                let body = llm::build_request(&a.model, &f.entity_name, m, cands);
                println!("--- example request (cik={}, metric={}) ---", row.cik, row.metric);
                println!("{}", serde_json::to_string_pretty(&body).unwrap());
                let ids = body["response_format"]["json_schema"]["schema"]["properties"]["tag"]["enum"]
                    .as_array()
                    .map(|a| a.iter().any(|v| v == "NONE"))
                    .unwrap_or(false);
                println!("tag enum includes \"NONE\": {ids}");
                println!("--- end example request ---");
            }
            llm.choose(&f.entity_name, m, cands)
        }) {
            Ok(r) => r,
            Err(e) => {
                if scored {
                    total += 1;
                }
                failed += 1;
                eprintln!("  FAILED {} {}: {e:#}", row.cik, row.metric);
                continue;
            }
        };
        if let Some(w) = &mut out {
            w.write_record([
                row.cik.to_string(),
                tickers.get(&row.cik).cloned().unwrap_or_default(),
                f.entity_name.clone(),
                row.metric.clone(),
                res.source.to_string(),
                res.raw_tag.clone(),
                res.raw_match.clone(),
                res.final_tag.clone(),
                res.reason.clone(),
                res.candidates.clone(),
            ])?;
        }
        for line in report_lines(row.cik, &row.metric, &row.reason, &res, scored.then_some(row.expected.as_str())) {
            println!("{line}");
        }
        if res.source == "llm_disabled" {
            // Not scored at all (CLAUDE.md item 3): neither attempted nor failed — just counted,
            // whether or not the row happened to have a human-decided `expected` already.
            *llm_disabled.entry(row.metric.clone()).or_insert(0) += 1;
            continue;
        }
        if scored {
            total += 1;
        }
        if !scored {
            continue;
        }
        let ok = res.final_tag == row.expected;
        if ok {
            correct += 1;
        }
        if res.final_tag != NONE_TAG {
            predicted_tag += 1;
            if ok {
                predicted_tag_correct += 1;
            }
        }
        if row.expected != NONE_TAG {
            expected_tag += 1;
            if ok {
                expected_tag_correct += 1;
            }
        }
    }
    if let Some(w) = &mut out {
        w.flush()?;
    }
    let pct = |n: usize, d: usize| if d == 0 { "n/a".to_string() } else { format!("{:.0}%", 100.0 * n as f64 / d as f64) };
    println!("accuracy: {correct}/{total} ({failed} failed)");
    println!("precision: {predicted_tag_correct}/{predicted_tag} ({}) — of rows answered with a tag, how many were right", pct(predicted_tag_correct, predicted_tag));
    println!("recall: {expected_tag_correct}/{expected_tag} ({}) — of rows whose correct answer is a tag, how many we got right", pct(expected_tag_correct, expected_tag));
    for (metric, count) in &llm_disabled {
        println!("skipped: LLM disabled for {metric} ({count} rows, not scored)");
    }
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Ingest(a) => ingest(a),
        Cmd::Verify { db, expected, allowlist } => {
            let conn = duckdb::Connection::open(db)?;
            let failed = verify::run(&conn, &expected, &allowlist)?;
            if failed > 0 {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Report { ticker, db, years } => {
            let conn = duckdb::Connection::open(db)?;
            db::report(&conn, &ticker, years)
        }
        Cmd::LlmEval(a) => llm_eval(a),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ingest`'s job-building and `llm-eval` must never be able to drift apart on what
    /// candidates a company/metric gets offered — both call `llm_candidates`, never
    /// `facts::candidates` directly, so this pins that it's exactly the max-20, excluded-tags
    /// list `facts::candidates` itself gives (CLAUDE.md item 3).
    #[test]
    fn llm_candidates_is_facts_candidates_with_cap_20() {
        let f: CompanyFacts = serde_json::from_str(include_str!("../tests/sample_bank.json")).unwrap();
        let m = metrics::by_key("revenue").unwrap();
        let via_helper: Vec<String> = llm_candidates(&f, m).iter().map(|c| c.id()).collect();
        let direct: Vec<String> = facts::candidates(&f, m, 20).iter().map(|c| c.id()).collect();
        assert_eq!(via_helper, direct);
        assert!(!via_helper.is_empty());
    }

    fn empty_company() -> CompanyFacts {
        CompanyFacts { cik: None, entity_name: "Acme".to_string(), facts: HashMap::new() }
    }

    fn company_with_tag(taxonomy: &str, tag: &str, unit: &str, end: &str, val: f64) -> CompanyFacts {
        let fact = facts::Fact {
            start: Some("2025-01-01".to_string()),
            end: end.to_string(),
            val,
            form: "10-K".to_string(),
            filed: "2026-01-01".to_string(),
            accn: Some("a1".to_string()),
        };
        let concept = facts::Concept { label: Some(tag.to_string()), units: HashMap::from([(unit.to_string(), vec![fact])]) };
        let mut tags = HashMap::new();
        tags.insert(tag.to_string(), concept);
        let mut all = HashMap::new();
        all.insert(taxonomy.to_string(), tags);
        CompanyFacts { cik: None, entity_name: "Acme".to_string(), facts: all }
    }

    /// `evaluate_row` must check `tag_map` first, exactly like `ingest` — and, since a row
    /// already decided there is never a (company, metric) `ingest` would ask the LLM about,
    /// `ask_llm` must not be called at all. The closure panics if it is, so the test fails
    /// loudly rather than silently passing on an accidental call.
    #[test]
    fn evaluate_row_prefers_tag_map_and_never_calls_llm() {
        let mut tag_map = TagMap::default();
        tag_map.insert(Row {
            cik: 42,
            metric: "revenue".to_string(),
            taxonomy: "us-gaap".to_string(),
            tag: "Revenues".to_string(),
            source: "manual".to_string(),
            model: String::new(),
            decided_at: "2026-12-27".to_string(),
            reason: String::new(),
            tag_match: llm::Match::Exact,
        });
        let f = empty_company();
        let m = metrics::by_key("revenue").unwrap();
        let res = evaluate_row(&tag_map, &f, m, 42, "revenue", |_, _| panic!("must not call the LLM when tag_map already decided this row")).unwrap();
        assert_eq!(res.source, "tag_map");
        assert_eq!(res.raw_tag, "us-gaap:Revenues");
        assert_eq!(res.final_tag, "us-gaap:Revenues");
    }

    /// A row with no tag_map entry but a value under the metric's top-priority tag must resolve
    /// from that priority list, the same as `ingest`'s pass 1 — and, again, never call the LLM.
    #[test]
    fn evaluate_row_falls_back_to_priority_list_before_the_llm() {
        let tag_map = TagMap::default();
        let f = company_with_tag("us-gaap", "Revenues", "USD", "2025-12-31", 100.0);
        let m = metrics::by_key("revenue").unwrap();
        let res = evaluate_row(&tag_map, &f, m, 7, "revenue", |_, _| {
            panic!("must not call the LLM when the priority tag list already resolves this row")
        })
        .unwrap();
        assert_eq!(res.source, "priority");
        assert_eq!(res.raw_tag, "us-gaap:Revenues");
        assert_eq!(res.final_tag, "us-gaap:Revenues");
    }

    /// No tag_map entry, nothing in the priority list, and no candidates at all: NONE by rule,
    /// without ever calling the LLM (same as `ingest`'s `llm_candidates(...).is_empty()` check).
    #[test]
    fn evaluate_row_scores_none_by_rule_when_there_are_no_candidates() {
        let tag_map = TagMap::default();
        let f = empty_company();
        let m = metrics::by_key("operating_income").unwrap();
        let res = evaluate_row(&tag_map, &f, m, 8, "operating_income", |_, _| {
            panic!("must not call the LLM when there are no candidates")
        })
        .unwrap();
        assert_eq!(res.source, "rule");
        assert_eq!(res.final_tag, NONE_TAG);
    }

    /// CLAUDE.md human policy (2026-12-27): the LLM is never asked about `revenue` — across 100
    /// unused rows it had picked a `revenue` tag 6 times and gotten at most 2 of those 6 right.
    /// A (cik, revenue) pair neither tag_map nor the priority list resolves is forced to NONE
    /// without ever reaching `ask_llm`, regardless of whether candidates exist.
    #[test]
    fn evaluate_row_never_asks_the_llm_about_revenue() {
        let tag_map = TagMap::default();
        // Has an unlisted revenue-keyword tag, so there would be a non-empty candidate list if
        // revenue still asked the LLM.
        let f = company_with_tag("us-gaap", "RevenueFromRelatedParties", "USD", "2025-12-31", 5.0);
        let m = metrics::by_key("revenue").unwrap();
        let res = evaluate_row(&tag_map, &f, m, 9, "revenue", |_, _| panic!("must not call the LLM for revenue")).unwrap();
        assert_eq!(res.source, "llm_disabled");
        assert_eq!(res.final_tag, NONE_TAG);
        assert_eq!(res.raw_tag, NONE_TAG);
    }

    /// A `source=manual` tag_map row for `revenue` is still honored even though the LLM is
    /// disabled for that metric — a human's own decision always wins.
    #[test]
    fn evaluate_row_still_honors_a_manual_tag_map_row_for_revenue() {
        let mut tag_map = TagMap::default();
        tag_map.insert(Row {
            cik: 10,
            metric: "revenue".into(),
            taxonomy: "us-gaap".into(),
            tag: "Revenues".into(),
            source: "manual".into(),
            model: "".into(),
            decided_at: "2026-12-27".into(),
            reason: "".into(),
            tag_match: llm::Match::Exact,
        });
        let f = empty_company();
        let m = metrics::by_key("revenue").unwrap();
        let res = evaluate_row(&tag_map, &f, m, 10, "revenue", |_, _| panic!("must not call the LLM for revenue")).unwrap();
        assert_eq!(res.source, "tag_map");
        assert_eq!(res.final_tag, "us-gaap:Revenues");
    }

    /// `ingest`'s per-metric summary (CLAUDE.md item 4) only lists a metric if it was actually
    /// asked about or had at least one LLM-disabled NONE — and reports both counts together.
    #[test]
    fn llm_stats_lines_only_lists_metrics_with_a_nonzero_count() {
        let mut asked_llm: BTreeMap<&'static str, usize> = BTreeMap::new();
        asked_llm.insert("operating_income", 3);
        let mut llm_disabled_none: BTreeMap<&'static str, usize> = BTreeMap::new();
        llm_disabled_none.insert("revenue", 7);
        let lines = llm_stats_lines(&asked_llm, &llm_disabled_none);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("operating_income") && l.contains("asked LLM 3") && l.contains("LLM-disabled NONE 0")));
        assert!(lines.iter().any(|l| l.contains("revenue") && l.contains("asked LLM 0") && l.contains("LLM-disabled NONE 7")));
        assert!(!lines.iter().any(|l| l.contains("net_income")), "net_income had no counts at all: {lines:?}");
    }

    /// A leftover `source=llm` tag_map row for `revenue` (saved before the LLM was disabled for
    /// it) must be ignored, exactly like no row at all — not honored, and not mistaken for a
    /// human decision.
    #[test]
    fn evaluate_row_ignores_a_leftover_llm_sourced_tag_map_row_for_revenue() {
        let mut tag_map = TagMap::default();
        tag_map.insert(Row {
            cik: 11,
            metric: "revenue".into(),
            taxonomy: "us-gaap".into(),
            tag: "RevenueFromRelatedParties".into(),
            source: "llm".into(),
            model: "some-model".into(),
            decided_at: "2026-12-01".into(),
            reason: "picked the only candidate".into(),
            tag_match: llm::Match::Exact,
        });
        let f = empty_company();
        let m = metrics::by_key("revenue").unwrap();
        let res = evaluate_row(&tag_map, &f, m, 11, "revenue", |_, _| panic!("must not call the LLM for revenue")).unwrap();
        assert_eq!(res.source, "llm_disabled");
        assert_eq!(res.final_tag, NONE_TAG);
    }

    /// The point of this round's fix (CLAUDE.md item 2): the decision of whether a row's
    /// `final` answer is NONE or a tag must come from *that row's own* LLM response. Feed a
    /// specific `Choice` through `evaluate_row` and check every field threads through
    /// unchanged — an exact match is used as-is, and `raw_tag`/`raw_match` survive even when a
    /// non-exact match forces `final_tag` to NONE.
    #[test]
    fn evaluate_row_uses_this_rows_own_llm_response_when_exact() {
        let tag_map = TagMap::default();
        // Matches the "operating income" keyword but isn't the priority-list tag, so it reaches
        // the LLM branch instead of being resolved by tag_map or the priority list.
        let f = company_with_tag("us-gaap", "SegmentOperatingIncomeLoss", "USD", "2025-12-31", 5.0);
        let m = metrics::by_key("operating_income").unwrap();
        let canned = llm::Choice {
            tag: Some(("us-gaap".to_string(), "SegmentOperatingIncomeLoss".to_string())),
            raw_tag: "us-gaap:SegmentOperatingIncomeLoss".to_string(),
            tag_match: llm::Match::Exact,
            reason: "matches operating income directly".to_string(),
        };
        let res = evaluate_row(&tag_map, &f, m, 9, "operating_income", |_, _| Ok(canned)).unwrap();
        assert_eq!(res.source, "llm");
        assert_eq!(res.raw_tag, "us-gaap:SegmentOperatingIncomeLoss");
        assert_eq!(res.raw_match, "exact");
        assert_eq!(res.final_tag, "us-gaap:SegmentOperatingIncomeLoss");
    }

    #[test]
    fn evaluate_row_uses_this_rows_own_llm_response_when_component() {
        let tag_map = TagMap::default();
        // `RevenueAndOperatingIncome` is excluded from `operating_income`'s own candidates
        // (CLAUDE.md item 1 of the previous round) — any tag that reaches the LLM branch does,
        // since `evaluate_row` must report exactly what the closure returns, not re-derive it.
        let f = company_with_tag("us-gaap", "SegmentOperatingIncomeLoss", "USD", "2025-12-31", 5.0);
        let m = metrics::by_key("operating_income").unwrap();
        let canned = llm::Choice {
            tag: None,
            raw_tag: "ifrs-full:RevenueAndOperatingIncome".to_string(),
            tag_match: llm::Match::Component,
            reason: "this is a revenue total, not operating income".to_string(),
        };
        let res = evaluate_row(&tag_map, &f, m, 10, "operating_income", |_, _| Ok(canned)).unwrap();
        assert_eq!(res.source, "llm");
        assert_eq!(res.raw_tag, "ifrs-full:RevenueAndOperatingIncome");
        assert_eq!(res.raw_match, "component");
        assert_eq!(res.final_tag, NONE_TAG, "a component match must still score NONE, even though raw_tag names a real tag");
    }

    /// The header (expected/final/OK-WRONG) must be each row's *first* printed line, and every
    /// line — header and detail alike — must carry this row's own cik. The old code printed the
    /// detail lines (candidates sent, human reason, llm reason) *before* the header, so reading
    /// top to bottom, a header appeared to sit right above the *next* row's details — which is
    /// the misalignment a human reading llm_eval.sh's output actually hit (CIK 1831631,
    /// loanDepot: the details under its header belonged to the company printed after it).
    #[test]
    fn report_lines_puts_the_header_first_and_tags_every_line_with_its_own_cik() {
        let resolution = Resolution {
            source: "llm",
            raw_tag: "ifrs-full:RevenueAndOperatingIncome".to_string(),
            raw_match: "component".to_string(),
            final_tag: NONE_TAG.to_string(),
            reason: "this is a revenue total, not operating income".to_string(),
            candidates: "ifrs-full:RevenueAndOperatingIncome".to_string(),
        };
        let lines = report_lines(1831631, "operating_income", "human said so", &resolution, Some(NONE_TAG));
        assert_eq!(lines.len(), 4);
        for l in &lines {
            let first_token = l.split_whitespace().next().unwrap();
            assert_eq!(first_token, "1831631", "every line must carry this row's own cik, not a neighboring row's: {l}");
        }
        assert!(
            lines[0].contains("expected=") && lines[0].contains("final="),
            "the header must be the first line printed for this row: {}",
            lines[0]
        );
    }

    /// A `llm_disabled` row (e.g. `revenue`, `total_assets`) must report "SKIPPED", never
    /// "WRONG" — even when its forced-NONE `final_tag` doesn't match a non-NONE `expected` — and
    /// never "OK" either, since `llm_eval` never actually scores it (CLAUDE.md item 7).
    #[test]
    fn report_lines_shows_skipped_not_wrong_for_llm_disabled_rows() {
        let res = Resolution {
            source: "llm_disabled",
            raw_tag: NONE_TAG.to_string(),
            raw_match: String::new(),
            final_tag: NONE_TAG.to_string(),
            reason: "LLM disabled for revenue".to_string(),
            candidates: String::new(),
        };
        let lines = report_lines(5007, "revenue", "it's a real revenue tag", &res, Some("us-gaap:Revenues"));
        assert!(lines[0].contains("SKIPPED"), "{}", lines[0]);
        assert!(!lines[0].contains("WRONG"), "{}", lines[0]);
        assert!(!lines[0].contains("OK"), "{}", lines[0]);
    }

    /// Two rows' reports, printed back to back exactly as `llm_eval` prints them, must never
    /// let one row's header sit next to the other row's details.
    #[test]
    fn report_lines_do_not_bleed_into_the_next_row() {
        let res_a = Resolution {
            source: "tag_map",
            raw_tag: "us-gaap:Revenues".to_string(),
            raw_match: String::new(),
            final_tag: "us-gaap:Revenues".to_string(),
            reason: String::new(),
            candidates: String::new(),
        };
        let res_b = Resolution {
            source: "llm",
            raw_tag: "us-gaap:SegmentOperatingIncomeLoss".to_string(),
            raw_match: "exact".to_string(),
            final_tag: "us-gaap:SegmentOperatingIncomeLoss".to_string(),
            reason: "matches operating income directly".to_string(),
            candidates: "us-gaap:SegmentOperatingIncomeLoss".to_string(),
        };
        let lines_a = report_lines(111, "revenue", "a", &res_a, Some("us-gaap:Revenues"));
        let lines_b = report_lines(222, "operating_income", "b", &res_b, Some("us-gaap:SegmentOperatingIncomeLoss"));
        for l in &lines_a {
            assert_eq!(l.split_whitespace().next().unwrap(), "111", "{l}");
        }
        for l in &lines_b {
            assert_eq!(l.split_whitespace().next().unwrap(), "222", "{l}");
        }
        assert!(lines_a[0].contains("expected=us-gaap:Revenues"));
        assert!(lines_b[0].contains("expected=us-gaap:SegmentOperatingIncomeLoss"));
    }

    /// `ingest`'s LLM fan-out (`run_llm`) uses `parallel_map` with up to `llm_workers` threads
    /// pulling jobs off one shared queue. Checked per CLAUDE.md item 6, after a question of
    /// whether a parallel run could pair a response with the wrong (company, metric): varying
    /// per-item delays force genuine interleaving across workers, and every returned pair must
    /// still match the pure function applied to that same item.
    #[test]
    fn parallel_map_never_pairs_a_result_with_the_wrong_item() {
        let items: Vec<u64> = (0..200).collect();
        let out = parallel_map(items, 8, |&x| {
            std::thread::sleep(std::time::Duration::from_micros((x % 7) * 200));
            x * 2
        });
        assert_eq!(out.len(), 200);
        for (item, result) in &out {
            assert_eq!(*result, item * 2, "result {result} was paired with the wrong item {item}");
        }
        let mut seen: Vec<u64> = out.iter().map(|(item, _)| *item).collect();
        seen.sort();
        assert_eq!(seen, (0..200).collect::<Vec<_>>(), "every item must appear exactly once, none dropped or duplicated");
    }
}
