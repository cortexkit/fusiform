use super::*;
use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
use fusiform_curate::curate;

#[test]
fn publisher_seed_matches_catalog_get_for_every_row() {
    let dir = crate::test_tempdir();
    let store = super::open_with_curation(&StorageDescriptor {
        module_id: "fusiform".into(),
        storage_namespace: "default".into(),
        isolation: Isolation::Module,
        backend: StorageBackend::Sqlite {
            path: dir.path().join("catalog.db").to_string_lossy().into_owned(),
        },
    })
    .unwrap();
    crate::seed::seed_if_empty(&store).unwrap();
    // Lift only the transport size cap. The read is still the same plain
    // catalog.get that parses, renders, and merges the whole seeded store.
    let mut served = serve_catalog_get_with_limits(&store, b"{}", usize::MAX, usize::MAX).unwrap();
    let mut upstream = crate::seed::upstream_state().unwrap();
    upstream.resolved_at_ms = served.resolved_at_ms;
    // A fresh store has operator claims from the historical schema import.
    // Pass them separately: they are not facts in the upstream models.dev seed.
    let quality = read_quality_at(&store, None).unwrap();
    let mut published = curate(upstream, &crate::curation::embedded(), &quality);
    let regional = &published.models
        ["fireworks-ai/accounts/fireworks/routers/deepseek-v4p1-flash-1214-us-spot"];
    assert_eq!(
        regional["model.variant_of"],
        serde_json::json!({
            "model_id":"accounts/fireworks/models/deepseek-v4p1-flash-1214",
            "levels":["spot"],"region":"us"
        })
    );
    assert_eq!(published.models.len(), served.models.len());
    for (id, facts) in std::mem::take(&mut published.models) {
        assert!(
            !facts.contains_key("model.variant_of") || !facts.contains_key("model.mode_of"),
            "{id} has both Fireworks variant and twin markers"
        );
        let actual = served
            .models
            .remove(&id)
            .unwrap_or_else(|| panic!("no catalog.get row for {id}"));
        assert_eq!(
            serde_json::to_string(&facts).unwrap(),
            serde_json::to_string(&actual).unwrap(),
            "model {id}"
        );
    }
    assert!(served.models.is_empty());
    assert_eq!(
        serde_json::to_value(published).unwrap(),
        serde_json::to_value(served).unwrap()
    );
}

#[test]
fn publisher_drops_a_pairing_whose_base_prices_the_level() {
    let mut upstream = crate::seed::upstream_state().unwrap();
    upstream
        .models
        .get_mut("moonshotai")
        .unwrap()
        .get_mut("kimi-k3.1-pro")
        .unwrap()
        .insert(
            "rate.input.mode.fast".into(),
            r#"{"state":"priced","units":700,"exponent":9,"currency":"USD"}"#.into(),
        );
    let published = curate(
        upstream,
        &crate::curation::embedded(),
        &fusiform_curate::Quality::default(),
    );
    let base = &published.models["moonshotai/kimi-k3.1-pro"];
    assert_eq!(base["rate.input.mode.fast"]["units"], 700);
    assert!(!base.contains_key("rate.output.mode.fast"));
    assert!(!base.contains_key("route.mode_wire_ids"));
    assert!(!published.models["moonshotai/kimi-k3.1-pro-highspeed"].contains_key("model.mode_of"));
    assert!(published
        .speed_twins
        .iter()
        .all(|pair| pair.model != "moonshotai/kimi-k3.1-pro"));
}

#[test]
fn publisher_keeps_a_pairing_whose_withdrawn_base_priced_the_level() {
    let _curated = billing_plane_tests::curated_kimi_pro();
    let mut upstream = crate::seed::upstream_state().unwrap();
    let base = upstream
        .models
        .get_mut("moonshotai")
        .unwrap()
        .get_mut("kimi-k3.1-pro")
        .unwrap();
    base.insert("existence".into(), r#""absent""#.into());
    base.insert(
        "rate.input.mode.fast".into(),
        r#"{"state":"priced","units":700,"exponent":9,"currency":"USD"}"#.into(),
    );
    let published = curate(
        upstream,
        &crate::curation::embedded(),
        &fusiform_curate::Quality::default(),
    );
    let base = &published.models["moonshotai/kimi-k3.1-pro"];
    let twin = &published.models["moonshotai/kimi-k3.1-pro-highspeed"];
    assert_eq!(base["rate.input"]["units"], 300);
    assert_eq!(base["rate.input.mode.fast"], twin["rate.input"]);
    assert!(base.contains_key("route.mode_wire_ids"));
    assert!(twin.contains_key("model.mode_of"));
}

#[test]
fn publisher_lends_no_price_of_a_withdrawn_creator_model() {
    let row = |facts: &[(&str, &str)]| -> fusiform_curate::RawFacts {
        facts
            .iter()
            .map(|(key, raw)| (key.to_string(), raw.to_string()))
            .collect()
    };
    // An alias of the reseller's row serves that row's facts, so it follows the same rule.
    let mut alias = crate::aliases::aliases().values().next().unwrap().clone();
    alias.target_provider_id = "synthetic-reseller".into();
    alias.target_model_id = "glm-x".into();
    let aliases = fusiform_curate::aliases::Aliases::from([(
        ("synthetic-alias".to_string(), "glm-x".to_string()),
        alias,
    )]);
    let inherits = |existence: &str| {
        let mut upstream = crate::seed::upstream_state().unwrap();
        for (provider, facts) in [
            (
                "zai",
                row(&[
                    ("existence", existence),
                    (
                        "rate.input",
                        r#"{"state":"priced","units":700,"exponent":9,"currency":"USD"}"#,
                    ),
                ]),
            ),
            (
                "synthetic-reseller",
                row(&[
                    ("existence", r#""present""#),
                    ("model.family", r#""glm""#),
                    ("model.open_weights", "true"),
                ]),
            ),
        ] {
            upstream
                .models
                .entry(provider.into())
                .or_default()
                .insert("glm-x".into(), facts);
        }
        let published = curate(
            upstream,
            &fusiform_curate::CurationSet {
                aliases: &aliases,
                ..crate::curation::embedded()
            },
            &fusiform_curate::Quality::default(),
        );
        ["synthetic-reseller/glm-x", "synthetic-alias/glm-x"]
            .map(|id| published.models[id].contains_key("rate.input"))
    };
    assert_eq!(
        inherits(r#""present""#),
        [true, true],
        "control: the row and its alias"
    );
    assert_eq!(inherits(r#""absent""#), [false, false]);
}
