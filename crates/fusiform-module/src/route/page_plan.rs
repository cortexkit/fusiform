//! Cache provider ranges and byte counts, never rendered facts or replies.

use super::*;

#[derive(Clone)]
pub(super) struct ProviderRange {
    pub after: Option<String>,
    pub through: Option<String>,
}

impl ProviderRange {
    pub fn contains(&self, provider: &str) -> bool {
        self.after.as_deref().is_none_or(|p| provider > p)
            && self.through.as_deref().is_none_or(|p| provider <= p)
    }
}

/// What every range render in one paging attempt shares.
pub(super) struct PageInputs<'a> {
    pub when: ReadTime,
    pub tables: &'a curate::CurationSet<'a>,
    pub judgments: &'a CatalogJudgments,
    pub own: &'a [fusiform_store::OwnModelEra],
    /// Today's speed twins, which a dated read pairs rates by. Empty for a current
    /// read, which has them in `tables`, and for one without rates.
    pub current_twins: curate::speed_twins::SpeedTwins,
}

impl PageInputs<'_> {
    /// How many price-window definitions have started. They can be published ahead
    /// of their start, so the clock alone changes which of them a current read serves.
    fn windows_started(&self) -> usize {
        self.tables
            .time_windows
            .iter()
            .filter(|window| window.established_at_ms <= self.when.instant.0)
            .count()
    }
}

#[derive(Clone, Copy)]
pub(super) struct PageRender<'a> {
    pub range: &'a ProviderRange,
    pub inputs: &'a PageInputs<'a>,
}

struct PagePlan {
    key: WholeCatalogKey,
    budget: usize,
    /// Every provider that can have rows, in page order.
    identities: Vec<String>,
    /// The providers measured so far. A page measures only what it needs.
    measured: BTreeMap<String, MeasuredProvider>,
    upstream_providers: BTreeSet<String>,
    shared_watermarks: (i64, Vec<i64>),
    stable_after: Option<i64>,
    windows_started: usize,
    measured_at: i64,
    envelope_bytes: usize,
}

#[derive(Clone)]
struct MeasuredProvider {
    after: Option<String>,
    rows: Vec<(String, ProviderContribution)>,
}

struct PlannedPage {
    range: ProviderRange,
    /// The measured providers of the page, in page order.
    providers: Vec<String>,
    has_more: bool,
}

// Each reader has its own fact filter, and a reader whose plan was evicted pays
// for measuring again on every read. A plan holds only names and byte counts,
// so keep more of them than the readers of one computer use.
const PLAN_CAPACITY: usize = 16;
pub(super) struct PagePlanCache(Mutex<Vec<PagePlan>>);
pub(super) static PAGE_PLANS: PagePlanCache = PagePlanCache::new();

impl PagePlanCache {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    #[allow(clippy::too_many_arguments)]
    fn page(
        &self,
        store: &CatalogStore,
        request: &CatalogGetRequest,
        key: WholeCatalogKey,
        budget: usize,
        oversized: &Mutex<Option<OversizedCatalog>>,
        inputs: &PageInputs<'_>,
        after: Option<&str>,
    ) -> Result<PlannedPage, RouteError> {
        let shared = store
            .page_curation_watermarks()
            .map_err(|e| store_error(&e))?;
        let frame_limit = key.frame_limit;
        // Measure under the lock so concurrent misses do not duplicate work.
        // Every key and provider measurement comes from the same read snapshot.
        let mut cached = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let index = cached
            .iter()
            .position(|p| p.budget == budget && p.key.same_page_shape(&key));
        let mut plan = if let Some(i) = index.filter(|&i| {
            let p = &cached[i];
            p.key == key && p.shared_watermarks == shared && p.holds_for(inputs)
        }) {
            cached.remove(i)
        } else {
            let previous = index.map(|i| &cached[i]);
            let plan = start_plan(store, key, budget, inputs, (previous, shared))?;
            if let Some(i) = index {
                cached.remove(i);
            }
            plan
        };
        let page = plan.pack_after(after, |range| {
            measure(
                store,
                request,
                (budget, frame_limit),
                oversized,
                inputs,
                range,
            )
        });
        if cached.len() == PLAN_CAPACITY {
            cached.remove(0);
        }
        // Keep the plan even if this page failed: what it measured still holds.
        cached.push(plan);
        page
    }
}

impl PagePlan {
    /// Whether nothing starts or ends between these measurements and the read's instant.
    fn holds_for(&self, inputs: &PageInputs<'_>) -> bool {
        inputs.when.dated
            || self.windows_started == inputs.windows_started()
                && self
                    .stable_after
                    .is_none_or(|bound| self.measured_at > bound && inputs.when.instant.0 > bound)
    }

    /// The page that starts behind a provider. Tokens are versioned provider
    /// cursors, not offsets into the plan, so any provider name is valid here.
    fn pack_after(
        &mut self,
        after: Option<&str>,
        mut measure: impl FnMut(ProviderRange) -> Result<MeasuredProvider, RouteError>,
    ) -> Result<PlannedPage, RouteError> {
        let mut index = after.map_or(0, |after| {
            self.identities.partition_point(|p| p.as_str() <= after)
        });
        let mut waiting = std::collections::VecDeque::new();
        let mut next_row = || -> Result<Option<(String, ProviderContribution)>, RouteError> {
            while waiting.is_empty() && index < self.identities.len() {
                let provider = &self.identities[index];
                if !self.measured.contains_key(provider) {
                    let range = ProviderRange {
                        after: index.checked_sub(1).map(|i| self.identities[i].clone()),
                        through: Some(provider.clone()),
                    };
                    self.measured.insert(provider.clone(), measure(range)?);
                }
                waiting.extend(
                    self.measured[provider]
                        .rows
                        .iter()
                        .filter(|(p, _)| after.is_none_or(|after| p.as_str() > after))
                        .cloned(),
                );
                index += 1;
            }
            Ok(waiting.pop_front())
        };
        let mut estimate = PageEstimate {
            bytes: self.envelope_bytes,
            ..Default::default()
        };
        let mut providers = Vec::new();
        let mut has_more = false;
        let mut next = next_row()?;
        while let Some((provider, contribution)) = next {
            // A page's last provider needs no token when nothing follows it.
            next = next_row()?;
            let candidate = estimate.with_provider(&contribution)?;
            let token_bytes = if next.is_some() {
                let token = page_token(
                    self.key.at_ms.is_some(),
                    self.key.catalog_version,
                    // Only the width affects packing. No request instant is cached.
                    "0".repeat(self.key.timestamp_width),
                    &provider,
                );
                compact_size(&token)? + r#","next_page_token":"#.len()
            } else {
                0
            };
            let size = candidate.bytes + token_bytes;
            if size > self.budget && !providers.is_empty() {
                has_more = true;
                break;
            }
            providers.push(provider);
            has_more = next.is_some();
            estimate = candidate;
            if size > self.budget {
                break;
            }
        }
        Ok(PlannedPage {
            range: ProviderRange {
                after: after.map(str::to_string),
                through: providers.last().cloned(),
            },
            providers,
            has_more,
        })
    }
}

pub(super) fn serve_planned_page(
    cache: &PagePlanCache,
    store: &CatalogStore,
    request: CatalogGetRequest,
    source: SourceId,
    cursor: Option<&PageCursor>,
    (budget, frame_limit): (usize, usize),
    oversized: &Mutex<Option<OversizedCatalog>>,
) -> Result<CatalogGetResponse, RouteError> {
    let mut shape = request.clone();
    shape.paged = false;
    shape.page_token = None;
    let published = crate::curation::PublishedCuration::load(store, request.at_ms)
        .map_err(RouteError::unavailable)?;
    let tables = published.tables();
    // Every page of one read describes page one's instant, which the token carries.
    let taken = cursor.map(|c| Timestamp(c.resolved_at_ms));
    let when = ReadTime::of(store, &request, taken)?;
    let own = store
        .own_models_at(None, None, when.instant.0)
        .map_err(|e| store_error(&e))?;
    if own.is_empty() {
        refuse_before_the_record(store, source, request.at_ms.map(Timestamp))?;
    }
    let key = WholeCatalogKey::new(store, &shape, source, frame_limit, when.instant)?
        .expect("paging validation excludes named and plane requests");
    let judgments = CatalogJudgments::load(store, request.at_ms, request.fact_prefixes.as_deref())?;
    let wants_rates = request.fact_prefixes.as_deref().is_none_or(admits_rates);
    let current_twins = if when.dated && wants_rates {
        crate::curation::PublishedCuration::current_speed_twins(store)
            .map_err(RouteError::unavailable)?
    } else {
        Default::default()
    };
    let inputs = PageInputs {
        when,
        tables: &tables,
        judgments: &judgments,
        own: &own,
        current_twins,
    };
    let after = cursor.map(|c| c.provider.as_str());
    let PlannedPage {
        range,
        mut providers,
        has_more,
    } = cache.page(store, &request, key, budget, oversized, &inputs, after)?;
    // The enclosing snapshot already validated the cursor. Nested range reads
    // reuse it and need no token of their own.
    let mut request = request;
    request.page_token = None;
    let mut response = serve_catalog_get_request(
        store,
        request.clone(),
        budget,
        frame_limit,
        oversized,
        Some(PageRender {
            range: &range,
            inputs: &inputs,
        }),
    )?;
    retain_range(&mut response, &range);
    response.next_page_token = if has_more {
        range.through.map(|provider| {
            page_token(
                request.at_ms.is_some(),
                response.catalog_version,
                response.resolved_at_ms,
                &provider,
            )
        })
    } else {
        None
    };
    while compact_size(&response)? > budget && providers.len() > 1 {
        // Keep a bounded fallback if size accounting ever drifts:
        // discard only the last whole provider and resume before it next time.
        // The plan's list also names a provider that only has local overrides,
        // which the reply lists by canonical key and not by provider.
        providers.pop();
        let last = providers.last().unwrap().clone();
        // Re-render the reduced range so grade attribution uses only the rows
        // actually served, including when the removed provider had the newest grade.
        response = serve_catalog_get_request(
            store,
            request.clone(),
            budget,
            frame_limit,
            oversized,
            Some(PageRender {
                range: &ProviderRange {
                    after: range.after.clone(),
                    through: Some(last.clone()),
                },
                inputs: &inputs,
            }),
        )?;
        response.next_page_token = Some(page_token(
            request.at_ms.is_some(),
            response.catalog_version,
            response.resolved_at_ms,
            &last,
        ));
    }
    Ok(response)
}

fn retain_range(response: &mut CatalogGetResponse, range: &ProviderRange) {
    let providers = partition_providers(response);
    for (provider, rows) in providers {
        if range.contains(&provider) {
            rows.append_to(response);
        }
    }
    retain_quality_disclosure(response);
}

/// Start a plan for a request shape, taking over every measurement of the
/// shape's previous plan that the changes since then cannot have altered.
fn start_plan(
    store: &CatalogStore,
    key: WholeCatalogKey,
    budget: usize,
    inputs: &PageInputs<'_>,
    (previous, shared_watermarks): (Option<&PagePlan>, (i64, Vec<i64>)),
) -> Result<PagePlan, RouteError> {
    let source = key.source;
    let tables = inputs.tables;
    let measured_at = inputs.when.instant.0;
    let previous = previous.filter(|p| {
        p.key.catalog_version <= key.catalog_version
            && p.key.latest_era_id <= key.latest_era_id
            // A replaced catalog numbers its eras anew, so the ids from before say
            // nothing about what is new.
            && p.key.catalog_version >= shared_watermarks.0
    });
    let changed = if previous.is_some_and(|p| p.key.latest_era_id == key.latest_era_id) {
        BTreeMap::new()
    } else {
        store
            .page_provider_boundaries(source, previous.map(|p| p.key.latest_era_id))
            .map_err(|e| store_error(&e))?
    };
    let stable_after = previous
        .and_then(|p| p.stable_after)
        // A change counts from its own instant on, which is the read's own instant
        // when the clock is behind. A correction covers its last instant.
        .max(changed.values().copied().max().map(|at| at - 1))
        .max(
            store
                .newest_correction_end(source)
                .map_err(|e| store_error(&e))?,
        );
    let mut upstream_providers = previous
        .map(|p| p.upstream_providers.clone())
        .unwrap_or_default();
    upstream_providers.extend(changed.keys().cloned());
    let mut identities = upstream_providers.clone();
    identities.extend(inputs.own.iter().map(|row| row.provider.clone()));
    for (provider, _) in tables
        .aliases
        .keys()
        .chain(tables.curated_models.models.keys())
    {
        identities.insert(provider.clone());
    }
    for row in tables.retired_aliases.values() {
        identities.insert(row.provider_id.clone());
    }
    for row in tables.curated_models.held.values() {
        identities.insert(row.provider_id.clone());
    }
    // A changed maker can resize reseller rows or private rows linked to it.
    let creator_changed = tables
        .creators
        .values()
        .any(|creator| changed.contains_key(creator))
        || inputs.own.iter().any(|row| {
            row.claims
                .canonical_id
                .as_deref()
                .and_then(own_models::maker_identity)
                .is_some_and(|(provider, _)| changed.contains_key(provider))
        });
    // Marks, judgments (including overrides), and curation can change shared
    // disclosures or joins, so a change to any of them invalidates all sizes.
    let reusable = previous.filter(|p| {
        !creator_changed
            && p.shared_watermarks == shared_watermarks
            && p.key.latest_model_mark_id == key.latest_model_mark_id
            && p.holds_for(inputs)
            && (key.at_ms.is_some() || stable_after.is_none_or(|bound| measured_at > bound))
    });
    // An alias reads its target's upstream row as well as its own identity.
    let changed_aliases: BTreeSet<_> = tables
        .aliases
        .iter()
        .filter_map(|((provider, _), alias)| {
            (key.at_ms.is_none() && changed.contains_key(&alias.target_provider_id))
                .then_some(provider)
        })
        .collect();
    let identities: Vec<String> = identities.into_iter().collect();
    let mut measured = BTreeMap::new();
    if let Some(reusable) = reusable {
        let mut after = None;
        for provider in &identities {
            if let Some(kept) = reusable.measured.get(provider).filter(|m| {
                !changed.contains_key(provider)
                    // A person's own rows change without a new era.
                    && !provider.starts_with("own-")
                    && !changed_aliases.contains(provider)
                    && m.after.as_ref() == after
            }) {
                measured.insert(provider.clone(), kept.clone());
            }
            after = Some(provider);
        }
    }
    let snapshot = CatalogSnapshot {
        source,
        resolved_at: inputs.when.instant,
        catalog_version: key.catalog_version,
        models: Vec::new(),
        withheld: Vec::new(),
        uncertain: Vec::new(),
    };
    let envelope = render(source, snapshot, inputs.when, None, None, None, None);
    // Width rather than a cached timestamp keeps page one's resolved_at a read
    // instant, while allowing the plan to survive ordinary clock ticks.
    let envelope_bytes =
        compact_size(&envelope)? - envelope.resolved_at_ms.to_string().len() + key.timestamp_width;
    Ok(PagePlan {
        key,
        budget,
        identities,
        measured,
        upstream_providers,
        shared_watermarks,
        stable_after,
        windows_started: inputs.windows_started(),
        measured_at,
        envelope_bytes,
    })
}

/// Render one provider's rows to count their bytes on a page.
fn measure(
    store: &CatalogStore,
    request: &CatalogGetRequest,
    (budget, frame_limit): (usize, usize),
    oversized: &Mutex<Option<OversizedCatalog>>,
    inputs: &PageInputs<'_>,
    range: ProviderRange,
) -> Result<MeasuredProvider, RouteError> {
    let mut raw = request.clone();
    raw.page_token = None;
    let mut response = serve_catalog_get_request(
        store,
        raw,
        budget,
        frame_limit,
        oversized,
        Some(PageRender {
            range: &range,
            inputs,
        }),
    )?;
    retain_range(&mut response, &range);
    let quality = QualityContribution::measure(response.quality_scores.as_ref())?;
    let mut providers = partition_providers(&mut response);
    if let Some(provider) = range
        .through
        .as_ref()
        .filter(|_| !response.overrides.is_empty())
    {
        // A person who restores a decommissioned model on this computer removes
        // its `quality.decommissioned`, which can be the only fact the read asked
        // for. The provider still needs a page, for the override entry about it.
        providers.entry(provider.clone()).or_default();
    }
    let mut rows = Vec::new();
    for (provider, provider_rows) in providers {
        let mut contribution = provider_rows.contribution(quality)?;
        for row in std::mem::take(&mut response.overrides) {
            let bytes = compact_size(&row)?;
            contribution.overrides.push((row.key, row.fact, bytes));
        }
        rows.push((provider, contribution));
    }
    Ok(MeasuredProvider {
        after: range.after,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};

    #[test]
    fn one_provider_release_remeasures_only_that_provider() {
        use fusiform_store::{ReleaseArrival, StoreRelease};
        use serde_json::json;

        let dir = crate::test_tempdir();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("release.db").to_string_lossy().into(),
            },
        })
        .unwrap();
        let era = |provider: &str, key: &str, value: &str, at: i64| {
            json!({"source":"models.dev", "provider_id":provider, "model_id":"m",
                "fact_key":key, "value_json":serde_json::to_string(value).unwrap(),
                "boundary_at_ms":at, "boundary_kind":"asserted"})
            .as_object()
            .unwrap()
            .clone()
        };
        let release = |number, at, rows| ReleaseArrival {
            published_at_ms: at,
            release: StoreRelease {
                release: number,
                state_hash: format!("{number:064x}"),
                curation_hash: "a".repeat(64),
                applied_at_ms: at,
            },
            rows: [("era".into(), rows)].into(),
            upstream: None,
        };
        let family = "x".repeat(900);
        store
            .apply_store_releases(
                Some(&Default::default()),
                &[release(
                    1,
                    1000,
                    vec![
                        era("a", "existence", "present", 1000),
                        era("b", "existence", "present", 1000),
                        era("a", "model.family", &family, 1000),
                        era("b", "model.family", &family, 1000),
                    ],
                )],
            )
            .unwrap();
        let request = CatalogGetRequest {
            at_ms: Some(3000),
            paged: true,
            ..Default::default()
        };
        let oversized = Mutex::new(None);
        let reused = PagePlanCache::new();
        let read = |cache: &PagePlanCache, request: CatalogGetRequest| {
            let cursor = request
                .page_token
                .as_deref()
                .map(parse_page_token)
                .transpose()
                .unwrap();
            store
                .with_read_snapshot(|| {
                    serve_planned_page(
                        cache,
                        &store,
                        request,
                        SourceId::ModelsDev,
                        cursor.as_ref(),
                        (1800, usize::MAX),
                        &oversized,
                    )
                })
                .unwrap()
                .unwrap()
        };
        let before = read(&reused, request.clone());
        assert!(before.next_page_token.is_some());
        for prefix in ["model.family", "existence", "no-match."] {
            let mut other = request.clone();
            other.fact_prefixes = Some(vec![prefix.to_string()]);
            read(&reused, other);
        }
        CATALOG_RENDER_COUNT.with(|count| count.set(0));
        read(&reused, request.clone());
        assert_eq!(
            CATALOG_RENDER_COUNT.with(|count| count.get()),
            1,
            "returning to the first of four shapes must not remeasure"
        );
        store
            .apply_store_releases(
                None,
                &[release(
                    2,
                    2000,
                    vec![era("a", "model.family", &"y".repeat(950), 2000)],
                )],
            )
            .unwrap();
        CATALOG_RENDER_COUNT.with(|count| count.set(0));
        let after = read(&reused, request.clone());
        assert_ne!(before.models, after.models);
        assert_eq!(
            CATALOG_RENDER_COUNT.with(|count| count.get()),
            2,
            "one measurement render and one final page render"
        );

        let fresh = PagePlanCache::new();
        let mut next = request;
        let mut page = after;
        let mut page_count = 0;
        loop {
            let expected = read(&fresh, next.clone());
            assert_eq!(
                serde_json::to_vec(&page).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            page_count += 1;
            let Some(token) = page.next_page_token else {
                break;
            };
            next.page_token = Some(token);
            page = read(&reused, next.clone());
        }
        assert_eq!(page_count, 2);
    }

    #[test]
    fn a_page_measures_only_the_providers_it_needs_that_changed() {
        use fusiform_store::{ReleaseArrival, StoreRelease};
        use serde_json::{json, Value};

        const PROVIDERS: usize = 12;
        let dir = crate::test_tempdir();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("lazy.db").to_string_lossy().into(),
            },
        })
        .unwrap();
        let era = |provider: &str, key: &str, value: &str, at: i64| {
            json!({"source":"models.dev", "provider_id":provider, "model_id":"m",
                "fact_key":key, "value_json":json!(value).to_string(),
                "boundary_at_ms":at, "boundary_kind":"asserted"})
        };
        let apply = |number: u64, table: &str, rows: Vec<Value>| {
            let at = number as i64 * 1000;
            let rows = rows.iter().map(|r| r.as_object().unwrap().clone());
            store
                .apply_store_releases(
                    (number == 1).then_some(&Default::default()),
                    &[ReleaseArrival {
                        published_at_ms: at,
                        release: StoreRelease {
                            release: number,
                            state_hash: format!("{number:064x}"),
                            curation_hash: "a".repeat(64),
                            applied_at_ms: at,
                        },
                        rows: [(table.into(), rows.collect())].into(),
                        upstream: None,
                    }],
                )
                .unwrap();
        };
        let text = "x".repeat(900);
        let providers: Vec<_> = (0..PROVIDERS).map(|i| format!("p{i:02}")).collect();
        apply(
            1,
            "era",
            providers
                .iter()
                .flat_map(|p| {
                    [
                        era(p, "existence", "present", 1000),
                        era(p, "model.family", &text, 1000),
                    ]
                })
                .collect(),
        );
        let oversized = Mutex::new(None);
        // One page, how many providers were rendered for it, and the next token.
        let read = |cache: &PagePlanCache, request: &CatalogGetRequest| {
            let cursor = request
                .page_token
                .as_deref()
                .map(|token| parse_page_token(token).unwrap());
            CATALOG_RENDER_COUNT.with(|count| count.set(0));
            let mut page = store
                .with_read_snapshot(|| {
                    serve_planned_page(
                        cache,
                        &store,
                        request.clone(),
                        SourceId::ModelsDev,
                        cursor.as_ref(),
                        (3800, usize::MAX),
                        &oversized,
                    )
                })
                .unwrap()
                .unwrap();
            let rendered = CATALOG_RENDER_COUNT.with(|count| count.get());
            let token = page.next_page_token.clone();
            // The wall clock is the only part that differs between two reads.
            page.next_page_token = token
                .as_deref()
                .map(|token| parse_page_token(token).unwrap().provider);
            page.resolved_at_ms = 0;
            // Without the render that serves the page itself.
            (serde_json::to_string(&page).unwrap(), rendered - 1, token)
        };
        let read_all = |cache: &PagePlanCache| {
            let mut request = CatalogGetRequest {
                paged: true,
                ..Default::default()
            };
            let mut pages = Vec::new();
            loop {
                let (page, rendered, token) = read(cache, &request);
                pages.push((page, rendered));
                request.page_token = token;
                if request.page_token.is_none() {
                    break;
                }
            }
            pages
        };
        let cache = PagePlanCache::new();
        // Read every page, prove each equal to the page of an empty cache, and
        // return how many providers each page measured.
        let measured = || {
            let pages = read_all(&cache);
            let fresh = read_all(&PagePlanCache::new());
            assert_eq!(pages.len(), fresh.len());
            for (reused, fresh) in pages.iter().zip(&fresh) {
                assert_eq!(reused.0, fresh.0);
            }
            pages
                .iter()
                .map(|(_, rendered)| *rendered)
                .collect::<Vec<_>>()
        };

        let first = measured();
        // Three providers fit. The fourth shows that the page is full, and the
        // fifth is the one that decides whether a fourth would need a token.
        assert_eq!(first[0], 5, "page one must not measure the whole catalog");
        assert_eq!(first.len(), PROVIDERS / 3);
        assert_eq!(first.iter().sum::<usize>(), PROVIDERS, "{first:?}");
        assert_eq!(measured(), [0; 4], "an unchanged catalog measures nothing");

        apply(
            2,
            "era",
            vec![era("p01", "model.family", &"y".repeat(901), 2000)],
        );
        assert_eq!(measured(), [1, 0, 0, 0], "only p01 changed");
        apply(
            3,
            "era",
            vec![era("p07", "model.family", &"y".repeat(902), 3000)],
        );
        assert_eq!(measured().iter().sum::<usize>(), 1, "only p07 changed");

        // A grade can change any row, so nothing measured before it holds, but
        // page one still pays for its own providers alone.
        apply(
            4,
            "quality_grade_era",
            vec![
                json!({"model":"p02/m", "elo":"41", "eq":"50", "withdrawn":0,
                "graded_by":"operator", "reason":"test", "recorded_at_ms":4000}),
            ],
        );
        let graded = measured();
        assert!(graded[0] <= 5, "{graded:?}");
        assert_eq!(graded.iter().sum::<usize>(), PROVIDERS, "{graded:?}");

        // Other readers have their own filters. None of them may evict this one.
        for prefix in 0..PLAN_CAPACITY - 1 {
            let request = CatalogGetRequest {
                paged: true,
                fact_prefixes: Some(vec!["model.".into(), format!("other.{prefix}")]),
                ..Default::default()
            };
            read(&cache, &request);
        }
        assert_eq!(
            measured(),
            [0; 4],
            "another reader's shape evicted this one"
        );
    }

    #[test]
    fn a_price_window_that_starts_remeasures_the_page() {
        let (store, _dir) = super::super::paging_tests::store_with_a_change_at_5000(false);
        let cache = PagePlanCache::new();
        let oversized = Mutex::new(None);
        // How many times a current read of page one rendered, and what it served.
        let read_at = |now| {
            TEST_CLOCK.set(Some(Timestamp(now)));
            CATALOG_RENDER_COUNT.with(|count| count.set(0));
            let page = store
                .with_read_snapshot(|| {
                    serve_planned_page(
                        &cache,
                        &store,
                        CatalogGetRequest {
                            paged: true,
                            ..Default::default()
                        },
                        SourceId::ModelsDev,
                        None,
                        (usize::MAX, usize::MAX),
                        &oversized,
                    )
                })
                .unwrap()
                .unwrap();
            TEST_CLOCK.set(None);
            let windows = page.time_windows.len();
            (CATALOG_RENDER_COUNT.with(|count| count.get()), windows)
        };
        // The rows are from 1000. That is where a read is while the clock is behind.
        assert_eq!(read_at(1000), (3, 0), "two providers and the page");
        assert_eq!(read_at(4500), (1, 0), "only the page");
        assert_eq!(read_at(6000), (3, 1), "the window changed the sizes");
    }

    #[test]
    fn creator_rate_release_repacks_reseller_page() {
        use fusiform_store::{ReleaseArrival, StoreRelease};
        use serde_json::json;

        let dir = crate::test_tempdir();
        let store = CatalogStore::open_for_store(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("creator.db").to_string_lossy().into(),
            },
        })
        .unwrap();
        let era = |provider: &str, key: &str, value: serde_json::Value, at: i64| {
            json!({"source":"models.dev", "provider_id":provider, "model_id":"m",
                "fact_key":key, "value_json":value.to_string(), "boundary_at_ms":at,
                "boundary_kind":"asserted"})
            .as_object()
            .unwrap()
            .clone()
        };
        let release = |number, at, rows| ReleaseArrival {
            published_at_ms: at,
            release: StoreRelease {
                release: number,
                state_hash: format!("{number:064x}"),
                curation_hash: "a".repeat(64),
                applied_at_ms: at,
            },
            rows,
            upstream: None,
        };
        let priced = json!({"state":"priced", "currency":"USD", "exponent":9, "units":300000000,
            "unit_provenance":{"kind":"assumed_by_policy", "policy":"models-dev-usd-v1"}});
        let zero = json!({"state":"stated_zero"});
        let origin = json!({"creators":[{"family":"glm", "creator_provider_id":"zai"}]});
        let document = json!({"document":"model-creators", "document_json":origin.to_string(),
            "recorded_at_ms":1000});
        store
            .apply_store_releases(
                Some(&Default::default()),
                &[release(
                    1,
                    1000,
                    [
                        (
                            "store_document_era".into(),
                            vec![document.as_object().unwrap().clone()],
                        ),
                        (
                            "era".into(),
                            vec![
                                era("a-reseller", "existence", json!("present"), 1000),
                                era("a-reseller", "model.family", json!("glm"), 1000),
                                era("a-reseller", "model.open_weights", json!(true), 1000),
                                era("zai", "existence", json!("present"), 1000),
                                era("zai", "rate.input", priced.clone(), 1000),
                            ],
                        ),
                    ]
                    .into(),
                )],
            )
            .unwrap();
        let oversized = Mutex::new(None);
        let read = |cache: &PagePlanCache, budget| {
            // Start before both providers with a fixed cursor time so complete
            // serialized pages from independent renders can be compared.
            let cursor = PageCursor {
                catalog_version: store.catalog_version().unwrap(),
                resolved_at_ms: 3000,
                provider: "0".into(),
                dated: false,
            };
            let request = CatalogGetRequest {
                paged: true,
                fact_prefixes: Some(vec!["rate.".into()]),
                ..Default::default()
            };
            store
                .with_read_snapshot(|| {
                    serve_planned_page(
                        cache,
                        &store,
                        request,
                        SourceId::ModelsDev,
                        Some(&cursor),
                        (budget, usize::MAX),
                        &oversized,
                    )
                })
                .unwrap()
                .unwrap()
        };
        let old = read(&PagePlanCache::new(), usize::MAX);
        assert_eq!(
            old.models["a-reseller/m"]["rate.input"]["inherited_from"]["provider_id"],
            "zai"
        );
        let shrink = compact_size(&priced).unwrap() - compact_size(&zero).unwrap();
        // Both models fit after both rates shrink, but not if only the
        // creator's measured contribution shrinks.
        let budget = compact_size(&old).unwrap() - shrink - 1;
        let reused = PagePlanCache::new();
        assert!(read(&reused, budget).next_page_token.is_some());
        store
            .apply_store_releases(
                None,
                &[release(
                    2,
                    2000,
                    [("era".into(), vec![era("zai", "rate.input", zero, 2000)])].into(),
                )],
            )
            .unwrap();

        let fresh = read(&PagePlanCache::new(), budget);
        assert_eq!(
            fresh.models["a-reseller/m"]["rate.input"]["state"],
            "stated_zero"
        );
        assert_eq!(fresh.models.len(), 2);
        assert!(fresh.next_page_token.is_none());
        let cached = read(&reused, budget);
        assert_eq!(
            cached.next_page_token, fresh.next_page_token,
            "creator rate must repack the reseller page"
        );
        assert_eq!(
            serde_json::to_vec(&cached).unwrap(),
            serde_json::to_vec(&fresh).unwrap()
        );
    }

    #[test]
    fn ungraded_provider_pages_do_not_pay_for_quality_disclosure() {
        let (store, _dir) = super::super::paging_tests::fixture();
        let mut request = CatalogGetRequest::default();
        let cache = Mutex::new(None);
        let whole = serve_catalog_get_request(
            &store,
            request.clone(),
            usize::MAX,
            usize::MAX,
            &cache,
            None,
        )
        .unwrap();
        assert!(
            whole.quality_scores.is_some(),
            "later providers must actually carry grades"
        );
        let mut expected = whole.clone();
        let providers: BTreeSet<_> = whole
            .models
            .keys()
            .map(|id| model_provider(id).to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .take(2)
            .collect();
        assert_eq!(providers.len(), 2);
        scope_page(&mut expected, &providers);
        assert!(expected.quality_scores.is_none());
        expected.next_page_token = Some(format!(
            "v1:{}:{}:{}",
            whole.catalog_version,
            whole.resolved_at_ms,
            providers.last().unwrap(),
        ));
        // Both ungraded providers fit exactly when measured as a real reply;
        // charging a later provider's quality disclosure would evict the second.
        let budget = serde_json::to_vec(&expected).unwrap().len();
        request.paged = true;
        let page =
            serve_catalog_get_request(&store, request, budget, usize::MAX, &cache, None).unwrap();
        assert_eq!(
            page.models.keys().collect::<Vec<_>>(),
            expected.models.keys().collect::<Vec<_>>()
        );
        assert!(page.quality_scores.is_none());
        assert_eq!(serde_json::to_vec(&page).unwrap().len(), budget);
    }

    #[test]
    fn pages_pack_using_their_own_newest_grade_timestamp() {
        let (store, _dir) = super::super::paging_tests::fixture();
        for (model, at) in [("p00/m", 9), ("p01/m", 9999)] {
            store
                .append_quality_grade(
                    model,
                    None,
                    Some(&fusiform_store::QualityGrade::Chat {
                        elo: 1.into(),
                        eq: 2.into(),
                    }),
                    "fixture",
                    at,
                )
                .unwrap();
        }
        let cache = Mutex::new(None);
        let mut request = CatalogGetRequest {
            at_ms: Some(9999),
            fact_prefixes: Some(vec!["quality.elo".into(), "model.family".into()]),
            ..Default::default()
        };
        let mut expected = serve_catalog_get_request(
            &store,
            request.clone(),
            usize::MAX,
            usize::MAX,
            &cache,
            None,
        )
        .unwrap();
        assert_eq!(expected.quality_scores.as_ref().unwrap().graded_at_ms, 9999);
        scope_page(&mut expected, &["google".into(), "p00".into()].into());
        assert_eq!(expected.models.len(), 2);
        expected.overrides.retain(|entry| entry.key == "p00/m");
        expected.quality_scores.as_mut().unwrap().graded_at_ms = 9;
        expected.next_page_token = Some(format!(
            "v1-at:{}:{}:p00",
            expected.catalog_version, expected.resolved_at_ms
        ));
        let expected = serde_json::to_vec(&expected).unwrap();
        let budget = expected.len();
        request.paged = true;
        let first =
            serve_catalog_get_request(&store, request.clone(), budget, usize::MAX, &cache, None)
                .unwrap();
        assert_eq!(
            first.models.keys().map(String::as_str).collect::<Vec<_>>(),
            ["google/gemini-4-carbon", "p00/m"],
            "both providers fit in {budget} bytes"
        );
        assert_eq!(serde_json::to_vec(&first).unwrap(), expected);
        request.page_token = first.next_page_token;
        let second =
            serve_catalog_get_request(&store, request, budget, usize::MAX, &cache, None).unwrap();
        assert_eq!(second.models.keys().collect::<Vec<_>>(), ["p01/m"]);
        assert_eq!(second.quality_scores.unwrap().graded_at_ms, 9999);
    }

    #[test]
    fn planned_store_pages_match_serialized_pages_with_local_overrides() {
        let (store, _dir) = super::super::paging_tests::fixture_in_mode(true);
        for (provider, key) in [
            ("p00", "lab/shared"),
            ("p01", "lab/shared"),
            ("p02", "lab/other"),
        ] {
            store
                .append_eras(&[fusiform_store::NewEra {
                    source: SourceId::ModelsDev,
                    provider_id: provider.into(),
                    model_id: "m".into(),
                    fact_key: FactKey::from_stored("model.canonical_id".into()),
                    value_json: serde_json::to_string(key).unwrap(),
                    boundary_at: Timestamp(2000),
                    boundary_kind: fusiform_core::BoundaryKind::Asserted,
                    observation_id: None,
                }])
                .unwrap();
        }
        store
            .append_override_mark(
                "lab/shared",
                Some(true),
                "reviewed \"matching\" offers",
                9000,
            )
            .unwrap();
        store
            .append_override_mark("lab/other", Some(true), "second judgment", 9000)
            .unwrap();
        let cache = Mutex::new(None);
        let read = |request, budget| {
            serve_catalog_get_request(&store, request, budget, usize::MAX, &cache, None).unwrap()
        };
        let request = CatalogGetRequest::default();
        let whole = read(request.clone(), usize::MAX);
        assert_eq!(whole.overrides.len(), 2);
        let mut providers = BTreeSet::from(["google".into()]);
        for last in ["p00", "p01", "p02"] {
            providers.insert(last.into());
            let mut expected = whole.clone();
            scope_page(&mut expected, &providers);
            if last != "p02" {
                expected.overrides.retain(|row| row.key == "lab/shared");
            }
            expected.next_page_token = Some(page_token(
                false,
                expected.catalog_version,
                expected.resolved_at_ms,
                last,
            ));
            let budget = compact_size(&expected).unwrap();
            let actual = read(
                CatalogGetRequest {
                    paged: true,
                    ..request.clone()
                },
                budget,
            );
            assert_eq!(
                actual.models.keys().collect::<Vec<_>>(),
                expected.models.keys().collect::<Vec<_>>(),
                "the serialized page fits through {last} in {budget} bytes"
            );
            expected.resolved_at_ms = actual.resolved_at_ms;
            expected.next_page_token = Some(page_token(
                false,
                expected.catalog_version,
                expected.resolved_at_ms,
                last,
            ));
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }

    #[test]
    fn planned_seed_pages_match_the_original_whole_render_packer() {
        let dir = crate::test_tempdir();
        let store = CatalogStore::open(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        crate::seed::seed_if_empty(&store).unwrap();
        crate::curated_models::apply_to_store(&store, crate::curated_models::table(), now_ms())
            .unwrap();
        for prefixes in [
            None,
            Some(vec!["rate.".to_string()]),
            Some(vec!["quality.".to_string()]),
        ] {
            let request = CatalogGetRequest {
                fact_prefixes: prefixes,
                ..Default::default()
            };
            let cache = Mutex::new(None);
            let whole = serve_catalog_get_request(
                &store,
                request.clone(),
                CATALOG_PAGE_BYTES,
                usize::MAX,
                &cache,
                None,
            )
            .unwrap();
            let mut request = request;
            request.paged = true;
            let mut cursor = None;
            loop {
                let page = serve_catalog_get_request(
                    &store,
                    request.clone(),
                    CATALOG_PAGE_BYTES,
                    usize::MAX,
                    &cache,
                    None,
                )
                .unwrap();
                assert!(
                    serde_json::to_vec(&page).unwrap().len() <= CATALOG_PAGE_BYTES,
                    "the real seed page exceeds the 3 MiB budget"
                );
                let mut reference = whole.clone();
                reference.resolved_at_ms = page.resolved_at_ms;
                let reference =
                    page_catalog(reference, cursor.as_ref(), CATALOG_PAGE_BYTES, false).unwrap();
                assert_eq!(
                    serde_json::to_vec(&page).unwrap(),
                    serde_json::to_vec(&reference).unwrap()
                );
                request.page_token = page.next_page_token;
                cursor = request
                    .page_token
                    .as_deref()
                    .map(parse_page_token)
                    .transpose()
                    .unwrap();
                if cursor.is_none() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod correction_tests {
    use super::*;
    use cortexkit_store_types::{Isolation, StorageBackend, StorageDescriptor};
    use fusiform_core::{BoundaryKind, Correction, FieldId, TokenClass};
    use fusiform_store::{FactKey, NewEra};

    #[test]
    fn a_correction_replans_boundaries_without_a_version_change() {
        let dir = crate::test_tempdir();
        let store = CatalogStore::open(&StorageDescriptor {
            module_id: "fusiform".into(),
            storage_namespace: "default".into(),
            isolation: Isolation::Module,
            backend: StorageBackend::Sqlite {
                path: dir.path().join("store.db").to_string_lossy().into_owned(),
            },
        })
        .unwrap();
        let mut rows = Vec::new();
        for provider in ["a", "b", "c"] {
            for (key, value) in [
                (FactKey::existence(), "\"present\""),
                (
                    FactKey::rate(TokenClass::Input),
                    "{\"state\":\"stated_zero\"}",
                ),
            ] {
                rows.push(NewEra {
                    source: SourceId::ModelsDev,
                    provider_id: provider.into(),
                    model_id: "model".into(),
                    fact_key: key,
                    value_json: value.into(),
                    boundary_at: Timestamp(1_000),
                    boundary_kind: BoundaryKind::Seed,
                    observation_id: None,
                });
            }
        }
        store.append_eras(&rows).unwrap();
        let request = CatalogGetRequest {
            paged: true,
            at_ms: Some(1_500),
            ..Default::default()
        };
        let cache = Mutex::new(None);
        let before =
            serve_catalog_get_request(&store, request.clone(), 1_000, usize::MAX, &cache, None)
                .unwrap();
        let version = store.catalog_version().unwrap();
        store
            .append_eras(&[NewEra {
                source: SourceId::ModelsDev,
                provider_id: "a".into(),
                model_id: "model".into(),
                fact_key: FactKey::rate(TokenClass::Input),
                value_json: "{\"state\":\"stated_zero\"}".into(),
                boundary_at: Timestamp(3_000),
                boundary_kind: BoundaryKind::Corrected(Correction {
                    fields: vec![FieldId::Rate {
                        class: TokenClass::Input,
                    }],
                    affected_from: Timestamp(1_000),
                    affected_until: Timestamp(2_000),
                    reason: "invalid rate ".repeat(100),
                }),
                observation_id: None,
            }])
            .unwrap();
        assert_eq!(store.catalog_version().unwrap(), version);
        let after =
            serve_catalog_get_request(&store, request.clone(), 1_000, usize::MAX, &cache, None)
                .unwrap();
        let whole = serve_catalog_get_request(
            &store,
            CatalogGetRequest {
                paged: false,
                ..request
            },
            1_000,
            usize::MAX,
            &cache,
            None,
        )
        .unwrap();
        let expected = page_catalog(whole, None, 1_000, true).unwrap();
        assert_eq!(
            serde_json::to_vec(&after).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert_ne!(before.next_page_token, after.next_page_token);
        assert_eq!(after.models.keys().collect::<Vec<_>>(), vec!["a/model"]);
    }
}
