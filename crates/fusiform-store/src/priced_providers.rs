//! When each provider published a price above zero for a model of its own.

use std::collections::BTreeMap;
use std::sync::Arc;

use fusiform_core::SourceId;
use rusqlite::params;

use crate::{CatalogError, CatalogStore};

/// One uninterrupted time in which at least one present model had a price
/// above zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PricedSpan {
    pub from_ms: i64,
    /// Exclusive. `None` while such a price is still published.
    pub until_ms: Option<i64>,
}

pub type PricedProviders = BTreeMap<String, Vec<PricedSpan>>;

#[derive(PartialEq, Eq)]
struct Key {
    source: SourceId,
    since_ms: i64,
    catalog_version: i64,
    era_id: i64,
}

pub(crate) struct CachedPricedProviders {
    key: Key,
    providers: Arc<PricedProviders>,
}

/// Jumps from one provider to the next in the `era_point_in_time` index. A
/// `DISTINCT` would visit every era.
const PROVIDERS_SQL: &str = "WITH RECURSIVE provider(id) AS ( \
         SELECT MIN(provider_id) FROM era WHERE source = ?1 \
         UNION ALL \
         SELECT (SELECT MIN(provider_id) FROM era WHERE source = ?1 AND provider_id > provider.id) \
         FROM provider WHERE provider.id IS NOT NULL) \
     SELECT id FROM provider WHERE id IS NOT NULL";

/// The order of the `era_point_in_time` index: a model's existence comes before
/// its rates, and the newest value of a fact comes first.
pub const PROVIDER_PRICES_SQL: &str = "SELECT model_id, fact_key, boundary_at_ms, value_json \
     FROM era WHERE source = ?1 AND provider_id = ?2 \
       AND (fact_key = 'existence' OR (fact_key >= 'rate.' AND fact_key < 'rate/')) \
     ORDER BY model_id, fact_key, boundary_at_ms DESC";

const OPEN: i64 = i64::MAX;

impl CatalogStore {
    /// The times from `since_ms` on in which each provider published a price
    /// above zero, from the recorded upstream facts alone: a price that a reply
    /// borrows from another provider, a curated row and an override don't count.
    /// A provider without such a time is left out.
    ///
    /// A correction written on this computer marks a past reading as wrong but
    /// keeps the value in force, so it does not change the answer. Computers
    /// with the same signed history therefore agree.
    ///
    /// Computed once per catalog version.
    pub fn priced_providers(
        &self,
        source: SourceId,
        since_ms: i64,
    ) -> Result<Arc<PricedProviders>, CatalogError> {
        self.with_read_snapshot(|| {
            let key = Key {
                source,
                since_ms,
                catalog_version: self.catalog_version()?,
                // Not every era write advances the version.
                era_id: self.latest_era_id()?,
            };
            let mut slot = self
                .priced_providers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = slot.as_ref().filter(|cached| cached.key == key) {
                return Ok(cached.providers.clone());
            }
            let providers = Arc::new(self.read_priced_providers(source, since_ms)?);
            *slot = Some(CachedPricedProviders {
                key,
                providers: providers.clone(),
            });
            Ok(providers)
        })?
    }

    fn read_priced_providers(
        &self,
        source: SourceId,
        since_ms: i64,
    ) -> Result<PricedProviders, CatalogError> {
        self.raw_conn(|conn| {
            let ids = conn
                .prepare(PROVIDERS_SQL)?
                .query_map([source.as_str()], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut query = conn.prepare(PROVIDER_PRICES_SQL)?;
            let mut providers = PricedProviders::new();
            for id in ids {
                let mut rows = query.query(params![source.as_str(), id])?;
                let spans = priced_spans(&mut rows, since_ms)?;
                if !spans.is_empty() {
                    providers.insert(id, spans);
                }
            }
            Ok(providers)
        })
    }
}

/// Reads one provider's rows in the order of [`PROVIDER_PRICES_SQL`], and stops
/// at the first price that was published the whole time. Most providers have one
/// among their first models.
fn priced_spans(rows: &mut rusqlite::Rows<'_>, since_ms: i64) -> rusqlite::Result<Vec<PricedSpan>> {
    let mut model = String::new();
    let mut fact = String::new();
    let mut ends = OPEN;
    let mut present: Vec<(i64, i64)> = Vec::new();
    let mut priced: Vec<(i64, i64)> = Vec::new();
    while let Some(row) = rows.next()? {
        let model_id = row.get_ref(0)?.as_str()?;
        let fact_key = row.get_ref(1)?.as_str()?;
        if model != model_id {
            model_id.clone_into(&mut model);
            fact.clear();
            present.clear();
        }
        if fact != fact_key {
            fact_key.clone_into(&mut fact);
            ends = OPEN;
        }
        let begins: i64 = row.get(2)?;
        // The next older value of this fact ends where this one begins.
        let (from, until) = (begins.max(since_ms), std::mem::replace(&mut ends, begins));
        if from >= until {
            continue;
        }
        let value = row.get_ref(3)?.as_str()?;
        if fact == "existence" {
            if value == "\"present\"" {
                present.push((from, until));
            }
            continue;
        }
        if present.is_empty() || !is_above_zero(value) {
            continue;
        }
        for &(arrived, left) in &present {
            let span = (from.max(arrived), until.min(left));
            if span == (since_ms, OPEN) {
                return Ok(vec![PricedSpan {
                    from_ms: since_ms,
                    until_ms: None,
                }]);
            }
            if span.0 < span.1 {
                priced.push(span);
            }
        }
    }
    priced.sort_unstable();
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for (from, until) in priced {
        match spans.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(until),
            _ => spans.push((from, until)),
        }
    }
    Ok(spans
        .into_iter()
        .map(|(from_ms, until)| PricedSpan {
            from_ms,
            until_ms: (until != OPEN).then_some(until),
        })
        .collect())
}

fn is_above_zero(rate: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Rate<'a> {
        #[serde(borrow)]
        state: std::borrow::Cow<'a, str>,
        #[serde(default)]
        units: i64,
    }
    serde_json::from_str::<Rate>(rate).is_ok_and(|rate| rate.state == "priced" && rate.units > 0)
}
