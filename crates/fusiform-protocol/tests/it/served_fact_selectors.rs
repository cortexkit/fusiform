use fusiform_protocol::{served_fact_key_matches, FactClass, SERVED_FACTS};

#[test]
fn cache_write_level_and_lifetime_selectors_are_checked_in_order() {
    let short = "rate.cache_write.mode.<level>.ttl.<lifetime>";
    let long = "rate.cache_write.above_context.<n>.mode.<level>.ttl.<lifetime>";
    for (family, key) in [
        (short, "rate.cache_write.mode.fast.ttl.1h"),
        (
            long,
            "rate.cache_write.above_context.272000.mode.ultrafast.ttl.12h",
        ),
    ] {
        assert!(SERVED_FACTS
            .iter()
            .any(|fact| fact.key == family && fact.class == FactClass::Money));
        assert!(served_fact_key_matches(family, key), "{key}");
        assert!(
            !served_fact_key_matches(if family == short { long } else { short }, key),
            "{key}"
        );
    }
    for key in [
        short,
        long,
        "rate.input.mode.fast.ttl.1h",
        "rate.cache_write.mode.unsupported.ttl.1h",
        "rate.cache_write.mode.fast.ttl.in_memory",
        "rate.cache_write.mode.fast.ttl.1h.extra",
        "rate.cache_write.ttl.1h.mode.fast",
        "rate.cache_write.above_context.0272000.mode.fast.ttl.12h",
        "rate.cache_write.above_context.0.mode.fast.ttl.12h",
        "rate.cache_write.mode.fast.above_context.272000.ttl.12h",
    ] {
        assert!(!served_fact_key_matches(short, key), "{key}");
        assert!(!served_fact_key_matches(long, key), "{key}");
    }
}

const FAMILY: &str = "limit.image_long_edge_px.above_images.<n>";

#[test]
fn image_count_selector_family_matches_concrete_thresholds() {
    let family = SERVED_FACTS.iter().find(|fact| fact.key == FAMILY).unwrap();
    assert_eq!(family.class, FactClass::Advisory);
    for key in [
        "limit.image_long_edge_px.above_images.14",
        "limit.image_long_edge_px.above_images.20",
        "limit.image_long_edge_px.above_images.1",
    ] {
        assert!(served_fact_key_matches(family.key, key), "{key}");
    }
    let base = SERVED_FACTS
        .iter()
        .find(|fact| fact.key == "limit.image_long_edge_px")
        .unwrap();
    assert!(served_fact_key_matches(base.key, base.key));
    assert!(!served_fact_key_matches(
        base.key,
        "limit.image_long_edge_px.above_images.20"
    ));
}

#[test]
fn image_count_selector_family_rejects_bad_suffixes() {
    let family = SERVED_FACTS.iter().find(|fact| fact.key == FAMILY).unwrap();
    for key in [
        "limit.image_long_edge_px.above_images.many",
        "limit.image_long_edge_px.above_images.0",
        "limit.image_long_edge_px.above_images.020",
        "limit.image_long_edge_px.above_images.+20",
        "limit.image_long_edge_px.above_images.-20",
        "limit.image_long_edge_px.above_images.20.1",
        "limit.image_long_edge_px.above_images.18446744073709551616",
        "limit.image_long_edge_px.above_images.",
        "limit.image_long_edge_px.above_images.<n>",
        "limit.image_long_edge_px",
        "limit.image_bytes.above_images.20",
    ] {
        assert!(
            !served_fact_key_matches(family.key, key),
            "accepted invalid selector: {key}"
        );
    }
}

#[test]
fn combined_context_mode_family_matches_only_canonical_token_rate_keys() {
    let family = "rate.<role>.above_context.<n>.mode.<value>";
    let fact = SERVED_FACTS.iter().find(|fact| fact.key == family).unwrap();
    assert_eq!(fact.class, FactClass::Money);
    for key in [
        "rate.input.above_context.272000.mode.ultrafast",
        "rate.output.above_context.200000.mode.priority",
        "rate.cache_read.above_context.1.mode.fast",
        "rate.cache_write.above_context.1.mode.flex",
        "rate.input.above_context.272000.mode.spot",
    ] {
        assert!(served_fact_key_matches(family, key), "{key}");
    }
    for key in [
        "rate.input.above_context.272000",
        "rate.input.mode.ultrafast",
        "rate.input.mode.ultrafast.above_context.272000",
        "rate.input.above_context.0272000.mode.ultrafast",
        "rate.input.above_context.0.mode.fast",
        "rate.input.above_context.1.mode.unknown",
        "rate.input.above_context.1.mode.fast.mode.flex",
        "rate.input.per_character.above_context.1.mode.fast",
        "rate.unknown.above_context.1.mode.fast",
        family,
    ] {
        assert!(!served_fact_key_matches(family, key), "{key}");
    }
}

#[test]
fn window_family_matches_only_window_names_after_a_canonical_token_rate() {
    let family = "rate.<role>.window.<name>";
    let fact = SERVED_FACTS.iter().find(|fact| fact.key == family).unwrap();
    assert_eq!(fact.class, FactClass::Money);
    for key in [
        "rate.input.window.peak",
        "rate.output.window.peak",
        "rate.cache_read.window.peak",
        "rate.cache_write.window.peak",
        "rate.reasoning.window.peak",
        "rate.input.above_context.200000.window.peak",
        "rate.input.mode.fast.window.peak",
        "rate.input.above_context.200000.mode.fast.window.peak",
        "rate.input.mode.spot.window.peak",
    ] {
        assert!(served_fact_key_matches(family, key), "{key}");
        assert!(fusiform_protocol::time_window_key(key).is_some(), "{key}");
    }
    for key in [
        "rate.input",
        "rate.input.window.offpeak",
        "rate.input.window.peak.window.peak",
        "rate.input.window.peak.mode.fast",
        "rate.input.mode.fast.above_context.200000.window.peak",
        "rate.input.above_context.0.window.peak",
        "rate.input_audio.window.peak",
        "rate.input.per_character.window.peak",
        "rate.cache_write.ttl.1h.window.peak",
        "rate.unknown.window.peak",
        family,
    ] {
        assert!(!served_fact_key_matches(family, key), "{key}");
    }
}

#[test]
fn unit_billed_rate_selectors_match_only_the_registered_dimension_and_value_shape() {
    let rows = [
        (
            "rate.output_image.per_image.resolution.<value>",
            "rate.output_image.per_image.resolution.1_5k",
        ),
        (
            "rate.output_video.per_second.audio.<value>",
            "rate.output_video.per_second.audio.voice_control",
        ),
        (
            "rate.output_video.per_video.resolution.<value>",
            "rate.output_video.per_video.resolution.720p",
        ),
        (
            "rate.input_audio.per_second.multilingual.<value>",
            "rate.input_audio.per_second.multilingual.off",
        ),
        (
            "rate.input_audio.per_second.keyterms.<value>",
            "rate.input_audio.per_second.keyterms.on",
        ),
        (
            "rate.output_video.per_second.resolution.<value>",
            "rate.output_video.per_second.resolution.3840x2160",
        ),
    ];
    for (family, key) in rows {
        let fact = SERVED_FACTS.iter().find(|fact| fact.key == family).unwrap();
        assert_eq!(fact.class, FactClass::Money);
        assert!(served_fact_key_matches(family, key), "{key}");
    }
    let family = rows[0].0;
    for key in [
        "rate.output_image.per_image",
        "rate.output_image.per_image.resolution.",
        "rate.output_image.per_image.resolution.<value>",
        "rate.output_image.per_image.resolution.1.5k",
        "rate.output_image.per_image.resolution.4K",
        "rate.output_image.per_image.resolutions.1k",
        "rate.output_image.per_image.aspect_ratio.1k",
        "rate.output_image.per_image.audio.on",
    ] {
        assert!(!served_fact_key_matches(family, key), "{key}");
    }
    assert!(!served_fact_key_matches(
        "rate.output_image.per_image.aspect_ratio.<value>",
        "rate.output_image.per_image.aspect_ratio.1k",
    ));
    assert!(!served_fact_key_matches(
        "rate.output_image.per_pixel.resolution.<value>",
        "rate.output_image.per_pixel.resolution.1k",
    ));
}

#[test]
fn compound_unit_rate_requires_every_dimension_in_canonical_order() {
    let family = "rate.output_image.per_image.resolution.<value>.quality.<value>";
    let fact = SERVED_FACTS.iter().find(|fact| fact.key == family).unwrap();
    assert_eq!(fact.class, FactClass::Money);
    assert!(served_fact_key_matches(
        family,
        "rate.output_image.per_image.resolution.1k.quality.very_low",
    ));
    for key in [
        "rate.output_image.per_image.resolution.1k",
        "rate.output_image.per_image.quality.low.resolution.1k",
        "rate.output_image.per_image.resolution.1k.quality.",
        "rate.output_image.per_image.resolution.1k.quality.VERY_LOW",
        "rate.output_image.per_image.resolution.1k.quality.low.audio.on",
    ] {
        assert!(!served_fact_key_matches(family, key), "{key}");
    }
    for (family, key) in [
        (
            "rate.output_image.per_image.quality.<value>.resolution.<value>",
            "rate.output_image.per_image.quality.low.resolution.1k",
        ),
        (
            "rate.output_image.per_image.resolution.<value>.resolution.<value>",
            "rate.output_image.per_image.resolution.1k.resolution.2k",
        ),
    ] {
        assert!(!served_fact_key_matches(family, key), "{family}");
    }
}
