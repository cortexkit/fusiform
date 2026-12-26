//! Load sourced price-window definitions (weekday peak hours) and derive the
//! `rate.<role>.window.<name>` prices they imply.
//!
//! Each entry is one dated definition of a provider's named window. Entries for
//! the same provider and window form one timeline: a later entry replaces the
//! earlier one from its own `established_at_ms`, and the earlier one is served
//! with `until_ms` set to that instant. The document never states `until_ms`.

use std::collections::BTreeSet;

use fusiform_protocol::{
    is_time_window_base, RatioWire, TimeWindowExceptionWire, TimeWindowSpanWire, TimeWindowWire,
    TIME_WINDOW_NAMES,
};
use serde_json::Value;

use crate::{Facts, ServedState};

pub const SCHEMA: &str = "time-windows/v1";
const MINUTES_PER_DAY: u16 = 24 * 60;

/// One authored entry. Unknown fields, including an authored `until_ms`, are
/// refused so that a definition this reader does not fully understand is never
/// served in part.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    provider: String,
    window: String,
    #[serde(default)]
    models: Option<Vec<String>>,
    multiplier: RatioWire,
    timezone: String,
    spans: Vec<TimeWindowSpanWire>,
    #[serde(default)]
    exceptions: Vec<TimeWindowExceptionWire>,
    established_at_ms: i64,
    review_by_ms: i64,
    source_ref: String,
    quote: String,
}

/// Validate signed entries without asking today's catalog to confirm an older
/// model identity. The publisher checked model scopes against its own catalog.
pub fn load_stored_reporting_rejects(doc: &str) -> (Vec<TimeWindowWire>, Vec<String>) {
    load_where(doc, |_, _| true)
}

/// Validate entries, asking `known_model(provider, model)` about each scoped
/// model id. Rejected entries are reported and left out.
pub fn load_where(
    doc: &str,
    known_model: impl Fn(&str, &str) -> bool,
) -> (Vec<TimeWindowWire>, Vec<String>) {
    #[derive(serde::Deserialize)]
    struct Document {
        schema: String,
        entries: Vec<Value>,
    }
    let doc = match serde_json::from_str::<Document>(doc) {
        Ok(doc) if doc.schema == SCHEMA => doc,
        Ok(_) => return (Vec::new(), vec![format!("expected schema {SCHEMA}")]),
        Err(error) => return (Vec::new(), vec![format!("unreadable document: {error}")]),
    };
    let mut rows = Vec::new();
    let mut rejects = Vec::new();
    let mut seen = BTreeSet::new();
    for (i, raw) in doc.entries.into_iter().enumerate() {
        let entry: Entry = match serde_json::from_value(raw) {
            Ok(entry) => entry,
            Err(error) => {
                rejects.push(format!("entry {i} did not parse: {error}"));
                continue;
            }
        };
        let row = TimeWindowWire {
            provider: entry.provider,
            window: entry.window,
            models: entry.models,
            multiplier: entry.multiplier,
            timezone: entry.timezone,
            spans: entry.spans,
            exceptions: entry.exceptions,
            established_at_ms: entry.established_at_ms,
            until_ms: None,
            review_by_ms: entry.review_by_ms,
            source_ref: entry.source_ref,
            quote: entry.quote,
        };
        let invalid = validate(&row, &known_model).err().or_else(|| {
            (!seen.insert((
                row.provider.clone(),
                row.window.clone(),
                row.established_at_ms,
            )))
            .then(|| "duplicate provider, window and established_at_ms".into())
        });
        match invalid {
            Some(reason) => rejects.push(format!(
                "entry {i} {}/{}: {reason}",
                row.provider, row.window
            )),
            None => rows.push(row),
        }
    }
    (rows, rejects)
}

fn validate(row: &TimeWindowWire, known_model: impl Fn(&str, &str) -> bool) -> Result<(), String> {
    if [&row.provider, &row.source_ref, &row.quote]
        .iter()
        .any(|field| field.trim().is_empty())
    {
        return Err("empty provider, source or quote".into());
    }
    if !TIME_WINDOW_NAMES.contains(&row.window.as_str()) {
        return Err(format!("unknown window name {:?}", row.window));
    }
    if row.timezone != "UTC" {
        return Err(format!("unsupported timezone {:?}", row.timezone));
    }
    if row.multiplier.numerator == 0 || row.multiplier.denominator == 0 {
        return Err("multiplier numerator and denominator must be positive".into());
    }
    if row.established_at_ms <= 0 || row.review_by_ms <= row.established_at_ms {
        return Err("review_by_ms must be after a positive established_at_ms".into());
    }
    if let Some(models) = &row.models {
        if models.is_empty() {
            return Err("models must be absent or nonempty".into());
        }
        let mut ids = BTreeSet::new();
        let mut unknown = Vec::new();
        for model in models {
            if model.trim().is_empty() || !ids.insert(model) {
                return Err(format!("empty or duplicate model id {model:?}"));
            }
            if !known_model(&row.provider, model) {
                unknown.push(format!("{}/{model} is not a catalog model", row.provider));
            }
        }
        if !unknown.is_empty() {
            return Err(unknown.join("; "));
        }
    }
    validate_spans(&row.spans)?;
    validate_exceptions(&row.exceptions)
}

fn validate_spans(spans: &[TimeWindowSpanWire]) -> Result<(), String> {
    if spans.is_empty() {
        return Err("a window needs at least one span".into());
    }
    for (i, span) in spans.iter().enumerate() {
        if span.weekdays.is_empty() {
            return Err(format!("span {i} names no weekday"));
        }
        if let Some(day) = span.weekdays.iter().find(|day| !(1..=7).contains(*day)) {
            return Err(format!("span {i}: unknown ISO weekday {day}"));
        }
        if !span.weekdays.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(format!("span {i}: weekdays must be ascending and distinct"));
        }
        // A span is one interval within a single day; one that crossed midnight
        // could not be written with start before end.
        if span.start_minute >= span.end_minute || span.end_minute > MINUTES_PER_DAY {
            return Err(format!(
                "span {i}: needs start_minute < end_minute <= {MINUTES_PER_DAY}"
            ));
        }
    }
    for (i, a) in spans.iter().enumerate() {
        for (j, b) in spans.iter().enumerate().skip(i + 1) {
            let same_day = a.weekdays.iter().any(|day| b.weekdays.contains(day));
            if same_day && a.start_minute < b.end_minute && b.start_minute < a.end_minute {
                return Err(format!("spans {i} and {j} overlap"));
            }
        }
    }
    Ok(())
}

fn validate_exceptions(exceptions: &[TimeWindowExceptionWire]) -> Result<(), String> {
    for (i, exception) in exceptions.iter().enumerate() {
        if exception.from_ms >= exception.until_ms || exception.note.trim().is_empty() {
            return Err(format!(
                "exception {i}: needs from_ms < until_ms and a note"
            ));
        }
        if i > 0 && exceptions[i - 1].until_ms > exception.from_ms {
            return Err(format!(
                "exception {i}: exceptions must be sorted and must not overlap"
            ));
        }
    }
    Ok(())
}

/// Every definition established at or before `at`, ordered by provider,
/// window and start, each closed by the next one of the same provider and
/// window. A later definition is not visible before it starts.
pub fn eras_at(rows: &[TimeWindowWire], at: i64) -> Vec<TimeWindowWire> {
    let mut eras: Vec<TimeWindowWire> = rows
        .iter()
        .filter(|row| row.established_at_ms <= at)
        .cloned()
        .collect();
    eras.sort_by(|a, b| {
        (&a.provider, &a.window, a.established_at_ms).cmp(&(
            &b.provider,
            &b.window,
            b.established_at_ms,
        ))
    });
    for i in 1..eras.len() {
        if (&eras[i].provider, &eras[i].window) == (&eras[i - 1].provider, &eras[i - 1].window) {
            eras[i - 1].until_ms = Some(eras[i].established_at_ms);
        }
    }
    eras
}

/// Whether a definition prices this row.
pub fn covers(era: &TimeWindowWire, provider: &str, model: &str) -> bool {
    era.provider == provider
        && era
            .models
            .as_ref()
            .is_none_or(|models| models.iter().any(|id| id == model))
}

/// The window rate for one base rate value: the same value with its units
/// multiplied exactly. `None` unless the base is a priced own rate whose
/// product is a whole number of its units; a `stated_zero`, a `billed_as`
/// pointer, a borrowed (`inherited_from`) price and an inexact product all
/// serve no window rate.
pub fn window_value(base: &Value, multiplier: &RatioWire) -> Option<Value> {
    if base.get("state")? != "priced" || base.get("inherited_from").is_some() {
        return None;
    }
    let units = i128::from(base.get("units")?.as_i64()?);
    let product = units.checked_mul(i128::from(multiplier.numerator))?;
    let divisor = i128::from(multiplier.denominator);
    if product % divisor != 0 {
        return None;
    }
    let mut value = base.clone();
    value["units"] = i64::try_from(product / divisor).ok()?.into();
    Some(value)
}

/// Add `<base>.window.<name>` beside every priced base token rate of one row.
pub fn apply_to_row(eras: &[TimeWindowWire], provider: &str, model: &str, facts: &mut Facts) {
    // Only the definition without an end is in force at the read instant.
    for era in eras
        .iter()
        .filter(|era| era.until_ms.is_none() && covers(era, provider, model))
    {
        let derived: Vec<(String, Value)> = facts
            .iter()
            .filter(|(key, _)| is_time_window_base(key))
            .filter_map(|(key, value)| {
                window_value(value, &era.multiplier)
                    .map(|value| (format!("{key}.window.{}", era.window), value))
            })
            .collect();
        facts.extend(derived);
    }
}

/// Derive window rates on every row and attach the definitions that cover a
/// served row. A `quota_proxy` plane serves API list prices as reference data
/// and keeps no request-mode or window prices, so it gets neither.
pub fn apply(eras: &[TimeWindowWire], response: &mut ServedState) {
    if response
        .plane
        .as_ref()
        .is_some_and(|plane| plane.kind == "quota_proxy")
    {
        return;
    }
    for (identity, facts) in &mut response.models {
        if let Some((provider, model)) = identity.split_once('/') {
            apply_to_row(eras, provider, model, facts);
        }
    }
    response.time_windows = eras.to_vec();
    retain_time_windows(response);
}

/// Keep only definitions behind a window rate a row of this response still
/// serves, so each page and each filtered read describes its own prices. A
/// row the window does not price, such as a per-request search engine of the
/// same provider, does not bring the definition along.
pub fn retain_time_windows(response: &mut ServedState) {
    let models = &response.models;
    response.time_windows.retain(|era| {
        models.iter().any(|(identity, facts)| {
            identity
                .split_once('/')
                .is_some_and(|(provider, model)| covers(era, provider, model))
                && facts.keys().any(|key| {
                    fusiform_protocol::time_window_key(key)
                        .is_some_and(|(_, name)| name == era.window)
                })
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry() -> Value {
        json!({
            "provider":"p", "window":"peak",
            "multiplier":{"numerator":2, "denominator":1}, "timezone":"UTC",
            "spans":[{"weekdays":[1,2,3,4,5], "start_minute":60, "end_minute":240},
                     {"weekdays":[1,2,3,4,5], "start_minute":360, "end_minute":600}],
            "exceptions":[{"from_ms":100, "until_ms":200, "note":"a holiday"},
                          {"from_ms":200, "until_ms":300, "note":"the next day"}],
            "established_at_ms":1000, "review_by_ms":2000,
            "source_ref":"https://example.test/pricing", "quote":"Peak hours are 01:00 - 04:00.",
        })
    }

    fn rejects(entry: Value) -> Vec<String> {
        let doc = json!({"schema":SCHEMA, "entries":[entry]}).to_string();
        load_where(&doc, |_, model| model != "unknown").1
    }

    #[test]
    fn a_well_formed_entry_loads() {
        assert_eq!(rejects(entry()), Vec::<String>::new());
    }

    #[test]
    fn malformed_definitions_are_refused() {
        let cases: Vec<(&str, Value, &str)> = vec![
            ("/spans/1/start_minute", json!(200), "overlap"),
            (
                "/spans/0/end_minute",
                json!(60),
                "start_minute < end_minute",
            ),
            (
                "/spans/0/end_minute",
                json!(1441),
                "start_minute < end_minute",
            ),
            ("/spans/0/weekdays", json!([0, 1]), "unknown ISO weekday 0"),
            ("/spans/0/weekdays", json!([8]), "unknown ISO weekday 8"),
            ("/spans/0/weekdays", json!([2, 1]), "ascending"),
            ("/spans/0/weekdays", json!([]), "names no weekday"),
            ("/spans", json!([]), "at least one span"),
            ("/multiplier/numerator", json!(0), "must be positive"),
            ("/multiplier/denominator", json!(0), "must be positive"),
            ("/multiplier/numerator", json!(-2), "did not parse"),
            ("/exceptions/1/from_ms", json!(150), "sorted"),
            ("/exceptions/0/until_ms", json!(100), "from_ms < until_ms"),
            ("/exceptions/0/note", json!(" "), "a note"),
            ("/source_ref", json!(""), "empty provider, source or quote"),
            ("/quote", json!(""), "empty provider, source or quote"),
            ("/review_by_ms", json!(1000), "review_by_ms"),
            ("/window", json!("night"), "unknown window name"),
            ("/timezone", json!("Asia/Shanghai"), "unsupported timezone"),
        ];
        for (pointer, value, reason) in cases {
            let mut row = entry();
            *row.pointer_mut(pointer).unwrap() = value;
            let found = rejects(row);
            assert!(
                found.len() == 1 && found[0].contains(reason),
                "{pointer}: expected {reason:?}, got {found:?}"
            );
        }
        // Reversed exception order is unsorted even when the intervals are disjoint.
        let mut row = entry();
        row["exceptions"] = json!([
            {"from_ms":200, "until_ms":300, "note":"later"},
            {"from_ms":100, "until_ms":200, "note":"earlier"}
        ]);
        assert!(rejects(row)[0].contains("sorted"));
        for (field, value, reason) in [
            ("review_by_ms", None, "did not parse"),
            ("source_ref", None, "did not parse"),
            ("until_ms", Some(json!(5000)), "did not parse"),
            ("models", Some(json!([])), "nonempty"),
            ("models", Some(json!(["a", "a"])), "duplicate"),
            ("models", Some(json!(["unknown"])), "not a catalog model"),
        ] {
            let mut row = entry();
            match value {
                Some(value) => row[field] = value,
                None => {
                    row.as_object_mut().unwrap().remove(field);
                }
            }
            let found = rejects(row);
            assert!(
                found.len() == 1 && found[0].contains(reason),
                "{field}: expected {reason:?}, got {found:?}"
            );
        }
        let doc = json!({"schema":SCHEMA, "entries":[entry(), entry()]}).to_string();
        assert!(load_stored_reporting_rejects(&doc).1[0].contains("duplicate provider"));
    }

    #[test]
    fn eras_close_at_the_next_start_and_are_invisible_before_their_own() {
        let mut later = entry();
        later["established_at_ms"] = json!(1500);
        let doc = json!({"schema":SCHEMA, "entries":[entry(), later]}).to_string();
        let (rows, rejects) = load_stored_reporting_rejects(&doc);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert!(eras_at(&rows, 999).is_empty());
        let first = eras_at(&rows, 1499);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].until_ms, None);
        let both = eras_at(&rows, 1500);
        assert_eq!(
            both.iter().map(|era| era.until_ms).collect::<Vec<_>>(),
            [Some(1500), None]
        );
    }

    #[test]
    fn window_rates_double_priced_bases_exactly_and_skip_the_rest() {
        let doc = json!({"schema":SCHEMA, "entries":[entry()]}).to_string();
        let eras = eras_at(&load_stored_reporting_rejects(&doc).0, 1000);
        let priced =
            |units: i64| json!({"currency":"USD", "exponent":9, "state":"priced", "units":units});
        let mut facts = Facts::from([
            ("rate.input".into(), priced(150_000_000)),
            ("rate.output".into(), priced(600_000_000)),
            ("rate.cache_read".into(), priced(3_000_000)),
            (
                "rate.cache_write".into(),
                json!({"state":"billed_as", "key":"rate.input"}),
            ),
            ("rate.reasoning".into(), json!({"state":"stated_zero"})),
            (
                "rate.input.above_context.128000.mode.fast".into(),
                priced(7),
            ),
            (
                "rate.output.mode.fast.above_context.128000".into(),
                priced(9),
            ),
            ("rate.input_audio".into(), priced(5)),
            ("rate.input.mode.flex".into(), {
                let mut value = priced(11);
                value["inherited_from"] = json!({"basis":"alias"});
                value
            }),
            ("limit.context".into(), json!(1000)),
        ]);
        apply_to_row(&eras, "p", "m", &mut facts);
        let windows: Vec<_> = facts
            .iter()
            .filter(|(key, _)| key.contains(".window."))
            .map(|(key, value)| (key.as_str(), value["units"].as_i64().unwrap()))
            .collect();
        assert_eq!(
            windows,
            [
                ("rate.cache_read.window.peak", 6_000_000),
                ("rate.input.above_context.128000.mode.fast.window.peak", 14),
                ("rate.input.window.peak", 300_000_000),
                ("rate.output.window.peak", 1_200_000_000),
            ]
        );
        // The rest of the value is the base's, so provenance and currency follow it.
        let mut expected = facts["rate.input"].clone();
        expected["units"] = json!(300_000_000);
        assert_eq!(facts["rate.input.window.peak"], expected);

        let mut other = Facts::from([("rate.input".into(), priced(1))]);
        apply_to_row(&eras, "q", "m", &mut other);
        assert_eq!(other.len(), 1, "another provider's row is untouched");
    }

    #[test]
    fn an_inexact_product_serves_no_window_rate() {
        let third = RatioWire {
            numerator: 4,
            denominator: 3,
        };
        let priced = json!({"state":"priced", "units":10});
        assert_eq!(window_value(&priced, &third), None);
        assert_eq!(
            window_value(&json!({"state":"priced", "units":9}), &third).unwrap()["units"],
            12
        );
        assert_eq!(
            window_value(
                &json!({"state":"priced", "units":i64::MAX}),
                &RatioWire {
                    numerator: 2,
                    denominator: 1
                }
            ),
            None
        );
    }

    #[test]
    fn a_model_scope_limits_rows_and_disclosures() {
        let mut scoped = entry();
        scoped["models"] = json!(["m"]);
        let doc = json!({"schema":SCHEMA, "entries":[scoped]}).to_string();
        let eras = eras_at(&load_stored_reporting_rejects(&doc).0, 1000);
        let mut response: ServedState = serde_json::from_value(json!({
            "source":"models.dev", "resolved_at_ms":1000, "catalog_version":1,
            "models":{
                "p/m":{"rate.input":{"state":"priced", "units":2}},
                "p/other":{"rate.input":{"state":"priced", "units":2}}
            }
        }))
        .unwrap();
        apply(&eras, &mut response);
        assert_eq!(response.models["p/m"]["rate.input.window.peak"]["units"], 4);
        assert!(!response.models["p/other"].contains_key("rate.input.window.peak"));
        assert_eq!(response.time_windows.len(), 1);
        response.models.remove("p/m");
        retain_time_windows(&mut response);
        assert!(response.time_windows.is_empty());

        let mut proxy: ServedState = serde_json::from_value(json!({
            "source":"models.dev", "resolved_at_ms":1000, "catalog_version":1,
            "models":{"p/m":{"rate.input":{"state":"priced", "units":2}}},
            "plane":{"provider_id":"p", "auth_method":"oauth", "kind":"quota_proxy"}
        }))
        .unwrap();
        apply(&eras, &mut proxy);
        assert_eq!(proxy.models["p/m"].len(), 1);
        assert!(proxy.time_windows.is_empty());
    }
}
