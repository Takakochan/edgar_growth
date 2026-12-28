//! USD exchange rates, for comparing company sizes (total assets, revenue) across reporting
//! currencies without raw TWD/JPY/USD figures looking artificially "close" to each other.
//! `data_static/fx_usd.csv` is edited only by a human (CLAUDE.md: ingest only reads it); it's
//! committed (unlike `data/`) since it's a small, human-curated reference file, not generated.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

#[derive(Deserialize)]
struct FxRow {
    currency: String,
    usd_per_unit: f64,
    #[serde(default)]
    #[allow(dead_code)]
    as_of: String,
    #[serde(default)]
    #[allow(dead_code)]
    source: String,
}

/// Loads `data_static/fx_usd.csv` into a currency → USD-per-unit map. A missing file is not an
/// error — loop.sh's fixtures don't need one, and USD itself always converts at 1.0 regardless
/// of what the file contains (set below, overriding any USD row the file might also have).
pub fn load(path: &Path) -> Result<HashMap<String, f64>> {
    let mut rates = HashMap::new();
    if path.exists() {
        let mut rdr = csv::ReaderBuilder::new().comment(Some(b'#')).trim(csv::Trim::All).from_path(path)?;
        for row in rdr.deserialize::<FxRow>() {
            let row = row.with_context(|| format!("bad row in {path:?}"))?;
            rates.insert(row.currency, row.usd_per_unit);
        }
    }
    rates.insert("USD".to_string(), 1.0);
    Ok(rates)
}

/// Converts `value` (reported in `unit`) to USD, or `None` if `rates` has no entry for `unit` —
/// an unknown currency, not an error: the caller (peers::AssetUsd) decides what that means.
pub fn to_usd(rates: &HashMap<String, f64>, value: f64, unit: &str) -> Option<f64> {
    rates.get(unit).map(|r| value * r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_still_converts_usd_at_1_to_1() {
        let path = std::env::temp_dir().join("edgar_fx_test_missing_does_not_exist.csv");
        let _ = std::fs::remove_file(&path);
        let rates = load(&path).unwrap();
        assert_eq!(to_usd(&rates, 500.0, "USD"), Some(500.0));
        assert_eq!(to_usd(&rates, 500.0, "TWD"), None);
    }

    #[test]
    fn reads_rates_and_lets_a_usd_row_be_overridden_to_exactly_1() {
        let path = std::env::temp_dir().join(format!("edgar_fx_test_{}.csv", std::process::id()));
        std::fs::write(&path, "currency,usd_per_unit,as_of,source\nJPY,0.0067,2026-12-01,test\nUSD,0.9,2026-12-01,test\n").unwrap();
        let rates = load(&path).unwrap();
        assert_eq!(to_usd(&rates, 1000.0, "JPY"), Some(6.7));
        assert_eq!(to_usd(&rates, 1000.0, "USD"), Some(1000.0), "USD must always convert 1:1, even if the file says otherwise");
        let _ = std::fs::remove_file(&path);
    }
}
