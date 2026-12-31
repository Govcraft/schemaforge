use std::fmt;

use schema_forge_core::error::SchemaError;

/// A byte-offset span in the source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// Inclusive start byte offset.
    pub start: usize,
    /// Exclusive end byte offset.
    pub end: usize,
}

impl Span {
    /// Creates a new span from start (inclusive) to end (exclusive).
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}..{}", self.start, self.end)
    }
}

/// Errors that occur during DSL parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DslError {
    /// The lexer encountered a token that does not match any rule.
    InvalidToken { span: Span },

    /// The parser encountered an unexpected token.
    UnexpectedToken {
        expected: String,
        found: String,
        span: Span,
    },

    /// The parser reached the end of input when more tokens were expected.
    UnexpectedEndOfInput { expected: String },

    /// A schema name failed PascalCase validation.
    InvalidSchemaName { name: String, span: Span },

    /// A field name failed snake_case validation.
    InvalidFieldName { name: String, span: Span },

    /// A duplicate field name was found within a schema or composite.
    DuplicateFieldName { name: String, span: Span },

    /// A duplicate annotation kind was found on a schema.
    DuplicateAnnotation { kind: String, span: Span },

    /// A schema declaration has no fields.
    EmptySchema { name: String, span: Span },

    /// An integer literal could not be parsed.
    InvalidIntegerLiteral { text: String, span: Span },

    /// A float literal could not be parsed.
    InvalidFloatLiteral { text: String, span: Span },

    /// An error propagated from schema-forge-core validation.
    CoreSchemaError { source: SchemaError, span: Span },

    /// Enum variant list was empty.
    EmptyEnumVariants { span: Span },

    /// Duplicate enum variant found.
    DuplicateEnumVariant { variant: String, span: Span },

    /// Integer constraint min > max.
    InvalidIntegerRange { min: i64, max: i64, span: Span },

    /// An unknown annotation name was encountered.
    UnknownAnnotation {
        name: String,
        span: Span,
        /// Whether it was written on a field rather than on a schema.
        on_field: bool,
    },

    /// A field's type is not one the language has.
    UnknownType { name: String, span: Span },

    /// A word after a field's type is not a modifier.
    UnknownModifier { name: String, span: Span },

    /// An `@widget("...")` annotation used a value that is not in the
    /// canonical widget vocabulary.
    UnknownWidgetType {
        value: String,
        valid: &'static [&'static str],
        span: Span,
    },

    /// An `@format("...")` annotation used a value that is not in the
    /// canonical format vocabulary.
    UnknownFormatType {
        value: String,
        valid: &'static [&'static str],
        span: Span,
    },

    /// `@enum_colors(...)` was applied to a field whose type is not `enum`.
    EnumColorsOnNonEnum { span: Span },

    /// `@enum_colors()` had no variant entries.
    EmptyEnumColors { span: Span },

    /// `@enum_colors(variant: "...")` referenced a variant that is not in
    /// the enum's declared variant list.
    UnknownEnumColorsVariant {
        variant: String,
        valid: Vec<String>,
        span: Span,
    },

    /// Same variant appeared twice inside one `@enum_colors(...)`.
    DuplicateEnumColorsVariant { variant: String, span: Span },

    /// `@enum_colors(variant: "color")` used a color token that is not in
    /// the canonical color vocabulary.
    UnknownEnumColor {
        value: String,
        valid: &'static [&'static str],
        span: Span,
    },

    /// `@list(...)` used a hint keyword that is not in the canonical
    /// list-hint vocabulary.
    UnknownListHint {
        value: String,
        valid: &'static [&'static str],
        span: Span,
    },

    /// A schema declared more than one `@list(primary)` field.
    MultiplePrimaryListHints {
        first_field: String,
        second_field: String,
        span: Span,
    },

    /// A `file(...)` parameter value was invalid or a required parameter was missing.
    InvalidFileParam { message: String, span: Span },

    /// A `map<K, V>` type declared a non-`string` key type. Only `string` keys
    /// are supported for now; non-string keys (int/uint/bool) require lossy
    /// string key-encoding through JSON/JSONB/object storage.
    MapKeyNotString { found: String, span: Span },

    /// A `max_size` literal in `file(...)` could not be parsed.
    InvalidSizeLiteral { text: String, span: Span },

    /// The `unique` modifier was applied to a field type that cannot be
    /// uniquely indexed (e.g. `richtext`, `json`, `boolean`, array, composite,
    /// relation, or file).
    UniqueOnUnsupportedType { field_type: String, span: Span },

    /// A CEL expression supplied to `@require(...)`, `@compute(...)`, or
    /// `@default(...)` failed to parse. `line`/`column` are absolute positions
    /// in the schema source (1-based), computed by mapping the CEL parser's
    /// intra-expression position onto the position where the expression's
    /// string content begins. `message` is the underlying CEL parse-error text.
    InvalidCelExpression {
        message: String,
        line: usize,
        column: usize,
        span: Span,
    },

    /// A CEL expression supplied to `@require(...)`, `@compute(...)`, or
    /// `@default(...)` parsed correctly but failed static type-checking against
    /// the schema's field types (#104). `line`/`column` are absolute positions in
    /// the schema source (1-based), pointing into the offending expression.
    /// `message` is the underlying CEL type-error text.
    RuleTypeError {
        message: String,
        line: usize,
        column: usize,
        span: Span,
    },

    /// A rule expression used the reserved `related.<F>.<col>` cross-entity-read
    /// namespace (#95) in a `@compute(...)` or `@default(...)` annotation, where
    /// it is not permitted. Cross-entity reads are allowed only in `@require`,
    /// because persisting a copy of another row's field is a staleness trap that
    /// belongs in a hook. `line`/`column` point into the offending expression.
    CrossEntityReadNotAllowedInRole {
        /// The annotation role spelled for the message (`@compute` / `@default`).
        role: &'static str,
        /// The relation field name `F` that was dereferenced.
        relation: String,
        line: usize,
        column: usize,
        span: Span,
    },

    /// A `@require` rule referenced `related.<F>` where `F` is not a declared
    /// relation field on the schema being written (#95) — either `F` is not a
    /// declared field at all, or it is a non-relation field. `line`/`column`
    /// point into the offending expression.
    CrossEntityReadUnknownRelation {
        /// The relation field name `F` that could not be resolved to a
        /// `Relation{One}` field.
        relation: String,
        line: usize,
        column: usize,
        span: Span,
    },

    /// A `@require` rule referenced `related.<F>` where `F` is a to-many
    /// (`Relation{Many}`) relation field (#95). To-many cross-entity reads are
    /// not supported in rules; use a `before_*` hook instead. `line`/`column`
    /// point into the offending expression.
    CrossEntityReadToMany {
        /// The to-many relation field name `F`.
        relation: String,
        line: usize,
        column: usize,
        span: Span,
    },

    /// An `@export(formats: [...])` annotation listed a format token that is not
    /// in the canonical export-format vocabulary (`csv`, `ndjson`, `xlsx`,
    /// `zip`).
    UnknownExportFormat {
        value: String,
        valid: &'static [&'static str],
        span: Span,
    },

    /// An `@export(...)` annotation had an empty `formats` list. Export is
    /// fail-closed: enabling it with no deliverable shape is meaningless and
    /// almost certainly an authoring mistake.
    EmptyExportFormats { span: Span },

    /// An `@export(...)` annotation omitted a required parameter (`formats` or
    /// `max_rows`).
    MissingExportParam { param: &'static str, span: Span },

    /// An `@exportable(flatten: ...)` annotation used a flatten hint that is not
    /// in the canonical vocabulary (currently only `json`).
    UnknownExportFlatten {
        value: String,
        valid: &'static [&'static str],
        span: Span,
    },

    /// A field carried `@exportable` on an entity that has no `@export`
    /// annotation. Fail-closed: a field can only be exportable on an entity
    /// whose export is itself enabled. `line`/`column` point at the offending
    /// `@exportable` annotation.
    ExportableWithoutExport {
        /// The field the `@exportable` annotation was attached to.
        field: String,
        /// The schema the field belongs to.
        schema: String,
        line: usize,
        column: usize,
        span: Span,
    },
}

impl DslError {
    /// Where in the source the mistake is, or `None` at the end of the input.
    pub fn span(&self) -> Option<&Span> {
        match self {
            Self::UnexpectedEndOfInput { .. } => None,
            Self::InvalidToken { span, .. }
            | Self::UnexpectedToken { span, .. }
            | Self::InvalidSchemaName { span, .. }
            | Self::InvalidFieldName { span, .. }
            | Self::DuplicateFieldName { span, .. }
            | Self::DuplicateAnnotation { span, .. }
            | Self::EmptySchema { span, .. }
            | Self::InvalidIntegerLiteral { span, .. }
            | Self::InvalidFloatLiteral { span, .. }
            | Self::CoreSchemaError { span, .. }
            | Self::EmptyEnumVariants { span, .. }
            | Self::DuplicateEnumVariant { span, .. }
            | Self::InvalidIntegerRange { span, .. }
            | Self::UnknownAnnotation { span, .. }
            | Self::UnknownType { span, .. }
            | Self::UnknownModifier { span, .. }
            | Self::UnknownWidgetType { span, .. }
            | Self::UnknownFormatType { span, .. }
            | Self::EnumColorsOnNonEnum { span, .. }
            | Self::EmptyEnumColors { span, .. }
            | Self::UnknownEnumColorsVariant { span, .. }
            | Self::DuplicateEnumColorsVariant { span, .. }
            | Self::UnknownEnumColor { span, .. }
            | Self::UnknownListHint { span, .. }
            | Self::MultiplePrimaryListHints { span, .. }
            | Self::InvalidFileParam { span, .. }
            | Self::MapKeyNotString { span, .. }
            | Self::InvalidSizeLiteral { span, .. }
            | Self::UniqueOnUnsupportedType { span, .. }
            | Self::InvalidCelExpression { span, .. }
            | Self::RuleTypeError { span, .. }
            | Self::CrossEntityReadNotAllowedInRole { span, .. }
            | Self::CrossEntityReadUnknownRelation { span, .. }
            | Self::CrossEntityReadToMany { span, .. }
            | Self::UnknownExportFormat { span, .. }
            | Self::EmptyExportFormats { span, .. }
            | Self::MissingExportParam { span, .. }
            | Self::UnknownExportFlatten { span, .. }
            | Self::ExportableWithoutExport { span, .. } => Some(span),
        }
    }
}

impl fmt::Display for DslError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidToken { span } => {
                write!(f, "invalid token at {span}")
            }
            Self::UnexpectedToken {
                expected,
                found,
                span,
            } => {
                write!(
                    f,
                    "unexpected token at {span}: expected {expected}, found {found}"
                )
            }
            Self::UnexpectedEndOfInput { expected } => {
                write!(f, "unexpected end of input: expected {expected}")
            }
            Self::InvalidSchemaName { name, span } => {
                write!(
                    f,
                    "invalid schema name '{name}' at {span}: must be PascalCase [A-Z][a-zA-Z0-9]*"
                )
            }
            Self::InvalidFieldName { name, span } => {
                write!(
                    f,
                    "invalid field name '{name}' at {span}: must be snake_case [a-z][a-z0-9_]*"
                )
            }
            Self::DuplicateFieldName { name, span } => {
                write!(f, "duplicate field name '{name}' at {span}")
            }
            Self::DuplicateAnnotation { kind, span } => {
                write!(f, "duplicate annotation '@{kind}' at {span}")
            }
            Self::EmptySchema { name, span } => {
                write!(
                    f,
                    "schema '{name}' at {span} has no fields; add at least one field"
                )
            }
            Self::InvalidIntegerLiteral { text, span } => {
                write!(
                    f,
                    "invalid integer literal '{text}' at {span}: expected a valid integer"
                )
            }
            Self::InvalidFloatLiteral { text, span } => {
                write!(
                    f,
                    "invalid float literal '{text}' at {span}: expected a valid number"
                )
            }
            Self::CoreSchemaError { source, span } => {
                write!(f, "schema validation error at {span}: {source}")
            }
            Self::EmptyEnumVariants { span } => {
                write!(
                    f,
                    "enum at {span} has no variants; provide at least one quoted string"
                )
            }
            Self::DuplicateEnumVariant { variant, span } => {
                write!(f, "duplicate enum variant '{variant}' at {span}")
            }
            Self::InvalidIntegerRange { min, max, span } => {
                write!(
                    f,
                    "invalid integer range at {span}: min ({min}) > max ({max})"
                )
            }
            Self::UnknownAnnotation { name, span, .. } => {
                write!(f, "unknown annotation '@{name}' at {span}")
            }
            Self::UnknownType { name, span } => {
                write!(f, "unknown type '{name}' at {span}")
            }
            Self::UnknownModifier { name, span } => {
                write!(f, "unknown modifier '{name}' at {span}")
            }
            Self::UnknownWidgetType { value, valid, span } => {
                write!(
                    f,
                    "unknown widget type \"{value}\" at {span}\n  valid widget types: {}",
                    valid.join(", "),
                )
            }
            Self::UnknownFormatType { value, valid, span } => {
                write!(
                    f,
                    "unknown format type \"{value}\" at {span}\n  valid format types: {}",
                    valid.join(", "),
                )
            }
            Self::EnumColorsOnNonEnum { span } => {
                write!(
                    f,
                    "@enum_colors at {span} can only be applied to an enum field"
                )
            }
            Self::EmptyEnumColors { span } => {
                write!(
                    f,
                    "@enum_colors at {span} has no entries; provide at least one `variant: \"color\"` pair"
                )
            }
            Self::UnknownEnumColorsVariant {
                variant,
                valid,
                span,
            } => {
                write!(
                    f,
                    "@enum_colors at {span} references unknown variant '{variant}'; valid variants: {}",
                    valid.join(", "),
                )
            }
            Self::DuplicateEnumColorsVariant { variant, span } => {
                write!(
                    f,
                    "@enum_colors at {span} lists variant '{variant}' more than once"
                )
            }
            Self::UnknownEnumColor { value, valid, span } => {
                write!(
                    f,
                    "unknown enum color \"{value}\" at {span}\n  valid colors: {}",
                    valid.join(", "),
                )
            }
            Self::UnknownListHint { value, valid, span } => {
                write!(
                    f,
                    "unknown list hint '{value}' at {span}\n  valid hints: {}",
                    valid.join(", "),
                )
            }
            Self::MultiplePrimaryListHints {
                first_field,
                second_field,
                span,
            } => {
                write!(
                    f,
                    "@list(primary) at {span} on field '{second_field}' conflicts with earlier @list(primary) on field '{first_field}'; at most one primary per schema"
                )
            }
            Self::InvalidFileParam { message, span } => {
                write!(f, "invalid file parameter at {span}: {message}")
            }
            Self::MapKeyNotString { found, span } => {
                write!(
                    f,
                    "map key type at {span} must be `string`; non-string keys (int/uint/bool) are not yet supported — they require lossy string key-encoding through JSON/JSONB/object storage (found `{found}`)"
                )
            }
            Self::InvalidSizeLiteral { text, span } => {
                write!(
                    f,
                    "invalid size literal '{text}' at {span}: expected integer bytes or \"<N>(B|KB|MB|GB|TB)\""
                )
            }
            Self::UniqueOnUnsupportedType { field_type, span } => {
                write!(
                    f,
                    "the 'unique' modifier at {span} cannot be applied to a {field_type} field; \
                     allowed on text, integer, float, datetime, and enum fields"
                )
            }
            Self::InvalidCelExpression {
                message,
                line,
                column,
                ..
            } => {
                write!(f, "{line}:{column}: invalid expression: {message}")
            }
            Self::RuleTypeError {
                message,
                line,
                column,
                ..
            } => {
                write!(f, "{line}:{column}: rule type error: {message}")
            }
            Self::CrossEntityReadNotAllowedInRole {
                role,
                relation,
                line,
                column,
                ..
            } => {
                write!(
                    f,
                    "{line}:{column}: cross-entity read 'related.{relation}' is only allowed in @require, not in {role} (#95); persisting a copy of another row's field is a staleness trap — use a before_* hook"
                )
            }
            Self::CrossEntityReadUnknownRelation {
                relation,
                line,
                column,
                ..
            } => {
                write!(
                    f,
                    "{line}:{column}: cross-entity read 'related.{relation}' requires '{relation}' to be a declared single-relation (Relation{{One}}) field on this schema (#95)"
                )
            }
            Self::CrossEntityReadToMany {
                relation,
                line,
                column,
                ..
            } => {
                write!(
                    f,
                    "{line}:{column}: cross-entity read 'related.{relation}' is not supported: '{relation}' is a to-many relation; to-many cross-entity reads are not allowed in rules (#95) — use a before_* hook"
                )
            }
            Self::UnknownExportFormat { value, valid, span } => {
                write!(
                    f,
                    "unknown export format '{value}' at {span}\n  valid formats: {}",
                    valid.join(", "),
                )
            }
            Self::EmptyExportFormats { span } => {
                write!(
                    f,
                    "@export at {span} has an empty `formats` list; list at least one of: csv, ndjson, xlsx, zip"
                )
            }
            Self::MissingExportParam { param, span } => {
                write!(
                    f,
                    "@export at {span} is missing the required `{param}` parameter"
                )
            }
            Self::UnknownExportFlatten { value, valid, span } => {
                write!(
                    f,
                    "unknown @exportable flatten hint '{value}' at {span}\n  valid hints: {}",
                    valid.join(", "),
                )
            }
            Self::ExportableWithoutExport {
                field,
                schema,
                line,
                column,
                ..
            } => {
                write!(
                    f,
                    "{line}:{column}: @exportable on field '{field}' requires schema '{schema}' to declare @export; export is fail-closed (a field cannot be exportable on an entity whose export is not enabled)"
                )
            }
        }
    }
}

impl std::error::Error for DslError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CoreSchemaError { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn span_display() {
        let span = Span::new(10, 20);
        assert_eq!(span.to_string(), "10..20");
    }

    #[test]
    fn error_display_invalid_token() {
        let err = DslError::InvalidToken {
            span: Span::new(0, 1),
        };
        let msg = err.to_string();
        assert!(msg.contains("invalid token"));
        assert!(msg.contains("0..1"));
    }

    #[test]
    fn error_display_unexpected_token() {
        let err = DslError::UnexpectedToken {
            expected: "'{'".into(),
            found: "'}'".into(),
            span: Span::new(5, 6),
        };
        let msg = err.to_string();
        assert!(msg.contains("expected '{'"));
        assert!(msg.contains("found '}'"));
    }

    #[test]
    fn error_display_unexpected_eof() {
        let err = DslError::UnexpectedEndOfInput {
            expected: "field definition".into(),
        };
        let msg = err.to_string();
        assert!(msg.contains("unexpected end of input"));
        assert!(msg.contains("field definition"));
    }

    #[test]
    fn error_display_invalid_schema_name() {
        let err = DslError::InvalidSchemaName {
            name: "contact".into(),
            span: Span::new(7, 14),
        };
        let msg = err.to_string();
        assert!(msg.contains("contact"));
        assert!(msg.contains("PascalCase"));
    }

    #[test]
    fn error_display_empty_schema() {
        let err = DslError::EmptySchema {
            name: "Empty".into(),
            span: Span::new(0, 15),
        };
        let msg = err.to_string();
        assert!(msg.contains("Empty"));
        assert!(msg.contains("no fields"));
    }

    #[test]
    fn error_is_std_error() {
        let err: Box<dyn std::error::Error> = Box::new(DslError::InvalidToken {
            span: Span::new(0, 1),
        });
        assert!(err.to_string().contains("invalid token"));
    }

    #[test]
    fn core_schema_error_has_source() {
        let err = DslError::CoreSchemaError {
            source: SchemaError::EmptyFields,
            span: Span::new(0, 10),
        };
        assert!(err.source().is_some());
    }

    #[test]
    fn non_core_errors_have_no_source() {
        let err = DslError::InvalidToken {
            span: Span::new(0, 1),
        };
        assert!(err.source().is_none());
    }

    #[test]
    fn error_display_unknown_annotation() {
        let err = DslError::UnknownAnnotation {
            name: "bogus".into(),
            span: Span::new(1, 6),
            on_field: false,
        };
        let msg = err.to_string();
        assert!(msg.contains("unknown annotation"));
        assert!(msg.contains("@bogus"));
        assert!(msg.contains("1..6"));
    }
}
