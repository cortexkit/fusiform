//! Close-id suggestions for refusals on a model id Model Catalog doesn't know.
//!
//! An operator who types `anthropic/claude-sonnet-5.6` when the id is
//! `anthropic/claude-sonnet-5-6` shouldn't need to guess whether a version dot
//! belongs. Everything here is pure and runs only on a refusal path, over model
//! ids the caller already has in hand or reads from the store for that refusal.

use std::collections::BTreeSet;

const MAX_SUGGESTIONS: usize = 3;
/// Two edits cover a wrong digit, a doubled letter, or a transposition's worth
/// of difference without pulling in a different model's id.
const MAX_EDIT_DISTANCE: usize = 2;
/// Bounds how much of a caller's input a refusal echoes back.
const MAX_ECHO_CHARS: usize = 120;

/// Case and separator spelling, folded away: `.`, `-`, `_`, `:`, `/` and
/// capital letters all disappear, leaving the letters and digits of the id.
fn normalize(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// The part after the provider prefix, or the whole value when it has none.
fn without_provider(value: &str) -> &str {
    value.split_once('/').map_or(value, |(_, rest)| rest)
}

/// Up to three existing ids close to `typed`: normalized matches first (with
/// or without the provider prefix on either side), then by edit distance.
pub(super) fn suggestions(typed: &str, candidates: &BTreeSet<String>) -> Vec<String> {
    let typed_full = normalize(typed);
    let typed_short = normalize(without_provider(typed));
    let typed_forms: Vec<&str> = [&typed_full, &typed_short]
        .into_iter()
        .map(String::as_str)
        .filter(|form| !form.is_empty())
        .collect();

    let mut normalized_matches = Vec::new();
    let mut edit_matches: Vec<(usize, &str)> = Vec::new();
    for candidate in candidates {
        let cand_full = normalize(candidate);
        let cand_short = normalize(without_provider(candidate));
        if typed_forms
            .iter()
            .any(|form| *form == cand_full || *form == cand_short)
        {
            normalized_matches.push(candidate.as_str());
            continue;
        }
        let mut best: Option<usize> = None;
        for typed_form in &typed_forms {
            for cand_form in [&cand_full, &cand_short] {
                if let Some(distance) = edit_distance(typed_form, cand_form, MAX_EDIT_DISTANCE) {
                    best = Some(best.map_or(distance, |old| old.min(distance)));
                }
            }
        }
        if let Some(distance) = best {
            edit_matches.push((distance, candidate.as_str()));
        }
    }
    edit_matches.sort_unstable();
    normalized_matches.extend(edit_matches.into_iter().map(|(_, id)| id));
    normalized_matches.truncate(MAX_SUGGESTIONS);
    normalized_matches.into_iter().map(str::to_owned).collect()
}

/// Levenshtein distance capped at `max`. `None` when the distance exceeds `max`,
/// without doing work proportional to a long input: the length filter rules
/// out inputs of very different lengths before any row is computed.
fn edit_distance(a: &str, b: &str, max: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        let mut row_min = curr[0];
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
            row_min = row_min.min(curr[j + 1]);
        }
        // Row minima are non-decreasing, so no later row can come back under max.
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    (prev[b.len()] <= max).then_some(prev[b.len()])
}

/// The refusal text for an unknown model. `provider`, when given (as on
/// `catalog.get` and `catalog.history`), is a provider already confirmed to
/// exist and is also the provider to list when nothing is close.
pub(super) fn message(typed: &str, suggestions: &[String], provider: Option<&str>) -> String {
    let mut echoed: String = typed.chars().take(MAX_ECHO_CHARS).collect();
    if typed.chars().count() > MAX_ECHO_CHARS {
        echoed.push('…');
    }
    let mut out = format!("Model Catalog doesn't know model {echoed:?}");
    let provider_repeated = provider.is_some_and(|p| {
        typed
            .strip_prefix(p)
            .is_some_and(|rest| rest.starts_with('/'))
    });
    if let Some(provider) = provider.filter(|_| !provider_repeated) {
        out.push_str(&format!(" under provider {provider:?}"));
    }
    out.push('.');
    match suggestions {
        [] => {
            let from_typed = typed
                .split_once('/')
                .and_then(|(head, _)| clean_provider(head));
            let lookup = match provider.and_then(clean_provider).or(from_typed) {
                Some(provider) => format!("ck models get --provider {provider}"),
                None => "ck models get".to_owned(),
            };
            out.push_str(&format!(" To find the right id, run: {lookup}"));
        }
        [one] => {
            out.push_str(&format!(" Did you mean {one:?}?"));
        }
        many => {
            let list = many
                .iter()
                .map(|id| format!("{id:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(" Did you mean one of these: {list}?"));
        }
    }
    out
}

fn clean_provider(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn separator_and_case_fold_matches_come_first() {
        let candidates = set(&[
            "anthropic/claude-sonnet-5-6",
            "anthropic/claude-sonnet-5-60",
            "xai/grok-4.7",
        ]);
        // Normalized-equal candidates come before an edit-distance-1 neighbour,
        // and close neighbours fill the remaining slots up to three.
        assert_eq!(
            suggestions("anthropic/claude-sonnet-5.6", &candidates),
            strings(&[
                "anthropic/claude-sonnet-5-6",
                "anthropic/claude-sonnet-5-60"
            ])
        );
        assert_eq!(
            suggestions(
                "anthropic:Claude_Sonnet_5-6",
                &set(&["anthropic/claude-sonnet-5-6"])
            ),
            strings(&["anthropic/claude-sonnet-5-6"])
        );
    }

    #[test]
    fn provider_prefix_is_optional_on_either_side() {
        let candidates = set(&["anthropic/claude-sonnet-5-6"]);
        assert_eq!(
            suggestions("claude-sonnet-5.6", &candidates),
            strings(&["anthropic/claude-sonnet-5-6"])
        );
        assert_eq!(
            suggestions("anthropic/claude-sonnet-5.6", &candidates),
            strings(&["anthropic/claude-sonnet-5-6"])
        );
    }

    #[test]
    fn edit_distance_has_a_strict_limit_and_caps_at_three() {
        // Distance 1 on normalized forms, ordered by distance then id.
        let candidates = set(&[
            "xai/grok-4.6",
            "xai/grok-4.8",
            "xai/grok-4.7",
            "xai/grok-4.5",
            "xai/grok-4.0",
        ]);
        let got = suggestions("xai/grok-4.6", &candidates);
        assert_eq!(got.len(), 3, "never more than three: {got:?}");

        // Distance 2 from sonnet-5-6; distance 3 must not be offered.
        let near = set(&["anthropic/claude-sonnet-5-6"]);
        assert_eq!(
            suggestions("anthropic/claude-sonnet-5-7", &near),
            strings(&["anthropic/claude-sonnet-5-6"])
        );
        assert!(suggestions("anthropic/claude-opus-4-5", &near).is_empty());
        assert!(suggestions("zzzz/quux-9999", &near).is_empty());
    }

    #[test]
    fn long_and_control_inputs_stay_bounded_and_single_line() {
        let candidates = set(&["anthropic/claude-sonnet-5-6"]);
        let long = format!("anthropic/{}", "a".repeat(500_000));
        assert!(suggestions(&long, &candidates).is_empty());
        let text = message(&long, &[], Some("anthropic"));
        assert!(text.len() < 400, "echo must be capped: {}", text.len());
        assert!(text.contains("ck models get --provider anthropic"));

        let odd = "anthropic/x\n\u{1b}[31m\"\\";
        let text = message(odd, &[], None);
        assert!(!text.contains('\n') && !text.contains('\u{1b}'));
        assert!(text.contains("ck models get"), "{text}");
    }
}
