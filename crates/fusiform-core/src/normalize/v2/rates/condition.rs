use serde_json::{value::RawValue, Number};

use super::super::raw::Object;
use crate::normalize::{exact_decimal_key, is_servable_mode_name};
use crate::RateCondition;

pub(super) enum Parsed {
    Rate(RateCondition),
    Date(i64),
}

pub(super) enum DateGate {
    From(i64),
    Before(i64),
}

pub(super) fn parse_multiplier(when: &Object<'_>) -> Result<(Parsed, Option<DateGate>), String> {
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
        let (op, value) = operator("date", date)?;
        let gate = match op.as_str() {
            "gt" | "gte" => DateGate::From(date_boundary_ms(&op, value)?),
            "lt" => DateGate::Before(date_boundary_ms(&op, value)?),
            _ => return Err(format!("unsupported condition date ({op})")),
        };
        return Ok((Parsed::Rate(RateCondition::Mode { name }), Some(gate)));
    }
    parse(when).map(|parsed| (parsed, None))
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
        ("context", "gt" | "gte") => {
            // Both spellings describe an integer-token boundary. The fact
            // key's threshold is exclusive, not the first count in the band.
            let tokens = serde_json::from_str::<u64>(value.get())
                .ok()
                .and_then(|n| n.checked_sub(u64::from(op == "gte")))
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    format!(
                        "context {op} {} has no positive exclusive threshold",
                        value.get()
                    )
                })?;
            Ok(Parsed::Rate(RateCondition::MinContextTokens { tokens }))
        }
        ("service_tier", _) => Ok(Parsed::Rate(RateCondition::Mode {
            name: service_tier(&op, value)?,
        })),
        ("date", "gt" | "gte") => Ok(Parsed::Date(date_boundary_ms(&op, value)?)),
        ("context", _) => Err(format!("unsupported {key} operator {op}")),
        _ => Err(format!("unsupported condition {key} ({op})")),
    }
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

fn date_boundary_ms(op: &str, value: &RawValue) -> Result<i64, String> {
    let at = date_ms(value).ok_or_else(|| format!("invalid date: {}", value.get()))?;
    Ok(at + i64::from(op == "gt"))
}

fn date_ms(raw: &RawValue) -> Option<i64> {
    let value = serde_json::from_str::<String>(raw.get()).ok()?;
    let [a, b, c, d, b'-', e, f, b'-', g, h] = value.as_bytes() else {
        return None;
    };
    let digits = |bytes: &[u8]| {
        bytes.iter().try_fold(0_i32, |n, &digit| {
            digit
                .is_ascii_digit()
                .then(|| 10 * n + i32::from(digit - b'0'))
        })
    };
    let year = digits(&[*a, *b, *c, *d])?;
    let month = time::Month::try_from(digits(&[*e, *f])? as u8).ok()?;
    let day = digits(&[*g, *h])? as u8;
    let date = time::Date::from_calendar_date(year, month, day).ok()?;
    Some(date.midnight().assume_utc().unix_timestamp() * 1_000)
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
