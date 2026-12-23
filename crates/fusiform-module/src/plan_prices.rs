//! Curated subscription list prices, keyed `(provider_id, tier)`.
//!
//! A second plane beside the model catalog, for a fact models.dev has no
//! concept of: what a subscription costs per month. Requested by insula for a
//! subscription-to-API cost multiplier, and it lives here rather than there
//! because it is a DATED FACT THAT ROTS — a compiled-in constant answers "what
//! the binary was built with", and the question is "what was in force then".
//!
//! # Why the provider id is models.dev's
//!
//! The quota source names the same vendors differently — `codex` and `claude`
//! against `openai` and `anthropic` — and publishes a separate `apiProvider`
//! field carrying models.dev slugs precisely because the vocabularies differ.
//! Keying on that field means this plane mints no second spelling.
//!
//! # Why the tier string is never normalised
//!
//! The same string names plans an order of magnitude apart across vendors:
//! `pro` is a low consumer tier at one and a top tier at another. Any
//! canonicalisation step is a place those could be brought together, and that
//! error is invisible downstream — it produces a healthy-looking multiplier
//! wrong by 10x.
//!
//! A consequence, deliberate: a RENAMED TIER DOES NOT RESOLVE TO THE OLD PRICE.
//! Exact match only. A renamed tier may be a repriced plan, so failing into
//! "tier observed, no published price" turns an unannounced vendor change into
//! a prompt — and the prompt is cheap while the silent inheritance is the
//! failure this plane exists to prevent.

use std::sync::OnceLock;

use fusiform_curate::plan_prices::ModelServiceTier;
use fusiform_protocol::ServiceTiersWire;

pub use fusiform_curate::plan_prices::{load_reporting_rejects, Amount, PlanPrice};

const PLAN_PRICES: &str = include_str!("../data/plan-prices.json");

/// What this plane's prices are quoted on, served to consumers verbatim.
///
/// Read from the file rather than restated here. A second copy of a policy
/// sentence is a thing that can disagree with the rows it describes, and the
/// disagreement would be invisible: the file's editor changes the basis, the
/// constant keeps saying the old one, and every consumer reads the constant.
///
/// THE STATEMENT, NOT ITS REASONING. The file also carries `why_this_basis`,
/// which argues for monthly-billed over annual and is for whoever edits the
/// file. It is deliberately NOT on the wire: it ran to 1,243 characters, and a
/// consumer decoding this field got an argument it cannot act on while an
/// operator reading the CLI got a wall of prose under four rows. A policy a
/// reader skips is a policy nobody knows.
pub static TIER_VOCABULARY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    serde_json::from_str::<serde_json::Value>(PLAN_PRICES)
        .ok()
        .and_then(|v| v["tier_vocabulary"].as_str().map(str::to_string))
        .unwrap_or_else(|| "tier vocabulary missing from the curated file".to_string())
});

pub static UNIT_POLICY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    serde_json::from_str::<serde_json::Value>(PLAN_PRICES)
        .ok()
        .and_then(|v| v["unit_policy"].as_str().map(str::to_string))
        .unwrap_or_else(|| {
            // Reached only if the file lost its policy line, which the loader
            // test would already have caught. Says so rather than inventing a
            // basis, because a wrong basis is worse than a missing one.
            "unit policy missing from the curated file".to_string()
        })
});

static LOADED: OnceLock<Vec<PlanPrice>> = OnceLock::new();

/// The curated rows, parsed once per process.
pub fn rows() -> &'static Vec<PlanPrice> {
    LOADED.get_or_init(|| load_reporting_rejects(PLAN_PRICES).0)
}

/// The curated rows as the store records them.
///
/// Lives here rather than at the startup call site because `main.rs` is
/// unreachable by every test in this repo — a mapping written there is correct
/// by inspection and by nothing else. This one already hid a defect: it
/// defaulted `period` to "month" for refusal rows, minting a value the file
/// never stated, and that only surfaced because moving it somewhere testable
/// forced the question.
pub fn store_rows(rows: &[PlanPrice]) -> Vec<fusiform_store::NewPlanPrice> {
    rows.iter()
        .map(|r| fusiform_store::NewPlanPrice {
            provider_id: r.provider_id.clone(),
            tier: r.tier.clone(),
            name: r.name.clone(),
            minor_units: r.price.as_ref().map(|a| a.minor_units),
            exponent: r.price.as_ref().map(|a| a.exponent),
            currency: r.price.as_ref().map(|a| a.currency.clone()),
            // Absent for a refusal, with the rest of the money group. A
            // defaulted period would be indistinguishable from a stated one.
            period: r.price.as_ref().map(|a| a.period.clone()),
            boundary_at_ms: r.boundary_at_ms,
            established_by: r.established_by.clone(),
            established_at_ms: r.established_at_ms,
            review_by_ms: r.review_by_ms,
            source_ref: r.source_ref.clone(),
            refusal_reason: r.refusal_reason.clone(),
        })
        .collect()
}

/// Keep the old JSON representation for plan-wide-only eras. An era with
/// model groups stores both forms together so the price read is atomic.
pub(crate) fn service_tiers_json(plan: &PlanPrice) -> Option<String> {
    if plan.model_service_tiers.is_empty() {
        plan.service_tiers
            .as_ref()
            .map(|tiers| serde_json::json!(tiers).to_string())
    } else {
        Some(
            serde_json::json!({
                "plan_wide": plan.service_tiers,
                "model_service_tiers": plan.model_service_tiers,
            })
            .to_string(),
        )
    }
}

pub(crate) fn read_service_tiers(
    raw: Option<String>,
    plan: &fusiform_store::NewPlanPrice,
) -> Result<(Option<ServiceTiersWire>, Vec<ModelServiceTier>), String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StoredServiceTiers {
        plan_wide: Option<ServiceTiersWire>,
        model_service_tiers: Vec<ModelServiceTier>,
    }
    let Some(raw) = raw else {
        return Ok((None, Vec::new()));
    };
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|err| err.to_string())?;
    if value.get("model_service_tiers").is_none() && value.get("plan_wide").is_none() {
        // Legacy eras stored the wire enum directly.
        let tiers = serde_json::from_value(value).map_err(|err| err.to_string())?;
        return Ok((Some(tiers), Vec::new()));
    }
    let tiers: StoredServiceTiers = serde_json::from_value(value).map_err(|err| err.to_string())?;
    fusiform_curate::plan_prices::validate_model_service_tiers(
        &tiers.model_service_tiers,
        &plan.provider_id,
        &plan.tier,
        plan.minor_units.is_some(),
    )?;
    Ok((tiers.plan_wide, tiers.model_service_tiers))
}

/// A row whose review date has passed, with everything needed to act on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overdue {
    pub subject: &'static str,
    pub provider_id: String,
    pub tier: String,
    pub days_overdue: i64,
    pub source_ref: String,
}

/// Which prices, quota values, speed tiers and caps are past their review dates.
///
/// Takes the instant rather than reading the clock, so the gate can be driven
/// in both directions. A check that can only ever be run against the real
/// present can only be tested on data that is currently fine.
pub fn overdue_at(rows: &[PlanPrice], now_ms: i64) -> Vec<Overdue> {
    rows.iter()
        .flat_map(|r| {
            let mut overdue = Vec::new();
            if r.review_by_ms < now_ms {
                overdue.push(Overdue {
                    subject: "price",
                    provider_id: r.provider_id.clone(),
                    tier: r.tier.clone(),
                    days_overdue: (now_ms - r.review_by_ms) / 86_400_000,
                    source_ref: r.source_ref.clone(),
                });
            }
            if let Some(value) = &r.quota_value {
                use fusiform_protocol::QuotaValueWire;
                let (review_by_ms, source) = match value {
                    QuotaValueWire::Measured {
                        review_by_ms,
                        source_ref,
                        ..
                    } => (*review_by_ms, source_ref.clone()),
                    QuotaValueWire::NotEstablished {
                        review_by_ms,
                        refusal_reason,
                    } => (*review_by_ms, format!("not established: {refusal_reason}")),
                };
                if review_by_ms < now_ms {
                    overdue.push(Overdue {
                        subject: "quota_value",
                        provider_id: r.provider_id.clone(),
                        tier: r.tier.clone(),
                        days_overdue: (now_ms - review_by_ms) / 86_400_000,
                        source_ref: source,
                    });
                }
            }
            if let Some(value) = &r.service_tiers {
                let (review_by_ms, source) = match value {
                    ServiceTiersWire::Established {
                        review_by_ms,
                        source_ref,
                        ..
                    } => (*review_by_ms, source_ref.clone()),
                    ServiceTiersWire::NotEstablished {
                        review_by_ms,
                        refusal_reason,
                    } => (*review_by_ms, format!("not established: {refusal_reason}")),
                };
                if review_by_ms < now_ms {
                    overdue.push(Overdue {
                        subject: "service_tiers",
                        provider_id: r.provider_id.clone(),
                        tier: r.tier.clone(),
                        days_overdue: (now_ms - review_by_ms) / 86_400_000,
                        source_ref: source,
                    });
                }
            }
            for value in &r.model_service_tiers {
                if value.review_by_ms < now_ms {
                    overdue.push(Overdue {
                        subject: "model_service_tiers",
                        provider_id: r.provider_id.clone(),
                        tier: r.tier.clone(),
                        days_overdue: (now_ms - value.review_by_ms) / 86_400_000,
                        source_ref: value.source_ref.clone(),
                    });
                }
            }
            if let Some(value) = &r.concurrency {
                if value.review_by_ms < now_ms {
                    overdue.push(Overdue {
                        subject: "concurrency",
                        provider_id: r.provider_id.clone(),
                        tier: r.tier.clone(),
                        days_overdue: (now_ms - value.review_by_ms) / 86_400_000,
                        source_ref: value.source_ref.clone(),
                    });
                }
            }
            overdue
        })
        .collect()
}

/// What an operator should read when the gate fires.
///
/// The message is part of the design rather than a detail of it. A
/// time-triggered gate fails on a morning when nobody changed anything, which
/// is the least expected failure a suite can produce — the natural reading is
/// "CI is broken" rather than "a fact expired". A reader who reaches that
/// conclusion reaches for a skip, and the gate will have trained exactly the
/// behaviour it exists to prevent.
pub fn overdue_report(overdue: &[Overdue]) -> String {
    let mut out = String::from(
        "NOT A BUILD FAILURE. Nothing changed; a review date passed.\n\n\
         These curated subscription prices, quota values, service tiers or concurrency caps are past their review date. Nothing \
         reveals a plan reprice — no fetch, no diff, no contradiction — so this \
         date is the only signal that a price may have moved, and the damage is \
         retroactive: every window priced in the stale period used the old \
         number.\n\n",
    );
    for o in overdue {
        out.push_str(&format!(
            "  {}/{} {} — {} day(s) overdue\n    read: {}\n",
            o.provider_id, o.tier, o.subject, o.days_overdue, o.source_ref
        ));
    }
    out.push_str(
        "\nOpen each source, read the number, and commit:\n\
         \x20 - the price, IF it moved\n\
         \x20 - a new established_by, established_at_ms and review_by_ms, ALWAYS\n\n\
         For quota_value, revisit the measurement or operator statement (or the \
         refusal reason). Update its figure and provenance, including as_of_ms \
         for a measured value, and its review_by_ms.\n\n\
           For service_tiers, revisit the entitlement and both rates at the source \
           (or the refusal reason). Update its provenance and review_by_ms.\n\n\
           For model_service_tiers, revisit the model group, eligibility and both \
           rates. Update the quote, establishment date and review date.\n\n\
          For concurrency, reread the source and quote for the cap and scope. \
          Update established_at_ms and review_by_ms, with review due in 60 days.\n\n\
         Confirming a price unchanged is a real result and the commit should \
         look like one. If it did not move, the only edit is the provenance.\n\n\
         What this gate CANNOT tell you: whether a price is still correct. It \
         knows only that nobody has looked recently.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured_quota() -> serde_json::Value {
        serde_json::json!({
            "state": "measured",
            "low": {"units": 574, "exponent": 1},
            "high": {"units": 608, "exponent": 1},
            "basis": "weekly usage divided by consumed capacity",
            "token_mix": "agentic coding",
            "established_by": "ASTRO",
            "source_ref": "daily rows",
            "as_of_ms": 1,
            "review_by_ms": 1000
        })
    }

    fn quota_document(quota: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"cells": [{
            "provider_id": "acme", "tier": "pro", "name": "Pro",
            "price": {"minor_units": 2000, "exponent": 2, "currency": "USD", "period": "month"},
            "quota_value": quota,
            "boundary_at_ms": 1, "established_by": "reader", "established_at_ms": 2,
            "review_by_ms": 9_000_000_000_000i64, "source_ref": "price page"
        }]})
    }

    fn established_service_tiers() -> serde_json::Value {
        serde_json::json!({
            "state": "established",
            "tiers": [{"tier": "fast",
                "included_usage_rate": {"units": 25, "exponent": 1},
                "credit_rate": {"units": 2, "exponent": 0}}],
            "source_ref": "https://example/speed: 'Fast uses 2.5x included and 2x credits.'",
            "established_by": "reader", "established_at_ms": 1, "review_by_ms": 1000
        })
    }

    fn service_tiers_document(value: serde_json::Value) -> serde_json::Value {
        let mut doc = quota_document(serde_json::Value::Null);
        doc["cells"][0]
            .as_object_mut()
            .unwrap()
            .remove("quota_value");
        doc["cells"][0]["service_tiers"] = value;
        doc
    }

    fn concurrency_value() -> serde_json::Value {
        serde_json::json!({
            "limit": 3, "scope": "account",
            "source_ref": "https://example/concurrency",
            "quote": "Three requests can run simultaneously per account.",
            "established_at_ms": 1, "review_by_ms": 1000
        })
    }

    fn concurrency_document(value: serde_json::Value) -> serde_json::Value {
        let mut doc = service_tiers_document(serde_json::Value::Null);
        doc["cells"][0]
            .as_object_mut()
            .unwrap()
            .remove("service_tiers");
        doc["cells"][0]["concurrency"] = value;
        doc
    }

    #[test]
    fn plan_model_speed_tiers_have_independent_review_dates() {
        let mut doc = service_tiers_document(established_service_tiers());
        doc["cells"][0]["model_service_tiers"] = serde_json::json!([{
            "mode": "fast", "models": ["acme/model"],
            "included_usage_rate": {"units": 2, "exponent": 0},
            "quote": "Synthetic model rate", "source_ref": "https://example.test/prices",
            "established_at_ms": 1, "review_by_ms": 500,
        }]);
        let (rows, rejects) = load_reporting_rejects(&doc.to_string());
        assert!(rejects.is_empty(), "{rejects:?}");
        assert!(overdue_at(&rows, 500).is_empty());
        let overdue = overdue_at(&rows, 501);
        assert_eq!(overdue.len(), 1);
        assert_eq!(overdue[0].subject, "model_service_tiers");
    }

    #[test]
    fn malformed_concurrency_is_counted_without_losing_the_price() {
        let mut cases = vec![("null".to_string(), serde_json::Value::Null)];
        for (field, bad) in [
            ("limit", serde_json::json!(0)),
            ("limit", serde_json::json!(-1)),
            ("limit", serde_json::json!(1.5)),
            ("scope", serde_json::json!("model")),
            ("scope", serde_json::json!("ACCOUNT")),
            ("source_ref", serde_json::json!("")),
            ("source_ref", serde_json::json!(" ")),
            ("quote", serde_json::json!("")),
            ("quote", serde_json::json!(" ")),
            ("review_by_ms", serde_json::json!(1)),
        ] {
            let mut value = concurrency_value();
            value[field] = bad.clone();
            cases.push((format!("{field}: {bad}"), value));
        }
        for field in [
            "limit",
            "scope",
            "source_ref",
            "quote",
            "established_at_ms",
            "review_by_ms",
        ] {
            let mut value = concurrency_value();
            value.as_object_mut().unwrap().remove(field);
            cases.push((format!("missing {field}"), value));
        }
        let mut account_with_models = concurrency_value();
        account_with_models["per_model"] = serde_json::json!({"model-a": 2});
        cases.push(("per_model with account scope".into(), account_with_models));
        for scope in ["account", "account_model"] {
            let mut value = concurrency_value();
            value["scope"] = scope.into();
            value["per_model"] = serde_json::Value::Null;
            cases.push((format!("null per_model with {scope}"), value));
        }
        for bad in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(1.5),
        ] {
            let mut value = concurrency_value();
            value["scope"] = "account_model".into();
            value["per_model"] = serde_json::json!({"model-a": bad});
            cases.push((format!("per_model: {bad}"), value));
        }
        for (case, value) in cases {
            let (rows, rejects) = load_reporting_rejects(&concurrency_document(value).to_string());
            assert_eq!(rejects.len(), 1, "{case}: {rejects:?}");
            assert!(
                rejects[0].contains("cell 0: concurrency"),
                "{case}: {rejects:?}"
            );
            assert_eq!(rows.len(), 1, "{case}: the price must survive");
            assert_eq!(rows[0].price.as_ref().unwrap().minor_units, 2000, "{case}");
            assert!(rows[0].concurrency.is_none(), "{case}");
        }
    }

    #[test]
    fn well_formed_concurrency_loads_and_absence_stays_unknown() {
        let mut per_model = concurrency_value();
        per_model["scope"] = "account_model".into();
        per_model["per_model"] = serde_json::json!({"acme/model-a": 2});
        let mut model_default = concurrency_value();
        model_default["scope"] = "account_model".into();
        for value in [concurrency_value(), model_default, per_model] {
            let (rows, rejects) =
                load_reporting_rejects(&concurrency_document(value.clone()).to_string());
            assert!(rejects.is_empty(), "{rejects:?}");
            assert_eq!(
                serde_json::to_value(rows[0].concurrency.as_ref().unwrap()).unwrap(),
                value
            );
        }
        assert!(rows_for_test().iter().all(|r| r.concurrency.is_none()));
    }

    #[test]
    fn concurrency_review_expires_independently_of_price() {
        let mut value = concurrency_value();
        let review_by = 1 + 60 * 86_400_000i64;
        value["review_by_ms"] = review_by.into();
        let (rows, rejects) = load_reporting_rejects(&concurrency_document(value).to_string());
        assert!(rejects.is_empty(), "{rejects:?}");
        assert!(overdue_at(&rows, review_by).is_empty());
        let overdue = overdue_at(&rows, review_by + 3 * 86_400_000);
        assert_eq!(overdue.len(), 1);
        assert_eq!(overdue[0].subject, "concurrency");
        let message = overdue_report(&overdue);
        for term in [
            "acme/pro concurrency",
            "3 day(s)",
            "https://example/concurrency",
            "quote",
            "60 days",
        ] {
            assert!(message.contains(term), "missing {term}: {message}");
        }
    }

    #[test]
    fn changing_only_concurrency_writes_no_plan_price_era() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = fusiform_store::CatalogStore::open(&cortexkit_store_types::StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: cortexkit_store_types::Isolation::Module,
            backend: cortexkit_store_types::StorageBackend::Sqlite {
                path: path.to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let mut doc = concurrency_document(concurrency_value());
        let (rows, rejects) = load_reporting_rejects(&doc.to_string());
        assert!(rejects.is_empty());
        assert_eq!(store.append_plan_prices(&store_rows(&rows)).unwrap(), 1);
        doc["cells"][0]["concurrency"]["limit"] = 10.into();
        doc["cells"][0]["concurrency"]["established_at_ms"] = 2.into();
        doc["cells"][0]["concurrency"]["review_by_ms"] = 2000.into();
        let (changed, rejects) = load_reporting_rejects(&doc.to_string());
        assert!(rejects.is_empty());
        assert_ne!(rows[0].concurrency, changed[0].concurrency);
        assert_eq!(store.append_plan_prices(&store_rows(&changed)).unwrap(), 0);
        let conn = rusqlite::Connection::open(path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM plan_price_era", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "cap changes must not enter price history");
    }

    #[test]
    fn well_formed_service_tiers_load_and_absence_stays_unknown() {
        for value in [
            established_service_tiers(),
            serde_json::json!({"state":"not_established", "refusal_reason":"no published entitlement", "review_by_ms":1000}),
        ] {
            let (rows, rejects) =
                load_reporting_rejects(&service_tiers_document(value.clone()).to_string());
            assert!(rejects.is_empty(), "{rejects:?}");
            assert_eq!(rows.len(), 1);
            assert_eq!(
                serde_json::to_value(rows[0].service_tiers.as_ref().unwrap()).unwrap(),
                value
            );
        }
        assert!(rows_for_test().iter().all(|r| r.service_tiers.is_none()));
    }

    #[test]
    fn kimi_allegro_fast_tier_omits_an_unstated_credit_rate() {
        let row = rows()
            .iter()
            .find(|row| row.provider_id == "kimi-code-plan-global" && row.tier == "allegro")
            .unwrap();
        let value = serde_json::to_value(row.service_tiers.as_ref().unwrap()).unwrap();
        assert_eq!(
            value["tiers"],
            serde_json::json!([{
                "tier":"fast", "included_usage_rate":{"units":2,"exponent":0}
            }])
        );
        let source = value["source_ref"].as_str().unwrap();
        assert!(source.contains("Allegro: $99/month"));
        assert!(source.contains("Allegretto and above"));
        assert!(source.contains("2× quota usage"));
        assert!(source.contains("live pricing page now shows only the new plans"));
        let (rows, rejects) =
            load_reporting_rejects(&service_tiers_document(value.clone()).to_string());
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(
            serde_json::to_value(rows[0].service_tiers.as_ref().unwrap()).unwrap(),
            value
        );
    }

    #[test]
    fn malformed_service_tiers_are_counted_without_losing_the_price() {
        let mut cases = vec![("null".to_string(), serde_json::Value::Null)];
        for name in ["standard", "turbo", "FAST"] {
            let mut value = established_service_tiers();
            value["tiers"][0]["tier"] = name.into();
            cases.push((format!("unknown tier {name}"), value));
        }
        for rate in ["included_usage_rate", "credit_rate"] {
            for (field, bad) in [
                ("units", serde_json::json!(2.5)),
                ("units", serde_json::json!(0)),
                ("units", serde_json::json!(-1)),
                ("exponent", serde_json::json!(1.5)),
                ("exponent", serde_json::json!(-1)),
                ("exponent", serde_json::json!(7)),
            ] {
                let mut value = established_service_tiers();
                value["tiers"][0][rate][field] = bad.clone();
                cases.push((format!("{rate} {field} {bad}"), value));
            }
            if rate == "included_usage_rate" {
                let mut value = established_service_tiers();
                value["tiers"][0].as_object_mut().unwrap().remove(rate);
                cases.push((format!("missing {rate}"), value));
            }
        }
        for field in [
            "source_ref",
            "established_by",
            "established_at_ms",
            "review_by_ms",
        ] {
            let mut value = established_service_tiers();
            value.as_object_mut().unwrap().remove(field);
            cases.push((format!("missing {field}"), value));
        }
        for field in ["source_ref", "established_by"] {
            let mut value = established_service_tiers();
            value[field] = " ".into();
            cases.push((format!("empty {field}"), value));
        }
        let mut duplicate = established_service_tiers();
        let tier = duplicate["tiers"][0].clone();
        duplicate["tiers"].as_array_mut().unwrap().push(tier);
        cases.push(("duplicate tier".into(), duplicate));
        let mut empty = established_service_tiers();
        empty["tiers"] = serde_json::json!([]);
        cases.push(("empty tiers".into(), empty));
        let mut expired = established_service_tiers();
        expired["review_by_ms"] = 1.into();
        cases.push(("review not after establishment".into(), expired));
        let mut both = established_service_tiers();
        both["refusal_reason"] = "also refused".into();
        cases.push(("both shapes".into(), both));
        cases.push(("empty refusal".into(), serde_json::json!({"state":"not_established", "refusal_reason":" ", "review_by_ms":1000})));
        for (case, value) in cases {
            let (rows, rejects) =
                load_reporting_rejects(&service_tiers_document(value).to_string());
            assert_eq!(rejects.len(), 1, "{case}: {rejects:?}");
            assert!(
                rejects[0].contains("cell 0: service_tiers"),
                "{case}: {rejects:?}"
            );
            assert_eq!(rows.len(), 1, "{case}: the price must survive");
            assert_eq!(rows[0].price.as_ref().unwrap().minor_units, 2000, "{case}");
            assert!(rows[0].service_tiers.is_none(), "{case}");
        }
    }

    #[test]
    fn changing_only_service_tiers_writes_no_plan_price_era() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = fusiform_store::CatalogStore::open(&cortexkit_store_types::StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: cortexkit_store_types::Isolation::Module,
            backend: cortexkit_store_types::StorageBackend::Sqlite {
                path: path.to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let mut doc = service_tiers_document(established_service_tiers());
        let (rows, rejects) = load_reporting_rejects(&doc.to_string());
        assert!(rejects.is_empty());
        assert_eq!(store.append_plan_prices(&store_rows(&rows)).unwrap(), 1);
        doc["cells"][0]["service_tiers"]["tiers"][0]["included_usage_rate"]["units"] = 30.into();
        doc["cells"][0]["service_tiers"]["established_at_ms"] = 2.into();
        doc["cells"][0]["service_tiers"]["review_by_ms"] = 2000.into();
        let (changed, rejects) = load_reporting_rejects(&doc.to_string());
        assert!(rejects.is_empty());
        assert_ne!(rows[0].service_tiers, changed[0].service_tiers);
        assert_eq!(store.append_plan_prices(&store_rows(&changed)).unwrap(), 0);
        let conn = rusqlite::Connection::open(path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM plan_price_era", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "entitlement changes must not enter price history");
    }

    #[test]
    fn overdue_service_tiers_fire_for_both_shapes() {
        for value in [
            established_service_tiers(),
            serde_json::json!({"state":"not_established", "refusal_reason":"no published entitlement", "review_by_ms":1000}),
        ] {
            let (rows, rejects) =
                load_reporting_rejects(&service_tiers_document(value).to_string());
            assert!(rejects.is_empty(), "{rejects:?}");
            assert!(
                overdue_at(&rows, 1000).is_empty(),
                "not overdue at the boundary"
            );
            let overdue = overdue_at(&rows, 1000 + 3 * 86_400_000);
            assert_eq!(
                overdue.len(),
                1,
                "entitlements expire independently of price"
            );
            assert_eq!(overdue[0].subject, "service_tiers");
            let message = overdue_report(&overdue);
            assert!(
                message.contains("acme/pro service_tiers") && message.contains("3 day(s)"),
                "{message}"
            );
            assert!(
                message.contains("https://example/speed")
                    || message.contains("no published entitlement"),
                "{message}"
            );
        }
    }

    #[test]
    fn well_formed_quota_values_load() {
        let mut differently_scaled = measured_quota();
        differently_scaled["high"] = serde_json::json!({"units": 61, "exponent": 0});
        for quota in [
            measured_quota(),
            differently_scaled,
            serde_json::json!({"state":"not_established", "refusal_reason":"no measured account", "review_by_ms":1000}),
        ] {
            let (rows, rejects) =
                load_reporting_rejects(&quota_document(quota.clone()).to_string());
            assert!(rejects.is_empty(), "{rejects:?}");
            assert_eq!(rows.len(), 1);
            assert_eq!(
                serde_json::to_value(rows[0].quota_value.as_ref().unwrap()).unwrap(),
                quota
            );
        }
    }

    #[test]
    fn malformed_quota_is_rejected_without_losing_the_price() {
        let mut cases = Vec::new();
        let mut both = measured_quota();
        both["refusal_reason"] = "also refused".into();
        cases.push(("both shapes".to_string(), both));
        cases.push((
            "neither shape".into(),
            serde_json::json!({"review_by_ms":1000}),
        ));
        cases.push(("null".into(), serde_json::Value::Null));
        let mut reversed = measured_quota();
        reversed["low"] = serde_json::json!({"units": 61, "exponent": 0});
        cases.push(("low exceeds high across scales".into(), reversed));
        for endpoint in ["low", "high"] {
            for units in [0, -1] {
                let mut quota = measured_quota();
                quota[endpoint]["units"] = units.into();
                cases.push((format!("{endpoint} units {units}"), quota));
            }
            for exponent in [7, -1] {
                let mut quota = measured_quota();
                quota[endpoint]["exponent"] = exponent.into();
                cases.push((format!("{endpoint} exponent {exponent}"), quota));
            }
        }
        for field in ["basis", "token_mix", "established_by", "source_ref"] {
            let mut missing = measured_quota();
            missing.as_object_mut().unwrap().remove(field);
            cases.push((format!("missing {field}"), missing));
            for empty in ["", "  "] {
                let mut quota = measured_quota();
                quota[field] = empty.into();
                cases.push((format!("empty {field}"), quota));
            }
        }
        for review in [0, 1] {
            let mut quota = measured_quota();
            quota["review_by_ms"] = review.into();
            cases.push((format!("review not after as-of: {review}"), quota));
        }
        for field in ["as_of_ms", "review_by_ms", "low", "high"] {
            let mut quota = measured_quota();
            quota.as_object_mut().unwrap().remove(field);
            cases.push((format!("missing {field}"), quota));
        }
        for reason in [None, Some(""), Some(" ")] {
            let mut quota = serde_json::json!({"state":"not_established", "review_by_ms":1000});
            if let Some(reason) = reason {
                quota["refusal_reason"] = reason.into();
            }
            cases.push((format!("refusal reason {reason:?}"), quota));
        }
        let mut both_refused = serde_json::json!({"state":"not_established", "refusal_reason":"none", "review_by_ms":1000});
        both_refused["low"] = measured_quota()["low"].clone();
        both_refused["high"] = measured_quota()["high"].clone();
        cases.push(("refusal with measured endpoints".into(), both_refused));
        for (case, quota) in cases {
            let (rows, rejects) = load_reporting_rejects(&quota_document(quota).to_string());
            assert_eq!(rejects.len(), 1, "{case}: {rejects:?}");
            assert!(
                rejects[0].contains("cell 0: quota_value"),
                "{case}: {rejects:?}"
            );
            assert_eq!(rows.len(), 1, "{case}: the price must survive");
            assert_eq!(rows[0].price.as_ref().unwrap().minor_units, 2000, "{case}");
            assert!(
                rows[0].quota_value.is_none(),
                "{case}: invalid quota must not load"
            );
        }
    }

    #[test]
    fn a_price_refusal_cannot_carry_a_quota_value() {
        for quota in [
            measured_quota(),
            serde_json::json!({"state":"not_established", "refusal_reason":"no measured account", "review_by_ms":1000}),
        ] {
            let mut doc = quota_document(quota);
            doc["cells"][0]["price"] = serde_json::Value::Null;
            doc["cells"][0]["refusal_reason"] = "tier is ambiguous".into();
            let (rows, rejects) = load_reporting_rejects(&doc.to_string());
            assert_eq!(rejects.len(), 1);
            assert_eq!(rows.len(), 1);
            assert!(rows[0].price.is_none());
            assert!(rows[0].quota_value.is_none());
            assert_eq!(rows[0].refusal_reason.as_deref(), Some("tier is ambiguous"));
        }
    }

    #[test]
    fn changing_only_quota_value_writes_no_plan_price_era() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = fusiform_store::CatalogStore::open(&cortexkit_store_types::StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: cortexkit_store_types::Isolation::Module,
            backend: cortexkit_store_types::StorageBackend::Sqlite {
                path: path.to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let mut doc: serde_json::Value = serde_json::from_str(PLAN_PRICES).unwrap();
        let (rows, rejects) = load_reporting_rejects(&doc.to_string());
        assert!(rejects.is_empty());
        assert_eq!(
            store.append_plan_prices(&store_rows(&rows)).unwrap(),
            rows.len()
        );
        // Change a measured quota value, its observation time and review date,
        // without changing the price claim that append_plan_prices compares.
        // The cell is found by state, not position, so re-curating which rows
        // are measured does not break this test.
        let i = doc["cells"]
            .as_array()
            .unwrap()
            .iter()
            .position(|cell| cell["quota_value"]["state"] == "measured")
            .expect("the shipped file has a measured quota value");
        let quota = &mut doc["cells"][i]["quota_value"];
        let as_of = quota["as_of_ms"].as_i64().unwrap();
        quota["low"]["units"] = (quota["low"]["units"].as_i64().unwrap() + 1).into();
        quota["as_of_ms"] = (as_of + 86_400_000).into();
        quota["review_by_ms"] = (as_of + 31 * 86_400_000).into();
        let (changed, rejects) = load_reporting_rejects(&doc.to_string());
        assert!(rejects.is_empty(), "{rejects:?}");
        let quotas = |rows: &[PlanPrice]| {
            rows.iter()
                .map(|r| r.quota_value.clone())
                .collect::<Vec<_>>()
        };
        assert_ne!(
            quotas(&rows),
            quotas(&changed),
            "the edit must change a loaded quota value"
        );
        assert_eq!(store.append_plan_prices(&store_rows(&changed)).unwrap(), 0);
        let conn = rusqlite::Connection::open(path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM plan_price_era", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count,
            rows.len() as i64,
            "quota changes must not enter the price history"
        );
    }

    #[test]
    fn overdue_quota_values_fire_for_both_shapes() {
        for quota in [
            measured_quota(),
            serde_json::json!({"state":"not_established", "refusal_reason":"no measured account", "review_by_ms":1000}),
        ] {
            let (rows, rejects) = load_reporting_rejects(&quota_document(quota).to_string());
            assert!(rejects.is_empty(), "{rejects:?}");
            let overdue = overdue_at(&rows, 1000 + 3 * 86_400_000);
            assert_eq!(
                overdue.len(),
                1,
                "the quota expires independently of its price"
            );
            let message = overdue_report(&overdue);
            assert!(
                message.contains("acme/pro quota_value") && message.contains("3 day(s)"),
                "{message}"
            );
            assert!(
                message.contains("daily rows") || message.contains("no measured account"),
                "{message}"
            );
            assert!(
                overdue_at(&rows, 999).is_empty(),
                "an in-date quota must not fire"
            );
        }
    }

    /// One priced row and one refusal, so a mapping test can assert BOTH
    /// directions. A fixture with only one kind lets a mapping that handles
    /// neither pass half the assertions.
    fn rows_for_test() -> &'static [PlanPrice] {
        static ROWS: OnceLock<Vec<PlanPrice>> = OnceLock::new();
        ROWS.get_or_init(|| {
            let doc = r#"{"cells":[
                {"provider_id":"acme","tier":"pro","name":"Pro",
                 "price":{"minor_units":2000,"exponent":2,"currency":"USD","period":"month"},
                 "boundary_at_ms":1,"established_by":"x","established_at_ms":2,
                 "review_by_ms":3,"source_ref":"s"},
                {"provider_id":"acme","tier":"enterprise","price":null,
                 "refusal_reason":"tier observed, no published price",
                 "boundary_at_ms":1,"established_by":"x","established_at_ms":2,
                 "review_by_ms":3,"source_ref":"s"}
            ]}"#;
            let (rows, rejects) = load_reporting_rejects(doc);
            assert!(rejects.is_empty(), "{rejects:?}");
            rows
        })
    }

    /// The shipped file parses with nothing rejected.
    ///
    /// The rejects are non-fatal at runtime precisely so this test is what
    /// catches a malformed row, before a release rather than after one.
    #[test]
    fn the_shipped_file_has_no_rejects() {
        let (rows, rejects) = load_reporting_rejects(PLAN_PRICES);
        assert!(
            rejects.is_empty(),
            "the shipped file must parse: {rejects:?}"
        );
        assert!(
            !rows.is_empty(),
            "and it must contain rows — an empty file would satisfy the assertion \
             above while proving nothing"
        );
        let unnamed: std::collections::BTreeSet<_> = rows
            .iter()
            .filter(|row| row.price.is_some() && row.name.is_none())
            .map(|row| (row.provider_id.as_str(), row.tier.as_str()))
            .collect();
        assert_eq!(
            unnamed,
            [
                ("openai", "pro_100"),
                ("openai", "pro_200"),
                ("openai", "pro_500")
            ]
            .into()
        );
    }

    /// A reader offers plans by name, so a plan without a published price must
    /// still carry one. The only row without a price and a name is the OpenAI
    /// plan string that could mean several plans.
    #[test]
    fn shipped_plans_have_stable_keys_and_unpriced_plans_have_names() {
        let mut unnamed_refusals = Vec::new();
        for row in rows() {
            let key = row.tier.as_bytes();
            assert!(
                key.len() <= 32
                    && key.first().is_some_and(u8::is_ascii_lowercase)
                    && key
                        .iter()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_'),
                "{}/{}: not a plan key",
                row.provider_id,
                row.tier
            );
            if row.price.is_none() && row.name.is_none() {
                unnamed_refusals.push((row.provider_id.as_str(), row.tier.as_str()));
            }
        }
        assert_eq!(unnamed_refusals, [("openai", "pro")]);
    }

    /// Every incoherent shape is named with its cell, rather than reaching the
    /// store and failing as a constraint violation with no file position.
    ///
    /// Driven through the loader with synthetic documents, because the shipped
    /// file is by definition correct and cannot exercise any of this.
    #[test]
    fn incoherent_rows_are_rejected_with_their_position() {
        let no_reason = r#"{"cells":[{"provider_id":"a","tier":"t","price":null,
            "boundary_at_ms":1,"established_by":"x","established_at_ms":2,
            "review_by_ms":3,"source_ref":"s"}]}"#;
        let (rows, rejects) = load_reporting_rejects(no_reason);
        assert!(rows.is_empty());
        assert!(
            rejects
                .iter()
                .any(|r| r.contains("cell 0") && r.contains("WHICH")),
            "an absent price must say which absence it is: {rejects:?}"
        );

        let both = r#"{"cells":[{"provider_id":"a","tier":"t",
            "price":{"minor_units":1,"exponent":2,"currency":"USD","period":"month"},
            "refusal_reason":"why","boundary_at_ms":1,"established_by":"x",
            "established_at_ms":2,"review_by_ms":3,"source_ref":"s"}]}"#;
        let (rows, rejects) = load_reporting_rejects(both);
        assert!(rows.is_empty());
        assert!(
            rejects
                .iter()
                .any(|r| r.contains("both a price and a refusal")),
            "a row cannot do both: {rejects:?}"
        );

        let half = r#"{"cells":[{"provider_id":"a","tier":"t",
            "price":{"minor_units":1},"boundary_at_ms":1,"established_by":"x",
            "established_at_ms":2,"review_by_ms":3,"source_ref":"s"}]}"#;
        let (rows, rejects) = load_reporting_rejects(half);
        assert!(rows.is_empty());
        assert!(
            rejects.iter().any(|r| r.contains("incomplete price")),
            "a bare number is not an amount: {rejects:?}"
        );

        let no_provenance = r#"{"cells":[{"provider_id":"a","tier":"t",
            "price":{"minor_units":1,"exponent":2,"currency":"USD","period":"month"},
            "boundary_at_ms":1}]}"#;
        let (rows, rejects) = load_reporting_rejects(no_provenance);
        assert!(rows.is_empty());
        assert!(
            rejects.iter().any(|r| r.contains("missing provenance")),
            "a row without an establisher serves exactly like one with a real \
             establisher, which is the whole thing this plane refuses: {rejects:?}"
        );

        let twice = r#"{"cells":[
            {"provider_id":"a","tier":"t","name":"Tier",
             "price":{"minor_units":1,"exponent":2,"currency":"USD","period":"month"},
             "boundary_at_ms":1,"established_by":"x","established_at_ms":2,
             "review_by_ms":3,"source_ref":"s"},
            {"provider_id":"a","tier":"t","name":"Tier",
             "price":{"minor_units":9,"exponent":2,"currency":"USD","period":"month"},
             "boundary_at_ms":1,"established_by":"x","established_at_ms":2,
             "review_by_ms":3,"source_ref":"s"}
        ]}"#;
        let (rows, rejects) = load_reporting_rejects(twice);
        assert_eq!(rows.len(), 1, "the first copy loads, the second is refused");
        assert!(
            rejects.iter().any(|r| r.contains("duplicates cell 0")),
            "a repeated cell must name the row it collides with, because the \
             reader has to find the OTHER one to decide which is right: {rejects:?}"
        );

        // CONTROL: a well-formed row must still load. Without this arm every
        // assertion above passes against a loader that rejects everything.
        let good = r#"{"cells":[{"provider_id":"anthropic","tier":"pro","name":"Pro",
            "price":{"minor_units":2000,"exponent":2,"currency":"USD","period":"month"},
            "boundary_at_ms":1,"established_by":"x","established_at_ms":2,
            "review_by_ms":3,"source_ref":"s"}]}"#;
        let (rows, rejects) = load_reporting_rejects(good);
        assert!(rejects.is_empty(), "control: {rejects:?}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].price.as_ref().expect("priced").minor_units, 2000);
    }

    /// No curated price, quota value or service-tier entitlement is overdue.
    ///
    /// CI runs this test on pushes and on its daily 06:00 schedule. The daily
    /// run catches a review date passing even when no edit triggers a push:
    /// curated facts can go stale without anyone changing the repository.
    /// It reads the real clock because a fixed instant would test only the
    /// comparison, not whether the shipped facts are still within review.
    #[test]
    fn no_curated_price_is_past_its_review_date() {
        let (rows, rejects) = load_reporting_rejects(PLAN_PRICES);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert!(!rows.is_empty(), "a file with no rows cannot be overdue");

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is after 1970")
            .as_millis() as i64;

        let overdue = overdue_at(&rows, now);
        assert!(overdue.is_empty(), "\n\n{}", overdue_report(&overdue));
    }

    /// The gate fires, and its message says the four things a reader needs.
    ///
    /// Without this the test above passes every day until the first lapse, and
    /// the first person to meet a real failure meets an untested message at the
    /// moment they are least inclined to read carefully.
    #[test]
    fn an_overdue_row_fires_and_the_message_is_actionable() {
        let doc = r#"{"cells":[{"provider_id":"acme","tier":"pro","name":"Pro",
            "price":{"minor_units":2000,"exponent":2,"currency":"USD","period":"month"},
            "boundary_at_ms":1,"established_by":"x","established_at_ms":2,
            "review_by_ms":1000,"source_ref":"https://example/pricing"}]}"#;
        let (rows, rejects) = load_reporting_rejects(doc);
        assert!(rejects.is_empty(), "{rejects:?}");

        let overdue = overdue_at(&rows, 1000 + 86_400_000 * 3);
        assert_eq!(overdue.len(), 1, "an expired row must be reported");
        assert_eq!(overdue[0].days_overdue, 3);

        let msg = overdue_report(&overdue);
        assert!(
            msg.contains("NOT A BUILD FAILURE"),
            "must lead with this, or a reader spends the first minutes \
             debugging a build that is fine: {msg}"
        );
        assert!(
            msg.contains("acme/pro") && msg.contains("3 day(s)"),
            "must name the row and how far overdue, or someone hunts a file: {msg}"
        );
        assert!(
            msg.contains("https://example/pricing"),
            "must carry the source, so checking is a click rather than a search: {msg}"
        );
        assert!(
            msg.contains("unchanged is a real result"),
            "must say what to commit when the price did NOT move, or 'nothing \
             changed' reads as wasted work and the next reader skips it: {msg}"
        );
        assert!(
            msg.contains("CANNOT tell you"),
            "must state its own limit: it knows nobody looked recently, not \
             that the price is correct: {msg}"
        );

        // CONTROL: a row still in date must NOT fire, or the gate reports
        // everything and its output becomes noise.
        assert!(
            overdue_at(&rows, 999).is_empty(),
            "a row inside its review window must not be reported"
        );
    }

    /// A refusal maps to the store with NO money parts, period included.
    ///
    /// The mapping defaulted `period` to "month" for refusals when it lived at
    /// the startup call site, where nothing could reach it. A minted period is
    /// indistinguishable downstream from one the source stated — the
    /// fill-a-slot-to-satisfy-the-type class, in a plane whose entire subject
    /// is which claims have a page behind them.
    #[test]
    fn a_refusal_carries_no_money_parts_at_all() {
        let rows = store_rows(rows_for_test());

        let refusal = rows
            .iter()
            .find(|r| r.minor_units.is_none())
            .expect("the fixture must contain a refusal");
        assert!(refusal.exponent.is_none());
        assert!(refusal.currency.is_none());
        assert!(
            refusal.period.is_none(),
            "a refusal has no price and therefore no period; minting one makes \
             it indistinguishable from a stated period"
        );
        assert!(refusal.refusal_reason.is_some());

        // CONTROL: a priced row must carry all four, or the assertions above
        // pass against a mapping that drops the money parts entirely.
        let priced = rows
            .iter()
            .find(|r| r.minor_units.is_some())
            .expect("the fixture must contain a priced row");
        assert!(priced.exponent.is_some());
        assert!(priced.currency.is_some());
        assert_eq!(priced.period.as_deref(), Some("month"));
        assert!(priced.refusal_reason.is_none());
    }

    /// The served policy is the STATEMENT, and its argument stays in the file.
    ///
    /// The two were one field, and driving the CLI against a live daemon showed
    /// what that cost: four rows of prices under a 1,243-character paragraph
    /// arguing for monthly-billed over annual. A consumer decoding it got
    /// reasoning it cannot act on; an operator got a wall they would skip. A
    /// policy a reader skips is a policy nobody knows.
    ///
    /// 400 SITS BETWEEN THE TWO MEASURED VALUES, with margin on both sides:
    /// the policy-as-argument ran to 1,243 characters and the policy-as-
    /// statement is 188. So the bound is derived rather than chosen — it is
    /// twice the good value and a third of the bad one, which leaves room for a
    /// legitimate edit while catching a relapse into prose.
    ///
    /// Deliberately loose for that reason. A tighter number would fail on a
    /// sentence someone adds for a real reason, and a bound that fires on good
    /// work teaches its reader to raise it.
    #[test]
    fn the_served_policy_is_a_statement_rather_than_an_argument() {
        let doc: serde_json::Value =
            serde_json::from_str(PLAN_PRICES).expect("the shipped file parses");

        let served = doc["unit_policy"].as_str().expect("a policy is served");
        assert!(
            served.len() < 400,
            "the served policy is {} chars; the reasoning belongs in \
             why_this_basis, which is not on the wire",
            served.len()
        );

        // It must still STATE the basis. Without this the assertion above
        // passes against an empty string, and a consumer assuming a basis is
        // the failure the field exists to prevent.
        for term in ["US list", "monthly-billed", "web subscription"] {
            assert!(
                served.contains(term),
                "the served policy must name {term:?}: {served}"
            );
        }

        // And the argument must survive SOMEWHERE, or splitting it out becomes
        // a way to quietly delete it.
        let why = doc["why_this_basis"]
            .as_str()
            .expect("the reasoning is kept in the file");
        assert!(
            why.contains("FAILURE DIRECTION"),
            "the reason monthly-billed was chosen must survive the split"
        );
    }

    /// The file carries a concise tier-vocabulary statement for consumers.
    /// `tier` names a vendor tier, not an account's API plan string; leaving
    /// that distinction implicit would invite consumers to make a wrong join.
    /// The response serves the statement, while the longer worked example
    /// stays in `why_tier_vocabulary` for whoever curates the file.
    #[test]
    fn the_tier_vocabulary_is_a_served_statement() {
        let doc: serde_json::Value =
            serde_json::from_str(PLAN_PRICES).expect("the shipped file parses");

        let served = doc["tier_vocabulary"]
            .as_str()
            .expect("a tier vocabulary is served");
        assert!(
            served.len() < 400,
            "the served vocabulary is {} chars; the example belongs in \
             why_tier_vocabulary, which is not on the wire",
            served.len()
        );

        // It must still say the two things a consumer acts on: what the column
        // IS, and that mapping is theirs. Without these the length assertion
        // passes against an empty string.
        // CASE-INSENSITIVE, and that is not laziness. I made this exact
        // mistake in a route assertion earlier today: pinning to CASING fails
        // on an edit that changes nothing the test cares about, which teaches
        // its reader to edit the test rather than the code.
        let lower = served.to_lowercase();
        for term in ["tier name", "api plan string", "map it"] {
            assert!(
                lower.contains(term),
                "the served vocabulary must name {term:?}: {served}"
            );
        }

        // And the example must survive the split, or splitting becomes a way to
        // delete it quietly.
        let why = doc["why_tier_vocabulary"]
            .as_str()
            .expect("the worked example is kept in the file");
        assert!(
            why.contains("Pro 5x") || why.contains("pro_5x"),
            "the concrete case must survive: {why}"
        );
    }

    /// A refusal cell is a ROW, not a dropped one.
    ///
    /// The distinction is the plane's reason for existing: a tier nobody has
    /// looked at and a tier whose vendor publishes no price are different
    /// states, and only the second is a completed job. Dropping refusals would
    /// collapse them into one absence and produce a backlog indistinguishable
    /// from finished work.
    /// # Driven from a synthetic document, and it took a failure to see why
    ///
    /// This ran against the SHIPPED file and asserted it carried a refusal.
    /// That passed while two rows were refusals and broke the moment both were
    /// sourced properly — a test about LOADER BEHAVIOUR coupled to whether the
    /// curated data happened to contain the case.
    ///
    /// The data is free to have no refusals; the loader must still handle one.
    /// Tying the two made correcting a row look like breaking a test, which is
    /// the pressure that eventually keeps a wrong row in a file.
    #[test]
    fn a_refusal_is_a_row_rather_than_a_silence() {
        let doc = r#"{"cells":[
            {"provider_id":"acme","tier":"enterprise","price":null,
             "refusal_reason":"tier observed, no published price at this source",
             "boundary_at_ms":1,"established_by":"x","established_at_ms":2,
             "review_by_ms":3,"source_ref":"https://example/pricing"},
            {"provider_id":"acme","tier":"pro","name":"Pro",
             "price":{"minor_units":2000,"exponent":2,"currency":"USD","period":"month"},
             "boundary_at_ms":1,"established_by":"x","established_at_ms":2,
             "review_by_ms":3,"source_ref":"https://example/pricing"}
        ]}"#;
        let (rows, rejects) = load_reporting_rejects(doc);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(
            rows.len(),
            2,
            "a refusal is a ROW: dropping it would collapse 'nobody looked' into \
             'looked and found nothing published', and only the second is a \
             completed job"
        );

        let refusals: Vec<_> = rows.iter().filter(|r| r.price.is_none()).collect();
        assert_eq!(refusals.len(), 1, "the refusal must survive loading");
        for r in &refusals {
            assert!(
                r.refusal_reason.is_some(),
                "{}/{} refuses without saying why",
                r.provider_id,
                r.tier
            );
            assert!(
                !r.source_ref.is_empty(),
                "{}/{} must name the page that does NOT publish the price, so a \
                 reviewer can check the same source rather than guess at one",
                r.provider_id,
                r.tier
            );
        }
    }
    #[test]
    fn parsed_amount_owns_the_currency_and_period() {
        fn owns_allocation<T>(_: &T) -> bool {
            std::mem::needs_drop::<T>()
        }
        let document = concurrency_document(concurrency_value()).to_string();
        let (rows, rejected) = load_reporting_rejects(&document);
        assert!(rejected.is_empty(), "{rejected:?}");
        let amount = rows[0].price.as_ref().unwrap();
        assert!(
            owns_allocation(&amount.currency),
            "the currency must be freed when the parsed row is dropped"
        );
        assert!(
            owns_allocation(&amount.period),
            "the period must be freed when the parsed row is dropped"
        );
    }
}
