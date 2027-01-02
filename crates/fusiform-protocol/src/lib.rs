#![forbid(unsafe_code)]

//! Fusiform's served wire schema.
//!
//! These are the types a consumer compiles against to call `catalog.get`,
//! `catalog.history`, `catalog.status` and the rest of the tools in [`TOOLS`].
//! They are the contract; everything else in fusiform is implementation.
//!
//! # Why this crate exists, and why it holds nothing else
//!
//! The cross-repo payload rule this crate follows is that one definition is
//! consumed by both sides of a wire, and a module-owned published crate is the
//! house pattern for that — `subc-protocol` is the precedent, owned by the
//! daemon's repo and compiled against by every client — because a served schema
//! is a DECLARATION authored by the producer. Producer ownership makes drift
//! unauthorable: the schema and the crate move in one commit.
//!
//! It depends on serde and nothing else, and that is a contract rather than a
//! coincidence. A consumer's condition for depending on a module-owned crate
//! was that it must not drag in the module's internals — a client, a runtime, a
//! database driver — because then the location stops mattering and the coupling
//! is real. `deps.rs` asserts the tree stays this shape.
//!
//! # What is NOT here
//!
//! The domain types. `SourceId`, `Timestamp`, `FactKey`, `Amount` and the rest
//! live in `fusiform-core` and `fusiform-store`, and a consumer never needs
//! them: every field below is a `String`, an `i64`, a `BTreeMap` or a
//! `serde_json::Value`. That is not a simplification for the wire — it is what
//! the wire always was, and moving these types here only made it visible.

use std::collections::BTreeMap;

pub mod catalog_trust;
pub mod credit_billing;
pub mod money;
mod own_models;
pub use own_models::*;
pub mod refusal;

pub use catalog_trust::{
    catalog_trust_path, read_catalog_trust, CatalogTrust, CatalogTrustEvent, CatalogTrustFormat,
    CatalogTrustState, CatalogTrustStatus, CatalogUse, CatalogWithdrawnDetail, CATALOG_TRUST_PATH,
};

pub use credit_billing::{CreditRateKey, CreditUsage};
pub use refusal::{
    RefusalKind, CODE_BAD_REQUEST, CODE_CATALOG_CHANGED, CODE_CATALOG_WITHDRAWN, CODE_NO_COVERAGE,
    CODE_PROVIDER_REMOVED, CODE_REFUSED, CODE_UNAVAILABLE,
};

pub use money::{
    Amount, CurrencyCode, Floor, InvalidCurrencyCode, PolicyId, RateValue, UnitProvenance,
    UnpricedReason, NANO_EXPONENT,
};

use serde::{Deserialize, Serialize};

/// The tools fusiform serves.
///
/// # The dots are deliberate, and they cost the MCP surface
///
/// Every name here is `namespace.verb`. A census of the live catalogue on
/// 2026-09-19 found the consequence: the MCP gateway skips any tool whose
/// name is not `[A-Za-z0-9_-]+`, so ALL SEVEN are skipped and fusiform
/// contributes nothing to an MCP session while the catalogue advertises a
/// seven-tool surface.
///
/// That is correct for this module and stated here so nobody has to ask twice.
/// Every consumer reaches these over the subc route, programmatically:
/// `ck-models` for an operator, and three other modules for machines. None
/// is a head model choosing a tool from a list, which is the plane the gateway
/// serves.
///
/// The dots earn their place on the route: `catalog.*` and `plan.*` are two
/// planes with different authorities — one observed from upstream, one curated
/// by hand — and a consumer reading a tool name can see which it is asking. A
/// flat `catalog_get` would lose that for a surface none of them use.
///
/// WHAT WOULD CHANGE THIS: a head model needing to ask what a model costs.
/// Then the names become a wire break for four consumers, and the right shape
/// is probably an MCP-safe alias beside the route name rather than a rename —
/// so the planes stay legible where they are load-bearing.
///
/// Worth knowing that the skip is SILENT from here: it is an eprintln in the
/// gateway's stderr, and every test here passes because the tools ARE
/// dispatchable on the route. The advertised-but-unreachable class only shows
/// up in a census someone else runs.
pub const TOOL_GET: &str = "catalog.get";
pub const TOOL_HISTORY: &str = "catalog.history";
pub const TOOL_STATUS: &str = "catalog.status";
/// Record a correction to upstream observation history.
pub const TOOL_CORRECT: &str = "catalog.correct";
pub const TOOL_QUALITY_GRADE: &str = "quality.grade";
pub const TOOL_QUALITY_WITHDRAW: &str = "quality.withdraw";
pub const TOOL_QUALITY_GRADES: &str = "quality.grades";
pub const TOOL_QUALITY_DECOMMISSION: &str = "quality.decommission";
pub const TOOL_QUALITY_RESTORE: &str = "quality.restore";
pub const TOOL_QUALITY_MARKS: &str = "quality.marks";
pub const TOOL_OWN_SAVE: &str = "catalog.own_save";
pub const TOOL_OWN_REMOVE: &str = "catalog.own_remove";
pub const TOOL_RECOGNIZE: &str = "catalog.recognize";
pub const TOOL_QUALITY_WORKLOAD: &str = "quality.workload";

/// Every tool name, so a dispatch and a manifest cannot disagree about which
/// tools exist.
/// Record that a poll's eras describe fusiform changing its own representation
/// rather than the upstream changing its data.
///
/// An operator write, like [`TOOL_CORRECT`], and bounded the same way: one
/// named observation, previewed by default, no wildcard.
pub const TOOL_MARK_ARTIFACT: &str = "catalog.mark_artifact";

/// Take back a mark.
///
/// Separate from [`TOOL_MARK_ARTIFACT`] rather than a flag on it, because a
/// retraction is a different claim with a different reason, and a boolean would
/// let one be mistaken for the other in a call log.
pub const TOOL_RETRACT_ARTIFACT: &str = "catalog.retract_artifact";

/// What a subscription tier costs per month.
///
/// Its own tool rather than a field on `catalog.get`, and the reason is the
/// CONSUMER SET rather than the response shape: model rates are read per
/// request by routers on a hot path, while a plan price is read rarely by
/// whatever computes a subscription-versus-API multiplier. No caller wants
/// both in one response, so serving them together would grow every existing
/// consumer's payload to serve one that reads it occasionally — and hand all
/// of them a field they must learn to ignore, which is a field someone
/// eventually misreads in a way that looks like a reasonable interpretation
/// rather than a bug.
pub const TOOL_PLAN_PRICES: &str = "plan.prices";

/// The registered destination for Fusiform tool calls.
pub const MODULE_ID: &str = "fusiform";

pub const TOOLS: &[&str] = &[
    TOOL_GET,
    TOOL_HISTORY,
    TOOL_STATUS,
    TOOL_CORRECT,
    TOOL_MARK_ARTIFACT,
    TOOL_RETRACT_ARTIFACT,
    TOOL_PLAN_PRICES,
    TOOL_QUALITY_GRADE,
    TOOL_QUALITY_WITHDRAW,
    TOOL_QUALITY_GRADES,
    TOOL_QUALITY_DECOMMISSION,
    TOOL_QUALITY_RESTORE,
    TOOL_QUALITY_MARKS,
    TOOL_OWN_SAVE,
    TOOL_OWN_REMOVE,
    TOOL_RECOGNIZE,
    TOOL_QUALITY_WORKLOAD,
];

/// Ask what curated subscription prices fusiform holds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanPricesRequest {
    /// Narrow to one provider. Absent means every provider.
    ///
    /// A models.dev slug, the same vocabulary `catalog.get` uses — NOT the
    /// naming a quota source may use for the same vendor. Those differ, and a
    /// caller holding `codex` or `claude` has to map them first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
}

/// What one `(provider, tier)` costs, or why fusiform cannot say.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanPriceWire {
    pub provider_id: String,
    /// The catalog's provider name, omitted when none is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    /// The exact key for the provider's tier, independent of its display name.
    ///
    /// Never canonicalised, because the same string names plans an order of
    /// magnitude apart across vendors. Match it EXACTLY: a renamed tier may be
    /// a repriced plan, so falling back to a similar string would inherit a
    /// price that may no longer apply.
    pub tier: String,
    /// The vendor's plan name for this era, omitted when not curated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Absent when `refusal_reason` is set, and the two are exclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<PlanAmount>,
    /// Absent means not curated: unknown, never zero. A consumer needing one
    /// number takes `low`, the conservative end that undervalues the subscription.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_value: Option<QuotaValueWire>,
    /// Curated speed-tier entitlements. Absent means unknown, never no tiers.
    /// Standard is implicit; model rows say which models offer each tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tiers: Option<ServiceTiersWire>,
    /// Concurrent-request cap for this subscription. Absent means unknown,
    /// never unlimited and never zero. This is current curation, not history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<ConcurrencyWire>,
    /// The plan's billing basis in force at the read instant. Absent means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_basis: Option<ChargeBasis>,
    /// Why there is no price, when there is none.
    ///
    /// A POSITIVE claim rather than a gap. "Tier not observed" and "tier
    /// observed and unpriced" are different states and only the second is a
    /// completed job, so a consumer must not collapse this into absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_reason: Option<String>,
    /// When this price took effect, as best the source allows.
    pub boundary_at_ms: i64,
    /// Who established it and when they looked.
    pub established_by: String,
    pub established_at_ms: i64,
    /// When someone must look again.
    ///
    /// This plane has no fetch, so nothing can ever contradict a stale row —
    /// this date is its only liveness signal. A consumer computing a series
    /// across a period should treat rows past their review date as suspect
    /// rather than current.
    pub review_by_ms: i64,
    /// The page the figure came from.
    pub source_ref: String,
}

/// A subscription price: minor units, an exponent, a currency, a period.
///
/// Four parts or none. A value without its exponent and currency is a number
/// rather than an amount, and one without its period is not a price at all.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanAmount {
    pub minor_units: i64,
    pub exponent: i32,
    pub currency: String,
    pub period: String,
}

/// List-price USD of usage per USD of subscription capacity consumed.
///
/// A dated measurement or an operator-stated figure, never an estimate made by
/// fusiform. A refusal records that nobody has established the value.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuotaValueWire {
    Measured {
        low: QuotaDecimal,
        high: QuotaDecimal,
        basis: String,
        token_mix: String,
        established_by: String,
        source_ref: String,
        as_of_ms: i64,
        review_by_ms: i64,
    },
    NotEstablished {
        refusal_reason: String,
        review_by_ms: i64,
    },
}

/// An exact decimal: `units / 10^exponent` (57.4 is 574 with exponent 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaDecimal {
    pub units: i64,
    pub exponent: u32,
}

/// Plan-wide entitlements and usage multipliers. Both variants ignore unknown fields.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ServiceTiersWire {
    Established {
        tiers: Vec<ServiceTierWire>,
        source_ref: String,
        established_by: String,
        established_at_ms: i64,
        review_by_ms: i64,
    },
    NotEstablished {
        refusal_reason: String,
        review_by_ms: i64,
    },
}

/// A sourced concurrent-request cap, joined onto current plan reads only.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConcurrencyWire {
    /// Positive number of simultaneous requests, not a requests-per-time rate.
    pub limit: u64,
    pub scope: ConcurrencyScope,
    /// Model-key overrides of `limit`, valid only for `account_model` scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_model: Option<std::collections::BTreeMap<String, u64>>,
    pub source_ref: String,
    /// Verbatim first-party statement supporting the cap and its scope.
    pub quote: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
}

/// Whether requests across models share the account's cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyScope {
    /// All models together share one cap per account.
    Account,
    /// Each model has its own cap per account.
    AccountModel,
}

/// A service level matching the model row's `rate.<dim>.mode.<name>` suffix.
/// Standard is implicit: the usual speed and price, and always the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceTier {
    /// Faster replies at a higher price.
    Fast,
    /// The fastest replies at a higher price.
    Ultrafast,
    /// Pay more to go ahead of standard requests when the service is busy.
    Priority,
    /// Pay less; replies may take longer to start or finish.
    Flex,
    /// Pay less; the service may refuse the request or stop it mid-reply.
    Spot,
}

impl ServiceTier {
    pub const ALL: [Self; 5] = [
        Self::Fast,
        Self::Ultrafast,
        Self::Priority,
        Self::Flex,
        Self::Spot,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Ultrafast => "ultrafast",
            Self::Priority => "priority",
            Self::Flex => "flex",
            Self::Spot => "spot",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == name)
    }
}

/// A separate model id that can be pinned but is never selected automatically.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelVariantOfWire {
    /// The provider's base model id, if established.
    pub model_id: Option<String>,
    /// Levels in suffix order. Spot requests may be refused or interrupted.
    pub levels: Vec<ServiceTier>,
    /// The region where data is processed, if specified.
    pub region: Option<String>,
}

/// Exact rates relative to Standard, for included usage and purchased credits.
/// Unknown fields are ignored so later protocol additions can be read safely.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServiceTierWire {
    pub tier: ServiceTier,
    pub included_usage_rate: QuotaDecimal,
    /// Absent means the vendor states no purchased-credit rate, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_rate: Option<QuotaDecimal>,
}

/// One sourced speed-mode rate for a group of models on a subscription plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServiceTierModelWire {
    pub provider_id: String,
    /// The exact subscription plan key, as on the matching price row.
    pub tier: String,
    pub mode: ServiceTier,
    /// Nonempty list of provider-qualified catalog model ids.
    pub models: Vec<String>,
    pub included_usage_rate: QuotaDecimal,
    /// Absent means the vendor did not state a purchased-credit rate, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_rate: Option<QuotaDecimal>,
    pub source_ref: String,
    /// Verbatim first-party evidence for the rate and its scope.
    pub quote: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
}

/// The established model membership of one subscription quota pool.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuotaPoolWire {
    /// The models.dev provider id used by `plan.prices`.
    pub provider_id: String,
    /// The quota reader's exact, case-sensitive window id.
    pub pool_id: String,
    /// Nonempty list of provider-qualified catalog model ids. No entry for a
    /// pool means its membership is not established, not that it has no models.
    pub models: Vec<String>,
    pub source_ref: String,
    pub quote: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
}

/// The named price windows `rate.<role>.window.<name>` can carry, as a closed
/// set. A new name joins only with a version bump of this crate.
pub const TIME_WINDOW_NAMES: &[&str] = &["peak"];

/// An exact ratio. A window rate is the base rate times `numerator` divided by
/// `denominator`, with no rounding: a product that is not a whole number of
/// the base rate's minor units is not served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RatioWire {
    pub numerator: u64,
    pub denominator: u64,
}

/// One weekly interval of a time window.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimeWindowSpanWire {
    /// ISO weekdays in the window's timezone: Monday is 1, Sunday is 7.
    pub weekdays: Vec<u8>,
    /// Minute of the day the span starts, inclusive.
    pub start_minute: u16,
    /// Minute of the day the span ends, exclusive. Always after the start: a
    /// span never crosses midnight.
    pub end_minute: u16,
}

/// Whole days on which the window does not apply, such as public holidays.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimeWindowExceptionWire {
    /// First instant without the window, inclusive.
    pub from_ms: i64,
    /// First instant the window applies again, exclusive.
    pub until_ms: i64,
    pub note: String,
}

/// One dated definition of a provider's named price window. A row of the
/// provider serves `rate.<role>.window.<window>` beside each priced base rate:
/// the price of a request made inside the window. Outside it the base rate
/// applies.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimeWindowWire {
    /// The models.dev provider id whose rows the window prices.
    pub provider: String,
    /// The window name used in the rate key, from [`TIME_WINDOW_NAMES`].
    pub window: String,
    /// Model ids under `provider` the window covers. Absent means every row of
    /// the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    pub multiplier: RatioWire,
    /// The timezone of `spans`; `UTC` today.
    pub timezone: String,
    pub spans: Vec<TimeWindowSpanWire>,
    /// Sorted, non-overlapping instants without the window. Empty when the
    /// provider states no exceptions.
    #[serde(default)]
    pub exceptions: Vec<TimeWindowExceptionWire>,
    /// When this definition took effect.
    pub established_at_ms: i64,
    /// The next definition's start, exclusive. Absent if no later definition
    /// of the same provider and window has started at the read instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
    pub review_by_ms: i64,
    pub source_ref: String,
    /// Verbatim first-party evidence for the spans, ratio, exceptions and start.
    pub quote: String,
}

/// A billing-plane sign-in method. Unknown strings survive round-tripping so
/// adding a method cannot make older readers reject the whole response.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ChargeAuthMethod(pub String);

impl ChargeAuthMethod {
    pub const APIKEY: &str = "apikey";
    pub const CHATGPT: &str = "chatgpt";
    pub const OAUTH: &str = "oauth";
    pub const ANTIGRAVITY: &str = "antigravity";
    pub const GATEWAY: &str = "gateway";
}

/// The basis for billing usage. Readers must treat unknown strings as unknown,
/// not as either of the known bases.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ChargeBasis(pub String);

impl ChargeBasis {
    pub const METERED_API: &str = "metered_api";
    pub const SUBSCRIPTION_INCLUDED: &str = "subscription_included";
}

/// Evidence for a billing entry. For a charge-basis entry that follows from a
/// provider's list prices, this is models.dev's definition of its price field.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChargeBasisSource {
    #[serde(rename = "ref")]
    pub source_ref: String,
    pub quote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One dated value in a provider and sign-in method's charge-basis timeline.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChargeBasisWire {
    pub provider_id: String,
    pub auth_method: ChargeAuthMethod,
    pub basis: ChargeBasis,
    pub established_at_ms: i64,
    /// The entry's end, exclusive: the next entry's start, or the time from
    /// which the provider had no list price any more. Absent if neither had
    /// come at the read instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
    /// Absent on an entry that follows from list prices, which ends with them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_by_ms: Option<i64>,
    pub source: ChargeBasisSource,
}

/// One dated value in a plan's charge-basis timeline.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanChargeBasisWire {
    pub provider_id: String,
    /// The exact provider tier key used in the plan price row.
    pub tier: String,
    pub basis: ChargeBasis,
    pub established_at_ms: i64,
    /// The next entry's start, exclusive. Absent if it has not started yet at
    /// the read instant, or there is no next entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_by_ms: Option<i64>,
    pub source: ChargeBasisSource,
}

/// How bought credit or extra usage pays for calls on one sign-in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CreditBillingWire {
    pub provider_id: String,
    pub auth_method: ChargeAuthMethod,
    /// `list_price` means the ordinary rates served without a sign-in filter.
    pub basis: String,
    /// Base rate keys to use in place of other base rate keys.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub billed_as: std::collections::BTreeMap<String, String>,
    /// `base` means long prompts have no separate rate. Absent uses the list's rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub above_context: Option<String>,
    /// Rules the vendor has not stated. Amounts that rely on them are estimates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unstated: Vec<String>,
    pub established_at_ms: i64,
    /// The next entry's start, exclusive, even if it is in the future.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_by_ms: Option<i64>,
    pub source: ChargeBasisSource,
}

impl CreditBillingWire {
    pub const LIST_PRICE: &str = "list_price";
    pub const BASE: &str = "base";
    pub const ABOVE_CONTEXT: &str = "above_context";
}

/// Curated subscription prices, model-specific speed modes, quota pool memberships,
/// and billing timelines.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanPricesResponse {
    /// Trust period of this read; absent only on older producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_id: Option<String>,
    /// Every row in force, including refusals.
    pub prices: Vec<PlanPriceWire>,
    /// The instant this answer describes. Send it back as `at_ms` to repeat the
    /// read later.
    pub resolved_at_ms: i64,
    /// What the `tier` field names, stated so a consumer doesn't have to guess.
    ///
    /// `tier` is the vendor's own name for a subscription tier, as written on
    /// its pricing page, such as `pro_200` for OpenAI's "Pro 200". It is not the
    /// plan string a vendor's API reports for an account. Those are two
    /// different vocabularies, and they don't map one to one: OpenAI's API
    /// reports `pro` for an account on Pro 100, Pro 200 or Pro 500 alike. So
    /// matching an API string against this column finds nothing, or silently
    /// finds the wrong tier. Mapping an account to its tier is the consumer's
    /// job. Where an API string could name several tiers, such as OpenAI's
    /// `pro`, this plane serves a refusal row for it that names those tiers.
    pub tier_vocabulary: String,
    /// What this plane's prices are quoted on, stated rather than assumed.
    ///
    /// US list, monthly-billed, web subscription. An operator on an annual
    /// term, in another country, or subscribed through an app store pays
    /// something else, and this plane cannot see which — that is a fact about
    /// one account and belongs on the account's own record.
    pub unit_policy: String,
    /// Model membership of quota pools in force at `resolved_at_ms`.
    /// Omitted when no membership is established for this answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota_pools: Vec<QuotaPoolWire>,
    /// Model-specific rates in force at `resolved_at_ms`. For a named model,
    /// the entry grants the mode and replaces any plan-wide rate for it.
    /// Unnamed models keep the plan-wide rates, if known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_tier_models: Vec<ServiceTierModelWire>,
    /// All charge-basis entries through `resolved_at_ms`, even when prices are
    /// filtered by provider. Sorted by provider id, auth method, then start.
    /// A pair missing from this list has an unknown basis.
    #[serde(default)]
    pub charge_basis: Vec<ChargeBasisWire>,
    /// All plan charge-basis entries through `resolved_at_ms`, even when prices
    /// are filtered by provider. Sorted by provider id, tier, then start.
    /// A plan missing from this list has an unknown basis.
    #[serde(default)]
    pub plan_charge_basis: Vec<PlanChargeBasisWire>,
    /// The whole published bought-credit billing timeline, even when prices are
    /// filtered by provider or read at a date. Unlike `charge_basis`, this includes
    /// future starts: a scheduled start does not advance `rates_version`, so a
    /// cached reply must already carry it. Sorted by provider, sign-in, then start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credit_billing: Vec<CreditBillingWire>,
}

/// Take back a mark on one poll.
///
/// The mark stays in the log and a retraction event follows it, so an operator
/// asking why `last_changed_at` moved sees that a claim was made and withdrawn
/// rather than finding nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetractArtifactRequest {
    pub observation_id: i64,
    /// Why the mark is being withdrawn. Required for the same reason the mark
    /// requires one: a retraction with no reason is an unexplained change to
    /// what every consumer of `last_changed_at` reads.
    pub reason: String,
    #[serde(default = "crate::default_true")]
    pub dry_run: bool,
}

/// What retracting would do, or did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetractArtifactResponse {
    pub observation_id: i64,
    pub committed: bool,
    /// Whether a live mark existed to take back.
    ///
    /// Reported rather than folded into `committed`, so a caller can tell "I
    /// withdrew it" from "there was nothing there". Both are successful calls
    /// and only one of them changed anything.
    pub had_live_mark: bool,
}

/// Mark one poll as a representation change of fusiform's own making.
///
/// # Why this exists
///
/// On 2026-08-16 a serialization change wrote 17,455 eras with identical claims
/// on both sides. Nothing distinguishes them from real price movements in the
/// era table, so `last_changed_at` reports that instant for every priced fact
/// in the catalog — and a consumer calibrating on it reads the whole catalog as
/// freshly maintained, which hides abandoned rows rather than exposing them.
///
/// The mark is how an operator says which poll that was. It is an operator
/// action rather than something fusiform infers, because a mistaken mark
/// deletes real history from every derivation that honours it and is
/// unfalsifiable afterwards.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkArtifactRequest {
    /// The observation to mark. Named explicitly and never matched by pattern:
    /// ids are per-store, and a rule that selects several polls is a rule that
    /// eventually selects the wrong one.
    pub observation_id: i64,
    /// A pointer to the evidence, not a summary of it — a findings path, an
    /// incident record. An operator reading this later should meet the account
    /// rather than someone's recollection of it.
    pub reason: String,
    /// Preview unless explicitly false. Defaults to preview so an omitted flag
    /// cannot write.
    #[serde(default = "crate::default_true")]
    pub dry_run: bool,
}

/// What marking would do, or did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkArtifactResponse {
    pub observation_id: i64,
    pub committed: bool,
    /// Eras of this poll that RESTATE the claim already in force — the ones the
    /// mark would exclude.
    pub restating_eras: i64,
    /// Every era this poll wrote.
    ///
    /// Served beside `restating_eras` rather than as a ratio, so an operator
    /// sees the DIFFERENCE. On the 2026-08-16 poll it is 17,454 of 17,455: the
    /// one era that is not a restatement is a genuine upstream change that
    /// landed in the same tick, and it survives the mark. A single number would
    /// have hidden exactly the case that decided the design.
    pub total_eras: i64,
    /// The instant the poll was observed, so an operator can check the id names
    /// the poll they meant before committing.
    pub observed_at_ms: i64,
}

/// A `catalog.get` request.
///
/// Every field is optional with a stated default, so the empty object `{}` is a
/// valid request for the current catalog. That matters for an operator typing a
/// call by hand and for a consumer that wants everything.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogGetRequest {
    /// Which upstream to read. Defaults to `models.dev`, the only source today.
    ///
    /// Unknown fields are rejected by `deny_unknown_fields` above, and the
    /// source name is matched explicitly rather than parsed leniently. So a
    /// misspelled field or an unsupported source produces an error instead of a
    /// silently different answer.
    #[serde(default)]
    pub source: Option<String>,

    /// Resolve the catalog at this instant, in epoch milliseconds.
    ///
    /// Absent means now — and the response records which instant "now" resolved
    /// to. A read with this field can be repeated exactly. One without it can't,
    /// because aliases, inherited rates and billing planes have no recorded past.
    #[serde(default)]
    pub at_ms: Option<i64>,

    /// Only return facts whose key starts with one of these prefixes.
    ///
    /// Absent means every fact. Measured on a live 6,253-model document: the
    /// full fact set is 3.0 MB of JSON, the capability plane 0.64 MB, rates
    /// 1.55 MB.
    #[serde(default)]
    pub fact_prefixes: Option<Vec<String>>,

    /// Include models the catalog has recorded as retired.
    ///
    /// Defaults to false: a retired model is not part of "what models exist",
    /// and returning it by default would have every consumer write the same
    /// filter. An audit read asks for it.
    #[serde(default)]
    pub include_retired: bool,

    /// Return only this model. `provider_id` must accompany it.
    #[serde(default)]
    pub model_id: Option<String>,

    /// Return only models from this provider.
    #[serde(default)]
    pub provider_id: Option<String>,

    /// Read whole providers in ascending provider-id order, within a 3 MiB page.
    /// Requires no provider_id, model_id, or auth_method. If catalog_version
    /// changes between pages, the continuation is refused; discard the partial
    /// catalog and restart from page one. Keep all filters unchanged across
    /// pages. Explicit at_ms is allowed for historical reads; current reads
    /// must not switch to at_ms because that would omit serve-time derivations.
    #[serde(default)]
    pub paged: bool,

    /// Opaque snapshot cursor from next_page_token; omit on page one.
    /// Valid only with paged: true and without provider_id or model_id.
    #[serde(default)]
    pub page_token: Option<String>,

    /// Select this provider's billing plane: `apikey`, `chatgpt`, `oauth`,
    /// `antigravity`, or `gateway` (Anthropic only). Requires `provider_id` and
    /// is current-only (no `at_ms`). Gateway reads omit `wire.api`: the gateway
    /// address belongs to the credential, not the catalog.
    /// Absent means the ordinary catalog view, without plane rules or proxies.
    #[serde(default)]
    pub auth_method: Option<String>,
}

/// A `catalog.get` response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogGetResponse {
    pub source: String,
    /// Trust period of this read, repeated on every page; absent only on older producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_id: Option<String>,
    /// Continue with this opaque token and paged: true; absent on the last page
    /// and every unpaged read. Restart from page one if catalog_version changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
    /// The instant this snapshot resolves to, always concrete.
    ///
    /// # This is the field that tells a shrunken catalog from a historical one
    ///
    /// A response whose identity set is SMALLER than the one you hold has two
    /// causes, and they need opposite responses:
    ///
    /// - **You asked for the past.** `resolved_at_ms` is the instant you sent.
    ///   Fewer models is correct — models arrive daily, so any past instant has
    ///   fewer than now.
    /// - **Fusiform's store went backwards** (a restore from backup returns it to an
    ///   older generation). `resolved_at_ms` is approximately NOW, and the
    ///   missing models are missing from the current catalog.
    ///
    /// `catalog_version` cannot tell you which. It is `max(now_ms, current + 1)`
    /// — derived so a restore cannot rewind it — so after a restore the version
    /// goes UP while the content goes BACK, and a point-in-time read carries the
    /// current high version with an older identity set. Both cases present as
    /// "version rose, identities shrank".
    ///
    /// **So a completeness check must read this field, not just the version.**
    /// A consumer that refuses on a shrunken set without checking whether it
    /// asked for the past will refuse its own historical query; one that refuses
    /// without noticing `resolved_at_ms ≈ now` cannot tell a restore from a
    /// routine read, and a refusal that never installs is a refusal that never
    /// clears.
    ///
    /// Recorded because the field has carried this discriminator since the first
    /// response and nothing said so — I described the two cases as
    /// indistinguishable to a consumer, having compared the versions and not the
    /// rest of the response. Detectability is not detection: a property nobody
    /// is told to check is a property of the source, not of the system.
    pub resolved_at_ms: i64,
    /// The monotonic catalog version at the time of the read.
    /// Advances on a poll that writes, a committed correction, and committed
    /// quality judgments or withdrawals, never on previews or the one-time
    /// grade import. A correction invalidates outstanding page tokens even
    /// when it only changes a past window.
    ///
    /// Carried on a pull as well as a push, so a consumer can tell whether a
    /// read it just made is newer than the last push it applied without
    /// correlating two different surfaces.
    ///
    /// # This is the ONLY field safe to hold as a high-water mark
    ///
    /// It is monotonic ACROSS RESTORES, which no other number here is. The
    /// value is derived as `max(now_ms, current + 1)`, so a whole-database
    /// restore that rewinds the stored counter cannot rewind the next value
    /// issued — wall-clock time does not go backwards when a file is replaced.
    /// There are two exceptions after a restore: the clock was set back too, or
    /// the write that advances the version at start failed. Reads then carry the
    /// restored version until a later write advances it.
    /// Measured, not asserted: a restore rewound this from 9000 to 1000 and the
    /// next version issued was a current millisecond timestamp.
    ///
    /// Other numbers in these responses look like they could serve the same
    /// purpose and cannot. `era_count` rises monotonically in normal operation
    /// and is a plain row count, so a restore rewinds it to whatever the backup
    /// held; a consumer using it to detect change would see the catalog go
    /// backwards and then repeat values it had already processed. Same for
    /// `model_count`.
    ///
    /// The distinction is not visible in the payload — both are integers that
    /// only ever went up in every observation a consumer has made — which is
    /// why it is recorded here rather than left to be inferred.
    ///
    /// # NOT A SNAPSHOT IDENTIFIER
    ///
    /// This answers "has anything changed since I last looked". It does not
    /// answer "which catalog did I read", and a consumer that needs to REPLAY
    /// a past read — a routing decision reproduced against the catalog as it
    /// stood at decision time — must embed [`CatalogGetResponse::resolved_at_ms`]
    /// instead.
    ///
    /// The reason is that this field describes the store at READ time, not the
    /// snapshot resolved. Measured on the live module 2026-08-15: a read at
    /// `at_ms = 1786500000000` returned `resolved_at_ms` 1786500000000 and
    /// `catalog_version` 1786796896973 — today's watermark, on a response
    /// carrying values from three days earlier.
    ///
    /// So the round trip is `resolved_at_ms` out, `at_ms` back in:
    ///
    /// ```text
    /// decision time:  read catalog.get      -> record resolved_at_ms = T
    /// replay:         catalog.get {at_ms:T} -> the values in force at T
    /// ```
    ///
    /// The replay repeats the first read exactly only if that one was dated too.
    /// A current read also serves what has no recorded past, such as aliases,
    /// inherited rates and billing planes, and a dated read leaves those out.
    ///
    /// A replayed read may carry `uncertain` entries. Fusiform polls on a
    /// cadence, so an instant between two polls has a value that was in
    /// force at the last observation and may have changed before the next
    /// one. The bracket says which window is unobserved rather than
    /// pretending the instant was measured.
    ///
    /// # Auditing a consumer for this: look at WRITES, not reads
    ///
    /// This audit comes from a consumer that checked its own uses this way and
    /// found both correct. The
    /// misuse is invisible at the read site — every read of this field looks
    /// the same, and comparing two versions is the field's whole purpose. What
    /// distinguishes correct from broken is whether the value is PERSISTED and
    /// later treated as "the catalog we had".
    ///
    /// So the audit is: find every place the field is written down — a record,
    /// a ledger row, a decision log — and ask what reads it back. Comparison
    /// sites are fine by construction; storage sites are where the defect
    /// lives.
    ///
    /// That consumer's immunity turned out to be structural rather than careful,
    /// and the shape is worth knowing: it forbids `at_ms` on refresh requests
    /// outright, with a test asserting the request shape omits it. That guard
    /// exists for an unrelated reason — a historical read would resolve an
    /// identity set it no longer serves — and it happens to make this hazard
    /// unconstructible, because every read is current and the watermark
    /// therefore advances monotonically with read time. A request-shape
    /// prohibition can confer immunity to hazards its author never considered,
    /// which is only findable by checking where the field is read rather than
    /// reasoning from the design.
    pub catalog_version: i64,
    /// Model identity to fact map. The identity is `provider_id/model_id`, the
    /// pair that makes a model unique — measured, 6,253 model rows carry only
    /// 2,957 distinct ids.
    ///
    /// The inner key is a FACT KEY, from the closed set in [`SERVED_FACTS`].
    /// Read that before deciding what to do with a value: it records which
    /// facts can change a consumer's request bytes, which are advisory, and
    /// which fusiform deliberately never serves.
    pub models: BTreeMap<String, BTreeMap<String, serde_json::Value>>,

    /// Rows supplied by curation, not upstream observations. A read
    /// serves the curated claim in force at its instant, now or `at_ms`, from the
    /// history that signed releases bring. `auth_methods` is an allowlist: only these login methods may
    /// serve the row. The routing consumer must refuse a credential whose login
    /// method is not listed. Upstream and alias rows can instead carry a
    /// `login_methods` disclosure. Omitted when empty; an upstream row
    /// present at the same instant always wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub curated: Vec<CuratedModelWire>,

    /// Sourced login allowlists on current upstream and alias rows, not model
    /// fact history. Members have the same shape and allowlist meaning as
    /// `curated`. An alias never inherits its target's allowlist. Unlisted
    /// rows carry no established login claim, rather than an implied denial
    /// or permission.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub login_methods: Vec<LoginMethodsWire>,

    /// Operator judgments for routing selection, not upstream observations or
    /// request bytes. Present once only when this response serves quality facts;
    /// point-in-time reads resolve judgments as of the requested instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_scores: Option<QualityScoresWire>,
    /// Local judgments that replace published values on this computer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<LocalOverrideWire>,

    /// Facts this read withheld because their record is known bad.
    ///
    /// Omitted from the wire when empty, which is the ordinary case, so this
    /// costs nothing until it matters.
    ///
    /// A withheld fact is absent from `models`, and without this list that
    /// absence is indistinguishable from a fact the upstream never published.
    /// A consumer pricing a model would read "no rate" and could not tell it
    /// from "the rate we recorded is wrong" — the second demands a different
    /// action and is the one that costs money.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<WithheldFactWire>,
    /// Models this request EXCLUDED because they are retired, named rather than
    /// silently dropped.
    ///
    /// # The defect this closes
    ///
    /// `include_retired` defaults to false, so a retired model was simply
    /// missing from the reply — and missing is indistinguishable from "my fact
    /// filter matched nothing" or "I asked for the wrong thing". A consumer
    /// polling for presence therefore kept its own row marked present forever,
    /// because a model that stops appearing looks exactly like one the filter
    /// never reached.
    ///
    /// That happened, and it was silent for an unknown period: a router
    /// held a withdrawn model on its roster while another reader honouring the
    /// tombstone refused every request against it. Seven of 295 rows flipped on
    /// the first corrected poll.
    ///
    /// # Why naming them rather than changing the default
    ///
    /// A consumer asking what models exist reasonably means PRESENT ones, so
    /// including retirements by default would surprise every caller to fix one.
    /// This is the same answer [`Self::withheld`] gives for a corrected fact:
    /// the value stays out of `models`, and the response says so, so absence
    /// carries a reason instead of being inferred.
    ///
    /// # Scope: NAMED READS ONLY, and that is a measurement not a shortcut
    ///
    /// Populated when the request names a `provider_id` and `model_id`. A bulk
    /// read leaves it empty even though retirements were filtered.
    ///
    /// The store holds 805 retired models against 7,852 present, and retirement
    /// is permanent in an append-only history, so the list only grows. Attaching
    /// it to every catalog read would ship hundreds of ancient retirements to
    /// callers who asked about none of them — noise that makes the field worth
    /// ignoring, which is how a signal dies.
    ///
    /// A bulk caller is not asking "is THIS model gone"; they are asking what
    /// exists, and the thing they actually need is the DIFF against what they
    /// held before. Only they have that. `include_retired: true` is the
    /// mechanism when they want the retirements themselves.
    ///
    /// A named read is the case where silence genuinely misleads: the caller
    /// said which model, and an empty `models` answers that question with the
    /// same shape as "your fact filter matched nothing".
    ///
    /// Empty on a request that asked for retired models, because nothing was
    /// excluded then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired: Vec<RetiredModelWire>,

    /// Facts whose value is included but may already have been superseded at
    /// the read instant.
    ///
    /// **Always empty for a read of the current catalog**, so a consumer
    /// tracking today's models never sees this. It appears on historical reads,
    /// where the recorded value sits inside a later era's observation window —
    /// fusiform confirmed the value at `superseded_after`, saw it changed at
    /// `superseded_by`, and did not look in between.
    ///
    /// Distinct from `withheld` in the direction that matters: the value IS in
    /// `models`. This qualifies an answer rather than refusing one, because
    /// fusiform knows something about the instant and dropping the value would
    /// discard information it holds. A caller can act on a qualified answer and
    /// cannot act on a refusal.
    ///
    /// What to do with it depends on the width. At the normal 30-minute cadence
    /// the bracket is 30 minutes and most consumers will ignore it. A bracket of
    /// days means nobody looked for days, and a ledger repricing usage inside it
    /// is repricing against a value that may not have been in force.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncertain: Vec<UncertainFactWire>,
    /// Entries in `models` served under an ALIAS id with another row's facts.
    ///
    /// # What an alias is, and what it is not
    ///
    /// Some routes expose a model under their own id — a Google Code Assist
    /// plugin serves `google/gemini-3.8-flash` as
    /// `google/antigravity-gemini-3.8-flash` — and models.dev has no row for
    /// that id. An alias is an AUTHORED identity claim: a curated row in
    /// fusiform's source saying "this id is that model", naming the target
    /// exactly and citing where the claim was read. It is never inferred from
    /// the names.
    ///
    /// - **Current reads only.** A point-in-time read never aliases: fusiform
    ///   never observed the alias id, so it has no past to report.
    /// - **Rates through an alias are the TARGET's API list price, not the
    ///   route's cost.** Every rate on an aliased entry carries
    ///   `inherited_from` with `basis: "alias"` and the target's `model_id`.
    ///   The route may be a subscription plane whose marginal cost is zero.
    /// - **A real row always wins.** If the upstream ever publishes the alias
    ///   id itself, that row is served and the alias is not applied.
    ///
    /// Every other disclosure on the response (`uncertain`, `withheld`)
    /// about the facts an alias served names the TARGET's
    /// identity, because that is the row the facts came from.
    ///
    /// Omitted when empty, which is every read that touched no alias.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliased: Vec<AliasedModelWire>,

    /// Sourced lab identities supplied only where upstream has no canonical id.
    /// Current reads only; omitted when the identity fact is filtered out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub canonical_links: Vec<CanonicalLinkWire>,

    /// Sourced separately named servings of the same model at a speed tier.
    /// Current reads only; omitted when no speed-twin fact survives filtering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speed_twins: Vec<SpeedTwinWire>,

    /// Current-only endpoint corrections and intentional endpoint withholding.
    /// Omitted when no requested wire field was corrected or withheld.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wire_corrections: Vec<WireCorrectionWire>,

    /// Facts whose served value is a sourced curated value, not the upstream's.
    ///
    /// Current and point-in-time reads use the recorded override era in force. A replacement applies only while upstream
    /// at that instant equals `replaces`; an addition only while upstream lacks
    /// the fact. Otherwise upstream wins and no entry appears. One entry per
    /// served `models` entry carrying an overridden value, including an alias
    /// entry serving the overridden row. Omitted when empty, and when the fact
    /// is filtered out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fact_overrides: Vec<FactOverrideWire>,

    /// The billing plane selected by `auth_method`. Absent on ordinary reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plane: Option<PlaneWire>,

    /// Curated billing rules applied to facts that survive this read's filter.
    /// Empty on ordinary reads and when no surviving fact was set by a rule.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub billing_rules: Vec<BillingRuleWire>,

    /// Definitions of the price windows behind `rate.<role>.window.<name>`:
    /// every dated definition in force at or before the read instant that
    /// prices a window rate served in this response, oldest first per provider
    /// and window. Each page carries the definitions of its own rows. Omitted
    /// when no window rate is served, including on `quota_proxy` plane reads,
    /// which serve none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub time_windows: Vec<TimeWindowWire>,
}

/// The provider and access method whose billing view this response serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaneWire {
    pub provider_id: String,
    pub auth_method: String,
    /// `upstream` for ordinary API rows, or `quota_proxy` for API list prices
    /// used as reference data on a subscription plane, not as amounts billed.
    pub kind: String,
    /// Where the curated plane's billing claim was established. Absent for an
    /// undeclared `apikey` plane, which serves the upstream itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    /// Review deadline in epoch milliseconds; absent on an undeclared API plane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_by_ms: Option<i64>,
}

/// One `(model, fact_key)` set by a curated billing rule at serve time.
/// These claims are never written into the upstream's era history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingRuleWire {
    /// `provider_id/model_id`, matching the identity in `models` and `withheld`.
    pub model: String,
    /// The full rate key, including any context-tier suffix.
    pub fact_key: String,
    /// The state actually served: `billed_as`, `stated_zero`, or
    /// `not_established` when the rule cannot establish a rate.
    pub state: String,
    /// The target class when the rule names one. Still present when a billed-as
    /// rule falls back to `not_established` because its target is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_class: Option<String>,
    pub source_ref: String,
    pub established_by: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
}

/// One entry in `models` whose facts are another row's, served under a curated
/// alias id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasedModelWire {
    /// `provider_id/model_id` of the ALIAS, the key the entry sits under in
    /// `models`.
    pub model: String,
    /// The provider of the row whose facts are served.
    pub target_provider_id: String,
    /// The model id of the row whose facts are served. `catalog.history`
    /// questions about this entry belong to this row.
    pub target_model_id: String,
    /// Where the identity claim was read: the file and pinned revision that
    /// routes the alias id to the target's backend model.
    pub source_ref: String,
}

/// A fact whose recorded value at the read instant may already have ended.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UncertainFactWire {
    pub provider_id: String,
    pub model_id: String,
    pub fact_key: String,
    /// The last instant fusiform confirmed this value.
    pub superseded_after_ms: i64,
    /// The instant fusiform observed it had changed.
    ///
    /// The change happened somewhere in `(superseded_after_ms,
    /// superseded_by_ms]`. Both ends are real observation instants rather than
    /// estimates, so the bracket is arithmetic a consumer can act on.
    pub superseded_by_ms: i64,
}

/// The commit this binary was built from, or `"unknown"`.
///
/// # Why a version number is not enough
///
/// `CARGO_PKG_VERSION` answers "is this fusiform" and never "which fusiform".
/// It has not moved in this project's lifetime, and the deploy ladder's other
/// identity — LC_UUID — is PATH-DEPENDENT: the same commit built in the main
/// tree and in a git worktree produces different UUIDs (measured 2026-08-12).
/// LC_UUID proves two FILES match, which is what a placement
/// needs, and cannot name a commit, which is what an incident needs.
///
/// This gap was not hypothetical here. Fusiform ran for several hours on a
/// binary nine code commits behind the tree, and what exposed it was noticing
/// that health metrics lacked counters added since — not any identity probe,
/// because none of them could answer the question.
///
/// Read from the environment at compile time rather than from a `build.rs`
/// shelling out to git: a build script reading HEAD reruns on every commit and
/// rebuilds the crate graph behind it. `scripts/release-build.sh` sets
/// `CK_BUILD_REV`; an ordinary `cargo build` leaves it unset and gets
/// `"unknown"`, which is the honest answer — a dev build IS of unknown
/// provenance, and stamping a possibly-dirty tree's HEAD would assert
/// otherwise.
///
/// The convention is adopted from a sibling module that runs under the same
/// daemon.
///
/// # It names WHOEVER built this crate, not fusiform
///
/// `option_env!` reads the environment of the build that compiled THIS crate.
/// For fusiform's own binaries that is fusiform's release build, which is the
/// intent. For a consumer who compiles `fusiform-protocol` into their binary,
/// it is THEIR build — so this constant would report their rev under a name
/// that reads like fusiform's.
///
/// That is the same definition-site hazard that put the wire crate's version on
/// both binaries an hour ago, surviving in a second place because a constant
/// looks less like a call than a macro does. Verified rather than assumed:
/// cargo does re-track the variable, so `CK_BUILD_REV=AAAA` then `=BBBB` with
/// no source change produces two different binaries.
///
/// So a consumer must not read this as "which fusiform served me". The rev of
/// the module that answered a request is not available from a type a consumer
/// compiled themselves; it comes from `ck-fusiform --version` on the running
/// binary, or from the module's own report. This constant is honest only about
/// the build it is compiled into.
pub const BUILD_REV: &str = match option_env!("CK_BUILD_REV") {
    Some(rev) => rev,
    None => "unknown",
};

/// The version line both fusiform binaries print.
///
/// One function so the daemon and the CLI cannot drift into two spellings of
/// the same identity — a forensic comparing them would have to know which
/// format each used.
///
/// The caller passes its OWN version. The first draft of this called
/// `env!("CARGO_PKG_VERSION")` here, which expands at the DEFINITION site, so
/// both binaries reported the wire crate's version as their own — a correct
/// number in the wrong role, and the more confusing kind of wrong because it
/// moves and looks plausible.
///
/// Both numbers are printed, because they answer different questions. The
/// binary version says which build; the schema version says what a consumer
/// can expect on the wire, and that is the one a consumer's compatibility
/// question is actually about.
pub fn version_line(binary: &str, binary_version: &str) -> String {
    format!(
        "{binary} {binary_version} ({BUILD_REV}) schema {}",
        env!("CARGO_PKG_VERSION")
    )
}

/// Every fact fusiform serves, and what a consumer may do with it.
///
/// # Why this is in the wire crate rather than in fusiform's documentation
///
/// The set of served facts is checkable from the payload — a consumer can
/// enumerate the keys. What is NOT checkable from the payload is which of them
/// may change the bytes a consumer sends to a provider, and that distinction
/// decides whether a wrong value is a cosmetic defect or a silent behaviour
/// change.
///
/// It lived in fusiform's charter and in one conversation with the consumer who
/// named the three byte-affecting fields. Neither is reachable from the artifact
/// a consumer compiles against, which makes it a relationship recorded nowhere a
/// check can see — the failure mode isolated with a consumer on 2026-08-12, where
/// every available verification confirms the shapes and none can find the error,
/// because what is missing is not a wrong value but an unrecorded meaning.
///
/// # The classes
///
/// **Byte-affecting.** A consumer legitimately renders these into a request, so
/// a wrong value changes what goes on the wire to a provider with nothing
/// failing. A consumer that renders requests from this catalog named these from
/// its own source: `limits.context` drives transform pressure, `limits.output`
/// is rendered as a request parameter, and `capability.reasoning` gates its
/// reasoning policy — a false value strips
/// thinking blocks and the model simply stops reasoning, silently.
///
/// **Money.** Rates price real usage. Absent, zero and unknown are three
/// distinct states here and must not be collapsed: an unpriced fact is a
/// refusal to state a rate, not a rate of zero.
///
/// **Advisory.** Descriptive. A consumer may display or filter on these; a
/// wrong value is visible rather than silent.
///
/// # The classes are not symmetrically evidenced, and the difference matters
///
/// `ByteAffecting` is a fact about a CONSUMER'S RENDERER, not about the value.
/// The three entries carrying it are there because a consumer read them out of
/// its own source and said so. Nothing in fusiform can verify or refute that, and
/// nothing in fusiform can discover a fourth.
///
/// So `Advisory` here means "no consumer has told fusiform this reaches their
/// wire" — not "fusiform has established that it does not". The two read
/// identically in this table and are very different claims.
///
/// **If you consume this catalog and render a field marked `Advisory` into a
/// provider request, that entry is wrong and fusiform cannot find out any other
/// way.** Say so; it will be reclassified and the class carries your
/// attribution.
///
/// That instruction has already worked in the other direction: `limit.output`
/// was `ByteAffecting` on my belief that a consumer rendered it as a request
/// parameter, until that consumer enumerated its render path and found zero
/// reads of it. A wrong classification is not always over-cautious.
///
/// # `null` means UNKNOWN, and coercing it to `false` is the failure this
/// distinction exists to prevent
///
/// A capability served as `null` means the upstream published no flag.
/// Fusiform types these `Option<bool>` deliberately: manufacturing `false` from
/// silence is a positive claim about a model, made from an absence of
/// information.
///
/// The hazard is measured rather than hypothetical. One consumer's parse reads
/// `entry.get(k).and_then(Value::as_bool).unwrap_or(false)`, and `as_bool()`
/// returns `None` on a JSON null — so absent, explicitly false, and null all
/// collapse to `false`, which routes a model to `ReasoningPolicy::None` and
/// strips thinking blocks from a model that supports them. Nothing fails.
///
/// **That parse is no longer on that consumer's serving path.** It reads its
/// VENDORED snapshot, which its catalog cutover took off the path entirely. The
/// runtime index now treats an absent key as a TYPED ERROR rather than a
/// default: `Some(Bool)` is known, `Some(Null)` is Unknown, absent fails the
/// whole catalog load. Fail-closed where the vendored path was fail-quiet.
///
/// # What this correction cost, and the rule it earned
///
/// This comment previously said the defect was "dormant only because models.dev
/// happens to publish the reasoning key for every model today; they pinned a
/// test that fails if a refresh ever lands one without it."
///
/// Every clause was true. The upstream does publish it — re-measured
/// 2026-08-13, 6,292 models, zero missing. The test exists and is
/// non-vacuous. **And it guards a road nobody drives anymore.** Nobody edited
/// the test, nobody edited the snapshot: A CUTOVER RETIRED A TRIPWIRE WITHOUT
/// TOUCHING IT, so the claim became IRRELEVANT rather than false.
///
/// A claim citing another system's code usually degrades loudly, because they
/// would notice editing it. This one degraded silently because the code stayed
/// exactly as true as ever and simply stopped being on the path. So checking
/// "is this about code or about data" is not enough — the third question is
/// **is the code it cites still on the path the data takes today**, which only
/// somebody who remembers the cutover can answer.
///
/// The rule survives the correction: **a consumer must carry unknown through to
/// the point that decides what to do about it, rather than resolving it at the
/// parse boundary where the only available default is a guess.** That
/// consumer's runtime index now does exactly that.
///
/// The three collapsed cases are not one defect with three inputs, and the
/// difference decides what a fix has to do:
///
/// | input | result | verdict |
/// |---|---|---|
/// | key absent | `false` | a default, defensible |
/// | key `false` | `false` | correct |
/// | key `null` | `false` | **a producer's deliberate uncertainty overwritten with a confident claim** |
///
/// Only the third has someone upstream doing work specifically to prevent it.
/// That is why the fix is not "handle null" but "carry unknown to the point
/// that can decide" — a parse-level default cannot know whether a missing flag
/// should mean no-reasoning or refuse-to-serve, and should not pretend to.
///
/// Fusiform emits `null` for BOTH an absent key and an explicit null, since
/// both spell "the upstream said nothing". Pinned by
/// `an_absent_capability_and_an_explicit_null_are_both_unknown`. Note the
/// contrast with the modality lists, where an absent block and an empty list
/// are DIFFERENT claims: `[]` states the model accepts no modality at all,
/// which is a positive assertion manufactured from silence.
///
/// # Limits: a published ZERO also arrives as `null`, and that is deliberate
///
/// `limit.context` and `limit.output` collapse an upstream zero into `null`
/// alongside an absent key. **A consumer cannot distinguish "the upstream
/// published 0" from "the upstream published nothing"**, and should not try:
/// no model accepts zero tokens, so a published zero is the upstream's spelling
/// of "not stated" rather than a capacity.
///
/// Per FIELD rather than per model. Measured 2026-08-11: 90 models mix real and
/// zero limits — `alibaba-token-plan/qwen-image-2.0` publishes an 8,192 context
/// limit beside a zero output cap, and a row-level rule would discard the real
/// one.
///
/// This is stated here because it is invisible from the wire and unrecoverable
/// downstream. A consumer fixing its own zero-versus-absent handling cannot get
/// the distinction back, because it was collapsed before the response was
/// built. Measured example: `privatemode-ai/whisper-large-v3` published
/// `context: 0` and was corrected to `448` on 2026-08-13 — during that window
/// fusiform served `null`, and "the upstream said zero" was not reconstructible.
///
/// If a consumer needs the distinction — for a drift alarm, or to catch an
/// upstream regression — it is a wire change to request, not a value to infer.
/// Fusiform will not emit a bare `0` and leave every consumer to decide what it
/// means, since that is the shape that produces absorbing-default defects.
///
/// # An absent rate is a fact about PUBLICATION, never about the world
///
/// A model with no `rate.*` fact means the upstream published no price for it.
/// It does not mean the model is free, cheap, or unmetered, and a consumer must
/// not key a pricing decision on the absence.
///
/// The failure is not hypothetical and it is not slow. A consumer keyed "this
/// plane is zero marginal cost" on "the price is missing", which held while
/// those rows were unpriced. On 2026-09-15 at 02:29Z the upstream began
/// publishing that provider's own list prices — 22 of 24 rows in one poll — and
/// the rule stopped firing. The same model went from the cheapest plane to the
/// most expensive, a 100x move in effective price, and an identical selection
/// run picked a different model the next morning.
///
/// NOTHING ABOUT THE WORLD CHANGED AT 02:29Z. The operator's plan was the same,
/// the provider's terms were the same; only what the upstream chose to PRINT
/// changed. Keying on absence had made the upstream's publishing behaviour
/// load-bearing for routing, and publishing behaviour moves independently of
/// everything a consumer cares about.
///
/// So: absence is a statement about the record, and it is the only thing
/// fusiform can honestly say. Whether a published list price applies to a
/// particular route — a subscription plane, a flat-rate plan, a negotiated
/// contract — is knowledge the consumer holds and the catalog cannot. Fusiform
/// deliberately does not encode it: a catalog that guessed which of its
/// consumers held a flat-rate plan would be wrong for every other consumer.
///
/// # Connection claims are not transport policy
///
/// `wire.npm`, `wire.api` and `wire.shape` carry published connection claims.
/// `wire.family` verifies the request protocol on current reads; consumers own
/// runner support and transport quirks. No header/body overrides are served.
pub const WORKLOADS: &[&str] = &["reason", "code", "synthesize", "lookup", "quick"];

pub const SERVED_FACTS: &[ServedFact] = &[
    ServedFact {
        key: "limit.output_is_default",
        class: FactClass::Advisory,
        note: "true when an own model has no supplied output limit; limit.output is min(context/4, 8192).",
    },
    ServedFact {
        key: "billing.costs_nothing",
        class: FactClass::Advisory,
        note: "true when the operator says an own provider costs nothing; its stated token rates are priced at zero.",
    },
    ServedFact {
        key: "billing.price_from",
        class: FactClass::Advisory,
        note: "{provider, model, confirmed: true} identifies the maker an own model's operator chose to price it; the rates are chargeable, not inherited estimates.",
    },
    ServedFact {
        key: "model.mode_of",
        class: FactClass::Advisory,
        note: "curated {model_id, mode} on a separately served model, with the level required. Routing pickers omit this row and select the service level on its base. Twin-id calls keep the twin's own prices. Current reads only.",
    },
    ServedFact {
        key: "model.variant_of",
        class: FactClass::Advisory,
        note: "curated {model_id, levels, region} for a Fireworks router not paired as a single level. The row is pin-only; never select it automatically. Spot in levels means the request may be refused or interrupted. A non-null region means data is processed there. Served on current and dated catalog reads, not in history.",
    },
    ServedFact {
        key: "route.mode_wire_ids",
        class: FactClass::ByteAffecting,
        note: "curated service-level-to-model-id object on a base row. Consumers send the chosen model id on the wire. Standard is the usual speed and price and the default; fast and ultrafast buy faster or fastest replies, priority buys a better place in the queue, flex costs less but may take longer to start or finish, and spot costs less but may refuse a request or stop it mid-reply. Current reads only.",
    },
    ServedFact {
        key: "route.mode_labels",
        class: FactClass::Advisory,
        note: "vendor display labels for curated service levels; the closed keys are fast, ultrafast, priority, flex, and spot. Current reads only.",
    },
    ServedFact {
        key: "quality.decommissioned",
        class: FactClass::Advisory,
        note: "operator routing veto: routing must never select a row carrying this fact. True only; absence means not decommissioned. Current and dated reads, disclosed in quality_scores.",
    },
    ServedFact {
        key: "quality.elo",
        class: FactClass::Advisory,
        note: "operator-assigned general quality score for routing selection, not request bytes; current and dated reads, disclosed in quality_scores.",
    },
    ServedFact {
        key: "quality.eq",
        class: FactClass::Advisory,
        note: "operator-assigned writing and judgment score for routing selection, not request bytes; current and dated reads, disclosed in quality_scores.",
    },
    ServedFact {
        key: "quality.graded_effort",
        class: FactClass::Advisory,
        note: "Effort used to measure the curated ELO and EQ; current and dated, quality_scores disclosure.",
    },
    ServedFact {
        key: "quality.elo.effort.<effort>",
        class: FactClass::Advisory,
        note: "Derived ELO at a listed effort other than the graded effort; current and dated, quality_scores disclosure.",
    },
    ServedFact {
        key: "quality.eq.effort.<effort>",
        class: FactClass::Advisory,
        note: "Derived EQ at a listed effort other than the graded effort; current and dated, quality_scores disclosure.",
    },
    ServedFact { key: "workload.reason.effort_default", class: FactClass::Advisory, note: "Curated default effort for reasoning." },
    ServedFact { key: "workload.reason.effort_minimum", class: FactClass::Advisory, note: "Routing threshold served on every row reached by the judgment. Run the lowest offered effort at or above it, or drop the row for this workload." },
    ServedFact { key: "workload.code.effort_default", class: FactClass::Advisory, note: "Curated default effort for coding." },
    ServedFact { key: "workload.code.effort_minimum", class: FactClass::Advisory, note: "Routing threshold served on every row reached by the judgment. Run the lowest offered effort at or above it, or drop the row for this workload." },
    ServedFact { key: "workload.synthesize.effort_default", class: FactClass::Advisory, note: "Curated default effort for synthesis." },
    ServedFact { key: "workload.synthesize.effort_minimum", class: FactClass::Advisory, note: "Routing threshold served on every row reached by the judgment. Run the lowest offered effort at or above it, or drop the row for this workload." },
    ServedFact { key: "workload.lookup.effort_default", class: FactClass::Advisory, note: "Curated default effort for lookups." },
    ServedFact { key: "workload.lookup.effort_minimum", class: FactClass::Advisory, note: "Routing threshold served on every row reached by the judgment. Run the lowest offered effort at or above it, or drop the row for this workload." },
    ServedFact { key: "workload.quick.effort_default", class: FactClass::Advisory, note: "Curated default effort for quick tasks." },
    ServedFact { key: "workload.quick.effort_minimum", class: FactClass::Advisory, note: "Routing threshold served on every row reached by the judgment. Run the lowest offered effort at or above it, or drop the row for this workload." },
    ServedFact { key: "workload.<name>.excluded", class: FactClass::Advisory, note: "Routing must not select this model for the named workload. True only; current and dated, disclosed in quality_scores." },
    ServedFact {
        key: "quality.grade.transcription",
        class: FactClass::Advisory,
        note: "operator-assigned transcription quality score, comparable only among transcription engines; higher is better. Current and dated reads, disclosed in quality_scores.",
    },
    ServedFact {
        key: "quality.grade.speech",
        class: FactClass::Advisory,
        note: "operator-assigned speech quality score, comparable only among speech engines; higher is better. Current and dated reads, disclosed in quality_scores.",
    },
    ServedFact {
        key: "quality.grade.image",
        class: FactClass::Advisory,
        note: "operator-assigned image quality score, comparable only among image engines; higher is better. Current and dated reads, disclosed in quality_scores.",
    },
    ServedFact {
        key: "quality.grade.video",
        class: FactClass::Advisory,
        note: "operator-assigned video quality score, comparable only among video engines; higher is better. Current and dated reads, disclosed in quality_scores.",
    },
    ServedFact {
        key: "quality.grade.search",
        class: FactClass::Advisory,
        note: "operator-assigned search quality score, comparable only among search engines; higher is better. Current and dated reads, disclosed in quality_scores.",
    },
    ServedFact {
        key: "quality.grade.decision",
        class: FactClass::Advisory,
        note: "operator-assigned decision quality score, comparable only among decision models; higher is better. Current and dated reads, disclosed in quality_scores.",
    },
    ServedFact {
        key: "model.name",
        class: FactClass::Advisory,
        note: "human display label, verbatim upstream or sourced curation. Absent when missing or empty; aliases use only their own sourced route label, never the target's name. Consumer display only.",
    },
    ServedFact {
        key: "model.lineage",
        class: FactClass::Advisory,
        note: "curated routing diversity and cost-fallback group; current published reads and linked own rows, never stored as a model claim. One of claude, gpt, gemini, grok, qwen, kimi, glm, deepseek, minimax, mistral, llama. Absence means unclassified, never the string other.",
    },
    ServedFact {
        key: "provider.name",
        class: FactClass::Advisory,
        note: "human display label of the row's provider, verbatim upstream, sourced curation, or the operator's name for an own provider. Absent when missing or empty. Consumer display only, not the model's creator.",
    },
    ServedFact {
        key: "route.reasoning_wire_ids",
        class: FactClass::ByteAffecting,
        note: "curated effort-to-backend-model-id object on live alias routes only; not projected from a target. Consumers send the chosen id on the wire.",
    },
    ServedFact {
        key: "route.reasoning_default",
        class: FactClass::ByteAffecting,
        note: "curated effort selected by a bare alias slug; a key in route.reasoning_wire_ids. Absent when not curated.",
    },
    ServedFact {
        key: "successor",
        class: FactClass::Advisory,
        note: "sourced replacement provider/model identity on retired alias rows only; absent when no replacement has been established.",
    },
    ServedFact {
        key: "wire.family",
        class: FactClass::ByteAffecting,
        note: "request protocol token; selects the request grammar, not runner support. Published rows use upstream or sourced claims; own rows use the supplied token. Absence does not establish a protocol. wire.api is a URL, not this token.",
    },
    ServedFact {
        key: "wire.npm",
        class: FactClass::Advisory,
        note: "verbatim models.dev client package as {value, from}; a model override \
               wins over the provider default. from is model or provider. Absent \
               means unknown, never a default. Protocol verification uses the sourced wire.family rules. \
               Not projected onto aliases or curated rows.",
    },
    ServedFact {
        key: "wire.api",
        class: FactClass::Advisory,
        note: "verbatim models.dev base URL as {value, from}; a model override \
               wins over the provider default. from is model or provider, except \
               sourced current-read corrections use curated and are disclosed in \
               wire_corrections. Withheld endpoints are absent and disclosed there. \
               No URL normalization. Not projected onto aliases or curated rows; a curated row may declare its own sourced endpoint with from: curated, disclosed in curated.",
    },
    ServedFact {
        key: "wire.shape",
        class: FactClass::Advisory,
        note: "verbatim models.dev request shape as {value, from}; published only \
               at model level, so from is always model. Absent means unknown, \
               never an inferred request family. Not projected onto aliases \
               or curated rows.",
    },
    ServedFact {
        key: "existence",
        class: FactClass::Advisory,
        note: "present, absent, or retired. Absence is a withdrawal, not a gap.",
    },
    ServedFact {
        key: "limit.audio_tokens_per_second",
        class: FactClass::Advisory,
        note: "integer audio tokens per second of input audio, curated from the provider's documentation; current reads only, on rows serving rate.input_audio from a provider whose docs state the figure; otherwise no fact.",
    },
    ServedFact {
        key: "limit.images_per_request",
        class: FactClass::Advisory,
        note: "documented integer image count per request, on image-input rows whose serving provider states the bound; current reads only. Absent means unknown, never unlimited.",
    },
    ServedFact {
        key: "limit.images_per_request.counted_kinds",
        class: FactClass::Advisory,
        note: "sorted list of image and/or document kinds the provider says count toward limit.images_per_request, only where that count is served on current reads. Absent means not stated.",
    },
    ServedFact {
        key: "limit.image_bytes",
        class: FactClass::Advisory,
        note: "documented integer raw-file byte limit per image, on image-input rows whose serving provider states the bound; current reads only. Absent means unknown, never unlimited.",
    },
    ServedFact {
        key: "limit.image_long_edge_px",
        class: FactClass::Advisory,
        note: "documented integer image long-edge limit in pixels with no count condition, on image-input rows whose serving provider states the bound; current reads only. Check limit.image_long_edge_px.above_images.<n> for stricter bounds. Absent means unknown, never unlimited.",
    },
    ServedFact {
        key: "limit.image_long_edge_px.above_images.<n>",
        class: FactClass::Advisory,
        note: "documented stricter integer image long-edge limit in pixels when more than n image and document blocks occur across the whole request, history included; n is a positive decimal integer without leading zeros. The count conservatively includes documents even on providers that count only images. Current reads only on documented image-input rows, never aliases. Absent means no stated condition. A reader unable to count must take the smaller of the base and conditional values.",
    },
    ServedFact {
        key: "limit.document_pages",
        class: FactClass::Advisory,
        note: "documented integer page limit per document, on PDF-input rows whose serving provider states the bound; current reads only. Absent means unknown, never unlimited.",
    },
    ServedFact {
        key: "limit.document_bytes",
        class: FactClass::Advisory,
        note: "documented integer raw-file byte limit per document, on PDF-input rows whose serving provider states the bound; current reads only. Absent means unknown, never unlimited.",
    },
    ServedFact {
        key: "limit.document_bytes_per_request",
        class: FactClass::Advisory,
        note: "documented integer raw-file byte limit across all document inputs in one request, on PDF-input rows whose serving endpoint states the bound; distinct from the per-document and whole-body limits. Current reads only. Absent means unknown, never unlimited.",
    },
    ServedFact {
        key: "limit.request_bytes",
        class: FactClass::Advisory,
        note: "documented integer byte limit on the whole request body for this model at its serving endpoint; current reads only. Absent means unknown, never unlimited.",
    },
    ServedFact {
        key: "capability.image_formats",
        class: FactClass::Advisory,
        note: "sorted list of documented MIME types for input images on image-input rows; current reads only. Absent means unknown, not an empty list.",
    },
    ServedFact {
        key: "capability.document_formats",
        class: FactClass::Advisory,
        note: "sorted list of documented MIME types for input documents on PDF-input rows; current reads only. Absent means unknown, not an empty list.",
    },
    ServedFact {
        key: "limit.output_audio_tokens_per_second",
        class: FactClass::Advisory,
        note: "documented output-audio tokens per second for this model; distinct from the input-audio conversion. Absent means unknown, never a default.",
    },
    ServedFact {
        key: "limit.output_duration_ms",
        class: FactClass::Advisory,
        note: "documented integer maximum duration in milliseconds of a single generated video clip. A frame-derived limit uses the frame rate in the curated source. Absent means unknown, never unlimited; video extension is not a single clip.",
    },
    ServedFact {
        key: "limit.output_duration_min_ms",
        class: FactClass::Advisory,
        note: "documented minimum duration in milliseconds of a single generated video clip. A frame-derived limit uses the frame rate in the curated source. Absent means unknown.",
    },
    ServedFact {
        key: "limit.input_characters",
        class: FactClass::Advisory,
        note: "documented maximum text input length in characters, not tokens or bytes. Absent means unknown, never unlimited.",
    },
    ServedFact {
        key: "limit.output_video_tokens_per_second.resolution.360p",
        class: FactClass::Advisory,
        note: "documented output video tokens per second at 360p; absent means unknown.",
    },
    ServedFact {
        key: "limit.output_video_tokens_per_second.resolution.720p",
        class: FactClass::Advisory,
        note: "documented output video tokens per second at 720p; absent means unknown.",
    },
    ServedFact {
        key: "limit.output_video_tokens_per_second.resolution.1080p",
        class: FactClass::Advisory,
        note: "documented output video tokens per second at 1080p with upsampling; absent means unknown.",
    },
    ServedFact {
        key: "limit.output_video_tokens_per_second.resolution.4k",
        class: FactClass::Advisory,
        note: "documented output video tokens per second at 4K with upsampling; absent means unknown.",
    },
    ServedFact {
        key: "limit.context",
        class: FactClass::ByteAffecting,
        note: "NEVER rendered into a request. It is the pressure signal for a \
               consumer's prompt-reduction transform, so a wrong value changes \
               what gets compacted, which changes the prompt, which changes \
               every byte. Indirect and total — a reader who greps for it in a \
               request body will not find it and may wrongly reclassify it. \
               NULL means the limit is UNKNOWN and must not be defaulted to a \
               number: a consumer that reads null as zero applies maximum \
               compaction pressure to a model whose capacity it does not know.",
    },
    ServedFact {
        key: "limit.temperature_min",
        class: FactClass::ByteAffecting,
        note: "vendor-documented minimum sampling temperature, kept as a JSON number. \
               Current reads of that provider's own rows only, never aliases or \
               rows whose served capability.temperature is false. Consumers clamp \
               the caller's temperature to the served range. Absence means unknown, \
               not that any value is accepted.",
    },
    ServedFact {
        key: "limit.temperature_max",
        class: FactClass::ByteAffecting,
        note: "vendor-documented maximum sampling temperature; same scope and \
               clamping contract as limit.temperature_min. Absence means unknown.",
    },
    ServedFact {
        key: "limit.output",
        class: FactClass::ByteAffecting,
        note: "the model's maximum output. Since 2026-09-25 a consumer renders \
               it as the default max_tokens of every send whose caller sets no \
               cap, frozen once per episode, so a wrong value changes request \
               bytes. It was Advisory from 2026-08-12, when that consumer's \
               render path had zero reads of it. Upstream publishes \
               placeholders: in 1,147 of 7,963 rows it is not below \
               limit.context, and a consumer must not reserve that as an \
               output cap; the consumer that renders it treats those rows as \
               unknown. NULL means UNKNOWN and must not be defaulted to a \
               number. A sourced override, applied on current reads and on \
               dated reads from its recorded establishment, is disclosed in \
               fact_overrides.",
    },
    ServedFact {
        key: "capability.reasoning",
        class: FactClass::ByteAffecting,
        note: "gates a reasoning policy; a wrong false silently strips thinking \
               blocks and a capable model stops reasoning with nothing failing. \
               null means UNKNOWN and a consumer must not coerce it to false — \
               see the note on FactClass.",
    },
    ServedFact {
        key: "capability.reasoning_options",
        class: FactClass::ByteAffecting,
        note: "verbatim models.dev `reasoning_options`: the reasoning settings \
               the model accepts, as an array of entries. null means the \
               upstream said nothing; [] means the upstream states the model \
               takes no options, a different claim. ORDER IS SIGNIFICANT, both \
               of entries and of each entry's values, and a reorder is a change. \
               null elements inside values and entry types fusiform does not \
               know are passed through for the consumer to decide on, never \
               dropped. The mapping from an entry to request bytes is the \
               consumer's; fusiform serves only the list. Reclassified from \
               unread 2026-09-25 because a consumer maps its reasoning variants \
               from it and refuses any setting the list does not name.",
    },
    ServedFact {
        key: "capability.cache_lifetimes",
        class: FactClass::ByteAffecting,
        note: "curated lifetimes for first-party OpenAI, Anthropic and \
               Moonshot only: duration strings or OpenAI's own in_memory, \
               shortest first. Dated reads use the stored rule from first \
               serving, or from the vendor's documented start, and that \
               instant's own prices. Absent means no \
               rule in force. Consumers choose a \
               lifetime and encode the request themselves. TTL write rates use \
               rate.cache_write.ttl.<lifetime>, or \
               rate.cache_write.above_context.<tokens>.ttl.<lifetime>, with \
               .mode.<level> before .ttl for a named service level. \
               A price is absent when the published short write rate does not \
               exactly match the curated multiplier. Never fall back to the \
               plain short-lifetime rate for a measured longer write.",
    },
    ServedFact {
        key: "capability.structured_output",
        class: FactClass::Advisory,
        note: "verbatim models.dev structured_output boolean. This is only the \
               upstream's model-level claim and does not establish enforcement \
               on every route to the model. It becomes ByteAffecting if a \
               consumer uses it to shape request bytes; no consumer does so yet. \
               Rows without the upstream key have no fact, not false.",
    },
    ServedFact {
        key: "capability.temperature",
        class: FactClass::ByteAffecting,
        note: "models.dev temperature boolean with sourced guarded replacements. \
               False tells a consumer to omit temperature, never refuse a send. \
               True tells it to clamp to limit.temperature_min..limit.temperature_max \
               when served, else 0..1. Absent means unknown (0..1 clamp), never false. \
               Alias rows inherit only false: omission is safe on any route, but \
               target acceptance does not establish the alias API accepts it.",
    },
    ServedFact {
        key: "capability.tool_call",
        class: FactClass::Advisory,
        note: "whether the model accepts tool definitions",
    },
    ServedFact {
        key: "capability.server_side_fallback",
        class: FactClass::Advisory,
        note: "whether the Claude API applies server-side fallback to this model: \
               true means a request may send fallbacks: \"default\" with the \
               anthropic-beta header server-side-fallback-2026-07-01 and a \
               classifier refusal is retried on Anthropic's recommended model; \
               false means Anthropic states the model has none. ABSENT MEANS \
               NOT STATED, never false. models.dev publishes no such field: \
               served on current reads of anthropic rows from sourced \
               additions disclosed in fact_overrides (replaces null), and on \
               dated reads from its recorded establishment, never \
               projected onto alias routes, and suppressed \
               for a row once upstream records the key. It becomes \
               ByteAffecting if a consumer renders it into requests.",
    },
    ServedFact {
        key: "capability.allowed_fallback_models",
        class: FactClass::Advisory,
        note: "the vendor's list of model ids a classifier-refused request may \
               be retried on, in the vendor's order: for anthropic rows, the \
               Models API's allowed_fallback_models. An EMPTY LIST is a value: \
               the vendor permits no fallback target. ABSENT MEANS NOT STATED, \
               never empty. Ids are the vendor's own (anthropic model ids, \
               which are also the anthropic row ids). Served on current reads \
               of the vendor's own rows from sourced additions disclosed in \
               fact_overrides (replaces null), and on dated reads from its \
               recorded establishment; never projected onto reseller or alias \
               rows, and suppressed once upstream records the key.",
    },
    ServedFact {
        key: "capability.effort_change_cache",
        class: FactClass::ByteAffecting,
        note: "true: the vendor documents a mid-conversation reasoning-effort \
               change that keeps the cached prompt prefix (OpenAI's \
               configuration_update item, Anthropic's per-message \
               output_config), and a runner on this row must change effort \
               that way, keep the request-level effort at the session's \
               baseline, and not report a cache loss to the context manager. \
               false or ABSENT: an effort change busts the cache, so the runner \
               reports an effort_change cache loss (a compaction ride); false \
               only records why. A thinking-mode change \
               always busts the cache whatever this says. Sourced additions \
               disclosed in fact_overrides, on the vendor's own rows only, \
               never projected onto reseller or alias rows.",
    },
    ServedFact {
        key: "capability.adaptive_thinking",
        class: FactClass::ByteAffecting,
        note: "whether the model accepts thinking.type = adaptive on Anthropic's \
               Messages format. ABSENT MEANS UNKNOWN, never false. Sourced \
               additions disclosed in fact_overrides are not projected onto \
               reseller or alias rows. Readers can use model.canonical_id to \
               look up the canonical row's claim when the serving row has none.",
    },
    ServedFact {
        key: "capability.preserved_reasoning",
        class: FactClass::ByteAffecting,
        note: "true: the vendor documents that the model binds reasoning \
               sent back from earlier in the conversation to everything \
               before it, so once system, tools or an earlier message \
               changes, the reasoning after that change is dropped or the \
               request is refused (Anthropic's models with preserved \
               thinking and their prefix check; OpenAI GPT-6.2 and later). A \
               context manager delays dropping context while the model has \
               produced much reasoning and is about to act, and after any \
               earlier change treats all reasoning after the last change as \
               gone. false: \
               the vendor documents that the model does not do this. ABSENT \
               MEANS UNKNOWN, never false. Merely keeping earlier-turn \
               reasoning in context is not this fact. Sourced additions \
               disclosed in fact_overrides apply only to rows the serving \
               provider documents; never projected onto reseller or alias rows.",
    },
    ServedFact {
        key: "capability.persistent_reasoning",
        class: FactClass::ByteAffecting,
        note: "true: the first-party API supports persistent reasoning, where a \
               request sets a deadline instead of a fixed reasoning effort. \
               ABSENT MEANS UNKNOWN, never false. A sourced addition disclosed \
               in fact_overrides on openai/gpt-6.3-astra only, never on reseller \
               or alias rows. On the ChatGPT sign-in billing plane the client \
               runs the persistent loop itself: the backend takes \
               `reasoning.effort: \"disabled\"`, and the client supplies the \
               instructions, deadline and clock, which the catalog does not carry.",
    },
    ServedFact {
        key: "route.refusal_fallback.bio",
        class: FactClass::Advisory,
        note: "the model id the vendor has announced as the retry target \
               for a refusal whose stop_details.category is bio. Served only \
               where the vendor publishes that route; ABSENT MEANS NO \
               PUBLISHED ROUTE, and a consumer falls back to \
               capability.allowed_fallback_models. Sourced additions \
               disclosed in fact_overrides, on the vendor's own rows only, \
               never projected onto alias rows. A category with no announced \
               route anywhere has no key.",
    },
    ServedFact {
        key: "route.refusal_fallback.cyber",
        class: FactClass::Advisory,
        note: "as route.refusal_fallback.bio, for a refusal whose \
               stop_details.category is cyber",
    },
    ServedFact {
        key: "capability.mid_conversation_system",
        class: FactClass::Advisory,
        note: "whether the Claude API accepts persistent role: \"system\" messages \
               inside messages for this model, without a beta header; not the \
               beta turn-scoped clear_at variant. false means Anthropic states \
               the model does not support it. ABSENT MEANS NOT STATED, never \
               false. Served on current reads of documented anthropic rows \
               from sourced additions disclosed in fact_overrides (replaces \
               null), and on dated reads from its recorded establishment, never \
               projected \
               onto reseller, Bedrock, Vertex or Code Assist alias rows, and \
               suppressed once upstream records the key. It becomes \
               ByteAffecting if a consumer renders it into requests.",
    },
    ServedFact {
        key: "capability.reasoning_default",
        class: FactClass::ByteAffecting,
        note: "vendor-documented reasoning effort applied when a request names \
               none, as {\"type\":\"effort\",\"value\":<effort>}; a runner sends \
               it explicitly instead of omitting effort. Curated with a source \
               and disclosed in fact_overrides (replaces null); served on \
               current reads, and on dated reads from its recorded \
               establishment; served on the vendor's own first-party row, never \
               projected onto reseller rows sharing model.canonical_id or onto \
               alias routes, which state route.reasoning_default; served only \
               while the row's capability.reasoning_options effort values list \
               it, and suppressed once upstream records the key. ABSENT MEANS \
               UNDOCUMENTED: never infer a default from the options.",
    },
    ServedFact {
        key: "capability.attachment",
        class: FactClass::Advisory,
        note: "whether the model accepts attachments",
    },
    ServedFact {
        key: "capability.input_modalities",
        class: FactClass::Advisory,
        note: "null when unpublished, which is not the same as an empty list",
    },
    ServedFact {
        key: "capability.output_modalities",
        class: FactClass::Advisory,
        note: "null when unpublished, which is not the same as an empty list",
    },
    ServedFact {
        key: "capability.aspect_ratios",
        class: FactClass::Advisory,
        note: "documented list of supported image or video aspect-ratio strings as the vendor writes them. Absent means unknown, not an empty list.",
    },
    ServedFact {
        key: "capability.output_audio",
        class: FactClass::Advisory,
        note: "documented boolean indicating whether generated video can carry a native audio track. Absent means unknown, not false; does not promise an audio on/off switch or silent output.",
    },
    ServedFact {
        key: "capability.output_formats",
        class: FactClass::Advisory,
        note: "documented output file formats such as jpeg, png, or mp4. Absent means unknown; this is not a list of input MIME types.",
    },
    ServedFact {
        key: "model.family",
        class: FactClass::Advisory,
        note: "the weights family the upstream names, identical across every \
               provider serving the same weights. A JOIN KEY rather than a \
               description: it is what relates one provider's row to another's, \
               so a wrong value relates a row to the wrong siblings. null when \
               unpublished",
    },
    ServedFact {
        key: "model.open_weights",
        class: FactClass::Advisory,
        note: "whether the weights are published. Marks the population where \
               one provider's price says something about another's row, since \
               a closed model served by two providers is two distinct \
               offerings. null when unpublished, which is not false",
    },
    ServedFact {
        key: "model.canonical_id",
        class: FactClass::Advisory,
        note: "verbatim models.dev canonical_model_id: the lab-level model identity \
               linking provider rows. null means upstream published nothing; \
               never synthesized from the provider or model id. This is an \
               upstream claim, not fusiform's verification that rows are equivalent.",
    },
    ServedFact {
        key: "model.status",
        class: FactClass::Advisory,
        note: "verbatim upstream lifecycle label, such as deprecated, beta or alpha. \
               Unknown future strings are served unchanged. A curated row may \
               state announced: priced by its maker but not open on its API, \
               so treat the model as not existing yet. null means upstream \
               published nothing, not active or available; a label does not \
               establish whether the provider still serves the model.",
    },
    ServedFact {
        key: "model.release_date",
        class: FactClass::Advisory,
        note: "verbatim models.dev release date (YYYY-MM-DD or YYYY-MM), at the \
               published precision. Absent means unknown. This is the model's \
               release, not when this provider began offering it.",
    },
    ServedFact {
        key: "model.type",
        class: FactClass::Advisory,
        note: "verbatim models.dev type: the upstream's own sparse model label, \
               from its open-ended vocabulary. Absent or null upstream means \
               no fact: unlabelled, never chat or text. The labels decision and \
               extraction are also served as model.kind.",
    },
    ServedFact {
        key: "model.kind",
        class: FactClass::Advisory,
        note: "what kind of work the model does, from the closed set MODEL_KINDS: \
               decision (returns a typed choice) or extraction (returns typed \
               values). Neither model writes conversational replies. Stated by \
               fusiform's curated rows; an upstream row repeats models.dev's \
               model.type when that is decision or extraction, and nothing \
               else is inferred. ABSENT MEANS NOT STATED, never \
               chat. A consumer must refuse chat work on any row whose kind is \
               present and not chat. It gates which work a model receives, not \
               the bytes of a request, so it is advisory in this table.",
    },
    ServedFact {
        key: "rate.input",
        class: FactClass::Money,
        note: "per million input tokens",
    },
    ServedFact {
        key: "rate.output",
        class: FactClass::Money,
        note: "per million output tokens",
    },
    ServedFact {
        key: "rate.cache_read",
        class: FactClass::Money,
        note: "per million cached text input tokens, distinct from rate.cached_input_audio",
    },
    ServedFact {
        key: "rate.cache_write",
        class: FactClass::Money,
        note: "per million cache-write tokens",
    },
    ServedFact {
        key: "rate.cache_write.mode.<level>.ttl.<lifetime>",
        class: FactClass::Money,
        note: "per million cache-write tokens at the named service level and lifetime; the level's own short write must match the rule, or a separate model serving the level supplies its own lifetime price.",
    },
    ServedFact {
        key: "rate.cache_write.above_context.<n>.mode.<level>.ttl.<lifetime>",
        class: FactClass::Money,
        note: "per million cache-write tokens strictly above n context tokens at the named service level and lifetime; uses that band's price at the same level.",
    },
    ServedFact {
        key: "rate.<role>.above_context.<n>.mode.<value>",
        class: FactClass::Money,
        note: "per million tokens for the role strictly above n context tokens in the named mode; derived only when both the context-band rate and the multiplier-derived mode rate exist.",
    },
    ServedFact {
        key: "rate.<role>.window.<name>",
        class: FactClass::Money,
        note: "per million tokens for the role inside the named price window that `time_windows` defines; the suffix follows any .above_context.<n> and .mode.<value> of its base key. The base rate times the window's exact multiplier, served only beside a priced base rate.",
    },
    ServedFact {
        key: "rate.reasoning",
        class: FactClass::Money,
        note: "per million reasoning tokens",
    },
    ServedFact {
        key: "rate.input_audio",
        class: FactClass::Money,
        note: "per million audio input tokens, served only for providers whose \
               docs establish per-token audio billing; absent elsewhere means \
               not established, never free",
    },
    ServedFact {
        key: "rate.cached_input_audio",
        class: FactClass::Money,
        note: "per million cached audio input tokens, distinct from rate.cache_read (cached text); absent means not established, never free.",
    },
    ServedFact {
        key: "rate.output_audio",
        class: FactClass::Money,
        note: "per million audio output tokens; upstream values require provider documentation establishing the token unit, curated values quote their own source. Absent means not established, never free.",
    },
    ServedFact {
        key: "rate.input_image",
        class: FactClass::Money,
        note: "per million image input tokens, not an image-count price; absent means not established, never free.",
    },
    ServedFact {
        key: "rate.cached_input_image",
        class: FactClass::Money,
        note: "per million cached image input tokens; absent means not established, never free.",
    },
    ServedFact {
        key: "rate.input_video",
        class: FactClass::Money,
        note: "per million video input tokens, not seconds; absent means not established, never free.",
    },
    ServedFact {
        key: "rate.cached_input_video",
        class: FactClass::Money,
        note: "per million cached video input tokens; absent means not established, never free.",
    },
    ServedFact {
        key: "rate.input_video.per_second",
        class: FactClass::Money,
        note: "time-billed video add-on: the extra charge per second while video is shared, billed on top of rate.input_audio.per_second. A second with video bills the audio rate plus this rate; a second without video bills the audio rate alone.",
    },
    ServedFact {
        key: "rate.standby.per_second",
        class: FactClass::Money,
        note: "price per second of a live session while inference is paused (standby); billed instead of the active rate for paused seconds, never on top of it",
    },
    ServedFact {
        key: "rate.output_image",
        class: FactClass::Money,
        note: "per million image output tokens, distinct from text output; absent means not established, never free.",
    },
    ServedFact {
        key: "rate.output_video",
        class: FactClass::Money,
        note: "per million video output tokens, not seconds; absent means not established, never free.",
    },
    ServedFact {
        key: "rate.input.per_character",
        class: FactClass::Money,
        note: "charges per character of submitted text. The value states how many units it is per. Absent means not established, never free.",
    },
    ServedFact {
        key: "rate.input.per_utf8_byte",
        class: FactClass::Money,
        note: "charges per byte of the submitted text in UTF-8, not per character. The value states how many units it is per. Absent means not established, never free.",
    },
    ServedFact {
        key: "rate.input.per_utf16_unit",
        class: FactClass::Money,
        note: "charges per UTF-16 code unit of the submitted text, not per character. The value states how many units it is per. Absent means not established, never free.",
    },
    ServedFact {
        key: "rate.input_audio.per_second",
        class: FactClass::Money,
        note: "charges per second of input audio. On a realtime model this counts every second of the connection. The value states how many units it is per. Absent means not established, never free.",
    },
    ServedFact {
        key: "rate.output_audio.per_second",
        class: FactClass::Money,
        note: "charges per second of generated audio. The value states how many units it is per. Absent means not established, never free.",
    },
    ServedFact {
        key: "rate.output_image.per_image",
        class: FactClass::Money,
        note: "charges per generated image where size and quality don't change the price. The value states how many units it is per. Absent means not established, never free.",
    },
    ServedFact {
        key: "rate.output_video.per_second",
        class: FactClass::Money,
        note: "charges per generated second of video where the settings don't change the price. The value states how many units it is per. Absent means not established, never free.",
    },
    ServedFact {
        key: "rate.request.per_request",
        class: FactClass::Money,
        note: "charges per request, such as one search. The value states how many units it is per. Absent means not established, never free.",
    },
    ServedFact {
        key: "rate.output_image.per_image.resolution.<value>",
        class: FactClass::Money,
        note: "charges for generated images at the named resolution; a dot in a vendor selector value is spelled with an underscore. No base or fallback price.",
    },
    ServedFact {
        key: "rate.output_image.per_image.resolution.<value>.quality.<value>",
        class: FactClass::Money,
        note: "charges per generated image at the named resolution billing band and quality. No base or fallback price.",
    },
    ServedFact {
        key: "rate.input_audio.per_second.multilingual.<value>",
        class: FactClass::Money,
        note: "charges per second of input audio, with separate monolingual (off) and multilingual (on) prices. No base or fallback price.",
    },
    ServedFact {
        key: "rate.input_audio.per_second.keyterms.<value>",
        class: FactClass::Money,
        note: "charges per second of input audio, including the keyterms surcharge when on. No base or fallback price.",
    },
    ServedFact {
        key: "rate.output_video.per_second.audio.<value>",
        class: FactClass::Money,
        note: "charges for generated seconds by audio setting: off means no audio, on means audio without voice control, and voice_control means audio with voice control. No base or fallback price.",
    },
    ServedFact {
        key: "rate.output_video.per_second.resolution.<value>",
        class: FactClass::Money,
        note: "charges per generated second at the named video resolution. No base or fallback price.",
    },
    ServedFact {
        key: "rate.output_video.per_video.resolution.<value>",
        class: FactClass::Money,
        note: "charges for generated videos at the named resolution, not by seconds or tokens. No base or fallback price.",
    },
];

/// Every value `model.kind` can carry, as a closed set.
///
/// - `decision`: the model returns a typed choice among options it is given.
/// - `extraction`: the model returns typed values it reads, computes or
///   estimates from its input.
///
/// Neither writes conversational replies. A row without `model.kind` has not
/// stated its kind; that is never a statement that it is a chat model. A
/// consumer must refuse chat work on a row whose kind is present and is not
/// `chat`. `chat` is not in this set today because no row states it, and a
/// new value joins only with a version bump of this crate.
pub const MODEL_KINDS: &[&str] = &["decision", "extraction"];

/// One served fact and what a consumer may do with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServedFact {
    /// The key as it appears in [`CatalogGetResponse::models`], or a registered
    /// selector family. A trailing `<n>` represents a positive decimal integer
    /// without leading zeros; [`served_fact_key_matches`] validates instances.
    ///
    /// A tiered rate appends `.above_context.<threshold>` — the threshold comes
    /// from the upstream and is not fusiform's to enumerate, so tiered keys are
    /// matched by prefix rather than listed.
    /// Unit-billed keys (`rate.<role>.per_<unit>`) are per-model facts. The
    /// selector families registered here append one or more `.<dimension>.<value>`
    /// pairs; there is no rate at the unsuffixed key. Priced values carry an explicit `per`
    /// denominator; absence of a `per_` segment retains the per-million-token
    /// meaning. Curated admission requires an explicit concrete key.
    ///
    /// # What a tiered key states, and what it does NOT
    ///
    /// STATED: the threshold is a CONTEXT size. The upstream tags each tier
    /// with its own discriminator and every one of 370 tier rows measured
    /// 2026-08-15 carries `type: "context"`; normalization refuses any other
    /// type rather than assuming. So `rate.input.above_context.200000` means
    /// "the input rate that applies when context exceeds 200,000", not "the
    /// rate for input tokens beyond the 200,000th".
    ///
    /// NOT STATED: whether crossing the threshold reprices the WHOLE request
    /// or only the excess. The upstream publishes a complete rate set per tier
    /// — input, output, cache_read together — rather than a marginal
    /// increment, which is suggestive and is not evidence. Nothing in the
    /// catalog says which scheme a provider bills under, and fusiform will not
    /// infer one from the shape of a JSON object.
    ///
    /// THE CONSEQUENCE, because this is a money contract and the two readings
    /// are far apart. A 250,000-token request against a model whose tier rate
    /// is 2x the base:
    ///
    /// ```text
    /// whole-request repricing:  250k @ 2x  = 500k base-units
    /// marginal:                 200k @ 1x + 50k @ 2x = 300k base-units
    /// ```
    ///
    /// A 40% difference on the same request and the same catalog. A consumer
    /// pricing usage must establish the scheme per provider from the
    /// provider's own published terms; this catalog carries the threshold and
    /// the rates, and deliberately does not carry a claim it cannot source.
    ///
    /// Anthropic publishes prompt-size bands ("prompts <= 200K" versus
    /// "prompts > 200K"), which is whole-request repricing for THAT provider.
    /// Generalising it to the other tiered providers would be the same error
    /// as letting one vendor's documentation adjudicate another's serving
    /// path — the bill belongs to whoever charges it.
    ///
    /// # Mode rates: `rate.<class>.mode.<name>`
    ///
    /// A rate that applies when a request runs in one of the upstream's named
    /// modes (models.dev `experimental.modes.<name>.cost`) appends
    /// `.mode.<name>`, e.g. `rate.input.mode.fast`, `rate.cache_read.mode.fast`,
    /// `rate.input.mode.priority`. Like tiered keys they are matched by prefix
    /// against the base keys listed here.
    ///
    /// - VALUE: the same shape as the base rate of that class, including the
    ///   serve-time currency provenance. A published 0 is `stated_zero`.
    /// - NAME: one of the closed [`ServiceTier`] names. A mode whose name or
    ///   price fusiform cannot read serves no rate at all.
    /// - ABSENT: a dimension the mode does not price has no key, and means
    ///   UNPRICED in that mode. It is never the base rate or a multiple of it,
    ///   even when the base prices that dimension.
    /// - A mode that publishes no price (OpenAI `pro` today) has no keys.
    /// - A model may carry mode rates and no base rate; it is served as
    ///   published.
    /// - Request options (body parameters such as `service_tier` or `speed`,
    ///   and headers) are never served. A separately named model id is served
    ///   in `route.mode_wire_ids`.
    /// - Open-weight rate inheritance never supplies a mode rate. A curated
    ///   alias carries its target's mode rates, marked `inherited_from` with
    ///   basis `alias`, like its other rates.
    pub key: &'static str,
    pub class: FactClass,
    /// What the value means, in one line, for a consumer deciding what to do
    /// with it.
    pub note: &'static str,
}

/// Closed list of rate selector dimensions, in canonical key order.
const RATE_SELECTOR_DIMENSIONS: &[&str] =
    &["resolution", "audio", "multilingual", "keyterms", "quality"];
const UNIT_BILLED_RATE_UNITS: &[&str] = &[
    "second",
    "character",
    "image",
    "request",
    "result",
    "video",
    "utf8_byte",
    "utf16_unit",
];

fn unit_billed_selector_matches(registered: &str, key: &str) -> bool {
    let Some((role, unit_and_selectors)) = registered
        .strip_prefix("rate.")
        .and_then(|rate| rate.rsplit_once(".per_"))
    else {
        return false;
    };
    let Some((unit, selectors)) = unit_and_selectors.split_once('.') else {
        return false;
    };
    if role.is_empty() || !UNIT_BILLED_RATE_UNITS.contains(&unit) {
        return false;
    }
    let Some(concrete) = registered
        .strip_suffix(selectors)
        .and_then(|prefix| key.strip_prefix(prefix))
    else {
        return false;
    };
    let mut pattern = selectors.split('.');
    let mut concrete = concrete.split('.');
    let mut previous = None;
    while let Some(dimension) = pattern.next() {
        let Some(index) = RATE_SELECTOR_DIMENSIONS
            .iter()
            .position(|&d| d == dimension)
        else {
            return false;
        };
        if previous.is_some_and(|earlier| earlier >= index)
            || pattern.next() != Some("<value>")
            || concrete.next() != Some(dimension)
            || !concrete.next().is_some_and(|value| {
                !value.is_empty()
                    && value.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
                    })
            })
        {
            return false;
        }
        previous = Some(index);
    }
    concrete.next().is_none()
}

/// Match an exact served-fact key or a concrete instance of a registered family.
/// Numeric selectors are positive decimal integers without leading zeros.
/// Unit-billed rate selector values are nonempty lowercase ASCII key segments.
pub fn served_fact_key_matches(registered: &str, key: &str) -> bool {
    fn positive_decimal(s: &str) -> bool {
        s.parse::<u64>().is_ok_and(|n| n > 0 && s == n.to_string())
    }

    if registered == "rate.<role>.window.<name>" {
        time_window_key(key).is_some()
    } else if matches!(
        registered,
        "rate.cache_write.mode.<level>.ttl.<lifetime>"
            | "rate.cache_write.above_context.<n>.mode.<level>.ttl.<lifetime>"
    ) {
        key.strip_prefix("rate.cache_write")
            .and_then(|selectors| selectors.split_once(".mode."))
            .is_some_and(|(band, level_and_ttl)| {
                let band_matches = if registered.contains(".above_context.") {
                    band.strip_prefix(".above_context.")
                        .is_some_and(positive_decimal)
                } else {
                    band.is_empty()
                };
                band_matches
                    && level_and_ttl
                        .split_once(".ttl.")
                        .is_some_and(|(level, ttl)| {
                            ServiceTier::from_name(level).is_some()
                                && matches!(ttl, "5m" | "1h" | "30m" | "12h")
                        })
            })
    } else if registered == "rate.<role>.above_context.<n>.mode.<value>" {
        key.split_once(".above_context.")
            .is_some_and(|(base, rest)| {
                let token_rate = base
                    .strip_prefix("rate.")
                    .is_some_and(|role| !role.contains('.'))
                    && SERVED_FACTS
                        .iter()
                        .any(|fact| fact.key == base && fact.class == FactClass::Money);
                token_rate
                    && rest.split_once(".mode.").is_some_and(|(threshold, mode)| {
                        positive_decimal(threshold) && ServiceTier::from_name(mode).is_some()
                    })
            })
    } else if let Some(prefix) = registered.strip_suffix("<n>") {
        key.strip_prefix(prefix).is_some_and(positive_decimal)
    } else if let Some(prefix) = registered.strip_suffix("<effort>") {
        key.strip_prefix(prefix)
            .is_some_and(|effort| !effort.is_empty() && effort != "<effort>")
    } else if registered.ends_with(".<value>") {
        unit_billed_selector_matches(registered, key)
    } else if registered == "workload.<name>.excluded" {
        key.strip_prefix("workload.")
            .and_then(|rest| rest.strip_suffix(".excluded"))
            .is_some_and(|name| WORKLOADS.contains(&name))
    } else {
        registered == key
    }
}

/// The token roles a price window applies to.
pub const TIME_WINDOW_ROLES: &[&str] =
    &["input", "output", "cache_read", "cache_write", "reasoning"];

/// Whether `key` is a token rate a price window can apply to: `rate.<role>`,
/// then optionally `.above_context.<n>`, then optionally `.mode.<name>`, in
/// that order and nothing else.
pub fn is_time_window_base(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("rate.") else {
        return false;
    };
    let mut parts = rest.split('.');
    if !parts
        .next()
        .is_some_and(|role| TIME_WINDOW_ROLES.contains(&role))
    {
        return false;
    }
    let mut next = parts.next();
    if next == Some("above_context") {
        if !parts
            .next()
            .is_some_and(|n| n.parse::<u64>().is_ok_and(|v| v > 0 && n == v.to_string()))
        {
            return false;
        }
        next = parts.next();
    }
    if next == Some("mode") {
        if !parts.next().is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        }) {
            return false;
        }
        next = parts.next();
    }
    next.is_none()
}

/// Split a window rate key into its base key and window name, or `None` when
/// `key` is not one.
pub fn time_window_key(key: &str) -> Option<(&str, &str)> {
    let (base, name) = key.rsplit_once(".window.")?;
    (TIME_WINDOW_NAMES.contains(&name) && is_time_window_base(base)).then_some((base, name))
}

/// What a wrong value in this fact would do to a consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactClass {
    /// A consumer may render this into a provider request. A wrong value
    /// changes the bytes sent, with nothing failing.
    ByteAffecting,
    /// A rate. Prices real usage; absent, zero and unknown are distinct.
    Money,
    /// Descriptive. A wrong value is visible rather than silent.
    Advisory,
}

/// A fact a read refused to answer, on the wire.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WithheldFactWire {
    /// `provider_id/model_id`, the same identity spelling `models` uses.
    pub model: String,
    pub fact_key: String,
    /// Every correction covering the read instant, oldest first.
    pub corrections: Vec<CorrectionDetail>,
}

/// A model left out of `models` because it is retired and the request did not
/// ask for retirements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredModelWire {
    /// `provider_id/model_id`, the same identity spelling `models` uses.
    pub model: String,
    /// When the upstream was first observed to have stopped publishing it.
    ///
    /// The instant fusiform NOTICED, not the instant the upstream removed it:
    /// polls are half-hourly, so the removal happened somewhere in the window
    /// ending here. `catalog.history` on `existence` carries the bounding
    /// window for a consumer that needs the interval rather than the edge.
    pub retired_at_ms: i64,
    /// Sourced replacement catalog identity, when one is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
}

/// Pinned routing code and catalog establishing a wire correction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireSourceRef {
    pub repo: String,
    pub commit: String,
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCorrectionWire {
    pub provider: String,
    pub model: String,
    pub field: String,
    pub withheld: bool,
    pub source_ref: WireSourceRef,
    pub established_by: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
    /// Optional explanation of an endpoint correction or withholding.
    /// Current provider-wide corrections may include a sourced explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// One fact served with a curated value in place of, or absent from, upstream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactOverrideWire {
    /// `provider_id/model_id` of the `models` entry carrying the value. On an
    /// alias entry this is the alias id, and `provider_id`/`model_id` below
    /// name the row the override is declared for. `model_id` is `"*"` for a
    /// provider-wide addition; `model` still names the actual served entry.
    pub model: String,
    pub provider_id: String,
    pub model_id: String,
    pub fact_key: String,
    /// The value served in `models`.
    pub value: serde_json::Value,
    /// The upstream value it replaces. The override applies only while the
    /// stored upstream value is exactly this.
    /// Token-rate comparison uses the stored amount before serve-time currency
    /// provenance; this disclosure includes that policy annotation for decoding.
    ///
    /// For an ADDITION, `replaces` is null because upstream publishes no value
    /// for the fact; the addition applies only while the stored upstream row
    /// has no such fact. The field is always serialized, as an explicit null
    /// for an addition.
    pub replaces: serde_json::Value,
    /// Why the upstream value is wrong for consumers, or for an addition, why
    /// the sourced value holds where upstream says nothing.
    pub reason: String,
    pub source_ref: String,
    /// The sentences in `source_ref` that establish the value.
    pub quote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub established_by: String,
    pub established_at_ms: i64,
    pub review_by_ms: i64,
}

/// What a served tool call produced.
///
/// One enum rather than three entry points, so the daemon handler dispatches
/// once and every tool shares the same envelope unwrap and the same error
/// mapping. A second handler path is a second place for those to drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ToolResponse {
    Catalog(CatalogGetResponse),
    History(HistoryResponse),
    Status(StatusResponse),
    Correct(CorrectResponse),
    MarkArtifact(MarkArtifactResponse),
    RetractArtifact(RetractArtifactResponse),
    PlanPrices(PlanPricesResponse),
    QualityWrite(QualityWriteResponse),
    QualityGrades(QualityGradesResponse),
    QualityMarkWrite(QualityMarkWriteResponse),
    QualityMarks(QualityMarksResponse),
    WorkloadEffortWrite(WorkloadEffortWriteResponse),
    OwnWrite(OwnWriteReply),
    Recognize(RecognizeReply),
}

/// Upstream eras and, optionally, the dated-read timeline for a fact or prefix.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryRequest {
    #[serde(default)]
    pub source: Option<String>,
    pub provider_id: String,
    pub model_id: String,
    /// A key in the served vocabulary: `rate.input`, `limit.context`,
    /// `capability.reasoning`, `existence`.
    #[serde(default)]
    pub fact_key: Option<String>,
    /// List historical keys under this prefix instead of selecting one fact.
    /// Exactly one of `fact_key` and `fact_prefix` is required.
    #[serde(default)]
    pub fact_prefix: Option<String>,
    #[serde(default)]
    pub served: Option<bool>,
}

/// What a correction says, as an operator reads it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorrectionDetail {
    /// The interval whose recorded values are known bad. Closed at both ends.
    pub affected_from_ms: i64,
    pub affected_until_ms: i64,
    /// Why the record was wrong, in fusiform's own words.
    pub reason: String,
    /// The `FieldId` list the correction names, as stored.
    pub fields: serde_json::Value,
}

/// One era, as an operator reads it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEra {
    pub value: serde_json::Value,
    pub boundary_at_ms: i64,
    /// observed / asserted / seed / corrected.
    pub boundary_kind: String,
    /// The extent and reason, present only on a `corrected` boundary.
    ///
    /// Without this an operator sees `kind: "corrected"` and cannot tell which
    /// interval was affected or why — the cause recorded in the store with no
    /// path to the surface anyone reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correction: Option<CorrectionDetail>,
    /// The other edge of the observation window.
    ///
    /// Present only on an observed boundary. Its absence is the honest answer
    /// for a seed or a correction: neither is an observation of an upstream
    /// change, so neither has a window to report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_from_ms: Option<i64>,
}

/// Provenance and login restrictions for one curated provider row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CuratedModelWire {
    pub model: String,
    /// An allowlist, not a preference: unlisted credential login methods must
    /// be refused by the routing consumer.
    pub auth_methods: Vec<String>,
    pub source_ref: String,
    pub review_by_ms: i64,
}

/// Provenance and login restrictions for one upstream or alias row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoginMethodsWire {
    pub model: String,
    /// An allowlist, not a preference: a `catalog.get` naming an `auth_method`
    /// this list omits is refused for this model.
    pub auth_methods: Vec<String>,
    pub source_ref: String,
    pub review_by_ms: i64,
}

/// Attribution shared by all operator quality facts in one response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QualityScoresWire {
    pub graded_by: String,
    /// Newest recorded_at_ms among the current grades and marks served here.
    pub graded_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalOverrideWire {
    pub key: String,
    pub fact: String,
    pub published: Option<serde_json::Value>,
    pub local: Option<serde_json::Value>,
    pub set_at_ms: i64,
    pub reason: String,
}

/// Assign the chat pair or a per-kind engine grade. Previews unless dry_run is false.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityGradeRequest {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graded_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_grade: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(
        default,
        deserialize_with = "quality_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub elo: Option<serde_json::Number>,
    #[serde(
        default,
        deserialize_with = "quality_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub eq: Option<serde_json::Number>,
    #[serde(
        default,
        deserialize_with = "quality_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub grade: Option<serde_json::Number>,
    pub reason: String,
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

// Omitted dimensions are allowed, but explicit null is not a numeric grade.
fn quality_number<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Number>, D::Error> {
    serde_json::Number::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityWithdrawRequest {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_grade: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub reason: String,
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityGradesRequest {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
}

/// An operator judgment, or a withdrawal with no numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityGradeWire {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graded_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_grade: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub elo: Option<serde_json::Number>,
    pub eq: Option<serde_json::Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grade: Option<serde_json::Number>,
    pub withdrawn: bool,
    pub graded_by: String,
    pub reason: String,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityWriteResponse {
    pub dry_run: bool,
    pub model: String,
    pub current: Option<QualityGradeWire>,
    pub new: QualityGradeWire,
    pub affected_count: usize,
    /// At most ten reached served row ids, in lexical order.
    pub affected_ids: Vec<String>,
    /// The write is saved, but the catalog was closed before this reply was sent. Every
    /// other field that comes from the catalog is empty then and proves nothing:
    /// `current`, `affected_count` and `affected_ids`. Don't repeat the write.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub catalog_withheld: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityGradesResponse {
    /// Trust period of this read; absent only on older producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_id: Option<String>,
    /// Current grades ordered by key, or one key's history newest first.
    /// Effort-specific grades are never here, so a listing without a `model`
    /// has at most one row for each `(model, kind)`.
    pub grades: Vec<QualityGradeWire>,
    /// One key's effort-specific grades, newest first, withdrawals included.
    /// Only a request with a `model` returns them; omitted when it has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effort_grades: Vec<QualityGradeWire>,
    /// One key's workload settings, newest first, withdrawals included.
    /// Only a request with a `model` returns them; omitted when it has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workloads: Vec<WorkloadEffortWire>,
}

/// Set the recommended effort, exclude the model, or withdraw the judgment for one workload.
/// Previews by default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadEffortRequest {
    pub model: String,
    pub workload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_minimum: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclude: bool,
    #[serde(default)]
    pub withdraw: bool,
    pub reason: String,
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadEffortWire {
    pub model: String,
    pub workload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_minimum: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub excluded: bool,
    pub withdrawn: bool,
    /// Who set it: `operator` for a published setting, `user` for one made on
    /// this computer. Only a history from `quality.grades` carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_by: Option<String>,
    pub reason: String,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadEffortWriteResponse {
    pub dry_run: bool,
    pub model: String,
    pub current: Option<WorkloadEffortWire>,
    pub new: WorkloadEffortWire,
    pub affected_count: usize,
    pub affected_ids: Vec<String>,
    /// The write is saved, but the catalog can't be read any more. See
    /// [`QualityWriteResponse::catalog_withheld`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub catalog_withheld: bool,
}

/// Decommission or restore a served key. Both tools preview by default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityMarkRequest {
    pub model: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub withdraw: bool,
    pub reason: String,
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualityMarksRequest {
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMarkWire {
    pub model: String,
    pub decommissioned: bool,
    pub marked_by: String,
    pub reason: String,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityMarkWriteResponse {
    pub dry_run: bool,
    pub model: String,
    pub current: Option<ModelMarkWire>,
    pub new: ModelMarkWire,
    pub affected_count: usize,
    /// At most ten reached served row ids, in lexical order.
    pub affected_ids: Vec<String>,
    /// The write is saved, but the catalog can't be read any more. See
    /// [`QualityWriteResponse::catalog_withheld`]. `new.decommissioned` proves nothing
    /// either if the write withdrew a mark: it is false then, whatever is published.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub catalog_withheld: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityMarksResponse {
    /// Trust period of this read; absent only on older producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_id: Option<String>,
    /// Current decommissioned keys, or one key's decommissions and restorations newest
    /// first. The withdrawal of a local mark is neither, so the history leaves it out.
    pub marks: Vec<ModelMarkWire>,
}

/// Provenance for a base model's separately named speed serving.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpeedTwinWire {
    pub model: String,
    pub twin: String,
    pub mode: ServiceTier,
    pub label: String,
    pub source_ref: String,
    pub review_by_ms: i64,
}

/// Provenance for a curated `model.canonical_id`, not an upstream observation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CanonicalLinkWire {
    pub model: String,
    pub canonical_id: String,
    pub source_ref: String,
    pub quote: String,
    pub lab_source_ref: String,
    pub lab_quote: String,
    pub review_by_ms: i64,
}

/// A `catalog.history` response.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryResponse {
    pub source: String,
    /// Trust period of this read; absent only on older producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_id: Option<String>,
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact_keys: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served: Option<Vec<HistorySegment>>,
    /// Prefix requests reuse each dated snapshot across all matching keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_by_key: Option<BTreeMap<String, Vec<HistorySegment>>>,
    /// Oldest first: a history is read forwards.
    pub eras: Vec<HistoryEra>,
    /// This row is curated at read time and has no stored eras. The source
    /// explains the served fact, rather than suggesting a misspelled fact key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curated: Option<CuratedModelWire>,
    /// When this fact's value last GENUINELY changed, in epoch milliseconds.
    ///
    /// # Why a consumer cannot compute this from `eras`
    ///
    /// The newest era's boundary is not the answer. Some eras record fusiform
    /// changing its own representation rather than the upstream changing its
    /// data — on 2026-08-16 one poll wrote 17,455 such eras with identical
    /// values on both sides. Derived naively, every priced fact in the catalog
    /// reports that instant, so a consumer calibrating on it reads the WHOLE
    /// CATALOG as freshly maintained. That hides abandoned rows rather than
    /// exposing them, which is the opposite of what the field is for.
    ///
    /// Which polls those were is not visible in this list and is not something
    /// a consumer could be expected to know, so the exclusion is applied here,
    /// per era, before the answer is served.
    ///
    /// # What it does NOT mean
    ///
    /// Not "when fusiform last looked" — see the observation windows on each
    /// era for that. Not a staleness verdict either: 116 providers in this
    /// catalog have never changed a rate, so an old instant is the normal state
    /// for most of it and means only what it says.
    ///
    /// `None` when the fact has no era at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_changed_at_ms: Option<i64>,
    /// Set when this fact has NO eras here because it is served by inheritance.
    ///
    /// # The disagreement this closes
    ///
    /// `catalog.get` serves a rate on a row whose provider published none,
    /// borrowed from the creator and marked. `catalog.history` for that same
    /// fact found no eras and said so — two surfaces disagreeing about whether
    /// a fact exists, both correct, which reads as one of them being broken.
    ///
    /// Worse, the empty answer invited a wrong conclusion: with the model and
    /// provider both known, the only remaining cause looked like a mistyped
    /// fact key, so an operator was sent to hunt a typo in a key
    /// `catalog.get` had just served them.
    ///
    /// The honest answer is that this row has no history for this fact and
    /// never will: the value is derived at serve time, and its history lives
    /// on the named provider's row. A consumer asking "when did this price
    /// change" should ask there.
    ///
    /// Also set, for ANY fact key, when the requested id is a curated alias
    /// (see `CatalogGetResponse::aliased`): fusiform never observed the alias
    /// id, so it has no eras, and this names the target row — `basis` is
    /// `"alias"` and `model_id` carries the target's model id — whose history
    /// is the one to ask for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<crate::money::InheritedFrom>,
    /// Definitions of the price windows whose `rate.<role>.window.<name>` keys
    /// this reply serves, one per dated definition, as of the latest sampled
    /// instant. Omitted when the reply serves no window key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub time_windows: Vec<TimeWindowWire>,
}

/// One interval of a dated `catalog.get` result for one fact, including
/// `from_ms` and excluding `until_ms`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistorySegment {
    pub from_ms: i64,
    /// `null` means still in force.
    pub until_ms: Option<i64>,
    pub state: HistoryState,
    #[serde(
        default,
        deserialize_with = "history_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub value: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<HistorySource>,
    #[serde(rename = "override", skip_serializing_if = "Option::is_none")]
    pub override_detail: Option<HistoryOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<HistoryRefusalReason>,
    /// The first applicable correction, retained for older readers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correction: Option<CorrectionDetail>,
    /// All applicable corrections in recording order, as in dated get.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corrections: Vec<CorrectionDetail>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryState {
    Value,
    Absent,
    Refused,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    Upstream,
    Override,
    Curated,
    CacheLifetime,
    SpeedTwin,
    /// Derived from the base rate and the price window definition in force.
    TimeWindow,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryRefusalReason {
    Correction,
    NoCoverage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryOverride {
    pub source_ref: String,
    /// `null` identifies an addition rather than a replacement.
    pub replaces: serde_json::Value,
}

// A present JSON null is a served value (for example, an unknown limit),
// whereas a missing value member belongs to an absent or refused segment.
fn history_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// A `catalog.status` request.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusRequest {
    #[serde(default)]
    pub source: Option<String>,
    /// How many recent polls to include. Defaults to 10.
    #[serde(default)]
    pub polls: Option<u32>,
}

/// One recorded poll.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusPoll {
    /// This store's ID for the poll, the `--observation` value that
    /// `catalog.mark_artifact` and `catalog.retract_artifact` take. Absent while
    /// [`StatusResponse::history_loading`] is set, because the history then brings
    /// other IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<i64>,
    pub observed_at_ms: i64,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,

    /// What this poll changed, omitted when it changed nothing.
    ///
    /// A 304, an unchanged document and a failure all write no eras, so the
    /// absence is the ordinary case and costs nothing on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<PollChanges>,
}

/// What one poll changed.
///
/// # Why an era count alone is not enough
///
/// Measured over 11 hours of live polling: 72% of era churn was models ARRIVING
/// AND LEAVING rather than facts changing, because an arriving model writes one
/// era per fact it has. One real poll wrote 96 eras of which 19 were genuine
/// changes; another wrote 61 for 15.
///
/// So an era count misleads in a consistent direction, and misleads most on the
/// busiest polls — exactly the ones an operator looks at. A model arriving is
/// the upstream publishing something new; a fact changing on a known model is
/// the upstream REVISING something, and only the second is what a consumer's
/// cache or a ledger acts on.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PollChanges {
    /// Total eras written. Kept because it is what the store actually did, and
    /// a reader comparing it against the parts can see the arithmetic.
    pub eras: i64,
    pub models_arrived: i64,
    pub models_withdrawn: i64,
    /// Facts that moved on a model already known.
    pub facts_changed: i64,
}

/// The signed release currently applied from the configured store.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoreStatusWire {
    /// Configured base URL of the signed release store.
    pub url: String,
    /// Latest applied release number, or null before the first release.
    pub release: Option<u64>,
    /// Hash of the catalog state attested by the applied release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_hash: Option<String>,
    /// Hash of the published curation attested by the applied release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curation_hash: Option<String>,
    /// When this consumer applied the release, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at_ms: Option<i64>,
    /// Error text from the store poll signal, cleared after a successful poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// A sample of curation the reader did not apply from a verified release.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CurationSkipWire {
    pub document: String,
    pub entry: String,
    pub reason: String,
}

/// Curation skipped in the most recent verified release with unreadable entries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CurationSkippedWire {
    /// Total skipped entries, including any not included in the sample.
    pub count: usize,
    pub release: u64,
    /// At most ten entries.
    pub entries: Vec<CurationSkipWire>,
}

/// A `catalog.status` response: what fusiform has been doing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusResponse {
    pub source: String,
    /// Current catalog trust, including whether the snapshot at a closed
    /// signing key's last authorized release still needs to be checked.
    /// Absent on older producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<CatalogTrustStatus>,
    /// Signed release delivery status, omitted by older producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreStatusWire>,
    /// Trusted curation this reader did not understand, omitted when none was skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curation_skipped: Option<CurationSkippedWire>,
    /// Archived database filename, present only in the process that moved it aside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_store_moved_to: Option<String>,
    /// Last catalog version acknowledged by the bus in this process, or null.
    #[serde(default)]
    pub bus_published_version: Option<i64>,
    /// Failed bus publication attempts in this process; serving is unaffected.
    #[serde(default)]
    pub bus_publish_failures: u64,
    /// The last observed publication error, retained after recovery.
    #[serde(default)]
    pub bus_last_error: Option<String>,
    /// A change CURSOR, not a snapshot identity.
    ///
    /// # What it is for
    ///
    /// A value to COMPARE against one you held before. It advances when the
    /// catalog moves, so a consumer polling this surface can tell there is
    /// something new without reading 7,800 models.
    ///
    /// # What it cannot do, and why this warning is here twice
    ///
    /// It is `max(now_ms, current + 1)`, so it advances with WALL CLOCK time on
    /// any poll that writes, on each committed quality grade or withdrawal, and
    /// once at every start of the module process, so that facts
    /// which an update of the program derives differently reach readers that
    /// refetch on a version change. Previews do not advance it. It cannot
    /// identify which snapshot a response describes: a point-in-time read of
    /// old values stamps TODAY's version on them. Use `resolved_at_ms`, which
    /// echoes the instant that was resolved and round-trips with `at_ms`.
    ///
    /// [`CatalogGetResponse::catalog_version`] carries the same warning. It is
    /// repeated here because this is the field that a POLLING consumer reads, and
    /// its name suggests a snapshot identity: consumers have stored it as one, and
    /// then took two replies about different instants for the same content.
    ///
    /// It is also not a cursor you SEND: `catalog.status` takes no instant, only
    /// a count of recent polls.
    pub catalog_version: i64,
    /// A rate change cursor to compare with a previous reply, not a snapshot
    /// identity. It is derived, not stored separately: it takes the newly issued
    /// `catalog_version` (milliseconds) at each process start and on polls that
    /// write or withdraw a `rate.*`, `existence`, `model.canonical_id`,
    /// `model.family`, `model.open_weights`, or `capability.reasoning` era.
    /// Applying a signed release moves it when the release touches one of those
    /// facts or changes the published curation hash.
    /// Grade, effort grade, workload, decommission, local overrides, corrections,
    /// and artifact marks or retractions do not move it when written locally.
    /// An older producer may omit this field, which decodes as zero; use
    /// `catalog_version` for invalidation in that case.
    #[serde(default)]
    pub rates_version: u64,
    /// Stored upstream models only. Curated rows and aliases are computed at
    /// read time and do not increase this count or `models_priced`.
    pub model_count: usize,
    /// Every fact key this producer can serve, whether or not any model
    /// currently carries it.
    ///
    /// # Why a consumer cannot work this out from a catalog read
    ///
    /// Reading a model and collecting its keys answers a DIFFERENT question:
    /// what did the upstream publish for that model. A model with no cache
    /// pricing makes `rate.cache_read` look unserved, and an entire provider
    /// can be missing a key that 5,397 other models carry.
    ///
    /// That is not hypothetical. A consumer built a routing cost model on
    /// `rate.output` alone, believing it was the only rate served, while
    /// `rate.input`, `rate.cache_read`, `rate.cache_write` and `rate.reasoning`
    /// had all been served since the first ingest. Their basket ranked on ~5%
    /// of the cost. The inference was sound on the evidence they had, because
    /// absence on a model means the UPSTREAM published nothing — which is
    /// precisely the distinction this catalog exists to keep, turned against a
    /// consumer trying to discover the vocabulary.
    ///
    /// [`SERVED_FACTS`] carried this the whole time as a Rust constant, so it
    /// was readable only by consumers compiling against this crate. One that
    /// pins from fixture bytes — which is the shape we recommend, because a
    /// real row's values move — could not see it.
    ///
    /// Tiered keys are NOT enumerated: the threshold is the upstream's and is
    /// not fusiform's to invent. They appear as `<key>.above_context.<size>`,
    /// matched by prefix against the keys listed here. Mode rates are not
    /// enumerated either, for the same reason: they appear as
    /// `<key>.mode.<name>` under the upstream's mode name (see
    /// [`ServedFact::key`]). Combined rates also stay out of this list; look
    /// for `<key>.above_context.<size>.mode.<name>` on the model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub served_facts: Vec<String>,
    /// How many polls have EVER failed, and when the last one was.
    ///
    /// # Why a total, when the recent polls are right there
    ///
    /// The poll list is windowed — ten by default. The live store's only failed
    /// poll sits about forty polls back, so an operator asking "what has
    /// fusiform been doing" sees ten clean rows and no reason to look further.
    /// It is reachable with `--polls 60`, and nothing tells them to pass it.
    ///
    /// The health surface carries the same pair, and this is not redundancy:
    /// health answers "is this module OK" for a supervisor, status answers
    /// "what has this module been doing" for a person. A history visible only
    /// in the first is one most readers never see.
    ///
    /// `None` when nothing has ever failed. Omitted from the wire when absent,
    /// so a module too old to report it degrades to silence rather than to a
    /// false clean bill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failures: Option<FailureHistoryWire>,
    /// How many of those models carry at least one rate.
    ///
    /// Measured on the live store: 420 of 6,293 present models carry no rate at
    /// all, because the upstream publishes no cost object for them. That is 6.7%
    /// of the catalog, and the model total cannot express it — an operator
    /// reading "6,293 models" has no way to know a fifteenth of them cannot be
    /// priced.
    ///
    /// Not a defect being reported. A model with no cost object correctly stores
    /// no rate rows, and a consumer asking for one gets no coverage rather than
    /// a fabricated zero. This number exists so the coverage is visible without
    /// querying for it, because absent and free are different states and only
    /// one of them is safe to bill.
    ///
    /// Optional on the wire: a module predating this field sends none, and the
    /// deployment asymmetry makes that a certainty rather than a risk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_priced: Option<usize>,
    /// The earliest instant fusiform holds a record for, in unix ms.
    ///
    /// A point-in-time `catalog.get` before this instant is refused with
    /// `no_coverage`, because fusiform was not yet watching and an empty answer
    /// would claim the catalog was empty. A consumer that replays history needs
    /// this bound before it asks, and used to learn it by sending a
    /// deliberately too-old read and parsing the number out of the refusal's
    /// English text, which any rewording of that message would break.
    ///
    /// It is the same value that refusal uses, read from the store's earliest
    /// observation, so the two cannot disagree. It can move later after a
    /// restore from backup and never moves earlier, so read it per session
    /// rather than caching it forever.
    ///
    /// `None` on an empty store, which has no record to bound anything with,
    /// while [`Self::history_loading`] is set, and from a module that predates
    /// this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_begins_at_ms: Option<i64>,
    /// A new computer serves the current catalog before its history is there.
    /// Until then, dated reads, histories and writes are refused with
    /// `unavailable`, and so is an id that the current catalog doesn't have.
    /// Left out of the reply when the history is complete.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_loading: bool,
    pub era_count: i64,
    /// The most recent polls, newest first.
    ///
    /// Failures and 304s included. An operator asking what fusiform has been
    /// doing needs the polls that changed nothing most of all: a source
    /// returning 304 for a week and a source failing for a week are
    /// indistinguishable from the catalog alone.
    pub recent_polls: Vec<StatusPoll>,
}

impl CatalogGetResponse {
    pub fn model_count(&self) -> usize {
        self.models.len()
    }

    pub fn fact_count(&self) -> usize {
        self.models.values().map(|f| f.len()).sum()
    }
}

/// Failed polls across the store's whole history.
///
/// Read from the observation table rather than from a process counter, so it
/// survives both a recovery and a restart. A process-scoped total would reset
/// at exactly the moment someone is looking.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailureHistoryWire {
    /// How many polls have failed, ever. Never zero when this is present.
    pub ever: i64,
    /// When the most recent failure was.
    pub last_at_ms: i64,
    /// How many polls a caller must ask for to reach that failure.
    ///
    /// Derived per response rather than fixed, because the answer changes with
    /// every poll. The operator hint used to be a hardcoded `--polls 60`,
    /// which was true when it was written and false by 2026-08-17: the
    /// recorded failure was 196 polls back, so anyone following the hint ran a
    /// costly query AND did not see the thing it pointed at.
    ///
    /// `None` from a module that predates this field, which a renderer must
    /// treat as "no number to offer" rather than as zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polls_back: Option<i64>,
    /// What kind the most recent failure was: `network`, `http_status`,
    /// `parse`, `implausible`, or `transient`.
    ///
    /// # Why this is here as well as on health
    ///
    /// Health's `last_failure_class` is stamped by the current failure streak
    /// and clears with it, which is correct for "what is failing now" and null
    /// for a failure that healed. Measured on the live module the day the
    /// durable count shipped: `failures_ever: 1, last_failure_age_ms:
    /// 84628131, last_failure_class: null` — something went wrong, 23 hours
    /// ago, kind unknown.
    ///
    /// The class is what decides where an operator looks. `network` sends them
    /// to the upstream, `parse` to the payload, and `implausible` to a safety
    /// check that refused the fetched document. `transient` describes a local
    /// condition that deferred the write to the next poll. A count and an age
    /// alone cannot identify the cause.
    ///
    /// `None` when the stored word is one this build does not recognise, which
    /// reports no class rather than guessing one — a wrong cause sends an
    /// operator somewhere specific and wrong.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_class: Option<String>,
}

/// A `catalog.correct` request: record that fusiform's own record was wrong.
///
/// # Why this carries no value, and no wildcard
///
/// The operator supplies a DIAGNOSIS — which model, which facts, what window,
/// and why. They supply no value: `affected_until` is when the fix deployed and
/// fusiform stopped recording the bad value, so a later poll has already
/// written the right one. A correction marks a window; it never edits a value.
///
/// And it names exactly one model. There is no "all models" or "every fact"
/// form, deliberately: a correction makes reads inside its window refuse, so a
/// wildcard correction is a catalog kill switch. Fusiform cannot tell who is
/// calling — `RequestCtx` carries no consumer identity — so the blast radius is
/// bounded by what the request can express rather than by who may send it.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CorrectRequest {
    #[serde(default)]
    pub source: Option<String>,
    pub provider_id: String,
    pub model_id: String,
    /// The `FieldId` values this correction names, as the served vocabulary
    /// spells them: `{"field":"rate","class":"input"}`, `{"field":"limit",
    /// "limit":"context"}`, `{"field":"existence"}`. A price that `rate` and
    /// `mode_rate` can't name is named by its fact key:
    /// `{"field":"rate_key","key":"rate.input_video"}`.
    pub fields: Vec<serde_json::Value>,
    /// Start of the bad window. A LOWER BOUND: when the true start is not known
    /// precisely it goes to the earliest plausible instant, never the best
    /// guess. An over-inclusive partition costs review time; an under-inclusive
    /// one leaves bad facts outside a partition asserting they are fine.
    pub affected_from_ms: i64,
    /// End of the bad window: when the fix deployed and fusiform stopped
    /// recording the bad value.
    pub affected_until_ms: i64,
    /// Why the record was wrong. Names a finding document, so an audit is
    /// repeatable rather than dependent on prose.
    pub reason: String,
    /// Resolve and report without writing.
    ///
    /// Defaults to true. A write that happens because a flag was forgotten is
    /// the wrong default for the only command in this module that changes what
    /// the catalog says about the past.
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

fn default_true() -> bool {
    true
}

/// What a correction did, or would do.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorrectResponse {
    /// False when this was a dry run.
    pub written: bool,
    /// One entry per fact, each carrying the value that stays in force.
    pub facts: Vec<CorrectedFact>,
    pub affected_from_ms: i64,
    pub affected_until_ms: i64,
    pub reason: String,
    /// The correction is saved, but the catalog can't be read any more, so `facts` is
    /// empty and proves nothing. See [`QualityWriteResponse::catalog_withheld`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub catalog_withheld: bool,
}

/// One fact a correction marked, or would mark.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorrectedFact {
    pub fact_key: String,
    /// The value that remains in force, read from the store rather than
    /// supplied. Shown so an operator can see what the catalog will still say.
    pub value: serde_json::Value,
    /// When the era carrying that value was established.
    pub current_since_ms: i64,
}
