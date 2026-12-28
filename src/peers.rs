//! Peer selection: for a company, up to 4 same-industry companies ranked by how close their
//! total assets are, widening the SIC match (4 digits → 3 → 2) only as far as needed to fill 4.

use std::collections::HashMap;

/// One company as `compute_peers` needs to see it: enough to match by SIC and rank by assets.
pub struct CompanyInfo {
    pub cik: u64,
    /// SIC code, as SEC gives it — normally 4 digits, always non-empty here (the caller filters
    /// out companies with no SIC before calling `compute_peers`).
    pub sic: String,
    /// Latest total assets, in whatever unit the company reports in — only ever compared across
    /// companies by log-distance (CLAUDE.md: never compare bank/non-bank currency amounts
    /// directly), never summed or otherwise combined. `None` (or non-positive) excludes a
    /// company from being anyone's peer, and from having peers computed for it.
    pub assets: Option<f64>,
}

pub struct PeerRow {
    pub cik: u64,
    pub peer_cik: u64,
    /// 1-based rank among this company's chosen peers (closest sic4 match first, then sic3
    /// fill-ins, then sic2 — not a global ranking across levels by asset-distance alone).
    pub rank: i32,
    pub level: &'static str,
    /// The actual SIC prefix the match was made on: the peer's (and the target's) SIC itself for
    /// `sic4`, or the shared 3- or 2-digit prefix for `sic3`/`sic2`.
    pub sic_used: String,
}

fn log_assets(c: &CompanyInfo) -> Option<f64> {
    c.assets.filter(|v| *v > 0.0).map(f64::ln)
}

fn prefix(sic: &str, len: usize) -> Option<&str> {
    (sic.chars().count() >= len).then(|| &sic[..len])
}

/// Buckets `pool` by SIC prefix, for one prefix length — built once and reused across every
/// target at that length, so this stays roughly O(pool size) instead of O(targets × pool size).
fn bucket_by_prefix(pool: &[CompanyInfo], len: usize) -> HashMap<&str, Vec<&CompanyInfo>> {
    let mut out: HashMap<&str, Vec<&CompanyInfo>> = HashMap::new();
    for c in pool {
        if log_assets(c).is_none() {
            continue;
        }
        if let Some(p) = prefix(&c.sic, len) {
            out.entry(p).or_default().push(c);
        }
    }
    out
}

/// For each company in `targets`, up to 4 peers drawn from `pool` (which may, and normally
/// does, overlap with `targets` — a company can be both). Only `pool` entries with a positive
/// `assets` are ever usable as a peer (nothing to rank an unknown total-assets figure by); a
/// target with no usable `assets` of its own gets no peer rows at all, for the same reason.
///
/// For each target, first takes same-4-digit-SIC companies, ranked by how close `ln(assets)` is
/// to the target's own; if that doesn't reach 4, widens to the shared 3-digit prefix (excluding
/// peers already chosen), then 2-digit, stopping as soon as 4 are found or the 2-digit level is
/// exhausted. A target is never its own peer.
pub fn compute_peers(targets: &[CompanyInfo], pool: &[CompanyInfo]) -> Vec<PeerRow> {
    let buckets: [(&'static str, HashMap<&str, Vec<&CompanyInfo>>); 3] =
        [("sic4", bucket_by_prefix(pool, 4)), ("sic3", bucket_by_prefix(pool, 3)), ("sic2", bucket_by_prefix(pool, 2))];

    let mut rows = Vec::new();
    for t in targets {
        let Some(t_log) = log_assets(t) else { continue };
        let mut chosen: Vec<u64> = Vec::new();
        'levels: for (level, bucket) in &buckets {
            if chosen.len() >= 4 {
                break;
            }
            let len = match *level {
                "sic4" => 4,
                "sic3" => 3,
                _ => 2,
            };
            let Some(p) = prefix(&t.sic, len) else { continue };
            let Some(candidates) = bucket.get(p) else { continue };
            let mut ranked: Vec<&CompanyInfo> = candidates
                .iter()
                .copied()
                .filter(|c| c.cik != t.cik && !chosen.contains(&c.cik))
                .collect();
            ranked.sort_by(|a, b| {
                let da = (log_assets(a).unwrap() - t_log).abs();
                let db = (log_assets(b).unwrap() - t_log).abs();
                da.total_cmp(&db).then(a.cik.cmp(&b.cik))
            });
            for c in ranked {
                if chosen.len() >= 4 {
                    break 'levels;
                }
                chosen.push(c.cik);
                rows.push(PeerRow {
                    cik: t.cik,
                    peer_cik: c.cik,
                    rank: chosen.len() as i32,
                    level,
                    sic_used: p.to_string(),
                });
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(cik: u64, sic: &str, assets: f64) -> CompanyInfo {
        CompanyInfo { cik, sic: sic.to_string(), assets: Some(assets) }
    }

    /// Enough same-4-digit-SIC peers exist: all 4 chosen are `sic4`, nearest assets first, and
    /// the target never appears among its own peers.
    #[test]
    fn fills_from_sic4_alone_when_there_are_enough() {
        let target = c(1, "3571", 1000.0);
        let pool = vec![
            c(1, "3571", 1000.0),
            c(2, "3571", 1100.0),  // closest
            c(3, "3571", 1400.0),  // 2nd closest
            c(4, "3571", 400.0),   // 3rd (ln-distance)
            c(5, "3571", 100_000.0), // farthest
            c(6, "9999", 1050.0),  // different industry entirely — must never be picked
        ];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|r| r.level == "sic4" && r.sic_used == "3571"));
        assert!(rows.iter().all(|r| r.peer_cik != r.cik), "a company must never be its own peer");
        let order: Vec<u64> = rows.iter().map(|r| r.peer_cik).collect();
        assert_eq!(order, vec![2, 3, 4, 5]);
        assert_eq!(rows.iter().map(|r| r.rank).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    }

    /// Only 2 same-4-digit-SIC peers exist — widens to the shared 3-digit prefix for the
    /// remaining 2 slots, without re-picking the sic4 ones, and the sic3 fill-ins are still
    /// ranked by asset closeness among themselves.
    #[test]
    fn widens_to_sic3_to_fill_remaining_slots() {
        let target = c(1, "3571", 1000.0);
        let pool = vec![
            c(1, "3571", 1000.0),
            c(2, "3571", 1100.0),
            c(3, "3579", 1200.0), // sic3 "357" match, closer
            c(4, "3576", 5000.0), // sic3 "357" match, farther
            c(5, "9999", 1000.0), // unrelated industry
        ];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        assert_eq!(rows.len(), 3, "only 2 and company itself — plus 2 sic3 fill-ins — exist as candidates");
        assert_eq!(rows[0].level, "sic4");
        assert_eq!(rows[0].peer_cik, 2);
        assert_eq!(rows[1].level, "sic3");
        assert_eq!(rows[1].sic_used, "357");
        assert_eq!(rows[1].peer_cik, 3, "closer sic3 candidate ranked before the farther one");
        assert_eq!(rows[2].peer_cik, 4);
        assert_eq!(rows.iter().map(|r| r.rank).collect::<Vec<_>>(), vec![1, 2, 3]);
    }

    /// Widens all the way to the 2-digit level when even the 3-digit prefix isn't enough.
    #[test]
    fn widens_to_sic2_when_sic3_still_is_not_enough() {
        let target = c(1, "3571", 1000.0);
        let pool = vec![
            c(1, "3571", 1000.0),
            c(2, "3599", 1200.0), // sic2 "35" match only (not sic3 "357")
        ];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].level, "sic2");
        assert_eq!(rows[0].sic_used, "35");
        assert_eq!(rows[0].peer_cik, 2);
    }

    /// A target with no usable assets (missing, zero, or negative) gets no peer rows at all —
    /// there's nothing to rank candidates against.
    #[test]
    fn target_without_usable_assets_gets_no_peers() {
        let pool = vec![c(2, "3571", 1000.0), c(3, "3571", 1200.0)];
        for bad in [None, Some(0.0), Some(-5.0)] {
            let target = CompanyInfo { cik: 1, sic: "3571".to_string(), assets: bad };
            assert!(compute_peers(std::slice::from_ref(&target), &pool).is_empty(), "{bad:?}");
        }
    }

    /// A pool candidate with no usable assets is never picked as a peer, even if its SIC matches
    /// exactly — same reasoning, nothing to rank it by.
    #[test]
    fn pool_candidate_without_usable_assets_is_never_picked() {
        let target = c(1, "3571", 1000.0);
        let pool = vec![
            CompanyInfo { cik: 2, sic: "3571".to_string(), assets: None },
            CompanyInfo { cik: 3, sic: "3571".to_string(), assets: Some(-1.0) },
            c(4, "3571", 1100.0),
        ];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].peer_cik, 4);
    }

    /// No candidate shares even the 2-digit SIC prefix: the target simply gets zero peers,
    /// rather than erroring or falling back to an unrelated industry.
    #[test]
    fn no_match_at_any_level_yields_no_peers() {
        let target = c(1, "3571", 1000.0);
        let pool = vec![c(2, "7372", 1000.0), c(3, "6021", 1000.0)];
        assert!(compute_peers(std::slice::from_ref(&target), &pool).is_empty());
    }
}
