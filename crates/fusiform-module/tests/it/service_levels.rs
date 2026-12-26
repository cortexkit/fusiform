use fusiform_core::{BoundaryKind, Timestamp};
use fusiform_module::route::{serve_catalog_get, serve_history};
use fusiform_store::{ingest::plan_ingest, CatalogStore};
use serde_json::{json, Value};

pub(super) const BASE: &str = "accounts/fireworks/models/deepseek-v4p1-flash-1214";
pub(super) const ROUTER: &str = "accounts/fireworks/routers/deepseek-v4p1-flash-1214";
pub(super) const MISSING_SPOT: &str = "accounts/fireworks/routers/missing-spot";
const PROVIDER: &str = "fireworks-ai";
const RELEASE: i64 = 1_797_724_800_000;

fn seed() -> Value {
    let full: Value =
        serde_json::from_str(include_str!("../../data/models-dev-seed.json")).unwrap();
    let mut provider = full[PROVIDER].clone();
    provider["models"].as_object_mut().unwrap().retain(|id, _| {
        id == BASE
            || id
                .strip_prefix(ROUTER)
                .is_some_and(|tail| tail.starts_with('-'))
    });
    json!({PROVIDER:provider})
}

pub(super) fn fireworks_store() -> (CatalogStore, tempfile::TempDir) {
    let mut upstream = seed();
    add_spot_router(&mut upstream, MISSING_SPOT);
    super::temperature::store(upstream)
}

fn add_spot_router(upstream: &mut Value, id: &str) {
    let rows = upstream[PROVIDER]["models"].as_object_mut().unwrap();
    let mut card = rows[&format!("{ROUTER}-spot")].clone();
    card["id"] = json!(id);
    rows.insert(id.to_owned(), card);
}

fn get(store: &CatalogStore, args: Value) -> Value {
    serde_json::to_value(serve_catalog_get(store, &serde_json::to_vec(&args).unwrap()).unwrap())
        .unwrap()
}

fn model(store: &CatalogStore, id: &str) -> Value {
    let result = get(store, json!({"provider_id":PROVIDER,"model_id":id}));
    result["models"][format!("{PROVIDER}/{id}")].clone()
}

#[test]
fn upstream_service_levels_flow_to_catalog_get() {
    let mut upstream = seed();
    let base = &mut upstream[PROVIDER]["models"][BASE];
    for (mode, price) in [
        ("fast", 1),
        ("ultrafast", 2),
        ("priority", 3),
        ("flex", 4),
        ("spot", 5),
        ("future", 6),
    ] {
        base["experimental"]["modes"][mode] = json!({"cost":{"text":{"input":{"price":price}}}});
    }
    let (store, _dir) = super::temperature::store(upstream);
    let facts = model(&store, BASE);
    for (mode, price) in [
        ("fast", 1),
        ("ultrafast", 2),
        ("priority", 3),
        ("flex", 4),
        ("spot", 5),
    ] {
        assert_eq!(
            facts[format!("rate.input.mode.{mode}")]["units"],
            i64::from(price) * 1_000_000_000,
            "{mode}"
        );
    }
    assert!(facts.get("rate.input.mode.future").is_none());
}

#[test]
fn fireworks_service_levels_pair_and_keep_the_twin_prices() {
    let mut upstream = seed();
    upstream[PROVIDER]["models"][ROUTER] = upstream[PROVIDER]["models"][BASE].clone();
    upstream[PROVIDER]["models"][ROUTER]["id"] = json!(ROUTER);
    let (store, _dir) = super::temperature::store(upstream);
    let result = get(&store, json!({"provider_id":PROVIDER}));
    let rows = &result["models"];
    for (mode, label) in [
        ("spot", "Spot"),
        ("flex", "Flex"),
        ("ultrafast", "Ultra-fast"),
    ] {
        let variant = format!("{ROUTER}-{mode}");
        let twin = &rows[format!("{PROVIDER}/{variant}")];
        assert_eq!(twin["model.mode_of"], json!({"model_id":BASE,"mode":mode}));
        assert!(twin.get("model.variant_of").is_none(), "{variant}");
        for id in [BASE, ROUTER] {
            let base = &rows[format!("{PROVIDER}/{id}")];
            assert_eq!(base["route.mode_wire_ids"][mode], variant);
            assert_eq!(base["route.mode_labels"][mode], label);
            for role in ["input", "output", "cache_read"] {
                let full_price = &twin[format!("rate.{role}")];
                assert!(matches!(
                    full_price["state"].as_str(),
                    Some("priced" | "stated_zero")
                ));
                assert_eq!(&base[format!("rate.{role}.mode.{mode}")], full_price);
            }
        }
    }
    assert_eq!(
        rows[format!("{PROVIDER}/{BASE}")]["rate.cache_read.mode.flex"]["state"],
        "stated_zero"
    );
    for (suffix, levels, region) in [
        ("flex-spot", json!(["flex", "spot"]), None),
        ("us", json!([]), Some("us")),
        ("us-spot", json!(["spot"]), Some("us")),
    ] {
        let row = &rows[format!("{PROVIDER}/{ROUTER}-{suffix}")];
        assert_eq!(row["rate.input"]["state"], "priced");
        assert!(row.get("model.mode_of").is_none(), "{suffix}");
        assert_eq!(
            row["model.variant_of"],
            json!({"model_id":BASE,"levels":levels,"region":region}),
            "{suffix}"
        );
    }
    for base in [BASE, ROUTER] {
        assert!(rows[format!("{PROVIDER}/{base}")]
            .get("model.variant_of")
            .is_none());
    }
}

/// The search for uncertain values goes through the history of every provider, and
/// a reply about the current catalog has no use for its result.
#[test]
fn current_fireworks_reads_do_not_search_the_history_for_uncertain_values() {
    let (store, _dir) = fireworks_store();
    let spot = format!("{ROUTER}-spot");
    for (args, searches) in [
        (json!({"provider_id":PROVIDER,"model_id":BASE}), 0),
        (json!({"provider_id":PROVIDER,"model_id":&spot}), 0),
        (json!({"provider_id":PROVIDER}), 0),
        // A reply about the past still names them, by one search of its own.
        (json!({"provider_id":PROVIDER,"at_ms":RELEASE}), 1),
    ] {
        let (reply, reads) =
            fusiform_store::test_support::count_reads(|| get(&store, args.clone()));
        let wire_ids = &reply["models"][format!("{PROVIDER}/{BASE}")]["route.mode_wire_ids"];
        assert!(
            args.get("at_ms").is_some() || args["model_id"] == spot || wire_ids["spot"] == spot
        );
        assert_eq!(
            reads.get("uncertainty").copied().unwrap_or(0),
            searches,
            "{args}"
        );
    }
}

#[test]
fn fireworks_service_levels_refuse_a_different_model_and_keep_native_rates() {
    let mut upstream = seed();
    let rows = &mut upstream[PROVIDER]["models"];
    rows[format!("{ROUTER}-flex")]["canonical_id"] = json!("deepseek/another-model");
    rows[BASE]["experimental"]["modes"]["spot"] = json!({"cost":{"text":{"input":{"price":10}}}});
    let (store, _dir) = super::temperature::store(upstream);
    let facts = model(&store, BASE);
    assert_eq!(facts["rate.input.mode.spot"]["units"], 10_000_000_000_i64);
    assert!(facts.get("rate.output.mode.spot").is_none());
    assert!(facts["route.mode_wire_ids"].get("spot").is_none());
    assert!(facts["route.mode_wire_ids"].get("flex").is_none());
    assert!(facts["route.mode_wire_ids"].get("ultrafast").is_some());
    let mismatched = model(&store, &format!("{ROUTER}-flex"));
    assert!(mismatched.get("model.mode_of").is_none());
    assert_eq!(
        mismatched["model.variant_of"],
        json!({"model_id":null,"levels":["flex"],"region":null})
    );
    let collision = model(&store, &format!("{ROUTER}-spot"));
    assert!(collision.get("model.mode_of").is_none());
    assert_eq!(
        collision["model.variant_of"],
        json!({"model_id":BASE,"levels":["spot"],"region":null})
    );
}

#[test]
fn fireworks_variant_of_marks_missing_bases_and_other_regions() {
    let canada = format!("{ROUTER}-ca-spot");
    let mut upstream = seed();
    for id in [MISSING_SPOT, &canada] {
        add_spot_router(&mut upstream, id);
    }
    let (store, _dir) = super::temperature::store(upstream);
    for (id, model_id, region) in [
        (MISSING_SPOT, None, None),
        (&canada, Some(BASE), Some("ca")),
    ] {
        let response = get(
            &store,
            json!({"provider_id":PROVIDER,"model_id":id,"fact_prefixes":["model.variant_of"]}),
        );
        assert_eq!(
            response["models"][format!("{PROVIDER}/{id}")],
            json!({"model.variant_of":{"model_id":model_id,"levels":["spot"],"region":region}}),
            "{id}"
        );
    }
}

#[test]
fn fireworks_service_levels_start_at_release_and_follow_later_rows() {
    let mut upstream = seed();
    let spot = format!("{ROUTER}-spot");
    let late = format!("{ROUTER}-flex");
    let regional = format!("{ROUTER}-us");
    let late_regional = format!("{ROUTER}-us-spot");
    let rows = upstream[PROVIDER]["models"].as_object_mut().unwrap();
    rows.remove(&late);
    rows.remove(&late_regional);
    let (store, _dir) = super::temperature::store(upstream);
    // The publication date, not the date when the source was read, starts the rule.
    let rule: Value = serde_json::from_str(include_str!("../../data/speed-twins.json")).unwrap();
    let mut before = rule.clone();
    before.as_object_mut().unwrap().remove("fireworks_rule");
    let release = RELEASE + 1_000;
    for (instant, doc) in [(RELEASE, before), (release, rule)] {
        fusiform_module::curation::append_snapshot_documents(
            &store,
            &[("speed-twins".to_owned(), doc)].into(),
            instant,
        )
        .unwrap();
    }
    let date = |at| {
        get(
            &store,
            json!({"provider_id":PROVIDER,"model_id":BASE,"at_ms":at}),
        )
    };
    let identity = format!("{PROVIDER}/{BASE}");
    assert!(date(release - 1)["models"][&identity]
        .get("rate.input.mode.spot")
        .is_none());
    assert_eq!(
        date(release)["models"][&identity]["rate.input.mode.spot"],
        model(&store, &spot)["rate.input"]
    );
    assert!(date(release)["models"][&identity]
        .get("rate.input.mode.flex")
        .is_none());

    let dated_variant = |id, at| {
        get(
            &store,
            json!({"provider_id":PROVIDER,"model_id":id,"at_ms":at,"fact_prefixes":["model.variant_of"]}),
        )["models"][format!("{PROVIDER}/{id}")]["model.variant_of"]
            .clone()
    };
    assert!(dated_variant(&regional, release - 1).is_null());
    assert_eq!(
        dated_variant(&regional, release),
        json!({"model_id":BASE,"levels":[],"region":"us"})
    );
    assert!(dated_variant(&spot, release).is_null());

    let real = seed();
    let catalog =
        fusiform_core::normalize::normalize_models_dev(&serde_json::to_vec(&real).unwrap())
            .unwrap()
            .catalog;
    let plan = plan_ingest(
        &store,
        &catalog,
        Timestamp(release + 1),
        BoundaryKind::Seed,
        None,
    )
    .unwrap();
    store.append_eras(&plan.eras).unwrap();
    assert!(dated_variant(&late_regional, release).is_null());
    assert_eq!(
        date(release + 1)["models"][&identity]["rate.input.mode.flex"],
        model(&store, &late)["rate.input"]
    );
    assert_eq!(
        dated_variant(&late_regional, release + 1),
        json!({"model_id":BASE,"levels":["spot"],"region":"us"})
    );

    let history = serve_history(
        &store,
        &serde_json::to_vec(&json!({
            "provider_id":PROVIDER,"model_id":BASE,"fact_key":"rate.input.mode.spot","served":true
        }))
        .unwrap(),
    )
    .unwrap();
    let eras = serde_json::to_value(history).unwrap();
    assert_eq!(eras["served"][0]["state"], "absent");
    assert_eq!(eras["served"][1]["from_ms"], release);
    assert_eq!(eras["served"][1]["source"], "speed_twin");
}
