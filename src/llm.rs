//! Nebius Token Factory (OpenAI-compatible) fallback: pick the right tag from candidates.
//! The answer is constrained by a JSON schema whose enum is exactly the candidate IDs + "NONE",
//! so the model cannot invent a tag name.

use crate::facts::Candidate;
use crate::metrics::Metric;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

pub const DEFAULT_MODEL: &str = "Qwen/Qwen3-30B-A3B-Instruct-2507";
const DEFAULT_BASE_URL: &str = "https://api.tokenfactory.nebius.com/v1";

/// How closely a candidate tag matches the requested metric. Only `Exact` is ever used — a
/// candidate that's merely a part of the metric (`Component`: one revenue stream among several),
/// a different, similar metric (`Approximation`: TETH's NAV-per-share "close enough" to EPS,
/// LPA's operating profit "close enough" to operating cash flow), or none of the candidates at
/// all (`None_`: the model's own reason says so, e.g. "this is not a total" / "this is a
/// different metric") must never be used, only reported. Replaces the old `is_exact: bool`
/// (2026-12-27): a plain boolean couldn't tell apart "this is part of the metric" from "this is
/// a different metric entirely", and NatWest's and UBS's `ifrs-full:RevenueAndOperatingIncome` —
/// a revenue total, not operating income — needed that distinction named rather than just
/// rejected. `None_` was added later the same day: with a single candidate, a model whose own
/// reason said the candidate was not the metric was still picking `match: exact` on that same
/// candidate anyway — `component`/`approximation` describe a relationship to a real candidate,
/// but had no way to say "none of the candidates are even that related".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Match {
    Exact,
    Component,
    // The default: an old tag_map.csv row with no `match` column (back when it was a boolean
    // `is_exact`) falls back here, same as before this variant was added, and so does a
    // malformed/unrecognized `match` value from the model.
    #[default]
    Approximation,
    #[serde(rename = "none")]
    None_,
}

impl std::fmt::Display for Match {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Match::Exact => "exact",
            Match::Component => "component",
            Match::Approximation => "approximation",
            Match::None_ => "none",
        })
    }
}

#[derive(Debug)]
pub struct Choice {
    /// The effective answer: `None` unless `tag_match` is `Exact`.
    pub tag: Option<(String, String)>,
    /// The tag id (or "NONE") exactly as the model named it, whatever `tag_match` says — unlike
    /// `tag`, never cleared. `llm-eval --out` reports this (CLAUDE.md: "LLM の生の応答") so a
    /// human can see what the model actually picked even when it was judged not exact.
    pub raw_tag: String,
    pub tag_match: Match,
    pub reason: String,
}

pub struct Llm {
    client: reqwest::blocking::Client,
    base_url: String,
    api_key: String,
    pub model: String,
}

impl Llm {
    /// Returns None when NEBIUS_API_KEY is not set (dry run).
    pub fn from_env(model: &str) -> Result<Option<Self>> {
        let Ok(api_key) = std::env::var("NEBIUS_API_KEY") else { return Ok(None) };
        let base_url = std::env::var("NEBIUS_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.into());
        let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(60)).build()?;
        Ok(Some(Llm { client, base_url, api_key, model: model.to_string() }))
    }

    /// See `Choice`. `reason` is whatever the model gave for its own answer (the schema asks
    /// for it before `match`/`tag`, so the model reasons before committing — see
    /// `build_request`).
    pub fn choose(&self, company: &str, metric: &Metric, cands: &[Candidate]) -> Result<Choice> {
        let body = build_request(&self.model, company, metric, cands);
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));

        let mut last_err = anyhow!("no attempt made");
        for attempt in 0..4u32 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(2u64.pow(attempt)));
            }
            let resp = match self.client.post(&url).bearer_auth(&self.api_key).json(&body).send() {
                Ok(r) => r,
                Err(e) => {
                    last_err = e.into();
                    continue;
                }
            };
            let status = resp.status();
            if status.as_u16() == 429 || status.is_server_error() {
                last_err = anyhow!("HTTP {status}");
                continue;
            }
            let v: Value = resp.error_for_status()?.json()?;
            return parse_choice(&v, cands);
        }
        Err(last_err)
    }
}

pub fn build_request(model: &str, company: &str, metric: &Metric, cands: &[Candidate]) -> Value {
    let mut ids: Vec<String> = cands.iter().map(|c| c.id()).collect();
    ids.push(crate::tagmap::NONE_TAG.to_string());

    let list = cands
        .iter()
        .map(|c| {
            format!(
                "- {} | label: {} | latest annual value: {} {} (period end {})",
                c.id(), c.label, c.latest_value, c.unit, c.latest_end
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    json!({
        "model": model,
        "temperature": 0,
        "max_tokens": 400,
        "messages": [
            {"role": "system", "content":
                "You map SEC XBRL tags to financial metrics. Pick the one tag that best represents \
                 the requested metric for the company as a whole (not a segment, component or sub-total). \
                 Never pick a breakdown line, an \"Other …\" item, or a segment value — if nothing \
                 given fits the metric for the company as a whole, NONE is the correct answer. \
                 Classify how your chosen tag matches the metric, as exactly one of: \
                 exact — it is the metric itself, for the whole company. Diluted EPS from \
                 continuing operations (excluding a discontinued-operations component) still \
                 counts as exact for diluted earnings per share. \
                 component — it is only part of the metric: one kind of revenue, one segment, \
                 or one stream among several. A tag named \"RevenueFrom…\" is exact only if the \
                 candidates show it is the company's sole source of revenue; otherwise it is a \
                 component, even though it looks like a revenue total. \
                 approximation — it is a different, merely similar or related metric, not part \
                 of the metric at all. \
                 none — none of the candidate tags are the metric, a component of it, or even a \
                 similar metric. If your reason says the tag is \"not\" the metric, is a \
                 different metric, or that nothing fits, your match must be none — never pick \
                 exact or component in that case just because a candidate was offered. \
                 Only exact is ever used as an answer — component, approximation and none are \
                 all treated as NONE — so classify honestly rather than stretching toward exact. \
                 Give your reason first — one sentence, 40 words or fewer — then your match \
                 classification, then which tag (when match is not exact, still name the \
                 candidate your reason discusses, or NONE if none was offered or none fits at \
                 all). Reply only with the JSON."},
            {"role": "user", "content": format!(
                "Company: {company}\nMetric: {}\n\nCandidate tags:\n{list}", metric.description)}
        ],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "tag_choice",
                "strict": true,
                "schema": {
                    "type": "object",
                    "properties": {
                        "reason": {"type": "string"},
                        "match": {"type": "string", "enum": ["exact", "component", "approximation", "none"]},
                        "tag": {"type": "string", "enum": ids}
                    },
                    "required": ["reason", "match", "tag"],
                    "additionalProperties": false
                }
            }
        }
    })
}

pub fn parse_choice(resp: &Value, cands: &[Candidate]) -> Result<Choice> {
    let choice = &resp["choices"][0];
    if choice["finish_reason"].as_str() == Some("length") {
        bail!(
            "response was cut off at max_tokens (finish_reason=length) before the JSON was \
             complete — increase max_tokens or shorten the reason"
        );
    }
    let content = choice["message"]["content"].as_str().context("no message content in response")?;
    let content = content.trim().trim_start_matches("```json").trim_matches('`').trim();
    let v: Value = serde_json::from_str(content).with_context(|| format!("not JSON: {content}"))?;
    let reason = v["reason"].as_str().unwrap_or_default().to_string();
    let tag_match: Match = serde_json::from_value(v["match"].clone()).unwrap_or_default();
    let tag = v["tag"].as_str().context("no `tag` field")?;
    let raw_tag = tag.to_string();
    // A tag the model itself didn't classify as exact (or NONE) is never used, whatever its name.
    if tag == crate::tagmap::NONE_TAG || tag_match != Match::Exact {
        return Ok(Choice { tag: None, raw_tag, tag_match, reason });
    }
    // The schema should guarantee this; check anyway.
    let Some(c) = cands.iter().find(|c| c.id() == tag) else {
        bail!("model returned a tag that is not a candidate: {tag}");
    };
    Ok(Choice { tag: Some((c.taxonomy.clone(), c.tag.clone())), raw_tag, tag_match, reason })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::by_key;
    use chrono::NaiveDate;

    fn cand(taxonomy: &str, tag: &str) -> Candidate {
        Candidate {
            taxonomy: taxonomy.to_string(),
            tag: tag.to_string(),
            label: String::new(),
            unit: "USD".to_string(),
            latest_end: NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(),
            latest_value: 1.0,
        }
    }

    fn reply(json: &str) -> Value {
        json!({"choices": [{"finish_reason": "stop", "message": {"content": json}}]})
    }

    /// A response cut off at `max_tokens` mid-string must fail with a clear, specific error —
    /// not the generic "not JSON" one `serde_json`'s EOF error gives, which made the AAR CORP
    /// run stop on a truncated reason without saying why.
    fn reply_truncated(cut_content: &str) -> Value {
        json!({"choices": [{"finish_reason": "length", "message": {"content": cut_content}}]})
    }

    /// The schema asks for `reason`, then `match`, then `tag` — the model reasons before
    /// committing — and the enum includes `NONE` so the model is never forced to invent a tag.
    /// This only holds over the wire because Cargo.toml turns on serde_json's `preserve_order`:
    /// without it, `Value::Object` is a `BTreeMap` and serializes keys alphabetically, so the
    /// request actually sent would have been `match, reason, tag` — "reason first" would
    /// have been true only by alphabetical coincidence, as it was back when the only two
    /// properties were `reason` and `tag`.
    #[test]
    fn schema_asks_for_reason_then_match_then_tag_and_allows_none() {
        let cands = [cand("us-gaap", "OperatingIncomeLoss")];
        let body = build_request(DEFAULT_MODEL, "Acme", by_key("operating_income").unwrap(), &cands);
        let props = &body["response_format"]["json_schema"]["schema"]["properties"];
        let keys: Vec<&String> = props.as_object().unwrap().keys().collect();
        assert_eq!(keys, vec!["reason", "match", "tag"]);
        // Guard the premise itself: confirm the object really serializes in that order, not
        // just that the in-memory map iterates that way.
        let serialized = serde_json::to_string(props).unwrap();
        let positions: Vec<usize> = ["reason", "match", "tag"].iter().map(|k| serialized.find(k).unwrap()).collect();
        assert!(positions.is_sorted(), "properties must serialize in declaration order: {serialized}");
        let match_enum = props["match"]["enum"].as_array().unwrap();
        assert_eq!(match_enum, &["exact", "component", "approximation", "none"]);
        let ids = body["response_format"]["json_schema"]["schema"]["properties"]["tag"]["enum"]
            .as_array()
            .unwrap();
        assert!(ids.iter().any(|v| v == "NONE"));
        assert!(ids.iter().any(|v| v == "us-gaap:OperatingIncomeLoss"));
    }

    /// The two 2026-12-27 CLAUDE.md policy decisions must actually reach the model: continuing-
    /// operations diluted EPS counts as exact, and a `RevenueFrom…` tag is only exact when it's
    /// the company's sole revenue source (otherwise it's a component, as NatWest's and UBS's
    /// `RevenueAndOperatingIncome` would be for operating_income if it weren't excluded first).
    #[test]
    fn system_prompt_covers_continuing_operations_eps_and_revenue_component_rule() {
        let cands = [cand("us-gaap", "OperatingIncomeLoss")];
        let body = build_request(DEFAULT_MODEL, "Acme", by_key("operating_income").unwrap(), &cands);
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("continuing operations"), "{system}");
        assert!(system.contains("RevenueFrom"), "{system}");
        assert!(system.contains("sole source of revenue"), "{system}");
    }

    /// The single-candidate incident (2026-12-27, after `match` was added): with only one
    /// candidate offered, the model's reason correctly said the candidate was not the metric
    /// ("this is not a total", "this is a different metric"), but it still answered
    /// `match: exact` on that same candidate instead of saying none of the candidates fit.
    /// `component`/`approximation` describe a relationship to the candidate; the prompt must
    /// also tell the model to say `none` when its own reason rejects every candidate outright.
    #[test]
    fn system_prompt_tells_the_model_to_say_none_when_its_reason_rejects_every_candidate() {
        let cands = [cand("us-gaap", "OperatingIncomeLoss")];
        let body = build_request(DEFAULT_MODEL, "Acme", by_key("operating_income").unwrap(), &cands);
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("none"), "{system}");
        assert!(system.contains("your match must be none"), "{system}");
    }

    #[test]
    fn parse_choice_none_carries_its_reason() {
        let cands = [cand("us-gaap", "OtherOperatingIncomeExpenseNet")];
        let v = reply(r#"{"reason":"it's a breakdown line, not operating income","match":"approximation","tag":"NONE"}"#);
        let c = parse_choice(&v, &cands).unwrap();
        assert_eq!(c.tag, None);
        assert_eq!(c.raw_tag, "NONE");
        assert_eq!(c.reason, "it's a breakdown line, not operating income");
    }

    #[test]
    fn parse_choice_resolves_candidate_by_id() {
        let cands = [cand("us-gaap", "OperatingIncomeLoss")];
        let v = reply(r#"{"reason":"matches operating income directly","match":"exact","tag":"us-gaap:OperatingIncomeLoss"}"#);
        let c = parse_choice(&v, &cands).unwrap();
        assert_eq!(c.tag, Some(("us-gaap".to_string(), "OperatingIncomeLoss".to_string())));
        assert_eq!(c.raw_tag, "us-gaap:OperatingIncomeLoss");
        assert_eq!(c.tag_match, Match::Exact);
    }

    /// The TETH/LPA incident: the model's own reason said the tag wasn't really the metric
    /// ("EPS is not directly available"), but it picked the closest candidate anyway instead
    /// of NONE. `match: approximation` must force the effective answer to NONE regardless of
    /// what `tag` says, while still keeping that raw tag name and reason around for a human to
    /// read.
    #[test]
    fn parse_choice_treats_approximation_tag_as_none() {
        let cands = [cand("us-gaap", "InvestmentCompanyNetAssetValuePerSharePeriodIncreaseDecrease")];
        let v = reply(
            r#"{"reason":"EPS is not directly available; this is the closest, a NAV-per-share change","match":"approximation","tag":"us-gaap:InvestmentCompanyNetAssetValuePerSharePeriodIncreaseDecrease"}"#,
        );
        let c = parse_choice(&v, &cands).unwrap();
        assert_eq!(c.tag, None, "an approximation tag must never be used, even if the model named one");
        assert_eq!(
            c.raw_tag, "us-gaap:InvestmentCompanyNetAssetValuePerSharePeriodIncreaseDecrease",
            "the raw tag name must survive even though the effective `tag` is cleared"
        );
        assert_eq!(c.tag_match, Match::Approximation);
        assert!(c.reason.contains("not directly available"));
    }

    /// The NatWest/UBS incident: `ifrs-full:RevenueAndOperatingIncome` is a revenue total, not
    /// operating income, but it's only part of what "operating income" would mean — the model
    /// must be able to say so with `component`, not just `approximation`, and `component` must
    /// also be forced to NONE.
    #[test]
    fn parse_choice_treats_component_tag_as_none() {
        let cands = [cand("ifrs-full", "RevenueAndOperatingIncome")];
        let v = reply(
            r#"{"reason":"this is a revenue total, not operating income","match":"component","tag":"ifrs-full:RevenueAndOperatingIncome"}"#,
        );
        let c = parse_choice(&v, &cands).unwrap();
        assert_eq!(c.tag, None, "a component tag must never be used, even if the model named one");
        assert_eq!(c.raw_tag, "ifrs-full:RevenueAndOperatingIncome");
        assert_eq!(c.tag_match, Match::Component);
    }

    /// The single-candidate incident: the model's own reason said the sole candidate was not
    /// the metric at all ("this is not a total revenue figure, it is transportation services
    /// revenue only"), and with `match: none` added, the model can now say so directly instead
    /// of being stuck choosing between picking it anyway or an unrelated `approximation`.
    /// `none` must be forced to NONE exactly like `component`/`approximation`, whatever `tag`
    /// the response still names.
    #[test]
    fn parse_choice_treats_none_tag_as_none() {
        let cands = [cand("us-gaap", "RevenueFromTransportationServices")];
        let v = reply(
            r#"{"reason":"this is not total revenue, it is transportation services revenue only","match":"none","tag":"us-gaap:RevenueFromTransportationServices"}"#,
        );
        let c = parse_choice(&v, &cands).unwrap();
        assert_eq!(c.tag, None, "a none-match tag must never be used, even if the model named one");
        assert_eq!(c.raw_tag, "us-gaap:RevenueFromTransportationServices");
        assert_eq!(c.tag_match, Match::None_);
    }

    /// A malformed or missing `match` value must not panic — it falls back to the conservative
    /// default (`Approximation`, which is forced to NONE), the same way a missing `is_exact`
    /// used to default to `false`.
    #[test]
    fn parse_choice_defaults_unknown_match_to_approximation() {
        let cands = [cand("us-gaap", "OperatingIncomeLoss")];
        let v = reply(r#"{"reason":"unsure","match":"sort of","tag":"us-gaap:OperatingIncomeLoss"}"#);
        let c = parse_choice(&v, &cands).unwrap();
        assert_eq!(c.tag, None);
        assert_eq!(c.tag_match, Match::Approximation);
    }

    /// The AAR CORP incident: `max_tokens` was too small, the model's reason ran past it mid
    /// string, and the only error was `serde_json`'s opaque "EOF while parsing a string" —
    /// indistinguishable from a model that just emitted malformed JSON on its own.
    #[test]
    fn parse_choice_reports_truncation_distinctly_from_bad_json() {
        let cands = [cand("us-gaap", "OperatingIncomeLoss")];
        let cut = reply_truncated(r#"{"reason": "This is a long explanation that keeps going and going and never reaches the clos"#);
        let err = parse_choice(&cut, &cands).unwrap_err().to_string();
        assert!(err.contains("length"), "error should name finish_reason=length: {err}");
        assert!(err.contains("max_tokens"), "error should point at the fix: {err}");

        // A genuinely malformed response (finish_reason stop, content not JSON) still gets
        // the older, more generic error — truncation and "the model just said something odd"
        // are different failures and must say so differently.
        let bad = reply("not json at all");
        let err2 = parse_choice(&bad, &cands).unwrap_err().to_string();
        assert!(err2.contains("not JSON"));
    }

    /// `build_request` with zero candidates still produces a valid request whose only allowed
    /// answer is NONE (llm-eval calls this for a 0-candidate row per CLAUDE.md item 3 — but it
    /// must still behave sanely if it's ever asked to).
    #[test]
    fn build_request_and_parse_choice_handle_zero_candidates() {
        let cands: [Candidate; 0] = [];
        let body = build_request(DEFAULT_MODEL, "Acme", by_key("operating_income").unwrap(), &cands);
        let ids = body["response_format"]["json_schema"]["schema"]["properties"]["tag"]["enum"].as_array().unwrap();
        assert_eq!(ids, &[Value::String("NONE".to_string())]);

        let v = reply(r#"{"reason":"nothing was offered","match":"approximation","tag":"NONE"}"#);
        let c = parse_choice(&v, &cands).unwrap();
        assert_eq!(c.tag, None);
    }
}
