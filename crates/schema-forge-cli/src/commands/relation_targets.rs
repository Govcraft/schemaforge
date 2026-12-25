//! Find relations whose target schema does not exist.
//!
//! A mistyped target (`owner: -> Persn`) is syntactically valid, so the parser
//! accepts it. Persisting one leaves a schema whose foreign key can never be
//! installed, which then fails every later migration and server start. The
//! commands that write to a database therefore refuse it up front, matching
//! the HTTP schema routes, while the offline `parse` command only warns: the
//! target may already be registered in a database it cannot see.

use std::collections::BTreeSet;
use std::fmt;

use schema_forge_core::types::{FieldType, SchemaDefinition};

/// Suggest a name only when it is a plausible typo of the missing one.
const MIN_SUGGESTION_SIMILARITY: f64 = 0.8;

/// A relation field pointing at a schema that is not defined anywhere known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingTarget {
    schema: String,
    field: String,
    target: String,
    suggestion: Option<String>,
}

impl fmt::Display for MissingTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{} points to '{}', which is not defined",
            self.schema, self.field, self.target
        )?;
        if let Some(suggestion) = &self.suggestion {
            write!(f, " (did you mean '{suggestion}'?)")?;
        }
        Ok(())
    }
}

/// Names of the schemas `serve` registers itself, such as `User`.
pub(crate) fn system_schema_names() -> BTreeSet<String> {
    schema_forge_core::system_schemas::all_system_schemas()
        .into_iter()
        .filter_map(|source| schema_forge_dsl::parse(source).ok())
        .flatten()
        .map(|schema| schema.name.to_string())
        .collect()
}

/// Return every relation in `schemas` whose target is absent from `known`.
///
/// `known` must include the names in `schemas` themselves.
pub(crate) fn find_missing(
    schemas: &[SchemaDefinition],
    known: &BTreeSet<String>,
) -> Vec<MissingTarget> {
    let mut missing = Vec::new();
    for schema in schemas {
        for field in &schema.fields {
            let FieldType::Relation { target, .. } = &field.field_type else {
                continue;
            };
            if known.contains(target.as_str()) {
                continue;
            }
            missing.push(MissingTarget {
                schema: schema.name.to_string(),
                field: field.name.to_string(),
                target: target.to_string(),
                suggestion: closest(target.as_str(), known),
            });
        }
    }
    missing
}

fn closest(name: &str, known: &BTreeSet<String>) -> Option<String> {
    known
        .iter()
        .map(|candidate| (strsim::jaro_winkler(name, candidate), candidate))
        .filter(|(score, _)| *score >= MIN_SUGGESTION_SIMILARITY)
        .max_by(|(left, _), (right, _)| left.total_cmp(right))
        .map(|(_, candidate)| candidate.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing(source: &str) -> Vec<String> {
        let schemas = schema_forge_dsl::parse(source).unwrap();
        let mut known = system_schema_names();
        known.extend(schemas.iter().map(|schema| schema.name.to_string()));
        find_missing(&schemas, &known)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn typo_is_reported_with_the_closest_name() {
        assert_eq!(
            missing("schema Task { owner: -> Persn }\nschema Person { name: text }"),
            ["Task.owner points to 'Persn', which is not defined (did you mean 'Person'?)"]
        );
    }

    #[test]
    fn unrelated_name_gets_no_suggestion() {
        assert_eq!(
            missing("schema Task { items: -> Zebra[] }"),
            ["Task.items points to 'Zebra', which is not defined"]
        );
    }

    #[test]
    fn batch_self_and_system_targets_are_known() {
        assert!(missing(
            "schema Task { parent: -> Task owner: -> User tag: -> Tag }\nschema Tag { name: text }"
        )
        .is_empty());
    }
}
