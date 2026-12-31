use miette::{Diagnostic, NamedSource, SourceSpan};
use schema_forge_dsl::{
    line_col_at, DslError, FIELD_ANNOTATIONS, MODIFIERS, SCHEMA_ANNOTATIONS, TYPE_NAMES,
};

/// A diagnostic wrapping a `DslError` for rich miette rendering.
///
/// Provides source code highlighting, span labels, and actionable suggestions
/// when rendering parse errors in human-readable mode.
///
/// The module-level `#[allow(unused_assignments)]` in main.rs is required
/// because miette's derive macro generates assignment patterns that rustc
/// flags as unused.
#[derive(Debug, thiserror::Error, Diagnostic)]
#[error("{message}")]
pub struct SchemaDiagnostic {
    #[source_code]
    src: NamedSource<String>,

    #[label("{label}")]
    span: SourceSpan,

    message: String,
    label: String,

    #[help]
    suggestion: Option<String>,
}

/// A mistake in plain words.
struct Explanation {
    message: String,
    label: String,
    suggestion: Option<String>,
}

fn explanation(
    message: impl Into<String>,
    label: impl Into<String>,
    suggestion: impl Into<Option<String>>,
) -> Explanation {
    Explanation {
        message: message.into(),
        label: label.into(),
        suggestion: suggestion.into(),
    }
}

/// Convert a `DslError` into a miette `SchemaDiagnostic`.
pub fn dsl_error_to_diagnostic(error: &DslError, source: &str, filename: &str) -> SchemaDiagnostic {
    let (start, end) = locate(error, source);
    let Explanation {
        message,
        label,
        suggestion,
    } = explain(error, source);
    SchemaDiagnostic {
        src: NamedSource::new(filename, source.to_string()),
        span: (start, end - start).into(),
        message,
        label,
        suggestion,
    }
}

/// Describe parse errors as data, for tools and language models.
///
/// Lines and columns count from 1, columns in characters. The end is exclusive.
pub fn diagnostics_json(errors: &[DslError], source: &str) -> Vec<serde_json::Value> {
    errors
        .iter()
        .map(|error| {
            let (start, end) = locate(error, source);
            let (line, column) = line_col_at(source, start);
            let (end_line, end_column) = line_col_at(source, end);
            let explained = explain(error, source);
            serde_json::json!({
                "message": explained.message,
                "line": line,
                "column": column,
                "end_line": end_line,
                "end_column": end_column,
                "label": explained.label,
                "suggestion": explained.suggestion,
            })
        })
        .collect()
}

/// Describe parse errors as one tab-separated line each.
pub fn diagnostics_plain(errors: &[DslError], source: &str, filename: &str) -> Vec<String> {
    errors
        .iter()
        .map(|error| {
            let (line, column) = line_col_at(source, locate(error, source).0);
            let explained = explain(error, source);
            let suggestion = explained
                .suggestion
                .map(|text| format!(" {text}"))
                .unwrap_or_default();
            format!(
                "{filename}\terror\t{line}:{column}: {}.{suggestion}",
                explained.message
            )
        })
        .collect()
}

/// The byte range of a mistake.
fn locate(error: &DslError, source: &str) -> (usize, usize) {
    let Some(span) = error.span() else {
        // The input ended too early: point at its last visible character.
        let end = source.trim_end().len();
        let start = source[..end]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index);
        return (start, end);
    };
    let end = span.end.min(source.len());
    // These know the position inside the rule's quoted expression.
    let start = match error {
        DslError::InvalidCelExpression { line, column, .. }
        | DslError::RuleTypeError { line, column, .. }
        | DslError::CrossEntityReadNotAllowedInRole { line, column, .. }
        | DslError::CrossEntityReadUnknownRelation { line, column, .. }
        | DslError::CrossEntityReadToMany { line, column, .. } => {
            offset_of(source, *line, *column).unwrap_or(span.start)
        }
        _ => span.start,
    };
    (start.min(end), end)
}

/// The byte offset of a line and column that both count from 1.
fn offset_of(source: &str, line: usize, column: usize) -> Option<usize> {
    let line_start = source
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum::<usize>();
    let rest = source.get(line_start..)?;
    rest.char_indices()
        .map(|(index, _)| index)
        .chain([rest.len()])
        .nth(column.checked_sub(1)?)
        .map(|index| line_start + index)
}

/// Say what is wrong and, where it is known, how to fix it.
fn explain(error: &DslError, source: &str) -> Explanation {
    match error {
        DslError::InvalidToken { span } => {
            let text = source.get(span.start..span.end).unwrap_or_default();
            let suggestion = match text.chars().next() {
                Some('\'') => "Strings use double quotes, such as \"active\".",
                Some('"') => "Close the string with a double quote on the same line.",
                Some(';') => "Remove it. Each field goes on its own line, with no separator.",
                Some('?') => "Remove it. Fields are optional unless they are marked `required`.",
                Some('#') => "Comments start with `//`.",
                _ => "Check for typos or unsupported characters.",
            };
            explanation(
                format!("invalid token '{text}'"),
                "unrecognized token",
                suggestion.to_string(),
            )
        }

        DslError::UnexpectedToken {
            expected, found, ..
        } => explanation(
            format!("unexpected token: expected {expected}, found {found}"),
            format!("expected {expected}"),
            unexpected_token_hint(error, expected, source),
        ),

        DslError::UnexpectedEndOfInput { expected } => explanation(
            format!("unexpected end of input: expected {expected}"),
            "input ended here",
            format!("Add {expected} to complete the definition."),
        ),

        DslError::InvalidSchemaName { name, .. } => explanation(
            format!("invalid schema name '{name}'"),
            "must be PascalCase [A-Z][a-zA-Z0-9]*",
            format!("Rename to '{}'.", to_pascal_case(name)),
        ),

        DslError::InvalidFieldName { name, .. } => explanation(
            format!("invalid field name '{name}'"),
            "must be snake_case [a-z][a-z0-9_]*",
            format!("Rename to '{}'.", to_snake_case(name)),
        ),

        DslError::DuplicateFieldName { name, .. } => explanation(
            format!("duplicate field name '{name}'"),
            "already defined above",
            "Remove the duplicate or rename one of the fields.".to_string(),
        ),

        DslError::DuplicateAnnotation { kind, .. } => explanation(
            format!("duplicate annotation '@{kind}'"),
            "already applied above",
            "Remove the duplicate annotation.".to_string(),
        ),

        DslError::EmptySchema { name, .. } => explanation(
            format!("schema '{name}' has no fields"),
            "empty schema body",
            "Add at least one field definition inside the braces.".to_string(),
        ),

        DslError::InvalidIntegerLiteral { text, .. } => explanation(
            format!("invalid integer literal '{text}'"),
            "expected a valid integer",
            format!("Use a whole number from {} to {}.", i64::MIN, i64::MAX),
        ),

        DslError::InvalidFloatLiteral { text, .. } => explanation(
            format!("invalid float literal '{text}'"),
            "expected a valid number",
            None,
        ),

        DslError::CoreSchemaError { source, .. } => explanation(
            format!("schema validation error: {source}"),
            "validation failed",
            None,
        ),

        DslError::EmptyEnumVariants { .. } => explanation(
            "enum has no variants",
            "empty variant list",
            "Provide at least one quoted string, e.g. enum(\"Active\", \"Inactive\")".to_string(),
        ),

        DslError::DuplicateEnumVariant { variant, .. } => explanation(
            format!("duplicate enum variant '{variant}'"),
            "already listed above",
            "Remove the duplicate variant.".to_string(),
        ),

        DslError::InvalidIntegerRange { min, max, .. } => explanation(
            format!("invalid integer range: min ({min}) > max ({max})"),
            "min must be <= max",
            format!("Swap the values: integer(min: {max}, max: {min})"),
        ),

        DslError::UnknownType { name, .. } => explanation(
            format!("unknown type '{name}'"),
            "not a type",
            type_hint(name),
        ),

        DslError::UnknownModifier { name, .. } => explanation(
            format!("unknown modifier '{name}'"),
            "not a modifier",
            modifier_hint(name),
        ),

        DslError::UnknownAnnotation { name, on_field, .. } => explanation(
            format!("unknown annotation '@{name}'"),
            "not an annotation here",
            annotation_hint(name, *on_field),
        ),

        DslError::UnknownWidgetType { value, valid, .. } => {
            unknown_value("widget type", value, valid)
        }
        DslError::UnknownFormatType { value, valid, .. } => {
            unknown_value("format type", value, valid)
        }
        DslError::UnknownEnumColor { value, valid, .. } => {
            unknown_value("enum color", value, valid)
        }
        DslError::UnknownListHint { value, valid, .. } => unknown_value("list hint", value, valid),
        DslError::UnknownExportFormat { value, valid, .. } => {
            unknown_value("export format", value, valid)
        }
        DslError::UnknownExportFlatten { value, valid, .. } => {
            unknown_value("flatten hint", value, valid)
        }
        DslError::UnknownEnumColorsVariant { variant, valid, .. } => unknown_value(
            "enum variant",
            variant,
            &valid.iter().map(String::as_str).collect::<Vec<_>>(),
        ),

        DslError::EnumColorsOnNonEnum { .. } => explanation(
            "@enum_colors can only be applied to an enum field",
            "this field is not an enum",
            "Remove the annotation, or change the field's type to enum(...).".to_string(),
        ),

        DslError::EmptyEnumColors { .. } => explanation(
            "@enum_colors has no entries",
            "no colors listed",
            "List at least one `variant: \"color\"` pair, or remove the annotation.".to_string(),
        ),

        DslError::DuplicateEnumColorsVariant { variant, .. } => explanation(
            format!("@enum_colors lists variant '{variant}' more than once"),
            "already listed above",
            "Remove the duplicate entry.".to_string(),
        ),

        DslError::MultiplePrimaryListHints {
            first_field,
            second_field,
            ..
        } => explanation(
            format!("fields '{first_field}' and '{second_field}' are both marked @list(primary)"),
            "second primary field",
            "Keep @list(primary) on one field and use @list(column) on the other.".to_string(),
        ),

        DslError::InvalidFileParam { message, .. } => explanation(
            format!("invalid file parameter: {message}"),
            "invalid file parameter",
            None,
        ),

        DslError::MapKeyNotString { found, .. } => explanation(
            format!("map keys must be `text`, found `{found}`"),
            "unsupported key type",
            "Use `text` as the key type, such as map<text, integer>.".to_string(),
        ),

        DslError::InvalidSizeLiteral { text, .. } => explanation(
            format!("invalid size literal '{text}'"),
            "expected a size",
            "Use a number of bytes or a quoted size such as \"10MB\" (B, KB, MB, GB, or TB)."
                .to_string(),
        ),

        DslError::UniqueOnUnsupportedType { field_type, .. } => explanation(
            format!("the 'unique' modifier cannot be applied to a {field_type} field"),
            "not allowed on this type",
            "Remove `unique`. It works on text, integer, float, datetime, duration, and enum \
             fields."
                .to_string(),
        ),

        DslError::InvalidCelExpression { message, .. } => explanation(
            format!("invalid expression: {message}"),
            "cannot be read as an expression",
            None,
        ),

        DslError::RuleTypeError { message, .. } => explanation(
            message.clone(),
            "rule type mismatch",
            "Adjust the expression so its result type matches the field type \
             (`@require` must be boolean; `@compute`/`@default` must be assignable \
             to the field)."
                .to_string(),
        ),

        DslError::CrossEntityReadNotAllowedInRole { role, relation, .. } => explanation(
            format!("'related.{relation}' is only allowed in @require, not in {role}"),
            "reads another record",
            "Check the value with @require, or set the field in a before_* hook.".to_string(),
        ),

        DslError::CrossEntityReadUnknownRelation { relation, .. } => explanation(
            format!("'related.{relation}' needs '{relation}' to be a to-one relation field"),
            "no such to-one relation",
            format!("Declare `{relation}: -> SchemaName` on this schema, or name an existing one."),
        ),

        DslError::CrossEntityReadToMany { relation, .. } => explanation(
            format!("'related.{relation}' is not supported: '{relation}' is a to-many relation"),
            "to-many relation",
            "Rules can only read to-one relations. Use a before_* hook.".to_string(),
        ),

        DslError::EmptyExportFormats { .. } => explanation(
            "@export has an empty `formats` list",
            "no formats listed",
            "List at least one of: csv, ndjson, xlsx, zip.".to_string(),
        ),

        DslError::MissingExportParam { param, .. } => explanation(
            format!("@export is missing the required `{param}` parameter"),
            format!("needs `{param}`"),
            "Write it as @export(formats: [csv], max_rows: 1000).".to_string(),
        ),

        DslError::ExportableWithoutExport { field, schema, .. } => explanation(
            format!("@exportable on field '{field}' needs @export on schema '{schema}'"),
            "export is not enabled",
            format!(
                "Add @export(formats: [csv], max_rows: 1000) before `schema {schema}`, or remove \
                 @exportable."
            ),
        ),

        // `DslError` is non-exhaustive.
        _ => explanation(error.to_string(), "error", None),
    }
}

fn unknown_value(kind: &str, value: &str, valid: &[&str]) -> Explanation {
    let list = format!("Use one of: {}.", valid.join(", "));
    explanation(
        format!("unknown {kind} '{value}'"),
        format!("not a known {kind}"),
        match closest(value, valid) {
            Some(name) => format!("Did you mean '{name}'? {list}"),
            None => list,
        },
    )
}

/// Suggest a name only when it is a plausible typo of `name`.
fn closest<'a>(name: &str, known: &[&'a str]) -> Option<&'a str> {
    const MIN_SIMILARITY: f64 = 0.8;
    known
        .iter()
        .map(|candidate| (strsim::jaro_winkler(name, candidate), *candidate))
        .filter(|(score, _)| *score >= MIN_SIMILARITY)
        .max_by(|(left, _), (right, _)| left.total_cmp(right))
        .map(|(_, candidate)| candidate)
}

fn unexpected_token_hint(error: &DslError, expected: &str, source: &str) -> Option<String> {
    let span = error.span()?;
    match source.get(span.start..span.end)? {
        "," if expected == "field name" => {
            Some("Remove the comma. Each field goes on its own line.".to_string())
        }
        _ if expected == "'}'" => {
            Some("Close the schema above with `}` before starting the next one.".to_string())
        }
        _ if expected == "'schema'" => Some(
            "Start a definition with `schema Name {`. Check for an extra `}` above.".to_string(),
        ),
        _ => None,
    }
}

/// The type to use instead of one that other languages have.
fn type_hint(name: &str) -> String {
    let list = format!("Use one of: {}.", TYPE_NAMES.join(", "));
    let replacement = match name.to_ascii_lowercase().as_str() {
        "string" | "str" | "varchar" | "char" | "email" | "url" | "uuid" => Some("text"),
        "markdown" | "html" => Some("richtext"),
        "int" | "bigint" | "smallint" | "int32" | "int64" | "uint" | "long" | "serial" => {
            Some("integer")
        }
        "number" | "decimal" | "double" | "real" | "numeric" | "money" | "currency" => {
            Some("float")
        }
        "bool" => Some("boolean"),
        "date" | "time" | "timestamp" | "timestamptz" => Some("datetime"),
        "interval" => Some("duration"),
        "blob" | "binary" => Some("bytes"),
        "jsonb" | "any" => Some("json"),
        "object" | "struct" => Some("composite"),
        "image" | "attachment" => Some("file"),
        lower => closest(lower, TYPE_NAMES),
    };
    match replacement {
        Some(replacement) => format!("Use `{replacement}`."),
        None if name.starts_with(|c: char| c.is_ascii_uppercase()) => {
            format!(
                "To point to the schema {name}, write `-> {name}`. For a plain value, use \
                 one of: {}.",
                TYPE_NAMES.join(", ")
            )
        }
        None => list,
    }
}

fn modifier_hint(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "optional" | "nullable" | "null" => {
            "Remove it. Fields are optional unless they are marked `required`.".to_string()
        }
        "index" => "Use `indexed`.".to_string(),
        "not" | "notnull" | "mandatory" => "Use `required`.".to_string(),
        lower => match closest(lower, MODIFIERS) {
            Some(modifier) => format!("Use `{modifier}`."),
            None => format!("Use one of: {}.", MODIFIERS.join(", ")),
        },
    }
}

fn annotation_hint(name: &str, on_field: bool) -> String {
    let (here, elsewhere) = if on_field {
        (FIELD_ANNOTATIONS, SCHEMA_ANNOTATIONS)
    } else {
        (SCHEMA_ANNOTATIONS, FIELD_ANNOTATIONS)
    };
    if elsewhere.contains(&name) {
        return if on_field {
            format!("@{name} applies to a whole schema. Move it before `schema`.")
        } else {
            format!("@{name} applies to a field. Move it after the field's type.")
        };
    }
    let list = here
        .iter()
        .map(|known| format!("@{known}"))
        .collect::<Vec<_>>()
        .join(", ");
    match closest(name, here) {
        Some(known) => format!("Did you mean @{known}? Available here: {list}."),
        None => format!("Available here: {list}."),
    }
}

/// Render all parse errors for a file using miette.
///
/// Returns a vector of `miette::Report` that can be printed to stderr.
pub fn render_diagnostics(
    errors: &[DslError],
    source: &str,
    filename: &str,
) -> Vec<miette::Report> {
    errors
        .iter()
        .map(|e| {
            let diagnostic = dsl_error_to_diagnostic(e, source, filename);
            miette::Report::new(diagnostic)
        })
        .collect()
}

/// Simple PascalCase converter: capitalizes first letter of each word boundary.
fn to_pascal_case(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut capitalize_next = true;
    for c in s.chars() {
        if c == '_' || c == '-' || c == ' ' {
            capitalize_next = true;
        } else if capitalize_next {
            result.push(c.to_ascii_uppercase());
            capitalize_next = false;
        } else {
            result.push(c);
        }
    }
    result
}

/// Simple snake_case converter: inserts underscores before uppercase letters.
fn to_snake_case(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + 4);
    for (i, c) in s.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            result.push('_');
        }
        result.push(c.to_ascii_lowercase());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use schema_forge_dsl::Span;

    fn explained(source: &str) -> Vec<serde_json::Value> {
        diagnostics_json(&schema_forge_dsl::parse(source).unwrap_err(), source)
    }

    /// What common mistakes are told, at `line:column`.
    #[test]
    fn common_mistakes_get_a_fix_at_the_right_place() {
        for (source, at, fix) in [
            ("schema A {\n  a: string\n}", "2:6", "Use `text`."),
            ("schema A {\n  a: intger\n}", "2:6", "Use `integer`."),
            ("schema A {\n  a: Person\n}", "2:6", "write `-> Person`"),
            (
                "schema A {\n  a: text nullable\n}",
                "2:11",
                "optional unless",
            ),
            (
                "schema A {\n  a: text requird\n}",
                "2:11",
                "Use `required`.",
            ),
            ("schema A {\n  a: text,\n}", "2:10", "Remove the comma."),
            (
                "schema A {\n  a: text @requre(\"a\", \"b\")\n}",
                "2:12",
                "@require?",
            ),
            (
                "schema A {\n  a: text @access(read: [\"x\"])\n}",
                "2:12",
                "before `schema`",
            ),
            (
                "@owner schema A { a: text }",
                "1:2",
                "after the field's type",
            ),
            ("schema A {\n  a: enum('x')\n}", "2:11", "double quotes"),
            (
                "schema A {\n  a: text @widget(\"emial\")\n}",
                "2:19",
                "Use one of:",
            ),
            ("schema A {\n  a: text\n", "2:9", "Add '}'"),
            ("schema é { a: text }", "1:8", "unsupported characters"),
        ] {
            let found = &explained(source)[0];
            let suggestion = found["suggestion"].as_str().unwrap_or_default();
            assert_eq!(
                format!("{}:{}", found["line"], found["column"]),
                at,
                "{source}"
            );
            assert!(suggestion.contains(fix), "{source}: {suggestion}");
        }
    }

    #[test]
    fn rule_errors_point_into_the_expression() {
        let source = "schema A {\n  é: text\n}";
        assert!(!explained(source).is_empty());
        let source = "schema A {\n  a: integer @require(\"a > 1 && (\", \"no\")\n}";
        let found = &explained(source)[0];
        assert_eq!(found["line"], 2);
        assert!(found["column"].as_u64().unwrap() > 24, "{found}");
        assert!(!found["message"].as_str().unwrap().starts_with("2:"));
    }

    /// A reader that applies `line`/`column` must land on the reported text.
    #[test]
    fn offsets_round_trip_through_line_and_column() {
        let source = "a\nbé c\n\nd";
        for (offset, _) in source.char_indices() {
            let (line, column) = line_col_at(source, offset);
            assert_eq!(offset_of(source, line, column), Some(offset));
        }
    }

    #[test]
    fn invalid_token_diagnostic() {
        let err = DslError::InvalidToken {
            span: Span::new(0, 3),
        };
        let diag = dsl_error_to_diagnostic(&err, "???", "test.schema");
        assert!(diag.message.contains("invalid token"));
        assert!(diag.suggestion.is_some());
    }

    #[test]
    fn unexpected_token_diagnostic() {
        let err = DslError::UnexpectedToken {
            expected: "'{'".into(),
            found: "'}'".into(),
            span: Span::new(5, 6),
        };
        let diag = dsl_error_to_diagnostic(&err, "schema X }", "test.schema");
        assert!(diag.message.contains("expected '{'"));
        assert!(diag.label.contains("expected '{'"));
    }

    #[test]
    fn unexpected_end_of_input_diagnostic() {
        let err = DslError::UnexpectedEndOfInput {
            expected: "field definition".into(),
        };
        let diag = dsl_error_to_diagnostic(&err, "schema X {", "test.schema");
        assert!(diag.message.contains("unexpected end"));
        assert!(diag.suggestion.is_some());
    }

    #[test]
    fn invalid_schema_name_suggests_pascal_case() {
        let err = DslError::InvalidSchemaName {
            name: "contact".into(),
            span: Span::new(7, 14),
        };
        let diag = dsl_error_to_diagnostic(&err, "schema contact {}", "test.schema");
        assert!(diag.suggestion.as_ref().unwrap().contains("Contact"));
    }

    #[test]
    fn invalid_field_name_suggests_snake_case() {
        let err = DslError::InvalidFieldName {
            name: "firstName".into(),
            span: Span::new(20, 29),
        };
        let diag = dsl_error_to_diagnostic(&err, "schema X { firstName: text }", "test.schema");
        assert!(diag.suggestion.as_ref().unwrap().contains("first_name"));
    }

    #[test]
    fn duplicate_field_name_diagnostic() {
        let err = DslError::DuplicateFieldName {
            name: "email".into(),
            span: Span::new(30, 35),
        };
        let diag =
            dsl_error_to_diagnostic(&err, "schema X { email: text\nemail: text }", "t.schema");
        assert!(diag.message.contains("duplicate field"));
        assert!(diag.label.contains("already defined"));
    }

    #[test]
    fn empty_schema_diagnostic() {
        let err = DslError::EmptySchema {
            name: "Empty".into(),
            span: Span::new(0, 15),
        };
        let diag = dsl_error_to_diagnostic(&err, "schema Empty {}", "test.schema");
        assert!(diag.message.contains("no fields"));
        assert!(diag
            .suggestion
            .as_ref()
            .unwrap()
            .contains("Add at least one"));
    }

    #[test]
    fn empty_enum_variants_diagnostic() {
        let err = DslError::EmptyEnumVariants {
            span: Span::new(10, 15),
        };
        let diag = dsl_error_to_diagnostic(&err, "status: enum()", "test.schema");
        assert!(diag.message.contains("no variants"));
    }

    #[test]
    fn invalid_integer_range_diagnostic() {
        let err = DslError::InvalidIntegerRange {
            min: 100,
            max: 10,
            span: Span::new(5, 25),
        };
        let diag = dsl_error_to_diagnostic(&err, "age: integer(min: 100, max: 10)", "test.schema");
        assert!(diag.message.contains("100"));
        assert!(diag.message.contains("10"));
        assert!(diag.suggestion.as_ref().unwrap().contains("Swap"));
    }

    #[test]
    fn render_diagnostics_produces_reports() {
        let errors = vec![
            DslError::InvalidToken {
                span: Span::new(0, 1),
            },
            DslError::EmptySchema {
                name: "X".into(),
                span: Span::new(0, 5),
            },
        ];
        let reports = render_diagnostics(&errors, "??? X", "test.schema");
        assert_eq!(reports.len(), 2);
    }

    #[test]
    fn to_pascal_case_converts() {
        assert_eq!(to_pascal_case("contact"), "Contact");
        assert_eq!(to_pascal_case("my_schema"), "MySchema");
        assert_eq!(to_pascal_case("already_good"), "AlreadyGood");
    }

    #[test]
    fn to_snake_case_converts() {
        assert_eq!(to_snake_case("firstName"), "first_name");
        assert_eq!(to_snake_case("MyField"), "my_field");
        assert_eq!(to_snake_case("already_ok"), "already_ok");
    }
}
