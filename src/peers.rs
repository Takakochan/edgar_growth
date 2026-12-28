//! Peer selection: for a company, up to 4 same-industry companies ranked by how close their
//! total assets are (converted to USD — see `fx.rs` — so currency never pollutes the
//! comparison), widening the SIC match (4 digits → 3 → 2) only as far as needed to fill 4, and
//! never picking two companies that both plainly report the same business (a subsidiary and its
//! parent, say) twice.

use std::collections::HashMap;

/// A company's total assets, in USD. `UnknownCurrency` means the company does have a total
/// assets figure, but `fx.rs` had no rate for its reporting currency — still usable as a peer
/// (just not meaningfully rankable by closeness), unlike `None` on `CompanyInfo::assets_usd`,
/// which means no total-assets figure exists at all and excludes the company outright.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum AssetUsd {
    Known(f64),
    UnknownCurrency,
}

/// One company as `compute_peers` needs to see it: enough to match by SIC, rank by assets, and
/// recognize a near-duplicate (a subsidiary reported separately from its parent, say).
#[derive(Clone)]
pub struct CompanyInfo {
    pub cik: u64,
    /// SIC code, as SEC gives it — normally 4 digits, always non-empty here (the caller filters
    /// out companies with no SIC before calling `compute_peers`).
    pub sic: String,
    /// Latest total assets, converted to USD. `None` excludes a company from being anyone's
    /// peer, and from having peers computed for it, the same as before `fx.rs` existed.
    pub assets_usd: Option<AssetUsd>,
    /// Latest revenue, converted to USD, or `None` if there's no revenue figure or its currency
    /// has no known rate — used only for near-duplicate detection, never for ranking.
    pub revenue_usd: Option<f64>,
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

fn known_assets(c: &CompanyInfo) -> Option<f64> {
    match c.assets_usd {
        Some(AssetUsd::Known(v)) if v > 0.0 => Some(v),
        _ => None,
    }
}

/// A company with *some* total-assets figure, known-currency or not — the bucketing/eligibility
/// check. (Distinct from `known_assets`, which only the ranking distance uses.)
fn is_usable(c: &CompanyInfo) -> bool {
    match c.assets_usd {
        Some(AssetUsd::Known(v)) => v > 0.0,
        Some(AssetUsd::UnknownCurrency) => true,
        None => false,
    }
}

fn prefix(sic: &str, len: usize) -> Option<&str> {
    (sic.chars().count() >= len).then(|| &sic[..len])
}

/// Buckets `pool` by SIC prefix, for one prefix length — built once and reused across every
/// target at that length, so this stays roughly O(pool size) instead of O(targets × pool size).
fn bucket_by_prefix(pool: &[CompanyInfo], len: usize) -> HashMap<&str, Vec<&CompanyInfo>> {
    let mut out: HashMap<&str, Vec<&CompanyInfo>> = HashMap::new();
    for c in pool {
        if !is_usable(c) {
            continue;
        }
        if let Some(p) = prefix(&c.sic, len) {
            out.entry(p).or_default().push(c);
        }
    }
    out
}

/// Orders candidates for one target: known-USD assets before unknown-currency ones (so an
/// unknown-currency company is always "ranked last" within its SIC level, per CLAUDE.md); within
/// the known group, closest `ln(assets)` to the target's first if the target's own assets are
/// known-USD too, else a stable order (by cik) since no meaningful distance exists. Unknown
/// candidates are likewise ordered by cik — there's nothing to rank them by either way.
fn candidate_key(target_log: Option<f64>, c: &CompanyInfo) -> (u8, f64, u64) {
    match known_assets(c) {
        Some(v) => {
            let dist = target_log.map(|tl| (v.ln() - tl).abs()).unwrap_or(0.0);
            (0, dist, c.cik)
        }
        None => (1, 0.0, c.cik),
    }
}

fn within_pct(x: f64, y: f64, pct: f64) -> bool {
    let base = x.abs().max(y.abs());
    if base == 0.0 { x == y } else { (x - y).abs() / base <= pct }
}

/// Two companies count as the same business reported twice (e.g. a subsidiary filed separately
/// from its parent) when both their USD total assets and USD revenue are within 1% of each
/// other. If either figure is missing or unrankable for either company, they're never treated as
/// duplicates on that basis alone — this only fires when there's enough data to be sure.
fn near_duplicate(a: &CompanyInfo, b: &CompanyInfo) -> bool {
    let assets_close = match (known_assets(a), known_assets(b)) {
        (Some(x), Some(y)) => within_pct(x, y, 0.01),
        _ => false,
    };
    let revenue_close = match (a.revenue_usd, b.revenue_usd) {
        (Some(x), Some(y)) => within_pct(x, y, 0.01),
        _ => false,
    };
    assets_close && revenue_close
}

/// For each company in `targets`, up to 4 peers drawn from `pool` (which may, and normally
/// does, overlap with `targets` — a company can be both). Only `pool` entries with a usable
/// `assets_usd` (known or unknown-currency, just not entirely missing) are ever candidates; a
/// target with no total-assets figure at all gets no peer rows, for the same reason.
///
/// For each target, first takes same-4-digit-SIC companies, ranked as `candidate_key` describes;
/// if that doesn't reach 4 (after skipping near-duplicates — see `near_duplicate` — of the
/// target itself or of a peer already chosen), widens to the shared 3-digit prefix, then 2-digit,
/// stopping as soon as 4 are found or the 2-digit level is exhausted. A target is never its own
/// peer.
pub fn compute_peers(targets: &[CompanyInfo], pool: &[CompanyInfo]) -> Vec<PeerRow> {
    let buckets: [(&'static str, HashMap<&str, Vec<&CompanyInfo>>); 3] =
        [("sic4", bucket_by_prefix(pool, 4)), ("sic3", bucket_by_prefix(pool, 3)), ("sic2", bucket_by_prefix(pool, 2))];

    let mut rows = Vec::new();
    for t in targets {
        if !is_usable(t) {
            continue;
        }
        let t_log = known_assets(t).map(f64::ln);
        let mut chosen: Vec<&CompanyInfo> = Vec::new();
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
                .filter(|c| c.cik != t.cik && !chosen.iter().any(|x| x.cik == c.cik))
                .collect();
            ranked.sort_by(|a, b| {
                let (ga, da, cika) = candidate_key(t_log, a);
                let (gb, db_, cikb) = candidate_key(t_log, b);
                ga.cmp(&gb).then(da.total_cmp(&db_)).then(cika.cmp(&cikb))
            });
            for c in ranked {
                if chosen.len() >= 4 {
                    break 'levels;
                }
                if near_duplicate(t, c) || chosen.iter().any(|x| near_duplicate(x, c)) {
                    continue;
                }
                chosen.push(c);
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
        CompanyInfo { cik, sic: sic.to_string(), assets_usd: Some(AssetUsd::Known(assets)), revenue_usd: None }
    }

    fn c_with_revenue(cik: u64, sic: &str, assets: f64, revenue: f64) -> CompanyInfo {
        CompanyInfo { cik, sic: sic.to_string(), assets_usd: Some(AssetUsd::Known(assets)), revenue_usd: Some(revenue) }
    }

    fn c_unknown_currency(cik: u64, sic: &str) -> CompanyInfo {
        CompanyInfo { cik, sic: sic.to_string(), assets_usd: Some(AssetUsd::UnknownCurrency), revenue_usd: None }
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

    /// A target with no total-assets figure at all gets no peer rows — there's nothing to rank
    /// candidates against.
    #[test]
    fn target_without_usable_assets_gets_no_peers() {
        let pool = vec![c(2, "3571", 1000.0), c(3, "3571", 1200.0)];
        for bad in [None, Some(AssetUsd::Known(0.0)), Some(AssetUsd::Known(-5.0))] {
            let target = CompanyInfo { cik: 1, sic: "3571".to_string(), assets_usd: bad, revenue_usd: None };
            assert!(compute_peers(std::slice::from_ref(&target), &pool).is_empty(), "{bad:?}");
        }
    }

    /// A pool candidate with no total-assets figure at all is never picked as a peer, even if its
    /// SIC matches exactly — same reasoning, nothing to rank it by.
    #[test]
    fn pool_candidate_without_usable_assets_is_never_picked() {
        let target = c(1, "3571", 1000.0);
        let pool = vec![
            CompanyInfo { cik: 2, sic: "3571".to_string(), assets_usd: None, revenue_usd: None },
            CompanyInfo { cik: 3, sic: "3571".to_string(), assets_usd: Some(AssetUsd::Known(-1.0)), revenue_usd: None },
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

    /// An unknown-currency candidate is still usable (not excluded outright like "no data"), but
    /// is always ranked after every known-USD candidate at the same SIC level — even one much
    /// farther away in raw asset size than the target's own assets.
    #[test]
    fn unknown_currency_candidate_is_usable_but_ranked_last() {
        let target = c(1, "3571", 1000.0);
        let pool = vec![
            c(1, "3571", 1000.0),
            c_unknown_currency(2, "3571"),
            c(3, "3571", 100_000.0), // far away by assets, but a known currency — still ranked before #2
        ];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        assert_eq!(rows.iter().map(|r| r.peer_cik).collect::<Vec<_>>(), vec![3, 2]);
    }

    /// When the target itself has an unknown-currency total-assets figure, there's no meaningful
    /// distance to rank known-USD candidates by, but they must still come before unknown-currency
    /// ones (showing a real, comparable figure is still better than another unknown one).
    #[test]
    fn target_with_unknown_currency_still_prefers_known_usd_candidates() {
        let target = c_unknown_currency(1, "3571");
        let pool = vec![c_unknown_currency(2, "3571"), c(3, "3571", 500.0)];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        assert_eq!(rows.iter().map(|r| r.peer_cik).collect::<Vec<_>>(), vec![3, 2]);
    }

    /// A candidate with near-identical USD assets and revenue (within 1%) to the *target itself*
    /// is skipped — e.g. a subsidiary reported separately from a parent that is itself the
    /// company being compared against. A candidate that's merely close on assets, but not
    /// revenue, is not a duplicate and is still picked.
    #[test]
    fn skips_a_near_duplicate_of_the_target_itself() {
        let target = c_with_revenue(1, "3571", 1000.0, 1000.0);
        let pool = vec![
            c_with_revenue(1, "3571", 1000.0, 1000.0),
            c_with_revenue(2, "3571", 1005.0, 503.0), // assets near target, revenue is not — kept
            c_with_revenue(3, "3571", 1005.0, 1003.0), // both near target — a duplicate, skipped
            c_with_revenue(4, "3571", 5000.0, 5000.0), // clearly distinct
        ];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        let order: Vec<u64> = rows.iter().map(|r| r.peer_cik).collect();
        assert_eq!(order, vec![2, 4], "cik 3 is a near-duplicate of the target (cik 1) and must be skipped");
    }

    /// Two *candidates* that are near-identical to each other (within 1% on both assets and
    /// revenue), but not to the target, are still deduplicated against each other: only the
    /// first-ranked one is kept, and a clearly distinct third company still fills the next slot.
    #[test]
    fn skips_a_near_duplicate_of_an_already_chosen_peer() {
        // Revenue far from every candidate's, so dedup-against-the-target never fires here —
        // this test is only about two candidates duplicating each other.
        let target = c_with_revenue(1, "3571", 1000.0, 999_999.0);
        let pool = vec![
            c_with_revenue(2, "3571", 1000.0, 1000.0), // closest to target's assets — ranked first
            c_with_revenue(3, "3571", 1005.0, 1003.0), // near-duplicate of cik 2, not of the target
            c_with_revenue(4, "3571", 5000.0, 5000.0), // clearly distinct from everything
        ];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        let order: Vec<u64> = rows.iter().map(|r| r.peer_cik).collect();
        assert_eq!(order, vec![2, 4], "cik 3 is a near-duplicate of the already-chosen cik 2 and must be skipped");
    }

    /// A near-identical asset figure alone is not enough to call two companies duplicates —
    /// revenue must also be close, so two real same-size peers with different revenue both stay.
    #[test]
    fn similar_assets_alone_do_not_trigger_dedup() {
        let target = c_with_revenue(1, "3571", 1000.0, 1000.0);
        let pool = vec![
            c_with_revenue(1, "3571", 1000.0, 1000.0),
            c_with_revenue(2, "3571", 1005.0, 500.0), // same assets ballpark, very different revenue
            c_with_revenue(3, "3571", 1006.0, 9000.0),
        ];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        assert_eq!(rows.len(), 2, "neither candidate is a duplicate of the other — revenue differs too much");
    }

    /// Dedup never fires on missing revenue data alone — without enough information to confirm a
    /// match, two companies with merely similar assets are left as distinct peers.
    #[test]
    fn missing_revenue_data_never_triggers_dedup() {
        let target = c(1, "3571", 1000.0);
        let pool = vec![c(1, "3571", 1000.0), c(2, "3571", 1005.0), c(3, "3571", 1006.0)];
        let rows = compute_peers(std::slice::from_ref(&target), &pool);
        assert_eq!(rows.len(), 2, "no revenue data for either candidate — assets closeness alone must not dedupe them");
    }
}
