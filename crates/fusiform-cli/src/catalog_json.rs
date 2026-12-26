use std::io;

use fusiform_protocol::CatalogGetResponse;
use serde::ser::{Error as _, SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};

pub(super) fn write(out: &mut impl io::Write, response: &CatalogGetResponse) -> io::Result<()> {
    serde_json::to_writer_pretty(&mut *out, &SortedCatalog(response))?;
    writeln!(out)
}

/// Keep the CLI's alphabetical JSON object order without copying the catalog.
/// Model identities, fact keys and JSON fact values are already sorted maps.
struct SortedCatalog<'a>(&'a CatalogGetResponse);

impl Serialize for SortedCatalog<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let CatalogGetResponse {
            aliased,
            billing_rules,
            canonical_links,
            catalog_version,
            curated,
            fact_overrides,
            login_methods,
            models,
            next_page_token,
            overrides,
            plane,
            quality_scores,
            resolved_at_ms,
            retired,
            source,
            speed_twins,
            time_windows,
            trust_id,
            uncertain,
            wire_corrections,
            withheld,
        } = self.0;
        let mut map = serializer.serialize_map(None)?;
        macro_rules! rows {
            ($field:ident) => {
                if !$field.is_empty() {
                    map.serialize_entry(stringify!($field), &SortedRows($field))?;
                }
            };
        }
        macro_rules! optional {
            ($field:ident) => {
                if let Some(value) = $field {
                    map.serialize_entry(
                        stringify!($field),
                        &serde_json::to_value(value).map_err(S::Error::custom)?,
                    )?;
                }
            };
        }
        rows!(aliased);
        rows!(billing_rules);
        rows!(canonical_links);
        map.serialize_entry("catalog_version", catalog_version)?;
        rows!(curated);
        rows!(fact_overrides);
        rows!(login_methods);
        map.serialize_entry("models", models)?;
        optional!(next_page_token);
        rows!(overrides);
        optional!(plane);
        optional!(quality_scores);
        map.serialize_entry("resolved_at_ms", resolved_at_ms)?;
        rows!(retired);
        map.serialize_entry("source", source)?;
        rows!(speed_twins);
        rows!(time_windows);
        optional!(trust_id);
        rows!(uncertain);
        rows!(wire_corrections);
        rows!(withheld);
        map.end()
    }
}

// Disclosure rows are structs, not sorted maps. Sort one row's fields at a
// time so nested object keys are alphabetical, too.
struct SortedRows<'a, T>(&'a [T]);

impl<T: Serialize> Serialize for SortedRows<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for row in self.0 {
            seq.serialize_element(&serde_json::to_value(row).map_err(S::Error::custom)?)?;
        }
        seq.end()
    }
}
