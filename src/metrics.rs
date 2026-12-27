//! Which financial metrics we track, and the known XBRL tags for each (priority order).

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Flow over a period (income statement, cash flow): needs start/end, ~1 year.
    Duration,
    /// Point in time (balance sheet): end only.
    Instant,
}

pub struct Metric {
    pub key: &'static str,
    /// Plain-English description, shown to the LLM.
    pub description: &'static str,
    pub kind: Kind,
    /// Known tags in priority order. Merged per fiscal year: the first tag that has a value wins.
    pub tags: &'static [(&'static str, &'static str)],
    /// Lowercase substrings used to pick LLM candidates from a company's tag names / labels.
    pub keywords: &'static [&'static str],
    /// Lowercase substrings that disqualify a candidate even though it matched `keywords` —
    /// a breakdown/"other" line, a non-operating or discontinued item, is never the headline
    /// figure. AIG's and Associated Banc-Corp's `operating_income` jobs each had exactly one
    /// candidate, an "Other…" catch-all, and Nebius picked it instead of answering NONE.
    pub exclude: &'static [&'static str],
    /// Tag-name prefixes (case-insensitive) that disqualify a candidate, same idea as
    /// `exclude` but anchored to the start — checked alongside the universal "other" prefix.
    /// `eps_diluted` needs this: an investment company's NAV-per-share tag matches "per share"
    /// by keyword but is never EPS (TETH picked
    /// `InvestmentCompanyNetAssetValuePerSharePeriodIncreaseDecrease`).
    pub exclude_prefix: &'static [&'static str],
    /// If set, a candidate's tag must contain this substring (case-insensitive) — the positive
    /// counterpart to `exclude`. `operating_cash_flow` needs this: without it,
    /// `ifrs-full:ProfitLossFromOperatingActivities` (operating profit, not cash flow) matches
    /// on keywords alone (LPA picked it).
    pub require: Option<&'static str>,
    /// Per-share value: an unadjusted stock split found in a later filing's restatement is
    /// divided out of older, never-restated endings (see `facts::detect_split`). Also tells
    /// `facts::candidates` to require a per-share unit (e.g. "USD/shares", not bare "shares") —
    /// a share count is never EPS even when its tag matches "diluted"/"per share".
    pub per_share: bool,
    /// Whether `ingest`/`llm-eval` may ask the LLM about this metric at all, once the priority
    /// tag list and tag_map have failed. `revenue` is the one metric set to `false` (2026-12-27
    /// CLAUDE.md human policy decision): across 100 unused rows the LLM had picked a `revenue`
    /// tag 6 times, and at most 2 of those 6 were right — it kept choosing one specific kind of
    /// revenue (e.g. one segment, one stream) as if it were the company's total. A (cik,
    /// "revenue") pair the priority list and tag_map can't resolve is simply NONE; a
    /// `source=manual` tag_map row is still honored (a human decided it), but a leftover
    /// `source=llm` row from before this policy is ignored, same as no row at all. `total_assets`
    /// was set to `false` too, same treatment, same rule for tag_map leftovers.
    pub uses_llm: bool,
}

/// Non-operating / discontinued / sub-total items that look like they match a metric's
/// keywords but never are the metric itself. A tag starting with "Other" is excluded outright
/// (checked separately, see `Metric::excludes`); these are the rest.
const EXCLUDE_DEFAULT: &[&str] = &["nonoperating", "discontinued", "disposalgroup", "dividends"];

/// `revenue` also excludes cash-flow-statement lines about securities/asset transactions —
/// "proceeds from" and "payments for" investing activities, and gains/losses on them — which
/// otherwise match the "revenue"/"sales" keywords for banks and investment companies.
const EXCLUDE_REVENUE: &[&str] =
    &["nonoperating", "discontinued", "disposalgroup", "dividends", "proceeds", "payments", "gainloss", "gainslosses"];

/// `operating_income` also excludes a bank's noninterest-income breakdown lines (e.g.
/// `NoninterestIncomeOtherOperatingIncome`) — a sub-total within noninterest income, never
/// operating income for the bank as a whole — and `ifrs-full:RevenueAndOperatingIncome`, which
/// despite its name is a revenue total (NatWest's and UBS's "total income" line), not operating
/// income.
const EXCLUDE_OPERATING_INCOME: &[&str] = &[
    "nonoperating",
    "discontinued",
    "disposalgroup",
    "dividends",
    "noninterestincome",
    "revenueandoperatingincome",
];

const NO_PREFIX_EXCLUDE: &[&str] = &[];
const EXCLUDE_PREFIX_EPS: &[&str] = &["investmentcompany"];

impl Metric {
    /// True if `tag` must never be offered as an LLM candidate for this metric, even if it
    /// matched `keywords`.
    pub fn excludes(&self, tag: &str) -> bool {
        let lower = tag.to_lowercase();
        lower.starts_with("other")
            || self.exclude_prefix.iter().any(|p| lower.starts_with(p))
            || self.exclude.iter().any(|kw| lower.contains(kw))
    }

    /// True if `tag` meets this metric's positive requirement (always true when there is none).
    pub fn requires(&self, tag: &str) -> bool {
        match self.require {
            None => true,
            Some(kw) => tag.to_lowercase().contains(kw),
        }
    }
}

pub const METRICS: &[Metric] = &[
    Metric {
        key: "revenue",
        description: "total revenue / net sales of the whole company for the fiscal year",
        kind: Kind::Duration,
        tags: &[
            ("us-gaap", "Revenues"),
            ("us-gaap", "RevenuesNetOfInterestExpense"),
            ("us-gaap", "RevenueFromContractWithCustomerExcludingAssessedTax"),
            ("us-gaap", "RevenueFromContractWithCustomerIncludingAssessedTax"),
            ("us-gaap", "SalesRevenueNet"),
            ("us-gaap", "SalesRevenueGoodsNet"),
            ("ifrs-full", "Revenue"),
            ("ifrs-full", "RevenueFromContractsWithCustomers"),
            // Last resort only: a "total income" line (interest + fee + other income) that
            // some banks report in place of a plain revenue tag.
            ("ifrs-full", "RevenueAndOperatingIncome"),
        ],
        keywords: &["revenue", "sales"],
        exclude: EXCLUDE_REVENUE,
        exclude_prefix: NO_PREFIX_EXCLUDE,
        require: None,
        per_share: false,
        // 2026-12-27 human policy decision (CLAUDE.md): the LLM is wrong too often on revenue —
        // never ask it; an unresolved (cik, revenue) pair is just NONE.
        uses_llm: false,
    },
    Metric {
        key: "net_income",
        description: "net income (profit or loss) attributable to the company for the fiscal year",
        kind: Kind::Duration,
        tags: &[
            ("us-gaap", "NetIncomeLoss"),
            ("us-gaap", "ProfitLoss"),
            ("us-gaap", "NetIncomeLossAvailableToCommonStockholdersBasic"),
            ("ifrs-full", "ProfitLossAttributableToOwnersOfParent"),
            ("ifrs-full", "ProfitLoss"),
        ],
        keywords: &["netincome", "net income", "profitloss", "profit or loss", "net loss"],
        exclude: EXCLUDE_DEFAULT,
        exclude_prefix: NO_PREFIX_EXCLUDE,
        require: None,
        per_share: false,
        uses_llm: true,
    },
    Metric {
        key: "operating_income",
        description: "operating income (loss) for the fiscal year",
        kind: Kind::Duration,
        tags: &[
            ("us-gaap", "OperatingIncomeLoss"),
            ("ifrs-full", "ProfitLossFromOperatingActivities"),
        ],
        keywords: &["operating income", "operatingincome", "operating profit", "fromoperatingactivities"],
        exclude: EXCLUDE_OPERATING_INCOME,
        exclude_prefix: NO_PREFIX_EXCLUDE,
        require: None,
        per_share: false,
        uses_llm: true,
    },
    Metric {
        key: "operating_cash_flow",
        description: "net cash provided by (used in) operating activities for the fiscal year",
        kind: Kind::Duration,
        tags: &[
            ("us-gaap", "NetCashProvidedByUsedInOperatingActivities"),
            ("us-gaap", "NetCashProvidedByUsedInOperatingActivitiesContinuingOperations"),
            ("ifrs-full", "CashFlowsFromUsedInOperatingActivities"),
        ],
        keywords: &["operatingactivities", "operating activities"],
        exclude: EXCLUDE_DEFAULT,
        exclude_prefix: NO_PREFIX_EXCLUDE,
        require: Some("cash"),
        per_share: false,
        uses_llm: true,
    },
    Metric {
        key: "eps_diluted",
        description: "diluted earnings per share for the fiscal year (diluted EPS from \
            continuing operations, excluding a discontinued-operations component, counts \
            as the metric itself — decided 2026-12-27, see CLAUDE.md)",
        kind: Kind::Duration,
        tags: &[
            ("us-gaap", "EarningsPerShareDiluted"),
            ("us-gaap", "EarningsPerShareBasicAndDiluted"),
            ("ifrs-full", "DilutedEarningsLossPerShare"),
            // Net-income-based before continuing-operations-based (2026-12-27 CLAUDE.md policy:
            // continuing-operations diluted EPS counts as eps_diluted, but only as a fallback).
            ("us-gaap", "NetIncomeLossNetOfTaxPerOutstandingLimitedPartnershipUnitDiluted"),
            ("us-gaap", "IncomeLossFromContinuingOperationsPerDilutedShare"),
            ("ifrs-full", "DilutedEarningsLossPerShareFromContinuingOperations"),
            (
                "us-gaap",
                "IncomeLossFromContinuingOperationsNetOfTaxPerOutstandingLimitedPartnershipUnitDiluted",
            ),
        ],
        keywords: &["diluted", "per share"],
        exclude: EXCLUDE_DEFAULT,
        exclude_prefix: EXCLUDE_PREFIX_EPS,
        require: None,
        per_share: true,
        uses_llm: true,
    },
    Metric {
        key: "total_assets",
        description: "total assets at fiscal year end",
        kind: Kind::Instant,
        tags: &[("us-gaap", "Assets"), ("ifrs-full", "Assets")],
        keywords: &["assets"],
        exclude: EXCLUDE_DEFAULT,
        exclude_prefix: NO_PREFIX_EXCLUDE,
        require: None,
        per_share: false,
        uses_llm: false,
    },
];

#[cfg(test)]
pub fn by_key(key: &str) -> Option<&'static Metric> {
    METRICS.iter().find(|m| m.key == key)
}
