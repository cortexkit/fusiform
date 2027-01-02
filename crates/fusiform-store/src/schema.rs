//! The schema, as migrations.
//!
//! Two tables carry the whole model, and the split between them is the design's
//! central idea: **every poll is recorded, and only a change opens an era.**
//!
//! - `observation` — one row per poll, including the ones that changed nothing
//!   and the ones that failed. Without the unchanged rows an era boundary is a
//!   bare instant with no lower bound; with them, "the change happened between
//!   these two instants" is arithmetic rather than a disclaimer.
//! - `era` — one row per (fact, value) interval, pure append, no `valid_to`.
//!   A closing timestamp written at close time is a second chance to be wrong
//!   about the same fact, and the next era's boundary already carries it.
//!
//! What is deliberately absent:
//!
//! - **No `valid_to` column.** An era ends where the next one begins. Storing
//!   the end separately means two rows must agree, and eventually they will not.
//! - **No `is_current` flag.** Currency is `MAX(boundary_at)` for a fact, which
//!   cannot disagree with itself. A flag needs a write on every change and is
//!   wrong from the moment one of those writes is missed.
//! - **Era history is append-only.** A retirement is an era row with a
//!   tombstone value, and a correction is an era row with `Corrected` extent.
//!   The wrong value stays visible, because a consumer that derived something
//!   from it needs to find it. Reader-upgrade replay can replace the tail of
//!   history derived from signed curation releases; it never rewrites upstream eras.

use cortexkit_store::Migration;

/// The migration namespace for the catalog domain.
///
/// Named rather than defaulted: the store crate tracks applied migrations per
/// `(namespace, version)`, so a second domain added later gets an independent
/// chain instead of entangling its history with this one.
pub const NAMESPACE: &str = "catalog";

/// The ordered migration chain.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        statements: SCHEMA_V1,
    },
    Migration {
        version: 2,
        statements: SCHEMA_V2,
    },
    Migration {
        version: 3,
        statements: SCHEMA_V3,
    },
    Migration {
        version: 4,
        statements: SCHEMA_V4,
    },
    Migration {
        version: 5,
        statements: SCHEMA_V5,
    },
    Migration {
        version: 6,
        statements: SCHEMA_V6,
    },
    Migration {
        version: 7,
        statements: SCHEMA_V7,
    },
    Migration {
        version: 8,
        statements: SCHEMA_V8,
    },
    Migration {
        version: 9,
        statements: SCHEMA_V9,
    },
    Migration {
        version: 10,
        statements: SCHEMA_V10,
    },
    Migration {
        version: 11,
        statements: SCHEMA_V11,
    },
    Migration {
        version: 12,
        statements: SCHEMA_V12,
    },
    Migration {
        version: 13,
        statements: SCHEMA_V13,
    },
    Migration {
        version: 14,
        statements: include_str!("schema-v14.sql"),
    },
    Migration {
        version: 15,
        statements: include_str!("schema-v15.sql"),
    },
    Migration {
        version: 16,
        statements: "ALTER TABLE store_release ADD COLUMN curation_skips_json TEXT \
                     CHECK (curation_skips_json IS NULL OR json_valid(curation_skips_json));",
    },
    Migration {
        version: 17,
        statements: "ALTER TABLE plan_price_era ADD COLUMN name TEXT;",
    },
    Migration {
        version: 18,
        statements: "CREATE TABLE own_model_era (
            id INTEGER PRIMARY KEY,
            provider_id TEXT NOT NULL,
            model_id TEXT,
            row_json TEXT NOT NULL CHECK (json_valid(row_json)
                AND json_type(row_json) = CASE WHEN model_id IS NULL THEN 'null' ELSE 'object' END),
            removed INTEGER NOT NULL CHECK (removed IN (0, 1)),
            recorded_at_ms INTEGER NOT NULL,
            request_id TEXT CHECK (request_id IS NULL OR (model_id IS NULL AND removed = 0))
        ) STRICT;",
    },
];

pub(crate) fn migrations_without_embedded_data() -> Vec<Migration> {
    MIGRATIONS
        .iter()
        .map(|migration| Migration {
            version: migration.version,
            // These three migrations end with an import from a frozen document.
            // Store mode imports these histories from history/base.json,
            // whose hash is signed with the snapshot.
            statements: match migration.version {
                8 | 11 | 12 => {
                    migration
                        .statements
                        .split_once("WITH doc(body) AS")
                        .expect("frozen import follows DDL")
                        .0
                }
                _ => migration.statements,
            },
        })
        .collect()
}

const SCHEMA_V1: &str = r#"
-- One row per poll. Every poll, including failures and 304s.
--
-- `outcome` is the closed vocabulary from the domain: changed / unchanged /
-- not_modified / failed / seeded. A failed poll observed NOTHING, so it must
-- never be used as the near edge of an observation window; the distinction is
-- stored rather than derived because deriving it later requires knowing what a
-- historical failure meant.
--
-- `seeded` is not a poll. It records the instant the embedded snapshot was
-- FETCHED by the refresh script, so the first real fetch that disagrees has an
-- honest left edge to bound its window against. Without it that fetch has no
-- prior observation and must be written as another seed boundary, which claims
-- the store came into existence twice.
CREATE TABLE observation (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    source            TEXT    NOT NULL,
    observed_at_ms    INTEGER NOT NULL,
    outcome           TEXT    NOT NULL,
    -- Populated only for `failed`, naming the coarse class a consumer branches
    -- on. Producer detail travels in `detail` for diagnostics only.
    failure_class     TEXT,
    detail            TEXT,
    -- The hash consumers are notified on: over the normalized catalog, so a
    -- reformatting upstream does not manufacture a change event.
    normalized_hash   TEXT,
    -- The hash of the raw bytes. Operator-only drift signal, split from the
    -- normalized hash BY AUDIENCE: this one moves when the upstream reformats,
    -- which is a fact an operator wants and a consumer must never be woken for.
    raw_hash          TEXT,
    -- The upstream's ETag, kept so the next poll can be conditional.
    etag              TEXT,
    -- Wall-clock duration of the fetch, for operator diagnostics.
    duration_ms       INTEGER
) STRICT;

CREATE INDEX observation_by_source_time
    ON observation (source, observed_at_ms DESC);

-- The most recent observation that CONFIRMED current values, per source.
-- Failed polls are excluded by the partial index rather than by a query
-- predicate, so a caller cannot forget the distinction.
CREATE INDEX observation_confirming
    ON observation (source, observed_at_ms DESC)
    WHERE outcome IN ('changed', 'unchanged', 'not_modified', 'seeded');
-- This list is the third statement of one rule (the domain's
-- CONFIRMING_OUTCOMES and the query built from it are the others). DDL cannot
-- be built from a Rust constant, so `the_schema_index_matches_the_domain_list`
-- holds the two together; without it, adding an outcome updates the query and
-- silently leaves this index behind.

-- One row per era: a fact held a value over an interval.
--
-- `fact_key` identifies WHAT the era is about, in the served contract's
-- vocabulary rather than storage's. `value_json` is the value it held.
CREATE TABLE era (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    source                TEXT    NOT NULL,
    provider_id           TEXT    NOT NULL,
    model_id              TEXT    NOT NULL,
    fact_key              TEXT    NOT NULL,
    value_json            TEXT    NOT NULL,

    -- When this era's value became true, as best the boundary kind allows.
    boundary_at_ms        INTEGER NOT NULL,
    -- How that instant was determined: observed / asserted / seed / corrected.
    -- Load-bearing, not descriptive: a source that publishes real effective
    -- dates must not be degraded to fusiform's polling cadence, and a source
    -- polled blind must never be dressed up as if it published dates.
    boundary_kind         TEXT    NOT NULL,

    -- The previous CONFIRMING observation of this source, so the window
    -- (prior_observation_at_ms, boundary_at_ms] is arithmetic.
    --
    -- NULL for every kind except `observed`, and that is a constraint below
    -- rather than a convention: a seed has no prior observation, an asserted
    -- boundary needs no window because the source stated the instant, and a
    -- correction is about fusiform's own record rather than an upstream change.
    prior_observation_at_ms INTEGER,

    -- The observation that opened this era. NULL for seed rows, which are not
    -- observations of anything.
    observation_id        INTEGER REFERENCES observation(id),

    -- Correction extent, present only when boundary_kind = 'corrected'.
    -- `affected_from` is a LOWER BOUND: when the true start of the bad region
    -- is unknown it goes to the earliest plausible instant, never a best guess,
    -- because an under-inclusive partition asserts that bad facts outside it
    -- are fine.
    corrected_fields_json   TEXT,
    affected_from_ms        INTEGER,
    affected_until_ms       INTEGER,
    correction_reason       TEXT,

    -- A boundary kind outside the vocabulary is a bug, not a new feature.
    CHECK (boundary_kind IN ('observed', 'asserted', 'seed', 'corrected')),

    -- An observation window belongs only to an observed boundary. Any other
    -- kind carrying one would be claiming a window it did not measure.
    CHECK (
        (boundary_kind = 'observed'  AND prior_observation_at_ms IS NOT NULL)
        OR
        (boundary_kind <> 'observed' AND prior_observation_at_ms IS NULL)
    ),

    -- A window must have positive width and must not run backwards.
    CHECK (
        prior_observation_at_ms IS NULL
        OR prior_observation_at_ms < boundary_at_ms
    ),

    -- Correction extent travels with a correction and never without one. The
    -- four columns are all-or-nothing: an extent missing its interval cannot
    -- partition anything, which is the only thing an extent is for.
    CHECK (
        (boundary_kind =  'corrected'
            AND corrected_fields_json IS NOT NULL
            AND affected_from_ms      IS NOT NULL
            AND affected_until_ms     IS NOT NULL
            AND correction_reason     IS NOT NULL)
        OR
        (boundary_kind <> 'corrected'
            AND corrected_fields_json IS NULL
            AND affected_from_ms      IS NULL
            AND affected_until_ms     IS NULL
            AND correction_reason     IS NULL)
    ),

    -- An interval that ends before it starts describes nothing.
    CHECK (
        affected_from_ms IS NULL
        OR affected_from_ms <= affected_until_ms
    ),

    -- A seed is not an observation, so it must not name one. Enforced because
    -- the alternative -- a seed row pointing at the first real fetch -- would
    -- read as if the upstream had been observed to hold the seeded value.
    CHECK (
        (boundary_kind =  'seed' AND observation_id IS NULL)
        OR
        (boundary_kind <> 'seed')
    )
) STRICT;

-- Point-in-time lookup: the era for a fact at instant T is the one with the
-- greatest boundary_at_ms not exceeding T.
CREATE INDEX era_point_in_time
    ON era (source, provider_id, model_id, fact_key, boundary_at_ms DESC);

-- Two eras for the same fact at the same instant would make a point-in-time
-- read ambiguous, and the arbitrary tie-break would be silent.
CREATE UNIQUE INDEX era_one_per_fact_per_instant
    ON era (source, provider_id, model_id, fact_key, boundary_at_ms);

-- The monotonic catalog version consumers refuse to go backwards on.
--
-- One row, enforced by the CHECK. A counter in a table rather than
-- MAX(id)+1 over eras because it must survive a restore: an engram restore
-- rewinds row ids, and a rewound version makes every consumer correctly refuse
-- every subsequent push.
CREATE TABLE catalog_version (
    id              INTEGER PRIMARY KEY CHECK (id = 1),
    version         INTEGER NOT NULL,
    -- The observation that produced this version, so a version is always
    -- traceable to the poll that justified it.
    observation_id  INTEGER REFERENCES observation(id),
    updated_at_ms   INTEGER NOT NULL
) STRICT;

INSERT INTO catalog_version (id, version, observation_id, updated_at_ms)
VALUES (1, 0, NULL, 0);
"#;

// Every point-in-time read asks whether a correction covers the instant it is
// resolving. Without an index for that question it is answered by walking all
// of a source's eras — measured at 9ms against 68,000 rows, paid on every read,
// to discover that corrections are almost always absent.
//
// A partial index holds ONLY corrected rows. Corrections are rare by nature:
// each one is a defect fusiform found in its own record, so the index stays
// tiny while the table grows past a hundred thousand rows. That asymmetry is
// exactly what a partial index is for.
//
// Found by running a real read against a real store. The query looked fine.
const SCHEMA_V2: &str = r#"
CREATE INDEX era_corrections
    ON era (source, affected_from_ms, affected_until_ms)
    WHERE boundary_kind = 'corrected';
"#;

// `catalog.status` derives what each poll changed by counting the eras that
// poll wrote, and without this index every count is a FULL TABLE SCAN.
//
// Measured on the live store 2026-08-16, 92,425 eras. The status route runs
// four correlated subqueries per poll — total eras, arrivals, withdrawals,
// revisions — and `EXPLAIN QUERY PLAN` reported `SCAN e` for each. So the cost
// is polls x 4 x 92,425 rows, and it showed up as clean linear scaling:
//
//     --polls 1     0.57s
//     --polls 10    3.25s     (the default)
//     --polls 60   30.00s
//
// Thirty seconds is past any sane request deadline, and the failure-history
// line in status output literally suggests `--polls 60` to see an older
// failure. The default of 10 was survivable at 3.25s until a poll tick was
// running, at which point catalog.status timed out on the channel — which is
// how this was found: the tool call failed while `ck health` stayed green,
// because health reads atomic signals and never touches the store.
//
// The composition is derived rather than stored on purpose: it is retroactive,
// so polls recorded before the feature existed still report correctly. That
// decision is worth keeping and it is what makes the index load-bearing.
const SCHEMA_V3: &str = r#"
CREATE INDEX era_by_observation ON era (observation_id);
"#;

// A poll whose eras record fusiform changing its own mind, not the upstream
// changing its data.
//
// # Why this exists as a mechanism rather than a constant
//
// On 2026-08-16 a serialization change of mine made every stored rate differ
// textually from every freshly normalized one, so the diff wrote 17,455 eras
// with identical values on both sides. Any measure derived from "when did this
// fact last change" reads those as changes, and a consumer calibrating on them
// sees the WHOLE CATALOG as freshly maintained — the direction that hides
// abandoned rows rather than exposing them.
//
// A hardcoded exclusion of that one observation would fix the instance. The
// next serialization change would arrive uncovered, and would arrive looking
// exactly like data. So the artifact is a fact ABOUT a poll, recorded once and
// honoured by every derivation.
//
// # Why a separate table rather than a column
//
// The store never updates a row in place, and these observations are already
// written. A new row asserting something about an existing one is an addition;
// altering the observation would be the store doing to its own history what
// this table exists to record.
//
// `reason` names the finding rather than describing it, so an operator meets
// the evidence rather than a summary of it.
const SCHEMA_V4: &str = r#"
CREATE TABLE observation_artifact (
    observation_id  INTEGER PRIMARY KEY REFERENCES observation(id),
    reason          TEXT    NOT NULL,
    recorded_at_ms  INTEGER NOT NULL
);
"#;

// A mark becomes an EVENT LOG, so it can be taken back without erasing that it
// was made.
//
// Marking a poll excludes its restating eras from every derivation that honours
// it, and v4 had no way to take that back. That asymmetry is what made the
// production mark a decision needing sign-off: a write with no retraction path
// has to be certain in advance, which is exactly when certainty is least
// available.
//
// The obvious fix — a `retracted_at` column on the existing row — was written
// and thrown away. It needs an UPDATE, and a later re-mark overwrites the
// original `reason`, so the sequence "marked for A, retracted, marked for B"
// loses A. That is the store's one invariant eroded for convenience: an
// operator asking why last_changed_at moved would read B and find no trace that
// A was ever claimed.
//
// So: one row per EVENT, current state derived from the newest event per
// observation. Exactly how eras work, for exactly the same reason. The old
// table is dropped rather than migrated because nothing has ever been marked in
// production — verified against the live store before writing this, rather than
// assumed from the feature's age.
const SCHEMA_V5: &str = r#"
DROP TABLE observation_artifact;

CREATE TABLE observation_artifact_event (
    id              INTEGER PRIMARY KEY,
    observation_id  INTEGER NOT NULL REFERENCES observation(id),
    -- 'marked' or 'retracted'. A CHECK rather than a comment: an unrecognised
    -- action would make the derived state silently wrong, and the vocabulary
    -- fence in boundary_vocabulary.rs exists because that already happened once
    -- with boundary_kind.
    action          TEXT    NOT NULL CHECK (action IN ('marked', 'retracted')),
    reason          TEXT    NOT NULL,
    recorded_at_ms  INTEGER NOT NULL
);

-- The derivation reads the newest event per observation, so this index is the
-- one the exclusion query depends on.
CREATE INDEX artifact_event_by_observation
    ON observation_artifact_event (observation_id, id DESC);
"#;

const SCHEMA_V6: &str = r#"
-- Subscription list prices, keyed (provider_id, tier). A separate plane from
-- the model catalog, sharing this store's clock and era machinery.
--
-- WHY NOT THE `era` TABLE: `era.model_id` is NOT NULL, so a tier row would need
-- a sentinel, and a sentinel in a key column is where ambiguity starts. Worse,
-- plan rows keyed into the model space would surface as pseudo-models on
-- `catalog.get` for every existing consumer, to serve one that reads them
-- rarely and off any hot path.
CREATE TABLE plan_price_era (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,

    -- A models.dev slug, the same vocabulary as `era.provider_id`. NOT the
    -- naming a quota source uses for the same vendor: those differ (`codex`
    -- against `openai`, `claude` against `anthropic`), and insula publishes a
    -- separate `apiProvider` field carrying these slugs precisely because of
    -- that gap.
    provider_id       TEXT    NOT NULL,

    -- The provider's own tier string, UNNORMALISED.
    --
    -- Never canonicalised, because the same string names plans an order of
    -- magnitude apart across vendors: `pro` is a low consumer tier at one and a
    -- top tier at another. Any normalisation step is a place those could be
    -- brought together, and that error is invisible downstream — it produces a
    -- healthy-looking multiplier that is wrong by 10x.
    tier              TEXT    NOT NULL,

    -- NULL means "this tier was observed and no price is published for it",
    -- which is a POSITIVE claim rather than a gap. `refusal_reason` says which
    -- kind, and the CHECK below makes the incoherent combinations
    -- unrepresentable.
    minor_units       INTEGER,
    exponent          INTEGER,
    currency          TEXT,

    -- Stated rather than assumed: a price without its period is not a price.
    --
    -- NULLABLE, and in the money group below. A refusal row has no price and
    -- therefore no period, so NOT NULL here would force every refusal to carry
    -- an invented one — and a minted "month" is indistinguishable downstream
    -- from a period the source actually stated. Found by wiring the ingest up
    -- and watching the mapping quietly default it.
    period            TEXT,

    -- Always `asserted` here, and the CHECK says so rather than leaving it to
    -- be inferred. Every row in this plane arrives with a date the vendor
    -- stated and no fetch behind it, so an `observed` row would be a category
    -- error rather than a data error.
    boundary_kind     TEXT    NOT NULL CHECK (boundary_kind = 'asserted'),

    -- The VENDOR'S effective date.
    --
    -- There is deliberately NO column for when this row was committed, and that
    -- absence is load-bearing: it makes a price recorded late indistinguishable
    -- from one recorded on time, so a backfilled reprice leaves no residue and
    -- every past window computes correctly the moment the row lands.
    --
    -- Adding a commit timestamp "for completeness" would destroy that property
    -- without looking like it changed anything.
    boundary_at_ms    INTEGER NOT NULL,

    -- Who sourced it and when they looked. From the first row, never
    -- retrofitted: the first ten rows are obviously true when written, which is
    -- exactly why the provenance never gets added later.
    established_by    TEXT    NOT NULL,
    established_at_ms INTEGER NOT NULL,

    -- Per ROW, never per file. A file-level date is bumped wholesale, so it
    -- goes stale as a unit and stops answering "when did anyone last look at
    -- THIS price" — the question that matters when one vendor reprices and the
    -- others do not.
    --
    -- This is a CEILING ON HOW LONG A WRONG VALUE MAY CIRCULATE, not a sampling
    -- rate. Nothing reveals a plan reprice: every other fact in this store has
    -- a fetch that would eventually contradict a stale value, and this one has
    -- the review and nothing else. The damage is retroactive, because every
    -- window in the stale period was priced against the wrong number.
    review_by_ms      INTEGER NOT NULL,

    -- The page the number came from, so a review is a click rather than a
    -- search.
    source_ref        TEXT    NOT NULL,

    refusal_reason    TEXT,

    -- A priced row carrying a refusal, and a refused row explaining nothing,
    -- are both things a careful writer would not produce and a careless one
    -- would. Stated as a constraint so they are unrepresentable rather than
    -- merely unwritten.
    CHECK ((minor_units IS NULL) = (refusal_reason IS NOT NULL)),

    -- A priced row needs all FOUR money parts or none: a value without its
    -- exponent, currency and period is a number, not an amount.
    CHECK (
        (minor_units IS NULL AND exponent IS NULL AND currency IS NULL AND period IS NULL)
        OR (minor_units IS NOT NULL AND exponent IS NOT NULL
            AND currency IS NOT NULL AND period IS NOT NULL)
    )
);

-- NOT UNIQUE, and that is the correction path rather than an oversight.
--
-- A unique key on (provider, tier, boundary_at) reads as "the same key twice at
-- one instant is a contradiction". It is not: correcting a mistyped price is
-- the same key at the same VENDOR instant with a different value, because the
-- vendor's effective date did not change — fusiform's reading of it did. A
-- unique index would make that correction unrepresentable and force either an
-- in-place UPDATE, which this store does not do, or a falsified boundary.
--
-- So supersession is by insertion order: the row in force at an instant is the
-- NEWEST id among those with boundary_at_ms <= T. Same shape as the era table,
-- where a correction is a new row rather than an edit.
--
-- The duplicate this index was meant to catch — the same cell written twice in
-- the curated file — is caught in the LOADER instead, where it is a mistake in
-- an authored artifact. The store records what it is told; the file is where a
-- contradiction is refused.
CREATE INDEX plan_price_era_key
    ON plan_price_era(provider_id, tier, boundary_at_ms);
"#;

// The history of fusiform's hand-curated model rows (`curated-models.json`):
// rows for models models.dev does not list.
//
// Those rows are compiled into the binary and served straight from the file on
// a current read. Without a stored history a point-in-time read had nothing to
// answer from, so a consumer pricing a past call at the call's instant could
// not price any call to a curated model. The file is applied on every boot and
// each change to a row's claim lands here as a new row.
//
// WHY NOT THE `era` TABLE: `era` holds what models.dev published, one fact per
// row, with observation windows. A curated row is fusiform's own claim about
// the whole row at once, with its own provenance, and mixing it into `era`
// would make curation look like an upstream observation in `catalog.history`
// and in every count `catalog.status` derives from eras.
const SCHEMA_V7: &str = r#"
CREATE TABLE curated_model_era (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    provider_id       TEXT    NOT NULL,
    model_id          TEXT    NOT NULL,

    -- When fusiform began serving this claim. A row's first claim is dated at
    -- its curation date (`established_at_ms`); every later one, including a
    -- tombstone, at the start of the build that carried it, because that is
    -- when fusiform began serving the new value. `established_at_ms` cannot
    -- date a later change: it records when the row was first curated or last
    -- re-read, not when a fact on it changed.
    boundary_at_ms    INTEGER NOT NULL,

    -- The row's whole claim: its facts as one JSON object in the served
    -- vocabulary, and the login methods allowed to read it as a JSON array.
    -- NULL in both for a tombstone.
    facts_json        TEXT,
    auth_methods_json TEXT,

    -- Provenance, served as the read's `curated` disclosure. Never compared
    -- when deciding whether a row changed: re-reading a page and re-dating the
    -- row confirms the claim, it does not change it.
    source_ref        TEXT    NOT NULL,
    established_by    TEXT,
    established_at_ms INTEGER NOT NULL,
    -- NULL for a tombstone, whose claim is about fusiform's own curation and
    -- cannot go stale.
    review_by_ms      INTEGER,

    -- Set only on a tombstone: the row is no longer served, because the file
    -- stopped carrying it or holds it.
    tombstone_reason  TEXT,

    -- A row is a claim (facts, login methods and a review date, no reason) or
    -- a tombstone (a reason and none of the three). Anything in between is a
    -- claim with a missing part, which nothing could serve correctly.
    CHECK ((facts_json IS NULL) = (tombstone_reason IS NOT NULL)),
    CHECK ((facts_json IS NULL) = (auth_methods_json IS NULL)),
    CHECK ((facts_json IS NULL) = (review_by_ms IS NULL))
) STRICT;

-- NOT UNIQUE, as for plan_price_era: when the clock at boot is behind the
-- newest stored boundary for a key, the next claim shares that boundary rather
-- than being dated before it, and the newest id among equal boundaries is the
-- one in force.
CREATE INDEX curated_model_era_key
    ON curated_model_era (provider_id, model_id, boundary_at_ms);
"#;

// The frozen document belongs only to this migration. Reopening an upgraded
// store never reapplies it, so a binary upgrade cannot replace operator writes.
const SCHEMA_V8: &str = concat!(
    r#"
CREATE TABLE quality_grade_era (
    id             INTEGER PRIMARY KEY,
    model          TEXT NOT NULL,
    elo            TEXT,
    eq             TEXT,
    withdrawn      INTEGER NOT NULL CHECK (withdrawn IN (0, 1)),
    graded_by      TEXT NOT NULL,
    reason         TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    CHECK ((withdrawn = 1 AND elo IS NULL AND eq IS NULL)
        OR (withdrawn = 0 AND elo IS NOT NULL AND eq IS NOT NULL))
) STRICT;
CREATE INDEX quality_grade_era_key ON quality_grade_era(model, id);
WITH doc(body) AS (VALUES ('"#,
    include_str!("quality-v8.json"),
    r#"'))
INSERT INTO quality_grade_era (model, elo, eq, withdrawn, graded_by, reason, recorded_at_ms)
SELECT value ->> 'model', value -> 'elo', value -> 'eq', 0, 'operator',
       'One-time import of quality-scores.json', body ->> 'graded_at_ms'
FROM doc, json_each(body, '$.rows');
"#
);

// Overrides are fusiform's claims, not observations of models.dev. Keep their
// history separate so catalog.history still describes upstream observations.
const SCHEMA_V9: &str = r#"
CREATE TABLE fact_override_era (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    provider_id       TEXT NOT NULL,
    model_id          TEXT NOT NULL,
    fact_key          TEXT NOT NULL,
    -- First claim: curation date. Later claims and withdrawals: boot date,
    -- clamped to the newest boundary, exactly as for curated_model_era.
    boundary_at_ms    INTEGER NOT NULL,
    value_json        TEXT,
    -- SQL NULL represents replaces:null; the fact key determines whether that
    -- requires an absent fact or a stored null (model.status).
    replaces_json     TEXT,
    reason            TEXT,
    source_ref        TEXT NOT NULL,
    quote             TEXT,
    notes             TEXT,
    established_by    TEXT NOT NULL,
    established_at_ms INTEGER NOT NULL,
    review_by_ms      INTEGER,
    tombstone_reason  TEXT,
    CHECK ((value_json IS NULL) = (tombstone_reason IS NOT NULL)),
    CHECK ((value_json IS NULL) = (reason IS NULL)),
    CHECK ((value_json IS NULL) = (quote IS NULL)),
    CHECK ((value_json IS NULL) = (review_by_ms IS NULL)),
    CHECK (value_json IS NOT NULL OR (replaces_json IS NULL AND notes IS NULL))
) STRICT;

-- Equal boundaries are possible with a clock behind the record; newest id wins.
CREATE INDEX fact_override_era_key
    ON fact_override_era (provider_id, model_id, fact_key, boundary_at_ms);
"#;

// Rebuild only the grade table to strengthen its CHECK without touching the
// imported decimal tokens, row ids, or the append-only history ordering.
const SCHEMA_V10: &str = r#"
CREATE TABLE quality_grade_era_v10 (
    id             INTEGER PRIMARY KEY,
    model          TEXT NOT NULL,
    elo            TEXT,
    eq             TEXT,
    withdrawn      INTEGER NOT NULL CHECK (withdrawn IN (0, 1)),
    graded_by      TEXT NOT NULL,
    reason         TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    grade          TEXT,
    CHECK ((withdrawn = 1 AND elo IS NULL AND eq IS NULL AND grade IS NULL)
        OR (withdrawn = 0 AND elo IS NOT NULL AND eq IS NOT NULL AND grade IS NULL)
        OR (withdrawn = 0 AND elo IS NULL AND eq IS NULL AND grade IS NOT NULL))
) STRICT;
INSERT INTO quality_grade_era_v10 (id, model, elo, eq, withdrawn, graded_by, reason, recorded_at_ms)
SELECT id, model, elo, eq, withdrawn, graded_by, reason, recorded_at_ms FROM quality_grade_era;
DROP TABLE quality_grade_era;
ALTER TABLE quality_grade_era_v10 RENAME TO quality_grade_era;
CREATE INDEX quality_grade_era_key ON quality_grade_era(model, id);
"#;

// Import the operator's decommissioned model ids (decommissioned-v11.json) once,
// at migration time, so reopening the store never overwrites a later mark or
// restore the operator set with the live tools.
const SCHEMA_V11: &str = concat!(
    r#"
CREATE TABLE model_mark_era (
    id             INTEGER PRIMARY KEY,
    model          TEXT NOT NULL,
    decommissioned INTEGER NOT NULL CHECK (decommissioned IN (0, 1)),
    marked_by      TEXT NOT NULL,
    reason         TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX model_mark_era_key ON model_mark_era(model, id);
WITH doc(body) AS (VALUES ('"#,
    include_str!("decommissioned-v11.json"),
    r#"'))
INSERT INTO model_mark_era (model, decommissioned, marked_by, reason, recorded_at_ms)
SELECT value, 1, 'operator',
       'One-time import of the operator''s grades sheet, DECOMISSIONED column',
       1794564000000
FROM doc, json_each(body, '$.ids');
"#
);

// Freeze the first-served rules independently of the live compiled file.
// Establishment dates describe source review, not when these rules were served.
const SCHEMA_V12: &str = concat!(
    r#"
CREATE TABLE cache_lifetime_era (
    id             INTEGER PRIMARY KEY,
    provider_id    TEXT NOT NULL,
    model_id       TEXT NOT NULL,
    boundary_at_ms INTEGER NOT NULL,
    rule_json      TEXT,
    recorded_at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX cache_lifetime_era_key
    ON cache_lifetime_era(provider_id, model_id, boundary_at_ms, id);
WITH doc(body) AS (VALUES ('"#,
    include_str!("cache-lifetimes-v12.json"),
    r#"'))
INSERT INTO cache_lifetime_era
    (provider_id, model_id, boundary_at_ms, rule_json, recorded_at_ms)
SELECT rule.value ->> 'provider_id', model.value,
       CASE WHEN rule.value ->> 'provider_id' = 'anthropic' AND model.value = 'claude-fable-5-2'
            THEN 1794341726000 ELSE 1794089713000 END,
       json_set(rule.value, '$.multipliers', json(COALESCE(rule.value -> 'multipliers', '{}'))),
       CAST(unixepoch('subsec') * 1000 AS INTEGER)
FROM doc, json_each(body, '$.rules') AS rule, json_each(rule.value, '$.model_ids') AS model;
"#
);

// A task grade compares engines doing the same task, independently of the
// catalog row's primary type. Preserve the original tokens and insertion ids.
const SCHEMA_V13: &str = r#"
CREATE TABLE quality_grade_era_v13 (
    id             INTEGER PRIMARY KEY,
    model          TEXT NOT NULL,
    elo            TEXT,
    eq             TEXT,
    withdrawn      INTEGER NOT NULL CHECK (withdrawn IN (0, 1)),
    graded_by      TEXT NOT NULL,
    reason         TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    grade          TEXT,
    kind           TEXT CHECK (kind IS NULL OR kind IN ('transcription', 'speech', 'image', 'video', 'search')),
    CHECK ((withdrawn = 1 AND elo IS NULL AND eq IS NULL AND grade IS NULL)
        OR (withdrawn = 0 AND elo IS NOT NULL AND eq IS NOT NULL AND grade IS NULL AND kind IS NULL)
        OR (withdrawn = 0 AND elo IS NULL AND eq IS NULL AND grade IS NOT NULL AND kind IS NOT NULL))
) STRICT;
INSERT INTO quality_grade_era_v13 (id, model, elo, eq, withdrawn, graded_by, reason, recorded_at_ms, grade)
SELECT id, model, elo, eq, withdrawn, graded_by, reason, recorded_at_ms, grade FROM quality_grade_era;
DROP TABLE quality_grade_era;
ALTER TABLE quality_grade_era_v13 RENAME TO quality_grade_era;
CREATE INDEX quality_grade_era_key ON quality_grade_era(model, kind, id);
"#;
