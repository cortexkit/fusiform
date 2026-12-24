//! Resolve sourced price-window definitions from the signed curation.

use fusiform_protocol::TimeWindowWire;
use fusiform_store::{CatalogError, CatalogStore};

/// The repository's file, for the curation set that tests and the
/// publisher's seed comparison use. Served reads use the signed store copy.
#[cfg(feature = "test-support")]
pub(crate) fn rows() -> &'static [TimeWindowWire] {
    static ROWS: std::sync::OnceLock<Vec<TimeWindowWire>> = std::sync::OnceLock::new();
    ROWS.get_or_init(|| {
        let (rows, rejects) = fusiform_curate::time_windows::load_stored_reporting_rejects(
            include_str!("../data/time-windows.json"),
        );
        assert!(rejects.is_empty(), "time-windows.json: {rejects:?}");
        rows
    })
}

/// Every valid definition in the newest signed document. Publication can lag
/// a vendor's start date, so the entries' own dates, not the publication
/// date, decide what a dated read sees; see `fusiform_curate::time_windows::eras_at`.
pub(crate) fn load(store: &CatalogStore) -> Result<Vec<TimeWindowWire>, CatalogError> {
    let Some(doc) = store.store_document_at("time-windows", i64::MAX)? else {
        return Ok(Vec::new());
    };
    let (rows, rejects) = fusiform_curate::time_windows::load_stored_reporting_rejects(&doc);
    for reject in rejects {
        tracing::warn!(reject = %reject, "time-windows:");
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use fusiform_curate::time_windows::{eras_at, load_where};
    use serde_json::Value;

    const DOC: &str = include_str!("../data/time-windows.json");

    fn seed() -> Value {
        serde_json::from_str(include_str!("../data/models-dev-seed.json")).unwrap()
    }

    #[test]
    fn hand_kept_time_windows_name_seed_rows_and_are_within_their_review_dates() {
        let seed = seed();
        let (rows, rejects) = load_where(DOC, |provider, model| {
            seed[provider]["models"].get(model).is_some()
        });
        assert!(rejects.is_empty(), "{}", rejects.join("\n"));
        assert_eq!(rows.len(), 3, "an entry was dropped");
        let now = crate::route::now_ms();
        for era in eras_at(&rows, now)
            .into_iter()
            .filter(|era| era.until_ms.is_none())
        {
            assert!(
                era.review_by_ms >= now,
                "{}/{}: re-verify {} and update the review date, or withdraw the definition",
                era.provider,
                era.window,
                era.source_ref
            );
        }
    }

    /// The weekday spans and ratio of a models.dev time-of-day multiplier, in
    /// the same shape as a hand-kept definition.
    #[derive(Debug, PartialEq)]
    struct SeedWindow {
        weekdays: Vec<u8>,
        spans: BTreeSet<(u16, u16)>,
        factor: u64,
        holidays: bool,
    }

    fn minute(raw: &Value) -> u16 {
        let (hours, minutes) = raw.as_str().unwrap().split_once(':').unwrap();
        hours.parse::<u16>().unwrap() * 60 + minutes.parse::<u16>().unwrap()
    }

    fn span(all: &Value) -> (u16, u16) {
        let mut start = None;
        let mut end = None;
        for bound in all.as_array().unwrap() {
            let hours = &bound["utc_hours"];
            if let Some(gte) = hours.get("gte") {
                start = Some(minute(gte));
            }
            if let Some(lt) = hours.get("lt") {
                end = Some(minute(lt));
            }
        }
        (start.unwrap(), end.unwrap())
    }

    fn seed_window(cost: &Value) -> Option<SeedWindow> {
        let rule = cost["multipliers"]
            .as_array()?
            .iter()
            .find(|rule| rule["when"].get("utc_days").is_some())?;
        let when = &rule["when"];
        let weekdays = when["utc_days"]["in"]
            .as_array()
            .unwrap()
            .iter()
            .map(|day| {
                let day = day.as_str().unwrap();
                ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
                    .iter()
                    .position(|name| *name == day)
                    .unwrap() as u8
                    + 1
            })
            .collect();
        let spans = match when.get("any") {
            Some(any) => any
                .as_array()
                .unwrap()
                .iter()
                .map(|branch| span(&branch["all"]))
                .collect(),
            None => BTreeSet::from([span(&when["all"])]),
        };
        Some(SeedWindow {
            weekdays,
            spans,
            factor: rule["factor"].as_u64().unwrap(),
            holidays: when["not"]["holiday"]["equals"] == "CN",
        })
    }

    /// models.dev publishes the same peak hours as a time-of-day multiplier.
    /// When a seed refresh changes them, this names the row and the difference
    /// so the hand-kept definition is re-verified rather than left to drift.
    #[test]
    fn hand_kept_time_windows_agree_with_the_seed_time_conditions() {
        let seed = seed();
        let (rows, _) = load_where(DOC, |_, _| true);
        let current = eras_at(&rows, i64::MAX);
        let mut differences = Vec::new();
        let mut checked = 0;
        for era in current.iter().filter(|era| era.until_ms.is_none()) {
            let ours = SeedWindow {
                weekdays: era.spans[0].weekdays.clone(),
                spans: era
                    .spans
                    .iter()
                    .map(|span| (span.start_minute, span.end_minute))
                    .collect(),
                factor: era.multiplier.numerator / era.multiplier.denominator,
                holidays: !era.exceptions.is_empty(),
            };
            assert!(era.spans.iter().all(|span| span.weekdays == ours.weekdays));
            assert_eq!(era.multiplier.numerator % era.multiplier.denominator, 0);
            let models = seed[&era.provider]["models"].as_object().unwrap();
            for (model, row) in models {
                let covered = fusiform_curate::time_windows::covers(era, &era.provider, model);
                match (covered, seed_window(&row["cost"])) {
                    (true, Some(theirs)) if theirs == ours => checked += 1,
                    (true, Some(theirs)) => differences.push(format!(
                        "{}/{model}: hand-kept {ours:?}, seed {theirs:?}",
                        era.provider
                    )),
                    (true, None) => differences.push(format!(
                        "{}/{model}: covered here, but the seed states no time-of-day multiplier",
                        era.provider
                    )),
                    (false, Some(theirs)) => differences.push(format!(
                        "{}/{model}: the seed states {theirs:?}, but no hand-kept window covers it",
                        era.provider
                    )),
                    (false, None) => {}
                }
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
        assert!(checked >= 9, "only {checked} rows compared");
    }

    /// Ollama announced no start date. Its definition starts at the first
    /// archived capture that shows the window; the capture before it shows
    /// none. If no span minute falls between the two, the choice of start
    /// cannot change any price.
    #[test]
    fn ollama_start_uncertainty_contains_no_peak_minute() {
        const LAST_WITHOUT: i64 = 1_790_100_127_000; // 2026-09-22T18:02:07Z
        let (rows, _) = load_where(DOC, |_, _| true);
        let era = rows
            .iter()
            .find(|row| row.provider == "ollama-cloud")
            .unwrap();
        assert!(era.established_at_ms > LAST_WITHOUT);
        // 1970-01-01 was a Thursday, ISO weekday 4.
        let mut minute = LAST_WITHOUT / 60_000;
        while minute * 60_000 < era.established_at_ms {
            let day = minute.div_euclid(1440);
            let weekday = ((day + 3).rem_euclid(7) + 1) as u8;
            let of_day = minute.rem_euclid(1440) as u16;
            assert!(
                !era.spans.iter().any(|span| span.weekdays.contains(&weekday)
                    && (span.start_minute..span.end_minute).contains(&of_day)),
                "minute {minute} between the captures is a peak minute"
            );
            minute += 1;
        }
    }
}
