//! SEC `submissions.zip`: per-company `sic`/`sicDescription`/`exchanges`, used to enrich
//! `companies` and to build `peers` (src/peers.rs).
//!
//! Each company's own file is `CIK##########.json` (10-digit, zero-padded CIK) at the top of
//! the zip. A company with a long filing history also has continuation files for
//! `filings.files` — `CIK##########-submissions-001.json` and so on — holding only older filing
//! metadata, never `sic`/`sicDescription`/`exchanges`. `load` below looks up a company's data by
//! building that exact top-level filename and reading only it, so a continuation file is never
//! opened at all (no filtering needed — there's nothing in the zip's file list to filter).

use serde::Deserialize;
use std::io::Read;
use std::path::Path;

#[derive(Deserialize, Default, Debug, PartialEq)]
pub struct Submission {
    #[serde(default)]
    pub sic: Option<String>,
    #[serde(default, rename = "sicDescription")]
    pub sic_description: Option<String>,
    /// A company can be cross-listed on more than one exchange; a delisted or OTC company's
    /// entry can carry `null`. Both are real shapes seen in `submissions.zip`, not hypothetical.
    #[serde(default)]
    pub exchanges: Vec<Option<String>>,
}

impl Submission {
    /// Non-empty exchange names, comma-joined (most companies have exactly one).
    pub fn exchange(&self) -> String {
        self.exchanges.iter().flatten().filter(|e| !e.is_empty()).cloned().collect::<Vec<_>>().join(", ")
    }
}

/// The exact top-level filename for one company's submissions entry — never a
/// `-submissions-NNN.json` continuation file.
pub fn file_name(cik: u64) -> String {
    format!("CIK{cik:010}.json")
}

pub fn open(path: &Path) -> anyhow::Result<zip::ZipArchive<std::fs::File>> {
    Ok(zip::ZipArchive::new(std::fs::File::open(path)?)?)
}

/// Reads one company's submissions entry out of an already-open `submissions.zip`, by CIK.
/// `None` if the company isn't in this zip, or its entry doesn't parse.
pub fn load(archive: &mut zip::ZipArchive<std::fs::File>, cik: u64) -> Option<Submission> {
    let mut entry = archive.by_name(&file_name(cik)).ok()?;
    let mut buf = String::new();
    entry.read_to_string(&mut buf).ok()?;
    serde_json::from_str(&buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_is_always_ten_digit_zero_padded() {
        assert_eq!(file_name(320193), "CIK0000320193.json");
        assert_eq!(file_name(1046179), "CIK0001046179.json");
    }

    #[test]
    fn parses_sic_and_description_and_single_exchange() {
        let s: Submission = serde_json::from_str(
            r#"{"cik":"320193","sic":"3571","sicDescription":"Electronic Computers",
                "name":"Apple Inc.","tickers":["AAPL"],"exchanges":["Nasdaq"],
                "filings":{"recent":{},"files":[]}}"#,
        )
        .unwrap();
        assert_eq!(s.sic.as_deref(), Some("3571"));
        assert_eq!(s.sic_description.as_deref(), Some("Electronic Computers"));
        assert_eq!(s.exchange(), "Nasdaq");
    }

    /// Cross-listed companies carry more than one exchange; a `null` entry (seen for some
    /// delisted/OTC companies) must be dropped, not turned into the literal string "null".
    #[test]
    fn exchange_joins_multiple_and_drops_nulls() {
        let s = Submission {
            sic: Some("3674".into()),
            sic_description: Some("Semiconductors & Related Devices".into()),
            exchanges: vec![Some("NYSE".into()), None, Some("Taipei".into())],
        };
        assert_eq!(s.exchange(), "NYSE, Taipei");
    }

    #[test]
    fn missing_fields_default_to_empty() {
        let s: Submission = serde_json::from_str(r#"{"cik":"1"}"#).unwrap();
        assert_eq!(s.sic, None);
        assert_eq!(s.sic_description, None);
        assert_eq!(s.exchange(), "");
    }
}
