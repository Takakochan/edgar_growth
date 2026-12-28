//! XBRL instance document parsing, for the one case companyfacts itself leaves out: a
//! just-filed annual report whose figures haven't yet reached SEC's bulk companyfacts feed
//! (see CLAUDE.md item 6; TSM's FY2025 20-F is the known case). Facts are read straight off
//! the instance document and merged into a `CompanyFacts` so the rest of the pipeline (unit
//! selection, split detection, priority merge) treats them exactly like any other fact.
//!
//! Namespace URIs decide the taxonomy, never prefixes: a real filing's context/unit elements
//! are often written without one (see the TSM fixture), and a schema's year can change the
//! prefix bound to it even when the taxonomy itself (e.g. ifrs-full) hasn't.

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SEC_BASE: &str = "https://www.sec.gov/Archives/edgar/data";
/// Comfortably under the "fewer than 10 requests a second" limit asked for.
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(120);
/// TASKS.md R2: a filing SEC answered 404 for stays "known missing" this long before we ask
/// again — most are embargoed/never-public documents that won't appear later, but filings do
/// occasionally show up after a delay, so we don't skip them forever.
const KNOWN_MISSING_DAYS: i64 = 30;

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedFact {
    pub taxonomy: String,
    pub tag: String,
    pub unit: String,
    pub start: Option<String>,
    pub end: String,
    pub val: f64,
}

struct Ctx {
    start: Option<String>,
    end: Option<String>,
    /// No segment/scenario: a company-wide value, not a breakdown.
    valid: bool,
}

fn taxonomy_of(uri: &str) -> Option<&'static str> {
    if uri.contains("/ifrs-full") {
        Some("ifrs-full")
    } else if uri.to_lowercase().contains("us-gaap") {
        Some("us-gaap")
    } else {
        None
    }
}

/// `iso4217:TWD` -> `TWD`; `shares` -> `shares` (the taxonomy year in the URI is irrelevant,
/// and these ids are stable identifiers, not full QNames needing namespace resolution).
fn measure_symbol(text: &str) -> String {
    text.rsplit(':').next().unwrap_or(text).to_string()
}

/// Parses an XBRL instance document into the subset of its facts that could be one of our
/// metrics: numeric, us-gaap or ifrs-full, a company-wide context (no segment/scenario), with
/// a resolvable unit. A (tag, context, unit) repeated with the same value — common in these
/// documents — is kept once.
pub fn parse(xml: &str) -> Vec<ParsedFact> {
    let mut reader = NsReader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();

    let mut contexts: HashMap<String, Ctx> = HashMap::new();
    let mut units: HashMap<String, String> = HashMap::new();
    let mut facts: Vec<ParsedFact> = Vec::new();
    let mut seen: HashSet<(String, String, String, String)> = HashSet::new();

    let mut stack: Vec<String> = Vec::new();
    let mut cur_ctx_id: Option<String> = None;
    let mut cur_ctx_start: Option<String> = None;
    let mut cur_ctx_end: Option<String> = None;
    let mut cur_ctx_valid = true;
    let mut cur_unit_id: Option<String> = None;
    let mut cur_measure: Option<String> = None;
    let mut cur_numer: Option<String> = None;
    let mut cur_denom: Option<String> = None;
    let mut cur_fact: Option<(String, String, Option<String>, Option<String>)> = None;
    let mut cur_text = String::new();

    loop {
        let (resolved, event) = match reader.read_resolved_event_into(&mut buf) {
            Ok(v) => v,
            Err(_) => break,
        };
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                let local = handle_open(
                    &e, resolved, &stack, &mut cur_ctx_id, &mut cur_ctx_start, &mut cur_ctx_end,
                    &mut cur_ctx_valid, &mut cur_unit_id, &mut cur_measure, &mut cur_numer, &mut cur_denom,
                    &mut cur_fact,
                );
                cur_text.clear();
                stack.push(local);
            }
            Event::Empty(e) => {
                // Self-closed elements never hold text or children in this document shape
                // (a fact needs text, so one here would be empty and skipped anyway); state
                // updates still apply, just with no matching End to push/pop for.
                handle_open(
                    &e, resolved, &stack, &mut cur_ctx_id, &mut cur_ctx_start, &mut cur_ctx_end,
                    &mut cur_ctx_valid, &mut cur_unit_id, &mut cur_measure, &mut cur_numer, &mut cur_denom,
                    &mut cur_fact,
                );
                cur_text.clear();
            }
            Event::Text(t) => {
                if let Ok(s) = quick_xml::escape::unescape(t.as_ref()) {
                    cur_text.push_str(&s);
                }
            }
            Event::End(_) => {
                let Some(local) = stack.pop() else { continue };
                let parent = stack.last().map(String::as_str).unwrap_or("");
                if stack.len() == 1 {
                    match local.as_str() {
                        "context" => {
                            if let Some(id) = cur_ctx_id.take() {
                                contexts.insert(
                                    id,
                                    Ctx { start: cur_ctx_start.take(), end: cur_ctx_end.take(), valid: cur_ctx_valid },
                                );
                            }
                            cur_ctx_valid = true;
                        }
                        "unit" => {
                            if let Some(id) = cur_unit_id.take() {
                                let measure = match (cur_numer.take(), cur_denom.take()) {
                                    (Some(n), Some(d)) => format!("{n}/{d}"),
                                    _ => cur_measure.take().unwrap_or_default(),
                                };
                                units.insert(id, measure);
                            }
                        }
                        _ => {
                            if let Some((tax, tag, ctx_ref, unit_ref)) = cur_fact.take() {
                                if tag == local {
                                    finalize_fact(&contexts, &units, &mut seen, &mut facts, tax, tag, ctx_ref, unit_ref, &cur_text);
                                }
                            }
                        }
                    }
                } else if parent == "period" {
                    match local.as_str() {
                        "instant" => cur_ctx_end = Some(cur_text.trim().to_string()),
                        "startDate" => cur_ctx_start = Some(cur_text.trim().to_string()),
                        "endDate" => cur_ctx_end = Some(cur_text.trim().to_string()),
                        _ => {}
                    }
                } else if parent == "unit" && local == "measure" {
                    cur_measure = Some(measure_symbol(cur_text.trim()));
                } else if parent == "unitNumerator" && local == "measure" {
                    cur_numer = Some(measure_symbol(cur_text.trim()));
                } else if parent == "unitDenominator" && local == "measure" {
                    cur_denom = Some(measure_symbol(cur_text.trim()));
                }
                cur_text.clear();
            }
            _ => {}
        }
        buf.clear();
    }
    facts
}

#[allow(clippy::too_many_arguments)]
fn handle_open(
    e: &quick_xml::events::BytesStart,
    resolved: ResolveResult,
    stack: &[String],
    cur_ctx_id: &mut Option<String>,
    cur_ctx_start: &mut Option<String>,
    cur_ctx_end: &mut Option<String>,
    cur_ctx_valid: &mut bool,
    cur_unit_id: &mut Option<String>,
    cur_measure: &mut Option<String>,
    cur_numer: &mut Option<String>,
    cur_denom: &mut Option<String>,
    cur_fact: &mut Option<(String, String, Option<String>, Option<String>)>,
) -> String {
    let local = e.local_name().as_ref().to_string();
    let parent = stack.last().map(String::as_str).unwrap_or("");
    let attr = |name: &str| -> Option<String> {
        e.attributes().flatten().find(|a| a.key.as_ref() == name).map(|a| a.value.as_ref().to_string())
    };
    if stack.is_empty() {
        // The root <xbrl> element itself — nothing to do; its children are the real top level.
    } else if stack.len() == 1 {
        match local.as_str() {
            "context" => {
                *cur_ctx_id = attr("id");
                *cur_ctx_start = None;
                *cur_ctx_end = None;
                *cur_ctx_valid = true;
            }
            "unit" => {
                *cur_unit_id = attr("id");
                *cur_measure = None;
                *cur_numer = None;
                *cur_denom = None;
            }
            "schemaRef" | "linkbaseRef" | "roleRef" | "arcroleRef" | "footnoteLink" => {}
            _ => {
                if let ResolveResult::Bound(ns) = resolved {
                    let uri = ns.as_ref();
                    if let Some(tax) = taxonomy_of(uri) {
                        *cur_fact = Some((tax.to_string(), local.clone(), attr("contextRef"), attr("unitRef")));
                    }
                }
            }
        }
    } else if parent == "entity" && local == "segment" {
        *cur_ctx_valid = false;
    } else if parent == "context" && local == "scenario" {
        *cur_ctx_valid = false;
    }
    local
}

#[allow(clippy::too_many_arguments)]
fn finalize_fact(
    contexts: &HashMap<String, Ctx>,
    units: &HashMap<String, String>,
    seen: &mut HashSet<(String, String, String, String)>,
    out: &mut Vec<ParsedFact>,
    taxonomy: String,
    tag: String,
    context_ref: Option<String>,
    unit_ref: Option<String>,
    text: &str,
) {
    let Some(context_ref) = context_ref else { return };
    let Some(ctx) = contexts.get(&context_ref) else { return };
    if !ctx.valid {
        return;
    }
    let Some(end) = &ctx.end else { return };
    let Some(unit_ref) = unit_ref else { return };
    let Some(unit) = units.get(&unit_ref) else { return };
    let key = (taxonomy.clone(), tag.clone(), context_ref, unit.clone());
    if !seen.insert(key) {
        return;
    }
    let Ok(val) = text.trim().replace(',', "").parse::<f64>() else { return };
    out.push(ParsedFact { taxonomy, tag, unit: unit.clone(), start: ctx.start.clone(), end: end.clone(), val });
}

fn cache_path(cache_dir: &Path, accn: &str) -> PathBuf {
    cache_dir.join(format!("{accn}.xml"))
}

/// Where a loaded instance document came from — used to report, at the end of `ingest`, how
/// many companies needed each path.
pub enum Loaded {
    Cached(String),
    Fetched(String),
    /// No cached copy, and either we're offline or the filing has no instance document (never
    /// fetched, so nothing to remember for next time).
    NotFound,
    /// SEC answered 404 for this filing within the last `KNOWN_MISSING_DAYS` days (recorded in
    /// `FailedCache`), so we didn't ask again this run.
    SkippedKnownMissing,
}

/// The instance document for one filing: from `cache_dir` if already saved there, else (if
/// `fetcher` is given, and the filing isn't recorded in `failed` as recently 404'd) fetched from
/// SEC and cached. The dev loop and tests always pass `fetcher = None` with `cache_dir` pointed
/// at `tests/fixtures/xbrl`, so they never reach SEC.
pub fn load(
    cik: u64,
    accn: &str,
    cache_dir: &Path,
    fetcher: Option<&Fetcher>,
    failed: &mut FailedCache,
    today: NaiveDate,
) -> Result<Loaded> {
    let path = cache_path(cache_dir, accn);
    if path.exists() {
        return Ok(Loaded::Cached(std::fs::read_to_string(&path).with_context(|| format!("{path:?}"))?));
    }
    if failed.is_known_missing(cik, accn, today) {
        return Ok(Loaded::SkippedKnownMissing);
    }
    let Some(fetcher) = fetcher else { return Ok(Loaded::NotFound) };
    match fetcher.fetch(cik, accn)? {
        FetchOutcome::Found(xml) => {
            std::fs::create_dir_all(cache_dir)?;
            std::fs::write(&path, &xml)?;
            failed.clear(cik, accn);
            Ok(Loaded::Fetched(xml))
        }
        FetchOutcome::NoInstanceDoc => Ok(Loaded::NotFound),
        FetchOutcome::NotPublished => {
            failed.record(cik, accn, today);
            Ok(Loaded::NotFound)
        }
    }
}

/// `data/xbrl_cache/failed.csv`: filings SEC answered 404 for, with the date we found that out,
/// so a stale, never-public filing isn't re-fetched every night (TASKS.md R2). Read once at the
/// start of `ingest` and saved once at the end — callers decide when `save` runs.
pub struct FailedCache {
    path: PathBuf,
    entries: HashMap<(u64, String), NaiveDate>,
    dirty: bool,
}

impl FailedCache {
    /// Reads `cache_dir/failed.csv` if it exists; an empty cache (nothing recorded yet, or the
    /// directory doesn't exist yet) is not an error.
    pub fn load(cache_dir: &Path) -> Result<Self> {
        let path = cache_dir.join("failed.csv");
        let mut entries = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines().skip(1) {
                let mut parts = line.splitn(3, ',');
                let (Some(cik), Some(accn), Some(date)) = (parts.next(), parts.next(), parts.next()) else { continue };
                let (Ok(cik), Ok(date)) = (cik.parse::<u64>(), NaiveDate::parse_from_str(date, "%Y-%m-%d")) else {
                    continue;
                };
                entries.insert((cik, accn.to_string()), date);
            }
        }
        Ok(FailedCache { path, entries, dirty: false })
    }

    pub fn is_known_missing(&self, cik: u64, accn: &str, today: NaiveDate) -> bool {
        self.entries.get(&(cik, accn.to_string())).is_some_and(|d| (today - *d).num_days() < KNOWN_MISSING_DAYS)
    }

    fn record(&mut self, cik: u64, accn: &str, today: NaiveDate) {
        if self.entries.insert((cik, accn.to_string()), today) != Some(today) {
            self.dirty = true;
        }
    }

    /// A filing that fetched fine is no longer "known missing" — drop it so a later 404 (e.g.
    /// SEC pulls a since-corrected filing) gets its own fresh 30-day window.
    fn clear(&mut self, cik: u64, accn: &str) {
        if self.entries.remove(&(cik, accn.to_string())).is_some() {
            self.dirty = true;
        }
    }

    /// Writes `failed.csv` back if anything changed since `load`; a no-op (and no directory
    /// creation) when nothing did.
    pub fn save(&self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = String::from("cik,accn,date\n");
        let mut rows: Vec<(&(u64, String), &NaiveDate)> = self.entries.iter().collect();
        rows.sort();
        for ((cik, accn), date) in rows {
            out.push_str(&format!("{cik},{accn},{date}\n"));
        }
        std::fs::write(&self.path, out).with_context(|| format!("{:?}", self.path))
    }
}

#[derive(Deserialize)]
struct IndexItem {
    name: String,
    #[serde(rename = "type", default)]
    kind: String,
}
#[derive(Deserialize)]
struct IndexDir {
    item: Vec<IndexItem>,
}
#[derive(Deserialize)]
struct IndexJson {
    directory: IndexDir,
}

/// A rate-limited HTTP client for SEC EDGAR, carrying the one required header (SEC rejects
/// requests without a real contact in User-Agent with a 403).
pub struct Fetcher {
    client: reqwest::blocking::Client,
    base: String,
    last_request: Mutex<Instant>,
}

/// Fails clearly if `SEC_USER_AGENT` is unset or blank, rather than letting SEC's 403 be the
/// first anyone hears of it (SEC requires a real contact in the User-Agent of every request).
fn require_user_agent(ua: &str) -> Result<()> {
    if ua.trim().is_empty() {
        bail!(
            "SEC_USER_AGENT is not set. SEC requires a real contact (e.g. \"Your Name contact@example.com\") \
             in the User-Agent of every request, or it answers 403. Set SEC_USER_AGENT, or pass \
             --xbrl-offline to skip fetching missing years from SEC entirely."
        );
    }
    Ok(())
}

impl Fetcher {
    /// Reads `SEC_USER_AGENT`; see `require_user_agent` for what happens if it's missing.
    pub fn new() -> Result<Self> {
        let ua = std::env::var("SEC_USER_AGENT").unwrap_or_default();
        require_user_agent(&ua)?;
        Self::build(SEC_BASE, &ua)
    }

    fn build(base: &str, user_agent: &str) -> Result<Self> {
        let client = reqwest::blocking::Client::builder().user_agent(user_agent).build()?;
        Ok(Fetcher { client, base: base.to_string(), last_request: Mutex::new(Instant::now() - MIN_REQUEST_INTERVAL) })
    }

    /// Sleeps if needed so requests stay under 10/second, shared across every call this
    /// `Fetcher` makes (a filing needs two: its file index, then the instance document).
    fn throttle(&self) {
        let mut last = self.last_request.lock().unwrap();
        let wait = MIN_REQUEST_INTERVAL.saturating_sub(last.elapsed());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        *last = Instant::now();
    }

    fn get(&self, url: &str) -> reqwest::Result<reqwest::blocking::Response> {
        self.throttle();
        self.client.get(url).send()
    }

    /// Finds and downloads the filing's primary XBRL instance document (`*_htm.xml`, or
    /// `EX-101.INS` in older filings) from SEC's per-filing file index. A 404 on either request
    /// — the filing isn't public, e.g. not yet indexed or embargoed — is reported as
    /// `NotPublished` rather than an error, so the caller can remember it (`FailedCache`)
    /// instead of treating it like a transient failure worth retrying every run.
    fn fetch(&self, cik: u64, accn: &str) -> Result<FetchOutcome> {
        let nodash = accn.replace('-', "");
        let base = format!("{}/{cik}/{nodash}", self.base);
        let resp = self.get(&format!("{base}/index.json"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(FetchOutcome::NotPublished);
        }
        let idx: IndexJson = resp.error_for_status()?.json().context("parse index.json")?;
        let name = idx
            .directory
            .item
            .iter()
            .find(|i| i.name.ends_with("_htm.xml"))
            .or_else(|| idx.directory.item.iter().find(|i| i.kind == "EX-101.INS"))
            .map(|i| i.name.clone());
        let Some(name) = name else { return Ok(FetchOutcome::NoInstanceDoc) };
        let resp = self.get(&format!("{base}/{name}"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(FetchOutcome::NotPublished);
        }
        let xml = resp.error_for_status()?.text()?;
        Ok(FetchOutcome::Found(xml))
    }
}

/// What asking SEC for one filing's instance document came back with.
enum FetchOutcome {
    Found(String),
    /// The filing's index has no XBRL instance document listed at all (not a 404 — the filing
    /// itself exists, it just predates XBRL or omits one).
    NoInstanceDoc,
    /// SEC answered 404: the filing isn't public (yet, or at all).
    NotPublished,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(body: &str) -> String {
        format!(
            r#"<?xml version="1.0"?>
<xbrl xmlns="http://www.xbrl.org/2003/instance"
      xmlns:ifrs-full="https://xbrl.ifrs.org/taxonomy/2025-03-27/ifrs-full"
      xmlns:iso4217="http://www.xbrl.org/2003/iso4217"
      xmlns:xbrldi="http://xbrl.org/2006/xbrldi"
      xmlns:dei="http://xbrl.sec.gov/dei/2025">
{body}
</xbrl>"#
        )
    }

    #[test]
    fn plain_context_and_unit_with_unprefixed_period() {
        let xml = doc(
            r#"
<context id="c-1"><entity><identifier scheme="x">1</identifier></entity>
  <period><startDate>2025-01-01</startDate><endDate>2025-12-31</endDate></period></context>
<unit id="twd"><measure>iso4217:TWD</measure></unit>
<ifrs-full:RevenueFromContractsWithCustomers contextRef="c-1" unitRef="twd">3809054300000</ifrs-full:RevenueFromContractsWithCustomers>
"#,
        );
        let got = parse(&xml);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].taxonomy, "ifrs-full");
        assert_eq!(got[0].tag, "RevenueFromContractsWithCustomers");
        assert_eq!(got[0].unit, "TWD");
        assert_eq!(got[0].start.as_deref(), Some("2025-01-01"));
        assert_eq!(got[0].end, "2025-12-31");
        assert_eq!(got[0].val, 3809054300000.0);
    }

    #[test]
    fn segment_context_is_discarded() {
        let xml = doc(
            r#"
<context id="c-seg"><entity><identifier scheme="x">1</identifier>
    <segment><xbrldi:explicitMember dimension="ifrs-full:ClassesOfShareCapitalAxis">x:ADSMember</xbrldi:explicitMember></segment>
  </entity>
  <period><startDate>2025-01-01</startDate><endDate>2025-12-31</endDate></period></context>
<unit id="twd"><measure>iso4217:TWD</measure></unit>
<ifrs-full:RevenueFromContractsWithCustomers contextRef="c-seg" unitRef="twd">121423500000</ifrs-full:RevenueFromContractsWithCustomers>
"#,
        );
        assert!(parse(&xml).is_empty());
    }

    #[test]
    fn duplicate_tag_context_unit_collapses_to_one() {
        let xml = doc(
            r#"
<context id="c-1"><entity><identifier scheme="x">1</identifier></entity>
  <period><startDate>2025-01-01</startDate><endDate>2025-12-31</endDate></period></context>
<unit id="twd"><measure>iso4217:TWD</measure></unit>
<ifrs-full:RevenueFromContractsWithCustomers contextRef="c-1" unitRef="twd">3809054300000</ifrs-full:RevenueFromContractsWithCustomers>
<ifrs-full:RevenueFromContractsWithCustomers contextRef="c-1" unitRef="twd">3809054300000</ifrs-full:RevenueFromContractsWithCustomers>
"#,
        );
        assert_eq!(parse(&xml).len(), 1);
    }

    #[test]
    fn instant_context_and_per_share_divide_unit() {
        let xml = doc(
            r#"
<context id="c-3"><entity><identifier scheme="x">1</identifier></entity>
  <period><instant>2025-12-31</instant></period></context>
<unit id="twdPerShare"><divide>
    <unitNumerator><measure>iso4217:TWD</measure></unitNumerator>
    <unitDenominator><measure>shares</measure></unitDenominator>
  </divide></unit>
<ifrs-full:BasicEarningsLossPerShare contextRef="c-3" unitRef="twdPerShare">44.68</ifrs-full:BasicEarningsLossPerShare>
"#,
        );
        let got = parse(&xml);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].unit, "TWD/shares");
        assert_eq!(got[0].start, None);
        assert_eq!(got[0].end, "2025-12-31");
    }

    #[test]
    fn dei_and_non_numeric_facts_are_ignored() {
        let xml = doc(
            r#"
<context id="c-1"><entity><identifier scheme="x">1</identifier></entity>
  <period><startDate>2025-01-01</startDate><endDate>2025-12-31</endDate></period></context>
<dei:EntityRegistrantName contextRef="c-1">TSMC</dei:EntityRegistrantName>
"#,
        );
        assert!(parse(&xml).is_empty());
    }

    #[test]
    fn real_tsm_fixture_has_fy2025_revenue() {
        let xml = std::fs::read_to_string("tests/fixtures/xbrl/0001628280-26-025362.xml").unwrap();
        let got = parse(&xml);
        let rev = got
            .iter()
            .find(|f| f.tag == "RevenueFromContractsWithCustomers" && f.unit == "TWD" && f.end == "2025-12-31")
            .expect("FY2025 TWD revenue");
        assert!((rev.val - 3_809_054_300_000.0).abs() < 1.0);
    }

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("edgar_xbrl_test_{name}_{}", std::process::id()))
    }

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 6, 15).unwrap()
    }

    #[test]
    fn load_reads_cache_without_touching_network() {
        let dir = test_dir("cache");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0001-25-000001.xml"), "<xbrl/>").unwrap();
        let mut failed = FailedCache::load(&dir).unwrap();
        let got = load(1, "0001-25-000001", &dir, None, &mut failed, today()).unwrap();
        assert!(matches!(got, Loaded::Cached(ref s) if s == "<xbrl/>"));
        let miss = load(1, "0001-25-999999", &dir, None, &mut failed, today()).unwrap();
        assert!(matches!(miss, Loaded::NotFound));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// TASKS.md R2: once a filing is recorded as 404'd, `load` must not need a `Fetcher` at all
    /// to decide to skip it — proof that the skip happens before any network attempt, not just
    /// that a particular mock fetcher went unused.
    #[test]
    fn load_skips_a_known_missing_filing_without_a_fetcher() {
        let dir = test_dir("known_missing");
        let mut failed = FailedCache::load(&dir).unwrap();
        failed.record(1, "0001-25-000002", today());

        let got = load(1, "0001-25-000002", &dir, None, &mut failed, today()).unwrap();
        assert!(matches!(got, Loaded::SkippedKnownMissing));
    }

    /// After `KNOWN_MISSING_DAYS`, a known-missing filing is fair game again — here that falls
    /// through to the ordinary "no fetcher" path rather than `SkippedKnownMissing`, which is
    /// exactly the proof that the 30-day window, not the record itself, controls the skip.
    #[test]
    fn load_retries_a_known_missing_filing_after_30_days() {
        let dir = test_dir("retry_after_30_days");
        let mut failed = FailedCache::load(&dir).unwrap();
        failed.record(1, "0001-25-000003", today());

        let still_within = today() + chrono::Duration::days(29);
        assert!(matches!(load(1, "0001-25-000003", &dir, None, &mut failed, still_within).unwrap(), Loaded::SkippedKnownMissing));

        let past_window = today() + chrono::Duration::days(30);
        assert!(matches!(load(1, "0001-25-000003", &dir, None, &mut failed, past_window).unwrap(), Loaded::NotFound));
    }

    #[test]
    fn failed_cache_round_trips_through_save_and_load() {
        let dir = test_dir("round_trip");
        std::fs::create_dir_all(&dir).unwrap();
        let mut failed = FailedCache::load(&dir).unwrap();
        failed.record(320193, "0000320193-26-000001", today());
        failed.record(789019, "0000789019-26-000002", today());
        failed.save().unwrap();

        let reloaded = FailedCache::load(&dir).unwrap();
        assert!(reloaded.is_known_missing(320193, "0000320193-26-000001", today()));
        assert!(reloaded.is_known_missing(789019, "0000789019-26-000002", today()));
        assert!(!reloaded.is_known_missing(999999, "0000999999-26-000003", today()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `save` with nothing recorded (or nothing changed since `load`) must not create the cache
    /// directory — ingest runs that never hit a 404 shouldn't leave a stray `failed.csv` around.
    #[test]
    fn failed_cache_save_is_a_noop_when_nothing_changed() {
        let dir = test_dir("noop_save");
        let failed = FailedCache::load(&dir).unwrap();
        failed.save().unwrap();
        assert!(!dir.exists());
    }

    /// A filing that fetches fine, more than 30 days after a previous 404, is no longer "known
    /// missing" afterwards — `load` must clear the stale record on a successful fetch, not just
    /// leave it to expire on its own.
    #[test]
    fn load_clears_a_known_missing_record_once_the_filing_fetches_fine() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).unwrap();
                let body = r#"{"directory":{"item":[{"name":"doc_htm.xml","type":"EX-101.INS"}]}}"#;
                stream
                    .write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
                    .unwrap();
            }
        });

        let fetcher = Fetcher::build(&format!("http://{addr}"), "edgar_growth-test (contact@example.invalid)").unwrap();
        let dir = test_dir("clears_after_success");
        let mut failed = FailedCache::load(&dir).unwrap();
        failed.record(1, "0001-25-000004", today());

        let past_window = today() + chrono::Duration::days(30);
        let got = load(1, "0001-25-000004", &dir, Some(&fetcher), &mut failed, past_window).unwrap();
        assert!(matches!(got, Loaded::Fetched(_)));
        assert!(!failed.is_known_missing(1, "0001-25-000004", past_window));

        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The actual "fake fetch" SEC never sees: a local server answering 404 for the filing
    /// index, proving `Fetcher::fetch` reports that as `NotPublished` rather than an error —
    /// the distinction `load` relies on to decide what goes into `failed.csv`.
    #[test]
    fn fetch_reports_404_as_not_published_not_an_error() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).unwrap();
            stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });

        let fetcher = Fetcher::build(&format!("http://{addr}"), "edgar_growth-test (contact@example.invalid)").unwrap();
        let outcome = fetcher.fetch(1, "0001-25-000005").unwrap();
        assert!(matches!(outcome, FetchOutcome::NotPublished));
        let _ = handle.join();
    }

    /// End-to-end against the same fake 404 server: `load` must both report `NotFound` (nothing
    /// to merge) *and* leave the filing recorded in `FailedCache`, so the next run's `load` call
    /// skips it without asking SEC again (checked by `load_skips_a_known_missing_filing_without_a_fetcher`).
    #[test]
    fn load_records_a_404_into_the_failed_cache() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).unwrap();
            stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });

        let fetcher = Fetcher::build(&format!("http://{addr}"), "edgar_growth-test (contact@example.invalid)").unwrap();
        let dir = test_dir("records_404");
        let mut failed = FailedCache::load(&dir).unwrap();
        let got = load(1, "0001-25-000006", &dir, Some(&fetcher), &mut failed, today()).unwrap();
        assert!(matches!(got, Loaded::NotFound));
        assert!(failed.is_known_missing(1, "0001-25-000006", today()));
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every request SEC sees must carry the configured User-Agent — checked here against a
    /// throwaway local server, not sec.gov, so the test needs no network and no real contact.
    #[test]
    fn fetcher_sends_the_configured_user_agent() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
            request
        });

        let fetcher = Fetcher::build(&format!("http://{addr}"), "edgar_growth-test (contact@example.invalid)").unwrap();
        let resp = fetcher.get(&format!("http://{addr}/ping")).unwrap();
        assert!(resp.status().is_success());

        let request = handle.join().unwrap();
        assert!(
            request.to_lowercase().contains("user-agent: edgar_growth-test (contact@example.invalid)"),
            "request had no matching User-Agent header: {request}"
        );
    }

    /// `new()` reads `SEC_USER_AGENT` itself, which isn't safe to set from a parallel test
    /// binary (`std::env::set_var` races other tests) — so this checks the same validation
    /// `new()` calls, directly, with the value as a plain argument instead.
    #[test]
    fn blank_user_agent_is_rejected_before_any_request() {
        assert!(require_user_agent("").is_err());
        assert!(require_user_agent("   ").is_err());
        assert!(require_user_agent("edgar_growth contact@example.com").is_ok());
    }
}
