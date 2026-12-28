//! companyfacts JSON shapes and annual-series extraction.

use crate::metrics::{Kind, Metric};
use chrono::NaiveDate;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};

const ANNUAL_FORMS: &[&str] = &["10-K", "10-K/A", "20-F", "20-F/A", "40-F", "40-F/A"];
const PRIMARY_ANNUAL_FORMS: &[&str] = &["10-K", "20-F", "40-F"];

#[derive(Deserialize)]
pub struct CompanyFacts {
    #[serde(default, deserialize_with = "de_opt_cik")]
    pub cik: Option<u64>,
    #[serde(rename = "entityName", default)]
    pub entity_name: String,
    #[serde(default)]
    pub facts: HashMap<String, HashMap<String, Concept>>, // taxonomy -> tag -> concept
}

/// `cik` is a plain number in most companyfacts files but a quoted string (e.g. `"0000005007"`)
/// in some (6,014 of 21,115 in the 2026-12-27 snapshot, mostly insurance separate accounts and
/// similar sub-filers) — accept either, so those companies aren't silently skipped.
fn de_opt_cik<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Num(u64),
        Str(String),
    }
    Ok(match Option::<Repr>::deserialize(d)? {
        None => None,
        Some(Repr::Num(n)) => Some(n),
        Some(Repr::Str(s)) => s.parse().ok(),
    })
}

#[derive(Deserialize, Default)]
pub struct Concept {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub units: HashMap<String, Vec<Fact>>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Fact {
    pub start: Option<String>,
    pub end: String,
    pub val: f64,
    pub form: String,
    pub filed: String,
    #[serde(default)]
    pub accn: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Obs {
    pub value: f64,
    pub filed: String,
    pub accn: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub end: NaiveDate,
    pub value: f64,
    pub unit: String,
    pub taxonomy: String,
    pub tag: String,
    pub filed: String,
    pub accn: String,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub taxonomy: String,
    pub tag: String,
    pub label: String,
    pub unit: String,
    pub latest_end: NaiveDate,
    pub latest_value: f64,
}

impl Candidate {
    pub fn id(&self) -> String {
        format!("{}:{}", self.taxonomy, self.tag)
    }
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// Annual facts of one unit, grouped by period end (every filing's value kept, in filing order).
fn group_observations(facts: &[Fact], kind: Kind) -> BTreeMap<NaiveDate, Vec<Obs>> {
    let mut out: BTreeMap<NaiveDate, Vec<Obs>> = BTreeMap::new();
    for f in facts {
        if !ANNUAL_FORMS.contains(&f.form.as_str()) {
            continue;
        }
        let Some(end) = parse_date(&f.end) else { continue };
        let start = f.start.as_deref().and_then(parse_date);
        match (kind, start) {
            (Kind::Duration, Some(s)) if (350..=380).contains(&(end - s).num_days()) => {}
            (Kind::Instant, None) => {}
            _ => continue,
        }
        out.entry(end).or_default().push(Obs {
            value: f.val,
            filed: f.filed.clone(),
            accn: f.accn.clone().unwrap_or_default(),
        });
    }
    out
}

/// The unit with the most annual values, and (tie) the latest period end; a further tie
/// goes to USD, then alphabetically. Picks up a 20-F's native-currency tag (e.g. TWD) over a
/// USD convenience translation that only covers the latest year-end.
fn pick_unit<'a>(concept: &'a Concept, kind: Kind) -> Option<&'a str> {
    let mut keys: Vec<&String> = concept.units.keys().collect();
    keys.sort();
    let mut best: Option<(&str, usize, NaiveDate)> = None;
    for key in keys {
        let by_end = group_observations(&concept.units[key], kind);
        let Some(&latest) = by_end.keys().next_back() else { continue };
        let candidate = (key.as_str(), by_end.len(), latest);
        best = Some(match best {
            None => candidate,
            Some(b) => {
                let better = candidate
                    .1
                    .cmp(&b.1)
                    .then(candidate.2.cmp(&b.2))
                    .then((candidate.0 == "USD").cmp(&(b.0 == "USD")))
                    .is_gt();
                if better { candidate } else { b }
            }
        });
    }
    best.map(|(u, _, _)| u)
}

/// Find per-share values that a later filing restated to about an integer fraction (2, 3,
/// 4, …, ±5%) of the original — unadjusted stock splits. A company can have had several over
/// its history (e.g. AAPL: 7-for-1 in 2014, 4-for-1 in 2020), each leaving its own overlap
/// where an old and a restated value coexist; adjacent endings restated for the same split
/// repeat the same ratio; those duplicates are collapsed to one event, at the earliest ending.
fn detect_splits(by_end: &BTreeMap<NaiveDate, Vec<Obs>>) -> Vec<(NaiveDate, f64)> {
    let mut events: Vec<(NaiveDate, f64)> = Vec::new();
    for (&end, obs) in by_end {
        if obs.len() < 2 {
            continue;
        }
        let lo = obs.iter().map(|o| o.value).fold(f64::INFINITY, f64::min);
        let hi = obs.iter().map(|o| o.value).fold(f64::NEG_INFINITY, f64::max);
        if lo <= 0.0 {
            continue;
        }
        let ratio = hi / lo;
        let rounded = ratio.round();
        if rounded < 2.0 || (ratio - rounded).abs() / rounded > 0.05 {
            continue;
        }
        match events.last() {
            Some((_, r)) if *r == rounded => {}
            _ => events.push((end, rounded)),
        }
    }
    events
}

/// Annual facts for one concept, deduplicated by period end (latest `filed` wins,
/// so restatements replace the original value). For `per_share` metrics, every ending is
/// then divided by the ratio of each split detected after it (see `detect_splits`) — a split
/// happening later is otherwise invisible to a value only ever restated for an earlier one.
pub fn annual_series(concept: &Concept, kind: Kind, per_share: bool) -> Option<(String, BTreeMap<NaiveDate, Obs>)> {
    let unit = pick_unit(concept, kind)?;
    let by_end = group_observations(&concept.units[unit], kind);
    if by_end.is_empty() {
        return None;
    }
    let mut out: BTreeMap<NaiveDate, Obs> = by_end
        .iter()
        .map(|(&end, obs)| {
            let mut winner = obs[0].clone();
            for o in &obs[1..] {
                if o.filed.as_str() > winner.filed.as_str() {
                    winner = o.clone();
                }
            }
            (end, winner)
        })
        .collect();
    if per_share {
        let events = detect_splits(&by_end);
        if !events.is_empty() {
            for (end, o) in out.iter_mut() {
                // Events at or before this ending are already reflected in its value (either
                // it's the restatement that revealed the split, or it predates the split).
                // A later split is otherwise invisible to it, so compound those ratios in.
                let ratio: f64 = events.iter().filter(|(e, _)| e > end).map(|(_, r)| r).product();
                if ratio > 1.0 {
                    o.value /= ratio;
                }
            }
        }
    }
    Some((unit.to_string(), out))
}

pub(crate) fn concept<'a>(facts: &'a CompanyFacts, taxonomy: &str, tag: &str) -> Option<&'a Concept> {
    facts.facts.get(taxonomy).and_then(|t| t.get(tag))
}

fn to_points(unit: &str, taxonomy: &str, tag: &str, series: BTreeMap<NaiveDate, Obs>) -> Vec<Point> {
    series
        .into_iter()
        .map(|(end, o)| Point {
            end,
            value: o.value,
            unit: unit.to_string(),
            taxonomy: taxonomy.to_string(),
            tag: tag.to_string(),
            filed: o.filed,
            accn: o.accn,
        })
        .collect()
}

/// Latest annual report seen for the company, used by `verify` to detect missing years, and
/// (filed/accn) to find its XBRL instance document when companyfacts itself is missing a year
/// (CLAUDE.md item 6b).
#[derive(Default, Debug, Clone)]
pub struct LatestAnnual {
    /// Newest filing date of any fact (dei included) from a 10-K / 20-F / 40-F.
    pub filed: Option<String>,
    /// Newest period end of any financial (non-dei) fact from those forms.
    pub end: Option<NaiveDate>,
    /// accn of the fact that set `filed` — the filing itself.
    pub accn: Option<String>,
    pub form: Option<String>,
}

pub fn latest_annual(facts: &CompanyFacts) -> LatestAnnual {
    let mut out = LatestAnnual::default();
    for (taxonomy, tags) in &facts.facts {
        for c in tags.values() {
            for f in c.units.values().flatten() {
                if !PRIMARY_ANNUAL_FORMS.contains(&f.form.as_str()) {
                    continue;
                }
                if out.filed.as_deref().is_none_or(|x| f.filed.as_str() > x) {
                    out.filed = Some(f.filed.clone());
                    out.accn = f.accn.clone();
                    out.form = Some(f.form.clone());
                }
                if taxonomy != "dei" {
                    if let Some(e) = parse_date(&f.end) {
                        if out.end.is_none_or(|x| e > x) {
                            out.end = Some(e);
                        }
                    }
                }
            }
        }
    }
    out
}

/// Adds facts read from the filing's own XBRL instance document (`xbrl::parse`) into
/// `target`, as if companyfacts had included them — but only for period ends strictly after
/// `after`, so this only ever fills in a genuinely missing later year and never second-guesses
/// a year companyfacts already has (no risk of flipping which filing "latest filed wins" picks
/// for an existing period).
pub fn merge_xbrl(
    target: &mut CompanyFacts,
    parsed: &[crate::xbrl::ParsedFact],
    form: &str,
    filed: &str,
    accn: &str,
    after: Option<NaiveDate>,
) {
    for p in parsed {
        if let Some(cutoff) = after {
            match parse_date(&p.end) {
                Some(end) if end > cutoff => {}
                _ => continue,
            }
        }
        let concept = target.facts.entry(p.taxonomy.clone()).or_default().entry(p.tag.clone()).or_default();
        concept.units.entry(p.unit.clone()).or_default().push(Fact {
            start: p.start.clone(),
            end: p.end.clone(),
            val: p.val,
            form: form.to_string(),
            filed: filed.to_string(),
            accn: Some(accn.to_string()),
        });
    }
}

/// Merge the metric's known tags: per fiscal year end, the highest-priority tag wins.
/// Tags in a different unit than the first one found are ignored (no currency mixing).
pub fn extract_priority(facts: &CompanyFacts, metric: &Metric) -> Vec<Point> {
    let mut merged: BTreeMap<NaiveDate, Point> = BTreeMap::new();
    let mut unit_seen: Option<String> = None;
    for &(taxonomy, tag) in metric.tags {
        let Some((unit, series)) =
            concept(facts, taxonomy, tag).and_then(|c| annual_series(c, metric.kind, metric.per_share))
        else {
            continue;
        };
        if unit_seen.get_or_insert_with(|| unit.clone()) != &unit {
            continue;
        }
        for p in to_points(&unit, taxonomy, tag, series) {
            merged.entry(p.end).or_insert(p);
        }
    }
    merged.into_values().collect()
}

/// Extract a single, explicitly chosen tag (from tag_map).
pub fn extract_tag(facts: &CompanyFacts, metric: &Metric, taxonomy: &str, tag: &str) -> Vec<Point> {
    concept(facts, taxonomy, tag)
        .and_then(|c| annual_series(c, metric.kind, metric.per_share))
        .map(|(unit, s)| to_points(&unit, taxonomy, tag, s))
        .unwrap_or_default()
}

/// TASKS.md R3 (bank revenue, 人が決めた方針), called by `ingest` only for a company whose
/// *ordinary* `revenue` tags (`Metric::tags`, which already tries `RevenuesNetOfInterestExpense`
/// right after `Revenues`) resolve to nothing at all — never for one that already has an
/// ordinary revenue tag, even for just some years ("普通の売上のタグがある会社には影響させない").
/// A bank reporting no standalone revenue tag still reports net interest income and noninterest
/// income separately; their sum, for a fiscal year both are present in the same unit, is the
/// reported-basis "total net revenue" for that year (not the managed-basis figure some banks
/// also disclose). A BDC (investment company) instead reports `GrossInvestmentIncomeOperating`
/// directly, in place of the interest/noninterest split. Returns one point per fiscal year
/// either method resolves, each tagged with which method produced it (`"bank_net_revenue_sum"`
/// or `"bdc_gross_investment_income"`) for later counting (TASKS.md R4).
pub fn bank_revenue_fallback(facts: &CompanyFacts) -> Vec<(Point, &'static str)> {
    if let Some((unit, series)) =
        concept(facts, "us-gaap", "GrossInvestmentIncomeOperating").and_then(|c| annual_series(c, Kind::Duration, false))
    {
        return to_points(&unit, "us-gaap", "GrossInvestmentIncomeOperating", series)
            .into_iter()
            .map(|p| (p, "bdc_gross_investment_income"))
            .collect();
    }
    let interest = concept(facts, "us-gaap", "InterestIncomeExpenseNet").and_then(|c| annual_series(c, Kind::Duration, false));
    let noninterest = concept(facts, "us-gaap", "NoninterestIncome").and_then(|c| annual_series(c, Kind::Duration, false));
    let mut out = Vec::new();
    if let (Some((iunit, iseries)), Some((nunit, nseries))) = (interest, noninterest) {
        if iunit == nunit {
            for (&end, iobs) in &iseries {
                let Some(nobs) = nseries.get(&end) else { continue };
                out.push((
                    Point {
                        end,
                        value: iobs.value + nobs.value,
                        unit: iunit.clone(),
                        taxonomy: "derived".to_string(),
                        tag: "InterestIncomeExpenseNet+NoninterestIncome".to_string(),
                        filed: std::cmp::max(iobs.filed.clone(), nobs.filed.clone()),
                        accn: iobs.accn.clone(),
                    },
                    "bank_net_revenue_sum",
                ));
            }
        }
    }
    out
}

/// Tags of this company that could plausibly be the metric: right period type, has annual
/// values, and the tag name or label contains one of the metric's keywords.
/// Sorted by size of the latest value (the headline figure is usually the largest).
pub fn candidates(facts: &CompanyFacts, metric: &Metric, max: usize) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (taxonomy, tags) in &facts.facts {
        if taxonomy == "dei" {
            continue;
        }
        for (tag, c) in tags {
            let label = c.label.clone().unwrap_or_default();
            let hay = format!("{} {}", tag.to_lowercase(), label.to_lowercase());
            if !metric.keywords.iter().any(|k| hay.contains(k)) {
                continue;
            }
            if metric.excludes(tag) || !metric.requires(tag) {
                continue;
            }
            let Some((unit, series)) = annual_series(c, metric.kind, false) else { continue };
            // A per-share metric's candidate must actually be a per-share ratio (e.g.
            // "USD/shares") — a bare share count (unit "shares") matched "diluted"/"per share"
            // by keyword but is a weighted-average-shares or antidilutive-count tag, not EPS.
            if metric.per_share && !unit.contains('/') {
                continue;
            }
            let (end, obs) = series.last_key_value().unwrap();
            out.push(Candidate {
                taxonomy: taxonomy.clone(),
                tag: tag.clone(),
                label,
                unit,
                latest_end: *end,
                latest_value: obs.value,
            });
        }
    }
    out.sort_by(|a, b| {
        b.latest_end
            .cmp(&a.latest_end)
            .then(b.latest_value.abs().total_cmp(&a.latest_value.abs()))
            .then(a.id().cmp(&b.id()))
    });
    out.truncate(max);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::by_key;

    fn sample() -> CompanyFacts {
        serde_json::from_str(include_str!("../tests/sample_companyfacts.json")).unwrap()
    }

    /// companyfacts sometimes encodes `cik` as a quoted string instead of a number, and
    /// includes `fy`/`fp` as `null` on individual facts (both real shapes, not hypothetical —
    /// see `tests/sample_cik_string.json`, taken from the 2026-12-27 snapshot). Before
    /// `de_opt_cik`, the quoted `cik` made the whole file fail to deserialize and the company
    /// was skipped with no indication why (6,014 of 21,115 companies in that snapshot).
    #[test]
    fn cik_as_quoted_string_and_null_fy_fp_parse() {
        let f: CompanyFacts =
            serde_json::from_str(include_str!("../tests/sample_cik_string.json")).unwrap();
        assert_eq!(f.cik, Some(5007));
        assert_eq!(f.facts["vip"]["AdministrativeExpenseCurrentDollars"].units["USD"][0].val, 0.5);
    }

    #[test]
    fn cik_as_number_still_parses() {
        let f: CompanyFacts = serde_json::from_str(r#"{"cik":5007,"entityName":"X","facts":{}}"#).unwrap();
        assert_eq!(f.cik, Some(5007));
    }

    #[test]
    fn missing_cik_is_none_not_an_error() {
        let f: CompanyFacts = serde_json::from_str(r#"{"entityName":"X","facts":{}}"#).unwrap();
        assert_eq!(f.cik, None);
    }

    #[test]
    fn priority_merge_dedupe_filter() {
        let pts = extract_priority(&sample(), by_key("revenue").unwrap());
        let got: Vec<(String, f64, &str)> =
            pts.iter().map(|p| (p.end.to_string(), p.value, p.tag.as_str())).collect();
        assert_eq!(
            got,
            vec![
                ("2017-12-31".into(), 800.0, "SalesRevenueNet"),
                ("2018-12-31".into(), 1000.0, "RevenueFromContractWithCustomerExcludingAssessedTax"),
                ("2019-12-31".into(), 1150.0, "RevenueFromContractWithCustomerExcludingAssessedTax"),
                ("2020-12-31".into(), 1380.0, "RevenueFromContractWithCustomerExcludingAssessedTax"),
            ]
        );
    }

    /// `Revenues` (total revenue) outranks `RevenueFromContractWithCustomerExcludingAssessedTax`
    /// (net sales only) — a retailer like WMT reports both, and the headline figure it reports
    /// to the market is the total (WMT case).
    #[test]
    fn revenues_tag_outranks_contract_revenue() {
        let mut facts: HashMap<String, HashMap<String, Concept>> = HashMap::new();
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "Revenues".to_string(),
            Concept {
                label: None,
                units: HashMap::from([(
                    "USD".to_string(),
                    vec![fact("2025-02-01", "2026-01-31", 713.0, "10-K", "2026-03-20", "r1")],
                )]),
            },
        );
        us_gaap.insert(
            "RevenueFromContractWithCustomerExcludingAssessedTax".to_string(),
            Concept {
                label: None,
                units: HashMap::from([(
                    "USD".to_string(),
                    vec![fact("2025-02-01", "2026-01-31", 706.0, "10-K", "2026-03-20", "r2")],
                )]),
            },
        );
        facts.insert("us-gaap".to_string(), us_gaap);
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts };
        let pts = extract_priority(&cf, by_key("revenue").unwrap());
        assert_eq!(pts.len(), 1);
        assert_eq!(pts[0].tag, "Revenues");
        assert_eq!(pts[0].value, 713.0);
    }

    #[test]
    fn instant_metric() {
        let pts = extract_priority(&sample(), by_key("total_assets").unwrap());
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[1].value, 5200.0);
    }

    /// Before the 2026-12-27 fix (CLAUDE.md item 3: Banco Santander-Chile picked interest
    /// revenue as total revenue), `RevenuesNetOfInterestExpense` wasn't in `revenue`'s priority
    /// list, so this bank's revenue went to LLM candidates instead of being resolved directly.
    /// It's now resolved by the priority list, same as `Revenues` would be.
    #[test]
    fn revenue_resolves_revenuesnetofinterestexpense_via_priority_list() {
        let f: CompanyFacts =
            serde_json::from_str(include_str!("../tests/sample_bank.json")).unwrap();
        let m = by_key("revenue").unwrap();
        let pts = extract_priority(&f, m);
        assert_eq!(pts.last().unwrap().tag, "RevenuesNetOfInterestExpense");
    }

    fn us_gaap_concept(tag: &str, unit: &str, facts: Vec<Fact>) -> (String, Concept) {
        (tag.to_string(), Concept { label: None, units: HashMap::from([(unit.to_string(), facts)]) })
    }

    fn cf_with(us_gaap: HashMap<String, Concept>) -> CompanyFacts {
        CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::from([("us-gaap".to_string(), us_gaap)]) }
    }

    /// A bank with no standalone revenue tag at all — `InterestIncomeExpenseNet` and
    /// `NoninterestIncome` are both present for two fiscal years, so `bank_revenue_fallback`
    /// sums them per year (TASKS.md R3).
    #[test]
    fn bank_revenue_fallback_sums_interest_and_noninterest_income() {
        let mut us_gaap = HashMap::new();
        us_gaap.extend([us_gaap_concept(
            "InterestIncomeExpenseNet",
            "USD",
            vec![
                fact("2024-01-01", "2024-12-31", 90.0, "10-K", "2025-02-01", "a1"),
                fact("2025-01-01", "2025-12-31", 95.0, "10-K", "2026-02-01", "a2"),
            ],
        )]);
        us_gaap.extend([us_gaap_concept(
            "NoninterestIncome",
            "USD",
            vec![
                fact("2024-01-01", "2024-12-31", 85.0, "10-K", "2025-02-01", "b1"),
                fact("2025-01-01", "2025-12-31", 87.0, "10-K", "2026-02-01", "b2"),
            ],
        )]);
        let cf = cf_with(us_gaap);
        let mut got = bank_revenue_fallback(&cf);
        got.sort_by_key(|(p, _)| p.end);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0.end.to_string(), "2024-12-31");
        assert_eq!(got[0].0.value, 175.0);
        assert_eq!(got[0].1, "bank_net_revenue_sum");
        assert_eq!(got[1].0.value, 182.0);
    }

    /// Only the fiscal years where both tags are present can be summed — a year with just one
    /// of the two (e.g. `NoninterestIncome` not yet reported, or a restated gap) is left out
    /// rather than silently treated as the other half being zero.
    #[test]
    fn bank_revenue_fallback_skips_a_year_missing_one_half() {
        let mut us_gaap = HashMap::new();
        us_gaap.extend([us_gaap_concept(
            "InterestIncomeExpenseNet",
            "USD",
            vec![
                fact("2023-01-01", "2023-12-31", 80.0, "10-K", "2024-02-01", "a0"),
                fact("2024-01-01", "2024-12-31", 90.0, "10-K", "2025-02-01", "a1"),
            ],
        )]);
        us_gaap.extend([us_gaap_concept(
            "NoninterestIncome",
            "USD",
            vec![fact("2024-01-01", "2024-12-31", 85.0, "10-K", "2025-02-01", "b1")],
        )]);
        let cf = cf_with(us_gaap);
        let got = bank_revenue_fallback(&cf);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0.end.to_string(), "2024-12-31");
    }

    /// A BDC reports `GrossInvestmentIncomeOperating` instead of interest/noninterest income —
    /// when present, it wins outright (TASKS.md R3 human policy), even if the other two tags
    /// happen to be present too.
    #[test]
    fn bank_revenue_fallback_prefers_bdc_gross_investment_income() {
        let mut us_gaap = HashMap::new();
        us_gaap.extend([us_gaap_concept(
            "GrossInvestmentIncomeOperating",
            "USD",
            vec![fact("2025-01-01", "2025-12-31", 42.0, "10-K", "2026-02-01", "c1")],
        )]);
        us_gaap.extend([us_gaap_concept(
            "InterestIncomeExpenseNet",
            "USD",
            vec![fact("2025-01-01", "2025-12-31", 90.0, "10-K", "2026-02-01", "a1")],
        )]);
        us_gaap.extend([us_gaap_concept(
            "NoninterestIncome",
            "USD",
            vec![fact("2025-01-01", "2025-12-31", 87.0, "10-K", "2026-02-01", "b1")],
        )]);
        let cf = cf_with(us_gaap);
        let got = bank_revenue_fallback(&cf);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0.value, 42.0);
        assert_eq!(got[0].0.tag, "GrossInvestmentIncomeOperating");
        assert_eq!(got[0].1, "bdc_gross_investment_income");
    }

    /// A company with an ordinary revenue tag (`Revenues`) never needs the fallback — `ingest`
    /// only calls `bank_revenue_fallback` when the ordinary priority list already resolved to
    /// nothing at all, but the fallback function itself doesn't know that, so this instead
    /// confirms the ordinary tag's presence has no bearing on what the fallback computes: it's
    /// `ingest`'s `pts.is_empty()` gate, not this function, that keeps revenue-tagged companies
    /// from ever reaching it (see the `revenue` case in the per-metric loop in `main.rs`).
    #[test]
    fn bank_revenue_fallback_has_nothing_to_resolve_without_the_right_tags() {
        let mut us_gaap = HashMap::new();
        us_gaap.extend([us_gaap_concept(
            "Revenues",
            "USD",
            vec![fact("2025-01-01", "2025-12-31", 713.0, "10-K", "2026-03-20", "r1")],
        )]);
        let cf = cf_with(us_gaap);
        assert!(bank_revenue_fallback(&cf).is_empty());
    }

    /// `dei` tags are never offered as candidates, and a still-unlisted revenue-keyword tag
    /// (`RevenueFromRelatedParties`, which isn't in the priority list) still goes to candidates.
    #[test]
    fn candidates_for_unknown_revenue_tag() {
        let f: CompanyFacts =
            serde_json::from_str(include_str!("../tests/sample_bank.json")).unwrap();
        let m = by_key("revenue").unwrap();
        let c = candidates(&f, m, 20);
        assert!(c.iter().any(|c| c.tag == "RevenueFromRelatedParties"));
        assert!(c.iter().all(|c| c.taxonomy != "dei"));
    }

    /// AAR CORP's only `operating_income`-keyword tags were an "Other…" catch-all and a
    /// discontinued-operations disposal-group line — neither is operating income for the
    /// company as a whole, and a candidate list of either must never reach the LLM (it twice
    /// picked such a tag instead of answering NONE: AIG and Associated Banc-Corp).
    #[test]
    fn candidates_excludes_other_nonoperating_and_disposal_group_tags() {
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "OtherNonoperatingIncomeExpense".to_string(),
            Concept {
                label: Some("Other Nonoperating Income (Expense)".to_string()),
                units: HashMap::from([(
                    "USD".to_string(),
                    vec![fact("2025-01-01", "2025-12-31", 5.0, "10-K", "2026-01-01", "a1")],
                )]),
            },
        );
        us_gaap.insert(
            "DisposalGroupIncludingDiscontinuedOperationOperatingIncomeLoss".to_string(),
            Concept {
                label: Some("Disposal Group, Including Discontinued Operation, Operating Income (Loss)".to_string()),
                units: HashMap::from([(
                    "USD".to_string(),
                    vec![fact("2025-01-01", "2025-12-31", 9.0, "10-K", "2026-01-01", "a2")],
                )]),
            },
        );
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::from([("us-gaap".to_string(), us_gaap)]) };
        assert!(candidates(&cf, by_key("operating_income").unwrap(), 20).is_empty());
    }

    /// U-Haul's `eps_diluted` candidates also included dividends-per-share tags; excluding
    /// those leaves only the real one.
    #[test]
    fn candidates_excludes_dividends_per_share_tags() {
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "IncomeLossFromContinuingOperationsPerDilutedShare".to_string(),
            Concept {
                label: Some("Income (Loss) from Continuing Operations, Per Diluted Share".to_string()),
                units: HashMap::from([("USD/shares".to_string(), vec![fact("2025-01-01", "2025-12-31", 2.5, "10-K", "2026-01-01", "b1")])]),
            },
        );
        us_gaap.insert(
            "CommonStockDividendsPerShareDeclared".to_string(),
            Concept {
                label: Some("Common Stock, Dividends, Per Share, Declared".to_string()),
                units: HashMap::from([("USD/shares".to_string(), vec![fact("2025-01-01", "2025-12-31", 0.5, "10-K", "2026-01-01", "b2")])]),
            },
        );
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::from([("us-gaap".to_string(), us_gaap)]) };
        let c = candidates(&cf, by_key("eps_diluted").unwrap(), 20);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].tag, "IncomeLossFromContinuingOperationsPerDilutedShare");
    }

    /// TETH (an ETF/investment company): `InvestmentCompanyNetAssetValuePerSharePeriodIncreaseDecrease`
    /// matches `eps_diluted`'s "per share" keyword but is never EPS — excluded by prefix.
    /// A bare share-count tag (unit "shares", not "USD/shares") also matches by keyword but
    /// is never EPS either — excluded by the per-share unit requirement.
    #[test]
    fn eps_diluted_excludes_investment_company_prefix_and_bare_share_counts() {
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "InvestmentCompanyNetAssetValuePerSharePeriodIncreaseDecrease".to_string(),
            Concept {
                label: Some("Investment Company, Net Asset Value Per Share, Period Increase (Decrease)".to_string()),
                units: HashMap::from([("USD/shares".to_string(), vec![fact("2025-01-01", "2025-12-31", 1.1, "10-K", "2026-01-01", "e1")])]),
            },
        );
        us_gaap.insert(
            "WeightedAverageNumberOfDilutedSharesOutstanding".to_string(),
            Concept {
                label: Some("Weighted Average Number of Diluted Shares Outstanding".to_string()),
                units: HashMap::from([("shares".to_string(), vec![fact("2025-01-01", "2025-12-31", 1_000_000.0, "10-K", "2026-01-01", "e2")])]),
            },
        );
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::from([("us-gaap".to_string(), us_gaap)]) };
        assert!(candidates(&cf, by_key("eps_diluted").unwrap(), 20).is_empty());
    }

    /// LPA: `ifrs-full:ProfitLossFromOperatingActivities` (operating profit) matches
    /// `operating_cash_flow`'s "operating activities" keyword, but it's not a cash-flow tag —
    /// `operating_cash_flow` requires "cash" in the tag name.
    #[test]
    fn operating_cash_flow_requires_cash_in_tag_name() {
        let mut ifrs = HashMap::new();
        ifrs.insert(
            "ProfitLossFromOperatingActivities".to_string(),
            Concept {
                label: Some("Profit (Loss) from Operating Activities".to_string()),
                units: HashMap::from([("USD".to_string(), vec![fact("2025-01-01", "2025-12-31", 5.0, "20-F", "2026-01-01", "f1")])]),
            },
        );
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::from([("ifrs-full".to_string(), ifrs)]) };
        assert!(candidates(&cf, by_key("operating_cash_flow").unwrap(), 20).is_empty());
    }

    /// Banks repeatedly offered `NoninterestIncomeOtherOperatingIncome` as the only
    /// `operating_income` candidate — a breakdown line within noninterest income, not operating
    /// income for the bank as a whole.
    #[test]
    fn operating_income_excludes_noninterest_income_breakdown() {
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "NoninterestIncomeOtherOperatingIncome".to_string(),
            Concept {
                label: Some("Noninterest Income, Other Operating Income".to_string()),
                units: HashMap::from([("USD".to_string(), vec![fact("2025-01-01", "2025-12-31", 9_944_000.0, "10-K", "2026-01-01", "g1")])]),
            },
        );
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::from([("us-gaap".to_string(), us_gaap)]) };
        assert!(candidates(&cf, by_key("operating_income").unwrap(), 20).is_empty());
    }

    /// NatWest and UBS offered `ifrs-full:RevenueAndOperatingIncome` as an `operating_income`
    /// candidate, and Nebius picked it — despite its name, it's a revenue total ("total income"),
    /// not operating income.
    #[test]
    fn operating_income_excludes_revenue_and_operating_income_tag() {
        let mut ifrs = HashMap::new();
        ifrs.insert(
            "RevenueAndOperatingIncome".to_string(),
            Concept {
                label: Some("Revenue and Operating Income".to_string()),
                units: HashMap::from([("GBP".to_string(), vec![fact("2025-01-01", "2025-12-31", 14_000.0, "20-F", "2026-01-01", "i1")])]),
            },
        );
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::from([("ifrs-full".to_string(), ifrs)]) };
        assert!(candidates(&cf, by_key("operating_income").unwrap(), 20).is_empty());
    }

    /// `ifrs-full:RevenueAndOperatingIncome` is still a usable last resort for `revenue` itself
    /// (some banks report a "total income" line in place of a plain revenue tag) — only when
    /// nothing earlier in the priority list has a value.
    #[test]
    fn revenue_falls_back_to_revenue_and_operating_income_tag() {
        let mut ifrs = HashMap::new();
        ifrs.insert(
            "RevenueAndOperatingIncome".to_string(),
            Concept {
                label: Some("Revenue and Operating Income".to_string()),
                units: HashMap::from([("GBP".to_string(), vec![fact("2025-01-01", "2025-12-31", 14_000.0, "20-F", "2026-01-01", "i2")])]),
            },
        );
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::from([("ifrs-full".to_string(), ifrs)]) };
        let pts = extract_priority(&cf, by_key("revenue").unwrap());
        assert_eq!(pts.len(), 1);
        assert_eq!(pts[0].tag, "RevenueAndOperatingIncome");
        assert_eq!(pts[0].value, 14_000.0);
    }

    /// Banks/investment companies offered securities-transaction cash-flow lines (proceeds,
    /// payments, gains/losses on sales) as `revenue` candidates — they match "revenue"/"sales"
    /// in some labels but are investing-activity cash flows, not revenue.
    #[test]
    fn revenue_excludes_securities_transaction_cash_flow_lines() {
        let mut us_gaap = HashMap::new();
        us_gaap.insert(
            "ProceedsFromSalesOfInvestments".to_string(),
            Concept {
                label: Some("Proceeds from Sales of Investments".to_string()),
                units: HashMap::from([("USD".to_string(), vec![fact("2025-01-01", "2025-12-31", 1.0, "10-K", "2026-01-01", "h1")])]),
            },
        );
        us_gaap.insert(
            "GainsLossesOnSalesOfAssetsNet".to_string(),
            Concept {
                label: Some("Gains (Losses) on Sales of Assets, Net".to_string()),
                units: HashMap::from([("USD".to_string(), vec![fact("2025-01-01", "2025-12-31", 2.0, "10-K", "2026-01-01", "h2")])]),
            },
        );
        let cf = CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::from([("us-gaap".to_string(), us_gaap)]) };
        assert!(candidates(&cf, by_key("revenue").unwrap(), 20).is_empty());
    }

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

    /// A 20-F's native-currency tag with more annual history wins over a USD convenience
    /// translation that only covers the latest year-end (TSM case).
    #[test]
    fn unit_with_more_annual_history_wins_over_usd() {
        let mut units = HashMap::new();
        units.insert("USD".to_string(), vec![fact("2025-01-01", "2025-12-31", 100.0, "20-F", "2026-04-16", "u1")]);
        units.insert(
            "TWD".to_string(),
            vec![
                fact("2023-01-01", "2023-12-31", 2000.0, "20-F", "2024-03-01", "t1"),
                fact("2024-01-01", "2024-12-31", 2200.0, "20-F", "2025-03-01", "t2"),
                fact("2025-01-01", "2025-12-31", 2400.0, "20-F", "2026-04-16", "t3"),
            ],
        );
        let concept = Concept { label: None, units };
        let (unit, series) = annual_series(&concept, Kind::Duration, false).unwrap();
        assert_eq!(unit, "TWD");
        assert_eq!(series.len(), 3);
    }

    /// Equal annual history and latest end: USD breaks the tie.
    #[test]
    fn unit_tie_breaks_to_usd() {
        let mut units = HashMap::new();
        units.insert("EUR".to_string(), vec![fact("2025-01-01", "2025-12-31", 10.0, "20-F", "2026-04-16", "e1")]);
        units.insert("USD".to_string(), vec![fact("2025-01-01", "2025-12-31", 11.0, "20-F", "2026-04-16", "u1")]);
        let concept = Concept { label: None, units };
        let (unit, _) = annual_series(&concept, Kind::Duration, false).unwrap();
        assert_eq!(unit, "USD");
    }

    /// A per-share value restated to ~1/3 in a later filing is treated as an unadjusted
    /// 3-for-1 split, and divided out of the older ending that was never restated (WMT case).
    #[test]
    fn stock_split_adjusts_older_unrestated_eps() {
        let mut units = HashMap::new();
        units.insert(
            "USD/shares".to_string(),
            vec![
                fact("2020-02-01", "2021-01-31", 4.75, "10-K", "2021-03-20", "a1"),
                fact("2021-02-01", "2022-01-31", 4.86, "10-K", "2022-03-20", "a2"),
                fact("2021-02-01", "2022-01-31", 1.62, "10-K", "2024-03-20", "a3"),
                fact("2023-02-01", "2024-01-31", 2.00, "10-K", "2024-03-20", "a4"),
            ],
        );
        let concept = Concept { label: None, units };
        let (_, series) = annual_series(&concept, Kind::Duration, true).unwrap();
        let v2021 = series[&NaiveDate::from_ymd_opt(2021, 1, 31).unwrap()].value;
        assert!((v2021 - 4.75 / 3.0).abs() < 1e-9, "got {v2021}");
        let v2022 = series[&NaiveDate::from_ymd_opt(2022, 1, 31).unwrap()].value;
        assert_eq!(v2022, 1.62);
        let v2024 = series[&NaiveDate::from_ymd_opt(2024, 1, 31).unwrap()].value;
        assert_eq!(v2024, 2.00);
    }

    /// Two splits over the company's history (AAPL case: 7-for-1 in 2014, 4-for-1 in 2020):
    /// an ending before both must be divided by their product, not just the nearer one, and
    /// a company's own years, each independently restated for the same later split, must not
    /// cause it to be divided twice.
    #[test]
    fn two_splits_compound_without_double_counting() {
        let mut units = HashMap::new();
        units.insert(
            "USD/shares".to_string(),
            vec![
                // FY2012: only ever reported once, before either split.
                fact("2011-10-01", "2012-09-29", 44.15, "10-K", "2012-11-01", "p1"),
                // FY2013: restated once, for the 2014 7-for-1 split only.
                fact("2012-10-01", "2013-09-28", 39.75, "10-K", "2013-11-01", "p2"),
                fact("2012-10-01", "2013-09-28", 5.68, "10-K", "2014-11-01", "p3"),
                // FY2017: only ever reported once, after the 2014 split but before the 2020 one.
                fact("2016-10-01", "2017-09-30", 9.21, "10-K", "2017-11-01", "p4"),
                // FY2019: restated once, for the 2020 4-for-1 split only.
                fact("2018-10-01", "2019-09-28", 11.91, "10-K", "2019-11-01", "p5"),
                fact("2018-10-01", "2019-09-28", 2.97, "10-K", "2020-11-01", "p6"),
            ],
        );
        let concept = Concept { label: None, units };
        let (_, series) = annual_series(&concept, Kind::Duration, true).unwrap();
        let v2012 = series[&NaiveDate::from_ymd_opt(2012, 9, 29).unwrap()].value;
        assert!((v2012 - 44.15 / 7.0 / 4.0).abs() < 1e-9, "got {v2012}");
        let v2013 = series[&NaiveDate::from_ymd_opt(2013, 9, 28).unwrap()].value;
        assert!((v2013 - 5.68 / 4.0).abs() < 1e-9, "got {v2013}");
        let v2017 = series[&NaiveDate::from_ymd_opt(2017, 9, 30).unwrap()].value;
        assert!((v2017 - 9.21 / 4.0).abs() < 1e-9, "got {v2017}");
        let v2019 = series[&NaiveDate::from_ymd_opt(2019, 9, 28).unwrap()].value;
        assert_eq!(v2019, 2.97);
    }

    /// `merge_xbrl` adds the missing later year, but leaves an already-tracked year alone —
    /// even one the instance document also repeats as a comparative figure (TSM case: its
    /// FY2025 20-F also restates FY2023/FY2024, which companyfacts already has correctly).
    #[test]
    fn merge_xbrl_only_adds_years_after_cutoff() {
        let mut cf = CompanyFacts { cik: None, entity_name: String::new(), facts: HashMap::new() };
        let parsed = vec![
            crate::xbrl::ParsedFact {
                taxonomy: "ifrs-full".into(),
                tag: "RevenueFromContractsWithCustomers".into(),
                unit: "TWD".into(),
                start: Some("2024-01-01".into()),
                end: "2024-12-31".into(),
                val: 2894310000000.0,
            },
            crate::xbrl::ParsedFact {
                taxonomy: "ifrs-full".into(),
                tag: "RevenueFromContractsWithCustomers".into(),
                unit: "TWD".into(),
                start: Some("2025-01-01".into()),
                end: "2025-12-31".into(),
                val: 3809054300000.0,
            },
        ];
        merge_xbrl(&mut cf, &parsed, "20-F", "2026-04-16", "acc-1", NaiveDate::from_ymd_opt(2024, 12, 31));
        let concept = concept(&cf, "ifrs-full", "RevenueFromContractsWithCustomers").unwrap();
        let (_, series) = annual_series(concept, Kind::Duration, false).unwrap();
        assert_eq!(series.len(), 1);
        assert!(series.contains_key(&NaiveDate::from_ymd_opt(2025, 12, 31).unwrap()));
        assert!(!series.contains_key(&NaiveDate::from_ymd_opt(2024, 12, 31).unwrap()));
    }

    /// Without `per_share`, a restated value is still picked by latest-filed-wins, but no
    /// ratio is applied to older endings.
    #[test]
    fn split_not_applied_when_not_per_share() {
        let mut units = HashMap::new();
        units.insert(
            "USD".to_string(),
            vec![
                fact("2020-01-01", "2020-12-31", 300.0, "10-K", "2021-02-01", "a1"),
                fact("2021-01-01", "2021-12-31", 310.0, "10-K", "2022-02-01", "a2"),
                fact("2021-01-01", "2021-12-31", 103.0, "10-K", "2024-02-01", "a3"),
            ],
        );
        let concept = Concept { label: None, units };
        let (_, series) = annual_series(&concept, Kind::Duration, false).unwrap();
        let v2020 = series[&NaiveDate::from_ymd_opt(2020, 12, 31).unwrap()].value;
        assert_eq!(v2020, 300.0);
    }
}
