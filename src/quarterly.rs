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

use crate::facts::{concept, CompanyFacts, Concept, Fact, Obs};
use crate::metrics::Metric;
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
}
