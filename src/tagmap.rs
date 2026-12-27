//! tag_map.csv — per-company tag decisions that cannot be recomputed for free
//! (LLM answers, or manual overrides). Committed to git so changes show up as diffs.
//!
//! Columns: cik,metric,taxonomy,tag,source,model,decided_at,reason,match
//!   tag = "NONE"  → this company has no such metric; don't ask again.
//!   source = "llm" | "manual"   (edit a row by hand and set source=manual to override)
//!   reason = whatever the LLM gave for its answer ("" for a manual row)
//!   match = the LLM's own judgment of how `tag` relates to the metric: "exact" | "component" |
//!     "approximation" | "none" (see `llm::Match`; `tag` is already NONE whenever it wasn't
//!     "exact"). Reads as "approximation" for a manual row or a row saved before this column
//!     existed — this column replaced the old boolean `is_exact` (2026-12-27).

use crate::llm::Match;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const NONE_TAG: &str = "NONE";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Row {
    pub cik: u64,
    pub metric: String,
    pub taxonomy: String,
    pub tag: String,
    pub source: String,
    pub model: String,
    pub decided_at: String,
    /// Reads "" for a row saved before this column existed, or a manual override.
    #[serde(default)]
    pub reason: String,
    /// Reads as `Match::Approximation` for a row saved before this column existed (it was
    /// called `is_exact` then), or for a manual override.
    #[serde(default, rename = "match")]
    pub tag_match: Match,
}

#[derive(Default)]
pub struct TagMap {
    rows: BTreeMap<(u64, String), Row>,
}

impl TagMap {
    pub fn load(path: &Path) -> Result<Self> {
        let mut map = TagMap::default();
        if !path.exists() {
            return Ok(map);
        }
        let mut rdr = csv::Reader::from_path(path).with_context(|| format!("open {path:?}"))?;
        for row in rdr.deserialize() {
            let row: Row = row.context("bad row in tag_map.csv")?;
            map.rows.insert((row.cik, row.metric.clone()), row);
        }
        Ok(map)
    }

    /// Sorted by (cik, metric) so git diffs stay small.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut w = csv::Writer::from_path(path)?;
        for row in self.rows.values() {
            w.serialize(row)?;
        }
        w.flush()?;
        Ok(())
    }

    pub fn get(&self, cik: u64, metric: &str) -> Option<&Row> {
        self.rows.get(&(cik, metric.to_string()))
    }

    pub fn insert(&mut self, row: Row) {
        // Never let an LLM answer overwrite a manual decision.
        if let Some(old) = self.rows.get(&(row.cik, row.metric.clone())) {
            if old.source == "manual" && row.source != "manual" {
                return;
            }
        }
        self.rows.insert((row.cik, row.metric.clone()), row);
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_manual_wins() {
        let path = std::env::temp_dir().join("edgar_tagmap_test.csv");
        let mut m = TagMap::default();
        let row = |src: &str, tag: &str| Row {
            cik: 1,
            metric: "revenue".into(),
            taxonomy: "us-gaap".into(),
            tag: tag.into(),
            source: src.into(),
            model: "".into(),
            decided_at: "2026-11-28".into(),
            reason: "".into(),
            tag_match: Match::Exact,
        };
        m.insert(row("manual", "Revenues"));
        m.insert(row("llm", "Other"));
        m.save(&path).unwrap();
        let m2 = TagMap::load(&path).unwrap();
        assert_eq!(m2.get(1, "revenue").unwrap().tag, "Revenues");
        assert_eq!(m2.len(), 1);
    }

    /// A tag_map.csv saved before the `reason` column existed must still load.
    #[test]
    fn loads_old_csv_without_reason_column() {
        let path = std::env::temp_dir().join("edgar_tagmap_test_no_reason.csv");
        std::fs::write(&path, "cik,metric,taxonomy,tag,source,model,decided_at\n2,revenue,us-gaap,Revenues,manual,,2026-11-28\n").unwrap();
        let m = TagMap::load(&path).unwrap();
        let row = m.get(2, "revenue").unwrap();
        assert_eq!(row.tag, "Revenues");
        assert_eq!(row.reason, "");
        assert_eq!(row.tag_match, Match::Approximation);
    }

    /// A tag_map.csv saved before `is_exact` was replaced by `match` (2026-12-27) must still
    /// load — the old boolean column is simply ignored, and the missing `match` column falls
    /// back to the same conservative default `is_exact: false` used to.
    #[test]
    fn loads_old_csv_with_is_exact_column() {
        let path = std::env::temp_dir().join("edgar_tagmap_test_is_exact.csv");
        std::fs::write(
            &path,
            "cik,metric,taxonomy,tag,source,model,decided_at,reason,is_exact\n3,revenue,us-gaap,Revenues,llm,some-model,2026-12-01,why,true\n",
        )
        .unwrap();
        let m = TagMap::load(&path).unwrap();
        let row = m.get(3, "revenue").unwrap();
        assert_eq!(row.tag, "Revenues");
        assert_eq!(row.reason, "why");
        assert_eq!(row.tag_match, Match::Approximation);
    }
}
