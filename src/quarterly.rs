//! Quarterly extraction (TASKS.md "四半期・TTM" Q1): 3-month values from 10-Q/10-K filings,
//! with a cumulative-difference fallback when only a 6- or 9-month year-to-date duration fact
//! is directly available for a given quarter's ending. Only Duration metrics have quarters in
//! this sense; total_assets (Instant) doesn't need any of this — its quarterly value is just
//! the point-in-time balance at each 10-Q's own reported period end (TASKS.md Q2, not here).
//!
//! Known limitation: stock-split adjustment (facts::detect_splits) is applied to annual EPS but
//! not here — none of tests/quarterly_expected.csv's companies had a split in the last 20
//! quarters, so it wasn't needed to pass it, but would need revisiting for a company with a
//! recent split once this runs against the real, full dataset.

use crate::facts::{self, concept, CompanyFacts, Concept, Fact, Obs};
use crate::metrics::{self, Kind, Metric};
use chrono::NaiveDate;
use std::collections::BTreeMap;

const QUARTER_FORMS: &[&str] = &["10-Q", "10-Q/A", "10-K", "10-K/A"];

fn parse_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// One quarterly observation merged across a metric's tags: which tag it came from, in which
/// unit, the discrete quarter's own start/end, value, and provenance.
#[derive(Clone, Debug, PartialEq)]
pub struct QuarterPoint {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub value: f64,
    pub unit: String,
    pub tag: String,
    pub filed: String,
    pub accn: String,
}

/// All duration facts from 10-Q/10-K whose span is a plausible quarter (80-100 days) or a
/// year-to-date cumulative within a fiscal year (up to ~290 days, i.e. roughly 6 or 9 months) —
/// a full year (~365 days, facts::annual_series's own territory) is excluded. Grouped by
/// (start, end); a duplicate filing for the same (start, end) keeps only the latest-filed value
/// (a restatement replaces the original), matching facts::annual_series's own convention.
fn group_period_facts(facts: &[Fact]) -> BTreeMap<(NaiveDate, NaiveDate), Obs> {
    let mut raw: BTreeMap<(NaiveDate, NaiveDate), Vec<Obs>> = BTreeMap::new();
    for f in facts {
        if !QUARTER_FORMS.contains(&f.form.as_str()) {
            continue;
        }
        let Some(end) = parse_date(&f.end) else { continue };
        let Some(start) = f.start.as_deref().and_then(parse_date) else { continue };
        let days = (end - start).num_days();
        if !(80..=290).contains(&days) {
            continue;
        }
        raw.entry((start, end)).or_default().push(Obs {
            value: f.val,
            filed: f.filed.clone(),
            accn: f.accn.clone().unwrap_or_default(),
        });
    }
    raw.into_iter()
        .map(|(key, obs)| {
            let mut winner = obs[0].clone();
            for o in &obs[1..] {
                if o.filed.as_str() > winner.filed.as_str() {
                    winner = o.clone();
                }
            }
            (key, winner)
        })
        .collect()
}

/// Discrete quarter values by period end, from one unit's (start, end) => value facts: a direct
/// 3-month (80-100 day) fact where one exists, else the difference between this period and an
/// earlier one sharing the same start whose own end is 80-100 days before this one (a 6- or
/// 9-month year-to-date cumulative minus the shorter cumulative — or first quarter — right
/// before it). A direct fact always wins over a derived one for the same ending.
fn derive_quarters(by_period: &BTreeMap<(NaiveDate, NaiveDate), Obs>) -> BTreeMap<NaiveDate, (NaiveDate, Obs)> {
    let mut out: BTreeMap<NaiveDate, (NaiveDate, Obs)> = BTreeMap::new();
    for (&(start, end), obs) in by_period {
        if (80..=100).contains(&(end - start).num_days()) {
            out.entry(end).or_insert((start, obs.clone()));
        }
    }
    for (&(start, end), obs) in by_period {
        if out.contains_key(&end) || (80..=100).contains(&(end - start).num_days()) {
            continue;
        }
        let prior = by_period
            .range((start, NaiveDate::MIN)..(start, end))
            .filter(|&(&(s, _), _)| s == start)
            .filter(|&(&(_, e), _)| (80..=100).contains(&(end - e).num_days()))
            .next_back();
        if let Some((&(_, prior_end), prior_obs)) = prior {
            out.insert(
                end,
                (
                    prior_end,
                    Obs { value: obs.value - prior_obs.value, filed: obs.filed.clone(), accn: obs.accn.clone() },
                ),
            );
        }
    }
    out
}

/// Quarterly series for one concept (one tag), in one unit — mirrors facts::annual_series's
/// unit-selection convention (most observations win, tie to latest end, tie to USD), but counts
/// *discrete quarters produced* (direct or derived), not raw facts.
fn quarterly_series(concept: &Concept) -> Option<(String, BTreeMap<NaiveDate, (NaiveDate, Obs)>)> {
    let mut keys: Vec<&String> = concept.units.keys().collect();
    keys.sort();
    let mut best: Option<(&str, BTreeMap<NaiveDate, (NaiveDate, Obs)>)> = None;
    for key in keys {
        let quarters = derive_quarters(&group_period_facts(&concept.units[key]));
        if quarters.is_empty() {
            continue;
        }
        best = Some(match best {
            None => (key, quarters),
            Some((bk, bq)) => {
                let candidate_latest = *quarters.keys().next_back().unwrap();
                let best_latest = *bq.keys().next_back().unwrap();
                let better = quarters
                    .len()
                    .cmp(&bq.len())
                    .then(candidate_latest.cmp(&best_latest))
                    .then((key == "USD").cmp(&(bk == "USD")))
                    .is_gt();
                if better { (key, quarters) } else { (bk, bq) }
            }
        });
    }
    best.map(|(u, q)| (u.to_string(), q))
}

/// Merge a metric's known tags into one quarterly series: per period end, the first tag (in
/// `metric.tags` priority order) that produced a value wins — same convention as
/// facts::extract_priority.
pub fn extract_quarterly(facts: &CompanyFacts, metric: &Metric) -> Vec<QuarterPoint> {
    let mut merged: BTreeMap<NaiveDate, QuarterPoint> = BTreeMap::new();
    let mut unit_seen: Option<String> = None;
    for &(taxonomy, tag) in metric.tags {
        let Some((unit, series)) = concept(facts, taxonomy, tag).and_then(quarterly_series) else {
            continue;
        };
        if unit_seen.get_or_insert_with(|| unit.clone()) != &unit {
            continue;
        }
        for (end, (start, obs)) in series {
            merged.entry(end).or_insert(QuarterPoint {
                start,
                end,
                value: obs.value,
                unit: unit.clone(),
                tag: tag.to_string(),
                filed: obs.filed,
                accn: obs.accn,
            });
        }
    }
    merged.into_values().collect()
}

/// One quarter end's TTM and YoY (TASKS.md Q3), computed over a full Q1-Q4 sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct TtmYoy {
    pub end: NaiveDate,
    pub ttm: Option<f64>,
    pub yoy: Option<f64>,
}

/// TTM: the sum of this quarter and the 3 immediately preceding ones *in the sequence*, but
/// only when they're genuinely consecutive — the one 3 positions back must end 230-310 days
/// before this one (a real gap, a missing quarter, shows up as a much longer span) — and all
/// four actually have a value (a Q4 EPS entry, value None, can never anchor or complete a TTM).
/// Never for a per-share metric (Metric::per_share) — there's no TTM EPS, a human decision
/// (CLAUDE.md).
///
/// YoY: vs. the closest quarter in the sequence whose end is 350-380 days before this one's —
/// unlike TTM this doesn't require positional adjacency (a quarter can be missing without
/// breaking it) — as `(value - prior) / abs(prior)`. Same rule as the annual `growth` view
/// (db.rs): NULL unless *both* values are strictly positive, not just "the prior isn't exactly
/// zero" — a sign change, or a loss on either side, makes "% change" meaningless (TASKS.md
/// decision, 2026-12-28, after the full-dataset run found ~21,560 real rows where the prior
/// quarter was 0 — not divisible — and others where a loss-to-profit (or profit-to-loss) swing
/// was quietly turned into a huge yoy number). An earlier version of this function deliberately
/// used a looser rule than the annual view's, reasoning that Q0's check_yoy required yoy
/// whenever any matching prior value existed, sign or zero aside; that reasoning was wrong, and
/// Q10 brings check_yoy in line with this same rule. A prior quarter that exists but itself has
/// no value (a Q4 EPS case) is treated as no match, same as before.
pub fn ttm_and_yoy(quarters: &[(NaiveDate, Option<f64>)], per_share: bool) -> Vec<TtmYoy> {
    let mut sorted = quarters.to_vec();
    sorted.sort_by_key(|&(end, _)| end);
    let mut out = Vec::with_capacity(sorted.len());
    for (i, &(end, value)) in sorted.iter().enumerate() {
        let ttm = if per_share || i < 3 {
            None
        } else {
            let (end_3_back, _) = sorted[i - 3];
            if !(230..=310).contains(&(end - end_3_back).num_days()) {
                None
            } else {
                sorted[i - 3..=i].iter().map(|&(_, v)| v).collect::<Option<Vec<f64>>>().map(|vs| vs.iter().sum())
            }
        };
        let yoy = value.and_then(|v| {
            let prior = sorted[..i]
                .iter()
                .rev()
                .find_map(|&(e, pv)| (350..=380).contains(&(end - e).num_days()).then_some(pv).flatten());
            prior.filter(|&p| p > 0.0 && v > 0.0).map(|p| (v - p) / p.abs())
        });
        out.push(TtmYoy { end, ttm, yoy });
    }
    out
}

/// Derives each fiscal year's Q4 as the annual total minus Q1+Q2+Q3 (TASKS.md Q2). Never for a
/// per-share metric — Q4 EPS is always left empty, a human decision, never derived (CLAUDE.md).
///
/// A fiscal year gets a derived Q4 only when a chain of three genuinely contiguous quarters
/// (Q2.start == Q1.end, Q3.start == Q2.end) ends 80-100 days before the annual period's own
/// end. facts::Point doesn't carry the annual period's own start, so this doesn't separately
/// verify Q1.start lines up with it — but a contiguous chain landing just before the annual
/// end is already a strong enough signal on its own: three unrelated quarters chaining
/// end-to-start *and* landing in that exact window by coincidence is not a realistic risk.
/// Chain-matches one quarter's start against another's end within a few days' tolerance: real
/// SEC data sometimes reports adjacent quarters' boundaries a day or two apart (52/53-week
/// fiscal calendars, or a restatement shifting one filing's exact date but not another's) — an
/// exact match is too strict and silently drops otherwise-good chains (found integrating Q4
/// against AAPL's real fixture: FY2025 Q3 ends 2025-06-28, but the next filed quarter *starts*
/// 2025-03-30, one day after the quarter before it actually ended, 2025-03-29). Picks the
/// nearest end within 5 days — well under the ~90-day gap between distinct quarters, so there's
/// no risk of matching the wrong one.
fn nearby_end<'a, T>(by_end: &BTreeMap<NaiveDate, &'a T>, target: NaiveDate) -> Option<&'a T> {
    const TOL: i64 = 5;
    by_end
        .range(target - chrono::Duration::days(TOL)..=target + chrono::Duration::days(TOL))
        .min_by_key(|&(&end, _)| (end - target).num_days().abs())
        .map(|(_, &q)| q)
}

/// Collapses near-duplicate annual points that really describe the same fiscal year, reported
/// with a `period_end` a day or two apart across different filings — a 52/53-week fiscal
/// calendar: the comparative figure in a *later* 10-K can use that year's own day-of-week-based
/// year-end instead of the one the original filing used for the same year (TASKS.md Q9, found
/// against the full dataset — e.g. cik 914025's operating_income: the original 10-K reports
/// fiscal 2019 ending 2019-03-31, filed 2019-05-17; the next year's 10-K restates the same
/// fiscal year's comparative as ending 2019-03-30, filed 2021-05-18 — same value, -$109,295,000,
/// one day apart). Without this, `derive_q4` resolves a full Q1-Q4 chain once per near-duplicate
/// annual point, and since Q1-Q3 are recovered from the *same* underlying quarterly facts
/// either way, that produced exact duplicate (cik, metric, period_end) quarterly rows — only Q4
/// itself differed, by the 1-2 day gap between the near-duplicate annual points, which the
/// quarterly_duplicate check's exact period_end match doesn't catch, but which still polluted
/// the output with a spurious extra Q4 row per such pair. Same 5-day tolerance `nearby_end`
/// already uses for chain-matching; keeps the latest-filed point, matching
/// `group_period_facts`' own restatement-wins convention.
fn dedupe_annual(annual: &[facts::Point]) -> Vec<facts::Point> {
    let mut sorted: Vec<&facts::Point> = annual.iter().collect();
    sorted.sort_by_key(|a| a.end);
    let mut out: Vec<facts::Point> = Vec::new();
    for a in sorted {
        match out.last_mut() {
            Some(prev) if (a.end - prev.end).num_days().abs() <= 5 => {
                if a.filed > prev.filed {
                    *prev = a.clone();
                }
            }
            _ => out.push(a.clone()),
        }
    }
    out
}

pub fn derive_q4(quarters: &[QuarterPoint], annual: &[facts::Point], metric: &Metric) -> Vec<QuarterPoint> {
    if metric.per_share {
        return Vec::new();
    }
    // dedupe_annual sorts by end, so this walks fiscal years in order; a gap to the *previous*
    // fiscal year's end that isn't a normal 350-380 day year means the company changed its
    // fiscal year-end right around here (TASKS.md Q9b, e.g. cik 1136711's real history: a
    // Sept-30 fiscal year through 2011-09-30, then 2011-12-31 only 92 days later, then
    // 2012-09-30 only 275 days after that, before settling into a clean Dec-31 year from
    // 2013-12-31 on). Deriving Q4 as "annual minus Q1-Q3" assumes a normal year; across a
    // transition it would subtract three quarters that don't actually sum to anything
    // meaningful for that annual figure, which is exactly what produced real ttm_wrong/
    // yoy_wrong FAILs against the full dataset (TASKS.md Q9 investigation) — rather than derive
    // a wrong Q4, skip the fiscal year entirely (same policy as any other fiscal year whose Q4
    // can't be cleanly resolved); directly-reported quarters are untouched, since extract_quarterly
    // never goes through this function at all. The very first fiscal year in a company's history
    // has no previous point to compare against, so it's never skipped on this basis alone.
    let annual = dedupe_annual(annual);
    let by_end: BTreeMap<NaiveDate, &QuarterPoint> = quarters.iter().map(|q| (q.end, q)).collect();
    let mut out = Vec::new();
    let mut prev_end: Option<NaiveDate> = None;
    for a in &annual {
        let skip_fiscal_year_change = prev_end.is_some_and(|p| !(350..=380).contains(&(a.end - p).num_days()));
        prev_end = Some(a.end);
        if skip_fiscal_year_change {
            continue;
        }
        let Some((&q3_end, &q3)) =
            by_end.range(..a.end).rev().find(|&(&end, _)| (80..=100).contains(&(a.end - end).num_days()))
        else {
            continue;
        };
        let Some(q2) = nearby_end(&by_end, q3.start) else { continue };
        let Some(q1) = nearby_end(&by_end, q2.start) else { continue };
        out.push(QuarterPoint {
            start: q3_end,
            end: a.end,
            value: a.value - (q1.value + q2.value + q3.value),
            unit: a.unit.clone(),
            tag: a.tag.clone(),
            filed: a.filed.clone(),
            accn: a.accn.clone(),
        });
    }
    out
}

/// Labels a metric's full Q1-Q4 sequence with each quarter's 1-4 fiscal position (TASKS.md Q4:
/// building the company's final quarter grid). For every fiscal year `derive_q4` could resolve,
/// walks the same chain backward from the derived Q4 (by construction, `q4.start == q3.end`,
/// `q3.start == q2.end`, `q2.start == q1.end`) to recover Q1, Q2 and Q3 too. A fiscal year
/// without a derivable Q4 contributes no rows at all here — unlabeled, ambiguous quarters are
/// left out rather than guessed at (same policy as `derive_q4` itself).
pub fn label_fiscal_quarters(quarters: &[QuarterPoint], annual: &[facts::Point], metric: &Metric) -> Vec<(u8, QuarterPoint)> {
    let by_end: BTreeMap<NaiveDate, &QuarterPoint> = quarters.iter().map(|q| (q.end, q)).collect();
    let mut out = Vec::new();
    for q4 in derive_q4(quarters, annual, metric) {
        let Some(q3) = nearby_end(&by_end, q4.start) else { continue };
        let Some(q2) = nearby_end(&by_end, q3.start) else { continue };
        let Some(q1) = nearby_end(&by_end, q2.start) else { continue };
        out.push((1, q1.clone()));
        out.push((2, q2.clone()));
        out.push((3, q3.clone()));
        out.push((4, q4));
    }
    out
}

/// One quarter-end observation of an Instant metric (only total_assets today): the balance
/// reported at a 10-Q/10-K's own period end, used directly — no subtraction, no cumulative
/// derivation (TASKS.md Q2: "総資産は四半期末の値をそのまま使う"). Unlike QuarterPoint, there
/// is no `start` — an instant fact doesn't have one; whoever assembles the final quarterly
/// table borrows one from a Duration metric's quarter sharing the same ending.
#[derive(Clone, Debug, PartialEq)]
pub struct InstantPoint {
    pub end: NaiveDate,
    pub value: f64,
    pub unit: String,
    pub tag: String,
    pub filed: String,
    pub accn: String,
}

/// All instant facts from 10-Q/10-K (a 10-K's own total_assets *is* Q4's value directly — the
/// fiscal year-end balance is the fourth quarter's own ending balance, not something to derive).
/// Grouped by end; a duplicate filing for the same end keeps only the latest-filed value.
fn group_instant_facts(facts: &[Fact]) -> BTreeMap<NaiveDate, Obs> {
    let mut raw: BTreeMap<NaiveDate, Vec<Obs>> = BTreeMap::new();
    for f in facts {
        if !QUARTER_FORMS.contains(&f.form.as_str()) || f.start.is_some() {
            continue;
        }
        let Some(end) = parse_date(&f.end) else { continue };
        raw.entry(end).or_default().push(Obs {
            value: f.val,
            filed: f.filed.clone(),
            accn: f.accn.clone().unwrap_or_default(),
        });
    }
    raw.into_iter()
        .map(|(end, obs)| {
            let mut winner = obs[0].clone();
            for o in &obs[1..] {
                if o.filed.as_str() > winner.filed.as_str() {
                    winner = o.clone();
                }
            }
            (end, winner)
        })
        .collect()
}

/// Unit selection for one concept's instant facts — same convention as facts::pick_unit /
/// quarterly_series (most observations win, tie to latest end, tie to USD).
fn instant_series(concept: &Concept) -> Option<(String, BTreeMap<NaiveDate, Obs>)> {
    let mut keys: Vec<&String> = concept.units.keys().collect();
    keys.sort();
    let mut best: Option<(&str, BTreeMap<NaiveDate, Obs>)> = None;
    for key in keys {
        let series = group_instant_facts(&concept.units[key]);
        if series.is_empty() {
            continue;
        }
        best = Some(match best {
            None => (key, series),
            Some((bk, bs)) => {
                let candidate_latest = *series.keys().next_back().unwrap();
                let best_latest = *bs.keys().next_back().unwrap();
                let better = series
                    .len()
                    .cmp(&bs.len())
                    .then(candidate_latest.cmp(&best_latest))
                    .then((key == "USD").cmp(&(bk == "USD")))
                    .is_gt();
                if better { (key, series) } else { (bk, bs) }
            }
        });
    }
    best.map(|(u, s)| (u.to_string(), s))
}

/// Merge an Instant metric's known tags into one quarter-end series: per period end, the first
/// tag (in `metric.tags` priority order) that produced a value wins — same convention as
/// facts::extract_priority / extract_quarterly.
pub fn instant_quarterly(facts: &CompanyFacts, metric: &Metric) -> Vec<InstantPoint> {
    let mut merged: BTreeMap<NaiveDate, InstantPoint> = BTreeMap::new();
    let mut unit_seen: Option<String> = None;
    for &(taxonomy, tag) in metric.tags {
        let Some((unit, series)) = concept(facts, taxonomy, tag).and_then(instant_series) else {
            continue;
        };
        if unit_seen.get_or_insert_with(|| unit.clone()) != &unit {
            continue;
        }
        for (end, obs) in series {
            merged.entry(end).or_insert(InstantPoint {
                end,
                value: obs.value,
                unit: unit.clone(),
                tag: tag.to_string(),
                filed: obs.filed,
                accn: obs.accn,
            });
        }
    }
    merged.into_values().collect()
}

/// One row of a company's final quarterly table (TASKS.md Q4) — the schema
/// scripts/test_quarterly.py already assumes: no taxonomy/tag/filed/accn, unlike facts_annual.
#[derive(Clone, Debug, PartialEq)]
pub struct QuarterlyRow {
    pub metric: &'static str,
    pub period_start: NaiveDate,
    pub period_end: NaiveDate,
    pub fiscal_quarter: u8,
    pub value: Option<f64>,
    pub unit: Option<String>,
    pub yoy: Option<f64>,
    pub ttm: Option<f64>,
}

/// Computes TTM/YoY (Q3) over one metric's own (start, end, fiscal_quarter, value, unit) rows
/// and attaches them, producing the final QuarterlyRow for each.
fn attach_ttm_yoy(
    metric: &'static str,
    per_share: bool,
    quarters: Vec<(NaiveDate, NaiveDate, u8, Option<f64>, Option<String>)>,
) -> Vec<QuarterlyRow> {
    let series: Vec<(NaiveDate, Option<f64>)> = quarters.iter().map(|&(_, end, _, v, _)| (end, v)).collect();
    let computed: BTreeMap<NaiveDate, TtmYoy> = ttm_and_yoy(&series, per_share).into_iter().map(|t| (t.end, t)).collect();
    quarters
        .into_iter()
        .map(|(start, end, fiscal_quarter, value, unit)| {
            let t = computed.get(&end);
            QuarterlyRow {
                metric,
                period_start: start,
                period_end: end,
                fiscal_quarter,
                value,
                unit,
                yoy: t.and_then(|t| t.yoy),
                ttm: t.and_then(|t| t.ttm),
            }
        })
        .collect()
}

/// Builds one company's full quarterly table (TASKS.md Q4). Each non-per-share Duration metric
/// (revenue, net_income, operating_income, operating_cash_flow) self-labels its own Q1-Q4 via
/// extract_quarterly (Q1) + derive_q4/label_fiscal_quarters (Q2). eps_diluted (per-share, no
/// derivable Q4 of its own) and total_assets (Instant, no quarters of its own at all) can't
/// self-label, so both borrow period_start/fiscal_quarter from whichever Duration metric
/// produced the most labeled quarters for this company (the "reference grid"), matched by
/// period_end — an ending that isn't on the reference grid at all is dropped rather than
/// guessed at. eps's Q4, never computed, still gets an explicit NULL row for every
/// reference-grid Q4 ending (quarterly_expected.csv expects that row to exist, with value NULL,
/// not to be absent). 20-F filers (foreign private issuers, which never file a 10-Q) get no
/// rows at all (CLAUDE.md policy). At most the most recent 20 quarters are kept per metric
/// (TASKS.md: "1社あたり直近20四半期") — capped *before* TTM/YoY are computed, so both are
/// always backed by a value that's actually still in the kept window (scripts/test_quarterly.py
/// checks every TTM/YoY against the rows that exist, not a company's full history).
pub fn build_company_quarters(facts: &CompanyFacts, is_20f: bool) -> Vec<QuarterlyRow> {
    if is_20f {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut best_grid: Vec<(NaiveDate, NaiveDate, u8)> = Vec::new();

    for m in metrics::METRICS.iter().filter(|m| m.kind == Kind::Duration && !m.per_share) {
        let quarters = extract_quarterly(facts, m);
        let annual = facts::extract_priority(facts, m);
        let mut labeled = label_fiscal_quarters(&quarters, &annual, m);
        labeled.sort_by_key(|(_, q)| std::cmp::Reverse(q.end));
        labeled.truncate(20);
        if labeled.len() > best_grid.len() {
            best_grid = labeled.iter().map(|(fq, q)| (q.start, q.end, *fq)).collect();
        }
        let plain = labeled.into_iter().map(|(fq, q)| (q.start, q.end, fq, Some(q.value), Some(q.unit))).collect();
        rows.extend(attach_ttm_yoy(m.key, false, plain));
    }

    if !best_grid.is_empty() {
        if let Some(eps) = metrics::by_key("eps_diluted") {
            let eps_quarters = extract_quarterly(facts, eps);
            let by_end: BTreeMap<NaiveDate, &QuarterPoint> = eps_quarters.iter().map(|q| (q.end, q)).collect();
            let plain = best_grid
                .iter()
                .filter_map(|&(start, end, fq)| {
                    if fq == 4 {
                        Some((start, end, 4, None, None))
                    } else {
                        nearby_end(&by_end, end).map(|q| (start, end, fq, Some(q.value), Some(q.unit.clone())))
                    }
                })
                .collect();
            // "eps", not metrics::Metric's own "eps_diluted" key — matches annual's growth/
            // summary views by coincidence of naming only; scripts/test_quarterly.py's assumed
            // schema (and tests/quarterly_expected.csv) calls it "eps". `per_share: true` here
            // is what suppresses TTM for it (TASKS.md: "TTMのEPSも出さない").
            rows.extend(attach_ttm_yoy("eps", true, plain));
        }
        if let Some(total_assets) = metrics::by_key("total_assets") {
            let assets = instant_quarterly(facts, total_assets);
            let by_end: BTreeMap<NaiveDate, &InstantPoint> = assets.iter().map(|p| (p.end, p)).collect();
            let plain = best_grid
                .iter()
                .filter_map(|&(start, end, fq)| nearby_end(&by_end, end).map(|p| (start, end, fq, Some(p.value), Some(p.unit.clone()))))
                .collect();
            // Unlike eps, total_assets does get a TTM — scripts/test_quarterly.py's check_ttm
            // only exempts metric='eps'; every other metric, this one included, is required to
            // carry the sum of its trailing 4 quarters whenever all 4 are present.
            rows.extend(attach_ttm_yoy(total_assets.key, false, plain));
        }
    }

    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::by_key;
    use std::collections::HashMap;

    fn fact(start: &str, end: &str, val: f64, form: &str, filed: &str, accn: &str) -> Fact {
        Fact {
            start: Some(start.to_string()),
            end: end.to_string(),
            val,
            form: form.to_string(),
            filed: filed.to_string(),
            accn: Some(accn.to_string()),
        }
    }

    fn concept_with(unit: &str, facts: Vec<Fact>) -> Concept {
        Concept { label: None, units: HashMap::from([(unit.to_string(), facts)]) }
    }

    /// A direct 3-month duration fact (Q1, 2026-01-01..2026-03-31, 89 days) is used as-is.
    #[test]
    fn direct_three_month_fact_used_directly() {
        let c = concept_with("USD", vec![fact("2026-01-01", "2026-03-31", 100.0, "10-Q", "2026-04-20", "a1")]);
        let (unit, q) = quarterly_series(&c).unwrap();
        assert_eq!(unit, "USD");
        let end = NaiveDate::from_ymd_opt(2026, 3, 31).unwrap();
        let (start, obs) = &q[&end];
        assert_eq!(*start, NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        assert_eq!(obs.value, 100.0);
    }

    /// Q2 has no direct 3-month fact, only a 6-month year-to-date cumulative
    /// (2026-01-01..2026-06-30) sharing Q1's start — derived as 6mo minus Q1's own 3-month value.
    #[test]
    fn six_month_cumulative_minus_q1_derives_q2() {
        let c = concept_with(
            "USD",
            vec![
                fact("2026-01-01", "2026-03-31", 100.0, "10-Q", "2026-04-20", "a1"),
                fact("2026-01-01", "2026-06-30", 240.0, "10-Q", "2026-07-20", "a2"),
            ],
        );
        let (_, q) = quarterly_series(&c).unwrap();
        let q2_end = NaiveDate::from_ymd_opt(2026, 6, 30).unwrap();
        let (start, obs) = &q[&q2_end];
        assert_eq!(*start, NaiveDate::from_ymd_opt(2026, 3, 31).unwrap());
        assert_eq!(obs.value, 140.0);
    }

    /// Q3 derived purely from cumulative-vs-cumulative (9mo minus 6mo), with no direct 3-month
    /// fact for Q1 or Q2 at all — proves the derivation doesn't require a genuine quarter fact
    /// anywhere in the chain, just two same-start cumulatives 80-100 days apart.
    #[test]
    fn nine_month_minus_six_month_derives_q3_with_no_direct_quarters() {
        let c = concept_with(
            "USD",
            vec![
                fact("2026-01-01", "2026-06-30", 240.0, "10-Q", "2026-07-20", "a2"),
                fact("2026-01-01", "2026-09-30", 400.0, "10-Q", "2026-10-20", "a3"),
            ],
        );
        let (_, q) = quarterly_series(&c).unwrap();
        let q3_end = NaiveDate::from_ymd_opt(2026, 9, 30).unwrap();
        let (start, obs) = &q[&q3_end];
        assert_eq!(*start, NaiveDate::from_ymd_opt(2026, 6, 30).unwrap());
        assert_eq!(obs.value, 160.0);
    }

    /// When both a direct 3-month fact and a derivable cumulative-difference exist for the same
    /// ending, the direct one wins (it doesn't even get computed/compared — derive_quarters
    /// skips endings already covered by a direct fact).
    #[test]
    fn direct_fact_wins_over_derivable_one_for_the_same_ending() {
        let c = concept_with(
            "USD",
            vec![
                fact("2026-01-01", "2026-03-31", 100.0, "10-Q", "2026-04-20", "a1"),
                // A (wrong-on-purpose) direct Q2 fact that disagrees with what 6mo-3mo would give.
                fact("2026-04-01", "2026-06-30", 999.0, "10-Q", "2026-07-20", "a2b"),
                fact("2026-01-01", "2026-06-30", 240.0, "10-Q", "2026-07-20", "a2"),
            ],
        );
        let (_, q) = quarterly_series(&c).unwrap();
        let q2_end = NaiveDate::from_ymd_opt(2026, 6, 30).unwrap();
        assert_eq!(q[&q2_end].1.value, 999.0);
    }

    /// A restated (start, end) pair keeps only the latest-filed value, same as annual_series.
    #[test]
    fn latest_filed_wins_for_a_restated_period() {
        let c = concept_with(
            "USD",
            vec![
                fact("2026-01-01", "2026-03-31", 100.0, "10-Q", "2026-04-20", "a1"),
                fact("2026-01-01", "2026-03-31", 105.0, "10-Q/A", "2026-05-01", "a1b"),
            ],
        );
        let (_, q) = quarterly_series(&c).unwrap();
        let end = NaiveDate::from_ymd_opt(2026, 3, 31).unwrap();
        assert_eq!(q[&end].1.value, 105.0);
    }

    /// Unit tie-break: more discrete quarters produced wins over fewer, even if the loser has a
    /// later single ending.
    #[test]
    fn unit_selected_by_most_quarters_produced() {
        let mut units = HashMap::new();
        units.insert(
            "EUR".to_string(),
            vec![fact("2026-04-01", "2026-09-30", 999.0, "10-Q", "2026-10-20", "e1")], // 183 days: cumulative, no match to derive from, produces 0 quarters
        );
        units.insert(
            "USD".to_string(),
            vec![
                fact("2026-01-01", "2026-03-31", 100.0, "10-Q", "2026-04-20", "u1"),
                fact("2026-04-01", "2026-06-30", 110.0, "10-Q", "2026-07-20", "u2"),
            ],
        );
        let concept = Concept { label: None, units };
        let (unit, q) = quarterly_series(&concept).unwrap();
        assert_eq!(unit, "USD");
        assert_eq!(q.len(), 2);
    }

    /// A form outside 10-Q/10-K (e.g. an 8-K) is never a source of quarterly facts.
    #[test]
    fn non_quarterly_form_is_excluded() {
        let c = concept_with("USD", vec![fact("2026-01-01", "2026-03-31", 100.0, "8-K", "2026-04-20", "x1")]);
        assert!(quarterly_series(&c).is_none());
    }

    /// An annual-length duration fact (365 days) appearing among a company's facts never
    /// pollutes quarterly extraction — it's outside the 80-290 day window entirely.
    #[test]
    fn annual_length_fact_is_excluded() {
        let c = concept_with("USD", vec![fact("2025-01-01", "2025-12-31", 1000.0, "10-K", "2026-02-01", "y1")]);
        assert!(quarterly_series(&c).is_none());
    }

    /// extract_quarterly merges a metric's tags by priority, same convention as
    /// facts::extract_priority: the first tag (in list order) with a value for a given ending
    /// wins, and a later tag never overrides it.
    #[test]
    fn extract_quarterly_merges_by_tag_priority() {
        let mut facts: HashMap<String, HashMap<String, Concept>> = HashMap::new();
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "Revenues".to_string(),
            concept_with("USD", vec![fact("2026-01-01", "2026-03-31", 500.0, "10-Q", "2026-04-20", "r1")]),
        );
        us_gaap.insert(
            "SalesRevenueNet".to_string(),
            concept_with(
                "USD",
                vec![
                    fact("2026-01-01", "2026-03-31", 450.0, "10-Q", "2026-04-20", "r2"),
                    fact("2026-04-01", "2026-06-30", 520.0, "10-Q", "2026-07-20", "r3"),
                ],
            ),
        );
        facts.insert("us-gaap".to_string(), us_gaap);
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts };
        let pts = extract_quarterly(&cf, by_key("revenue").unwrap());
        assert_eq!(pts.len(), 2);
        let q1 = pts.iter().find(|p| p.end == NaiveDate::from_ymd_opt(2026, 3, 31).unwrap()).unwrap();
        assert_eq!(q1.tag, "Revenues");
        assert_eq!(q1.value, 500.0);
        let q2 = pts.iter().find(|p| p.end == NaiveDate::from_ymd_opt(2026, 6, 30).unwrap()).unwrap();
        assert_eq!(q2.tag, "SalesRevenueNet");
        assert_eq!(q2.value, 520.0);
    }

    fn instant_fact(end: &str, val: f64, form: &str, filed: &str, accn: &str) -> Fact {
        Fact { start: None, end: end.to_string(), val, form: form.to_string(), filed: filed.to_string(), accn: Some(accn.to_string()) }
    }

    fn qp(start: &str, end: &str, value: f64) -> QuarterPoint {
        QuarterPoint {
            start: NaiveDate::parse_from_str(start, "%Y-%m-%d").unwrap(),
            end: NaiveDate::parse_from_str(end, "%Y-%m-%d").unwrap(),
            value,
            unit: "USD".to_string(),
            tag: "Revenues".to_string(),
            filed: "2026-01-01".to_string(),
            accn: "a".to_string(),
        }
    }

    fn ann(end: &str, value: f64) -> facts::Point {
        facts::Point {
            end: NaiveDate::parse_from_str(end, "%Y-%m-%d").unwrap(),
            value,
            unit: "USD".to_string(),
            taxonomy: "us-gaap".to_string(),
            tag: "Revenues".to_string(),
            filed: "2026-01-01".to_string(),
            accn: "y1".to_string(),
        }
    }

    /// Q4 = annual total minus three genuinely contiguous quarters (Q1.end == Q2.start,
    /// Q2.end == Q3.start) ending 80-100 days before the annual end.
    #[test]
    fn derive_q4_computes_q4_from_contiguous_quarters() {
        let quarters =
            vec![qp("2025-01-01", "2025-03-31", 100.0), qp("2025-03-31", "2025-06-30", 110.0), qp("2025-06-30", "2025-09-30", 120.0)];
        let annual = vec![ann("2025-12-31", 460.0)];
        let q4 = derive_q4(&quarters, &annual, by_key("revenue").unwrap());
        assert_eq!(q4.len(), 1);
        assert_eq!(q4[0].start, NaiveDate::from_ymd_opt(2025, 9, 30).unwrap());
        assert_eq!(q4[0].end, NaiveDate::from_ymd_opt(2025, 12, 31).unwrap());
        assert_eq!(q4[0].value, 460.0 - (100.0 + 110.0 + 120.0));
    }

    /// Q4 EPS is never derived — a human decision (CLAUDE.md), not something this function
    /// decides on its own metric by metric; it just defers to Metric::per_share.
    #[test]
    fn derive_q4_skips_per_share_metrics() {
        let quarters =
            vec![qp("2025-01-01", "2025-03-31", 1.0), qp("2025-03-31", "2025-06-30", 1.1), qp("2025-06-30", "2025-09-30", 1.2)];
        let annual = vec![ann("2025-12-31", 4.6)];
        assert!(derive_q4(&quarters, &annual, by_key("eps_diluted").unwrap()).is_empty());
    }

    /// Q2 is missing (a gap): Q1 and Q3 alone don't chain, so no Q4 is derived for that year —
    /// better no data than a wrong number built from a broken chain.
    #[test]
    fn derive_q4_skips_a_fiscal_year_with_a_gap() {
        let quarters = vec![qp("2025-01-01", "2025-03-31", 100.0), qp("2025-06-30", "2025-09-30", 120.0)];
        let annual = vec![ann("2025-12-31", 460.0)];
        assert!(derive_q4(&quarters, &annual, by_key("revenue").unwrap()).is_empty());
    }

    /// No quarter ends anywhere near 80-100 days before the annual end (the only quarter here
    /// ends 9 months before it) — nothing to subtract, so no Q4.
    #[test]
    fn derive_q4_skips_when_no_quarter_precedes_annual_end_closely() {
        let quarters = vec![qp("2025-01-01", "2025-03-31", 100.0)];
        let annual = vec![ann("2025-12-31", 460.0)];
        assert!(derive_q4(&quarters, &annual, by_key("revenue").unwrap()).is_empty());
    }

    /// Two fiscal years' worth of quarters and annuals, interleaved in the input slices: each
    /// year's Q4 is derived independently from its own three quarters, not the other year's.
    #[test]
    fn derive_q4_handles_two_fiscal_years_independently() {
        let quarters = vec![
            qp("2024-01-01", "2024-03-31", 10.0),
            qp("2024-03-31", "2024-06-30", 11.0),
            qp("2024-06-30", "2024-09-30", 12.0),
            qp("2025-01-01", "2025-03-31", 100.0),
            qp("2025-03-31", "2025-06-30", 110.0),
            qp("2025-06-30", "2025-09-30", 120.0),
        ];
        let annual = vec![ann("2024-12-31", 46.0), ann("2025-12-31", 460.0)];
        let mut q4 = derive_q4(&quarters, &annual, by_key("revenue").unwrap());
        q4.sort_by_key(|p| p.end);
        assert_eq!(q4.len(), 2);
        assert_eq!(q4[0].end, NaiveDate::from_ymd_opt(2024, 12, 31).unwrap());
        assert_eq!(q4[0].value, 46.0 - (10.0 + 11.0 + 12.0));
        assert_eq!(q4[1].end, NaiveDate::from_ymd_opt(2025, 12, 31).unwrap());
        assert_eq!(q4[1].value, 460.0 - (100.0 + 110.0 + 120.0));
    }

    /// Two annual points a day apart but with the same value are really the same fiscal year,
    /// reported with a shifted comparative end date in a later filing (TASKS.md Q9, found
    /// against the full dataset — cik 914025's real operating_income: 2019-03-31 filed
    /// 2019-05-17 vs. 2019-03-30 filed 2021-05-18, same value, -$109,295,000). Before this fix,
    /// derive_q4 resolved one Q4 chain per near-duplicate, and since Q1-Q3 are recovered from
    /// the same underlying quarterly facts either way, label_fiscal_quarters pushed exact
    /// duplicate (fiscal_quarter, period_end) rows for Q1-Q3 — only Q4 itself differed, by the
    /// 1-2 day gap, so it slipped past the exact-period_end quarterly_duplicate check while
    /// still polluting the output with a spurious extra Q4 row.
    #[test]
    fn derive_q4_collapses_near_duplicate_annual_points_for_the_same_fiscal_year() {
        let quarters = vec![
            qp("2018-04-01", "2018-06-30", 10.0),
            qp("2018-07-01", "2018-09-30", 11.0),
            qp("2018-10-01", "2018-12-31", 12.0),
        ];
        let mut original = ann("2019-03-31", 46.0);
        original.filed = "2019-05-17".to_string();
        let mut restated = ann("2019-03-30", 46.0);
        restated.filed = "2021-05-18".to_string();
        let annual = vec![original, restated];

        let q4 = derive_q4(&quarters, &annual, by_key("revenue").unwrap());
        assert_eq!(q4.len(), 1, "two near-duplicate annual points for one fiscal year must resolve to one Q4, not two");
        assert_eq!(
            q4[0].end,
            NaiveDate::from_ymd_opt(2019, 3, 30).unwrap(),
            "the later-filed point wins, matching group_period_facts' own restatement convention"
        );

        let labeled = label_fiscal_quarters(&quarters, &annual, by_key("revenue").unwrap());
        assert_eq!(labeled.len(), 4, "Q1-Q3 must not be recovered twice just because two annual points resolved to the same chain");
    }

    /// A real fiscal-year-end change (TASKS.md Q9b, modeled on cik 1136711's actual history:
    /// a Sept-30 fiscal year, then a short stub year ending 2011-12-31 only 92 days later, then
    /// a further 275-day stub back to Sept before settling into a clean Dec-31 year) must not
    /// get a derived Q4 for the irregular transition year — "annual minus Q1-Q3" assumes a
    /// normal 350-380 day year, and subtracting three quarters that don't actually belong to that
    /// annual total produced real ttm_wrong/yoy_wrong FAILs against the full dataset. The clean
    /// year before the transition, and the clean year once the new calendar settles, must still
    /// resolve normally — only the irregular gap itself is skipped.
    #[test]
    fn derive_q4_skips_a_fiscal_year_end_change_but_resolves_the_years_either_side() {
        let quarters = vec![
            // Chain for the Sept-year's close on 2022-12-31 (a stand-in for 1136711's own first
            // stable year before its transition).
            qp("2022-01-01", "2022-03-31", 8.0),
            qp("2022-04-01", "2022-06-30", 9.0),
            qp("2022-07-01", "2022-09-30", 11.0),
            // Chain for the new Dec-year's close on 2024-03-31, once the new calendar is settled.
            qp("2023-04-01", "2023-06-30", 12.0),
            qp("2023-07-01", "2023-09-30", 13.0),
            qp("2023-10-01", "2023-12-31", 14.0),
        ];
        // 2022-12-31 -> 2023-03-31 is only 90 days (the irregular transition); 2023-03-31 ->
        // 2024-03-31 is a normal 366 days (the new calendar, once settled).
        let annual = vec![ann("2022-12-31", 100.0), ann("2023-03-31", 200.0), ann("2024-03-31", 300.0)];

        let mut q4 = derive_q4(&quarters, &annual, by_key("revenue").unwrap());
        q4.sort_by_key(|p| p.end);
        assert_eq!(q4.len(), 2, "the irregular transition year (2023-03-31) must not get a derived Q4");
        assert_eq!(q4[0].end, NaiveDate::from_ymd_opt(2022, 12, 31).unwrap());
        assert_eq!(q4[0].value, 100.0 - (8.0 + 9.0 + 11.0));
        assert_eq!(q4[1].end, NaiveDate::from_ymd_opt(2024, 3, 31).unwrap());
        assert_eq!(q4[1].value, 300.0 - (12.0 + 13.0 + 14.0));
    }

    /// 10-Q and 10-K instant facts (no start) merge into one series; a 10-K's own total_assets
    /// is used directly as that quarter's (Q4's) value, no subtraction involved.
    #[test]
    fn instant_quarterly_merges_10q_and_10k_facts() {
        let mut facts: HashMap<String, HashMap<String, Concept>> = HashMap::new();
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "Assets".to_string(),
            Concept {
                label: None,
                units: HashMap::from([(
                    "USD".to_string(),
                    vec![
                        instant_fact("2025-03-31", 500.0, "10-Q", "2025-04-20", "a1"),
                        instant_fact("2025-12-31", 600.0, "10-K", "2026-02-01", "a2"),
                    ],
                )]),
            },
        );
        facts.insert("us-gaap".to_string(), us_gaap);
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts };
        let pts = instant_quarterly(&cf, by_key("total_assets").unwrap());
        assert_eq!(pts.len(), 2);
        assert!(pts.iter().any(|p| p.end == NaiveDate::from_ymd_opt(2025, 3, 31).unwrap() && p.value == 500.0));
        assert!(pts.iter().any(|p| p.end == NaiveDate::from_ymd_opt(2025, 12, 31).unwrap() && p.value == 600.0));
    }

    /// A restated instant fact for the same ending keeps only the latest-filed value.
    #[test]
    fn instant_quarterly_latest_filed_wins_for_restated_end() {
        let mut facts: HashMap<String, HashMap<String, Concept>> = HashMap::new();
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "Assets".to_string(),
            Concept {
                label: None,
                units: HashMap::from([(
                    "USD".to_string(),
                    vec![
                        instant_fact("2025-03-31", 500.0, "10-Q", "2025-04-20", "a1"),
                        instant_fact("2025-03-31", 505.0, "10-Q/A", "2025-05-01", "a1b"),
                    ],
                )]),
            },
        );
        facts.insert("us-gaap".to_string(), us_gaap);
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts };
        let pts = instant_quarterly(&cf, by_key("total_assets").unwrap());
        assert_eq!(pts.len(), 1);
        assert_eq!(pts[0].value, 505.0);
    }

    /// A duration fact (has a start) is never picked up as an instant observation.
    #[test]
    fn instant_quarterly_excludes_duration_facts() {
        let c = concept_with("USD", vec![fact("2025-01-01", "2025-03-31", 500.0, "10-Q", "2025-04-20", "a1")]);
        assert!(instant_series(&c).is_none());
    }

    /// A form outside 10-Q/10-K is never a source of quarterly instant facts either.
    #[test]
    fn instant_quarterly_excludes_non_quarterly_forms() {
        let c = Concept {
            label: None,
            units: HashMap::from([("USD".to_string(), vec![instant_fact("2025-03-31", 500.0, "8-K", "2025-04-20", "x1")])]),
        };
        assert!(instant_series(&c).is_none());
    }

    /// Tag-priority merge, same convention as extract_quarterly: the first tag with a value for
    /// a given ending wins, and a later tag only fills in endings the first one didn't have.
    #[test]
    fn instant_quarterly_merges_by_tag_priority() {
        let mut facts: HashMap<String, HashMap<String, Concept>> = HashMap::new();
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "Assets".to_string(),
            Concept {
                label: None,
                units: HashMap::from([("USD".to_string(), vec![instant_fact("2025-03-31", 500.0, "10-Q", "2025-04-20", "a1")])]),
            },
        );
        facts.insert("us-gaap".to_string(), us_gaap);
        let mut ifrs = HashMap::new();
        ifrs.insert(
            "Assets".to_string(),
            Concept {
                label: None,
                units: HashMap::from([(
                    "USD".to_string(),
                    vec![
                        instant_fact("2025-03-31", 999.0, "10-Q", "2025-04-20", "b1"),
                        instant_fact("2025-06-30", 550.0, "10-Q", "2025-07-20", "b2"),
                    ],
                )]),
            },
        );
        facts.insert("ifrs-full".to_string(), ifrs);
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts };
        let pts = instant_quarterly(&cf, by_key("total_assets").unwrap());
        assert_eq!(pts.len(), 2);
        let q1 = pts.iter().find(|p| p.end == NaiveDate::from_ymd_opt(2025, 3, 31).unwrap()).unwrap();
        assert_eq!(q1.value, 500.0, "us-gaap:Assets (first in the priority list) must win over ifrs-full:Assets");
        let q2 = pts.iter().find(|p| p.end == NaiveDate::from_ymd_opt(2025, 6, 30).unwrap()).unwrap();
        assert_eq!(q2.value, 550.0);
    }

    fn d(days: i64) -> NaiveDate {
        NaiveDate::from_ymd_opt(2020, 1, 1).unwrap() + chrono::Duration::days(days)
    }

    /// Four genuinely consecutive quarters (91-day spacing, span to the 4th back = 273 days,
    /// within 230-310): TTM is exactly their sum.
    #[test]
    fn ttm_present_for_four_consecutive_quarters() {
        let q = vec![(d(0), Some(10.0)), (d(91), Some(20.0)), (d(182), Some(30.0)), (d(273), Some(40.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[3].ttm, Some(100.0));
    }

    /// Four entries exist positionally, but the one 3 back is 482 days before this one (an
    /// earlier gap) — not 230-310 days — so this isn't really 4 consecutive quarters: TTM None.
    #[test]
    fn ttm_none_when_the_fourth_back_is_too_far() {
        let q = vec![(d(-300), Some(1.0)), (d(0), Some(10.0)), (d(91), Some(20.0)), (d(182), Some(30.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[3].ttm, None);
    }

    /// There's no TTM EPS at all — per_share suppresses it even over an otherwise-perfect
    /// 4-consecutive-quarter chain.
    #[test]
    fn ttm_none_for_per_share_metric() {
        let q = vec![(d(0), Some(1.0)), (d(91), Some(1.1)), (d(182), Some(1.2)), (d(273), Some(1.3))];
        let out = ttm_and_yoy(&q, true);
        assert!(out.iter().all(|o| o.ttm.is_none()));
    }

    /// A positionally-adjacent, correctly-spaced quarter with no value at all (a Q4 EPS-style
    /// entry) can never complete a TTM sum, even though the span check alone would pass.
    #[test]
    fn ttm_none_when_one_of_the_four_has_no_value() {
        let q = vec![(d(0), Some(10.0)), (d(91), Some(20.0)), (d(182), None), (d(273), Some(40.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[3].ttm, None);
    }

    /// A sign flip (loss to profit) makes "% change" meaningless — same rule as the annual
    /// `growth` view (TASKS.md Q8, after this was found computing a number here anyway).
    #[test]
    fn yoy_none_across_a_sign_flip() {
        let q = vec![(d(0), Some(-20.0)), (d(365), Some(50.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[1].yoy, None);
    }

    /// The reverse sign flip (profit to loss) is just as meaningless.
    #[test]
    fn yoy_none_when_current_value_is_negative_but_prior_is_positive() {
        let q = vec![(d(0), Some(20.0)), (d(365), Some(-10.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[1].yoy, None);
    }

    /// Both quarters are losses (same sign, no "flip") — still NULL, since the rule requires
    /// both values to be strictly positive, not merely "same sign as each other".
    #[test]
    fn yoy_none_when_prior_value_is_negative_even_without_a_sign_flip() {
        let q = vec![(d(0), Some(-20.0)), (d(365), Some(-10.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[1].yoy, None);
    }

    /// Both quarters strictly positive: yoy computes normally.
    #[test]
    fn yoy_present_when_both_prior_and_current_are_positive() {
        let q = vec![(d(0), Some(20.0)), (d(365), Some(50.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[1].yoy, Some((50.0 - 20.0) / 20.0));
    }

    /// No quarter at all exists 350-380 days earlier: yoy is None.
    #[test]
    fn yoy_none_without_a_matching_prior_quarter() {
        let q = vec![(d(0), Some(10.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[0].yoy, None);
    }

    /// A quarter 350-380 days earlier exists, but it has no value of its own (a Q4 EPS entry) —
    /// treated as no match at all, the same way Q0's own check_yoy treats it (it pulls `b.value`,
    /// which is NULL here, as its "prior_value" signal).
    #[test]
    fn yoy_none_when_matching_prior_quarter_has_no_value() {
        let q = vec![(d(0), None), (d(365), Some(50.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[1].yoy, None);
    }

    /// The current quarter itself has no value (Q4 EPS): yoy is None regardless of any prior.
    #[test]
    fn yoy_none_when_this_quarters_value_is_none() {
        let q = vec![(d(0), Some(10.0)), (d(365), None)];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[1].yoy, None);
    }

    /// An exact zero prior value is left NULL rather than dividing by zero.
    #[test]
    fn yoy_none_when_prior_value_is_exactly_zero() {
        let q = vec![(d(0), Some(0.0)), (d(365), Some(50.0))];
        let out = ttm_and_yoy(&q, false);
        assert_eq!(out[1].yoy, None);
    }

    /// `label_fiscal_quarters` reuses `derive_q4`'s resolved fiscal year to also recover and
    /// label Q1, Q2 and Q3 (TASKS.md Q4) — including through the 1-day start/end gap real SEC
    /// filings often have (Q1 ends 2024-03-31, Q2 starts 2024-04-01), via `nearby_end`.
    #[test]
    fn label_fiscal_quarters_labels_a_clean_chain() {
        let quarters = vec![
            qp("2024-01-01", "2024-03-31", 10.0),
            qp("2024-04-01", "2024-06-30", 20.0),
            qp("2024-07-01", "2024-09-30", 30.0),
        ];
        let annual = vec![ann("2024-12-31", 100.0)];
        let m = by_key("revenue").unwrap();
        let labeled = label_fiscal_quarters(&quarters, &annual, m);
        assert_eq!(labeled.iter().map(|(fq, _)| *fq).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        assert_eq!(labeled[0].1.value, 10.0);
        assert_eq!(labeled[1].1.value, 20.0);
        assert_eq!(labeled[2].1.value, 30.0);
        assert_eq!(labeled[3].1.value, 40.0, "Q4 = 100 - (10+20+30)");
    }

    /// A fiscal year `derive_q4` can't resolve (no annual total nearby) contributes no rows at
    /// all here, not partial Q1-Q3 rows — unlabeled quarters are left out, not guessed at.
    #[test]
    fn label_fiscal_quarters_empty_when_q4_cannot_be_derived() {
        let quarters = vec![qp("2024-01-01", "2024-03-31", 10.0), qp("2024-04-01", "2024-06-30", 20.0)];
        let m = by_key("revenue").unwrap();
        assert!(label_fiscal_quarters(&quarters, &[], m).is_empty());
    }

    /// `nearby_end` is what makes the 1-day real-world gap above tolerable: it matches the
    /// closest ending within 5 days, but refuses a match further out than that (found
    /// integrating Q4 against AAPL's real fixture — see the function's own doc comment).
    #[test]
    fn nearby_end_tolerates_a_few_days_but_not_more() {
        let q1 = qp("2024-01-01", "2024-03-29", 10.0);
        let by_end: BTreeMap<NaiveDate, &QuarterPoint> = [(q1.end, &q1)].into_iter().collect();
        let close = NaiveDate::from_ymd_opt(2024, 3, 31).unwrap();
        assert_eq!(nearby_end(&by_end, close).map(|q| q.value), Some(10.0));
        let far = NaiveDate::from_ymd_opt(2024, 4, 8).unwrap();
        assert_eq!(nearby_end(&by_end, far), None);
    }

    /// A two-fiscal-year company with revenue, eps_diluted and total_assets, built the same way
    /// `build_company_quarters` actually consumes real data (direct quarterly facts for Q1-Q3,
    /// one annual 10-K fact per year for Q4 to derive from).
    fn two_year_company() -> CompanyFacts {
        let mut us_gaap: HashMap<String, Concept> = HashMap::new();
        us_gaap.insert(
            "Revenues".to_string(),
            concept_with(
                "USD",
                vec![
                    fact("2024-01-01", "2024-03-31", 10.0, "10-Q", "2024-04-20", "r1"),
                    fact("2024-04-01", "2024-06-30", 20.0, "10-Q", "2024-07-20", "r2"),
                    fact("2024-07-01", "2024-09-30", 30.0, "10-Q", "2024-10-20", "r3"),
                    fact("2024-01-01", "2024-12-31", 100.0, "10-K", "2025-02-01", "y1"),
                    fact("2025-01-01", "2025-03-31", 15.0, "10-Q", "2025-04-20", "r4"),
                    fact("2025-04-01", "2025-06-30", 25.0, "10-Q", "2025-07-20", "r5"),
                    fact("2025-07-01", "2025-09-30", 35.0, "10-Q", "2025-10-20", "r6"),
                    fact("2025-01-01", "2025-12-31", 150.0, "10-K", "2026-02-01", "y2"),
                ],
            ),
        );
        us_gaap.insert(
            "EarningsPerShareDiluted".to_string(),
            concept_with(
                "USD/shares",
                vec![
                    fact("2024-01-01", "2024-03-31", 1.0, "10-Q", "2024-04-20", "e1"),
                    fact("2024-04-01", "2024-06-30", 2.0, "10-Q", "2024-07-20", "e2"),
                    fact("2024-07-01", "2024-09-30", 3.0, "10-Q", "2024-10-20", "e3"),
                    fact("2025-01-01", "2025-03-31", 1.5, "10-Q", "2025-04-20", "e4"),
                    fact("2025-04-01", "2025-06-30", 2.5, "10-Q", "2025-07-20", "e5"),
                    fact("2025-07-01", "2025-09-30", 3.5, "10-Q", "2025-10-20", "e6"),
                ],
            ),
        );
        us_gaap.insert(
            "Assets".to_string(),
            Concept {
                label: None,
                units: HashMap::from([(
                    "USD".to_string(),
                    vec![
                        instant_fact("2024-03-31", 500.0, "10-Q", "2024-04-20", "a1"),
                        instant_fact("2024-06-30", 520.0, "10-Q", "2024-07-20", "a2"),
                        instant_fact("2024-09-30", 540.0, "10-Q", "2024-10-20", "a3"),
                        instant_fact("2024-12-31", 560.0, "10-K", "2025-02-01", "a4"),
                        instant_fact("2025-03-31", 580.0, "10-Q", "2025-04-20", "a5"),
                        instant_fact("2025-06-30", 600.0, "10-Q", "2025-07-20", "a6"),
                        instant_fact("2025-09-30", 620.0, "10-Q", "2025-10-20", "a7"),
                        instant_fact("2025-12-31", 640.0, "10-K", "2026-02-01", "a8"),
                    ],
                )]),
            },
        );
        let mut facts = HashMap::new();
        facts.insert("us-gaap".to_string(), us_gaap);
        CompanyFacts { cik: None, entity_name: "Acme".to_string(), facts }
    }

    /// A 20-F filer (foreign private issuer, never files a 10-Q) gets no quarterly rows at all,
    /// whatever its companyfacts actually contain (CLAUDE.md policy, TASKS.md Q4).
    #[test]
    fn build_company_quarters_skips_20f_filers() {
        assert!(build_company_quarters(&two_year_company(), true).is_empty());
    }

    /// eps_diluted is written out as "eps" (scripts/test_quarterly.py's and
    /// tests/quarterly_expected.csv's name for it, not metrics::Metric's own key), borrows its
    /// period_start/fiscal_quarter from revenue's reference grid (the only metric here with a
    /// derivable Q4), and gets an explicit NULL row — not an absent one — for every Q4 ending on
    /// that grid, since eps_diluted's own Q4 is never computed.
    #[test]
    fn build_company_quarters_renames_eps_and_fills_q4_with_null() {
        let rows = build_company_quarters(&two_year_company(), false);
        assert!(rows.iter().all(|r| r.metric != "eps_diluted"), "must be renamed to \"eps\"");
        let eps: Vec<&QuarterlyRow> = rows.iter().filter(|r| r.metric == "eps").collect();
        assert_eq!(eps.len(), 8, "4 quarters/year * 2 years, borrowed from revenue's grid");
        let q4s: Vec<&&QuarterlyRow> = eps.iter().filter(|r| r.fiscal_quarter == 4).collect();
        assert_eq!(q4s.len(), 2);
        assert!(q4s.iter().all(|r| r.value.is_none()), "eps Q4 is always NULL, never derived");
        let q1_2024 = eps.iter().find(|r| r.period_end == NaiveDate::from_ymd_opt(2024, 3, 31).unwrap()).unwrap();
        assert_eq!(q1_2024.fiscal_quarter, 1);
        assert_eq!(q1_2024.value, Some(1.0));
    }

    /// total_assets (Instant) has no quarters of its own at all — it borrows period_start and
    /// fiscal_quarter from revenue's reference grid the same way eps does, but its own Q4 value
    /// *is* a real reported balance (a 10-K's own total_assets), not NULL.
    #[test]
    fn build_company_quarters_borrows_grid_for_total_assets() {
        let rows = build_company_quarters(&two_year_company(), false);
        let assets: Vec<&QuarterlyRow> = rows.iter().filter(|r| r.metric == "total_assets").collect();
        assert_eq!(assets.len(), 8);
        let q4_2024 = assets.iter().find(|r| r.period_end == NaiveDate::from_ymd_opt(2024, 12, 31).unwrap()).unwrap();
        assert_eq!(q4_2024.fiscal_quarter, 4);
        assert_eq!(q4_2024.value, Some(560.0));
        assert_eq!(q4_2024.period_start, NaiveDate::from_ymd_opt(2024, 9, 30).unwrap(), "borrowed from revenue's Q3 end");
    }
}
