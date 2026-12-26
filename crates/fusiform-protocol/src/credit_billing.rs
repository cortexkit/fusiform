//! Which list price applies to a call that bought credit or extra usage pays for.
//!
//! Every program that prices such calls needs the same few steps, so they stand here
//! once. This finds the key of the price; the amount comes from the model's own row.

use crate::CreditBillingWire;

/// The price key for one class of tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditRateKey {
    /// A `rate.*` key of the model's ordinary row, read without `auth_method`. If the
    /// row has no price there, the call is unpriced: no other key takes its place.
    pub key: String,
    /// The amount relies on something that the vendor doesn't state.
    pub is_estimate: bool,
}

/// One class of tokens in a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditUsage<'a> {
    /// The base key, such as `rate.input` or `rate.cache_write`. If the model's row
    /// says itself that a class is `billed_as` another, give that other one: for
    /// reasoning this is `rate.output` on nearly every row.
    pub class: &'a str,
    /// The cache lifetime of a write if it is known, such as `1h`.
    pub lifetime: Option<&'a str>,
    /// The service level, such as `fast`. `None` and `standard` are the same.
    pub level: Option<&'a str>,
    /// All tokens of the prompt, cached ones included.
    pub prompt_tokens: u64,
}

impl CreditBillingWire {
    /// The entry in force when the call was made. `None` means unknown, so the call is
    /// unpriced: there is no entry, or it has a rule that this version doesn't know.
    pub fn in_force<'a>(
        entries: &'a [Self],
        provider_id: &str,
        auth_method: &str,
        at_ms: i64,
    ) -> Option<&'a Self> {
        entries
            .iter()
            .filter(|entry| {
                entry.provider_id == provider_id
                    && entry.auth_method.0 == auth_method
                    && entry.established_at_ms <= at_ms
                    && entry.until_ms.is_none_or(|end| at_ms < end)
            })
            .max_by_key(|entry| entry.established_at_ms)
            .filter(|entry| entry.is_known())
    }

    fn is_known(&self) -> bool {
        self.basis == Self::LIST_PRICE
            && self
                .above_context
                .as_deref()
                .is_none_or(|rule| rule == Self::BASE)
    }

    /// The price key for `usage`. `row_keys` are the keys of the model's row; they say
    /// at which prompt lengths its prices change.
    pub fn rate_key<'k>(
        &self,
        usage: CreditUsage<'_>,
        row_keys: impl IntoIterator<Item = &'k str>,
    ) -> CreditRateKey {
        let replacement = self.billed_as.get(usage.class);
        let mut key = replacement.map_or(usage.class, String::as_str).to_owned();
        let mut is_estimate = self.unstated.iter().any(|rule| rule != Self::ABOVE_CONTEXT);

        let bands = format!("{key}.above_context.");
        let crossed = row_keys
            .into_iter()
            .filter_map(|row_key| {
                row_key
                    .strip_prefix(&bands)?
                    .split('.')
                    .next()?
                    .parse()
                    .ok()
            })
            .filter(|threshold: &u64| usage.prompt_tokens > *threshold)
            .max();
        if let Some(threshold) = crossed {
            is_estimate |= self.unstated.iter().any(|rule| rule == Self::ABOVE_CONTEXT);
            if self.above_context.is_none() {
                key = format!("{bands}{threshold}");
            }
        }
        if let Some(level) = usage.level.filter(|level| *level != "standard") {
            key = format!("{key}.mode.{level}");
        }
        // The class that takes the place of a cache write has no lifetime.
        if let Some(lifetime) = usage.lifetime.filter(|_| replacement.is_none()) {
            key = format!("{key}.ttl.{lifetime}");
        }
        CreditRateKey { key, is_estimate }
    }
}
