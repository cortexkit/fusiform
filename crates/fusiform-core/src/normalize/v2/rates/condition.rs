use serde_json::{value::RawValue, Number};

use super::super::{raw::Object, DateBoundaries};
use crate::normalize::{exact_decimal_key, is_servable_mode_name};
use crate::RateCondition;

pub(super) enum Parsed {
    Rate(RateCondition),
    Date(DateGate),
}

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;

/// A condition that changes only at fixed instants.
pub(super) enum DateGate {
    From(i64),
    All(Vec<DateGate>),
    Any(Vec<DateGate>),
    Not(Box<DateGate>),
}

impl DateGate {
    fn before(at: i64) -> Self {
        Self::Not(Box::new(Self::From(at)))
    }

    fn span(start: i64, end: i64) -> Self {
        Self::All(vec![Self::From(start), Self::before(end)])
    }

    fn constant(holds: bool) -> Self {
        if holds {
            Self::All(Vec::new())
        } else {
            Self::Any(Vec::new())
        }
    }

    fn holds(&self, at: i64) -> bool {
        match self {
            Self::From(start) => at >= *start,
            Self::All(terms) => terms.iter().all(|term| term.holds(at)),
            Self::Any(terms) => terms.iter().any(|term| term.holds(at)),
            Self::Not(term) => !term.holds(at),
        }
    }

    fn edges(&self) -> Vec<i64> {
        match self {
            Self::From(start) => vec![*start],
            Self::All(terms) | Self::Any(terms) => terms.iter().flat_map(Self::edges).collect(),
            Self::Not(term) => term.edges(),
        }
    }

    pub(super) fn is_active(&self, dates: &mut DateBoundaries) -> bool {
        let now = dates.observed_at.0;
        let active = self.holds(now);
        // One part of a condition can change without changing the result: the
        // midnight before a dated hour does not start its price. Only an edge
        // that flips the whole condition is a boundary.
        let next = self
            .edges()
            .into_iter()
            .filter(|&edge| edge > now && self.holds(edge) != active)
            .min();
        if let Some(next) = next {
            dates.record(next);
        }
        active
    }
}

/// Drop the parts of a condition that hold for every price served here. `None`
/// means nothing is left to decide, so the rule always applies. An empty
/// condition is returned unchanged: it states no `batch` to resolve.
pub(super) fn for_ordinary_request(mut when: Object<'_>) -> Option<Object<'_>> {
    if when.0.is_empty() {
        return Some(when);
    }
    when.0
        .retain(|(key, value)| settled_by_batch(key, value) != Some(true));
    (!when.0.is_empty()).then_some(when)
}

/// The result of a condition member that `batch` alone decides. Batch prices
/// are never served, so every served price is for a request with `batch` false.
fn settled_by_batch(key: &str, value: &RawValue) -> Option<bool> {
    match key {
        "batch" => match operator("batch", value).ok()? {
            (op, batch) if op == "equals" => serde_json::from_str::<bool>(batch.get())
                .ok()
                .map(|batch| !batch),
            _ => None,
        },
        "all" | "any" => {
            let terms: Vec<Object<'_>> = serde_json::from_str(value.get()).ok()?;
            let decisive = key == "any";
            settled(terms.iter().map(settled_condition), decisive)
        }
        "not" => settled_condition(&Object::parse(value).ok()?).map(|holds| !holds),
        _ => None,
    }
}

fn settled_condition(when: &Object<'_>) -> Option<bool> {
    let members = when.0.iter();
    settled(
        members.map(|(key, value)| settled_by_batch(key, value)),
        false,
    )
}

/// One `decisive` term settles the whole list: false for a conjunction, true
/// for a disjunction. Otherwise every term must be settled. An empty list names
/// no `batch`, so it is not settled by one.
fn settled(terms: impl Iterator<Item = Option<bool>>, decisive: bool) -> Option<bool> {
    let terms: Vec<_> = terms.collect();
    if terms.contains(&Some(decisive)) {
        return Some(decisive);
    }
    (!terms.is_empty() && terms.iter().all(Option::is_some)).then_some(!decisive)
}

pub(super) fn parse_multiplier(when: &Object<'_>) -> Result<(Parsed, Option<DateGate>), String> {
    if let [(key, date)] = when.0.as_slice() {
        if key == "date" {
            return date_gate(date).map(|gate| (Parsed::Date(gate), None));
        }
    }
    if let Some(gate) = fixed_schedule(when) {
        return Ok((Parsed::Date(gate), None));
    }
    if let [(key, _)] = when.0.as_slice() {
        if matches!(key.as_str(), "all" | "any") {
            return Err(format!("unsupported condition {key}"));
        }
    }
    if let [(first, left), (second, right)] = when.0.as_slice() {
        // The date only selects the active factor; the service tier still
        // supplies the entire served rate condition.
        let (tier, date) = match (first.as_str(), second.as_str()) {
            ("service_tier", "date") => (left, right),
            ("date", "service_tier") => (right, left),
            _ => return parse(when).map(|parsed| (parsed, None)),
        };
        let (op, value) = operator("service_tier", tier)?;
        let name = service_tier(&op, value)?;
        let gate = date_gate(date)?;
        return Ok((Parsed::Rate(RateCondition::Mode { name }), Some(gate)));
    }
    parse(when).map(|parsed| (parsed, None))
}

/// Read a combination of `date` and `utc_hours` predicates that changes only at
/// fixed instants. `None` leaves the condition to the caller's refusal.
fn fixed_schedule(when: &Object<'_>) -> Option<DateGate> {
    // Without an instant there is no schedule. An empty `any` has none, and
    // neither has a rule only for batch requests, which is an unserved price.
    schedule(when, None).filter(|gate| !gate.edges().is_empty())
}

/// `day` is the UTC midnight of a `date equals` that an enclosing condition
/// already requires. An hour with no such day recurs daily, so no single
/// observed value is right for the whole day and it is not a fixed schedule.
fn schedule(when: &Object<'_>, day: Option<i64>) -> Option<DateGate> {
    if let Some(holds) = settled_condition(when) {
        return Some(DateGate::constant(holds));
    }
    let day = required_day(when).or(day);
    let terms = when.0.iter().map(|(key, value)| {
        if let Some(holds) = settled_by_batch(key, value) {
            return Some(DateGate::constant(holds));
        }
        match key.as_str() {
            "date" => date_gate(value).ok(),
            "utc_hours" => hours_gate(value, day?),
            "all" => schedules(value, day).map(DateGate::All),
            "any" => schedules(value, day).map(DateGate::Any),
            "not" => {
                let term = schedule(&Object::parse(value).ok()?, day)?;
                Some(DateGate::Not(Box::new(term)))
            }
            _ => None,
        }
    });
    terms.collect::<Option<_>>().map(DateGate::All)
}

fn schedules(raw: &RawValue, day: Option<i64>) -> Option<Vec<DateGate>> {
    serde_json::from_str::<Vec<Object<'_>>>(raw.get())
        .ok()?
        .iter()
        .map(|when| schedule(when, day))
        .collect()
}

/// The day a condition cannot hold outside of. Members of an `all` belong to
/// the same conjunction; members of an `any` or a `not` do not.
fn required_day(when: &Object<'_>) -> Option<i64> {
    when.0.iter().find_map(|(key, value)| match key.as_str() {
        "date" => match operator("date", value).ok()? {
            (op, day) if op == "equals" => parse_date_ms(day),
            _ => None,
        },
        "all" => serde_json::from_str::<Vec<Object<'_>>>(value.get())
            .ok()?
            .iter()
            .find_map(required_day),
        _ => None,
    })
}

/// The hours of one day. The upstream schema compares "HH:MM" strings, so a
/// time stands for its whole minute, as a date stands for its whole day.
fn hours_gate(predicate: &RawValue, day: i64) -> Option<DateGate> {
    let (op, value) = operator("utc_hours", predicate).ok()?;
    if op == "in" {
        let minutes: Vec<&RawValue> = serde_json::from_str(value.get()).ok()?;
        let spans = minutes.into_iter().map(|raw| {
            let start = day + parse_time_ms(raw)?;
            Some(DateGate::span(start, start + MINUTE_MS))
        });
        return spans.collect::<Option<_>>().map(DateGate::Any);
    }
    let start = day + parse_time_ms(value)?;
    Some(comparison(&op)?(start, start + MINUTE_MS))
}

/// Whether only the time decides the condition for a served price, and it names
/// a date. A member that `batch` settles is not a request variant here.
pub(super) fn is_date_only(when: &Object<'_>) -> bool {
    fn time_only(when: &Object<'_>, saw_date: &mut bool) -> bool {
        if settled_condition(when).is_some() {
            return true;
        }
        when.0.iter().all(|(key, value)| {
            if settled_by_batch(key, value).is_some() {
                return true;
            }
            match key.as_str() {
                "date" => {
                    *saw_date = true;
                    true
                }
                "utc_hours" | "utc_days" => true,
                "all" | "any" => serde_json::from_str::<Vec<Object<'_>>>(value.get())
                    .is_ok_and(|terms| terms.iter().all(|term| time_only(term, saw_date))),
                "not" => Object::parse(value).is_ok_and(|term| time_only(&term, saw_date)),
                _ => false,
            }
        })
    }

    let mut saw_date = false;
    time_only(when, &mut saw_date) && saw_date
}

/// Read an override's condition. Besides a single condition, an override may
/// state the price of one service level above one context threshold. A
/// multiplier with both stays refused: its factor is not a price.
pub(super) fn parse_override(when: &Object<'_>) -> Result<Parsed, String> {
    let [(first, left), (second, right)] = when.0.as_slice() else {
        return parse(when);
    };
    let (context, tier) = match (first.as_str(), second.as_str()) {
        ("context", "service_tier") => (left, right),
        ("service_tier", "context") => (right, left),
        _ => return parse(when),
    };
    let (op, value) = operator("context", context)?;
    let tokens = context_threshold(&op, value)?;
    let (op, value) = operator("service_tier", tier)?;
    let name = service_tier(&op, value)?;
    Ok(Parsed::Rate(RateCondition::ModeAboveContext {
        tokens,
        name,
    }))
}

pub(super) fn parse(when: &Object<'_>) -> Result<Parsed, String> {
    let [(key, predicate)] = when.0.as_slice() else {
        return if when.0.is_empty() {
            Ok(Parsed::Rate(RateCondition::Always))
        } else {
            Err(format!("combined conditions: {}", describe(when)))
        };
    };
    let (op, value) = operator(key, predicate)?;
    match (key.as_str(), op.as_str()) {
        ("context", _) => Ok(Parsed::Rate(RateCondition::MinContextTokens {
            tokens: context_threshold(&op, value)?,
        })),
        ("service_tier", _) => Ok(Parsed::Rate(RateCondition::Mode {
            name: service_tier(&op, value)?,
        })),
        ("date", "gt" | "gte") => date_gate(predicate).map(Parsed::Date),
        _ => Err(format!("unsupported condition {key} ({op})")),
    }
}

fn context_threshold(op: &str, value: &RawValue) -> Result<u64, String> {
    if !matches!(op, "gt" | "gte") {
        return Err(format!("unsupported context operator {op}"));
    }
    // Both spellings describe an integer-token boundary. The fact key's
    // threshold is exclusive, not the first count in the band.
    serde_json::from_str::<u64>(value.get())
        .ok()
        .and_then(|n| n.checked_sub(u64::from(op == "gte")))
        .filter(|&n| n > 0)
        .ok_or_else(|| {
            format!(
                "context {op} {} has no positive exclusive threshold",
                value.get()
            )
        })
}

fn operator<'a>(key: &str, predicate: &'a RawValue) -> Result<(String, &'a RawValue), String> {
    let fields = Object::parse(predicate)
        .map_err(|_| format!("{key} predicate is not an object: {}", predicate.get()))?;
    match <[_; 1]>::try_from(fields.0) {
        Ok([(op, value)]) => Ok((op, value)),
        Err(_) => Err(format!("{key} requires one operator: {}", predicate.get())),
    }
}

fn service_tier(op: &str, value: &RawValue) -> Result<String, String> {
    if op != "equals" {
        return Err(format!("unsupported service_tier operator {op}"));
    }
    read_name(value).ok_or_else(|| format!("invalid service_tier: {}", value.get()))
}

/// The upstream schema says "Strings compare lexicographically, so ISO dates
/// (`date`) and "HH:MM" times work." The other side of the comparison is today's
/// UTC date, so a date names a whole day, not its midnight: `gt` starts when
/// that day is over and `equals` lasts all of it.
fn date_gate(predicate: &RawValue) -> Result<DateGate, String> {
    let (op, value) = operator("date", predicate)?;
    if op == "in" {
        let values: Vec<&RawValue> = serde_json::from_str(value.get())
            .map_err(|_| format!("date in requires an array: {}", value.get()))?;
        let days = values
            .into_iter()
            .map(|raw| date_ms(raw).map(|day| DateGate::span(day, day + DAY_MS)));
        return days.collect::<Result<_, _>>().map(DateGate::Any);
    }
    let gate = comparison(&op).ok_or_else(|| format!("unsupported condition date ({op})"))?;
    let day = date_ms(value)?;
    Ok(gate(day, day + DAY_MS))
}

/// Compare the clock with a published day or minute, given its start and its
/// exclusive end.
fn comparison(op: &str) -> Option<fn(i64, i64) -> DateGate> {
    let gate: fn(i64, i64) -> DateGate = match op {
        "gt" => |_, end| DateGate::From(end),
        "gte" => |start, _| DateGate::From(start),
        "lt" => |start, _| DateGate::before(start),
        "lte" => |_, end| DateGate::before(end),
        "equals" => DateGate::span,
        _ => return None,
    };
    Some(gate)
}

fn date_ms(raw: &RawValue) -> Result<i64, String> {
    parse_date_ms(raw).ok_or_else(|| format!("invalid date: {}", raw.get()))
}

fn parse_date_ms(raw: &RawValue) -> Option<i64> {
    let value = serde_json::from_str::<String>(raw.get()).ok()?;
    let [a, b, c, d, b'-', e, f, b'-', g, h] = value.as_bytes() else {
        return None;
    };
    let year = digits(&[*a, *b, *c, *d])?;
    let month = time::Month::try_from(digits(&[*e, *f])? as u8).ok()?;
    let day = digits(&[*g, *h])? as u8;
    let date = time::Date::from_calendar_date(year, month, day).ok()?;
    Some(date.midnight().assume_utc().unix_timestamp() * 1_000)
}

fn parse_time_ms(raw: &RawValue) -> Option<i64> {
    let value = serde_json::from_str::<String>(raw.get()).ok()?;
    let [a, b, b':', c, d] = value.as_bytes() else {
        return None;
    };
    let hour = digits(&[*a, *b]).filter(|&hour| hour < 24)?;
    let minute = digits(&[*c, *d]).filter(|&minute| minute < 60)?;
    Some(i64::from(60 * hour + minute) * MINUTE_MS)
}

fn digits(bytes: &[u8]) -> Option<i32> {
    bytes.iter().try_fold(0, |n, &digit| {
        digit
            .is_ascii_digit()
            .then(|| 10 * n + i32::from(digit - b'0'))
    })
}

pub(super) fn read_name(raw: &RawValue) -> Option<String> {
    serde_json::from_str::<String>(raw.get())
        .ok()
        .filter(|name| is_servable_mode_name(name))
}

fn describe(when: &Object<'_>) -> String {
    when.0
        .iter()
        .map(|(key, value)| format!("{key}: {}", value.get()))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Decimal {
    coefficient: u128,
    power: i128,
}

impl Decimal {
    pub(super) fn parse(raw: &RawValue) -> Result<Self, String> {
        let number = serde_json::from_str::<Number>(raw.get()).map_err(|e| e.to_string())?;
        Self::from_number(&number)
    }

    fn from_number(number: &Number) -> Result<Self, String> {
        let invalid = || format!("decimal out of range: {number}");
        let (negative, digits, power) = exact_decimal_key(number.as_str()).ok_or_else(invalid)?;
        if negative {
            return Err(format!("negative price or factor: {number}"));
        }
        let coefficient = if digits.is_empty() {
            0
        } else {
            digits.parse().map_err(|_| invalid())?
        };
        Ok(Self { coefficient, power })
    }

    pub(super) fn product(self, rhs: Self) -> Result<Self, String> {
        if self.coefficient == 0 || rhs.coefficient == 0 {
            return Ok(Self {
                coefficient: 0,
                power: 0,
            });
        }
        let overflow = || "decimal product out of range".to_owned();
        let mut coefficient = self
            .coefficient
            .checked_mul(rhs.coefficient)
            .ok_or_else(overflow)?;
        let mut power = self.power.checked_add(rhs.power).ok_or_else(overflow)?;
        while coefficient % 10 == 0 {
            coefficient /= 10;
            power = power.checked_add(1).ok_or_else(overflow)?;
        }
        Ok(Self { coefficient, power })
    }

    pub(super) fn literal(self) -> String {
        format!("{}e{}", self.coefficient, self.power)
    }
}

pub(super) fn factor_at<'a>(
    factor: &'a RawValue,
    path: &str,
    ttl: Option<&str>,
) -> Option<&'a RawValue> {
    let mut node = factor;
    for key in path.split('.').chain(ttl) {
        let Ok(branch) = Object::parse(node) else {
            return Some(node);
        };
        node = branch.raw(key)?;
    }
    if Object::parse(node).is_ok() {
        None
    } else {
        Some(node)
    }
}
