//! Resolve the published charge-basis timelines at the requested instant.

use std::collections::BTreeMap;

use fusiform_curate::charge_basis::{ChargeBasisRows, PlanChargeBasis};
use fusiform_protocol::{ChargeBasisWire, PlanChargeBasisWire};
use fusiform_store::{CatalogError, CatalogStore};

mod list_prices;

/// The hand-kept rows, and the API-key entries that follow from list prices.
pub(crate) fn load(store: &CatalogStore) -> Result<ChargeBasisRows, CatalogError> {
    // Publication can lag establishment. The current document holds the
    // whole vendor timeline and its row dates, not the publication date,
    // decide where to cut a dated reply.
    let mut rows = ChargeBasisRows::default();
    if let Some(doc) = store.store_document_at("charge-basis", i64::MAX)? {
        // Publication validates plan membership. The full timeline can include
        // claims for plans without a price row in force at the read instant.
        let (stored, rejects) =
            fusiform_curate::charge_basis::load_stored_reporting_rejects(&doc, |_, _| true);
        for reject in rejects {
            tracing::warn!(reject = %reject, "charge-basis:");
        }
        rows = stored;
    }
    let derived = list_prices::entries(store, &rows.entries)?;
    rows.entries.extend(derived);
    Ok(rows)
}

pub(crate) fn plans_at(
    rows: &[PlanChargeBasis],
    at: i64,
) -> BTreeMap<(&str, &str), &PlanChargeBasis> {
    let mut plans: BTreeMap<_, &PlanChargeBasis> = BTreeMap::new();
    for row in rows.iter().filter(|row| row.established_at_ms <= at) {
        let key = (row.provider_id.as_str(), row.tier.as_str());
        match plans.entry(key) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(row);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                if slot.get().established_at_ms < row.established_at_ms {
                    slot.insert(row);
                }
            }
        }
    }
    plans
}

pub(crate) fn timeline_at(rows: Vec<ChargeBasisWire>, at: i64) -> Vec<ChargeBasisWire> {
    let mut rows = clip_timeline(
        rows,
        at,
        |row| (&row.provider_id, &row.auth_method.0, row.established_at_ms),
        // An entry that follows from list prices can end before the next one.
        |row, date| row.until_ms = Some(row.until_ms.map_or(date, |end| end.min(date))),
    );
    for row in &mut rows {
        // An end after the read instant has not happened yet.
        row.until_ms = row.until_ms.filter(|end| *end <= at);
    }
    rows
}

pub(crate) fn plan_timeline_at(rows: Vec<PlanChargeBasis>, at: i64) -> Vec<PlanChargeBasisWire> {
    let rows = rows
        .into_iter()
        .map(|row| PlanChargeBasisWire {
            provider_id: row.provider_id,
            tier: row.tier,
            basis: row.basis,
            established_at_ms: row.established_at_ms,
            until_ms: None,
            review_by_ms: row.review_by_ms,
            source: row.source,
        })
        .collect();
    clip_timeline(
        rows,
        at,
        |row| (&row.provider_id, &row.tier, row.established_at_ms),
        |row, date| row.until_ms = Some(date),
    )
}

fn clip_timeline<T>(
    mut rows: Vec<T>,
    at: i64,
    key: impl Fn(&T) -> (&str, &str, i64),
    set_end: impl Fn(&mut T, i64),
) -> Vec<T> {
    rows.retain(|row| key(row).2 <= at);
    finish_timeline(rows, key, set_end)
}

pub(crate) fn finish_timeline<T>(
    mut rows: Vec<T>,
    key: impl Fn(&T) -> (&str, &str, i64),
    set_end: impl Fn(&mut T, i64),
) -> Vec<T> {
    rows.sort_by(|a, b| key(a).cmp(&key(b)));
    for i in 1..rows.len() {
        let (provider, method, date) = key(&rows[i]);
        let (previous_provider, previous_method, _) = key(&rows[i - 1]);
        if (provider, method) == (previous_provider, previous_method) {
            set_end(&mut rows[i - 1], date);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    // Flat monthly plans whose included monthly credits pay for API calls with
    // the same key before any per-use billing stay uncurated: a metered_api
    // label would misstate plan-covered calls, and absence keeps them unknown.
    const COVERAGE_EXCEPTIONS: &[(&str, &str)] = &[
        (
            "ideogram",
            "subscription monthly credits are used first when they cover the request",
        ),
        (
            "tavily",
            "monthly plan credits pay before pay-as-you-go billing",
        ),
    ];

    fn priced_curated_providers(models: &crate::curated_models::CuratedModels) -> BTreeSet<&str> {
        models
            .values()
            .filter(|model| {
                model.facts.iter().any(|(key, value)| {
                    key.starts_with("rate.") && value["state"].as_str() == Some("priced")
                })
            })
            .map(|model| model.provider_id.as_str())
            .collect()
    }

    fn coverage_violations(
        models: &crate::curated_models::CuratedModels,
        entries: &[ChargeBasisWire],
        exceptions: &[(&str, &str)],
    ) -> Vec<String> {
        let priced = priced_curated_providers(models);
        let apikey: BTreeSet<_> = entries
            .iter()
            .filter(|row| row.auth_method.0 == "apikey")
            .map(|row| row.provider_id.as_str())
            .collect();
        let missing: BTreeSet<_> = priced.difference(&apikey).copied().collect();
        let exempt: BTreeSet<_> = exceptions.iter().map(|(provider, _)| *provider).collect();
        missing
            .difference(&exempt)
            .map(|provider| format!("{provider}: priced curated model has no apikey charge basis"))
            .chain(
                exceptions
                    .iter()
                    .filter(|(provider, _)| !missing.contains(provider))
                    .map(|(provider, reason)| {
                        format!("{provider}: stale charge-basis exception ({reason})")
                    }),
            )
            .collect()
    }

    fn hand_kept_rows() -> ChargeBasisRows {
        let doc = include_str!("../data/charge-basis.json");
        let prices = serde_json::from_str(include_str!("../data/plan-prices.json")).unwrap();
        let (rows, rejects) = fusiform_curate::charge_basis::load_stored_reporting_rejects(
            doc,
            fusiform_curate::plan_prices::known_keys(Some(&prices)),
        );
        assert!(rejects.is_empty(), "{}", rejects.join("\n"));
        rows
    }

    fn hand_kept_models() -> crate::curated_models::CuratedModels {
        let (table, rejects) = crate::curated_models::load_table_reporting_rejects(include_str!(
            "../data/curated-models.json"
        ));
        assert!(rejects.is_empty(), "{}", rejects.join("\n"));
        table.models
    }

    #[test]
    fn priced_curated_providers_have_an_apikey_charge_basis_or_a_reason() {
        let violations = coverage_violations(
            &hand_kept_models(),
            &hand_kept_rows().entries,
            COVERAGE_EXCEPTIONS,
        );
        assert!(violations.is_empty(), "{}", violations.join("\n"));
    }

    #[test]
    fn planted_charge_basis_coverage_violations_are_detected() {
        let mut rows = hand_kept_rows();
        rows.entries
            .retain(|row| !(row.provider_id == "brave" && row.auth_method.0 == "apikey"));
        let mut exceptions = COVERAGE_EXCEPTIONS.to_vec();
        exceptions.push(("exa", "planted exception for an already covered provider"));

        assert_eq!(
            coverage_violations(&hand_kept_models(), &rows.entries, &exceptions),
            [
                "brave: priced curated model has no apikey charge basis",
                "exa: stale charge-basis exception (planted exception for an already covered provider)",
            ]
        );
    }

    #[test]
    fn plan_api_keys_have_subscription_basis_only_where_sourced() {
        let entries = hand_kept_rows().entries;
        let included: BTreeSet<&str> = entries
            .iter()
            .filter(|row| row.auth_method.0 == "apikey" && row.basis.0 == "subscription_included")
            .map(|row| row.provider_id.as_str())
            .collect();
        // Plan providers whose own pages state that calls with the plan key
        // (or at the plan endpoint) draw on plan quota and do not bill account
        // balance by use unless the customer opts in.
        let expected: BTreeSet<&str> = [
            "alibaba-coding-plan",
            "alibaba-coding-plan-cn",
            "alibaba-token-plan",
            "alibaba-token-plan-cn",
            "cline-pass",
            "kimi-code-plan-cn",
            "kimi-code-plan-global",
            "kimi-for-coding",
            "kuae-cloud-coding-plan",
            "minimax-cn-coding-plan",
            "minimax-coding-plan",
            "scnet-token-plan",
            "stepfun-ai-step-plan",
            "stepfun-step-plan",
            "tencent-coding-plan",
            "tencent-token-plan",
            "tencent-token-plan-intl",
            "volcengine-coding-plan",
            "xiaomi-token-plan-ams",
            "xiaomi-token-plan-cn",
            "xiaomi-token-plan-sgp",
            "zai-coding-plan",
            "zhipuai-coding-plan",
        ]
        .into_iter()
        .collect();
        assert_eq!(included, expected);

        // Beyond-plan usage is enabled by default on Copilot Business and
        // Enterprise, and OpenCode Go Teams starts with Use balance on; Umans
        // Code bills a prepaid wallet per token. Leaving these pairs absent
        // keeps their payment unknown rather than claiming a subscription
        // covers billed usage.
        for provider in ["github-copilot", "opencode-go", "umans-ai-coding-plan"] {
            assert!(
                !entries
                    .iter()
                    .any(|row| row.provider_id == provider && row.auth_method.0 == "apikey"),
                "{provider} must stay absent from apikey charge basis"
            );
        }
    }

    #[test]
    fn pay_per_use_api_keys_have_metered_basis_and_plan_first_keys_stay_absent() {
        let entries = hand_kept_rows().entries;
        for provider in [
            "fish-audio",
            "inworld",
            "moonshotai",
            "rime",
            "speechmatics",
            "tinyfish",
        ] {
            let matching: Vec<_> = entries
                .iter()
                .filter(|row| row.provider_id == provider && row.auth_method.0 == "apikey")
                .collect();
            assert_eq!(matching.len(), 1, "{provider} must have one apikey entry");
            assert_eq!(matching[0].basis.0, "metered_api", "{provider} basis");
            assert!(!matching[0].source.quote.trim().is_empty());
            assert!(matching[0].source.source_ref.starts_with("https://"));
        }

        // On these providers a subscription's included monthly or weekly
        // credits are spent on API key calls first, or the page that would
        // settle overage billing cannot be read without signing in.
        for provider in [
            "tavily",
            "ideogram",
            "ollama-cloud",
            "firecrawl",
            "synthetic",
        ] {
            assert!(
                !entries
                    .iter()
                    .any(|row| row.provider_id == provider && row.auth_method.0 == "apikey"),
                "{provider} must stay absent from apikey charge basis"
            );
        }
    }

    #[test]
    fn hand_kept_charge_basis_is_within_its_review_dates() {
        let rows = hand_kept_rows();
        let now = crate::route::now_ms();
        for row in timeline_at(rows.entries, now)
            .into_iter()
            .filter(|row| row.until_ms.is_none())
        {
            assert!(
                row.review_by_ms.is_some_and(|review_by| review_by >= now),
                "{}/{}: re-verify {} and update the review date, or withdraw the claim",
                row.provider_id,
                row.auth_method.0,
                row.source.source_ref,
            );
        }
        for ((provider, tier), row) in plans_at(&rows.plans, now) {
            assert!(
                row.review_by_ms.is_some_and(|review_by| review_by >= now),
                "{provider}/{tier}: re-verify {} and update the review date, or withdraw the claim",
                row.source.source_ref,
            );
        }
    }
}
